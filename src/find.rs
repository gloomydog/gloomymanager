//! サブフォルダを含むファイル名の検索。走査と照合を 1 つの別スレッドで行う。

use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use crate::listing::Msg;
use crate::places;

/// 画面に渡す最大の件数。
const SHOWN: usize = 500;
/// メモリを使いすぎないための、走査する項目数の上限。
const LIMIT: usize = 500_000;

#[derive(Clone)]
pub struct Hit {
    pub rel: PathBuf,
    pub is_dir: bool,
}

#[derive(Default)]
pub struct Found {
    /// 検索ごとの番号
    pub id: u64,
    /// どの入力に対する結果か
    pub seq: u64,
    pub hits: Vec<Hit>,
    pub total: usize,
    pub scanned: usize,
    pub done: bool,
    /// 上限に達し、全ては走査していない
    pub truncated: bool,
}

/// 検索を始めたフォルダを指す番号。
const ROOT: u32 = u32::MAX;

struct Item {
    /// 親フォルダの番号
    parent: u32,
    /// names の中での名前の終わり。始まりは 1 つ前の項目の終わり
    end: u32,
    is_dir: bool,
}

/// 見つけた全ての項目。名前を 1 つの領域に詰め、親は番号で指すことでメモリを節約する。
#[derive(Default)]
struct Tree {
    names: Vec<u8>,
    items: Vec<Item>,
}

impl Tree {
    /// 項目数は LIMIT 以下、名前は 255 バイト以下なので、番号も位置も u32 に収まる。
    fn push(&mut self, parent: u32, name: &OsStr, is_dir: bool) -> u32 {
        self.names.extend_from_slice(name.as_bytes());
        self.items.push(Item { parent, end: self.names.len() as u32, is_dir });
        self.items.len() as u32 - 1
    }

    fn name(&self, i: u32) -> &OsStr {
        let i = i as usize;
        let start = if i == 0 { 0 } else { self.items[i - 1].end as usize };
        OsStr::from_bytes(&self.names[start..self.items[i].end as usize])
    }

    /// 検索を始めたフォルダからの相対パス。
    fn path(&self, mut i: u32) -> PathBuf {
        let mut parts = Vec::new();
        while i != ROOT {
            parts.push(self.name(i));
            i = self.items[i as usize].parent;
        }
        parts.iter().rev().collect()
    }
}

/// 照合用に小文字にした相対パスを作る。同じフォルダの項目が続く間は、親の部分を使い回す。
#[derive(Default)]
struct Lower {
    parent: Option<u32>,
    base: usize,
    buf: String,
}

impl Lower {
    fn get(&mut self, tree: &Tree, i: u32) -> &str {
        let parent = tree.items[i as usize].parent;
        if self.parent != Some(parent) {
            self.buf.clear();
            if parent != ROOT {
                self.push(tree.path(parent).as_os_str());
                self.buf.push('/');
            }
            self.base = self.buf.len();
            self.parent = Some(parent);
        }
        self.buf.truncate(self.base);
        self.push(tree.name(i));
        &self.buf
    }

    fn push(&mut self, s: &OsStr) {
        let s = s.to_string_lossy();
        if s.is_ascii() {
            let start = self.buf.len();
            self.buf.push_str(&s);
            self.buf[start..].make_ascii_lowercase();
        } else {
            self.buf.push_str(&s.to_lowercase());
        }
    }
}

/// 小さいほど上位。名前そのものへの一致、浅く短いものを優先する。
type Rank = (u8, u32, u32);

fn rank(lower: &str, words: &[String], index: u32) -> Option<Rank> {
    if !words.iter().all(|w| lower.contains(w.as_str())) {
        return None;
    }
    let name = &lower[lower.rfind('/').map_or(0, |i| i + 1)..];
    let first = words.first()?;
    let class = if words.len() == 1 && name == first {
        0
    } else if name.starts_with(first.as_str()) {
        1
    } else if words.iter().all(|w| name.contains(w.as_str())) {
        2
    } else {
        3
    };
    Some((class, lower.len() as u32, index))
}

/// from 番目以降の項目のうち、一致するものを ranks に加える。
fn match_from(from: usize, tree: &Tree, words: &[String], ranks: &mut Vec<Rank>) {
    if words.is_empty() {
        return;
    }
    let mut lower = Lower::default();
    ranks.extend(
        (from as u32..tree.items.len() as u32)
            .filter_map(|i| rank(lower.get(tree, i), words, i)),
    );
}

