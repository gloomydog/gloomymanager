//! `/` で入力したパスの解釈と補完。

use std::path::{Component, Path, PathBuf};

use crate::listing::{Opts, Sort, list_dir};

/// 絞り込みの文字列ではなく、パスとして扱うか。
pub fn is_path(text: &str) -> bool {
    text == "~" || text.contains('/')
}

pub fn expand(text: &str, cwd: &Path) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let p = match text.strip_prefix('~') {
        Some("") => home(),
        Some(r) if r.starts_with('/') => home().map(|h| h.join(r.trim_start_matches('/'))),
        _ => None,
    };
    // components を通して末尾や重複した / を取り除く
    p.unwrap_or_else(|| cwd.join(text)).components().collect()
}

/// 移動先のディレクトリと、ファイルを指定した場合はその名前。
pub fn resolve(text: &str, cwd: &Path) -> Result<(PathBuf, Option<std::ffi::OsString>), String> {
    let err = |e: std::io::Error| format!("{text}: {e}");
    let mut p = expand(text, cwd);
    if p.components().any(|c| c == Component::ParentDir) {
        p = p.canonicalize().map_err(err)?;
    }
    if std::fs::metadata(&p).map_err(err)?.is_dir() {
        return Ok((p, None));
    }
    let name = p.file_name().map(|n| n.to_owned());
    Ok((p.parent().unwrap_or(Path::new("/")).to_owned(), name))
}

/// text に続く候補。それぞれ text を置き換える文字列で、ディレクトリは / で終わる。
pub fn candidates(text: &str, cwd: &Path, hidden: bool) -> Vec<String> {
    if text == "~" {
        return vec!["~/".into()];
    }
    let (head, part) = text.split_at(text.rfind('/').map_or(0, |i| i + 1));
    let dir = if head.is_empty() { cwd.to_owned() } else { expand(head, cwd) };
    let opts = Opts { hidden: hidden || part.starts_with('.'), sort: Sort::Name, reverse: false };
    let names: Vec<(String, bool)> = list_dir(&dir, opts)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| Some((e.name.into_string().ok()?, e.is_dir)))
        .filter(|(n, _)| !n.contains(char::is_control))
        .collect();
    let part = part.to_lowercase();
    let pick = |f: &dyn Fn(&str) -> bool| -> Vec<String> {
        names
            .iter()
            .filter(|(n, _)| f(&n.to_lowercase()))
            .take(500)
            .map(|(n, d)| format!("{head}{n}{}", if *d { "/" } else { "" }))
            .collect()
    };
    let v = pick(&|n| n.starts_with(&part));
    if v.is_empty() { pick(&|n| n.contains(&part)) } else { v }
}

/// 全ての候補に共通する先頭部分。
pub fn common_prefix(v: &[String]) -> &str {
    let Some((first, rest)) = v.split_first() else { return "" };
    let mut end = first.len();
    for s in rest {
        end = first[..end]
            .char_indices()
            .zip(s.chars())
            .find(|((_, a), b)| a != b)
            .map_or(end.min(s.len()), |((i, _), _)| i);
    }
    &first[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes() {
        let t = std::env::temp_dir().join(format!("fm-comp-{}", std::process::id()));
        for d in ["Downloads/in", "Documents", ".hid"] {
            std::fs::create_dir_all(t.join(d)).unwrap();
        }
        std::fs::write(t.join("down.txt"), "").unwrap();
        let c = |s: &str| candidates(s, &t, false);
        assert_eq!(c("dow"), ["Downloads/", "down.txt"]);
        assert_eq!(c("Downloads/"), ["Downloads/in/"]);
        assert_eq!(c(".h"), [".hid/"]);
        assert_eq!(c("ument"), ["Documents/"]);
        let abs = format!("{}/Doc", t.display());
        assert_eq!(c(&abs), [format!("{}/Documents/", t.display())]);
        assert_eq!(resolve("Downloads/in/..", &t).unwrap().1, None);
        assert_eq!(resolve("./down.txt", &t).unwrap().1.unwrap(), "down.txt");
        assert!(resolve("none/", &t).is_err());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn prefixes() {
        let p = |v: &[&str]| {
            common_prefix(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>()).to_owned()
        };
        assert_eq!(p(&["日本/", "日光/"]), "日");
        assert_eq!(p(&["ab", "abc"]), "ab");
        assert_eq!(p(&["abc", "ab"]), "ab");
        assert_eq!(p(&["x", "y"]), "");
        assert_eq!(p(&[]), "");
    }
}
