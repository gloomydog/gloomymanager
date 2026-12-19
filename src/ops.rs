//! コピー・移動・削除などのファイル操作。既存のファイルは決して上書きしない。

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, FileTimes, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender};

use crate::listing::Msg;
use crate::places;

pub enum Job {
    Paste { srcs: Vec<PathBuf>, dir: PathBuf, cut: bool },
    Trash(Vec<PathBuf>),
    Delete(Vec<PathBuf>),
    Restore(Vec<Trashed>),
}

/// ゴミ箱に入れた項目。元に戻すために保持する。
pub struct Trashed {
    orig: PathBuf,
    file: PathBuf,
    info: PathBuf,
}

pub struct Done {
    pub text: String,
    pub failed: bool,
    pub trashed: Vec<Trashed>,
}

#[derive(Default)]
pub struct Progress {
    pub cancel: AtomicBool,
    pub bytes: AtomicU64,
    /// コピー先がネットワーク上で、書き込みの完了を確かめる必要がある
    sync: AtomicBool,
}

pub fn job_worker(rx: Receiver<Job>, tx: Sender<Msg>, prog: Arc<Progress>) {
    while let Ok(job) = rx.recv() {
        prog.bytes.store(0, Relaxed);
        if tx.send(Msg::Job(run(job, &prog))).is_err() {
            return;
        }
    }
}

fn run(job: Job, prog: &Progress) -> Done {
    prog.sync.store(false, Relaxed);
    let mut trashed = Vec::new();
    let mut errs: Vec<String> = Vec::new();
    let mut ok = 0;
    let mut note = |p: &Path, r: io::Result<()>| match r {
        Ok(()) => ok += 1,
        Err(e) => errs.push(format!("{}: {e}", p.file_name().unwrap_or(p.as_os_str()).to_string_lossy())),
    };
    let (verb, suffix) = match job {
        Job::Paste { srcs, dir, cut } => {
            prog.sync.store(places::is_remote(&dir), Relaxed);
            for s in &srcs {
                note(s, paste(s, &dir, cut, prog));
            }
            if cut { ("Moved", "") } else { ("Copied", "") }
        }
        Job::Trash(paths) => {
            for p in &paths {
                note(p, trash(p, prog).map(|t| trashed.push(t)));
            }
            ("Moved", " to trash (u: undo)")
        }
        Job::Delete(paths) => {
            for p in &paths {
                note(p, check_cancel(prog).and_then(|()| remove(p)));
            }
            ("Permanently deleted", "")
        }
        Job::Restore(items) => {
            for t in items {
                let r = move_path(&t.file, &t.orig, prog);
                if r.is_ok() {
                    let _ = fs::remove_file(&t.info);
                }
                note(&t.orig, r);
                // 失敗した項目は再度元に戻せるように残す
                if exists(&t.file) {
                    trashed.push(t);
                }
            }
            ("Restored", "")
        }
    };
    let text = match errs.first() {
        None => format!("{verb} {}{suffix}", items(ok)),
        Some(e) => format!("{ok} done, {} failed: {e}", errs.len()),
    };
    Done { text, failed: !errs.is_empty(), trashed }
}

pub fn items(n: usize) -> String {
    format!("{n} item{}", if n == 1 { "" } else { "s" })
}

pub fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

fn other(s: &str) -> io::Error {
    io::Error::other(s)
}

fn check_cancel(prog: &Progress) -> io::Result<()> {
    if prog.cancel.load(Relaxed) { Err(other("cancelled")) } else { Ok(()) }
}

fn numbered(name: &OsStr, n: u32) -> OsString {
    if n == 0 {
        return name.to_owned();
    }
    let p = Path::new(name);
    let mut s = p.file_stem().unwrap_or(name).to_owned();
    s.push(format!("_{n}"));
    if let Some(e) = p.extension() {
        s.push(".");
        s.push(e);
    }
    s
}

fn paste(src: &Path, dir: &Path, cut: bool, prog: &Progress) -> io::Result<()> {
    if cut && src.parent() == Some(dir) {
        return Ok(());
    }
    let name = src.file_name().ok_or_else(|| other("path has no file name"))?;
    let dst = (0..)
        .map(|n| dir.join(numbered(name, n)))
        .find(|p| !exists(p))
        .unwrap();
    if cut {
        move_path(src, &dst, prog)
    } else {
        guard_inside(src, &dst)?;
        copy_tree(src, &dst, prog)
    }
}

/// 自分自身の中へのコピー (無限再帰) を防ぐ。
fn guard_inside(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::symlink_metadata(src)?.is_dir() {
        let parent = dst.parent().unwrap_or(Path::new("/"));
        if fs::canonicalize(parent)?.starts_with(fs::canonicalize(src)?) {
            return Err(other("cannot place a directory inside itself"));
        }
    }
    Ok(())
}

