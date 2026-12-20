//! 描画。1 行を 1 つの文字列として組み立て、前回と異なる行だけを出力する。

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::sync::atomic::Ordering::Relaxed;

use unicode_width::UnicodeWidthChar;

use crate::app::{App, Ask, Find, Menu, Mode, Prompt, PromptKind};
use crate::listing::{Entry, Preview, Sort};
use crate::ops::{items, local_time};
use crate::places::short;

// 端末の配色に従うよう、16 色だけを使う
const RESET: &str = "\x1b[0m";
const DIR: &str = "\x1b[1;34m";
const LINK: &str = "\x1b[36m";
const EXEC: &str = "\x1b[32m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const MARK: &str = "\x1b[1;33m";
const ERR: &str = "\x1b[1;31m";
const REV: &str = "\x1b[7m";

const HELP: &[&str] = &[
    "Navigation",
    "  j k Up Down    move              h Left BS   parent directory",
    "  l Right        open dir / menu   Enter       open",
    "  g G            top / bottom      ~           home",
    "  Ctrl-d Ctrl-u  half page         b           places",
    "Files",
    "  m              action menu       Space       select",
    "  y / x          copy / cut        v           invert selection",
    "  p              paste             r           rename",
    "  d              trash             u           undo trash",
    "  D              delete forever    a           create (end with / for dir)",
    "  Ctrl-c         cancel running operation",
    "View",
    "  /              filter, or go to a path such as ~/Downloads (Tab: complete)",
    "  f              find in subfolders (Enter: go there)",
    "  Esc            clear filter and selection",
    "  .              hidden files      s / S       sort menu / reverse",
    "  R              reload",
    "Other",
    "  e              open in editor    o           open in external app",
    "  !              shell             q           quit",
];

#[derive(Default)]
pub struct Screen {
    prev: Vec<String>,
    size: (u16, u16),
    /// 画面に出ている Sixel 画像の番号
    image: Option<u64>,
}

impl Screen {
    pub fn invalidate(&mut self) {
        self.prev.clear();
    }

    pub fn draw(&mut self, app: &mut App, size: (u16, u16)) -> io::Result<()> {
        let full = self.size != size || self.prev.is_empty();
        self.size = size;
        let (w, h) = (size.0 as usize, size.1 as usize);
        let (rows, cursor) = render(app, w, h);
        let (pw, cw) = panes(w);
        let x = pw + cw + 1;
        let sixel = match &app.preview {
            Preview::Sixel { id, data } if x < w && h >= 3 && !matches!(app.mode, Mode::Help) => {
                Some((*id, data))
            }
            _ => None,
        };
        let image = sixel.map(|s| s.0);
        let image_changed = full || image != self.image;
        self.image = image;

        let mut out = String::from("\x1b[?2026h\x1b[?25l");
        if full {
            out.push_str("\x1b[0m\x1b[2J");
        }
        let mut dirty = full;
        // tmux は変更のあった行を行末まで描き直すので、重なる画像も送り直す必要がある
        let tmux = std::env::var_os("TMUX").is_some();
        let mut send_image = image_changed;
        for (y, r) in rows.iter().enumerate() {
            let body = y > 0 && y + 1 < h;
            if image_changed && body || full || self.prev.get(y) != Some(r) {
                let _ = write!(out, "\x1b[{};1H\x1b[0m", y + 1);
                if body && image.is_some() && !image_changed {
                    // 行全体を消すと表示中の画像も消えるので、左側だけを空白で塗る
                    let _ = write!(out, "{:1$}\r", "", x - 1);
                } else {
                    out.push_str("\x1b[K");
                }
                out.push_str(r);
                out.push_str(RESET);
                dirty = true;
                send_image |= tmux && body;
            }
        }
        if let Some((x, y)) = cursor {
            // IME の変換位置が合うよう、実カーソルを入力位置に置く
            let _ = write!(out, "\x1b[{};{}H\x1b[?25h", y + 1, x + 1);
            dirty = true;
        }
        out.push_str("\x1b[?2026l");
        // 同期更新の中で送ると、tmux が更新の終了時に文字だけを描き直して画像を消す
        if let Some((_, data)) = sixel.filter(|_| send_image) {
            let _ = write!(out, "\x1b[2;{}H{data}", x + 1);
            if let Some((x, y)) = cursor {
                let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
            }
        }
        self.prev = rows;
        if dirty {
            let mut o = io::stdout().lock();
            o.write_all(out.as_bytes())?;
            o.flush()?;
        }
        Ok(())
    }
}

fn width(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// 制御文字を無害化する (エスケープシーケンスを含む名前や内容への対策)。
fn safe(c: char) -> char {
    match c {
        // 表示の向きを変え、拡張子などを偽装できる文字と、行を区切る文字
        '\u{200e}' | '\u{200f}' | '\u{61c}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
            '\u{fffd}'
        }
        c if c.is_control() => '\u{fffd}',
        c => c,
    }
}

/// ちょうど幅 w になるよう切り詰め・空白埋めして追加する。
fn fit(out: &mut String, s: &str, w: usize) {
    let start = out.len();
    let mut used = 0;
    // 省略記号を置ける最後の位置
    let mut cut = (start, 0);
    for c in s.chars().map(safe) {
        let cw = width(c);
        if used + cw > w {
            out.truncate(cut.0);
            used = cut.1;
            if w > 0 {
                out.push('…');
                used += 1;
            }
            break;
        }
        out.push(c);
        used += cw;
        if used < w {
            cut = (out.len(), used);
        }
    }
    out.extend(std::iter::repeat_n(' ', w - used));
}

fn text_width(s: &str) -> usize {
    s.chars().map(|c| width(safe(c))).sum()
}

pub fn human(n: u64) -> String {
    if n < 1024 {
        return format!("{n}B");
    }
    let mut f = n as f64;
    let mut u = 0;
    while f >= 1023.95 && u < 6 {
        f /= 1024.0;
        u += 1;
    }
    format!("{f:.1}{}", ["B", "K", "M", "G", "T", "P", "E"][u])
}

#[allow(clippy::unnecessary_cast)] // mode_t の幅は OS によって異なる
fn perms(mode: u32) -> String {
    let t = match mode & libc::S_IFMT as u32 {
        x if x == libc::S_IFDIR as u32 => 'd',
        x if x == libc::S_IFLNK as u32 => 'l',
        x if x == libc::S_IFIFO as u32 => 'p',
        x if x == libc::S_IFSOCK as u32 => 's',
        x if x == libc::S_IFCHR as u32 => 'c',
        x if x == libc::S_IFBLK as u32 => 'b',
        _ => '-',
    };
    let mut s = String::from(t);
    for i in (0..9).rev() {
        s.push(if mode >> i & 1 == 1 { ['x', 'w', 'r'][i % 3] } else { '-' });
    }
    s
}

fn color(e: &Entry) -> &'static str {
    if e.is_dir {
        DIR
    } else if e.is_link {
        LINK
    } else if e.meta.is_some_and(|m| m.mode & 0o111 != 0) {
        EXEC
    } else {
        ""
    }
}

