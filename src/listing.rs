//! ディレクトリの読み込み・ソートと、バックグラウンドワーカー。

use std::cmp::Ordering;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::ops::open_regular;
use crate::places::is_remote;
use crate::sandbox;

#[derive(Clone, Copy)]
pub struct Meta {
    pub mode: u32,
    pub size: u64,
    pub mtime: i64,
}

pub struct Entry {
    pub name: OsString,
    pub is_dir: bool,
    pub is_link: bool,
    /// 表示される行、またはソートに必要なときだけ取得する。
    pub meta: Option<Meta>,
}

impl From<&fs::Metadata> for Meta {
    fn from(m: &fs::Metadata) -> Self {
        Meta { mode: m.mode(), size: m.size(), mtime: m.mtime() }
    }
}

impl Entry {
    pub fn load_meta(&mut self, dir: &Path) -> Meta {
        if let Some(m) = self.meta {
            return m;
        }
        let p = dir.join(&self.name);
        // リンクは参照先を優先し、切れていればリンク自身を見る
        let m = fs::metadata(&p)
            .or_else(|_| fs::symlink_metadata(&p))
            .map(|m| Meta::from(&m))
            .unwrap_or(Meta { mode: 0, size: 0, mtime: 0 });
        self.meta = Some(m);
        m
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Sort {
    Name,
    Size,
    Time,
    Ext,
}

impl Sort {
    pub fn label(self) -> &'static str {
        match self {
            Sort::Name => "name",
            Sort::Size => "size",
            Sort::Time => "modified",
            Sort::Ext => "extension",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Opts {
    pub hidden: bool,
    pub sort: Sort,
    pub reverse: bool,
}

/// 大文字小文字を無視し、数字の並びは数値として比較する (file2 < file10)。
pub fn natural_cmp(a: &[u8], b: &[u8]) -> Ordering {
    fn digits(s: &[u8]) -> (&[u8], usize) {
        let end = s.iter().position(|c| !c.is_ascii_digit()).unwrap_or(s.len());
        let zeros = s[..end].iter().take_while(|&&c| c == b'0').count();
        (&s[zeros..end], end)
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (x, xe) = digits(&a[i..]);
            let (y, ye) = digits(&b[j..]);
            match x.len().cmp(&y.len()).then_with(|| x.cmp(y)) {
                Ordering::Equal => {}
                o => return o,
            }
            i += xe;
            j += ye;
        } else {
            match a[i].to_ascii_lowercase().cmp(&b[j].to_ascii_lowercase()) {
                Ordering::Equal => {}
                o => return o,
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j)).then_with(|| a.cmp(b))
}

pub fn list_dir(dir: &Path, opts: Opts) -> io::Result<Vec<Entry>> {
    let mut v = Vec::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        if !opts.hidden && name.as_bytes().first() == Some(&b'.') {
            continue;
        }
        // d_type で判別できるため、通常のファイルでは stat が発生しない
        let Ok(ft) = e.file_type() else { continue };
        let is_link = ft.is_symlink();
        // リンク先は応答しないサーバーかもしれないので、描画中に調べ直さなくて済むよう残しておく
        let target = if is_link {
            fs::metadata(e.path()).or_else(|_| fs::symlink_metadata(e.path())).ok()
        } else {
            None
        };
        let is_dir = ft.is_dir() || target.as_ref().is_some_and(|m| m.is_dir());
        v.push(Entry { name, is_dir, is_link, meta: target.as_ref().map(Meta::from) });
    }
    v.shrink_to_fit();
    // リモートでは描画中に通信が発生しないよう、ここで全て取得しておく
    if matches!(opts.sort, Sort::Size | Sort::Time) || is_remote(dir) {
        for e in &mut v {
            e.load_meta(dir);
        }
    }
    v.sort_unstable_by(|a, b| {
        let by_name = || natural_cmp(a.name.as_bytes(), b.name.as_bytes());
        let o = match opts.sort {
            Sort::Name => by_name(),
            // サイズと日時は「大きい順・新しい順」が既定
            // ディレクトリのサイズには意味がないので名前順にする
            Sort::Size if a.is_dir && b.is_dir => by_name(),
            Sort::Size => b.meta.map(|m| m.size).cmp(&a.meta.map(|m| m.size)).then_with(by_name),
            Sort::Time => b.meta.map(|m| m.mtime).cmp(&a.meta.map(|m| m.mtime)).then_with(by_name),
            Sort::Ext => Path::new(&a.name)
                .extension()
                .cmp(&Path::new(&b.name).extension())
                .then_with(by_name),
        };
        b.is_dir.cmp(&a.is_dir).then(if opts.reverse { o.reverse() } else { o })
    });
    Ok(v)
}

pub type Stamp = (i64, i64);

/// 外部からの変更検知に使うディレクトリの更新時刻。
pub fn stamp(dir: &Path) -> Option<Stamp> {
    fs::metadata(dir).ok().map(|m| (m.mtime(), m.mtime_nsec()))
}

pub enum Preview {
    Empty,
    Dir(Vec<Entry>),
    Text(Vec<String>),
    /// chafa の出力。色指定以外の制御文字は除去済み
    Image(Vec<String>),
    /// Sixel の DCS シーケンス。id は再出力の要否の判定に使う
    Sixel { id: u64, data: String },
    Info(String),
}

pub enum Msg {
    Dir { id: u64, remote: bool, stamp: Option<Stamp>, result: io::Result<Vec<Entry>> },
    Parent { id: u64, entries: Vec<Entry> },
    Preview { id: u64, preview: Preview },
    Job(crate::ops::Done),
    Found(crate::find::Found),
    /// 入力 (text) に対する補完候補
    Candidates { id: u64, text: String, items: Vec<String> },
    /// 入力されたパスへの移動
    Goto { id: u64, result: Result<(PathBuf, Option<OsString>), String> },
    /// 切り離して起動したアプリが起動できなかった
    LaunchFailed(String),
}

pub struct DirReq {
    pub id: u64,
    pub path: PathBuf,
    pub opts: Opts,
}

/// 画像の変換に必要なプレビュー欄の情報。
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Area {
    pub cols: usize,
    pub rows: usize,
    /// 1 文字分のピクセル数。不明なら 0
    pub cell: (u16, u16),
    pub sixel: bool,
}

pub struct PreviewReq {
    pub id: u64,
    pub path: PathBuf,
    pub opts: Opts,
    pub lines: usize,
    pub area: Area,
}

/// 溜まった要求のうち最新のものだけを返す。
fn latest<T>(rx: &Receiver<T>) -> Option<T> {
    let first = rx.recv().ok()?;
    Some(rx.try_iter().last().unwrap_or(first))
}

pub fn dir_worker(rx: Receiver<DirReq>, tx: Sender<Msg>) {
    while let Some(DirReq { id, path, opts }) = latest(&rx) {
        let stamp = stamp(&path);
        let result = list_dir(&path, opts);
        if tx.send(Msg::Dir { id, remote: is_remote(&path), stamp, result }).is_err() {
            return;
        }
        let entries = path.parent().and_then(|p| list_dir(p, opts).ok()).unwrap_or_default();
        if tx.send(Msg::Parent { id, entries }).is_err() {
            return;
        }
    }
}

/// newest は最新の要求番号。追い越された画像変換を打ち切るために使う。
pub fn preview_worker(rx: Receiver<PreviewReq>, tx: Sender<Msg>, newest: Arc<AtomicU64>) {
    while let Some(r) = latest(&rx) {
        let preview = make_preview(&r, &newest).unwrap_or_else(|e| Preview::Info(e.to_string()));
        if tx.send(Msg::Preview { id: r.id, preview }).is_err() {
            return;
        }
    }
}

fn make_preview(r: &PreviewReq, newest: &AtomicU64) -> io::Result<Preview> {
    let md = fs::metadata(&r.path)?;
    if md.is_dir() {
        let mut v = list_dir(&r.path, r.opts)?;
        if v.is_empty() {
            return Ok(Preview::Info("(empty directory)".into()));
        }
        // 巨大なフォルダでも、表示する分だけを保持する
        v.truncate(r.lines);
        v.shrink_to_fit();
        return Ok(Preview::Dir(v));
    }
    // FIFO やデバイスを開くとブロックしうるので触らない
    if !md.is_file() {
        return Ok(Preview::Info("(special file)".into()));
    }
    if md.len() > 0 && is_image(&r.path) {
        return image(r, newest);
    }
    let buf = read_head(&r.path, 64 * 1024)?;
    if buf.is_empty() {
        return Ok(Preview::Info("(empty file)".into()));
    }
    if buf.contains(&0) {
        return Ok(Preview::Info("(binary)".into()));
    }
    let text = String::from_utf8_lossy(&buf);
    Ok(Preview::Text(
        text.lines()
            .take(r.lines)
            .map(|l| l.chars().take(500).collect::<String>().replace('\t', "    "))
            .collect(),
    ))
}

fn is_image(p: &Path) -> bool {
    const EXT: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "avif", "heic", "heif", "jxl",
        "qoi", "svg", "ico", "xwd",
    ];
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXT.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn image(r: &PreviewReq, newest: &AtomicU64) -> io::Result<Preview> {
    let Area { mut cols, mut rows, cell, sixel } = r.area;
    if cols == 0 || rows == 0 {
        return Ok(Preview::Empty);
    }
    let failed = || Ok(Preview::Info("(cannot display image)".into()));
    let sixel = sixel && cell.0 > 0 && cell.1 > 0;
    // tmux は 1 つのシーケンスが 1MiB (input-buffer-size の既定値) を超えると捨てる
    let limit = if std::env::var_os("TMUX").is_some() { 1_000_000 } else { 16_000_000 };
    for _ in 0..4 {
        let out = match run_chafa(r, newest, cols, rows, sixel) {
            Ok(Some(out)) => out,
            Ok(None) => return failed(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Preview::Info("(image: install chafa to preview)".into()));
            }
            Err(e) => return Err(e),
        };
        let text = String::from_utf8_lossy(&out);
        if !sixel {
            return Ok(Preview::Image(text.lines().take(rows).map(only_sgr).collect()));
        }
        let Some(data) = sixel_body(&text) else { return failed() };
        if data.len() <= limit {
            return Ok(Preview::Sixel { id: r.id, data: data.to_owned() });
        }
        // データ量はほぼ面積に比例するので、収まる大きさに縮めて作り直す
        let k = (limit as f64 / data.len() as f64).sqrt() * 0.95;
        cols = ((cols as f64 * k) as usize).max(1);
        rows = ((rows as f64 * k) as usize).max(1);
    }
    failed()
}

/// 変換に失敗したか、より新しい要求に追い越されたら None。
fn run_chafa(
    r: &PreviewReq,
    newest: &AtomicU64,
    cols: usize,
    rows: usize,
    sixel: bool,
) -> io::Result<Option<Vec<u8>>> {
    let truecolor =
        std::env::var("COLORTERM").is_ok_and(|v| v.contains("truecolor") || v.contains("24bit"));
    let size = format!("{cols}x{rows}");
    let mut args = vec!["--animate", "off", "--size", &size];
    if sixel {
        args.extend(["--format", "sixel"]);
    } else {
        // -O 0: 行をまたいで色の状態を引き継がない、単純な出力にする
        args.extend(["--format", "symbols", "--symbols", "block+border+space", "-O", "0"]);
        args.extend(["--colors", if truecolor { "full" } else { "256" }]);
    }
    let mut cmd = sandbox::command("chafa", &args, &r.path)?;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    // chafa は標準入力の端末から文字のピクセル数を得る。本物の端末を渡すと
    // 入力を横取りされうるので、大きさだけを設定した疑似端末を渡す。
    let pty = size_pty(r.area);
    if let Some((_, slave)) = &pty {
        cmd.stdin(slave.try_clone()?);
    }
    let mut child = cmd.spawn()?;
    let out = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.take(sandbox::MAX_OUTPUT).read_to_end(&mut b);
        b
    });
    let start = Instant::now();
    while !reader.is_finished() {
        if newest.load(Relaxed) != r.id || start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let ok = child.wait()?.success();
    let buf = reader.join().unwrap_or_default();
    Ok((ok && !buf.is_empty()).then_some(buf))
}

/// 指定した文字サイズを報告する疑似端末 (master, slave)。
fn size_pty(a: Area) -> Option<(OwnedFd, OwnedFd)> {
    if a.cell.0 == 0 || a.cell.1 == 0 {
        return None;
    }
    let (cols, rows) = (a.cols.min(1000) as u16, a.rows.min(1000) as u16);
    let ws = libc::winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: cols.saturating_mul(a.cell.0),
        ws_ypixel: rows.saturating_mul(a.cell.1),
    };
    let (mut m, mut s) = (-1, -1);
    // SAFETY: 成功時に返る 2 つの fd はここで所有権を得る。他の引数は NULL が許される
    unsafe {
        if libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), &ws) != 0 {
            return None;
        }
        // chafa 以外の子プロセスに引き継がせない
        libc::fcntl(m, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(s, libc::F_SETFD, libc::FD_CLOEXEC);
        Some((OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)))
    }
}

