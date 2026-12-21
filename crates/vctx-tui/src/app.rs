//! TUI application state. All state transitions happen here, synchronously
//! and without I/O: `on_key` mutates the app and returns a [`Cmd`] when the
//! event loop must talk to the server; responses come back as [`AppEvent`]s.
//! This keeps the interesting logic (tree, selection, review decisions,
//! markdown) testable without a terminal or a server.

use std::collections::{BTreeSet, HashMap};

use serde_json::Value;

pub const MODES: [&str; 4] = ["hybrid", "keyword", "vector", "regex"];
pub const FILTERS: [(Option<&str>, &str); 4] = [
    (Some("awaitingReviewer"), "awaiting review"),
    (Some("conflicted"), "conflicted"),
    (Some("partiallyApplied"), "partially applied"),
    (None, "all"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Browse,
    Search,
    Changes,
    People,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeMeta {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub version: i64,
    pub protected: bool,
    pub path: String,
}

impl NodeMeta {
    /// Parse a tree child; join its path under the queried folder path.
    pub fn from_json(v: &Value, parent: &str) -> Self {
        let name = v["name"].as_str().unwrap_or("?").to_string();
        let path = if parent.is_empty() {
            name.clone()
        } else {
            format!("{parent}/{name}")
        };
        Self {
            id: v["id"].as_str().unwrap_or("").to_string(),
            name,
            kind: v["kind"].as_str().unwrap_or("file").to_string(),
            version: v["version"].as_i64().unwrap_or(0),
            protected: v["protected"].as_bool().unwrap_or(false),
            path,
        }
    }
}

fn sort_nodes(nodes: &mut [NodeMeta]) {
    nodes.sort_by(|a, b| {
        (b.kind == "folder")
            .cmp(&(a.kind == "folder"))
            .then_with(|| a.name.cmp(&b.name))
    });
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlatRow {
    pub depth: usize,
    pub node: NodeMeta,
    pub open: bool,
}

/// Depth-first flatten of the lazily-cached tree: only expanded folders
/// contribute their (cached) children.
pub fn flatten_tree(
    cache: &HashMap<String, Vec<NodeMeta>>,
    expanded: &BTreeSet<String>,
) -> Vec<FlatRow> {
    let mut out = Vec::new();
    fn walk(
        path: &str,
        depth: usize,
        cache: &HashMap<String, Vec<NodeMeta>>,
        expanded: &BTreeSet<String>,
        out: &mut Vec<FlatRow>,
    ) {
        let Some(children) = cache.get(path) else {
            return;
        };
        for c in children {
            let open = c.kind == "folder" && expanded.contains(&c.path);
            out.push(FlatRow {
                depth,
                node: c.clone(),
                open,
            });
            if c.kind == "folder" && open {
                walk(&c.path, depth + 1, cache, expanded, out);
            }
        }
    }
    walk("", 0, cache, expanded, &mut out);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Text,
    Heading(u8),
    Bullet,
    Quote,
    Code,
    CodeFence,
}

/// Classify one markdown line; `in_code` tracks fenced blocks.
pub fn classify<'a>(line: &'a str, in_code: &mut bool) -> (LineKind, &'a str) {
    if line.trim_start().starts_with("```") {
        *in_code = !*in_code;
        return (LineKind::CodeFence, line.trim());
    }
    if *in_code {
        return (LineKind::Code, line);
    }
    let t = line.trim_start();
    if let Some(hash) = t.find(|c: char| c != '#') {
        if t[..hash].chars().all(|c| c == '#') && t[hash..].starts_with(' ') && hash <= 6 {
            return (LineKind::Heading(hash as u8), t);
        }
    } else if t.chars().all(|c| c == '#') && !t.is_empty() {
        return (LineKind::Heading(t.len() as u8), t);
    }
    if t.starts_with("- ") || t.starts_with("* ") {
        return (LineKind::Bullet, t);
    }
    if t.starts_with("> ") {
        return (LineKind::Quote, t);
    }
    (LineKind::Text, line)
}

pub fn clamp_sel(sel: usize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        sel.min(len - 1)
    }
}

/// A partial-resolve plan from the picked set: picked pending edits are
/// accepted, the other pending ones rejected (settled edits are untouched).
pub fn resolve_plan(
    edits: &[Value],
    picked: &BTreeSet<String>,
) -> Option<(Vec<String>, Vec<String>)> {
    let mut accept = Vec::new();
    let mut reject = Vec::new();
    for e in edits {
        if e["resolution"].as_str() != Some("pending") {
            continue;
        }
        let id = e["id"].as_str()?.to_string();
        if picked.contains(&id) {
            accept.push(id);
        } else {
            reject.push(id);
        }
    }
    if accept.is_empty() || reject.is_empty() {
        None // not a mix — use plain accept/reject
    } else {
        Some((accept, reject))
    }
}

/// I/O the event loop must perform after a key.
#[derive(Debug, Clone)]
pub enum Cmd {
    LoadTree(String),
    OpenFile(String),
    LoadHistory(String),
    RunSearch,
    LoadChanges,
    LoadChange(String),
    LoadDiff {
        request: u64,
        edit: Value,
    },
    Accept(String),
    Reject(String),
    Resolve {
        id: String,
        accept: Vec<String>,
        reject: Vec<String>,
    },
    LoadPeople,
    /// Suspend the TUI, open $EDITOR on the current content; on save the
    /// event loop PUTs (or POSTs, for a new path).
    EditExisting {
        id: String,
        path: String,
        base: i64,
        content: String,
    },
    EditNew {
        path: String,
    },
}

/// Async results fed back into `App::apply`.
#[derive(Debug)]
pub enum AppEvent {
    Whoami(Result<Value, String>),
    Tree {
        path: String,
        result: Result<Vec<NodeMeta>, String>,
    },
    File(Result<Value, String>),
    History(Result<Vec<Value>, String>),
    SearchDone(Result<Vec<Value>, String>),
    Changes(Result<Vec<Value>, String>),
    ChangeDetail(Result<(Value, Vec<Value>), String>),
    Diff {
        request: u64,
        result: Result<DiffContent, String>,
    },
    /// Accept / reject / resolve / save / create finished.
    Done(Result<String, String>),
    People(Result<(Vec<Value>, Vec<Value>), String>),
}

#[derive(Debug, Clone, Default)]
pub struct FileView {
    pub id: String,
    pub path: String,
    pub version: i64,
    pub protected: bool,
    pub content: String,
    pub scroll: usize,
}

#[derive(Debug)]
pub struct DiffContent {
    pub summary: String,
    pub body: String,
    pub unified: bool,
}

pub struct DiffView {
    request: u64,
    pub path: String,
    pub result: Option<Result<DiffContent, String>>,
    pub row: usize,
    pub column: u16,
}

impl DiffView {
    pub fn scroll(&mut self, delta: i32) {
        if let Some(Ok(content)) = &self.result {
            self.row = self
                .row
                .saturating_add_signed(delta as isize)
                .min(content.body.lines().count().saturating_sub(1));
        }
    }

    fn pan(&mut self, delta: i16) {
        if let Some(Ok(content)) = &self.result {
            let max_width = content
                .body
                .lines()
                .map(|line| line.len() + 3 * line.bytes().filter(|byte| *byte == b'\t').count())
                .max()
                .unwrap_or(0);
            self.column = self
                .column
                .saturating_add_signed(delta)
                .min(u16::try_from(max_width.saturating_sub(1)).unwrap_or(u16::MAX));
        }
    }
}

pub struct App {
    pub me: Option<Value>,
    pub server: String,
    pub screen: Screen,
    pub show_help: bool,
    pub quit: bool,
    pub status: String,

    // browse
    pub tree_cache: HashMap<String, Vec<NodeMeta>>,
    pub expanded: BTreeSet<String>,
    pub tree_sel: usize,
    pub file: Option<FileView>,
    pub history: Option<Vec<Value>>,

    // search
    pub query: String,
    pub typing: bool,
    pub mode: usize,
    /// None = server default; toggled with `x` (hybrid only).
    pub expand_toggle: Option<bool>,
    pub results: Vec<Value>,
    pub res_sel: usize,

    // review
    pub filter: usize,
    pub changes: Vec<Value>,
    pub ch_sel: usize,
    pub detail: Option<(Value, Vec<Value>)>,
    pub det_sel: usize,
    pub picked: BTreeSet<String>,
    pub diff: Option<DiffView>,
    diff_request: u64,

    // people
    pub people_tab: usize,
    pub members: Vec<Value>,
    pub groups: Vec<Value>,
}

impl App {
    pub fn new(server: String) -> Self {
        Self {
            me: None,
            server,
            screen: Screen::Browse,
            show_help: false,
            quit: false,
            status: String::new(),
            tree_cache: HashMap::new(),
            expanded: BTreeSet::new(),
            tree_sel: 0,
            file: None,
            history: None,
            query: String::new(),
            typing: false,
            mode: 0,
            expand_toggle: None,
            results: Vec::new(),
            res_sel: 0,
            filter: 0,
            changes: Vec::new(),
            ch_sel: 0,
            detail: None,
            det_sel: 0,
            picked: BTreeSet::new(),
            diff: None,
            diff_request: 0,
            people_tab: 0,
            members: Vec::new(),
            groups: Vec::new(),
        }
    }

    pub fn set_status(&mut self, msg: String) {
        self.status = msg;
    }

    fn rows(&self) -> Vec<FlatRow> {
        flatten_tree(&self.tree_cache, &self.expanded)
    }

    fn move_sel(&mut self, delta: i32) {
        let len = self.rows().len();
        let next = self.tree_sel as i64 + delta as i64;
        self.tree_sel = next.clamp(0, len.saturating_sub(1) as i64) as usize;
    }

    /// Handle a plain-key press. Returns a command for the event loop.
    pub fn on_key(&mut self, code: char, upper: bool) -> Option<Cmd> {
        if self.show_help {
            self.show_help = false;
            return None;
        }
        // "New file path>" input in Browse captures everything.
        if self.typing && self.screen == Screen::Browse {
            return match code {
                '\n' => {
                    self.typing = false;
                    self.submit_new_path()
                }
                '\x08' => {
                    self.query.pop();
                    None
                }
                '\x1b' => {
                    self.typing = false;
                    self.query.clear();
                    self.status = "cancelled".into();
                    None
                }
                c if !c.is_control() => {
                    self.query.push(c);
                    None
                }
                _ => None,
            };
        }
        // Global navigation always wins over screen keys except typing.
        if !self.typing {
            match code {
                'q' => {
                    self.quit = true;
                    return None;
                }
                '?' => {
                    self.show_help = true;
                    return None;
                }
                '1' => {
                    self.screen = Screen::Browse;
                    return None;
                }
                '2' => {
                    self.screen = Screen::Search;
                    return None;
                }
                '3' => {
                    self.screen = Screen::Changes;
                    if self.changes.is_empty() {
                        return Some(Cmd::LoadChanges);
                    }
                    return None;
                }
                '4' => {
                    self.screen = Screen::People;
                    return Some(Cmd::LoadPeople);
                }
                _ => {}
            }
        }

        match self.screen {
            Screen::Browse => self.browse_key(code, upper),
            Screen::Search => self.search_key(code),
            Screen::Changes => self.changes_key(code),
            Screen::People => match code {
                't' => {
                    self.people_tab = (self.people_tab + 1) % 2;
                    None
                }
                'q' | '4' => None,
                _ => None,
            },
        }
    }

    fn browse_key(&mut self, code: char, _upper: bool) -> Option<Cmd> {
        if self.typing {
            return None;
        }
        let rows = self.rows();
        match code {
            'j' | ']' => {
                self.move_sel(1);
                None
            }
            'k' | '[' => {
                self.move_sel(-1);
                None
            }
            'l' | '\n' => {
                let row = rows.get(self.tree_sel)?;
                if row.node.kind == "folder" {
                    // Toggle; expand lazily loads (placeholder prevents
                    // double-loads while the request is in flight).
                    if self.expanded.remove(&row.node.path) {
                        return None;
                    }
                    self.expanded.insert(row.node.path.clone());
                    if !self.tree_cache.contains_key(&row.node.path) {
                        self.tree_cache.insert(row.node.path.clone(), Vec::new());
                        return Some(Cmd::LoadTree(row.node.path.clone()));
                    }
                    None
                } else {
                    self.history = None;
                    Some(Cmd::OpenFile(row.node.id.clone()))
                }
            }
            'h' => {
                if let Some(row) = rows.get(self.tree_sel) {
                    if row.node.kind == "folder" {
                        self.expanded.remove(&row.node.path);
                    }
                }
                None
            }
            'r' => {
                // Refresh the deepest expanded ancestor of the cursor.
                let path = rows
                    .get(self.tree_sel)
                    .map(|r| ancestor_folder(&r.node))
                    .unwrap_or_default();
                Some(Cmd::LoadTree(path))
            }
            'e' => self.file.clone().map(|f| Cmd::EditExisting {
                id: f.id,
                path: f.path,
                base: f.version,
                content: f.content,
            }),
            'N' => {
                self.typing = true;
                self.status = "new file path> ".into();
                None
            }
            'v' => {
                if self.file.is_some() {
                    self.history = None;
                    let id = self.file.as_ref().map(|f| f.id.clone()).unwrap();
                    return Some(Cmd::LoadHistory(id));
                }
                None
            }
            '\x1b' => {
                self.history = None;
                None
            }
            _ => None,
        }
    }

    fn search_key(&mut self, code: char) -> Option<Cmd> {
        if self.typing {
            return match code {
                '\n' => {
                    self.typing = false;
                    if self.query.trim().is_empty() {
                        return None;
                    }
                    Some(Cmd::RunSearch)
                }
                '\x08' => {
                    self.query.pop();
                    None
                }
                '\x1b' => {
                    self.typing = false;
                    None
                }
                c if !c.is_control() => {
                    self.query.push(c);
                    None
                }
                _ => None,
            };
        }
        match code {
            '/' => {
                self.typing = true;
                None
            }
            't' => {
                self.mode = (self.mode + 1) % MODES.len();
                None
            }
            'x' => {
                self.expand_toggle = match self.expand_toggle {
                    None => Some(false),
                    Some(false) => Some(true),
                    Some(true) => None,
                };
                None
            }
            'j' => {
                self.res_sel = clamp_sel(self.res_sel + 1, self.results.len());
                None
            }
            'k' => {
                self.res_sel = self.res_sel.saturating_sub(1);
                None
            }
            '\n' => {
                let id = self
                    .results
                    .get(self.res_sel)
                    .and_then(|h| h["fileId"].as_str())
                    .map(str::to_string)?;
                self.history = None;
                Some(Cmd::OpenFile(id))
            }
            _ => None,
        }
    }

    fn changes_key(&mut self, code: char) -> Option<Cmd> {
        if let Some(diff) = &mut self.diff {
            // Decision shortcuts never run while a reviewer is reading a diff.
            match code {
                'j' => diff.scroll(1),
                'k' => diff.scroll(-1),
                'h' => diff.pan(-8),
                'l' => diff.pan(8),
                '\x1b' => self.diff = None,
                _ => {}
            }
            return None;
        }
        // Detail view handles its own keys when open.
        if let Some((change, edits)) = &self.detail {
            let cid = change["id"].as_str().unwrap_or("").to_string();
            match code {
                'j' => {
                    self.det_sel = clamp_sel(self.det_sel + 1, edits.len());
                    None
                }
                'k' => {
                    self.det_sel = self.det_sel.saturating_sub(1);
                    None
                }
                '\n' => {
                    let edit = edits.get(self.det_sel)?.clone();
                    self.diff_request += 1;
                    self.diff = Some(DiffView {
                        request: self.diff_request,
                        path: edit["targetPath"].as_str().unwrap_or("?").to_owned(),
                        result: None,
                        row: 0,
                        column: 0,
                    });
                    Some(Cmd::LoadDiff {
                        request: self.diff_request,
                        edit,
                    })
                }
                ' ' => {
                    if let Some(id) = edits
                        .get(self.det_sel)
                        .and_then(|e| e["id"].as_str())
                        .map(str::to_string)
                    {
                        if self.picked.remove(&id) {
                            self.status = "edit unmarked".into();
                        } else {
                            self.picked.insert(id.clone());
                            self.status = "edit marked ACCEPT".into();
                        }
                    }
                    None
                }
                'a' => Some(Cmd::Accept(cid)),
                'r' => Some(Cmd::Reject(cid)),
                'x' => {
                    if !edits
                        .iter()
                        .any(|e| e["resolution"].as_str() == Some("pending"))
                    {
                        self.status = "no pending edits left to decide".into();
                        return None;
                    }
                    match resolve_plan(edits, &self.picked) {
                        Some((accept, reject)) => Some(Cmd::Resolve {
                            id: cid,
                            accept,
                            reject,
                        }),
                        None => {
                            self.status =
                                "mark some edits with SPACE for a partial resolve (or use a/r)"
                                    .into();
                            None
                        }
                    }
                }
                '\x1b' => {
                    self.detail = None;
                    self.picked.clear();
                    None
                }
                _ => None,
            }
        } else {
            match code {
                'f' => {
                    self.filter = (self.filter + 1) % FILTERS.len();
                    Some(Cmd::LoadChanges)
                }
                'j' => {
                    self.ch_sel = clamp_sel(self.ch_sel + 1, self.changes.len());
                    None
                }
                'k' => {
                    self.ch_sel = self.ch_sel.saturating_sub(1);
                    None
                }
                '\n' => {
                    let id = self
                        .changes
                        .get(self.ch_sel)
                        .and_then(|c| c["id"].as_str())
                        .map(str::to_string)?;
                    Some(Cmd::LoadChange(id))
                }
                'r' if !self.changes.is_empty() => Some(Cmd::LoadChanges),
                _ => None,
            }
        }
    }

    /// Feed an async result back into the state.
    pub fn apply(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Whoami(Ok(v)) => self.me = Some(v),
            AppEvent::Whoami(Err(e)) => self.status = format!("whoami: {e}"),
            AppEvent::Tree { path, result } => match result {
                Ok(mut kids) => {
                    sort_nodes(&mut kids);
                    if kids.is_empty() {
                        self.status = format!("{path}/ (empty)");
                    }
                    self.tree_cache.insert(path, kids);
                }
                Err(e) => {
                    self.tree_cache.remove(&path);
                    self.status = format!("tree: {e}");
                }
            },
            AppEvent::File(Ok(v)) => {
                let node = &v["node"];
                self.file = Some(FileView {
                    id: node["id"].as_str().unwrap_or("").to_string(),
                    path: node["path"].as_str().unwrap_or("?").to_string(),
                    version: node["version"].as_i64().unwrap_or(0),
                    protected: node["protected"].as_bool().unwrap_or(false),
                    content: v["content"].as_str().unwrap_or("").to_string(),
                    scroll: 0,
                });
            }
            AppEvent::File(Err(e)) => self.status = format!("open: {e}"),
            AppEvent::History(Ok(h)) => self.history = Some(h),
            AppEvent::History(Err(e)) => self.status = format!("history: {e}"),
            AppEvent::SearchDone(Ok(r)) => {
                self.status = format!("{} result(s)", r.len());
                self.results = r;
                self.res_sel = 0;
            }
            AppEvent::SearchDone(Err(e)) => self.status = format!("search: {e}"),
            AppEvent::Changes(Ok(c)) => {
                self.status = format!("{} change(s)", c.len());
                self.changes = c;
                self.ch_sel = 0;
                self.detail = None;
                self.diff = None;
            }
            AppEvent::Changes(Err(e)) => self.status = format!("changes: {e}"),
            AppEvent::ChangeDetail(Ok((c, edits))) => {
                self.detail = Some((c, edits));
                self.diff = None;
                self.det_sel = 0;
                self.picked.clear();
            }
            AppEvent::ChangeDetail(Err(e)) => self.status = format!("change: {e}"),
            AppEvent::Diff { request, result } => {
                if let Some(diff) = self.diff.as_mut().filter(|diff| diff.request == request) {
                    diff.result = Some(result);
                }
            }
            AppEvent::Done(Ok(msg)) => {
                self.status = msg;
                self.detail = None;
                self.diff = None;
                self.picked.clear();
            }
            AppEvent::Done(Err(e)) => {
                self.status = e;
            }
            AppEvent::People(Ok((members, groups))) => {
                self.members = members;
                self.groups = groups;
            }
            AppEvent::People(Err(e)) => self.status = format!("people: {e}"),
        }
    }

    /// Consume the pending "new file path" typing into a command.
    pub fn submit_new_path(&mut self) -> Option<Cmd> {
        let path = self.query.trim().to_string();
        self.query.clear();
        if path.is_empty() {
            self.status = "cancelled".into();
            None
        } else {
            Some(Cmd::EditNew { path })
        }
    }
}