/// (番号, 検索語) を受け取って結果を送る。送信側が閉じられたら終了する。
pub fn worker(root: PathBuf, hidden: bool, id: u64, rx: Receiver<(u64, String)>, tx: Sender<Msg>) {
    // 別のドライブや NAS、/proc などには入らない
    let mounts: HashSet<PathBuf> = places::mount_points().into_iter().collect();
    let base = root.canonicalize().unwrap_or(root);
    let mut queue = VecDeque::from([ROOT]);
    let mut tree = Tree::default();
    let mut ranks: Vec<Rank> = Vec::new();
    let (mut seq, mut words) = (0, Vec::new());
    let mut truncated = false;
    let mut dirty = true;
    let mut sent = Instant::now();
    loop {
        // 走査が終わって伝えることもなければ、次の入力まで眠る
        let next = if queue.is_empty() && !dirty {
            rx.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            rx.try_recv()
        };
        match next {
            Ok(q) => {
                let (s, text) = rx.try_iter().last().unwrap_or(q);
                seq = s;
                words = text.to_lowercase().split_whitespace().map(str::to_owned).collect();
                ranks.clear();
                match_from(0, &tree, &words, &mut ranks);
                dirty = true;
                sent = Instant::now() - Duration::from_secs(1);
            }
            Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) => {}
        }
        if let Some(dir) = queue.pop_front() {
            let before = tree.items.len();
            if !scan(&base, dir, hidden, &mounts, &mut queue, &mut tree) {
                truncated = true;
                queue.clear();
            }
            match_from(before, &tree, &words, &mut ranks);
            dirty = true;
        }
        if dirty && (queue.is_empty() || sent.elapsed() > Duration::from_millis(60)) {
            // ranks の並びに意味はないので、その場で上位を先頭に集める
            if ranks.len() > SHOWN {
                ranks.select_nth_unstable(SHOWN);
            }
            let shown = ranks.len().min(SHOWN);
            let top = &mut ranks[..shown];
            top.sort_unstable();
            let found = Found {
                id,
                seq,
                hits: top
                    .iter()
                    .map(|r| Hit { rel: tree.path(r.2), is_dir: tree.items[r.2 as usize].is_dir })
                    .collect(),
                total: ranks.len(),
                scanned: tree.items.len(),
                done: queue.is_empty(),
                truncated,
            };
            if tx.send(Msg::Found(found)).is_err() {
                return;
            }
            dirty = false;
            sent = Instant::now();
        }
    }
}

/// dir の中の項目を tree に加える。上限に達して打ち切ったら false を返す。
fn scan(
    base: &Path,
    dir: u32,
    hidden: bool,
    mounts: &HashSet<PathBuf>,
    queue: &mut VecDeque<u32>,
    tree: &mut Tree,
) -> bool {
    let full = base.join(tree.path(dir));
    let Ok(entries) = std::fs::read_dir(&full) else { return true };
    for e in entries.flatten() {
        let name = e.file_name();
        if !hidden && name.as_bytes().starts_with(b".") {
            continue;
        }
        if tree.items.len() >= LIMIT {
            return false;
        }
        // リンクはたどらないので、循環しない
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        let i = tree.push(dir, &name, is_dir);
        if is_dir && !mounts.contains(&full.join(&name)) {
            queue.push_back(i);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn finds_in_subfolders() {
        let t = std::env::temp_dir().join(format!("fm-find-{}", std::process::id()));
        std::fs::create_dir_all(t.join("a/b/Report")).unwrap();
        std::fs::create_dir_all(t.join(".hidden")).unwrap();
        for f in ["a/b/report.txt", "my report.md", ".hidden/report", "a/other"] {
            std::fs::write(t.join(f), "").unwrap();
        }
        std::os::unix::fs::symlink(&t, t.join("a/loop")).unwrap();
        let search = |q: &str, hidden| {
            let (qtx, qrx) = channel();
            let (tx, rx) = channel();
            let root = t.clone();
            let h = std::thread::spawn(move || worker(root, hidden, 7, qrx, tx));
            qtx.send((1, q.to_owned())).unwrap();
            let v = loop {
                let Ok(Msg::Found(f)) = rx.recv() else { panic!() };
                if f.done && f.seq == 1 {
                    break f.hits.iter().map(|h| h.rel.display().to_string()).collect::<Vec<_>>();
                }
            };
            drop(qtx);
            h.join().unwrap();
            v
        };
        assert_eq!(search("REPORT", false), ["a/b/Report", "a/b/report.txt", "my report.md"]);
        assert_eq!(search("b txt", false), ["a/b/report.txt"]);
        assert_eq!(search("hidden rep", true), [".hidden/report"]);
        assert!(search("", false).is_empty());
        std::fs::remove_dir_all(&t).unwrap();
    }
}
