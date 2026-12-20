//! 拡張子ごとに開くアプリの設定 (~/.config/gloomymanager/open)。
//!
//! 書式: `拡張子... = gui|tui コマンド`
//! tui は端末を明け渡して終了を待ち、gui は切り離して起動する。
//! コマンドの末尾にはファイルが付く。`{dir}` があれば代わりに親ディレクトリを渡す。

use std::path::Path;
use std::process::Command;

use crate::places::config_dir;

#[derive(Debug, PartialEq)]
pub struct Rule {
    pub tui: bool,
    pub cmd: String,
}

pub fn rule_for(file: &Path) -> Option<Rule> {
    let conf = std::fs::read_to_string(config_dir()?.join("open")).ok()?;
    find(&conf, file.extension()?.to_str()?)
}

fn find(conf: &str, ext: &str) -> Option<Rule> {
    conf.lines().map(str::trim).filter(|l| !l.starts_with('#')).find_map(|l| {
        let (exts, rule) = l.split_once('=')?;
        if !exts.split_whitespace().any(|e| e.trim_start_matches('.').eq_ignore_ascii_case(ext)) {
            return None;
        }
        let (kind, cmd) = rule.trim().split_once(char::is_whitespace)?;
        let tui = match kind {
            "tui" => true,
            "gui" => false,
            _ => return None,
        };
        Some(Rule { tui, cmd: cmd.trim().to_owned() })
    })
}

/// cmd をシェルに解釈させて file を開く。ファイル名は引数で渡すので、解釈はされない。
pub fn command(cmd: &str, file: &Path) -> Command {
    let script = if cmd.contains("{dir}") {
        cmd.replace("{dir}", "\"$2\"")
    } else {
        format!("{cmd} \"$1\"")
    };
    let mut c = Command::new("sh");
    c.arg("-c").arg(script).arg("sh").arg(file).arg(file.parent().unwrap_or(Path::new("/")));
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_rule() {
        let c = "# mp3 = gui no\nhtml .htm = gui w\nbad = x y\nmp3 = tui m -v 5 {dir}\n";
        assert_eq!(find(c, "HTM"), Some(Rule { tui: false, cmd: "w".into() }));
        assert_eq!(find(c, "mp3"), Some(Rule { tui: true, cmd: "m -v 5 {dir}".into() }));
        assert_eq!(find(c, "bad"), None);
        assert_eq!(find(c, "rs"), None);
    }

    #[test]
    fn passes_names_safely() {
        let run = |cmd| {
            let o = command(cmd, Path::new("/a b/$(id)\"x.mp3")).output().unwrap();
            String::from_utf8(o.stdout).unwrap()
        };
        assert_eq!(run("printf '[%s]' -v"), "[-v][/a b/$(id)\"x.mp3]");
        assert_eq!(run("printf '[%s]' {dir} z"), "[/a b][z]");
    }
}
