mod app;
mod complete;
mod find;
mod listing;
mod open;
mod ops;
mod places;
mod sandbox;
mod ui;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyEventKind};
use crossterm::terminal;

use app::{App, External};
use listing::Area;

const USAGE: &str = "\
Usage: gloomymanager [OPTIONS] [PATH]

  --cwd-file <FILE>  write the last directory to FILE on exit
  -h, --help         show this help
  -V, --version      show the version

Press ? inside gloomymanager for the key bindings.";

fn enter() -> io::Result<()> {
    terminal::enable_raw_mode()?;
    // 代替画面 + ブラケットペースト (貼り付けた文字がコマンドとして実行されるのを防ぐ)
    print!("\x1b[?1049h\x1b[?2004h");
    io::stdout().flush()
}

fn leave() {
    print!("\x1b[0m\x1b[?2004l\x1b[?25h\x1b[?1049l");
    let _ = io::stdout().flush();
    let _ = terminal::disable_raw_mode();
}

extern "C" fn ignore_signal(_: libc::c_int) {}

fn main() -> ExitCode {
    // glibc はスレッドごとに別の領域から確保するため、スレッドをまたいで受け渡す一覧が
    // 断片化して残りやすい。領域を 1 つにまとめ、空いた分を返せるようにする。
    // SAFETY: 他のスレッドを作る前に呼ぶ
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
    let mut args = std::env::args_os().skip(1);
    let mut path: Option<PathBuf> = None;
    let mut cwd_file: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("-h" | "--help") => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            Some("-V" | "--version") => {
                println!("gloomymanager {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Some("--cwd-file") => match args.next() {
                Some(f) => cwd_file = Some(f.into()),
                None => return die("--cwd-file requires a file"),
            },
            Some(s) if s.starts_with('-') => return die(&format!("unknown option: {s}\n\n{USAGE}")),
            _ => path = Some(a.into()),
        }
    }
    if !io::stdout().is_terminal() {
        return die("stdout is not a terminal");
    }
    let start = path.unwrap_or_else(|| ".".into());
    let (dir, focus) = match resolve(&start) {
        Ok(x) => x,
        Err(e) => return die(&format!("{}: {e}", start.display())),
    };

    // 子プロセスの実行中に Ctrl-C で巻き添えにならないようにする。
    // SIG_IGN と違い、ハンドラは exec 時に既定へ戻るため子には影響しない。
    // SAFETY: ハンドラは何もしない
    unsafe {
        let h = ignore_signal as extern "C" fn(libc::c_int);
        libc::signal(libc::SIGINT, h as libc::sighandler_t);
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |i| {
        leave();
        hook(i);
    }));

    let mut app = App::new(dir, focus);
    let r = enter().and_then(|()| run(&mut app, supports_sixel()));
    leave();
    if let Err(e) = r {
        return die(&e.to_string());
    }
    if let Some(f) = cwd_file
        && let Err(e) = std::fs::write(&f, app.cwd.as_os_str().as_bytes())
    {
        return die(&format!("{}: {e}", f.display()));
    }
    ExitCode::SUCCESS
}

fn die(s: &str) -> ExitCode {
    eprintln!("gloomymanager: {s}");
    ExitCode::FAILURE
}

fn resolve(p: &Path) -> io::Result<(PathBuf, Option<OsString>)> {
    let p = p.canonicalize()?;
    if p.is_dir() {
        return Ok((p, None));
    }
    let name = p.file_name().map(|n| n.to_owned());
    Ok((p.parent().unwrap_or(Path::new("/")).to_owned(), name))
}

