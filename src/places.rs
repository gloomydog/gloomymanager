//! 「場所」の一覧と、ネットワーク上のファイルシステムの判別。

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// (表示名, パス)
pub type Place = (String, PathBuf);

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute())
}

pub fn file() -> Option<PathBuf> {
    config_dir().map(|d| d.join("places"))
}

pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home().map(|h| h.join(".config")))
        .map(|d| {
            let dir = d.join("gloomymanager");
            // 改名前の設定があれば、そのまま使う
            let old = d.join("fm");
            if !dir.exists() && old.is_dir() { old } else { dir }
        })
}

pub fn load() -> Vec<Place> {
    let home = home().unwrap_or_else(|| "/".into());
    match file().and_then(|f| fs::read_to_string(f).ok()) {
        Some(s) => parse(&s, &home),
        None => vec![("Home".into(), home)],
    }
}

/// 1 行に 1 つ「名前 = パス」。# で始まる行は無視し、先頭の ~ はホームに展開する。
fn parse(s: &str, home: &Path) -> Vec<Place> {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .filter_map(|(name, path)| {
            let path = path.trim();
            let path = match path.strip_prefix('~') {
                Some("") => home.to_owned(),
                Some(r) if r.starts_with('/') => home.join(&r[1..]),
                _ => path.into(),
            };
            path.is_absolute().then(|| (name.trim().to_owned(), path))
        })
        .collect()
}

pub fn add(dir: &Path) -> io::Result<()> {
    let path = dir
        .to_str()
        .filter(|s| !s.contains('\n') && s.trim() == *s)
        .ok_or_else(|| io::Error::other("this path cannot be saved"))?;
    let name = dir.file_name().map_or("/".into(), |n| n.to_string_lossy().replace('=', "-"));
    let name = if name.starts_with('#') { format!("_{name}") } else { name };
    let f = file().ok_or_else(|| io::Error::other("HOME is not set"))?;
    let mut lead = String::new();
    if !f.exists() {
        fs::create_dir_all(f.parent().unwrap())?;
        lead.push_str("Home = ~\n");
    }
    let mut f = OpenOptions::new().read(true).append(true).create(true).open(f)?;
    if f.metadata()?.len() > 0 {
        let mut last = [0];
        f.seek(SeekFrom::End(-1))?;
        f.read_exact(&mut last)?;
        if last != *b"\n" {
            lead.push('\n');
        }
    }
    writeln!(f, "{lead}{name} = {path}")
}

/// ネットワーク上のファイルシステムか。サーバーの応答を待つことがあるので UI スレッドでは呼ばない。
pub fn is_remote(path: &Path) -> bool {
    let Ok(path) = fs::canonicalize(path) else { return false };
    fs::read("/proc/self/mountinfo").is_ok_and(|m| {
        fs_type(&m, &path).is_some_and(|t| {
            ["cifs", "smb3", "nfs", "nfs4", "fuse.sshfs", "fuse.rclone"].contains(&t.as_str())
        })
    })
}

/// path 自身かその中にあるマウントポイント。
pub fn mount_inside(path: &Path) -> io::Result<Option<PathBuf>> {
    // リンク自体の操作はリンク先に影響しない
    if !fs::symlink_metadata(path)?.is_dir() {
        return Ok(None);
    }
    let path = fs::canonicalize(path)?;
    Ok(find_inside(&fs::read("/proc/self/mountinfo").unwrap_or_default(), &path))
}

/// 全てのマウントポイント。
pub fn mount_points() -> Vec<PathBuf> {
    parse_points(&fs::read("/proc/self/mountinfo").unwrap_or_default()).collect()
}

fn parse_points(mountinfo: &[u8]) -> impl Iterator<Item = PathBuf> + '_ {
    mountinfo
        .split(|&b| b == b'\n')
        .filter_map(|l| l.split(|&b| b == b' ').nth(4))
        .map(unescape_octal)
}

fn find_inside(mountinfo: &[u8], path: &Path) -> Option<PathBuf> {
    parse_points(mountinfo).find(|m| m.starts_with(path))
}

/// パスを含む最も深いマウントの種類。同じ場所に重なる場合は後のものが有効。
fn fs_type(mountinfo: &[u8], path: &Path) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for line in mountinfo.split(|&b| b == b'\n') {
        let mut f = line.split(|&b| b == b' ');
        let Some(mp) = f.nth(4).map(unescape_octal) else { continue };
        let Some(ty) = f.skip_while(|f| *f != b"-").nth(1) else { continue };
        let depth = mp.components().count();
        if path.starts_with(&mp) && best.as_ref().is_none_or(|b| depth >= b.0) {
            best = Some((depth, String::from_utf8_lossy(ty).into_owned()));
        }
    }
    best.map(|b| b.1)
}

/// mountinfo では空白などが \040 の形で書かれる。
fn unescape_octal(s: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let oct = (s[i] == b'\\')
            .then(|| s.get(i + 1..i + 4))
            .flatten()
            .and_then(|o| std::str::from_utf8(o).ok())
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        out.push(oct.unwrap_or(s[i]));
        i += if oct.is_some() { 4 } else { 1 };
    }
    std::ffi::OsString::from_vec(out).into()
}

pub fn short(path: &Path) -> String {
    match home().and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(r) if r.as_os_str().as_bytes().is_empty() => "~".into(),
        Some(r) => format!("~/{}", r.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_places() {
        let v = parse("# c\nHome = ~\n nas= /mnt/nas \nbad\nx = rel\nd = ~/a b\n", Path::new("/h"));
        let v: Vec<_> = v.iter().map(|(n, p)| (n.as_str(), p.to_str().unwrap())).collect();
        assert_eq!(v, [("Home", "/h"), ("nas", "/mnt/nas"), ("d", "/h/a b")]);
    }

    #[test]
    fn finds_mount_type() {
        let m = b"1 0 8:1 / / rw shared:1 - ext4 /dev/a rw\n\
            2 1 0:5 / /mnt/nas rw shared:2 - autofs systemd-1 rw\n\
            3 2 0:6 / /mnt/nas rw shared:3 master:1 - cifs //h/s rw\n\
            4 1 0:7 / /mnt/a\\040b rw - nfs4 h:/ rw\n";
        let t = |p| fs_type(m, Path::new(p)).unwrap();
        assert_eq!(t("/mnt/nas/x"), "cifs");
        assert_eq!(t("/mnt/nas2"), "ext4");
        assert_eq!(t("/mnt/a b/c"), "nfs4");
        let i = |p| find_inside(m, Path::new(p));
        assert_eq!(i("/mnt").unwrap(), Path::new("/mnt/nas"));
        assert!(i("/mnt/nas").is_some());
        assert!(i("/mnt/nas/x").is_none() && i("/mnt/na").is_none());
    }
}