fn entry_row(out: &mut String, e: &Entry, w: usize, hl: bool, marked: bool, size: bool) {
    if w < 3 {
        return;
    }
    out.push_str(if marked { MARK } else { "" });
    out.push(if marked { '▌' } else { ' ' });
    out.push_str(RESET);
    out.push_str(if marked { MARK } else { color(e) });
    if hl {
        out.push_str(REV);
    }
    let mut name = e.name.to_string_lossy().into_owned();
    if e.is_dir {
        name.push('/');
    }
    let size_w = if size && w >= 24 { 8 } else { 0 };
    fit(out, &name, w - 1 - size_w);
    if size_w > 0 {
        let s = match e.meta {
            Some(m) if !e.is_dir => human(m.size),
            _ => String::new(),
        };
        let _ = write!(out, "{s:>7} ");
    }
    out.push_str(RESET);
}

/// 親ペインと現在ペインの幅。残りがプレビューになる。
fn panes(w: usize) -> (usize, usize) {
    match w {
        0..50 => (0, w),
        50..90 => (0, w / 2),
        _ => (w / 5, w * 2 / 5),
    }
}

/// プレビュー欄の桁数と行数。
pub fn preview_area((w, h): (u16, u16)) -> (usize, usize) {
    let (pw, cw) = panes(w as usize);
    ((w as usize).saturating_sub(pw + cw + 1), (h as usize).saturating_sub(2))
}