/// The folder a row lives in ("" for root children).
fn ancestor_folder(node: &NodeMeta) -> String {
    match node.path.rfind('/') {
        Some(i) => node.path[..i].to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, kind: &str, parent: &str) -> NodeMeta {
        NodeMeta::from_json(
            &serde_json::json!({"id": name, "name": name, "kind": kind, "version": 1}),
            parent,
        )
    }

    #[test]
    fn flatten_walks_only_expanded_folders_and_sorts() {
        let mut cache = HashMap::new();
        let mut root = vec![node("zeta.md", "file", ""), node("guides", "folder", "")];
        sort_nodes(&mut root);
        cache.insert(String::new(), root);
        cache.insert("guides".into(), vec![node("runbook.md", "file", "guides")]);

        // Collapsed: two root rows, folders first.
        let rows = flatten_tree(&cache, &BTreeSet::new());
        assert_eq!(
            rows.iter()
                .map(|r| r.node.path.as_str())
                .collect::<Vec<_>>(),
            vec!["guides", "zeta.md"]
        );

        // Expanded: children appear, depth 1, in sort order.
        let expanded: BTreeSet<String> = ["guides".to_string()].into_iter().collect();
        let rows = flatten_tree(&cache, &expanded);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].node.path, "guides/runbook.md");
        assert!(rows[0].open);
    }

    #[test]
    fn markdown_classification() {
        let mut code = false;
        assert_eq!(
            classify("# Title", &mut code),
            (LineKind::Heading(1), "# Title")
        );
        assert_eq!(
            classify("### Sub head", &mut code),
            (LineKind::Heading(3), "### Sub head")
        );
        assert_eq!(classify("- item", &mut code), (LineKind::Bullet, "- item"));
        assert_eq!(classify("> quote", &mut code), (LineKind::Quote, "> quote"));
        assert_eq!(
            classify("plain prose", &mut code),
            (LineKind::Text, "plain prose")
        );

        assert_eq!(
            classify("```rust", &mut code),
            (LineKind::CodeFence, "```rust")
        );
        assert!(code);
        assert_eq!(
            classify("let x = 1;", &mut code),
            (LineKind::Code, "let x = 1;")
        );
        assert_eq!(
            classify("# not a heading", &mut code),
            (LineKind::Code, "# not a heading")
        );
        assert_eq!(classify("```", &mut code), (LineKind::CodeFence, "```"));
        assert!(!code);
    }

    #[test]
    fn clamp_selects_last_item_not_len() {
        assert_eq!(clamp_sel(9, 3), 2);
        assert_eq!(clamp_sel(0, 0), 0);
    }

    #[test]
    fn resolve_plan_marks_pending_only_and_requires_a_mix() {
        let edits = serde_json::json!([
            {"id": "e1", "resolution": "pending"},
            {"id": "e2", "resolution": "pending"},
            {"id": "e3", "resolution": "applied"},
        ]);
        let edits = edits.as_array().unwrap();

        // Pick e1 -> accept e1, reject e2; the applied e3 is left out.
        let picked: BTreeSet<String> = ["e1".to_string()].into_iter().collect();
        let (a, r) = resolve_plan(edits, &picked).unwrap();
        assert_eq!(a, vec!["e1"]);
        assert_eq!(r, vec!["e2"]);

        // Nothing picked -> everything rejected -> not a mix.
        assert!(resolve_plan(edits, &BTreeSet::new()).is_none());
        // Everything picked -> everything accepted -> not a mix.
        let all: BTreeSet<String> = ["e1".to_string(), "e2".to_string()].into_iter().collect();
        assert!(resolve_plan(edits, &all).is_none());
    }

    #[test]
    fn ancestor_folder_of_root_child_is_root() {
        assert_eq!(ancestor_folder(&node("a.md", "file", "")).as_str(), "");
        assert_eq!(
            ancestor_folder(&node("x.md", "file", "guides/deep")).as_str(),
            "guides/deep"
        );
    }
}
