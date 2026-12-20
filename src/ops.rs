//! コピー・移動・削除などのファイル操作。既存のファイルは決して上書きしない。

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, FileTimes, Metadata, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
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
    /// コピーする総量。名前の変更だけで済むなど、不明なら 0
    pub total: AtomicU64,
    /// コピー先がネットワーク上で、書き込みの完了を確かめる必要がある
    sync: AtomicBool,
}

pub fn job_worker(rx: Receiver<Job>, tx: Sender<Msg>, prog: Arc<Progress>) {
    while let Ok(job) = rx.recv() {
        prog.bytes.store(0, Relaxed);
        prog.total.store(0, Relaxed);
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
            measure(&srcs, &dir, !cut, prog);
            for s in &srcs {
                note(s, paste(s, &dir, cut, prog));
            }
            if cut { ("Moved", "") } else { ("Copied", "") }
        }
        Job::Trash(paths) => {
            if let Ok(d) = trash_dir() {
                measure(&paths, d.parent().unwrap_or(&d), false, prog);
            }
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

/// ファイル名の最大のバイト数 (Linux の NAME_MAX)。
const NAME_MAX: usize = 255;

/// n 番目の候補の名前。max バイトに収まらなければ、拡張子の手前を切り詰める。
fn numbered(name: &OsStr, n: u32, max: usize) -> OsString {
    if n == 0 && name.len() <= max {
        return name.to_owned();
    }
    let p = Path::new(name);
    let (stem, ext) = match p.extension() {
        Some(e) if e.len() <= 32 => (p.file_stem().unwrap_or(name), Some(e)),
        _ => (name, None),
    };
    let mut tail = if n == 0 { OsString::new() } else { format!("_{n}").into() };
    if let Some(e) = ext {
        tail.push(".");
        tail.push(e);
    }
    let stem = stem.as_bytes();
    let mut end = stem.len().min(max.saturating_sub(tail.len()));
    // UTF-8 の文字の途中で切らない
    while end > 0 && end < stem.len() && stem[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    let mut s = OsStr::from_bytes(&stem[..end]).to_owned();
    s.push(tail);
    s
}

/// 同じディレクトリか。リンクを経由した別の表記も同じとみなす。
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn paste(src: &Path, dir: &Path, cut: bool, prog: &Progress) -> io::Result<()> {
    if cut && src.parent().is_some_and(|p| same_dir(p, dir)) {
        return Ok(());
    }
    let name = src.file_name().ok_or_else(|| other("path has no file name"))?;
    let dst = (0..)
        .map(|n| dir.join(numbered(name, n, NAME_MAX)))
        .find(|p| !exists(p))
        .unwrap();
    if cut {
        move_path(src, &dst, prog)
    } else {
        transfer(src, &dst, prog).map(|_| ())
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
            // 全てコピーできた場合にだけ元を消す
            let recs = transfer(src, dst, prog)?;
            remove_copied(src, &recs)
        }
        r => r,
    }
}

/// コピーした項目の記録。移動元の削除と、失敗時の後始末に使う。
/// 項目の数だけ作るので、パスは起点からの相対だけを持つ。
struct Rec {
    rel: Box<Path>,
    is_dir: bool,
    /// 読み始めた時点の移動元
    id: FileId,
}

/// (inode, サイズ, 更新時刻)。一致すれば内容は変わっていないとみなす。
type FileId = (u64, u64, i64, i64);

/// 起点そのものなら root のまま返す。空のパスを join すると末尾に / が付き、リンクをたどってしまう。
fn at(root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() { root.to_owned() } else { root.join(rel) }
}

fn file_id(m: &Metadata) -> FileId {
    (m.ino(), m.size(), m.mtime(), m.mtime_nsec())
}

/// src を dst にコピーする。完了するまでは仮の名前で書くので、途中で止まっても
/// 完成したものと見分けがつく。失敗した場合は、作ったものを消す。
fn transfer(src: &Path, dst: &Path, prog: &Progress) -> io::Result<Vec<Rec>> {
    guard_inside(src, dst)?;
    let dir = dst.parent().unwrap_or(Path::new("/"));
    let tmp = (0..)
        .map(|n| dir.join(format!(".gloomymanager-part-{}-{n}", std::process::id())))
        .find(|p| !exists(p))
        .unwrap();
    let mut recs = Vec::new();
    match copy_tree(src, &tmp, Path::new(""), prog, &mut recs).and_then(|()| rename_noreplace(&tmp, dst)) {
        Ok(()) => Ok(recs),
        Err(e) => {
            discard(&tmp, &recs);
            Err(e)
        }
    }
}

/// 作りかけのコピーを消す。自分が作ったものだけを対象にする。
fn discard(dst: &Path, recs: &[Rec]) {
    for r in recs.iter().filter(|r| r.is_dir) {
        // 書き込めない権限を写した後でも中身を消せるようにする
        let _ = fs::set_permissions(at(dst, &r.rel), Permissions::from_mode(0o700));
    }
    for r in recs.iter().rev() {
        let p = at(dst, &r.rel);
        let _ = if r.is_dir { fs::remove_dir(p) } else { fs::remove_file(p) };
    }
}

/// 移動元のうち、コピーした時点から変わっていないものだけを消す。
/// コピー中に増えたり書き換えられたりしたものは残す。
fn remove_copied(src: &Path, recs: &[Rec]) -> io::Result<()> {
    let mut err = None;
    for r in recs.iter().rev() {
        let p = at(src, &r.rel);
        let res = if r.is_dir {
            // 空でなければ失敗するので、増えたファイルは消えない
            fs::remove_dir(&p)
        } else {
            fs::symlink_metadata(&p).and_then(|m| {
                if file_id(&m) == r.id {
                    fs::remove_file(&p)
                } else {
                    Err(other("changed while moving"))
                }
            })
        };
        if let Err(e) = res
            && e.kind() != io::ErrorKind::NotFound
        {
            err.get_or_insert(e);
        }
    }
    match err {
        None => Ok(()),
        Some(e) => Err(other(&format!("copied, but some originals were kept ({e})"))),
    }
}

/// コピーが必要な総量を調べる。always が偽なら、別のファイルシステムへ移る分だけを数える。
fn measure(srcs: &[PathBuf], dir: &Path, always: bool, prog: &Progress) {
    fn size(p: &Path, prog: &Progress) -> u64 {
        match fs::symlink_metadata(p) {
            Ok(m) if m.is_file() => m.len(),
            Ok(m) if m.is_dir() && !prog.cancel.load(Relaxed) => fs::read_dir(p)
                .map(|d| d.flatten().map(|e| size(&e.path(), prog)).sum())
                .unwrap_or(0),
            _ => 0,
        }
    }
    let dev = fs::metadata(dir).map(|m| m.dev()).ok();
    let total = srcs
        .iter()
        .filter(|s| always || fs::symlink_metadata(s).map(|m| m.dev()).ok() != dev)
        .map(|s| size(s, prog))
        .sum();
    prog.total.store(total, Relaxed);
}

/// from の中の rel を、to の中の同じ場所にコピーする。
fn copy_tree(
    from: &Path,
    to: &Path,
    rel: &Path,
    prog: &Progress,
    recs: &mut Vec<Rec>,
) -> io::Result<()> {
    check_cancel(prog)?;
    let (src, dst) = (&at(from, rel), &at(to, rel));
    let mut md = fs::symlink_metadata(src)?;
    let ft = md.file_type();
    let rec = |is_dir, m: &Metadata| Rec {
        rel: rel.into(),
        is_dir,
        id: file_id(m),
    };
    if ft.is_symlink() {
        symlink(fs::read_link(src)?, dst)?;
        recs.push(rec(false, &md));
        return Ok(());
    }
    let out = if ft.is_dir() {
        DirBuilder::new().mode(0o700).create(dst)?;
        recs.push(rec(true, &md));
        for e in fs::read_dir(src)? {
            copy_tree(from, to, &rel.join(e?.file_name()), prog, recs)?;
        }
        File::open(dst)?
    } else if ft.is_file() {
        let mut r = open_regular(src, false)?;
        // 確認後にすり替えられていても、実際に開いたファイルの属性を使う
        md = r.metadata()?;
        let mut w = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst)?;
        recs.push(rec(false, &md));
        copy_data(&mut r, &mut w, prog)?;
        // ネットワーク越しの書き込みエラーは後から届く。移動元を消す前に、ここで成否を確かめる
        if prog.sync.load(Relaxed) {
            w.sync_all()?;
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

/// 8MiB ごとに区切り、進捗表示と中断を可能にする。
/// io::copy は Linux では copy_file_range を使うためカーネル内で完結する。
fn copy_data(r: &mut File, w: &mut File, prog: &Progress) -> io::Result<()> {
    let mut unsynced = 0;
    loop {
        check_cancel(prog)?;
        let n = io::copy(&mut r.take(8 << 20), w)?;
        if n == 0 {
            return Ok(());
        }
        // 溜め込んだ書き込みを時々送り切り、表示が実際の進み具合からずれないようにする
        unsynced += n;
        if prog.sync.load(Relaxed) && unsynced >= 64 << 20 {
            w.sync_data()?;
            unsynced = 0;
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
        // 情報ファイルの名前も上限に収まるようにする
        let cand = numbered(name, n, NAME_MAX - ".trashinfo".len());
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
    fn long_names_fit() {
        let t = Tmp::new("long");
        let p = Progress::default();
        let name = format!("{}.txt", "あ".repeat(83));
        let f = t.0.join(&name);
        fs::write(&f, "1").unwrap();
        paste(&f, &t.0, false, &p).unwrap();
        assert!(t.0.join(format!("{}_1.txt", "あ".repeat(83))).exists());
        let x = trash_to(&f, &t.0.join("Trash"), &p).unwrap();
        assert!(!run(Job::Restore(vec![x]), &p).failed && f.exists());
        for max in 4..40 {
            let n = numbered(OsStr::new("日本語ファイル.txt"), 12, max.max(8));
            assert!(n.len() <= max.max(8) && n.to_str().unwrap().ends_with("_12.txt"));
        }
        assert_eq!(numbered(OsStr::new("a.txt"), 0, 255), "a.txt");
    }

    #[test]
    fn cut_into_same_dir_via_link_is_noop() {
        let t = Tmp::new("samedir");
        fs::create_dir(t.0.join("real")).unwrap();
        fs::write(t.0.join("real/f"), "1").unwrap();
        symlink(t.0.join("real"), t.0.join("ln")).unwrap();
        paste(&t.0.join("real/f"), &t.0.join("ln"), true, &Progress::default()).unwrap();
        assert_eq!(names(&t.0.join("real")), ["f"]);
    }

    #[test]
    fn copies_link_itself() {
        let t = Tmp::new("link");
        fs::create_dir(t.0.join("real")).unwrap();
        fs::write(t.0.join("real/f"), "1").unwrap();
        symlink(t.0.join("real"), t.0.join("ln")).unwrap();
        let recs = transfer(&t.0.join("ln"), &t.0.join("c"), &Progress::default()).unwrap();
        assert_eq!(fs::read_link(t.0.join("c")).unwrap(), t.0.join("real"));
        remove_copied(&t.0.join("ln"), &recs).unwrap();
        assert!(!exists(&t.0.join("ln")) && t.0.join("real/f").exists());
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

    fn names(d: &Path) -> Vec<String> {
        let mut v: Vec<_> =
            fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    #[test]
    fn move_keeps_what_changed_meanwhile() {
        let t = Tmp::new("mv");
        let (s, d) = (t.0.join("s"), t.0.join("d"));
        fs::create_dir_all(s.join("sub")).unwrap();
        for f in ["same", "edited", "sub/x"] {
            fs::write(s.join(f), "1").unwrap();
        }
        let recs = transfer(&s, &d, &Progress::default()).unwrap();
        // コピーの後、削除の前に変化があった場合
        fs::write(s.join("edited"), "longer").unwrap();
        fs::write(s.join("added"), "new").unwrap();
        assert!(remove_copied(&s, &recs).is_err());
        assert_eq!(names(&s), ["added", "edited"]);
        assert_eq!(names(&d), ["edited", "same", "sub"]);
        // 変化がなければ全て消える
        let recs = transfer(&d, &t.0.join("e"), &Progress::default()).unwrap();
        remove_copied(&d, &recs).unwrap();
        assert!(!exists(&d));
    }

    #[test]
    fn failed_copy_leaves_nothing() {
        let t = Tmp::new("part");
        let (s, out) = (t.0.join("s"), t.0.join("out"));
        fs::create_dir_all(s.join("ro")).unwrap();
        fs::create_dir(&out).unwrap();
        fs::write(s.join("ro/f"), "1").unwrap();
        fs::set_permissions(s.join("ro"), Permissions::from_mode(0o500)).unwrap();
        // 特殊ファイルはコピーできないので、途中で失敗する
        assert!(std::process::Command::new("mkfifo").arg(s.join("zz")).status().unwrap().success());
        assert!(paste(&s, &out, false, &Progress::default()).is_err());
        assert!(names(&out).is_empty());
        assert_eq!(names(&s), ["ro", "zz"]);
        fs::set_permissions(s.join("ro"), Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn measures_total() {
        let t = Tmp::new("size");
        fs::create_dir(t.0.join("d")).unwrap();
        fs::write(t.0.join("d/a"), [0; 100]).unwrap();
        fs::write(t.0.join("b"), [0; 20]).unwrap();
        let p = Progress::default();
        let v = [t.0.join("d"), t.0.join("b")];
        measure(&v, &t.0, true, &p);
        assert_eq!(p.total.load(Relaxed), 120);
        measure(&v, &t.0, false, &p);
        assert_eq!(p.total.load(Relaxed), 0);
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