/// 移動先が存在する場合はエラーになる rename。
pub fn rename_noreplace(a: &Path, b: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let ca = CString::new(a.as_os_str().as_bytes())?;
        let cb = CString::new(b.as_os_str().as_bytes())?;
        // SAFETY: どちらも呼び出しの間有効な NUL 終端文字列
        let r = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                ca.as_ptr(),
                libc::AT_FDCWD,
                cb.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        // フラグ未対応のファイルシステムだけ下の方法に回す
        if !matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
            return Err(e);
        }
    }
    if exists(b) {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(a, b)
}

fn move_path(src: &Path, dst: &Path, prog: &Progress) -> io::Result<()> {
    check_cancel(prog)?;
    guard_mounts(src)?;
    match rename_noreplace(src, dst) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            guard_inside(src, dst)?;
            // 全てコピーできた場合にだけ元を消す
            copy_tree(src, dst, prog)?;
            remove(src)
        }
        r => r,
    }
}

fn copy_tree(src: &Path, dst: &Path, prog: &Progress) -> io::Result<()> {
    check_cancel(prog)?;
    let mut md = fs::symlink_metadata(src)?;
    let ft = md.file_type();
    if ft.is_symlink() {
        return symlink(fs::read_link(src)?, dst);
    }
    let out = if ft.is_dir() {
        DirBuilder::new().mode(0o700).create(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()), prog)?;
        }
        File::open(dst)?
    } else if ft.is_file() {
        let mut r = open_regular(src, false)?;
        // 確認後にすり替えられていても、実際に開いたファイルの属性を使う
        md = r.metadata()?;
        let mut w = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst)?;
        if let Err(e) = copy_data(&mut r, &mut w, prog) {
            let _ = fs::remove_file(dst);
            return Err(e);
        }
        // ネットワーク越しの書き込みエラーは後から届く。移動元を消す前に、ここで成否を確かめる
        if prog.sync.load(Relaxed)
            && let Err(e) = w.sync_all()
        {
            let _ = fs::remove_file(dst);
            return Err(e);
        }
        w
    } else {
        return Err(other("cannot copy special files"));
    };
    // 属性を保存できないファイルシステムもあるので、失敗は無視する
    if let (Ok(a), Ok(m)) = (md.accessed(), md.modified()) {
        let _ = out.set_times(FileTimes::new().set_accessed(a).set_modified(m));
    }
    let _ = out.set_permissions(Permissions::from_mode(md.permissions().mode() & 0o777));
    Ok(())
}

/// 64MiB ごとに区切り、進捗表示と中断を可能にする。
/// io::copy は Linux では copy_file_range を使うためカーネル内で完結する。
fn copy_data(r: &mut File, w: &mut File, prog: &Progress) -> io::Result<()> {
    loop {
        check_cancel(prog)?;
        let n = io::copy(&mut r.take(64 << 20), w)?;
        if n == 0 {
            return Ok(());
        }
        prog.bytes.fetch_add(n, Relaxed);
    }
}

/// 通常のファイルだけを開く。確認と open の間に FIFO やリンクにすり替えられても、
/// ブロックしたりリンク先を読んだりしない。
pub fn open_regular(p: &Path, follow: bool) -> io::Result<File> {
    let flags = libc::O_NONBLOCK | if follow { 0 } else { libc::O_NOFOLLOW };
    let f = OpenOptions::new().read(true).custom_flags(flags).open(p)?;
    if f.metadata()?.is_file() { Ok(f) } else { Err(other("not a regular file")) }
}

/// 中に NAS などがマウントされていると、その中身まで消しかねないので拒否する。
fn guard_mounts(p: &Path) -> io::Result<()> {
    match places::mount_inside(p)? {
        Some(m) => Err(other(&format!("contains a mounted drive ({})", m.display()))),
        None => Ok(()),
    }
}

fn remove(p: &Path) -> io::Result<()> {
    guard_mounts(p)?;
    if fs::symlink_metadata(p)?.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) }
}

fn trash_dir() -> io::Result<PathBuf> {
    let abs = |k| std::env::var_os(k).map(PathBuf::from).filter(|p| p.is_absolute());
    abs("XDG_DATA_HOME")
        .or_else(|| abs("HOME").map(|h| h.join(".local/share")))
        .map(|d| d.join("Trash"))
        .ok_or_else(|| other("HOME is not set"))
}

fn trash(p: &Path, prog: &Progress) -> io::Result<Trashed> {
    trash_to(p, &trash_dir()?, prog)
}

/// FreeDesktop.org のゴミ箱仕様に従う (他のデスクトップアプリからも復元可能)。
fn trash_to(p: &Path, root: &Path, prog: &Progress) -> io::Result<Trashed> {
    let name = p.file_name().ok_or_else(|| other("path has no file name"))?;
    let (files, infos) = (root.join("files"), root.join("info"));
    for d in [&files, &infos] {
        DirBuilder::new().recursive(true).mode(0o700).create(d)?;
    }
    for n in 0.. {
        let cand = numbered(name, n);
        let file = files.join(&cand);
        if exists(&file) {
            continue;
        }
        let mut iname = cand;
        iname.push(".trashinfo");
        let info = infos.join(iname);
        let mut f = match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            r => r?,
        };
        let r = write!(
            f,
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            percent_encode(p),
            now_iso()
        )
        .and_then(|()| move_path(p, &file, prog));
        if let Err(e) = r {
            // 本体が既にゴミ箱側にある場合は情報を残す
            if !exists(&file) {
                let _ = fs::remove_file(&info);
            }
            return Err(e);
        }
        return Ok(Trashed { orig: p.to_owned(), file, info });
    }
    unreachable!()
}

