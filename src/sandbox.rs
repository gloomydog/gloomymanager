//! 画像の変換を隔離する。
//!
//! プレビューはカーソルを合わせただけで動くため、細工された画像がデコーダーの欠陥を
//! 突いても被害が広がらないようにする。bubblewrap があれば、対象の画像以外のユーザーの
//! ファイルもネットワークも見えない環境で動かす。資源の上限は常にかける。

use std::ffi::OsStr;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// 変換の出力として受け取る最大のバイト数。
pub const MAX_OUTPUT: u64 = 64 << 20;

fn find(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// 端末から切り離し、資源の上限をかける。
fn limit(c: &mut Command, no_write: bool) {
    // SAFETY: setsid と setrlimit は async-signal-safe で、メモリ確保もしない
    unsafe {
        c.pre_exec(move || {
            // /dev/tty 経由で gloomymanager への入力を横取りされないようにする
            libc::setsid();
            let set = |r, n| {
                let l = libc::rlimit { rlim_cur: n, rlim_max: n };
                libc::setrlimit(r, &l);
            };
            // 展開すると巨大になる画像などでメモリや CPU を使い尽くさせない
            set(libc::RLIMIT_AS, 4 << 30);
            set(libc::RLIMIT_CPU, 20);
            set(libc::RLIMIT_CORE, 0);
            // bwrap は準備のために書き込むので、隔離しない場合にだけ禁じる
            if no_write {
                set(libc::RLIMIT_FSIZE, 0);
            }
            Ok(())
        });
    }
}

/// ユーザーのファイルを含まない、読み取り専用の環境。
fn bwrap(bin: &Path) -> Command {
    let mut c = Command::new(bin);
    c.args(["--unshare-all", "--die-with-parent", "--new-session", "--cap-drop", "ALL"]);
    c.args(["--clearenv", "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "LC_ALL", "C.UTF-8"]);
    c.args(["--setenv", "HOME", "/tmp"]);
    c.args(["--ro-bind", "/usr", "/usr"]);
    for p in ["/bin", "/lib", "/lib64", "/nix/store", "/etc/ld.so.cache", "/etc/fonts", "/var/cache/fontconfig"] {
        c.args(["--ro-bind-try", p, p]);
    }
    c.args(["--proc", "/proc", "--dev", "/dev", "--size", "16777216", "--tmpfs", "/tmp"]);
    c.args(["--chdir", "/"]);
    limit(&mut c, false);
    c
}

/// 使える bubblewrap。ユーザー名前空間が無効な環境もあるため、実際に動くかを一度だけ試す。
fn available() -> Option<&'static Path> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = find("bwrap")?;
        bwrap(&bin)
            .args(["--", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
            .then_some(bin)
    })
    .as_deref()
}

/// `prog args... file` を隔離して実行するコマンド。
pub fn command<A: AsRef<OsStr>>(prog: &str, args: &[A], file: &Path) -> io::Result<Command> {
    let prog = find(prog).ok_or(io::ErrorKind::NotFound)?;
    Ok(match available() {
        Some(bin) => {
            // 元の名前は渡さず、形式の判別に使われる拡張子だけを残す
            let mut inner = std::ffi::OsString::from("/input");
            if let Some(e) = file.extension() {
                inner.push(".");
                inner.push(e);
            }
            let mut c = bwrap(bin);
            // /usr などは既に見えている。リンクの上にはマウントできないので重ねない
            if !["/usr", "/bin", "/nix/store"].iter().any(|d| prog.starts_with(d)) {
                c.arg("--ro-bind").arg(&prog).arg(&prog);
            }
            c.arg("--ro-bind").arg(file).arg(&inner);
            c.arg("--").arg(&prog).args(args).arg(&inner);
            c
        }
        None => {
            let mut c = Command::new(&prog);
            c.args(args).arg(file);
            limit(&mut c, true);
            c
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_user_files() {
        if available().is_none() {
            return;
        }
        let f = std::env::temp_dir().join(format!("fm-sandbox-{}.txt", std::process::id()));
        std::fs::write(&f, "data").unwrap();
        let home = std::env::var("HOME").unwrap();
        let script = format!(
            "cat \"$0\"; ls -d {home} {} /etc/passwd 2>/dev/null; (: >\"$0\") 2>/dev/null && echo W; \
             wc -l </proc/net/route; env | grep USER",
            f.display()
        );
        let o = command("sh", &["-c", &script], &f).unwrap().output().unwrap();
        std::fs::remove_file(&f).unwrap();
        // 対象だけが読め、書き込み・他のファイル・ネットワーク・環境変数は見えない
        assert_eq!(String::from_utf8_lossy(&o.stdout), "data1\n");
    }
}