type Cursor = Option<(usize, usize)>;

fn render(app: &mut App, w: usize, h: usize) -> (Vec<String>, Cursor) {
    let mut rows = vec![String::new(); h];
    if w < 10 || h < 3 {
        return (rows, None);
    }
    let body = h - 2;
    app.rows = body;
    scroll(app, body);

    header(app, &mut rows[0], w);
    if matches!(app.mode, Mode::Help) {
        for (row, l) in rows[1..=body].iter_mut().zip(HELP) {
            if !l.starts_with(' ') {
                row.push_str(BOLD);
            }
            fit(row, l, w);
        }
        fit(&mut rows[h - 1], "Press any key to return", w);
        return (rows, None);
    }

    let (pw, cw) = panes(w);
    if let Some(f) = &mut app.find {
        find_pane(f, &mut rows[1..=body], pw + cw);
    } else {
        parent_pane(app, &mut rows[1..=body], pw);
        current_pane(app, &mut rows[1..=body], pw, cw);
    }
    if let Mode::Prompt(p) = &app.mode
        && (p.is_path() || p.cand.is_some())
    {
        cands_popup(p, &mut rows[1..=body], pw + cw);
    }
    if cw < w {
        preview_pane(app, &mut rows[1..=body], pw + cw + 1, w - pw - cw - 1);
    }
    if let Mode::Menu(m) = &app.mode {
        menu_popup(m, &mut rows[1..=body], app.cur - app.off, pw, cw);
    }
    let cursor = footer(app, &mut rows[h - 1], w).map(|x| (x, h - 1));
    (rows, cursor)
}

/// 検索結果。名前の後に、それがあるフォルダを添える。
fn find_pane(f: &mut Find, rows: &mut [String], w: usize) {
    f.off = f.off.min(f.sel).max((f.sel + 1).saturating_sub(rows.len()));
    let hits = &f.found.hits[f.off.min(f.found.hits.len())..];
    for (i, (row, h)) in rows.iter_mut().zip(hits).enumerate() {
        let mut name = h.rel.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if h.is_dir {
            name.push('/');
        }
        let dir = h.rel.parent().map(|p| p.to_string_lossy()).unwrap_or_default();
        let rev = if f.off + i == f.sel { REV } else { "" };
        let nw = text_width(&name).min(w - 1);
        row.push(' ');
        row.push_str(if h.is_dir { DIR } else { "" });
        row.push_str(rev);
        fit(row, &name, nw);
        row.push_str(RESET);
        row.push_str(DIM);
        row.push_str(rev);
        fit(row, &format!("  {dir}"), w - 1 - nw);
        row.push_str(RESET);
    }
}

/// パスの補完候補。入力行のすぐ上に重ねる。
fn cands_popup(p: &Prompt, rows: &mut [String], w: usize) {
    let shown = p.cands.len().min(10).min(rows.len());
    let first = p.cand.map_or(0, |i| (i + 1).saturating_sub(shown));
    let top = rows.len() - shown;
    let bw = 50.min(w);
    for (i, (row, c)) in rows[top..].iter_mut().zip(&p.cands[first..]).enumerate() {
        let name = &c[c.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1)..];
        col(row, 0);
        row.push_str(RESET);
        row.push_str(MARK);
        row.push('│');
        row.push_str(RESET);
        row.push_str(if name.ends_with('/') { DIR } else { "" });
        if p.cand == Some(first + i) {
            row.push_str(REV);
        }
        let more = i + 1 == shown && first + shown < p.cands.len();
        let tail = if more { format!(" +{} ", p.cands.len() - first - shown) } else { String::new() };
        let tw = text_width(&tail);
        fit(row, &format!(" {name}"), bw.saturating_sub(1 + tw));
        row.push_str(&tail);
        row.push_str(RESET);
    }
}

