//! The bridge to the kit bridge Figma plugin: a loopback WebSocket server, its
//! plugin connections, and request/response by id.

pub mod setup;
#[cfg(test)]
pub mod testing;
pub mod ws;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::format::js;
use ws::Socket;

/// Ports kit tries in order; the plugin connects to every kit listening in this range.
/// Keep in sync with `PORTS` in plugin/ui.html and `devAllowedDomains` in plugin/manifest.json.
pub const PORTS: [u16; 10] = [7380, 7381, 7382, 7383, 7384, 7385, 7386, 7387, 7388, 7389];

/// Plugin methods and parameters this kit expects; must equal PROTOCOL in plugin/code.js.
pub const PROTOCOL: f64 = 4.0;

/// What the plugin reports about the file it runs in.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    #[serde(default)]
    pub file_key: Option<String>,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub page: PageRef,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub selection: f64,
    /// The first 50 selected nodes (protocol 3+).
    #[serde(default)]
    pub selected: Option<Vec<Selected>>,
    #[serde(default)]
    pub plugin_version: String,
    /// Missing in plugins older than protocol 2.
    #[serde(default)]
    pub protocol: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PageRef {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Selected {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub width: Option<f64>,
    #[serde(default)]
    pub height: Option<f64>,
}

/// How long the plugin may take to report its file after connecting.
const INFO_TIMEOUT: Duration = Duration::from_secs(15);

const DISCONNECTED: &str = "plugin disconnected";

/// Locks `mutex`, also after a panic elsewhere: no critical section here leaves its data half changed.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Reply = Result<Value, String>;

/// The calls waiting for the plugin's answer.
struct Calls {
    next_id: u64,
    pending: HashMap<u64, oneshot::Sender<Reply>>,
    /// Set once the connection closed: later calls fail at once instead of waiting for their timeout.
    closed: bool,
}

/// A connection has this long to prove it holds the key.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections waiting to prove it, at most (a page can open them without the key).
const MAX_UNVERIFIED: usize = 16;
/// A refusal counts as recent for this long.
const REFUSED_FOR: Duration = Duration::from_secs(300);
const NOT_VERIFIED: &str = "plugin has not proven it holds the bridge key";

/// 16 random bytes as hex.
fn random_nonce() -> String {
    let mut bytes = [0u8; 16];
    SystemRandom::new().fill(&mut bytes).expect("random bytes");
    hex(&bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares in constant time, so the answer time does not leak how much of a guess was right.
fn same_secret(given: &[u8], expected: &[u8]) -> bool {
    given.len() == expected.len()
        && std::hint::black_box(
            given
                .iter()
                .zip(expected)
                .fold(0u8, |diff, (a, b)| diff | (a ^ b)),
        ) == 0
}

/// HMAC-SHA256 of `parts` joined by `:`, as hex. The plugin computes the same in plugin/ui.html.
pub(crate) fn proof(key: &str, parts: &[&str]) -> String {
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, key.as_bytes());
    hex(aws_lc_rs::hmac::sign(&key, parts.join(":").as_bytes()).as_ref())
}

/// One plugin connection.
pub struct Connection {
    socket: Socket,
    port: u16,
    /// Our half of the challenge.
    nonce: String,
    /// True once the other side proved it holds the key; only then does it get requests.
    verified: AtomicBool,
    since_ms: f64,
    info: Mutex<Option<PluginInfo>>,
    calls: Mutex<Calls>,
}

impl Connection {
    fn new(socket: Socket, port: u16) -> Self {
        let since_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_millis() as f64);
        Connection {
            socket,
            port,
            nonce: random_nonce(),
            verified: AtomicBool::new(false),
            since_ms,
            info: Mutex::new(None),
            calls: Mutex::new(Calls {
                next_id: 1,
                pending: HashMap::new(),
                closed: false,
            }),
        }
    }

    /// What the plugin last reported, once it answered `info`.
    pub fn info(&self) -> Option<PluginInfo> {
        lock(&self.info).clone()
    }

    pub fn set_info(&self, info: PluginInfo) {
        *lock(&self.info) = Some(info);
    }

    /// When the plugin connected, in milliseconds since the epoch.
    pub fn since_ms(&self) -> f64 {
        self.since_ms
    }

    /// Runs a method in the plugin: its result, or the plugin's error, a timeout or a disconnect as text.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        if !self.verified.load(Ordering::SeqCst) {
            return Err(NOT_VERIFIED.into());
        }
        let (answer, reply) = oneshot::channel();
        let id = {
            let mut calls = lock(&self.calls);
            if calls.closed {
                return Err(DISCONNECTED.into());
            }
            let id = calls.next_id;
            calls.next_id += 1;
            calls.pending.insert(id, answer);
            id
        };
        let _forget = Forget {
            calls: &self.calls,
            id,
        };
        self.socket
            .send(&json!({ "id": id, "method": method, "params": params }).to_string());
        match tokio::time::timeout(timeout, reply).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(DISCONNECTED.into()),
            Err(_) => Err(timeout_text(method, timeout)),
        }
    }

    /// Ends the connection; its pending calls fail.
    fn close(&self) {
        self.socket.close();
        self.drop_all();
    }

    fn drop_all(&self) {
        let pending = {
            let mut calls = lock(&self.calls);
            calls.closed = true;
            std::mem::take(&mut calls.pending)
        };
        for answer in pending.into_values() {
            let _ = answer.send(Err(DISCONNECTED.into()));
        }
    }

    /// The challenge, so the other side can prove it holds the key without sending it.
    fn challenge(&self) {
        self.socket
            .send(&json!({ "type": "challenge", "nonce": self.nonce }).to_string());
    }

    /// Checks the answer to the challenge; on success tells the plugin who we are, so it
    /// will accept requests. A wrong or missing proof closes the connection.
    fn verify(&self, key: &str, text: &str) -> bool {
        let Ok(Value::Object(msg)) = serde_json::from_str::<Value>(text) else {
            return false;
        };
        let (Some("auth"), Some(theirs), Some(given)) = (
            msg.get("type").and_then(Value::as_str),
            msg.get("nonce").and_then(Value::as_str),
            msg.get("proof").and_then(Value::as_str),
        ) else {
            return false;
        };
        let port = self.port.to_string();
        let expected = proof(key, &["plugin", &port, &self.nonce, theirs]);
        if !same_secret(given.as_bytes(), expected.as_bytes()) {
            return false;
        }
        self.verified.store(true, Ordering::SeqCst);
        let ours = proof(key, &["server", &port, theirs, &self.nonce]);
        self.socket
            .send(&json!({ "type": "ready", "proof": ours }).to_string());
        true
    }

    /// A message from the plugin: the answer to a pending call. Anything else is ignored.
    fn receive(&self, text: &str) {
        let Ok(Value::Object(mut msg)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        // JavaScript numbers: 1.0 is the id 1.
        let Some(id) = msg
            .get("id")
            .and_then(Value::as_f64)
            .filter(|id| id.fract() == 0.0 && *id >= 1.0)
        else {
            return;
        };
        let Some(answer) = lock(&self.calls).pending.remove(&(id as u64)) else {
            return;
        };
        let reply = match msg.remove("error") {
            Some(error) => Err(js_string(error)),
            None => Ok(msg.remove("result").unwrap_or(Value::Null)),
        };
        let _ = answer.send(reply);
    }
}

