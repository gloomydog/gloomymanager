//! アプリケーションの状態とキー操作。

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::complete;
use crate::find::{self, Found, Hit};
use crate::listing::{self, Area, DirReq, Entry, Msg, Opts, Preview, PreviewReq, Sort, Stamp};
use crate::open;
use crate::ops::{self, Job, Progress, Trashed};
use crate::places;

pub enum Ask {
    Delete(Vec<PathBuf>),
    Quit,
}

#[derive(Clone, Copy, PartialEq)]
pub enum PromptKind {
    Filter,
    Rename,
    Create,
    Find,
}

pub struct Prompt {
    /// 名前変更の対象。入力中に一覧が変わってもずれないよう固定する
    pub target: Option<OsString>,
    pub kind: PromptKind,
    pub text: String,
    /// text 内のバイト位置
    pub pos: usize,
    /// 補完候補と、それがどの入力に対するものか
    pub cands: Vec<String>,
    cands_for: Option<String>,
    /// 選んでいる候補
    pub cand: Option<usize>,
    /// 候補が届いたら補完する (Tab が先に押された)
    tab: bool,
}

impl Prompt {
    fn set(&mut self, text: String) {
        self.pos = text.len();
        self.text = text;
    }

    pub fn is_path(&self) -> bool {
        self.kind == PromptKind::Filter && complete::is_path(&self.text)
    }
}

/// サブフォルダを含む検索の状態。
pub struct Find {
    pub root: PathBuf,
    pub found: Found,
    pub sel: usize,
    pub off: usize,
    /// 最後に送った入力の番号
    seq: u64,
    tx: Sender<(u64, String)>,
}

impl Find {
    pub fn searching(&self) -> bool {
        !self.found.done || self.found.seq != self.seq
    }

    fn hit(&self) -> Option<&Hit> {
        self.found.hits.get(self.sel)
    }
}

pub enum Mode {
    Normal,
    Prompt(Prompt),
    Confirm(Ask),
    Menu(Menu),
    Help,
}

pub struct Menu {
    pub title: String,
    /// (ショートカットキー, 表示名)。キーがない項目は空白
    pub items: Vec<(char, String)>,
    pub sel: usize,
    kind: MenuKind,
}

enum MenuKind {
    /// 対象は開いた時点で固定する
    File { path: PathBuf, targets: Vec<PathBuf> },
    Sort,
    Places(Vec<PathBuf>),
}

const SORTS: [(char, Sort); 4] =
    [('n', Sort::Name), ('s', Sort::Size), ('m', Sort::Time), ('e', Sort::Ext)];

/// 移動・コピー先の選択。この間も通常どおりディレクトリを移動できる。
pub struct Pick {
    pub srcs: Vec<PathBuf>,
    pub cut: bool,
    origin: PathBuf,
    cur: usize,
}

/// 端末を一時的に明け渡す必要がある処理。
pub enum External {
    Edit(PathBuf),
    /// 設定されたコマンドで開く
    Run(String, PathBuf),
    Shell,
}

pub struct App {
    pub cwd: PathBuf,
    pub entries: Vec<Entry>,
    /// フィルタを通過した entries の添字
    pub view: Vec<usize>,
    pub cur: usize,
    pub off: usize,
    pub rows: usize,
    pub error: Option<String>,
    pub loading: bool,
    pub parent: Vec<Entry>,
    pub preview: Preview,
    pub preview_for: Option<PathBuf>,
    pub preview_pending: bool,
    pub selected: HashSet<OsString>,
    pub clip: Option<(Vec<PathBuf>, bool)>,
    pub pick: Option<Pick>,
    pub find: Option<Find>,
    pub opts: Opts,
    pub filter: String,
    pub mode: Mode,
    pub msg: Option<(String, bool)>,
    pub jobs: usize,
    pub progress: Arc<Progress>,
    pub external: Option<External>,
    pub quit: bool,
    /// 処理の後始末が済みしだい終了する
    quitting: bool,
    /// 大きな一覧や検索結果を手放した後、空いたメモリをまだ OS に返していない
    trim: bool,
    preview_stale: bool,
    find_id: u64,
    cand_id: u64,
    cand_wait: bool,
    goto_id: u64,
    goto_wait: bool,
    focus: Option<OsString>,
    remembered: HashMap<PathBuf, OsString>,
    undo: Vec<Vec<Trashed>>,
    stamp: Option<Stamp>,
    dir_id: u64,
    preview_id: u64,
    preview_newest: Arc<AtomicU64>,
    preview_area: Area,
    /// 現在地がネットワーク上にあるか
    pub remote: bool,
    /// 最後に一覧を要求した時刻
    requested: Instant,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    dir_tx: Sender<DirReq>,
    preview_tx: Sender<PreviewReq>,
    job_tx: Sender<Job>,
}

/// 解放済みで抱え込まれているメモリを OS に返す。
fn release_memory() {
    // SAFETY: 引数以外に前提のない関数で、どのスレッドからも呼べる
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}