fn scroll(app: &mut App, body: usize) {
    let margin = 3.min((body - 1) / 2);
    let max = app.view.len().saturating_sub(body);
    app.off = app
        .off
        .min(app.cur.saturating_sub(margin))
        .max((app.cur + margin + 1).saturating_sub(body))
        .min(max);
}

fn header(app: &App, row: &mut String, w: usize) {
    let mut path = short(&app.cwd);
    if let Some(p) = &app.pick {
        let verb = if p.cut { "Move" } else { "Copy" };
        path = format!("{verb} {} to: {path}", items(p.srcs.len()));
        row.push_str(MARK);
    }
    if !app.filter.is_empty() {
        let _ = write!(path, "  [/{}]", app.filter);
    }
    row.push_str(BOLD);
    fit(row, &path, w);
}

/// 現在ペインの右端、カーソル行の下 (入らなければ上) に重ねる。
/// プレビュー欄にかけないのは、表示中の画像を壊さないため。
fn menu_popup(m: &Menu, rows: &mut [String], line: usize, x: usize, w: usize) {
    let inner = 28.min(w.saturating_sub(2));
    // 項目が多く入りきらないときは、選択位置に合わせて送る
    let shown = m.items.len().min(rows.len().saturating_sub(2));
    let first = (m.sel + 1).saturating_sub(shown);
    let height = shown + 2;
    let top = if line + 1 + height <= rows.len() {
        line + 1
    } else {
        line.saturating_sub(height).min(rows.len().saturating_sub(height))
    };
    let left = x + w - inner - 2;
    let mut lines = vec![];
    let mut t = String::new();
    let tw = text_width(&m.title).min(inner.saturating_sub(2));
    fit(&mut t, &m.title, tw);
    lines.push(format!("┌ {t} {}┐", "─".repeat(inner.saturating_sub(tw + 2))));
    for (i, (key, label)) in m.items.iter().enumerate().skip(first).take(shown) {
        let mut s = String::new();
        fit(&mut s, &format!(" {key}  {label}"), inner);
        let hl = if i == m.sel { REV } else { "" };
        lines.push(format!("│{hl}{s}{RESET}│"));
    }
    lines.push(format!("└{}┘", "─".repeat(inner)));
    for (row, l) in rows.iter_mut().skip(top).zip(lines) {
        col(row, left);
        row.push_str(RESET);
        row.push_str(&l);
    }
}

/// 文字幅の解釈が端末と食い違っても列が崩れないよう、絶対位置に移動する。
fn col(row: &mut String, x: usize) {
    let _ = write!(row, "\x1b[{}G", x + 1);
}

fn parent_pane(app: &App, rows: &mut [String], w: usize) {
    if w == 0 {
        return;
    }
    let name = app.cwd.file_name();
    let pos = app.parent.iter().position(|e| Some(e.name.as_os_str()) == name);
    let off = pos
        .unwrap_or(0)
        .saturating_sub(rows.len() / 2)
        .min(app.parent.len().saturating_sub(rows.len()));
    for (i, (row, e)) in rows.iter_mut().zip(&app.parent[off..]).enumerate() {
        entry_row(row, e, w - 1, Some(off + i) == pos, false, false);
    }
}

fn current_pane(app: &mut App, rows: &mut [String], x: usize, w: usize) {
    let note = match &app.error {
        Some(e) => Some((ERR, e.as_str())),
        None if app.loading && app.entries.is_empty() => Some((DIM, "Loading…")),
        None if app.view.is_empty() && !app.filter.is_empty() => Some((DIM, "No matches")),
        None if app.view.is_empty() => Some((DIM, "(empty)")),
        None => None,
    };
    if let Some((style, s)) = note {
        col(&mut rows[0], x);
        rows[0].push_str(style);
        rows[0].push(' ');
        fit(&mut rows[0], s, w - 1);
        rows[0].push_str(RESET);
    }
    for (i, row) in rows.iter_mut().enumerate() {
        let Some(&idx) = app.view.get(app.off + i) else { break };
        let e = &mut app.entries[idx];
        e.load_meta(&app.cwd);
        col(row, x);
        entry_row(row, e, w, app.off + i == app.cur, app.selected.contains(&e.name), true);
    }
}

