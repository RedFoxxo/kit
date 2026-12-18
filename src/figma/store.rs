//! File snapshots: downloaded once per version, kept in memory and on disk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use indexmap::IndexMap;

use crate::figma::Clock;
use crate::figma::http::{Fail, Http, Res, fail, get_json};
use crate::figma::types::{
    ComponentMeta, FileResponse, MetaResponse, Node, NodesResponse, StyleMeta,
};
use crate::format::{encode_component as js_encode, js};

/// Where a snapshot came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Downloaded through Figma's REST API.
    Rest,
    /// Read from the plugin running in the open file.
    Live,
}

/// A node's text and name with case and accents folded, for search.
pub struct Folded {
    pub text: Option<String>,
    pub name: String,
}

/// A file snapshot with a parent index, so any node's page, section and screen are
/// found without a request. Nodes live in one list, in the order the TypeScript
/// build's map held them (answers list them in that order).
pub struct FigmaFile {
    pub key: String,
    pub name: String,
    pub version: String,
    pub last_modified: String,
    /// True when edits made through the plugin are not in this REST snapshot yet.
    pub stale: bool,
    /// Why this is not the newest version, when Figma could not be asked for it.
    pub notice: Option<String>,
    pub source: Source,
    pub styles: IndexMap<String, StyleMeta>,
    pub components: IndexMap<String, ComponentMeta>,
    pub component_sets: IndexMap<String, ComponentMeta>,
    nodes: Vec<Node>,
    kids: Vec<Vec<usize>>,
    parents: Vec<Option<usize>>,
    index: HashMap<String, usize>,
    /// Folded text and names, made by the first search and kept as long as the snapshot.
    folded: OnceLock<Vec<Folded>>,
}

pub const DOCUMENT: usize = 0;

/// Pages, sections and the rows and grid that hold slides: nodes that group screens
/// and are not screens themselves.
pub fn is_container(kind: &str) -> bool {
    matches!(kind, "CANVAS" | "SECTION" | "SLIDE_GRID" | "SLIDE_ROW")
}

impl FigmaFile {
    pub fn new(key: &str, raw: FileResponse, stale: bool) -> Self {
        let mut file = FigmaFile {
            key: key.to_string(),
            name: raw.name,
            version: raw.version,
            last_modified: raw.last_modified,
            stale,
            notice: None,
            source: Source::Rest,
            styles: raw.styles.unwrap_or_default(),
            components: raw.components.unwrap_or_default(),
            component_sets: raw.component_sets.unwrap_or_default(),
            nodes: Vec::new(),
            kids: Vec::new(),
            parents: Vec::new(),
            index: HashMap::new(),
            folded: OnceLock::new(),
        };
        // (node, parent slot, position among the parent's children)
        let mut stack: Vec<(Node, Option<usize>, usize)> = vec![(raw.document, None, 0)];
        while let Some((mut node, parent, position)) = stack.pop() {
            let at = file.nodes.len();
            let children = node.children.take().unwrap_or_default();
            file.kids.push(vec![usize::MAX; children.len()]);
            file.parents.push(parent);
            if let Some(p) = parent {
                file.kids[p][position] = at;
            }
            file.index.insert(node.id.clone(), at);
            file.nodes.push(node);
            stack.extend(
                children
                    .into_iter()
                    .enumerate()
                    .map(|(i, c)| (c, Some(at), i)),
            );
        }
        file
    }

    /// Every node's folded text and name, in `all()` order. Folding (NFD, accents dropped)
    /// is slow on a big file, so it happens once per snapshot.
    pub fn folded(&self) -> &[Folded] {
        self.folded.get_or_init(|| {
            self.nodes
                .iter()
                .map(|node| Folded {
                    text: node.characters.as_deref().map(js::fold),
                    name: js::fold(&node.name),
                })
                .collect()
        })
    }

    /// The node with this id.
    pub fn find(&self, id: &str) -> Option<usize> {
        self.index.get(id).copied()
    }