/// 端末に属性 (DA1) を問い合わせ、Sixel (属性 4) の対応を調べる。
/// 入力の読み取りが競合しないよう、イベントループの開始前に呼ぶ。
fn supports_sixel() -> bool {
    match std::env::var("FM_IMAGES").as_deref() {
        Ok("sixel") => return true,
        Ok("symbols") => return false,
        _ => {}
    }
    if !io::stdin().is_terminal() {
        return false;
    }
    print!("\x1b[c");
    let _ = io::stdout().flush();
    let start = Instant::now();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let left = 200u128.saturating_sub(start.elapsed().as_millis()) as libc::c_int;
        let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let mut b = [0u8; 64];
        // SAFETY: p と b は呼び出しの間有効で、長さも正しい
        let n = unsafe {
            if left == 0 || libc::poll(&mut p, 1, left) <= 0 {
                return false;
            }
            libc::read(0, b.as_mut_ptr().cast(), b.len())
        };
        if n <= 0 {
            return false;
        }
        buf.extend_from_slice(&b[..n as usize]);
        let s = String::from_utf8_lossy(&buf);
        if let Some((_, rest)) = s.split_once("\x1b[?")
            && let Some((attrs, _)) = rest.split_once('c')
        {
            return attrs.split(';').any(|a| a == "4");
        }
    }
}

/// 端末の桁数・行数と、1 文字分のピクセル数 (不明なら 0)。
fn term_size() -> io::Result<((u16, u16), (u16, u16))> {
    if let Ok(w) = terminal::window_size()
        && w.columns > 0
        && w.rows > 0
    {
        return Ok(((w.columns, w.rows), (w.width / w.columns, w.height / w.rows)));
    }
    Ok((terminal::size()?, (0, 0)))
}

fn run(app: &mut App, sixel: bool) -> io::Result<()> {
    let mut screen = ui::Screen::default();
    let mut dirty = true;
    while !app.quit {
        let (size, cell) = term_size()?;
        let (cols, rows) = ui::preview_area(size);
        app.set_preview_area(Area { cols, rows, cell, sixel });
        dirty |= app.sync();
        if dirty {
            screen.draw(app, size)?;
        }
        // 待つものがあるときだけ短い間隔で起き、普段は眠っておく
        let pending = app.loading || app.preview_pending || app.looking_up();
        let wait = if pending {
            5
        } else if app.searching() {
            30
        } else if app.jobs > 0 {
            50
        } else {
            1000
        };
        dirty = app.jobs > 0;
        if event::poll(Duration::from_millis(wait))? {
            dirty = true;
            handle(app, event::read()?, &mut screen)?;
        } else if !pending && app.jobs == 0 && !app.searching() {
            app.idle();
            dirty = true;
        }
    }
    Ok(())
}

fn handle(app: &mut App, ev: Event, screen: &mut ui::Screen) -> io::Result<()> {
    match ev {
        Event::Key(k) if k.kind != KeyEventKind::Release => app.key(k),
        Event::Paste(s) => app.paste_text(&s),
        Event::Resize(..) => screen.invalidate(),
        _ => {}
    }
    if let Some(x) = app.external.take() {
        leave();
        let r = external(&x, &app.cwd);
        enter()?;
        screen.invalidate();
        app.reload();
        if let Err(e) = r {
            app.msg = Some((e.to_string(), true));
        }
    }
    Ok(())
}

fn external(x: &External, cwd: &Path) -> io::Result<()> {
    let mut c = match x {
        External::Edit(p) => {
            // EDITOR は "code -w" のように引数を含みうるので、シェルに分割させる
            let mut c = Command::new("sh");
            c.arg("-c").arg(format!("{} \"$@\"", editor())).arg("sh").arg(p);
            c
        }
        External::Run(cmd, p) => open::command(cmd, p),
        External::Shell => {
            Command::new(std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()))
        }
    };
    let st = c.current_dir(cwd).status()?;
    if matches!(x, External::Edit(_)) && st.code() == Some(127) {
        return Err(io::Error::other("editor not found: set $EDITOR"));
    }
    if let External::Run(cmd, _) = x
        && !st.success()
    {
        let name = cmd.split_whitespace().next().unwrap_or("");
        return Err(io::Error::other(match st.code() {
            Some(127) => format!("{name}: command not found"),
            _ => format!("{name}: {st}"),
        }));
    }
    Ok(())
}

fn editor() -> String {
    for k in ["VISUAL", "EDITOR"] {
        if let Ok(v) = std::env::var(k)
            && !v.trim().is_empty()
        {
            return v;
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    ["nvim", "vim", "vi", "nano"]
        .into_iter()
        .find(|e| std::env::split_paths(&path).any(|d| d.join(e).is_file()))
        .unwrap_or("vi")
        .into()
}
