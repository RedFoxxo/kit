//! Reads through the plugin running in the file, with the REST API as the fallback.
//!
//! The plugin answers a `read` request with the document in the shape of Figma's REST
//! file JSON, so the same parser and the same tools produce the same answer from either
//! source. Whatever goes wrong live (no bridge, no plugin in that file, an outdated
//! plugin, a timeout, a closed plugin, an error or an answer kit cannot read), the call
//! reads the file over REST exactly as it always did.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::figma::store::{FigmaFile, Source, read_live};
use crate::tools::Ctx;
use crate::tools::plugin::plugin_for;
use crate::tools::respond::{ToolResult, open_file};

/// How long kit waits for a live read before it reads over REST instead. Figma runs plugin
/// code on its main thread, and a request waits behind the plugin's other work.
pub const LIVE_TIMEOUT: Duration = Duration::from_secs(60);

/// The file as the plugin shows it now, or `None` to read over REST. `params` are the
/// plugin's `read` parameters (`detail`, `ids`, `depth`).
pub async fn read(ctx: &Ctx, file: &str, params: Value) -> Option<Arc<FigmaFile>> {
    if ctx.bridge.connections().is_empty() {
        return None;
    }
    let (connection, key) = plugin_for(ctx, file).await.ok()?;
    let answer = match connection.request("read", params, ctx.live_timeout).await {
        Ok(answer) => answer,
        Err(why) => {
            eprintln!("kit: live read failed, reading over REST: {why}");
            return None;
        }
    };
    match read_live(key, answer).await {
        Some(Ok(mut file)) => {
            file.source = Source::Live;
            Some(Arc::new(file))
        }
        _ => {
            eprintln!("kit: the plugin's answer could not be read, reading over REST");
            None
        }
    }
}