    pub fn node(&self, at: usize) -> &Node {
        &self.nodes[at]
    }

    pub fn children(&self, at: usize) -> &[usize] {
        &self.kids[at]
    }

    pub fn parent(&self, at: usize) -> Option<usize> {
        self.parents[at]
    }

    pub fn pages(&self) -> &[usize] {
        self.children(DOCUMENT)
    }

    /// Every node, in the snapshot's order.
    pub fn all(&self) -> impl Iterator<Item = usize> + '_ {
        0..self.nodes.len()
    }

    /// The screen a node belongs to: its outermost ancestor (or itself) that sits
    /// directly on a page or in a section (or a slide row) and is not a container itself.
    pub fn frame_of(&self, at: usize) -> Option<usize> {
        let mut current = at;
        loop {
            let parent = self.parent(current)?;
            if is_container(&self.node(parent).kind) && !is_container(&self.node(current).kind) {
                return Some(current);
            }
            current = parent;
        }
    }

    /// `Page › Section` path above a node, without the node itself.
    pub fn location(&self, at: usize) -> String {
        let mut names = Vec::new();
        let mut parent = self.parent(at);
        while let Some(p) = parent {
            let node = self.node(p);
            if node.kind == "DOCUMENT" {
                break;
            }
            if node.kind == "CANVAS" || node.kind == "SECTION" {
                names.push(js::trim(&node.name));
            }
            parent = self.parent(p);
        }
        names.reverse();
        names.join(" › ")
    }
}

/// Same version for this long: no request at all.
const RECHECK_MS: f64 = 60_000.0;

/// How long REST may be expected to lag behind a plugin edit; after that, a version that did not move is the truth.
const EDIT_GRACE_MS: f64 = 60_000.0;

/// Stack for reading a file: serde recurses once per nesting level and a design can nest deeply.
const PARSE_STACK: usize = 256 * 1024 * 1024;

struct State {
    memory: HashMap<String, (Arc<FigmaFile>, f64)>,
    /// Snapshot version as it was before a plugin edit, per file, and when the edit was made, until REST reports a newer one.
    edited: HashMap<String, (String, f64)>,
    /// One lock per file: parallel calls on a cold file download it once.
    loading: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// Node sizes asked of Figma without loading the file, by `file key/node id`, and when.
    boxes: HashMap<String, (NodeInfo, f64)>,
}

/// What a render needs to know about a node, without the whole file.
#[derive(Debug, Clone)]
pub struct NodeInfo {
    /// The file's name, for "no node …" answers.
    pub file_name: String,
    /// Names the snapshot the size belongs to; renders are cached under it.
    pub version: String,
    /// The node's name and size, or `None` when the file has no such node.
    pub node: Option<(String, f64, f64)>,
}

/// Reads a downloaded file on a thread with room for deep nesting (serde_json's depth limit is off).
async fn read_file(
    body: Vec<u8>,
    key: String,
    version: Option<String>,
    stale: bool,
    write_to: Option<PathBuf>,
) -> Option<Res<FigmaFile>> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("kit-parse".into())
        .stack_size(PARSE_STACK)
        .spawn(move || {
            let read = || -> Res<FigmaFile> {
                let mut reader = serde_json::Deserializer::from_slice(&body);
                reader.disable_recursion_limit();
                let mut raw = <FileResponse as serde::Deserialize>::deserialize(&mut reader)
                    .and_then(|raw| reader.end().map(|()| raw))
                    .map_err(|e| fail(0, e.to_string()))?;
                // Key the snapshot by the version meta reported, so the next check matches it.
                if let Some(v) = version {
                    raw.version = v;
                }
                if let Some(dir) = write_to {
                    write_disk(&dir, &raw.version, &body);
                }
                Ok(FigmaFile::new(&key, raw, stale))
            };
            let _ = send.send(read());
        });
    if spawned.is_err() {
        return Some(Err(fail(0, "could not start a thread to read the file")));
    }
    receive.await.ok()
}

