//! (test) Replays tests/golden/transcripts.json: every tool call the TypeScript kit
//! answered, recorded by tests/record.test.ts (commit b48610a; removed with the
//! TypeScript build) with a fake Figma API (routes by path) and a scripted plugin
//! over the real bridge. The Rust kit must give the same answer, make the same
//! Figma requests and send the plugin the same requests.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use regex::Regex;
use serde_json::{Value, json};

use crate::bridge::Bridge;
use crate::bridge::testing::PluginClient;
use crate::figma::http::{BoxFuture, Download, Fail, Http, Res, fail};
use crate::figma::store::FileStore;
use crate::figma::system_clock;
use crate::tools::{self, Ctx};

const KEY: &str = "Uf0Jb2M1xIqob6m37jDSrH";
const BRIDGE_KEY: &str = "test-bridge-key";
/// The port the recording used; each replayed scenario gets its own from `FIRST_PORT`.
const RECORDED_PORT: &str = "47390";
const FIRST_PORT: u16 = 47500;

/// Answers kit cannot match byte for byte, with what it says instead.
const DEVIATIONS: [(&str, &str); 1] = [(
    // Node's error text for a missing file.
    "ENOENT: no such file or directory, open '$DIR/missing.png'",
    MISSING_FILE,
)];

/// The system's text for a missing file.
#[cfg(not(windows))]
const MISSING_FILE: &str = "No such file or directory (os error 2)";
#[cfg(windows)]
const MISSING_FILE: &str = "The system cannot find the file specified. (os error 2)";

/// `s` as it appears inside a JSON string (a Windows path's `\` doubled).
fn json_text(s: &str) -> String {
    let quoted = serde_json::to_string(s).unwrap();
    quoted[1..quoted.len() - 1].to_string()
}

enum Route {
    Json(Value),
    Error(String),
}

/// The TypeScript fixture's fake HTTP layer: routes by path, everything recorded.
struct FakeHttp {
    routes: Mutex<HashMap<String, Route>>,
    calls: Mutex<Vec<String>>,
}

impl Http for FakeHttp {
    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Res<Vec<u8>>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(path.to_string());
            let routes = self.routes.lock().unwrap();
            if let Some(answer) = nodes_answer(&routes, path) {
                return answer;
            }
            match routes.get(path.split('?').next().unwrap_or(path)) {
                Some(Route::Json(v)) => Ok(v.to_string().into_bytes()),
                Some(Route::Error(m)) => Err(fail(500, m.clone())),
                None => Err(fail(404, "Not found")),
            }
        })
    }

    fn post<'a>(&'a self, path: &'a str, body: &'a Value) -> BoxFuture<'a, Res<Vec<u8>>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("POST {path} {body}"));
            Ok(br#"{"id":"777"}"#.to_vec())
        })
    }

    fn bytes<'a>(&'a self, url: &'a str, _max: usize) -> BoxFuture<'a, Result<Download, Fail>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(url.to_string());
            Ok(Download {
                data: b"PNGDATA".to_vec(),
                content_type: "image/png".into(),
            })
        })
    }
}

/// `/v1/files/KEY/nodes?ids=ID&depth=0` as Figma answers it, made from the file route: the node
/// without its children, or `null` when the file has none with that id.
fn nodes_answer(routes: &HashMap<String, Route>, path: &str) -> Option<Res<Vec<u8>>> {
    let (route, query) = path.split_once('?')?;
    let file_route = route.strip_suffix("/nodes")?;
    let Some(Route::Json(file)) = routes.get(file_route) else {
        return Some(Err(fail(404, "Not found")));
    };
    let id = query.split('&').find_map(|p| p.strip_prefix("ids="))?;
    let id = id.replace("%3A", ":").replace("%3B", ";");
    let mut stack = vec![&file["document"]];
    let mut found = Value::Null;
    while let Some(node) = stack.pop() {
        if node["id"] == id.as_str() {
            let mut document = node.clone();
            document.as_object_mut()?.remove("children");
            found = json!({ "document": document });
            break;
        }
        stack.extend(node["children"].as_array().into_iter().flatten());
    }
    Some(Ok(json!({
        "name": file["name"], "lastModified": file["lastModified"], "version": file["version"],
        "nodes": { id: found },
    })
    .to_string()
    .into_bytes()))
}