fn percent_encode(p: &Path) -> String {
    let mut s = String::new();
    for &b in p.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

pub fn local_time(t: i64) -> libc::tm {
    // SAFETY: tm は全ビット 0 が有効な構造体で、localtime_r は渡した領域にのみ書き込む
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let t = t as libc::time_t;
        libc::localtime_r(&t, &mut tm);
        tm
    }
}

fn now_iso() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let t = local_time(now);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(n: &str) -> Self {
            let d = std::env::temp_dir().join(format!("fm-test-{}-{n}", std::process::id()));
            fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn copy_preserves_and_never_overwrites() {
        let t = Tmp::new("copy");
        let src = t.0.join("d");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a.txt"), "hello").unwrap();
        fs::set_permissions(src.join("a.txt"), Permissions::from_mode(0o750)).unwrap();
        symlink("missing", src.join("l")).unwrap();
        let p = Progress::default();
        paste(&src, &t.0, false, &p).unwrap();
        let c = t.0.join("d_1");
        assert_eq!(fs::read(c.join("a.txt")).unwrap(), b"hello");
        let (a, b) = (fs::metadata(src.join("a.txt")).unwrap(), fs::metadata(c.join("a.txt")).unwrap());
        assert_eq!(b.permissions().mode() & 0o777, 0o750);
        assert_eq!(a.modified().unwrap(), b.modified().unwrap());
        assert_eq!(fs::read_link(c.join("l")).unwrap(), Path::new("missing"));
        paste(&src.join("a.txt"), &src, false, &p).unwrap();
        assert!(src.join("a_1.txt").exists());
    }

    #[test]
    fn refuses_copy_or_move_into_self() {
        let t = Tmp::new("self");
        let d = t.0.join("d");
        fs::create_dir_all(d.join("sub")).unwrap();
        let p = Progress::default();
        assert!(paste(&d, &d.join("sub"), false, &p).is_err());
        assert!(paste(&d, &d.join("sub"), true, &p).is_err());
        assert_eq!(fs::read_dir(d.join("sub")).unwrap().count(), 0);
    }

    #[test]
    fn rename_keeps_existing_target() {
        let t = Tmp::new("ren");
        let (a, b) = (t.0.join("a"), t.0.join("b"));
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        assert!(rename_noreplace(&a, &b).is_err());
        assert_eq!(fs::read(&b).unwrap(), b"b");
    }

    #[test]
    fn trash_and_restore() {
        let t = Tmp::new("trash");
        let root = t.0.join("Trash");
        let f = t.0.join("日本 x");
        let p = Progress::default();
        fs::write(&f, "1").unwrap();
        let x = trash_to(&f, &root, &p).unwrap();
        fs::write(&f, "2").unwrap();
        let y = trash_to(&f, &root, &p).unwrap();
        assert!(!exists(&f) && x.file != y.file);
        let info = fs::read_to_string(&x.info).unwrap();
        assert!(info.contains("%E6%97%A5%E6%9C%AC%20x"));
        let d = run(Job::Restore(vec![x]), &p);
        assert!(!d.failed);
        assert_eq!(fs::read(&f).unwrap(), b"1");
        // 復元先が埋まっていれば失敗し、項目は残る
        let d = run(Job::Restore(vec![y]), &p);
        assert!(d.failed && d.trashed.len() == 1);
        assert_eq!(fs::read(&f).unwrap(), b"1");
    }

    #[test]
    fn delete_does_not_follow_symlink() {
        let t = Tmp::new("del");
        fs::create_dir(t.0.join("real")).unwrap();
        fs::write(t.0.join("real/f"), "").unwrap();
        symlink(t.0.join("real"), t.0.join("ln")).unwrap();
        remove(&t.0.join("ln")).unwrap();
        assert!(t.0.join("real/f").exists());
    }

    #[test]
    fn opens_only_regular_files() {
        let t = Tmp::new("reg");
        let (f, l, p) = (t.0.join("f"), t.0.join("l"), t.0.join("p"));
        fs::write(&f, "x").unwrap();
        symlink(&f, &l).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(&p).status().unwrap().success());
        assert!(open_regular(&f, false).is_ok() && open_regular(&l, true).is_ok());
        assert!(open_regular(&l, false).is_err());
        assert!(open_regular(&p, true).is_err());
    }

    #[test]
    fn cancel_leaves_source() {
        let t = Tmp::new("cancel");
        let (a, b) = (t.0.join("a"), t.0.join("b"));
        fs::write(&a, "a").unwrap();
        let p = Progress::default();
        p.cancel.store(true, Relaxed);
        assert!(move_path(&a, &b, &p).is_err());
        assert!(a.exists() && !b.exists());
    }
}