/// Builds a file from the plugin's `read` answer (REST file JSON) on a thread with room for deep nesting.
pub async fn read_live(key: String, answer: serde_json::Value) -> Option<Res<FigmaFile>> {
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("kit-parse".into())
        .stack_size(PARSE_STACK)
        .spawn(move || {
            let read = || -> Res<FigmaFile> {
                let raw: FileResponse =
                    serde_json::from_value(answer).map_err(|e| fail(0, e.to_string()))?;
                Ok(FigmaFile::new(&key, raw, false))
            };
            let _ = send.send(read());
        })
        .ok()?;
    receive.await.ok()
}

/// Loads files once per version. The cheap `meta` call tells the version; the full
/// file is fetched only when it changed and is kept on disk, so a new session or
/// another tool call does not download it again.
pub struct FileStore {
    http: Arc<dyn Http>,
    cache_dir: PathBuf,
    now: Clock,
    state: Mutex<State>,
}

impl FileStore {
    pub fn new(http: Arc<dyn Http>, cache_dir: PathBuf, now: Clock) -> Self {
        FileStore {
            http,
            cache_dir,
            now,
            state: Mutex::new(State {
                memory: HashMap::new(),
                edited: HashMap::new(),
                loading: HashMap::new(),
                boxes: HashMap::new(),
            }),
        }
    }

    pub async fn get(&self, key: &str) -> Res<Arc<FigmaFile>> {
        if let Some(file) = self.recent(key) {
            return Ok(file);
        }
        let lock = self
            .state
            .lock()
            .unwrap()
            .loading
            .entry(key.to_string())
            .or_default()
            .clone();
        let _loading = lock.lock().await;
        // A call that held the lock before us may have loaded it.
        if let Some(file) = self.recent(key) {
            return Ok(file);
        }
        self.load(key).await
    }

    /// The file in memory when it was checked less than `RECHECK_MS` ago.
    fn recent(&self, key: &str) -> Option<Arc<FigmaFile>> {
        let state = self.state.lock().unwrap();
        let (file, checked) = state.memory.get(key)?;
        ((self.now)() - checked < RECHECK_MS).then(|| file.clone())
    }

    async fn load(&self, key: &str) -> Res<Arc<FigmaFile>> {
        let cached = self.state.lock().unwrap().memory.get(key).cloned();

        let meta = get_json::<MetaResponse>(&*self.http, &format!("/v1/files/{key}/meta")).await;
        // `version` only moves at Figma's save checkpoints; `last_touched_at` moves on every edit. Together they name a snapshot.
        let version = meta.as_ref().ok().and_then(|m| {
            let parts: Vec<&str> = [m.file.version.as_deref(), m.file.last_touched_at.as_deref()]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join("@"))
        });
        // REST shows plugin edits only after a few seconds; until then it still reports the version from before the edit.
        let behind = {
            let now = (self.now)();
            let mut state = self.state.lock().unwrap();
            let waiting = state
                .edited
                .get(key)
                .is_some_and(|(_, at)| now - at < EDIT_GRACE_MS);
            let behind = waiting
                && version.is_some()
                && state.edited.get(key).map(|(v, _)| v) == version.as_ref();
            // A version that cannot be read right now says nothing about the edit.
            if !behind && (version.is_some() || !waiting) {
                state.edited.remove(key);
            }
            behind
        };

        if let Some((file, _)) = &cached {
            let unchanged = match &version {
                None => meta.is_err(),
                Some(v) => *v == file.version,
            };
            if unchanged {
                // Unchanged, or the version cannot be checked right now: keep what we have.
                let mut state = self.state.lock().unwrap();
                if let Some(entry) = state.memory.get_mut(key)
                    && Arc::ptr_eq(&entry.0, file)
                {
                    entry.1 = (self.now)();
                }
                return Ok(file.clone());
            }
        }

        if let Some(v) = &version
            && let Some(file) = self.read_disk(key, v.clone(), behind).await
        {
            return Ok(self.settle(key, file));
        }