fn golden(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn sample_file(version: &str) -> Value {
    let mut file = golden("sample-file.json");
    file["version"] = json!(version);
    file
}

/// `{ "$error": msg }` fails with status 500, `{ "$file": "v2" }` is the sample file at that version, `null` removes the route.
fn apply_routes(routes: &mut HashMap<String, Route>, changes: &Value) {
    for (path, value) in changes.as_object().into_iter().flatten() {
        if value.is_null() {
            routes.remove(path);
        } else if let Some(m) = value.get("$error").and_then(Value::as_str) {
            routes.insert(path.clone(), Route::Error(m.to_string()));
        } else if let Some(v) = value.get("$file").and_then(Value::as_str) {
            routes.insert(path.clone(), Route::Json(sample_file(v)));
        } else {
            routes.insert(path.clone(), Route::Json(value.clone()));
        }
    }
}

/// The scripted plugin's answer; the same rules as `pluginAnswer` in the recorder.
fn plugin_answer(plugin: &Value, method: &str, params: &Value) -> Value {
    match method {
        "info" => {
            let mut info = json!({
                "fileKey": plugin["fileKey"],
                "fileName": plugin["fileName"],
                "page": { "id": "0:1", "name": "WebApp" },
                "user": "Ada",
                "selection": 3,
                "selected": [{ "id": "2:5", "type": "FRAME", "name": "Card", "width": 400, "height": 300 }],
                "pluginVersion": "0.1.0",
            });
            if !plugin["protocol"].is_null() {
                info["protocol"] = plugin["protocol"].clone();
            }
            json!({ "result": info })
        }
        "variables" => {
            json!({ "result": [{ "name": "Theme", "modes": ["Light", "Dark"], "variables": [{ "name": "brand", "type": "COLOR", "values": ["#73FB9F", "#31D8F5"] }] }] })
        }
        "props" => {
            json!({ "result": { "changed": [{ "id": "2:3", "type": "TEXT", "name": "Società" }], "errors": ["9:9: no node 9:9"] } })
        }
        "create" => {
            json!({ "result": { "changed": [{ "id": "5:1", "type": "FRAME", "name": "Card", "depth": 0 }, { "id": "5:2", "type": "TEXT", "name": "Title", "depth": 1 }], "errors": [] } })
        }
        "delete" => {
            let ids: Vec<&str> = params["ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if ids.contains(&"9:9") {
                json!({ "result": { "changed": [], "errors": ["9:9: no node 9:9"] } })
            } else {
                let changed: Vec<Value> = ids
                    .iter()
                    .map(|id| json!({ "id": id, "type": "TEXT", "name": "Gone" }))
                    .collect();
                json!({ "result": { "changed": changed, "errors": [] } })
            }
        }
        "render" if params["id"] == "7:7" => json!({ "error": "no node 7:7" }),
        "render" => {
            json!({ "result": { "data": STANDARD.encode("LIVE"), "width": 400, "height": 300, "name": " Card " } })
        }
        "exec" => match params["code"].as_str().unwrap_or("") {
            "return boom" => json!({ "error": "boom is not defined" }),
            "return {ok: 1}" => {
                json!({ "result": { "value": { "ok": 1, "list": [1.5, "two", null] } } })
            }
            "return 'big'" => json!({ "result": { "value": "x".repeat(25_000) } }),
            "return" => json!({ "result": {} }),
            _ => json!({ "result": { "value": 1 } }),
        },
        _ => json!({ "error": format!("unknown method \"{method}\"") }),
    }
}

/// The text with the temp folder written as `$DIR`, as recorded.
fn swap(value: &Value, from: &str, to: &str) -> Value {
    serde_json::from_str(&value.to_string().replace(&json_text(from), &json_text(to))).unwrap()
}

fn temp_dir(index: usize) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kit-replay-{}-{index}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn replay(index: usize, scenario: &Value) -> Vec<String> {
    let name = scenario["name"].as_str().unwrap();
    let file = if scenario["file"] == "rich" {
        golden("rich-file.json")
    } else {
        sample_file("v1")
    };
    let mut routes = HashMap::new();
    routes.insert(
        format!("/v1/files/{KEY}/meta"),
        Route::Json(json!({ "file": { "name": file["name"], "version": file["version"] } })),
    );
    routes.insert(format!("/v1/files/{KEY}"), Route::Json(file));
    apply_routes(&mut routes, &scenario["routes"]);
    let http = Arc::new(FakeHttp {
        routes: Mutex::new(routes),
        calls: Mutex::new(Vec::new()),
    });
    let dir = temp_dir(index);
    for (file_name, b64) in scenario["files"].as_object().into_iter().flatten() {
        std::fs::write(
            dir.join(file_name),
            STANDARD.decode(b64.as_str().unwrap()).unwrap(),
        )
        .unwrap();
    }
    let dir_text = dir.display().to_string();

    let bridge = Arc::new(Bridge::new(BRIDGE_KEY.into()));
    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let port = FIRST_PORT + index as u16;
    if let Some(plugin) = scenario.get("plugin").filter(|p| !p.is_null()).cloned() {
        bridge.start(&[port]).await;
        let mut client = PluginClient::connect(port, BRIDGE_KEY).await.unwrap();
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Some(message) = client.next_message().await {
                let message: Value = serde_json::from_str(&message).unwrap();
                let (method, params) =
                    (message["method"].as_str().unwrap_or(""), &message["params"]);
                // The recording predates live reads: the scripted plugin refuses `read`, so kit reads over REST as recorded.
                if method != "info" && method != "read" {
                    seen.lock()
                        .unwrap()
                        .push(json!({ "method": method, "params": params }));
                }
                let mut reply = plugin_answer(&plugin, method, params);
                reply
                    .as_object_mut()
                    .unwrap()
                    .insert("id".into(), message["id"].clone());
                client.send(&reply.to_string()).await;
            }
        });
        // The plugin's `info` known before the first call, as the recording ensured.
        let mut connection = None;
        for _ in 0..200 {
            if let Some(c) = bridge.connections().into_iter().next() {
                connection = Some(c);
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let connection = connection.expect("the plugin connected");
        let info = connection
            .request("info", json!({}), Duration::from_secs(5))
            .await
            .unwrap();
        connection.set_info(serde_json::from_value(info).unwrap());
    }

    let ctx = Ctx {
        files: FileStore::new(http.clone(), dir.join("cache"), system_clock()),
        http: http.clone(),
        bridge: bridge.clone(),
        oauth: None,
        live_timeout: crate::tools::live::LIVE_TIMEOUT,
    };
    let tools = tools::tools(false);
    let ms = Regex::new(r" · \d+ ms").unwrap();
    let mut problems = Vec::new();
    for (i, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
        if let Some(changes) = step.get("routes") {
            apply_routes(&mut http.routes.lock().unwrap(), changes);
            continue;
        }
        http.calls.lock().unwrap().clear();
        requests.lock().unwrap().clear();
        let call = step["call"].as_str().unwrap();
        let args = swap(&step["args"], "$DIR", &dir_text);
        let result = tools::call(&ctx, &tools, call, &args).await.to_json();

        let normalize = |v: &Value| -> String {
            let text = v
                .to_string()
                .replace(&json_text(&dir_text), "$DIR")
                // Windows turns the `/` of `$DIR/name` into `\` when it makes the path absolute.
                .replace(r"$DIR\\", "$DIR/")
                .replace(&format!("port {port}"), &format!("port {RECORDED_PORT}"));
            ms.replace_all(&text, " · N ms").into_owned()
        };
        let mut want = normalize(&step["result"]);
        for (node, rust) in DEVIATIONS {
            want = want.replace(node, rust);
        }
        let got = normalize(&result);
        let label = format!("{name} · step {i} · {call} {}", step["args"]);
        if got != want {
            problems.push(format!(
                "{label}\n  answer differs\n   got: {got}\n  want: {want}"
            ));
        }
        let calls = swap(&json!(*http.calls.lock().unwrap()), &dir_text, "$DIR");
        if calls != step["http"] {
            problems.push(format!(
                "{label}\n  Figma requests differ\n   got: {calls}\n  want: {}",
                step["http"]
            ));
        }
        let sent = swap(&json!(*requests.lock().unwrap()), &dir_text, "$DIR");
        if sent != step["plugin"] {
            problems.push(format!(
                "{label}\n  plugin requests differ\n   got: {sent}\n  want: {}",
                step["plugin"]
            ));
        }
    }
    bridge.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
    problems
}

#[tokio::test(flavor = "current_thread")]
async fn every_recorded_answer_replays_byte_for_byte() {
    let scenarios = golden("transcripts.json");
    let mut problems = Vec::new();
    for (index, scenario) in scenarios.as_array().unwrap().iter().enumerate() {
        problems.extend(replay(index, scenario).await);
    }
    assert!(
        problems.is_empty(),
        "{} differences:\n\n{}",
        problems.len(),
        problems.join("\n\n")
    );
}