/// 出力から Sixel のシーケンス (ESC P ... ESC \\) だけを取り出す。
fn sixel_body(s: &str) -> Option<&str> {
    let s = &s[s.find("\x1bP")?..];
    let end = s[2..].find('\x1b')? + 2;
    let printable = s[2..end].bytes().all(|b| matches!(b, b' '..=b'~' | b'\n' | b'\r'));
    (printable && s[end..].starts_with("\x1b\\")).then(|| &s[..end + 2])
}

/// 色指定 (CSI ... m) だけを残し、他の制御シーケンスを取り除く。
fn only_sgr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.char_indices();
    while let Some((i, c)) = it.next() {
        if c == '\x1b' {
            if !s[i + 1..].starts_with('[') {
                continue;
            }
            it.next();
            if let Some((j, 'm')) = it.by_ref().find(|(_, c)| ('@'..='~').contains(c))
                // 途中に別の制御文字を紛れ込ませたものは通さない
                && s[i + 2..j].bytes().all(|b| matches!(b, b'0'..=b'9' | b';' | b':'))
            {
                out.push_str(&s[i..=j]);
            }
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn read_head(path: &Path, n: u64) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    open_regular(path, true)?.take(n).read_to_end(&mut buf)?;
    Ok(buf)
}

pub fn is_text(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
        && read_head(path, 4096).is_ok_and(|b| !b.contains(&0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_colors() {
        assert_eq!(only_sgr("\x1b[?25l\x1b[0m\x1b[38;2;1;2;3m▄\x1b[2Jx\x1b"), "\x1b[0m\x1b[38;2;1;2;3m▄x");
        assert_eq!(only_sgr("a\x1b[\u{90}mb\x1b[\x1b7mc\x1b[1\nmd"), "abcd");
    }

    #[test]
    fn extracts_sixel() {
        assert_eq!(sixel_body("\x1b[?25l\x1bPq#0~\x1b\\\x1b[?25h"), Some("\x1bPq#0~\x1b\\"));
        assert_eq!(sixel_body("\x1bPq#0~\x1b[2J\x1b\\"), None);
        assert_eq!(sixel_body("abc"), None);
    }

    /// 細工された名前や出力で落ちないこと、並び順に矛盾がないこと (矛盾があるとソートが異常終了しうる)
    #[test]
    fn survives_random_input() {
        let mut x = 12345u32;
        let mut rnd = |n: usize| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 16) as usize % n
        };
        let pick = ["\x1b", "[", "P", "\\", "m", "0", "1", "9", "a", "A", "é", "日", "\0", "\n", "\u{9b}"];
        let v: Vec<String> =
            (0..150).map(|_| (0..rnd(7)).map(|_| pick[rnd(pick.len())]).collect()).collect();
        for s in &v {
            assert!(!only_sgr(s).contains('\u{9b}'));
            let _ = sixel_body(s);
        }
        let c = |a: &String, b: &String| natural_cmp(a.as_bytes(), b.as_bytes());
        for a in &v {
            for b in &v {
                assert_eq!(c(a, b), c(b, a).reverse());
                assert_eq!(c(a, b).is_eq(), a == b);
                for d in &v {
                    assert!(!(c(a, b).is_lt() && c(b, d).is_lt()) || c(a, d).is_lt());
                }
            }
        }
    }

    #[test]
    fn natural_order() {
        let mut v = ["file10", "File2", "file1", "a", "file02", "file"];
        v.sort_by(|a, b| natural_cmp(a.as_bytes(), b.as_bytes()));
        assert_eq!(v, ["a", "file", "file1", "File2", "file02", "file10"]);
    }
}