impl App {
    pub fn new(cwd: PathBuf, focus: Option<OsString>) -> Self {
        let (tx, rx) = channel();
        let (dir_tx, dir_rx) = channel();
        let (preview_tx, preview_rx) = channel();
        let (job_tx, job_rx) = channel();
        let progress = Arc::new(Progress::default());
        let newest = Arc::new(AtomicU64::new(0));
        let n = newest.clone();
        let (t1, t2, t3, p) = (tx.clone(), tx.clone(), tx.clone(), progress.clone());
        thread::spawn(move || listing::dir_worker(dir_rx, t1));
        thread::spawn(move || listing::preview_worker(preview_rx, t2, n));
        thread::spawn(move || ops::job_worker(job_rx, t3, p));
        let mut app = App {
            cwd,
            entries: vec![],
            view: vec![],
            cur: 0,
            off: 0,
            rows: 0,
            error: None,
            loading: false,
            parent: vec![],
            preview: Preview::Empty,
            preview_for: None,
            preview_pending: false,
            selected: HashSet::new(),
            clip: None,
            pick: None,
            find: None,
            find_id: 0,
            cand_id: 0,
            cand_wait: false,
            goto_id: 0,
            goto_wait: false,
            opts: Opts { hidden: false, sort: Sort::Name, reverse: false },
            filter: String::new(),
            mode: Mode::Normal,
            msg: None,
            jobs: 0,
            remote: false,
            requested: Instant::now(),
            tx: tx.clone(),
            progress,
            external: None,
            quit: false,
            quitting: false,
            trim: false,
            preview_stale: false,
            focus,
            remembered: HashMap::new(),
            undo: vec![],
            stamp: None,
            dir_id: 0,
            preview_id: 0,
            preview_newest: newest,
            preview_area: Area::default(),
            rx,
            dir_tx,
            preview_tx,
            job_tx,
        };
        app.reload();
        app
    }

    // ---- 読み込み ----

    pub fn reload(&mut self) {
        self.dir_id += 1;
        // 応答しないサーバーを待つワーカーは見捨て、新しいワーカーに引き継ぐ。
        // 古いほうは待ちが終わった後、送信側が閉じているので終了する
        if self.loading && self.requested.elapsed() > Duration::from_secs(1) {
            let (dir_tx, dir_rx) = channel();
            let tx = self.tx.clone();
            thread::spawn(move || listing::dir_worker(dir_rx, tx));
            self.dir_tx = dir_tx;
        }
        self.requested = Instant::now();
        self.loading = true;
        let _ = self.dir_tx.send(DirReq { id: self.dir_id, path: self.cwd.clone(), opts: self.opts });
    }

    fn go(&mut self, path: PathBuf, focus: Option<OsString>) {
        if let Some(n) = self.current().map(|e| e.name.clone()) {
            self.remembered.insert(self.cwd.clone(), n);
        }
        self.focus = focus.or_else(|| self.remembered.get(&path).cloned());
        self.cwd = path;
        self.find = None;
        // 確認中の移動は取り消す
        self.goto_id += 1;
        self.goto_wait = false;
        self.entries.clear();
        self.view.clear();
        self.parent.clear();
        self.selected.clear();
        self.filter.clear();
        self.error = None;
        (self.cur, self.off) = (0, 0);
        self.reload();
    }

    fn leave(&mut self) {
        if let Some(p) = self.cwd.parent().map(Path::to_path_buf) {
            let name = self.cwd.file_name().map(|n| n.to_owned());
            self.go(p, name);
        }
    }

    fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::Dir { id, remote, stamp, result } if id == self.dir_id => {
                self.loading = false;
                self.trim = true;
                self.stamp = stamp;
                self.remote = remote;
                // 読み込み中に動かしたカーソルも保つため、差し替える直前の位置を使う
                if self.focus.is_none() {
                    self.focus = self.current().map(|e| e.name.clone());
                }
                match result {
                    Ok(v) => {
                        self.entries = v;
                        self.error = None;
                    }
                    Err(e) => {
                        self.entries.clear();
                        self.error = Some(e.to_string());
                    }
                }
                if !self.selected.is_empty() {
                    let names: HashSet<_> = self.entries.iter().map(|e| &e.name).collect();
                    self.selected.retain(|n| names.contains(n));
                }
                self.apply_filter();
                self.preview_stale = true;
            }
            Msg::Parent { id, entries } if id == self.dir_id => self.parent = entries,
            Msg::Preview { id, preview } if id == self.preview_id => {
                self.preview = preview;
                self.trim = true;
                self.preview_pending = false;
            }
            Msg::Found(mut found) => {
                if let Some(f) = self.find.as_mut().filter(|_| found.id == self.find_id) {
                    // 結果が増えて並びが変わっても、選んでいる項目を保つ
                    let keep = f.hit().filter(|_| f.sel > 0 && found.seq == f.found.seq);
                    f.sel = keep
                        .and_then(|k| found.hits.iter().position(|h| h.rel == k.rel))
                        .unwrap_or(0);
                    found.hits.shrink_to_fit();
                    f.found = found;
                }
            }
            Msg::Candidates { id, text, items } if id == self.cand_id => {
                self.cand_wait = false;
                if let Mode::Prompt(p) = &mut self.mode
                    && p.text == text
                {
                    p.cands = items;
                    p.cands_for = Some(text);
                    if std::mem::take(&mut p.tab) {
                        self.complete(1);
                    }
                }
            }
            Msg::Goto { id, result } if id == self.goto_id => {
                self.goto_wait = false;
                match result {
                    Ok((dir, name)) => self.go(dir, name),
                    Err(e) => self.fail(e),
                }
            }
            Msg::LaunchFailed(e) => self.fail(e),
            Msg::Job(d) => {
                self.jobs -= 1;
                if self.jobs == 0 {
                    self.quit |= self.quitting;
                    self.progress.cancel.store(false, Relaxed);
                }
                if !d.trashed.is_empty() {
                    self.undo.push(d.trashed);
                }
                self.msg = Some((d.text, d.failed));
                self.reload();
            }
            _ => {}
        }
    }

    /// 届いている結果を反映する。読み込み中なら少しだけ待ち、ちらつきを防ぐ。
    pub fn sync(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_millis(12);
        let mut changed = false;
        loop {
            while let Ok(m) = self.rx.try_recv() {
                self.on_msg(m);
                changed = true;
            }
            changed |= self.request_preview();
            if !self.loading && !self.preview_pending && !self.looking_up() {
                return changed;
            }
            match self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(m) => {
                    self.on_msg(m);
                    changed = true;
                }
                Err(_) => return changed,
            }
        }
    }

    /// 補完や移動先の確認を待っているか。
    pub fn looking_up(&self) -> bool {
        self.cand_wait || self.goto_wait
    }

    pub fn searching(&self) -> bool {
        self.find.as_ref().is_some_and(Find::searching)
    }

    /// 画像は欄の大きさに合わせて変換するので、変わったら作り直す。
    pub fn set_preview_area(&mut self, area: Area) {
        if self.preview_area != area {
            self.preview_area = area;
            self.preview_stale = true;
        }
    }

    fn request_preview(&mut self) -> bool {
        if self.loading {
            return false;
        }
        let path = match &self.find {
            Some(f) => f.hit().map(|h| f.root.join(&h.rel)),
            None => self.current().map(|e| self.cwd.join(&e.name)),
        };
        if path == self.preview_for && !self.preview_stale {
            return false;
        }
        self.preview_stale = false;
        self.preview_id += 1;
        self.preview_newest.store(self.preview_id, Relaxed);
        if path != self.preview_for || path.is_none() {
            self.preview = Preview::Empty;
        }
        self.preview_pending = path.is_some();
        if let Some(p) = &path {
            let _ = self.preview_tx.send(PreviewReq {
                id: self.preview_id,
                path: p.clone(),
                opts: self.opts,
                lines: self.rows.max(200),
                area: self.preview_area,
            });
        }
        self.preview_for = path;
        true
    }

    /// 入力がないときに定期的に呼ばれ、外部からの変更を取り込む。
    pub fn idle(&mut self) {
        if std::mem::take(&mut self.trim) {
            release_memory();
        }
        // リモートは通信が発生するため監視しない (R で再読み込み)
        if self.loading || self.remote {
            return;
        }
        let s = listing::stamp(&self.cwd);
        if s.is_none() && !ops::exists(&self.cwd) {
            // 現在地が消えたら、存在する祖先まで戻る
            if let Some(p) = self.cwd.ancestors().find(|p| p.is_dir()).map(Path::to_path_buf) {
                self.go(p, None);
            }
        } else if s != self.stamp {
            self.reload();
        } else {
            // 表示中のサイズや日時を最新に保つ
            for &i in self.view.iter().skip(self.off).take(self.rows) {
                // リンク先は応答を待たされることがあるので、再読み込みのときにだけ調べる
                if !self.entries[i].is_link {
                    self.entries[i].meta = None;
                }
            }
        }
    }

    // ---- 一覧 ----

    pub fn current(&self) -> Option<&Entry> {
        self.view.get(self.cur).and_then(|&i| self.entries.get(i))
    }

    fn apply_filter(&mut self) {
        let keep = self.focus.take().or_else(|| self.current().map(|e| e.name.clone()));
        let pat = self.filter.to_lowercase();
        self.view = if pat.is_empty() {
            (0..self.entries.len()).collect()
        } else {
            (0..self.entries.len())
                .filter(|&i| self.entries[i].name.to_string_lossy().to_lowercase().contains(&pat))
                .collect()
        };
        if let Some(n) = keep
            && let Some(p) = self.view.iter().position(|&i| self.entries[i].name == n)
        {
            self.cur = p;
        }
        self.cur = self.cur.min(self.view.len().saturating_sub(1));
    }

    fn step(&mut self, d: isize) {
        let max = self.view.len().saturating_sub(1);
        self.cur = self.cur.saturating_add_signed(d).min(max);
    }

    /// 操作対象。選択があれば選択項目、なければカーソル位置。
    fn targets(&self) -> Vec<PathBuf> {
        if self.selected.is_empty() {
            self.current().map(|e| self.cwd.join(&e.name)).into_iter().collect()
        } else {
            self.entries
                .iter()
                .filter(|e| self.selected.contains(&e.name))
                .map(|e| self.cwd.join(&e.name))
                .collect()
        }
    }

    fn submit(&mut self, job: Job) {
        self.jobs += 1;
        let _ = self.job_tx.send(job);
    }

    fn info(&mut self, s: impl Into<String>) {
        self.msg = Some((s.into(), false));
    }

    fn fail(&mut self, s: impl Into<String>) {
        self.msg = Some((s.into(), true));
    }

    // ---- 入力 ----

    pub fn paste_text(&mut self, s: &str) {
        if let Mode::Prompt(p) = &mut self.mode {
            // パスの長さの上限を超える分は捨てる (巨大な貼り付けで固まらないように)
            let mut room = (libc::PATH_MAX as usize).saturating_sub(p.text.len());
            let s: String = s
                .chars()
                .filter(|c| !c.is_control())
                .take_while(|c| {
                    let ok = c.len_utf8() <= room;
                    room = room.saturating_sub(c.len_utf8());
                    ok
                })
                .collect();
            p.text.insert_str(p.pos, &s);
            p.pos += s.len();
            self.text_changed();
        }
    }

    /// 入力が変わったときに、絞り込み・補完・検索へ反映する。
    fn text_changed(&mut self) {
        let Mode::Prompt(p) = &mut self.mode else { return };
        match p.kind {
            PromptKind::Filter => {
                let path = p.is_path();
                p.cand = None;
                p.tab = false;
                if p.cands_for.as_ref() != Some(&p.text) {
                    p.cands.clear();
                    p.cands_for = None;
                }
                // パスを入力している間は、今の一覧を絞り込まない
                let filter = if path { String::new() } else { p.text.clone() };
                if filter != self.filter {
                    self.filter = filter;
                    self.apply_filter();
                }
                if path {
                    self.request_candidates();
                }
            }
            PromptKind::Find => {
                if let Some(f) = &mut self.find {
                    f.seq += 1;
                    let _ = f.tx.send((f.seq, p.text.clone()));
                }
            }
            PromptKind::Rename | PromptKind::Create => {}
        }
    }

    /// 応答しないサーバーでも入力が止まらないよう、候補は別スレッドで調べる。
    fn request_candidates(&mut self) {
        let Mode::Prompt(p) = &self.mode else { return };
        if p.cands_for.as_ref() == Some(&p.text) {
            return;
        }
        self.cand_id += 1;
        self.cand_wait = true;
        let (id, text, cwd) = (self.cand_id, p.text.clone(), self.cwd.clone());
        let (hidden, tx) = (self.opts.hidden, self.tx.clone());
        thread::spawn(move || {
            let items = complete::candidates(&text, &cwd, hidden);
            tx.send(Msg::Candidates { id, text, items })
        });
    }

    /// Tab: 共通部分まで補い、それ以上決まらなければ候補を順に入れる。
    fn complete(&mut self, d: isize) {
        let Mode::Prompt(p) = &mut self.mode else { return };
        if p.kind != PromptKind::Filter {
            return;
        }
        let n = p.cands.len();
        if let Some(i) = p.cand {
            let i = (i as isize + d).rem_euclid(n as isize) as usize;
            p.cand = Some(i);
            p.set(p.cands[i].clone());
            return;
        }
        if p.cands_for.as_ref() != Some(&p.text) {
            p.tab = true;
            return self.request_candidates();
        }
        let common = complete::common_prefix(&p.cands);
        let longer = common.chars().count() > p.text.chars().count()
            && common.to_lowercase().starts_with(&p.text.to_lowercase());
        if n == 1 || longer {
            let text = if n == 1 { p.cands[0].clone() } else { common.to_owned() };
            p.set(text);
            self.text_changed();
        } else if n > 1 {
            let i = if d > 0 { 0 } else { n - 1 };
            p.cand = Some(i);
            p.set(p.cands[i].clone());
            // 絞り込みの途中から補完に移ったときは、一覧を元に戻す
            if p.is_path() && !self.filter.is_empty() {
                self.filter.clear();
                self.apply_filter();
            }
        }
    }

    fn goto(&mut self, text: String) {
        self.goto_id += 1;
        self.goto_wait = true;
        let (id, cwd, tx) = (self.goto_id, self.cwd.clone(), self.tx.clone());
        thread::spawn(move || tx.send(Msg::Goto { id, result: complete::resolve(&text, &cwd) }));
    }

    fn start_find(&mut self) {
        self.find_id += 1;
        let (tx, rx) = channel();
        let (root, hidden, id) = (self.cwd.clone(), self.opts.hidden, self.find_id);
        let (r, out) = (root.clone(), self.tx.clone());
        thread::spawn(move || find::worker(r, hidden, id, rx, out));
        self.find = Some(Find { root, found: Found::default(), sel: 0, off: 0, seq: 0, tx });
        self.prompt(PromptKind::Find, String::new(), 0);
    }

    /// 検索結果を開く。フォルダなら中に入り、ファイルならその場所へ移動する。
    fn accept_find(&mut self) {
        let Some(f) = &self.find else { return };
        let Some(h) = f.hit() else { return };
        let path = f.root.join(&h.rel);
        let is_dir = h.is_dir;
        self.mode = Mode::Normal;
        if is_dir {
            self.go(path, None);
        } else {
            let name = path.file_name().map(|n| n.to_owned());
            self.go(path.parent().unwrap_or(Path::new("/")).to_owned(), name);
        }
    }

    pub fn key(&mut self, k: KeyEvent) {
        self.msg = None;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match &mut self.mode {
            Mode::Normal => self.key_normal(k.code, ctrl),
            Mode::Menu(_) => self.key_menu(k.code, ctrl),
            Mode::Help => self.mode = Mode::Normal,
            Mode::Confirm(_) => {
                let Mode::Confirm(ask) = std::mem::replace(&mut self.mode, Mode::Normal) else {
                    return;
                };
                if matches!(k.code, KeyCode::Char('y' | 'Y')) && !ctrl {
                    match ask {
                        Ask::Delete(v) => {
                            self.selected.clear();
                            self.submit(Job::Delete(v));
                        }
                        // 作りかけのコピーを片付けてから終了する
                        Ask::Quit if self.jobs > 0 => {
                            self.progress.cancel.store(true, Relaxed);
                            self.quitting = true;
                            self.info("Stopping… (q: quit now)");
                        }
                        Ask::Quit => self.quit = true,
                    }
                } else {
                    self.info("Cancelled");
                }
            }
            Mode::Prompt(_) => self.key_prompt(k.code, ctrl),
        }
    }

    fn key_prompt(&mut self, code: KeyCode, ctrl: bool) {
        let Mode::Prompt(p) = &mut self.mode else { return };
        if let Some(f) = self.find.as_mut().filter(|_| p.kind == PromptKind::Find) {
            let last = f.found.hits.len().saturating_sub(1);
            let sel = match code {
                KeyCode::Up => Some(f.sel.saturating_sub(1)),
                KeyCode::Down => Some(f.sel + 1),
                KeyCode::Char('p') if ctrl => Some(f.sel.saturating_sub(1)),
                KeyCode::Char('n') if ctrl => Some(f.sel + 1),
                KeyCode::PageUp => Some(f.sel.saturating_sub(self.rows)),
                KeyCode::PageDown => Some(f.sel + self.rows),
                _ => None,
            };
            if let Some(s) = sel {
                f.sel = s.min(last);
                return;
            }
            if code == KeyCode::Enter {
                return self.accept_find();
            }
        }
        match code {
            KeyCode::Tab => return self.complete(1),
            KeyCode::BackTab => return self.complete(-1),
            KeyCode::Down if !p.cands.is_empty() => return self.complete(1),
            KeyCode::Up if !p.cands.is_empty() => return self.complete(-1),
            _ => {}
        }
        let before = p.text.clone();
        // 候補を選んだ状態で末尾から右へ進むと、それに決めて中の候補を出す
        let settle = code == KeyCode::Right && p.cand.is_some() && p.pos == p.text.len();
        let prev = p.text[..p.pos].char_indices().next_back().map_or(0, |(i, _)| i);
        let next = p.pos + p.text[p.pos..].chars().next().map_or(0, char::len_utf8);
        match code {
            KeyCode::Esc => return self.cancel_prompt(),
            KeyCode::Char('c') if ctrl => return self.cancel_prompt(),
            KeyCode::Enter => return self.accept_prompt(),
            KeyCode::Left => p.pos = prev,
            KeyCode::Right => p.pos = next,
            KeyCode::Home => p.pos = 0,
            KeyCode::End => p.pos = p.text.len(),
            KeyCode::Char('a') if ctrl => p.pos = 0,
            KeyCode::Char('e') if ctrl => p.pos = p.text.len(),
            KeyCode::Char('u') if ctrl => {
                p.text.drain(..p.pos);
                p.pos = 0;
            }
            KeyCode::Backspace => {
                p.text.drain(prev..p.pos);
                p.pos = prev;
            }
            KeyCode::Delete => {
                p.text.drain(p.pos..next);
            }
            KeyCode::Char(c) if !ctrl => {
                p.text.insert(p.pos, c);
                p.pos += c.len_utf8();
            }
            _ => {}
        }
        if p.text != before || settle {
            self.text_changed();
        }
    }

    fn cancel_prompt(&mut self) {
        self.find = None;
        self.trim = true;
        if let Mode::Prompt(p) = std::mem::replace(&mut self.mode, Mode::Normal)
            && p.kind == PromptKind::Filter
        {
            self.filter.clear();
            self.apply_filter();
        }
    }

    fn accept_prompt(&mut self) {
        let Mode::Prompt(p) = std::mem::replace(&mut self.mode, Mode::Normal) else { return };
        if p.text.is_empty() {
            return;
        }
        let r = match p.kind {
            // 一覧にある候補を選んだときは / を含まないこともある
            PromptKind::Filter if p.is_path() || p.cand.is_some() => return self.goto(p.text),
            PromptKind::Filter | PromptKind::Find => return,
            PromptKind::Rename => {
                let Some(old) = p.target else { return };
                if old.to_string_lossy() == p.text {
                    return;
                }
                if p.text.contains('/') {
                    return self.fail("Name cannot contain /");
                }
                ops::rename_noreplace(&self.cwd.join(&old), &self.cwd.join(&p.text)).map(|()| {
                    self.selected.remove(&old);
                })
            }
            PromptKind::Create => {
                let path = self.cwd.join(&p.text);
                if p.text.ends_with('/') {
                    if ops::exists(&path) {
                        return self.fail("Already exists");
                    }
                    fs::create_dir_all(&path)
                } else {
                    path.parent()
                        .map_or(Ok(()), fs::create_dir_all)
                        .and_then(|()| OpenOptions::new().write(true).create_new(true).open(&path))
                        .map(|_| ())
                }
            }
        };
        match r {
            Ok(()) => {
                self.focus = p.text.split('/').find(|s| !s.is_empty()).map(OsString::from);
                self.reload();
            }
            Err(e) => self.fail(e.to_string()),
        }
    }

    fn prompt(&mut self, kind: PromptKind, text: String, pos: usize) {
        self.mode = Mode::Prompt(Prompt {
            target: self.current().map(|e| e.name.clone()),
            kind,
            text,
            pos,
            cands: vec![],
            cands_for: None,
            cand: None,
            tab: false,
        });
    }

    fn key_normal(&mut self, code: KeyCode, ctrl: bool) {
        let page = self.rows.max(1) as isize;
        if ctrl {
            match code {
                KeyCode::Char('d') => self.step(page / 2),
                KeyCode::Char('u') => self.step(-page / 2),
                KeyCode::Char('c') if self.jobs > 0 => {
                    self.progress.cancel.store(true, Relaxed);
                    self.info("Cancelling…");
                }
                KeyCode::Char('c') => self.info("Press q to quit"),
                _ => {}
            }
            return;
        }
        if self.pick.is_some() {
            match code {
                KeyCode::Enter => return self.accept_pick(),
                KeyCode::Char('q') => return self.end_pick(),
                KeyCode::Esc if self.filter.is_empty() => return self.end_pick(),
                // 行き先を探すのに必要な操作だけを通す
                KeyCode::Char(
                    'j' | 'k' | 'h' | 'l' | 'g' | 'G' | '~' | '/' | '.' | 's' | 'S' | 'R' | 'a' | 'b' | 'f' | '?',
                ) => {}
                KeyCode::Char(_) => return,
                _ => {}
            }
        }
        // 読み込み中は表示と実体がずれるので、対象を取る操作を受け付けない
        if self.loading && matches!(code, KeyCode::Char('d' | 'D' | 'x' | 'y' | 'r' | 'm' | ' ')) {
            return self.info("Still loading");
        }
        match code {
            KeyCode::Char('j') | KeyCode::Down => self.step(1),
            KeyCode::Char('k') | KeyCode::Up => self.step(-1),
            KeyCode::PageDown => self.step(page),
            KeyCode::PageUp => self.step(-page),
            KeyCode::Char('g') | KeyCode::Home => self.cur = 0,
            KeyCode::Char('G') | KeyCode::End => self.step(isize::MAX),
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => self.leave(),
            KeyCode::Char('l') | KeyCode::Right => match self.current() {
                Some(e) if e.is_dir => self.open(),
                Some(_) if self.pick.is_some() => self.info("Not a directory"),
                Some(_) => self.open_menu(),
                None => {}
            },
            KeyCode::Char('m') => self.open_menu(),
            KeyCode::Enter => self.open(),
            KeyCode::Char('~') => {
                if let Some(h) = std::env::var_os("HOME") {
                    self.go(h.into(), None);
                }
            }
            KeyCode::Char('o') => {
                if let Some(p) = self.current().map(|e| self.cwd.join(&e.name)) {
                    self.xdg_open(&p);
                }
            }
            KeyCode::Char('e') => {
                if let Some(e) = self.current().filter(|e| !e.is_dir) {
                    self.external = Some(External::Edit(self.cwd.join(&e.name)));
                }
            }
            KeyCode::Char('!') => self.external = Some(External::Shell),

            KeyCode::Char(' ') => {
                if let Some(n) = self.current().map(|e| e.name.clone()) {
                    if !self.selected.remove(&n) {
                        self.selected.insert(n);
                    }
                    self.step(1);
                }
            }
            KeyCode::Char('v') => {
                for &i in &self.view {
                    let n = &self.entries[i].name;
                    if !self.selected.remove(n) {
                        self.selected.insert(n.clone());
                    }
                }
            }
            KeyCode::Char(c @ ('y' | 'x')) => {
                let t = self.targets();
                if !t.is_empty() {
                    let verb = if c == 'x' { "Cut" } else { "Yanked" };
                    self.info(format!("{verb} {} (p: paste)", ops::items(t.len())));
                    self.clip = Some((t, c == 'x'));
                    self.selected.clear();
                }
            }
            KeyCode::Char('p') => match self.clip.take() {
                Some((srcs, cut)) => {
                    if !cut {
                        self.clip = Some((srcs.clone(), false));
                    }
                    self.submit(Job::Paste { srcs, dir: self.cwd.clone(), cut });
                }
                None => self.info("Nothing to paste"),
            },
            KeyCode::Char('d') => {
                let t = self.targets();
                if !t.is_empty() {
                    self.remove(t);
                }
            }
            KeyCode::Char('D') => {
                let t = self.targets();
                if !t.is_empty() {
                    self.mode = Mode::Confirm(Ask::Delete(t));
                }
            }
            KeyCode::Char('u') => match self.undo.pop() {
                Some(v) => self.submit(Job::Restore(v)),
                None => self.info("Nothing to undo"),
            },
            KeyCode::Char('r') => {
                if let Some(e) = self.current() {
                    let s = e.name.to_string_lossy().into_owned();
                    // 拡張子の手前にカーソルを置く
                    let pos = match s.rfind('.') {
                        Some(i) if i > 0 && !e.is_dir => i,
                        _ => s.len(),
                    };
                    self.prompt(PromptKind::Rename, s, pos);
                }
            }
            KeyCode::Char('a') => self.prompt(PromptKind::Create, String::new(), 0),
            KeyCode::Char('/') => {
                let f = self.filter.clone();
                let n = f.len();
                self.prompt(PromptKind::Filter, f, n);
            }
            KeyCode::Char('f') => self.start_find(),
            KeyCode::Esc => {
                self.selected.clear();
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.apply_filter();
                }
            }
            KeyCode::Char('.') => {
                self.opts.hidden = !self.opts.hidden;
                self.info(if self.opts.hidden { "Hidden files: on" } else { "Hidden files: off" });
                self.reload();
            }
            KeyCode::Char('s') => self.sort_menu(),
            KeyCode::Char('b') => self.places_menu(),
            KeyCode::Char('S') => {
                self.opts.reverse = !self.opts.reverse;
                self.info(if self.opts.reverse { "Reverse order" } else { "Normal order" });
                self.reload();
            }
            KeyCode::Char('R') => self.reload(),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('q') if self.quitting => self.quit = true,
            KeyCode::Char('q') if self.jobs > 0 => self.mode = Mode::Confirm(Ask::Quit),
            KeyCode::Char('q') => self.quit = true,
            _ => {}
        }
    }

    // ---- メニューと行き先の選択 ----

    fn menu(&mut self, title: String, items: Vec<(char, String)>, sel: usize, kind: MenuKind) {
        self.mode = Mode::Menu(Menu { title, items, sel, kind });
    }

    fn open_menu(&mut self) {
        if self.loading {
            return self.info("Still loading");
        }
        let Some(path) = self.current().map(|e| self.cwd.join(&e.name)) else { return };
        let targets = self.targets();
        let title = match targets.as_slice() {
            [one] => one.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            v => ops::items(v.len()),
        };
        let remove =
            if self.remote { "Remove (forever)" } else { "Remove (trash)" };
        let items = vec![
            ('o', "Open".into()),
            ('m', "Move to...".into()),
            ('c', "Copy to...".into()),
            ('r', remove.into()),
        ];
        self.menu(title, items, 0, MenuKind::File { path, targets });
    }

    fn sort_menu(&mut self) {
        let mark = |on| if on { '*' } else { ' ' };
        let mut items: Vec<_> = SORTS
            .iter()
            .map(|&(k, s)| {
                let order = match s {
                    Sort::Name | Sort::Ext => "a-z",
                    Sort::Size => "largest",
                    Sort::Time => "newest",
                };
                (k, format!("{} {:<10} {order}", mark(s == self.opts.sort), s.label()))
            })
            .collect();
        items.push(('r', format!("{} reverse", mark(self.opts.reverse))));
        let sel = SORTS.iter().position(|s| s.1 == self.opts.sort).unwrap_or(0);
        self.menu("Sort by".into(), items, sel, MenuKind::Sort);
    }

    fn places_menu(&mut self) {
        let (mut items, mut paths) = (vec![], vec![]);
        for (i, (name, path)) in places::load().into_iter().enumerate() {
            let key = char::from_digit(i as u32 + 1, 10).unwrap_or(' ');
            items.push((key, name));
            paths.push(path);
        }
        items.push(('a', "Add this directory".into()));
        items.push(('e', "Edit places".into()));
        self.menu("Places".into(), items, 0, MenuKind::Places(paths));
    }

    fn key_menu(&mut self, code: KeyCode, ctrl: bool) {
        let Mode::Menu(m) = &mut self.mode else { return };
        let last = m.items.len() - 1;
        match code {
            KeyCode::Char('c') if ctrl => self.mode = Mode::Normal,
            KeyCode::Char('j') | KeyCode::Down => m.sel = if m.sel == last { 0 } else { m.sel + 1 },
            KeyCode::Char('k') | KeyCode::Up => m.sel = if m.sel == 0 { last } else { m.sel - 1 },
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter => {
                let i = m.sel;
                self.choose(i);
            }
            KeyCode::Char('h' | 'q') | KeyCode::Left | KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Char(c) if !ctrl && c != ' ' => {
                if let Some(i) = m.items.iter().position(|i| i.0 == c) {
                    self.choose(i);
                }
            }
            _ => {}
        }
    }

    fn choose(&mut self, i: usize) {
        let Mode::Menu(m) = std::mem::replace(&mut self.mode, Mode::Normal) else { return };
        match m.kind {
            MenuKind::File { path, targets } => self.choose_file(m.items[i].0, path, targets),
            MenuKind::Sort => {
                match SORTS.get(i) {
                    Some(s) => self.opts.sort = s.1,
                    None => self.opts.reverse = !self.opts.reverse,
                }
                self.reload();
            }
            MenuKind::Places(mut paths) => {
                if i < paths.len() {
                    return self.go(paths.swap_remove(i), None);
                }
                if i == paths.len() {
                    return match places::add(&self.cwd) {
                        Ok(()) => self.info("Added to places"),
                        Err(e) => self.fail(e.to_string()),
                    };
                }
                match places::file() {
                    Some(f) if f.exists() => self.external = Some(External::Edit(f)),
                    _ => self.info("No places file yet: add a directory first"),
                }
            }
        }
    }

    fn choose_file(&mut self, key: char, path: PathBuf, targets: Vec<PathBuf>) {
        match key {
            'o' => {
                if path.is_dir() {
                    self.go(path, None);
                } else {
                    self.open_file(path);
                }
            }
            'r' => self.remove(targets),
            _ => {
                self.selected.clear();
                self.pick = Some(Pick {
                    srcs: targets,
                    cut: key == 'm',
                    origin: self.cwd.clone(),
                    cur: self.cur,
                });
            }
        }
    }

    /// ゴミ箱へ移す。リモートにはゴミ箱がないので、確認のうえ完全に削除する。
    fn remove(&mut self, targets: Vec<PathBuf>) {
        if self.remote {
            self.mode = Mode::Confirm(Ask::Delete(targets));
        } else {
            self.selected.clear();
            self.submit(Job::Trash(targets));
        }
    }

    fn accept_pick(&mut self) {
        let Some(p) = &self.pick else { return };
        if p.cut && p.origin == self.cwd {
            return self.info("Already here: open another directory first");
        }
        let job = Job::Paste { srcs: p.srcs.clone(), dir: self.cwd.clone(), cut: p.cut };
        self.submit(job);
        self.end_pick();
    }

    /// 選択を終え、操作を始めた場所に戻る。
    fn end_pick(&mut self) {
        let Some(p) = self.pick.take() else { return };
        if p.origin != self.cwd {
            let name = p.srcs.first().and_then(|s| s.file_name()).map(|n| n.to_owned());
            self.go(p.origin, name);
            // 移動で元の項目が消えていても、近い位置にとどまる
            self.cur = p.cur;
        }
    }

    fn open(&mut self) {
        let Some(e) = self.current() else { return };
        let p = self.cwd.join(&e.name);
        if e.is_dir {
            self.go(p, None);
        } else {
            self.open_file(p);
        }
    }

    fn open_file(&mut self, p: PathBuf) {
        match open::rule_for(&p) {
            Some(r) if r.tui => {
                self.external = Some(External::Run(r.cmd, p));
                return;
            }
            Some(r) => {
                let name = r.cmd.split_whitespace().next().unwrap_or("").to_owned();
                return self.launch(open::command(&r.cmd, &p), name);
            }
            None => {}
        }
        // HTML は見る目的が多いのでブラウザに渡す (編集は e)
        let html = p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| ["html", "htm", "xhtml"].iter().any(|x| e.eq_ignore_ascii_case(x)));
        if html {
            return self.xdg_open(&p);
        }
        // プレビュー済みならその判定を使い、読み直し (リモートでは通信) を避ける
        let text = match &self.preview {
            Preview::Text(_) if self.preview_for.as_ref() == Some(&p) => true,
            Preview::Image(_) | Preview::Sixel { .. } if self.preview_for.as_ref() == Some(&p) => false,
            _ => listing::is_text(&p),
        };
        if text {
            self.external = Some(External::Edit(p));
        } else {
            self.xdg_open(&p);
        }
    }

    fn xdg_open(&mut self, p: &Path) {
        let name = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let mut cmd = Command::new(name);
        cmd.arg(p);
        self.launch(cmd, name.into());
    }

    /// gloomymanager から切り離して起動する。
    fn launch(&mut self, mut cmd: Command, name: String) {
        match cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
        {
            Ok(mut c) => {
                // ゾンビを残さないよう回収する
                let tx = self.tx.clone();
                self.info(format!("Opened with {name}"));
                thread::spawn(move || {
                    if c.wait().is_ok_and(|s| s.code() == Some(127)) {
                        let _ = tx.send(Msg::LaunchFailed(format!("{name}: command not found")));
                    }
                });
            }
            Err(e) => self.fail(format!("{name}: {e}")),
        }
    }
}