        let body = match self.http.get(&format!("/v1/files/{key}")).await {
            Ok(body) => body,
            Err(failed) => return self.fall_back(key, cached, failed).await,
        };
        let file = read_file(body, key.to_string(), version, behind, Some(self.dir(key)))
            .await
            .unwrap_or_else(|| Err(fail(0, "reading the file stopped")))?;
        Ok(self.settle(key, file))
    }

    /// A newer version could not be downloaded: the version already loaded, with a note, when there is one.
    async fn fall_back(
        &self,
        key: &str,
        cached: Option<(Arc<FigmaFile>, f64)>,
        failed: Fail,
    ) -> Res<Arc<FigmaFile>> {
        let Some((old, _)) = cached else {
            return Err(failed);
        };
        let Some(mut file) = self.read_disk(key, old.version.clone(), old.stale).await else {
            return Err(failed);
        };
        file.notice = Some(format!(
            "Figma could not send the newest version ({}); showing version {}.",
            failed.message, old.version
        ));
        // Not kept in memory: the next call asks Figma again.
        Ok(Arc::new(file))
    }

    /// A node's name and size for a render. A file this session has already read answers
    /// from the snapshot; otherwise only that node is asked of Figma (`nodes?depth=0`),
    /// not the whole file, and the answer is kept for a minute like a version check.
    pub async fn node_info(&self, key: &str, id: &str) -> Res<NodeInfo> {
        let loaded = self.state.lock().unwrap().memory.contains_key(key);
        if loaded {
            let file = self.get(key).await?;
            return Ok(NodeInfo {
                file_name: file.name.clone(),
                version: file.version.clone(),
                node: file.find(id).map(|at| {
                    let node = file.node(at);
                    let (w, h) = match &node.absolute_bounding_box {
                        Some(b) => (b.width.unwrap_or(0.0), b.height.unwrap_or(0.0)),
                        None => (0.0, 0.0),
                    };
                    (node.name.clone(), w, h)
                }),
            });
        }
        let memo = format!("{key}/{id}");
        let now = (self.now)();
        if let Some((info, at)) = self.state.lock().unwrap().boxes.get(&memo)
            && now - at < RECHECK_MS
        {
            return Ok(info.clone());
        }
        let path = format!("/v1/files/{key}/nodes?ids={}&depth=0", js_encode(id));
        let answer = get_json::<NodesResponse>(&*self.http, &path).await?;
        let node = answer.nodes.get(id).and_then(Option::as_ref).map(|entry| {
            let b = entry.document.absolute_bounding_box.as_ref();
            (
                entry.document.name.clone(),
                b.and_then(|b| b.width).unwrap_or(0.0),
                b.and_then(|b| b.height).unwrap_or(0.0),
            )
        });
        let info = NodeInfo {
            file_name: answer.name,
            version: format!("{}@{}", answer.version, answer.last_modified),
            node,
        };
        self.state
            .lock()
            .unwrap()
            .boxes
            .insert(memo, (info.clone(), now));
        Ok(info)
    }

    /// The file's name, from the loaded snapshot or the cheap `meta` call; no download.
    pub async fn name(&self, key: &str) -> Option<String> {
        if let Some((file, _)) = self.state.lock().unwrap().memory.get(key) {
            return Some(file.name.clone());
        }
        let meta = get_json::<MetaResponse>(&*self.http, &format!("/v1/files/{key}/meta"))
            .await
            .ok()?;
        meta.file.name
    }

    /// The editor the file belongs to (`figma`, `figjam`, `slides`), from the cheap `meta` call.
    pub async fn editor_type(&self, key: &str) -> Option<String> {
        let meta = get_json::<MetaResponse>(&*self.http, &format!("/v1/files/{key}/meta"))
            .await
            .ok()?;
        meta.file.editor_type
    }

    /// Call after an edit made through the plugin: the next read checks the version
    /// again and flags a snapshot that is still from before the edit.
    pub fn forget(&self, key: &str) {
        let mut state = self.state.lock().unwrap();
        let prefix = format!("{key}/");
        state.boxes.retain(|memo, _| !memo.starts_with(&prefix));
        if let Some((file, _)) = state.memory.remove(key) {
            let now = (self.now)();
            state
                .edited
                .entry(key.to_string())
                .or_insert_with(|| (file.version.clone(), now));
        }
    }

    /// Folder for this file's cached data (renders live here too).
    pub fn dir(&self, key: &str) -> PathBuf {
        self.cache_dir.join(key)
    }

    /// Keeps a current snapshot in memory; a stale one is answered once and not kept.
    fn settle(&self, key: &str, file: FigmaFile) -> Arc<FigmaFile> {
        let file = Arc::new(file);
        let mut state = self.state.lock().unwrap();
        if file.stale {
            state.memory.remove(key);
        } else {
            state
                .memory
                .insert(key.to_string(), (file.clone(), (self.now)()));
        }
        file
    }

    async fn read_disk(&self, key: &str, version: String, stale: bool) -> Option<FigmaFile> {
        let path = snapshot_path(&self.dir(key), &version);
        let key = key.to_string();
        let body = tokio::task::spawn_blocking(move || std::fs::read(path).ok())
            .await
            .ok()
            .flatten()?;
        read_file(body, key, Some(version), stale, None).await?.ok()
    }
}