fn preview_pane(app: &App, rows: &mut [String], x: usize, w: usize) {
    match &app.preview {
        Preview::Empty | Preview::Sixel { .. } => {}
        Preview::Info(s) => {
            col(&mut rows[0], x);
            rows[0].push_str(DIM);
            fit(&mut rows[0], s, w);
        }
        Preview::Dir(v) => {
            for (row, e) in rows.iter_mut().zip(v) {
                col(row, x);
                entry_row(row, e, w, false, false, false);
            }
        }
        Preview::Image(v) => {
            for (row, l) in rows.iter_mut().zip(v) {
                col(row, x);
                row.push_str(l);
            }
        }
        Preview::Text(v) => {
            for (row, l) in rows.iter_mut().zip(v) {
                col(row, x);
                fit(row, l, w);
            }
        }
    }
}

/// 戻り値は入力カーソルの桁位置。
fn footer(app: &mut App, row: &mut String, w: usize) -> Option<usize> {
    match &app.mode {
        Mode::Prompt(p) => {
            let label = match p.kind {
                PromptKind::Filter if p.is_path() => "Go to: ",
                PromptKind::Filter => "/",
                PromptKind::Find => "Find: ",
                PromptKind::Rename => "Rename: ",
                PromptKind::Create => "Create: ",
            };
            let lw = text_width(label);
            let status = app.find.as_ref().map_or(String::new(), |f| {
                let r = &f.found;
                let more = if r.truncated { "+" } else { "" };
                let state = if f.searching() { "  searching…" } else { "" };
                format!("  {} of {}{more}{state}", r.total, r.scanned)
            });
            let sw = text_width(&status);
            let sw = if lw + sw + 10 < w { sw } else { 0 };
            let avail = w.saturating_sub(lw + 1 + sw).max(1);
            // カーソルが収まるように左側を送る
            let (mut start, mut used) = (p.pos, 0);
            for (i, c) in p.text[..p.pos].char_indices().rev() {
                used += width(safe(c));
                if used >= avail {
                    break;
                }
                start = i;
            }
            row.push_str(BOLD);
            row.push_str(label);
            row.push_str(RESET);
            let guide = match p.kind {
                PromptKind::Filter => "filter this folder, or type a path such as ~/Downloads (Tab: complete)",
                PromptKind::Find => "name to look for in subfolders",
                _ => "",
            };
            if p.text.is_empty() && !guide.is_empty() {
                row.push(' ');
                row.push_str(DIM);
                fit(row, guide, avail - 1);
                row.push_str(RESET);
            } else {
                fit(row, &p.text[start..], avail);
            }
            if sw > 0 {
                row.push_str(DIM);
                row.push_str(&status);
            }
            return Some((lw + text_width(&p.text[start..p.pos])).min(w - 1));
        }
        Mode::Confirm(a) => {
            let s = match a {
                Ask::Delete(v) if v.len() == 1 => format!(
                    "Delete forever? This cannot be undone [y/N]: {}",
                    v[0].file_name().unwrap_or_default().to_string_lossy()
                ),
                Ask::Delete(v) => {
                    format!("Delete {} forever? This cannot be undone [y/N]", items(v.len()))
                }
                Ask::Quit => "Operation in progress. Cancel it and quit? [y/N]".into(),
            };
            row.push_str(ERR);
            fit(row, &s, w);
            return None;
        }
        _ => {}
    }

    let mut right = String::new();
    if app.jobs > 0 {
        let (done, total) =
            (app.progress.bytes.load(Relaxed), app.progress.total.load(Relaxed));
        if total > 0 {
            let pct = (done as u128 * 100 / total as u128).min(100);
            let _ = write!(right, "{pct}% {}/{}  ", human(done), human(total));
        } else {
            let _ = write!(right, "working {}  ", human(done));
        }
    }
    if app.opts.sort != Sort::Name || app.opts.reverse {
        let rev = if app.opts.reverse { " (rev)" } else { "" };
        let _ = write!(right, "sort:{}{rev}  ", app.opts.sort.label());
    }
    if let Some((v, cut)) = &app.clip {
        let _ = write!(right, "{}:{}  ", if *cut { "cut" } else { "copy" }, v.len());
    }
    if !app.selected.is_empty() {
        let _ = write!(right, "selected:{}  ", app.selected.len());
    }
    let _ = write!(right, "{}/{}", (app.cur + 1).min(app.view.len()), app.view.len());
    let rw = text_width(&right);

    let (style, left) = match &app.msg {
        Some((m, true)) => (ERR, m.clone()),
        Some((m, false)) => ("", m.clone()),
        None if app.pick.is_some() => {
            (MARK, "Enter: place here  Right: open dir  Left: up  a: new  Esc: cancel".into())
        }
        None => (DIM, describe(app)),
    };
    row.push_str(style);
    if rw + 2 > w {
        fit(row, &left, w);
    } else {
        let avail = w - rw - 1;
        let lw = text_width(&left);
        if lw + 3 < avail && app.pick.is_none() {
            fit(row, &left, lw);
            row.push_str(RESET);
            row.push_str("   ");
            hints(app, row, avail - lw - 3);
        } else {
            fit(row, &left, avail);
        }
        row.push_str(RESET);
        row.push(' ');
        row.push_str(&right);
    }
    None
}