/// `read`, else the file over REST.
pub async fn open(ctx: &Ctx, file: &str, params: Value) -> Result<Arc<FigmaFile>, ToolResult> {
    match read(ctx, file, params).await {
        Some(file) => Ok(file),
        None => open_file(ctx, file).await,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU16, Ordering};

    use serde_json::{Value, json};

    use super::*;
    use crate::bridge::testing::PluginClient;
    use crate::bridge::{Bridge, PROTOCOL};
    use crate::figma::http::{BoxFuture, Download, Http, Res, fail};
    use crate::figma::store::FileStore;
    use crate::figma::system_clock;
    use crate::tools;

    const KEY: &str = "Uf0Jb2M1xIqob6m37jDSrH";
    const BRIDGE_KEY: &str = "live-test-key";
    /// One port per test, apart from the bridge (47380–47389), sign-in (47395–47449) and replay (47500+) tests.
    static NEXT_PORT: AtomicU16 = AtomicU16::new(47450);
    static NEXT_DIR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn golden(name: &str) -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(name);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Figma's REST API serving one file; every request recorded.
    struct Rest {
        file: Value,
        calls: Mutex<Vec<String>>,
    }

    impl Http for Rest {
        fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Res<Vec<u8>>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(path.to_string());
                if path == format!("/v1/files/{KEY}/meta") {
                    let file = &self.file;
                    let meta =
                        json!({ "file": { "name": file["name"], "version": file["version"] } });
                    Ok(meta.to_string().into_bytes())
                } else if path == format!("/v1/files/{KEY}") {
                    Ok(self.file.to_string().into_bytes())
                } else {
                    Err(fail(404, "Not found"))
                }
            })
        }

        fn post<'a>(&'a self, _: &'a str, _: &'a Value) -> BoxFuture<'a, Res<Vec<u8>>> {
            unreachable!("reads only")
        }

        fn bytes<'a>(&'a self, _: &'a str, _: usize) -> BoxFuture<'a, Res<Download>> {
            unreachable!("reads only")
        }
    }

    /// What the plugin's `read` answers for `params`, made from a REST file the way plugin/code.js
    /// makes it: only the fields of the detail asked for, children only where asked, the parents
    /// above each requested node.
    fn plugin_read(file: &Value, params: &Value) -> Value {
        let detail = params["detail"].as_str().unwrap_or("full");
        let depth = params["depth"].as_u64();
        let keep: &[&str] = match detail {
            "outline" => &["id", "name", "type", "visible", "absoluteBoundingBox"],
            "text" => &[
                "id",
                "name",
                "type",
                "visible",
                "characters",
                "absoluteBoundingBox",
            ],
            _ => &[],
        };
        fn shape(node: &Value, keep: &[&str], outline: bool, levels: Option<u64>) -> Value {
            let mut out = serde_json::Map::new();
            for (k, v) in node.as_object().unwrap() {
                if k != "children" && (keep.is_empty() || keep.contains(&k.as_str())) {
                    out.insert(k.clone(), v.clone());
                }
            }
            let container = matches!(
                node["type"].as_str(),
                Some("CANVAS" | "SECTION" | "SLIDE_GRID" | "SLIDE_ROW")
            );
            if let Some(children) = node["children"].as_array()
                && levels != Some(0)
                && (!outline || container)
            {
                let below = levels.map(|l| l - 1);
                out.insert(
                    "children".into(),
                    Value::Array(
                        children
                            .iter()
                            .map(|c| shape(c, keep, outline, below))
                            .collect(),
                    ),
                );
            }
            Value::Object(out)
        }
        // id -> (node, ancestors from the nearest up)
        fn find<'a>(node: &'a Value, id: &str, up: &mut Vec<&'a Value>) -> Option<&'a Value> {
            if node["id"] == id {
                return Some(node);
            }
            up.push(node);
            for child in node["children"].as_array().into_iter().flatten() {
                if let Some(found) = find(child, id, up) {
                    return Some(found);
                }
            }
            up.pop();
            None
        }
        let document = &file["document"];
        let outline = detail == "outline";
        let root = if detail == "pages" {
            let mut root = shape(document, &["id", "name", "type"], false, Some(0));
            root["children"] = Value::Array(
                document["children"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| shape(p, &["id", "name", "type"], false, Some(0)))
                    .collect(),
            );
            root
        } else if let Some(ids) = params["ids"].as_array() {
            let mut pages: Vec<Value> = Vec::new();
            let wanted: Vec<&str> = ids.iter().filter_map(Value::as_str).collect();
            for id in wanted.iter().copied() {
                let mut up = Vec::new();
                let Some(node) = find(document, id, &mut up) else {
                    continue;
                };
                // A node inside another requested node is part of that one's subtree.
                if up.iter().any(|p| wanted.iter().any(|w| p["id"] == *w)) {
                    continue;
                }
                let mut entry = shape(node, keep, outline, depth);
                // Wrap the node in lean copies of its parents, nearest first; the page is merged by id.
                for parent in up.iter().skip(2).rev() {
                    let mut lean =
                        shape(parent, &["id", "name", "type", "visible"], false, Some(0));
                    lean["children"] = json!([entry]);
                    entry = lean;
                }
                let page = up.get(1).copied().unwrap_or(node);
                if page["id"] == node["id"] {
                    pages.push(entry);
                    continue;
                }
                match pages.iter_mut().find(|p| p["id"] == page["id"]) {
                    Some(existing) => existing["children"].as_array_mut().unwrap().push(entry),
                    None => {
                        let mut lean = shape(page, &["id", "name", "type"], false, Some(0));
                        lean["children"] = json!([entry]);
                        pages.push(lean);
                    }
                }
            }
            let mut root = shape(document, &["id", "name", "type"], false, Some(0));
            root["children"] = Value::Array(pages);
            root
        } else {
            let mut root = shape(document, &["id", "name", "type"], false, Some(0));
            root["children"] = Value::Array(
                document["children"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| shape(p, keep, outline, depth))
                    .collect(),
            );
            root
        };
        let mut answer = json!({ "name": file["name"], "document": root });
        if detail == "full" {
            for key in ["styles", "components", "componentSets"] {
                answer[key] = file[key].clone();
            }
        }
        answer
    }

    /// How a scripted plugin answers `read`.
    #[derive(Clone, Copy, PartialEq)]
    enum Read {
        /// From the fixture file.
        Answer,
        /// With a plugin error.
        Error,
        /// Closes the connection.
        Vanish,
        /// Never answers.
        Silent,
        /// With something that is not a document.
        Nonsense,
    }

    struct Setup {
        ctx: Ctx,
        rest: Arc<Rest>,
        /// `read` parameters the plugin received, in order.
        reads: Arc<Mutex<Vec<Value>>>,
        bridge: Arc<Bridge>,
    }

    impl Setup {
        /// A kit session with the fixture file over REST; `plugin` is how a connected plugin in that file answers `read`, if one is.
        async fn new(
            fixture: &str,
            plugin: Option<Read>,
            file_key: Option<&str>,
            protocol: f64,
        ) -> Setup {
            let file = golden(fixture);
            let rest = Arc::new(Rest {
                file: file.clone(),
                calls: Mutex::new(Vec::new()),
            });
            let bridge = Arc::new(Bridge::new(BRIDGE_KEY.into()));
            let reads: Arc<Mutex<Vec<Value>>> = Arc::default();
            if let Some(mode) = plugin {
                let port = NEXT_PORT.fetch_add(1, Ordering::SeqCst);
                assert!(port < 47480, "the live tests have ports 47450-47479 only");
                bridge.start(&[port]).await;
                let mut client = PluginClient::connect(port, BRIDGE_KEY).await.unwrap();
                let seen = reads.clone();
                let key = file_key.map(str::to_string);
                tokio::spawn(async move {
                    while let Some(message) = client.next_message().await {
                        let message: Value = serde_json::from_str(&message).unwrap();
                        let id = message["id"].clone();
                        let reply = match message["method"].as_str().unwrap_or("") {
                            "info" => json!({ "id": id, "result": {
                                "fileKey": key, "fileName": file["name"],
                                "page": { "id": "0:1", "name": "p" }, "user": "Ada",
                                "selection": 0, "selected": [], "pluginVersion": "1", "protocol": protocol } }),
                            "read" => {
                                seen.lock().unwrap().push(message["params"].clone());
                                match mode {
                                    Read::Answer => {
                                        json!({ "id": id, "result": plugin_read(&file, &message["params"]) })
                                    }
                                    Read::Error => json!({ "id": id, "error": "boom" }),
                                    Read::Vanish => return,
                                    Read::Silent => continue,
                                    Read::Nonsense => json!({ "id": id, "result": "no document" }),
                                }
                            }
                            other => {
                                json!({ "id": id, "error": format!("unknown method {other}") })
                            }
                        };
                        client.send(&reply.to_string()).await;
                    }
                });
                for _ in 0..200 {
                    if !bridge.connections().is_empty() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
            let dir = std::env::temp_dir().join(format!(
                "kit-live-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let http: Arc<dyn Http> = rest.clone();
            let ctx = Ctx {
                files: FileStore::new(http.clone(), dir, system_clock()),
                http,
                bridge: bridge.clone(),
                oauth: None,
                live_timeout: std::time::Duration::from_millis(400),
            };
            Setup {
                ctx,
                rest,
                reads,
                bridge,
            }
        }

        /// The text of a tool's answer.
        async fn ask(&self, tool: &str, args: Value) -> String {
            let tools = tools::tools(false);
            let result = tools::call(&self.ctx, &tools, tool, &args).await.to_json();
            result["content"][0]["text"].as_str().unwrap().to_string()
        }

        fn rest_calls(&self) -> Vec<String> {
            self.rest.calls.lock().unwrap().clone()
        }
    }

    /// The answer without its header line(s): the part that must not depend on the source.
    fn body(answer: &str) -> String {
        answer
            .split('\n')
            .filter(|l| !l.starts_with("! "))
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every read tool call whose live answer must equal its REST answer.
    fn calls(fixture: &str) -> Vec<(&'static str, Value)> {
        let file = json!(KEY);
        if fixture == "rich-file.json" {
            vec![
                ("read_outline", json!({ "file": file })),
                ("read_outline", json!({ "file": file, "page": "design" })),
                ("read_outline", json!({ "file": file, "page": "città" })),
                (
                    "read_outline",
                    json!({ "file": file, "page": "No such page" }),
                ),
                (
                    "read_frame_text",
                    json!({ "file": file, "ids": ["10:1", "10:9", "11:3", "99:9", "nope"] }),
                ),
                (
                    "read_frame_text",
                    json!({ "file": file, "ids": ["10-2", "10:1"] }),
                ),
                ("read_frame_text", json!({ "file": file, "ids": ["nope"] })),
                ("read_search", json!({ "file": file, "query": "total" })),
                ("read_search", json!({ "file": file, "query": "ebene" })),
                ("read_search", json!({ "file": file, "query": "zzz" })),
                ("read_structure", json!({ "file": file, "id": "10:1" })),
                (
                    "read_structure",
                    json!({ "file": file, "id": "10:1", "depth": 1 }),
                ),
                (
                    "read_structure",
                    json!({ "file": file, "id": "10:2", "maxNodes": 2 }),
                ),
                ("read_structure", json!({ "file": file, "id": "20:0" })),
                ("read_structure", json!({ "file": file, "id": "99:9" })),
            ]
        } else {
            vec![
                ("read_outline", json!({ "file": file })),
                (
                    "read_frame_text",
                    json!({ "file": file, "ids": ["2:1", "3:1", "4:1"] }),
                ),
                ("read_search", json!({ "file": file, "query": "gruppi" })),
                ("read_structure", json!({ "file": file, "id": "2:1" })),
            ]
        }
    }

    #[tokio::test]
    async fn live_answers_equal_rest_answers_except_the_header() {
        for fixture in ["sample-file.json", "rich-file.json"] {
            let live = Setup::new(fixture, Some(Read::Answer), Some(KEY), PROTOCOL).await;
            let rest = Setup::new(fixture, None, None, PROTOCOL).await;
            for (tool, args) in calls(fixture) {
                let from_plugin = live.ask(tool, args.clone()).await;
                let from_rest = rest.ask(tool, args.clone()).await;
                assert!(
                    from_plugin.starts_with(&format!(
                        "{} · key {KEY} · live",
                        golden(fixture)["name"].as_str().unwrap()
                    )),
                    "{tool} {args}: {from_plugin}"
                );
                assert!(from_rest.contains(" · version "), "{from_rest}");
                assert_eq!(
                    body(&from_plugin),
                    body(&from_rest),
                    "{fixture} {tool} {args}"
                );
            }
            assert_eq!(
                live.rest_calls(),
                Vec::<String>::new(),
                "{fixture}: live reads touch no REST route"
            );
            assert!(!live.reads.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn reads_over_rest_when_the_bridge_is_off() {
        let s = Setup::new("sample-file.json", None, None, PROTOCOL).await;
        let answer = s.ask("read_outline", json!({ "file": KEY })).await;
        assert!(answer.contains(" · version v1"), "{answer}");
        assert!(s.rest_calls().contains(&format!("/v1/files/{KEY}")));
    }

    #[tokio::test]
    async fn reads_over_rest_when_the_plugin_runs_in_another_file() {
        let s = Setup::new(
            "sample-file.json",
            Some(Read::Answer),
            Some("OTHERKEY1234"),
            PROTOCOL,
        )
        .await;
        let answer = s.ask("read_outline", json!({ "file": KEY })).await;
        assert!(answer.contains(" · version v1"), "{answer}");
        assert!(
            s.reads.lock().unwrap().is_empty(),
            "the other file's plugin was asked"
        );
    }

    #[tokio::test]
    async fn reads_over_rest_when_the_plugin_is_outdated() {
        let s = Setup::new(
            "sample-file.json",
            Some(Read::Answer),
            Some(KEY),
            PROTOCOL - 1.0,
        )
        .await;
        let answer = s.ask("read_outline", json!({ "file": KEY })).await;
        assert!(answer.contains(" · version v1"), "{answer}");
        assert!(s.reads.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn falls_back_to_rest_in_the_same_call_when_the_live_read_fails() {
        let rest_only = Setup::new("rich-file.json", None, None, PROTOCOL).await;
        let wanted = rest_only
            .ask("read_structure", json!({ "file": KEY, "id": "10:1" }))
            .await;
        for failure in [Read::Error, Read::Vanish, Read::Silent, Read::Nonsense] {
            let s = Setup::new("rich-file.json", Some(failure), Some(KEY), PROTOCOL).await;
            let answer = s
                .ask("read_structure", json!({ "file": KEY, "id": "10:1" }))
                .await;
            assert_eq!(answer, wanted, "the REST answer, header included");
            assert_eq!(s.reads.lock().unwrap().len(), 1);
            assert!(s.rest_calls().contains(&format!("/v1/files/{KEY}")));
            s.bridge.stop().await;
        }
    }

    #[tokio::test]
    async fn a_failed_live_read_does_not_stop_the_next_call_from_reading_live_again() {
        let s = Setup::new("sample-file.json", Some(Read::Error), Some(KEY), PROTOCOL).await;
        s.ask("read_outline", json!({ "file": KEY })).await;
        s.ask("read_outline", json!({ "file": KEY })).await;
        assert_eq!(s.reads.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn live_reads_are_never_stale_after_an_edit_through_the_plugin() {
        let s = Setup::new("sample-file.json", Some(Read::Answer), Some(KEY), PROTOCOL).await;
        // The REST snapshot was loaded and an edit made since: REST says so.
        s.ctx.files.get(KEY).await.unwrap();
        s.ctx.files.forget(KEY);
        let live = s.ask("read_outline", json!({ "file": KEY })).await;
        assert!(live.contains("· live") && !live.contains("! "), "{live}");
    }

    #[tokio::test]
    async fn loads_only_the_pages_asked_for_and_asks_no_further_for_a_missing_page() {
        let s = Setup::new("rich-file.json", Some(Read::Answer), Some(KEY), PROTOCOL).await;
        s.ask("read_outline", json!({ "file": KEY, "page": "Città" }))
            .await;
        let reads = s.reads.lock().unwrap().clone();
        assert_eq!(reads[0]["detail"], "pages");
        assert_eq!(
            (reads[1]["detail"].clone(), reads[1]["ids"].clone()),
            (json!("outline"), json!(["0:3"]))
        );
        assert_eq!(reads.len(), 2);
        drop(reads);
        s.reads.lock().unwrap().clear();
        let missing = s
            .ask("read_outline", json!({ "file": KEY, "page": "Nowhere" }))
            .await;
        assert!(
            missing.contains("No page \"Nowhere\". Pages: 0:1"),
            "{missing}"
        );
        assert_eq!(s.reads.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn asks_the_plugin_only_for_the_nodes_and_depth_a_call_needs() {
        let s = Setup::new("rich-file.json", Some(Read::Answer), Some(KEY), PROTOCOL).await;
        s.ask(
            "read_structure",
            json!({ "file": KEY, "id": "10-1", "depth": 2 }),
        )
        .await;
        s.ask(
            "read_frame_text",
            json!({ "file": KEY, "ids": ["10:1", "10-1", "10:9"] }),
        )
        .await;
        s.ask("read_search", json!({ "file": KEY, "query": "x" }))
            .await;
        let reads = s.reads.lock().unwrap().clone();
        assert_eq!(
            reads[0],
            json!({ "detail": "full", "ids": ["10:1"], "depth": 3 })
        );
        assert_eq!(
            reads[1],
            json!({ "detail": "text", "ids": ["10:1", "10:9"] })
        );
        assert_eq!(reads[2], json!({ "detail": "text" }));
    }

    #[tokio::test]
    async fn read_tools_the_plugin_cannot_serve_still_read_over_rest() {
        let s = Setup::new("rich-file.json", Some(Read::Answer), Some(KEY), PROTOCOL).await;
        let styles = s.ask("read_styles", json!({ "file": KEY })).await;
        assert!(styles.contains(" · version "), "{styles}");
    }

    #[test]
    fn the_scripted_plugin_keeps_to_the_documents_ids() {
        let answer = plugin_read(
            &golden("sample-file.json"),
            &json!({ "detail": "text", "ids": ["2:1"] }),
        );
        let page = &answer["document"]["children"][0];
        assert_eq!(page["id"], "0:1");
        assert_eq!(page["children"][0]["id"], "1:1");
        assert_eq!(page["children"][0]["children"][0]["id"], "2:1");
    }
}