fn snapshot_path(dir: &Path, version: &str) -> PathBuf {
    dir.join(format!("{}.json", safe_name(version)))
}

/// Characters a file name may hold everywhere; anything else becomes `_`.
pub fn safe_name(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A folder only the user can open (`mode 700` on Unix), with its parents.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Writes the snapshot as downloaded and drops older versions of the same file.
/// Cache failures never fail a call: a read-only or full disk only costs a re-download.
fn write_disk(dir: &Path, version: &str, body: &[u8]) {
    let write = || -> std::io::Result<()> {
        // Snapshots are the user's designs: no other account on the machine may read them.
        private_dir(dir)?;
        let path = snapshot_path(dir, version);
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?.path();
            if entry.extension().is_some_and(|e| e == "json") && entry != path {
                let _ = std::fs::remove_file(&entry);
            }
        }
        let _ = std::fs::remove_dir_all(dir.join("renders"));
        std::fs::write(path, body)
    };
    let _ = write();
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::{Value, json};

    use super::*;
    use crate::figma::http::{BoxFuture, Download};

    const KEY: &str = "Uf0Jb2M1xIqob6m37jDSrH";

    fn meta() -> String {
        format!("/v1/files/{KEY}/meta")
    }

    fn file_path() -> String {
        format!("/v1/files/{KEY}")
    }

    fn sample(version: &str) -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/sample-file.json");
        let mut file: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        file["version"] = json!(version);
        file
    }

    /// Answers from `routes` by path (`Err` is a 500), anything else a 404; records every call.
    #[derive(Default)]
    struct Routes {
        routes: Mutex<HashMap<String, Result<Value, String>>>,
        calls: Mutex<Vec<String>>,
    }

    impl Routes {
        fn set(&self, path: String, answer: Result<Value, String>) {
            self.routes.lock().unwrap().insert(path, answer);
        }

        fn count(&self, path: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| *c == path)
                .count()
        }
    }

    impl Http for Routes {
        fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Res<Vec<u8>>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(path.to_string());
                match self.routes.lock().unwrap().get(path) {
                    Some(Ok(v)) => Ok(v.to_string().into_bytes()),
                    Some(Err(m)) => Err(fail(500, m.clone())),
                    None => Err(fail(404, "Not found")),
                }
            })
        }

        fn post<'a>(
            &'a self,
            _path: &'a str,
            _body: &'a serde_json::Value,
        ) -> BoxFuture<'a, Res<Vec<u8>>> {
            unreachable!("the store only reads")
        }

        fn bytes<'a>(&'a self, _url: &'a str, _max: usize) -> BoxFuture<'a, Res<Download>> {
            unreachable!("the store only reads")
        }
    }

    struct Setup {
        http: Arc<Routes>,
        dir: PathBuf,
        now: Arc<AtomicU64>,
    }

    impl Setup {
        fn new(name: &str) -> Setup {
            let dir = std::env::temp_dir().join(format!("kit-store-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let http = Arc::new(Routes::default());
            http.set(
                meta(),
                Ok(json!({ "file": { "name": "Sample App", "version": "v1" } })),
            );
            http.set(file_path(), Ok(sample("v1")));
            Setup {
                http,
                dir,
                now: Arc::new(AtomicU64::new(0)),
            }
        }

        fn store(&self) -> FileStore {
            let now = self.now.clone();
            FileStore::new(
                self.http.clone(),
                self.dir.join("cache"),
                Arc::new(move || now.load(Ordering::SeqCst) as f64),
            )
        }

        fn at(&self, ms: u64) {
            self.now.store(ms, Ordering::SeqCst);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keeps_cached_designs_in_folders_only_the_user_can_open() {
        use std::os::unix::fs::PermissionsExt;
        let s = Setup::new("modes");
        let files = s.store();
        files.get(KEY).await.unwrap();
        for dir in [s.dir.join("cache"), files.dir(KEY)] {
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o077,
                0,
                "{}",
                dir.display()
            );
        }
    }

    #[tokio::test]
    async fn downloads_a_file_once_per_version() {
        let s = Setup::new("once");
        let files = s.store();
        files.get(KEY).await.unwrap();
        s.at(61_000);
        files.get(KEY).await.unwrap();
        assert_eq!(s.http.count(&file_path()), 1);

        s.http.set(
            meta(),
            Ok(json!({ "file": { "name": "x", "version": "v2" } })),
        );
        s.http.set(file_path(), Ok(sample("v2")));
        s.at(122_000);
        assert_eq!(files.get(KEY).await.unwrap().version, "v2");
        assert_eq!(s.http.count(&file_path()), 2);
    }

    #[tokio::test]
    async fn downloads_again_after_an_edit_that_keeps_the_version() {
        let s = Setup::new("touched");
        s.http.set(meta(), Ok(json!({ "file": { "name": "x", "version": "v1", "last_touched_at": "2026-11-05T10:00:00Z" } })));
        let files = s.store();
        files.get(KEY).await.unwrap();
        s.http.set(meta(), Ok(json!({ "file": { "name": "x", "version": "v1", "last_touched_at": "2026-11-05T10:05:00Z" } })));
        s.at(61_000);
        files.get(KEY).await.unwrap();
        assert_eq!(s.http.count(&file_path()), 2);
    }

    #[tokio::test]
    async fn makes_no_request_while_the_last_check_is_recent() {
        let s = Setup::new("recent");
        let files = s.store();
        files.get(KEY).await.unwrap();
        let before = s.http.calls.lock().unwrap().len();
        s.at(59_000);
        files.get(KEY).await.unwrap();
        assert_eq!(s.http.calls.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn reuses_the_disk_snapshot_in_a_new_session() {
        let s = Setup::new("disk");
        s.store().get(KEY).await.unwrap();
        s.http.calls.lock().unwrap().clear();
        let again = s.store().get(KEY).await.unwrap();
        assert_eq!(again.version, "v1");
        assert_eq!(*s.http.calls.lock().unwrap(), [meta()]);
    }

    #[tokio::test]
    async fn keeps_the_loaded_file_when_the_version_check_fails() {
        let s = Setup::new("metafail");
        let files = s.store();
        files.get(KEY).await.unwrap();
        s.http.set(meta(), Err("boom".into()));
        s.at(61_000);
        assert!(files.get(KEY).await.is_ok());
        assert_eq!(s.http.count(&file_path()), 1);
    }

    #[tokio::test]
    async fn reports_a_failed_download() {
        let s = Setup::new("denied");
        s.http.set(file_path(), Err("denied".into()));
        let failed = s.store().get(KEY).await.err().unwrap();
        assert_eq!((failed.status, failed.message.as_str()), (500, "denied"));
    }

    fn nodes_path(id: &str) -> String {
        format!(
            "/v1/files/{KEY}/nodes?ids={}&depth=0",
            id.replace(':', "%3A")
        )
    }

    fn nodes_answer(id: &str, width: f64) -> Value {
        json!({ "name": "Sample", "version": "v9", "lastModified": "2026-11-05T10:00:00Z",
            "nodes": { id: { "document": { "id": id, "name": "Card", "type": "FRAME",
                "absoluteBoundingBox": { "x": 0, "y": 0, "width": width, "height": 50 } } } } })
    }

    #[tokio::test]
    async fn asks_for_one_node_instead_of_the_whole_file() {
        let s = Setup::new("nodeinfo");
        s.http
            .set(nodes_path("2:1"), Ok(nodes_answer("2:1", 300.0)));
        let files = s.store();
        let info = files.node_info(KEY, "2:1").await.unwrap();
        assert_eq!(info.node, Some(("Card".into(), 300.0, 50.0)));
        assert_eq!(info.version, "v9@2026-11-05T10:00:00Z");
        assert_eq!(s.http.count(&file_path()), 0);
        assert_eq!(s.http.count(&meta()), 0);

        // Asked again within the minute: remembered. After an edit through the plugin: asked again.
        files.node_info(KEY, "2:1").await.unwrap();
        assert_eq!(s.http.count(&nodes_path("2:1")), 1);
        files.forget(KEY);
        files.node_info(KEY, "2:1").await.unwrap();
        assert_eq!(s.http.count(&nodes_path("2:1")), 2);
    }

    #[tokio::test]
    async fn answers_a_missing_node_with_the_file_name() {
        let s = Setup::new("nodemissing");
        s.http.set(
            nodes_path("9:9"),
            Ok(json!({ "name": "Sample", "version": "v9", "nodes": { "9:9": null } })),
        );
        let info = s.store().node_info(KEY, "9:9").await.unwrap();
        assert_eq!((info.node, info.file_name.as_str()), (None, "Sample"));
    }

    #[tokio::test]
    async fn takes_a_node_from_the_snapshot_when_the_file_is_already_loaded() {
        let s = Setup::new("nodeloaded");
        let files = s.store();
        files.get(KEY).await.unwrap();
        let info = files.node_info(KEY, "2:1").await.unwrap();
        assert_eq!(info.version, "v1");
        assert_eq!(info.node.unwrap().0, "1. Home");
        assert!(
            s.http
                .calls
                .lock()
                .unwrap()
                .iter()
                .all(|c| !c.contains("/nodes"))
        );
    }

    #[tokio::test]
    async fn folds_text_for_search_once_per_snapshot() {
        let s = Setup::new("folded");
        let f = s.store().get(KEY).await.unwrap();
        let first = f.folded();
        assert!(std::ptr::eq(first, f.folded()), "folded again");
        assert_eq!(first.len(), f.all().count());
        let at = f.find("2:8").unwrap();
        assert_eq!(first[at].name, js::fold(&f.node(at).name));
        assert!(
            first
                .iter()
                .any(|n| n.text.as_deref().is_some_and(|t| t == t.to_lowercase()))
        );
    }

    #[tokio::test]
    async fn finds_the_screen_and_location_of_a_nested_node() {
        let s = Setup::new("frame");
        let f = s.store().get(KEY).await.unwrap();
        let at = f.find("2:8").unwrap();
        assert_eq!(f.frame_of(at).map(|s| f.node(s).id.as_str()), Some("2:1"));
        assert_eq!(f.location(at), "WebApp › Review 2");
        assert_eq!(f.frame_of(f.find("1:1").unwrap()), None);
    }

    #[tokio::test]
    async fn downloads_once_when_calls_arrive_together() {
        let s = Setup::new("together");
        let files = s.store();
        let (a, b, c) = tokio::join!(files.get(KEY), files.get(KEY), files.get(KEY));
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        assert_eq!(s.http.count(&file_path()), 1);
        assert_eq!(s.http.count(&meta()), 1);
    }

    #[tokio::test]
    async fn reads_a_file_nested_deeper_than_serde_jsons_default_limit() {
        let s = Setup::new("deep");
        let mut node = json!({ "id": "9:9", "name": "Leaf", "type": "TEXT", "characters": "deep" });
        for depth in 0..300 {
            node = json!({ "id": format!("8:{depth}"), "name": "Frame", "type": "FRAME", "children": [node] });
        }
        let mut file = sample("v1");
        file["document"]["children"][0]["children"] = json!([node]);
        s.http.set(file_path(), Ok(file));
        let f = s.store().get(KEY).await.unwrap();
        assert!(f.find("9:9").is_some());
    }

    #[tokio::test]
    async fn shows_the_loaded_version_when_the_newer_one_cannot_be_downloaded() {
        let s = Setup::new("fallback");
        let files = s.store();
        files.get(KEY).await.unwrap();
        s.http.set(
            meta(),
            Ok(json!({ "file": { "name": "x", "version": "v2" } })),
        );
        s.http.set(file_path(), Err("rate limited".into()));
        s.at(61_000);
        let old = files.get(KEY).await.unwrap();
        assert_eq!(old.version, "v1");
        assert!(old.notice.as_deref().unwrap().contains("rate limited"));
    }

    #[tokio::test]
    async fn stops_calling_a_file_stale_once_figma_has_had_time_to_catch_up() {
        let s = Setup::new("grace");
        let files = s.store();
        files.get(KEY).await.unwrap();
        files.forget(KEY);
        s.at(1_000);
        assert!(files.get(KEY).await.unwrap().stale);
        s.at(90_000);
        assert!(!files.get(KEY).await.unwrap().stale);
    }

    #[test]
    fn reads_nested_values_of_unexpected_types_as_absent() {
        let raw = json!({
            "name": "Odd", "version": "1",
            "document": { "id": "0:0", "type": "DOCUMENT", "children": [
                { "id": "0:1", "name": "Page", "type": "CANVAS", "children": [
                    { "id": "1:1", "name": "A", "type": "FRAME", "children": "none", "fills": "mixed",
                      "strokes": [{ "type": "SOLID", "color": "red" }, 7], "effects": null, "style": "bold",
                      "absoluteBoundingBox": 5 }
                ] }
            ] }
        });
        let f = FigmaFile::new(KEY, serde_json::from_value(raw).unwrap(), false);
        let node = f.node(f.find("1:1").unwrap());
        assert!(node.fills.is_none() && node.effects.is_none() && node.style.is_none());
        assert!(node.absolute_bounding_box.is_none());
        assert_eq!(node.strokes.as_ref().unwrap().len(), 1);
        assert!(node.strokes.as_ref().unwrap()[0].color.is_none());
        assert!(f.children(f.find("1:1").unwrap()).is_empty());
    }

    #[test]
    fn reads_a_file_with_fields_of_unexpected_types() {
        let raw = json!({
            "name": "Odd", "version": 7, "lastModified": null,
            "document": { "id": "0:0", "type": "DOCUMENT", "children": [
                { "id": "0:1", "name": "Page", "type": "CANVAS", "children": [
                    { "id": "1:1", "name": 42, "type": "FRAME", "cornerRadius": "8", "opacity": "half", "visible": "yes", "styles": { "fill": 5 } }
                ] }
            ] }
        });
        let f = FigmaFile::new(KEY, serde_json::from_value(raw).unwrap(), false);
        let node = f.node(f.find("1:1").unwrap());
        assert_eq!(
            (
                node.name.as_str(),
                node.corner_radius,
                node.opacity,
                node.visible
            ),
            ("", None, None, None)
        );
        assert_eq!(f.version, "");
    }
}