/// Drops a call from the pending ones when it ends without an answer (timeout, or the caller gave up).
struct Forget<'a> {
    calls: &'a Mutex<Calls>,
    id: u64,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        lock(self.calls).pending.remove(&self.id);
    }
}

/// The plugin may still finish the work after kit stopped waiting, so the user is told to look first.
fn timeout_text(method: &str, timeout: Duration) -> String {
    format!(
        "plugin did not answer \"{method}\" within {}s; it may still be running in Figma, so check the file before retrying",
        js::num(timeout.as_millis() as f64 / 1000.0)
    )
}

/// `String(value)`, which `new Error(value)` made of a plugin error that is not a string.
fn js_string(value: Value) -> String {
    match value {
        Value::String(text) => text,
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js::num(n.as_f64().unwrap_or(f64::NAN)),
        Value::Array(items) => items
            .into_iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// What the listener tasks share with the bridge.
struct Shared {
    key: Option<Arc<str>>,
    connections: Mutex<Vec<Arc<Connection>>>,
    /// When a client was last refused (an outdated plugin, or one with the wrong key).
    refused: Mutex<Option<Instant>>,
}

impl Shared {
    fn refuse(&self) {
        *lock(&self.refused) = Some(Instant::now());
    }
}

impl ws::Handler for Shared {
    type Conn = Arc<Connection>;

    fn open(&self, socket: Socket, port: u16) -> Arc<Connection> {
        let connection = Arc::new(Connection::new(socket, port));
        let waiting = {
            let mut connections = lock(&self.connections);
            connections.push(connection.clone());
            connections
                .iter()
                .filter(|c| !c.verified.load(Ordering::SeqCst))
                .count()
        };
        if waiting > MAX_UNVERIFIED {
            connection.socket.close();
            return connection;
        }
        connection.challenge();
        let waiting = connection.clone();
        tokio::spawn(async move {
            tokio::time::sleep(VERIFY_TIMEOUT).await;
            if !waiting.verified.load(Ordering::SeqCst) {
                waiting.socket.close();
            }
        });
        connection
    }

    fn message(&self, connection: &Arc<Connection>, text: String) {
        if connection.verified.load(Ordering::SeqCst) {
            connection.receive(&text);
            return;
        }
        let Some(key) = &self.key else {
            connection.socket.close();
            return;
        };
        if !connection.verify(key, &text) {
            self.refuse();
            connection.socket.close();
            return;
        }
        let asking = connection.clone();
        tokio::spawn(async move {
            if let Ok(answer) = asking.request("info", json!({}), INFO_TIMEOUT).await
                && let Ok(info) = serde_json::from_value(answer)
            {
                asking.set_info(info);
            }
        });
    }

    fn close(&self, connection: Arc<Connection>) {
        // Gone from the list before its calls fail, so their callers no longer see it.
        lock(&self.connections).retain(|c| !Arc::ptr_eq(c, &connection));
        connection.drop_all();
    }

    fn refused(&self) {
        self.refuse();
    }
}

/// The plugin connections of this kit process.
pub struct Bridge {
    /// `None` for a bridge that never listens.
    key: Option<Arc<str>>,
    shared: Arc<Shared>,
    server: Mutex<Option<ws::Server>>,
    port: Mutex<Option<u16>>,
    problem: Mutex<Option<String>>,
}

impl Bridge {
    fn with(key: Option<Arc<str>>, problem: Option<String>) -> Self {
        Bridge {
            shared: Arc::new(Shared {
                key: key.clone(),
                connections: Mutex::new(Vec::new()),
                refused: Mutex::new(None),
            }),
            key,
            server: Mutex::new(None),
            port: Mutex::new(None),
            problem: Mutex::new(problem),
        }
    }

    /// `key`: the secret in ~/.kit/bridge.key, which `kit plugin` writes into the plugin.
    pub fn new(key: String) -> Self {
        Bridge::with(Some(key.into()), None)
    }

    /// A bridge that does not listen, and why.
    pub fn off(problem: String) -> Self {
        Bridge::with(None, Some(problem))
    }

    /// Listens on the first free port of `ports`; when none is free, `problem` says so.
    pub async fn start(&self, ports: &[u16]) {
        if self.key.is_none() {
            return;
        }
        for &port in ports {
            // Port taken (another kit, another app): try the next.
            if let Ok(server) = ws::listen(port, self.shared.clone()).await {
                *lock(&self.server) = Some(server);
                *lock(&self.port) = Some(port);
                *lock(&self.problem) = None;
                return;
            }
        }
        let end = |port: Option<&u16>| port.map_or_else(|| "undefined".to_string(), u16::to_string);
        *lock(&self.problem) = Some(format!(
            "ports {}–{} are all in use",
            end(ports.first()),
            end(ports.last())
        ));
    }

    pub fn port(&self) -> Option<u16> {
        *lock(&self.port)
    }

    /// Why the bridge is not listening, when it is not.
    pub fn problem(&self) -> Option<String> {
        lock(&self.problem).clone()
    }

    /// True when a client was refused in the last few minutes: an outdated plugin, or one with the wrong key.
    pub fn refused_recently(&self) -> bool {
        lock(&self.shared.refused).is_some_and(|at| at.elapsed() < REFUSED_FOR)
    }

    /// The plugin connections that proved they hold the key, oldest first.
    pub fn connections(&self) -> Vec<Arc<Connection>> {
        lock(&self.shared.connections)
            .iter()
            .filter(|c| c.verified.load(Ordering::SeqCst))
            .cloned()
            .collect()
    }

    /// Closes every connection and stops listening, releasing the port.
    // Only tests stop a bridge: kit's listeners end with its process, as in the TypeScript build.
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn stop(&self) {
        let connections = std::mem::take(&mut *lock(&self.shared.connections));
        for connection in connections {
            connection.close();
        }
        let server = lock(&self.server).take();
        if let Some(server) = server {
            server.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::testing::{PluginClient, handshake};
    use super::*;

    const KEY: &str = "test-bridge-key";

    async fn started(ports: &[u16]) -> Bridge {
        let bridge = Bridge::new(KEY.into());
        bridge.start(ports).await;
        bridge
    }

    /// A fake plugin: answers `info`, echoes `echo`, never answers `hang`, disconnects on `leave`, fails anything else.
    async fn plugin(port: u16) {
        let mut client = PluginClient::connect(port, KEY)
            .await
            .expect("the plugin connects");
        tokio::spawn(async move {
            while let Some(text) = client.next_message().await {
                let msg: Value = serde_json::from_str(&text).expect("kit sends JSON");
                let reply = match msg["method"].as_str().unwrap_or_default() {
                    "info" => json!({ "id": msg["id"], "result": {
                        "fileKey": "KEY123", "fileName": "Sample App", "page": { "id": "0:1", "name": "WebApp" },
                        "user": "Ada", "selection": 2, "pluginVersion": "0.1.0", "protocol": 4
                    } }),
                    "echo" => json!({ "id": msg["id"], "result": msg["params"] }),
                    "hang" => continue,
                    "leave" => return,
                    method => {
                        json!({ "id": msg["id"], "error": format!("unknown method \"{method}\"") })
                    }
                };
                client.send(&reply.to_string()).await;
            }
        });
    }

    /// Waits up to two seconds for `ready`.
    async fn eventually(ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ready() {
            assert!(Instant::now() < deadline, "condition not met within 2 s");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn first_connection(bridge: &Bridge) -> Arc<Connection> {
        eventually(|| !bridge.connections().is_empty()).await;
        bridge.connections()[0].clone()
    }

    #[tokio::test]
    async fn carries_messages_of_every_frame_length_both_ways_and_reports_plugin_errors() {
        let bridge = started(&[47380]).await;
        assert_eq!(bridge.port(), Some(47380));
        assert_eq!(bridge.problem(), None);
        plugin(47380).await;
        let connection = first_connection(&bridge).await;
        for size in [10, 300, 70_000] {
            let params = json!({ "text": "x".repeat(size) });
            let answer = connection
                .request("echo", params.clone(), Duration::from_secs(5))
                .await;
            assert_eq!(answer, Ok(params));
        }
        let failed = connection
            .request("nope", json!({}), Duration::from_secs(5))
            .await;
        assert_eq!(failed, Err("unknown method \"nope\"".to_string()));

        // Asked on connect, in the background.
        eventually(|| connection.info().is_some()).await;
        let info = connection.info().unwrap();
        assert_eq!(info.file_key.as_deref(), Some("KEY123"));
        assert_eq!(info.file_name, "Sample App");
        assert_eq!(info.page.name, "WebApp");
        assert_eq!(info.selection, 2.0);
        assert_eq!(info.protocol, Some(PROTOCOL));
        assert!(connection.since_ms() > 1.7e12);
        bridge.stop().await;
    }

    #[tokio::test]
    async fn moves_to_the_next_port_when_one_is_taken_and_says_when_all_are() {
        let ports = [47381, 47382];
        let first = started(&ports).await;
        let second = started(&ports).await;
        assert_eq!([first.port(), second.port()], [Some(47381), Some(47382)]);
        let third = started(&ports).await;
        assert_eq!(third.port(), None);
        assert_eq!(
            third.problem().as_deref(),
            Some("ports 47381–47382 are all in use")
        );
        first.stop().await;
        second.stop().await;
    }

    #[tokio::test]
    async fn forgets_a_plugin_that_disconnects_and_fails_its_pending_calls() {
        let bridge = started(&[47383]).await;
        plugin(47383).await;
        let connection = first_connection(&bridge).await;
        let wait = Duration::from_secs(2);
        let (hanging, leaving) = tokio::join!(
            connection.request("hang", json!({}), wait),
            connection.request("leave", json!({}), wait)
        );
        assert_eq!(hanging, Err("plugin disconnected".to_string()));
        assert_eq!(leaving, Err("plugin disconnected".to_string()));
        assert!(bridge.connections().is_empty());
        let later = connection.request("echo", json!({}), wait).await;
        assert_eq!(later, Err("plugin disconnected".to_string()));
        bridge.stop().await;
    }

    #[tokio::test]
    async fn refuses_web_pages_with_a_real_origin_even_with_the_key() {
        let bridge = started(&[47384]).await;
        assert_eq!(
            handshake(47384, &[("Origin", "https://evil.example")], "/").await,
            Some(403)
        );
        assert!(bridge.connections().is_empty());
        assert!(!bridge.refused_recently());
        bridge.stop().await;
    }

    /// The same vector as tests/plugin/ui-hmac.test.mjs: kit and the plugin window must agree.
    #[test]
    fn makes_the_proof_the_plugin_window_makes() {
        assert_eq!(
            proof("k", &["plugin", "47000", "abc", "def"]),
            "39950cba7d22c561ff4f2edb39a21a33a47e7af0b1152bfebf1f73453b2bbdd4"
        );
    }

    #[tokio::test]
    async fn refuses_an_outdated_plugin_that_still_sends_its_key_in_the_address() {
        let bridge = started(&[47385]).await;
        // A sandboxed iframe on any website sends origin "null", like the plugin does.
        let null = [("Origin", "null")];
        assert_eq!(handshake(47385, &null, "/").await, Some(101));
        assert!(!bridge.refused_recently());
        assert_eq!(
            handshake(47385, &null, &format!("/?other=1&key={KEY}")).await,
            Some(403)
        );
        assert!(bridge.refused_recently());
        bridge.stop().await;
    }

    #[tokio::test]
    async fn a_client_that_cannot_answer_the_challenge_never_becomes_a_plugin() {
        let bridge = started(&[47390]).await;
        // Wrong key: the proof does not match, so kit closes the connection and notes the refusal.
        assert!(PluginClient::connect(47390, "not-the-key").await.is_err());
        assert!(bridge.connections().is_empty());
        assert!(bridge.refused_recently());
        bridge.stop().await;

        // Silent: connected, but no request reaches it.
        let bridge = started(&[47391]).await;
        let mut silent = PluginClient::connect_unverified(47391).await.unwrap();
        assert!(silent.next_message().await.unwrap().contains("challenge"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(bridge.connections().is_empty());
        bridge.stop().await;
    }

    #[tokio::test]
    async fn kit_does_not_answer_with_a_proof_unless_the_client_holds_the_key() {
        let bridge = started(&[47392]).await;
        let mut client = PluginClient::connect_unverified(47392).await.unwrap();
        let challenge = client.next_message().await.unwrap();
        let challenge: Value = serde_json::from_str(&challenge).unwrap();
        let theirs = challenge["nonce"].as_str().unwrap();
        // The plugin's proof, made with a key that is not kit's.
        let wrong = proof("another-key", &["plugin", "47392", theirs, "abc"]);
        client
            .send(&json!({ "type": "auth", "nonce": "abc", "proof": wrong }).to_string())
            .await;
        assert_eq!(client.next_message().await, None);
        bridge.stop().await;
    }

    #[tokio::test]
    async fn drops_connections_beyond_the_number_that_may_wait_for_the_challenge() {
        let bridge = started(&[47393]).await;
        let mut held = Vec::new();
        for _ in 0..=MAX_UNVERIFIED {
            held.push(PluginClient::connect_unverified(47393).await.unwrap());
        }
        let mut over = PluginClient::connect_unverified(47393).await.unwrap();
        assert_eq!(over.next_message().await, None);
        bridge.stop().await;
    }

    #[tokio::test]
    async fn refuses_another_host_name_and_a_handshake_without_its_key() {
        let bridge = started(&[47386]).await;
        let path = "/";
        assert_eq!(
            handshake(47386, &[("Host", "evil.example:47386")], path).await,
            Some(403)
        );
        assert_eq!(
            handshake(47386, &[("Host", "localhost:47999")], path).await,
            Some(403)
        );
        assert_eq!(
            handshake(47386, &[("Host", "127.0.0.1:47386")], path).await,
            Some(101)
        );
        assert_eq!(
            handshake(47386, &[("Host", "[::1]:47386")], path).await,
            Some(101)
        );
        assert_eq!(
            handshake(47386, &[("Sec-WebSocket-Key", "")], path).await,
            Some(403)
        );
        assert!(!bridge.refused_recently());
        bridge.stop().await;
    }

    #[tokio::test]
    async fn stop_closes_the_plugins_and_releases_the_port() {
        let bridge = started(&[47387]).await;
        let mut client = PluginClient::connect(47387, KEY).await.unwrap();
        let connection = first_connection(&bridge).await;
        assert!(client.next_message().await.unwrap().contains("\"info\""));
        let pending = connection.request("echo", json!({}), Duration::from_secs(2));
        let (answer, ()) = tokio::join!(pending, async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            bridge.stop().await;
        });
        assert_eq!(answer, Err("plugin disconnected".to_string()));
        assert!(bridge.connections().is_empty());
        // The echo request, then the close.
        assert!(client.next_message().await.unwrap().contains("\"echo\""));
        assert_eq!(client.next_message().await, None);
        let again = started(&[47387]).await;
        assert_eq!(again.port(), Some(47387));
        again.stop().await;
    }

    #[tokio::test]
    async fn answers_plain_http_with_websocket_only_and_an_off_bridge_never_listens() {
        let off = Bridge::off("cannot read the key".into());
        off.start(&[47388]).await;
        assert_eq!(off.port(), None);
        assert_eq!(off.problem().as_deref(), Some("cannot read the key"));

        let bridge = started(&[47388]).await;
        let plain = [("Connection", ""), ("Upgrade", "")];
        assert_eq!(handshake(47388, &plain, "/").await, Some(426));
        bridge.stop().await;
    }

    #[tokio::test]
    async fn a_plugin_that_does_not_answer_times_out_with_advice_to_check_the_file() {
        let bridge = started(&[47389]).await;
        plugin(47389).await;
        let connection = first_connection(&bridge).await;
        let answer = connection
            .request("hang", json!({}), Duration::from_millis(500))
            .await;
        assert_eq!(
            answer,
            Err("plugin did not answer \"hang\" within 0.5s; it may still be running in Figma, so check the file before retrying".to_string())
        );
        assert!(timeout_text("exec", Duration::from_secs(120)).contains("within 120s;"));
        // The connection stays usable.
        assert_eq!(
            connection
                .request("echo", json!(1), Duration::from_secs(5))
                .await,
            Ok(json!(1))
        );
        bridge.stop().await;
    }

    #[test]
    fn ignores_replies_that_are_not_json_or_have_no_known_numeric_id() {
        let (socket, _outgoing) = Socket::new();
        let connection = Connection::new(socket, 47000);
        let (answer, mut reply) = oneshot::channel();
        lock(&connection.calls).pending.insert(1, answer);
        for text in [
            "not json",
            "[1]",
            r#"{"id":"1","result":0}"#,
            r#"{"result":0}"#,
            r#"{"id":2,"result":0}"#,
        ] {
            connection.receive(text);
            assert!(reply.try_recv().is_err(), "{text}");
        }
        connection.receive(r#"{"id":1.0,"error":null}"#);
        assert_eq!(reply.try_recv().unwrap(), Err("null".to_string()));
    }

    /// The plugin is plain JavaScript: these numbers are copied there by hand.
    #[test]
    fn the_plugin_expects_this_protocol_and_these_ports() {
        let code = include_str!("../../plugin/code.js");
        let ui = include_str!("../../plugin/ui.html");
        let manifest: Value =
            serde_json::from_str(include_str!("../../plugin/manifest.json")).unwrap();

        let protocol = regex::Regex::new(r"(?m)^const PROTOCOL = (\d+)$").unwrap();
        let protocol: f64 = protocol.captures(code).expect("PROTOCOL in code.js")[1]
            .parse()
            .unwrap();
        assert_eq!(protocol, PROTOCOL);

        let ports = regex::Regex::new(r"const PORTS = \[([\d, ]+)\]").unwrap();
        let ui_ports: Vec<u16> = ports.captures(ui).expect("PORTS in ui.html")[1]
            .split(',')
            .map(|p| p.trim().parse().unwrap())
            .collect();
        assert_eq!(ui_ports, PORTS);

        let allowed: Vec<u16> = manifest["networkAccess"]["devAllowedDomains"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                d.as_str()
                    .unwrap()
                    .strip_prefix("ws://localhost:")
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .collect();
        assert_eq!(allowed, PORTS);
    }
}