/// 主なキーの案内。幅に入る分だけ、重要な順に並べる。
fn hints(app: &App, row: &mut String, w: usize) {
    const HELP: (&str, &str) = ("?", "help");
    let mut keys = vec![
        ("s", "sort"),
        (".", if app.opts.hidden { "hide dotfiles" } else { "show dotfiles" }),
        ("/", "filter/go"),
        ("f", "find"),
        ("m", "menu"),
        ("b", "places"),
        ("y", "copy"),
        ("x", "cut"),
        ("d", if app.remote { "delete" } else { "trash" }),
        ("r", "rename"),
        ("a", "new"),
        ("q", "quit"),
    ];
    if app.clip.is_some() {
        keys.insert(0, ("p", "paste"));
    }
    if !app.selected.is_empty() || !app.filter.is_empty() {
        keys.insert(0, ("Esc", "clear"));
    }
    let len = |(k, d): (&str, &str)| k.len() + 1 + d.len();
    // ヘルプの案内は常に残し、残りの幅に他のキーを詰める
    let mut left = w;
    if len(HELP) <= left {
        left -= len(HELP);
        let fits = keys.iter().take_while(|&&k| {
            let ok = len(k) + 2 <= left;
            if ok {
                left -= len(k) + 2;
            }
            ok
        });
        for (k, d) in fits.copied().chain([HELP]) {
            let end = if k == HELP.0 { "" } else { "  " };
            let _ = write!(row, "{BOLD}{k}{RESET} {DIM}{d}{RESET}{end}");
        }
    }
    row.extend(std::iter::repeat_n(' ', left));
}

fn describe(app: &App) -> String {
    let Some(e) = app.current() else { return "?: help".into() };
    let Some(m) = e.meta else { return String::new() };
    let t = local_time(m.mtime);
    let mut s = format!(
        "{} {} {:04}-{:02}-{:02} {:02}:{:02}",
        perms(m.mode),
        human(m.size),
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min
    );
    if e.is_link
        && let Ok(l) = fs::read_link(app.cwd.join(&e.name))
    {
        let _ = write!(s, " -> {}", l.display());
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(s: &str, w: usize) -> String {
        let mut o = String::new();
        fit(&mut o, s, w);
        o
    }

    #[test]
    fn fit_is_exact() {
        assert_eq!(f("abc", 5), "abc  ");
        assert_eq!(f("abcdef", 4), "abc…");
        assert_eq!(f("日本語", 6), "日本語");
        assert_eq!(f("日本語", 5), "日本…");
        assert_eq!(f("日本語", 4), "日… ");
        assert_eq!(f("abc", 0), "");
        assert_eq!(f("a\x1b[2J", 9), "a\u{fffd}[2J    ");
        for w in 0..12 {
            assert_eq!(text_width(&f("aあbいcうdえ", w)), w);
        }
    }

    #[test]
    fn sizes() {
        assert_eq!(human(1023), "1023B");
        assert_eq!(human(1536), "1.5K");
        assert_eq!(human(1 << 20), "1.0M");
    }
}
