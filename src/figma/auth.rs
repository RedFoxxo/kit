//! How kit authenticates its requests to Figma: a personal access token, or the
//! user's own OAuth app with a browser sign-in.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use url::{Url, form_urlencoded};

use crate::figma::Clock;
use crate::figma::http::{BoxFuture, Request, Transport, redact};
use crate::format::js;

pub trait Auth: Send + Sync {
    /// What the user set up, for error hints ("FIGMA_TOKEN", "the Figma sign-in").
    fn label(&self) -> &'static str;
    /// The header (name, value) for the next request, or why there is none.
    fn header(&self) -> BoxFuture<'_, Result<(String, String), String>>;
    /// Figma refused a request sent with the header `value`: true when a newer
    /// credential is ready, so the request is worth sending once more.
    fn rejected<'a>(&'a self, value: &'a str) -> BoxFuture<'a, bool>;
    /// Strings that must never appear in an answer or a log.
    fn secrets(&self) -> Vec<String>;
}

/// A personal access token from FIGMA_TOKEN.
pub struct TokenAuth(pub String);

impl Auth for TokenAuth {
    fn label(&self) -> &'static str {
        "FIGMA_TOKEN"
    }

    fn header(&self) -> BoxFuture<'_, Result<(String, String), String>> {
        Box::pin(async move { Ok(("X-Figma-Token".to_string(), self.0.clone())) })
    }

    fn rejected<'a>(&'a self, _value: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn secrets(&self) -> Vec<String> {
        vec![self.0.clone()]
    }
}

/// Scopes kit asks for; the OAuth app must have all of them.
pub const SCOPES: [&str; 5] = [
    "current_user:read",
    "file_content:read",
    "file_metadata:read",
    "file_comments:read",
    "file_comments:write",
];
/// Loopback port of the sign-in callback; the app's redirect URL is `http://127.0.0.1:7390/callback`.
pub const CALLBACK_PORT: u16 = 7390;
/// How long `login` waits for the browser before answering with the link.
pub const LOGIN_WAIT: Duration = Duration::from_secs(30);

/// Opens a URL in the browser; false when no browser could be started.
pub type Opener = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub struct OAuthOptions {
    pub client_id: String,
    pub client_secret: String,
    /// Where the sign-in is kept, readable by the user only.
    pub file: PathBuf,
    pub api_base: String,
    pub authorize_url: String,
    pub port: u16,
    pub net: Arc<dyn Transport>,
    pub open: Opener,
    pub now: Clock,
    pub login_wait: Duration,
}

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
/// Figma's documented default lifetime, for an answer without `expires_in`.
const DEFAULT_LIFETIME_S: f64 = 90.0 * 24.0 * 60.0 * 60.0;
/// How long a started sign-in accepts the browser's callback.
const LOGIN_TTL: Duration = Duration::from_secs(10 * 60);
/// Longest request head the callback reads; browsers send far less.
const MAX_HEAD: usize = 16 * 1024;

const NOT_SIGNED_IN: &str =
    "Not signed in to Figma. Call auth_login: it opens Figma in the browser to sign in.";
const EXPIRED: &str = "The Figma sign-in expired or was revoked. Call auth_login to sign in again.";

/// The sign-in as kept in `opts.file`, shared with the other kit processes (and
/// the TypeScript kit): `{clientId, accessToken, refreshToken, refreshAt}`.
struct Stored {
    access_token: String,
    refresh_token: String,
    /// Epoch ms when kit renews the access token: a day before it expires, or halfway for a short-lived one.
    refresh_at: f64,
    /// The whole object as read, so a refresh keeps keys it does not know, like the TypeScript spread.
    raw: Map<String, Value>,
}

impl Stored {
    /// The file's content when it is a sign-in of this app.
    fn parse(data: Value, client_id: &str) -> Option<Stored> {
        let Value::Object(raw) = data else {
            return None;
        };
        if raw.get("clientId").and_then(Value::as_str) != Some(client_id) {
            return None;
        }
        Some(Stored {
            access_token: raw.get("accessToken")?.as_str()?.to_string(),
            refresh_token: raw.get("refreshToken")?.as_str()?.to_string(),
            refresh_at: raw.get("refreshAt")?.as_f64()?,
            raw,
        })
    }

    /// `raw` with the tokens set, keeping the position of keys already there.
    fn new(
        mut raw: Map<String, Value>,
        access_token: String,
        refresh_token: String,
        refresh_at: f64,
    ) -> Stored {
        raw.insert("accessToken".into(), Value::String(access_token.clone()));
        raw.insert("refreshToken".into(), Value::String(refresh_token.clone()));
        raw.insert("refreshAt".into(), js_number(refresh_at));
        Stored {
            access_token,
            refresh_token,
            refresh_at,
            raw,
        }
    }
}

/// A number as JSON.stringify writes it: whole numbers without `.0`.
fn js_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

/// A sign-in waiting for the browser.
#[derive(Clone)]
struct Pending {
    id: u64,
    url: String,
    /// Set once to the answer for `login`.
    done: watch::Receiver<Option<String>>,
}

/// What the callback server of one sign-in checks and settles.
struct SignIn {
    id: u64,
    state: String,
    verifier: String,
    done: watch::Sender<Option<String>>,
    /// Set once Figma's answer arrived: a reload or a second request must not exchange the code again.
    received: AtomicBool,
}

#[derive(Default)]
struct State {
    stored: Option<Arc<Stored>>,
    expired: bool,
    pending: Option<Pending>,
}

/// What Figma's token endpoints answered.
struct Tokens {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<f64>,
}

struct Inner {
    opts: OAuthOptions,
    /// Never held across an await.
    state: Mutex<State>,
    /// One refresh at a time per process; the callers that waited share its result.
    refreshing: tokio::sync::Mutex<()>,
    /// Refreshes finished, and the result of the last one.
    refreshes: AtomicU64,
    refreshed: AtomicBool,
    sign_ins: AtomicU64,
}

/// Figma OAuth with the user's own app (FIGMA_CLIENT_ID, FIGMA_CLIENT_SECRET):
/// browser sign-in with PKCE and a loopback callback, the tokens in one file shared
/// by every kit process of the user, refreshed before they expire.
pub struct OAuth {
    inner: Arc<Inner>,
}

impl OAuth {
    pub fn new(opts: OAuthOptions) -> Self {
        OAuth {
            inner: Arc::new(Inner {
                opts,
                state: Mutex::new(State::default()),
                refreshing: tokio::sync::Mutex::new(()),
                refreshes: AtomicU64::new(0),
                refreshed: AtomicBool::new(false),
                sign_ins: AtomicU64::new(0),
            }),
        }
    }

    /// Signs in through the browser, or reports the account already signed in.
    /// Answers once the browser comes back, or after a wait with the link to
    /// open; a later call picks up the same sign-in.
    pub async fn login(&self, force: bool) -> String {
        self.inner.login(force).await
    }
}

impl Auth for OAuth {
    fn label(&self) -> &'static str {
        "the Figma sign-in"
    }

    fn header(&self) -> BoxFuture<'_, Result<(String, String), String>> {
        Box::pin(self.inner.header())
    }

    fn rejected<'a>(&'a self, value: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(self.inner.rejected(value))
    }

    fn secrets(&self) -> Vec<String> {
        self.inner.secrets()
    }
}

impl Inner {
    fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.opts.port)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stored(&self) -> Option<Arc<Stored>> {
        self.state().stored.clone()
    }

    fn secrets(&self) -> Vec<String> {
        let state = self.state();
        let stored = state.stored.as_deref();
        [
            Some(&self.opts.client_secret),
            stored.map(|s| &s.access_token),
            stored.map(|s| &s.refresh_token),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect()
    }

    fn redact(&self, text: &str) -> String {
        redact(text, &self.secrets())
    }

    async fn header(&self) -> Result<(String, String), String> {
        // Another kit process may have signed in or refreshed since.
        if self.stored().is_none() {
            self.load().await;
        }
        let Some(mut stored) = self.stored() else {
            let expired = self.state().expired;
            return Err(if expired { EXPIRED } else { NOT_SIGNED_IN }.to_string());
        };
        if (self.opts.now)() >= stored.refresh_at {
            self.refresh(&stored.access_token).await;
            match self.stored() {
                Some(fresh) => stored = fresh,
                None => return Err(EXPIRED.to_string()),
            }
        }
        Ok((
            "Authorization".to_string(),
            format!("Bearer {}", stored.access_token),
        ))
    }

    async fn rejected(&self, value: &str) -> bool {
        let token = value.strip_prefix("Bearer ").unwrap_or(value);
        self.load().await;
        let Some(stored) = self.stored() else {
            return false;
        };
        if stored.access_token != token {
            return true;
        }
        // A 403 also means "this token can't open that file": only refresh a token Figma no longer accepts.
        if self.whoami(value).await.is_some() {
            return false;
        }
        self.refresh(token).await
    }

    async fn login(self: &Arc<Self>, force: bool) -> String {
        let pending = self.state().pending.is_some();
        if !force && !pending {
            self.load().await;
            if self.stored().is_some() {
                let who = match self.header().await {
                    Ok((_, value)) => self.whoami(&value).await,
                    Err(_) => None,
                };
                if let Some(who) = who {
                    return format!(
                        "Already signed in to Figma as {who}. Use force to sign in with another account."
                    );
                }
            }
        }
        let pending = self.state().pending.clone();
        let (pending, opened) = match pending {
            Some(pending) => (pending, true),
            None => match self.start(LOGIN_TTL).await {
                Ok(pending) => {
                    let opened = (self.opts.open)(&pending.url);
                    (pending, opened)
                }
                Err(message) => return message,
            },
        };
        let Pending { url, mut done, .. } = pending;
        if !opened {
            return format!(
                "Could not open a browser. Ask the user to open this link and sign in, then call auth_login again:\n{url}"
            );
        }
        // The sign-in keeps waiting in the background when this wait ends.
        if let Ok(Ok(answer)) =
            tokio::time::timeout(self.opts.login_wait, done.wait_for(Option::is_some)).await
        {
            return answer.clone().unwrap_or_default();
        }
        format!(
            "Still waiting for the user to finish signing in to Figma in the browser. If no page opened, ask them to open this link, then call auth_login again:\n{url}"
        )
    }

    /// Listens for the browser's callback for `ttl` and returns the sign-in to wait on.
    async fn start(self: &Arc<Self>, ttl: Duration) -> Result<Pending, String> {
        let random = SystemRandom::new();
        let mut state = [0u8; 16];
        let mut verifier = [0u8; 32];
        if random.fill(&mut state).is_err() || random.fill(&mut verifier).is_err() {
            return Err(
                "Could not start the Figma sign-in: the system gave no random numbers.".to_string(),
            );
        }
        let state = URL_SAFE_NO_PAD.encode(state);
        let verifier = URL_SAFE_NO_PAD.encode(verifier);
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &self.opts.client_id)
            .append_pair("redirect_uri", &self.redirect_uri())
            .append_pair("scope", &SCOPES.join(" "))
            .append_pair("state", &state)
            .append_pair("response_type", "code")
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .finish();
        let url = format!("{}?{query}", self.opts.authorize_url);

        let listener = TcpListener::bind(("127.0.0.1", self.opts.port))
            .await
            .map_err(|e| bind_error(self.opts.port, &e))?;
        let id = self.sign_ins.fetch_add(1, Ordering::SeqCst);
        let (done, waiting) = watch::channel(None);
        let pending = Pending {
            id,
            url,
            done: waiting,
        };
        self.state().pending = Some(pending.clone());
        let sign_in = Arc::new(SignIn {
            id,
            state,
            verifier,
            done,
            received: AtomicBool::new(false),
        });
        // A spawned task: a sign-in left waiting neither keeps the process alive nor delays its exit.
        tokio::spawn(self.clone().serve(listener, sign_in, ttl));
        Ok(pending)
    }

    /// Accepts callbacks until the sign-in is settled or `ttl` has passed; the port is free again after.
    async fn serve(self: Arc<Self>, listener: TcpListener, sign_in: Arc<SignIn>, ttl: Duration) {
        let mut settled = sign_in.done.subscribe();
        let expire = tokio::time::sleep(ttl);
        tokio::pin!(expire);
        loop {
            tokio::select! {
                _ = &mut expire => {
                    self.finish(&sign_in, "The Figma sign-in timed out. Call auth_login to try again.".to_string());
                    return;
                }
                _ = settled.changed() => return,
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        tokio::spawn(self.clone().answer(stream, sign_in.clone()));
                    }
                }
            }
        }
    }

    /// Answers one request to the callback port.
    async fn answer(self: Arc<Self>, mut stream: TcpStream, sign_in: Arc<SignIn>) {
        // A client that never finishes its request must not hold the connection open.
        let Some(target) = tokio::time::timeout(Duration::from_secs(10), read_target(&mut stream))
            .await
            .ok()
            .flatten()
        else {
            return;
        };
        let query = Url::parse(&self.redirect_uri())
            .ok()
            .and_then(|base| base.join(&target).ok())
            .filter(|url| url.path() == "/callback");
        let Some(query) = query else {
            respond(&mut stream, 404, None).await;
            return;
        };
        let param = |name: &str| {
            query
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        if param("state").as_deref() != Some(sign_in.state.as_str()) {
            let message = "This sign-in link is out of date. Go back to your AI tool and ask it to sign in to Figma again.";
            respond(&mut stream, 400, Some(message)).await;
            return;
        }
        if sign_in.received.swap(true, Ordering::SeqCst) {
            respond(
                &mut stream,
                409,
                Some("kit already received this sign-in. Go back to your AI tool."),
            )
            .await;
            return;
        }
        let Some(code) = param("code").filter(|code| !code.is_empty()) else {
            let message = "Figma did not sign you in. Go back to your AI tool and try again.";
            respond(&mut stream, 400, Some(message)).await;
            let error = param("error").unwrap_or_else(|| "no code".to_string());
            self.finish(
                &sign_in,
                format!("Figma did not sign in: {error}. Call auth_login to try again."),
            );
            return;
        };
        // Figma's code expires 30 seconds after it is issued: exchange it now.
        match self.exchange(&code, &sign_in.verifier).await {
            Ok(()) => {
                respond(
                    &mut stream,
                    200,
                    Some("Signed in to Figma. You can close this tab."),
                )
                .await;
                let result = self.signed_in().await;
                self.finish(&sign_in, result);
            }
            Err(message) => {
                let page = "Signing in to Figma failed. Go back to your AI tool for details.";
                respond(&mut stream, 502, Some(page)).await;
                let result = format!("Signing in to Figma failed: {}", self.redact(&message));
                self.finish(&sign_in, result);
            }
        }
    }

    /// Settles the sign-in once: `login` answers `result` and a new `login` starts afresh.
    fn finish(&self, sign_in: &SignIn, result: String) {
        {
            let mut state = self.state();
            if state.pending.as_ref().is_some_and(|p| p.id == sign_in.id) {
                state.pending = None;
            }
        }
        sign_in.done.send_if_modified(|done| {
            if done.is_some() {
                return false;
            }
            *done = Some(result);
            true
        });
    }

    async fn signed_in(&self) -> String {
        let who = match self.header().await {
            Ok((_, value)) => self.whoami(&value).await,
            Err(_) => None,
        };
        match who {
            Some(who) => format!("Signed in to Figma as {who}."),
            None => "Signed in to Figma.".to_string(),
        }
    }

    async fn exchange(&self, code: &str, verifier: &str) -> Result<(), String> {
        let redirect_uri = self.redirect_uri();
        let params = [
            ("redirect_uri", redirect_uri.as_str()),
            ("code", code),
            ("grant_type", "authorization_code"),
            ("code_verifier", verifier),
        ];
        let tokens = self
            .token_call("/v1/oauth/token", &params)
            .await
            .map_err(|(_, message)| message)?;
        let (Some(access_token), Some(refresh_token)) = (tokens.access_token, tokens.refresh_token)
        else {
            return Err("Figma answered without tokens".to_string());
        };
        let mut raw = Map::new();
        raw.insert(
            "clientId".into(),
            Value::String(self.opts.client_id.clone()),
        );
        let refresh_at = self.refresh_at(tokens.expires_in);
        self.save(Stored::new(raw, access_token, refresh_token, refresh_at))
            .await
            .map_err(|e| e.to_string())
    }

    /// Replaces the access token `stale`; true when a newer one is ready. One refresh at a
    /// time per process: callers that waited for one in flight share its result.
    async fn refresh(&self, stale: &str) -> bool {
        let seen = self.refreshes.load(Ordering::SeqCst);
        let _flight = self.refreshing.lock().await;
        if self.refreshes.load(Ordering::SeqCst) != seen {
            return self.refreshed.load(Ordering::SeqCst);
        }
        let refreshed = self.refresh_now(stale).await;
        self.refreshed.store(refreshed, Ordering::SeqCst);
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        refreshed
    }

    async fn refresh_now(&self, stale: &str) -> bool {
        // Another process may have refreshed already: Figma keeps one access token per user and app.
        self.load().await;
        let Some(stored) = self.stored() else {
            return false;
        };
        if stored.access_token != stale {
            return true;
        }
        let refresh_token = stored.refresh_token.as_str();
        let params = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ];
        let mut result = self.token_call("/v1/oauth/token", &params).await;
        if let Err((status, message)) = &result
            && refresh_grant_unsupported(*status, message)
        {
            // Figma moved refresh to /v1/oauth/token in 2025; the old endpoint serves older setups.
            result = self
                .token_call("/v1/oauth/refresh", &[("refresh_token", refresh_token)])
                .await;
        }
        let tokens = match result {
            Ok(tokens) => tokens,
            Err((status, message)) => {
                if refresh_token_is_dead(status, &message) {
                    self.forget().await;
                    self.state().expired = true;
                }
                return false;
            }
        };
        let Some(access_token) = tokens.access_token else {
            return false;
        };
        let refresh_token = tokens
            .refresh_token
            .unwrap_or_else(|| stored.refresh_token.clone());
        let refresh_at = self.refresh_at(tokens.expires_in);
        let saved = Stored::new(stored.raw.clone(), access_token, refresh_token, refresh_at);
        self.save(saved).await.is_ok()
    }

    /// POSTs a form to a token endpoint with the app's credentials.
    async fn token_call(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<Tokens, (u16, String)> {
        let credentials = format!("{}:{}", self.opts.client_id, self.opts.client_secret);
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params)
            .finish();
        let request = Request {
            method: "POST",
            url: format!("{}{path}", self.opts.api_base),
            headers: vec![
                (
                    "Authorization".to_string(),
                    format!("Basic {}", STANDARD.encode(credentials)),
                ),
                (
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                ),
            ],
            body: Some(body.into_bytes()),
            guarded: false,
        };
        let failed = |message: String| (0, self.redact(&message));
        let response = self.opts.net.send(request).await.map_err(failed)?;
        let status = response.status;
        let ok = response.ok();
        let text = response.text().await.map_err(failed)?;
        if !ok {
            return Err((
                status,
                self.redact(&format!("{status} {}", js::slice_units(&text, 300))),
            ));
        }
        let data: Value = serde_json::from_str(&text).map_err(|e| failed(e.to_string()))?;
        let text_field = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_string);
        Ok(Tokens {
            access_token: text_field("access_token").filter(|t| !t.is_empty()),
            refresh_token: text_field("refresh_token"),
            expires_in: data.get("expires_in").and_then(Value::as_f64),
        })
    }

    /// The signed-in user as "handle (email)", or None when Figma refuses the token.
    async fn whoami(&self, header: &str) -> Option<String> {
        let request =
            Request::get(format!("{}/v1/me", self.opts.api_base)).header("Authorization", header);
        let response = self.opts.net.send(request).await.ok()?;
        if !response.ok() {
            return None;
        }
        let me: Value = serde_json::from_slice(&response.bytes().await.ok()?).ok()?;
        if me.is_null() {
            return None;
        }
        let field = |key: &str| {
            me.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let who = match (field("handle"), field("email")) {
            (Some(handle), Some(email)) => format!("{handle} ({email})"),
            (Some(handle), None) => handle.to_string(),
            (None, Some(email)) => format!("({email})"),
            (None, None) => "an unnamed user".to_string(),
        };
        Some(who)
    }

    async fn load(&self) {
        let data = tokio::fs::read(&self.opts.file)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let stored = data.and_then(|data| Stored::parse(data, &self.opts.client_id));
        let mut state = self.state();
        if stored.is_some() {
            state.expired = false;
        }
        state.stored = stored.map(Arc::new);
    }

    /// Writes the sign-in for every kit process: a temp file renamed over the old one,
    /// so a reader never sees half a file.
    async fn save(&self, stored: Stored) -> io::Result<()> {
        let file = &self.opts.file;
        if let Some(dir) = file.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            let mut builder = tokio::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir).await?;
        }
        let mut temp = file.as_os_str().to_owned();
        temp.push(format!(".{}.tmp", std::process::id()));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut out = options.open(&temp).await?;
        out.write_all(&serde_json::to_vec(&stored.raw)?).await?;
        out.flush().await?;
        drop(out);
        tokio::fs::rename(&temp, file).await?;
        let mut state = self.state();
        state.stored = Some(Arc::new(stored));
        state.expired = false;
        Ok(())
    }

    async fn forget(&self) {
        let _ = tokio::fs::remove_file(&self.opts.file).await;
        self.state().stored = None;
    }

    fn refresh_at(&self, expires_in: Option<f64>) -> f64 {
        let lifetime = expires_in.unwrap_or(DEFAULT_LIFETIME_S) * 1000.0;
        (self.opts.now)() + (lifetime - DAY_MS).max(lifetime / 2.0)
    }
}

/// Why the callback port could not be opened, as `login` answers it.
fn bind_error(port: u16, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::AddrInUse {
        format!(
            "Port {port} is busy, probably with a sign-in started by another kit session. Ask the user to finish that one in the browser (or wait 10 minutes), then call auth_login again."
        )
    } else {
        format!("Could not wait for the sign-in on port {port}: {error}")
    }
}

/// Whether the token endpoint does not know the refresh grant (kit then tries the legacy endpoint once).
fn refresh_grant_unsupported(status: u16, message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    status == 404
        || (matches!(status, 400 | 405 | 501)
            && (message.contains("unsupported_grant") || message.contains("unsupported grant")))
}

/// Whether Figma's refusal of a refresh means the refresh token is dead, so only a new sign-in
/// helps. Busy answers (408, 429, 5xx), a 403 (a proxy or firewall in the way) and a refusal of
/// the app's own credentials (a wrong or changed client secret) leave the sign-in alone: the
/// file is shared by every kit session, and one misconfigured session must not end the others.
fn refresh_token_is_dead(status: u16, message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    matches!(status, 400 | 401 | 404 | 410)
        && !message.contains("client")
        && !message.contains("secret")
}

/// The request target of an HTTP request (`/callback?code=…`), read up to the end of its head
/// so closing the connection after the answer does not reset it.
async fn read_target(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        let from = head.len().saturating_sub(3);
        head.extend_from_slice(&chunk[..n]);
        if head[from..].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if head.len() > MAX_HEAD {
            return None;
        }
    }
    let line = head.split(|&b| b == b'\n').next()?;
    let target = std::str::from_utf8(line).ok()?.split(' ').nth(1)?;
    Some(target.to_string())
}

/// Sends an answer and closes the connection; `message` becomes a small HTML page.
async fn respond(stream: &mut TcpStream, status: u16, message: Option<&str>) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Bad Gateway",
    };
    let (content_type, body) = match message {
        Some(message) => (
            "Content-Type: text/html; charset=utf-8\r\n",
            format!("<!doctype html><title>kit</title><p>{message}</p>"),
        ),
        None => ("", String::new()),
    };
    let answer = format!(
        "HTTP/1.1 {status} {reason}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(answer.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Opens the URL in the default browser without a shell, so `&` in the URL stays literal.
pub fn open_browser(url: &str) -> bool {
    let (command, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(windows) {
        ("rundll32", vec!["url.dll,FileProtocolHandler", url])
    } else {
        ("xdg-open", vec![url])
    };
    let spawned = std::process::Command::new(command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        Ok(mut child) => {
            // Reap it whenever it exits, so it does not stay a zombie for the life of kit.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::{AtomicU16, AtomicUsize};

    use serde_json::json;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use crate::figma::http::{Api, Full, Http, Response};
    use crate::figma::system_clock;

    const API: &str = "https://api.test";
    const DAY: u64 = 24 * 60 * 60 * 1000;

    /// A started sign-in holds its callback port for minutes, so each test gets its own.
    static NEXT_PORT: AtomicU16 = AtomicU16::new(47395);

    fn port() -> u16 {
        let port = NEXT_PORT.fetch_add(1, Ordering::SeqCst);
        assert!(port <= 47449, "the auth tests have ports 47395-47449 only");
        port
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Call {
        path: String,
        auth: Option<String>,
        body: String,
    }

    /// A fake Figma API. `tokens` are the access tokens Figma accepts; the token
    /// endpoints hand out the next one from `issue`, valid for `lifetime` seconds.
    struct Fake {
        tokens: Mutex<Vec<String>>,
        issue: Mutex<VecDeque<String>>,
        /// None: the answer leaves out `expires_in`.
        lifetime: Option<u64>,
        refresh_status: Option<u16>,
        /// The token endpoint answers a refresh with this status and message; the legacy endpoint still works.
        token_refresh_refusal: Option<(u16, &'static str)>,
        file_status: Option<u16>,
        /// Figma refuses the code exchange with this status.
        token_status: Option<u16>,
        calls: Mutex<Vec<Call>>,
    }

    impl Fake {
        fn new(tokens: &[&str], issue: &[&str]) -> Fake {
            Fake {
                tokens: Mutex::new(tokens.iter().map(|t| t.to_string()).collect()),
                issue: Mutex::new(issue.iter().map(|t| t.to_string()).collect()),
                lifetime: Some(90 * 86400),
                refresh_status: None,
                token_refresh_refusal: None,
                file_status: None,
                token_status: None,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        fn paths(&self) -> Vec<String> {
            self.calls().into_iter().map(|c| c.path).collect()
        }

        fn clear(&self) {
            self.calls.lock().unwrap().clear();
        }

        fn tokens(&self, refresh: bool) -> Value {
            let mut answer = Map::new();
            if let Some(token) = self.issue.lock().unwrap().pop_front() {
                answer.insert("access_token".into(), json!(token));
            }
            if !refresh {
                answer.insert("refresh_token".into(), json!("refresh-1"));
            }
            if let Some(lifetime) = self.lifetime {
                answer.insert("expires_in".into(), json!(lifetime));
            }
            Value::Object(answer)
        }

        fn answer(&self, request: &Request) -> Response {
            let path = Url::parse(&request.url).unwrap().path().to_string();
            let auth = request.header_value("authorization").map(str::to_string);
            let body = String::from_utf8(request.body.clone().unwrap_or_default()).unwrap();
            self.calls.lock().unwrap().push(Call {
                path: path.clone(),
                auth: auth.clone(),
                body: body.clone(),
            });
            let refreshing = path == "/v1/oauth/token" && body.contains("grant_type=refresh_token");
            match path.as_str() {
                "/v1/oauth/token" if refreshing => {
                    match (self.token_refresh_refusal, self.refresh_status) {
                        (Some((status, message)), _) => answer(status, json!({ "error": message })),
                        (None, Some(status)) => answer(
                            status,
                            json!({ "error": "invalid refresh token refresh-1" }),
                        ),
                        (None, None) => answer(200, self.tokens(true)),
                    }
                }
                "/v1/oauth/token" => match self.token_status {
                    Some(status) => answer(
                        status,
                        json!({ "error": "client shh-secret is not allowed" }),
                    ),
                    None => answer(200, self.tokens(false)),
                },
                "/v1/oauth/refresh" => match self.refresh_status {
                    Some(status) => answer(
                        status,
                        json!({ "error": "invalid refresh token refresh-1" }),
                    ),
                    None => answer(200, self.tokens(true)),
                },
                _ => {
                    let token = auth.map(|a| a.replacen("Bearer ", "", 1));
                    if !token.is_some_and(|t| self.tokens.lock().unwrap().contains(&t)) {
                        return answer(403, json!({ "status": 403, "err": "Invalid token" }));
                    }
                    if path == "/v1/me" {
                        return answer(200, json!({ "handle": "Ada", "email": "ada@example.com" }));
                    }
                    if let Some(status) = self.file_status {
                        return answer(
                            status,
                            json!({ "status": status, "err": "File not shared" }),
                        );
                    }
                    answer(200, json!({ "name": "File" }))
                }
            }
        }
    }

    fn answer(status: u16, body: Value) -> Response {
        Response {
            status,
            status_text: String::new(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: Full::body(body.to_string()),
        }
    }

    impl Transport for Fake {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
            let response = self.answer(&request);
            Box::pin(async move { Ok(response) })
        }
    }

    /// A folder of its own, removed after the test.
    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Temp {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("kit-auth-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("auth.json")
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A sign-in as another kit process left it.
    fn store(file: &Path, access_token: &str, refresh_at: f64, client_id: &str) {
        let stored = json!({
            "clientId": client_id,
            "refreshToken": "refresh-1",
            "accessToken": access_token,
            "refreshAt": js_number(refresh_at),
        });
        std::fs::write(file, stored.to_string()).unwrap();
    }

    fn read_json(file: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    }

    fn now_ms() -> f64 {
        (system_clock())()
    }

    /// A clock the test moves by hand.
    fn manual(at: &Arc<AtomicU64>) -> Clock {
        let at = at.clone();
        Arc::new(move || at.load(Ordering::SeqCst) as f64)
    }

    fn options(file: &Path, fake: &Arc<Fake>) -> OAuthOptions {
        OAuthOptions {
            client_id: "client".into(),
            client_secret: "shh-secret".into(),
            file: file.to_path_buf(),
            api_base: API.into(),
            authorize_url: "https://www.figma.com/oauth".into(),
            port: port(),
            net: fake.clone(),
            open: Arc::new(|_: &str| true),
            now: system_clock(),
            login_wait: Duration::from_secs(3),
        }
    }

    fn api(auth: &Arc<OAuth>, fake: &Arc<Fake>) -> Api {
        Api::new(auth.clone(), API, fake.clone())
    }

    fn spawn_login(auth: &Arc<OAuth>, force: bool) -> JoinHandle<String> {
        let auth = auth.clone();
        tokio::spawn(async move { auth.login(force).await })
    }

    fn param(url: &str, name: &str) -> Option<String> {
        let url = Url::parse(url).unwrap();
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    }

    fn form(body: &str, name: &str) -> Option<String> {
        form_urlencoded::parse(body.as_bytes())
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    }

    /// Where Figma sends the browser back after the authorize page `authorize`.
    fn redirect(authorize: &str, query: &[(&str, &str)]) -> String {
        let mut url = Url::parse(&param(authorize, "redirect_uri").unwrap()).unwrap();
        url.query_pairs_mut().extend_pairs(query);
        url.to_string()
    }

    /// Where Figma sends the browser back once the user approved.
    fn approved(authorize: &str) -> String {
        redirect(
            authorize,
            &[
                ("code", "the-code"),
                ("state", &param(authorize, "state").unwrap()),
            ],
        )
    }

    /// The browser's GET of `url`: the answer's status, 0 when nothing answered.
    async fn browse(url: String) -> u16 {
        let url = Url::parse(&url).unwrap();
        let Ok(mut stream) = TcpStream::connect(("127.0.0.1", url.port().unwrap())).await else {
            return 0;
        };
        let target = &url[url::Position::BeforePath..];
        let request =
            format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        if stream.write_all(request.as_bytes()).await.is_err() {
            return 0;
        }
        let mut answer = String::new();
        if stream.read_to_string(&mut answer).await.is_err() {
            return 0;
        }
        answer
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    /// The browser the user signs in with: for each authorize URL it opens, it requests the URLs
    /// `visits` builds from it (all at once when `together`, else one after the other) and
    /// reports each answer's status. Also returns the URLs it opened.
    fn browser(
        together: bool,
        visits: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
    ) -> (
        Opener,
        mpsc::UnboundedReceiver<u16>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let (statuses, received) = mpsc::unbounded_channel();
        let opened = Arc::new(Mutex::new(Vec::new()));
        let seen = opened.clone();
        let open: Opener = Arc::new(move |url: &str| {
            seen.lock().unwrap().push(url.to_string());
            let urls = visits(url);
            let statuses = statuses.clone();
            if together {
                for url in urls {
                    let statuses = statuses.clone();
                    tokio::spawn(async move { statuses.send(browse(url).await) });
                }
            } else {
                tokio::spawn(async move {
                    for url in urls {
                        let _ = statuses.send(browse(url).await);
                    }
                });
            }
            true
        });
        (open, received, opened)
    }

    /// The status of the browser's next answer.
    async fn next(statuses: &mut mpsc::UnboundedReceiver<u16>) -> u16 {
        tokio::time::timeout(Duration::from_secs(5), statuses.recv())
            .await
            .expect("the browser got no answer")
            .unwrap()
    }

    #[tokio::test]
    async fn signs_in_through_the_browser_keeps_the_tokens_private_and_sends_them_as_a_bearer_token()
     {
        let fake = Arc::new(Fake::new(&["access-1"], &["access-1"]));
        let temp = Temp::new();
        // The folder does not exist yet: the sign-in creates it.
        let file = temp.0.join("kit").join("auth.json");
        let (open, mut statuses, opened) = browser(false, |url| vec![approved(url)]);
        let opts = OAuthOptions {
            open,
            ..options(&file, &fake)
        };
        let port = opts.port;
        let auth = Arc::new(OAuth::new(opts));

        assert_eq!(
            auth.login(false).await,
            "Signed in to Figma as Ada (ada@example.com)."
        );
        assert_eq!(next(&mut statuses).await, 200);

        let calls = fake.calls();
        let exchange = calls.iter().find(|c| c.path == "/v1/oauth/token").unwrap();
        let basic = format!("Basic {}", STANDARD.encode("client:shh-secret"));
        assert_eq!(exchange.auth.as_deref(), Some(basic.as_str()));
        let verifier = form(&exchange.body, "code_verifier").unwrap();
        assert_eq!(verifier.len(), 43);
        assert_eq!(
            exchange.body,
            format!(
                "redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Fcallback&code=the-code&grant_type=authorization_code&code_verifier={verifier}"
            )
        );
        let authorize = opened.lock().unwrap()[0].clone();
        let state = param(&authorize, "state").unwrap();
        assert_eq!(state.len(), 22);
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
        assert_eq!(
            authorize,
            format!(
                "https://www.figma.com/oauth?client_id=client&redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Fcallback&scope=current_user%3Aread+file_content%3Aread+file_metadata%3Aread+file_comments%3Aread+file_comments%3Awrite&state={state}&response_type=code&code_challenge={challenge}&code_challenge_method=S256"
            )
        );

        let saved = read_json(&file);
        let keys: Vec<&str> = saved
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            ["clientId", "accessToken", "refreshToken", "refreshAt"]
        );
        assert_eq!(saved["clientId"], "client");
        assert_eq!(saved["accessToken"], "access-1");
        assert_eq!(saved["refreshToken"], "refresh-1");
        assert!(saved["refreshAt"].as_f64().unwrap() > now_ms() + 88.0 * DAY as f64);
        let names: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["auth.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(file.parent().unwrap()), 0o700);
        }
        let secrets = auth.secrets();
        assert_eq!(secrets, ["shh-secret", "access-1", "refresh-1"]);

        let http = api(&auth, &fake);
        assert_eq!(
            http.get("/v1/files/KEY").await.unwrap(),
            br#"{"name":"File"}"#
        );
        assert_eq!(
            fake.calls().last().unwrap().auth.as_deref(),
            Some("Bearer access-1")
        );
    }

    #[tokio::test]
    async fn ignores_a_callback_that_does_not_carry_the_state_it_sent() {
        let fake = Arc::new(Fake::new(&[], &["access-1"]));
        let temp = Temp::new();
        let (open, mut statuses, _) = browser(false, |url| {
            vec![redirect(url, &[("code", "stolen"), ("state", "forged")])]
        });
        let auth = Arc::new(OAuth::new(OAuthOptions {
            open,
            login_wait: Duration::from_millis(500),
            ..options(&temp.file(), &fake)
        }));

        let answer = spawn_login(&auth, false);
        assert_eq!(next(&mut statuses).await, 400);
        assert!(!fake.paths().iter().any(|p| p == "/v1/oauth/token"));
        assert!(
            answer
                .await
                .unwrap()
                .starts_with("Still waiting for the user to finish signing in")
        );
    }

    #[tokio::test]
    async fn exchanges_the_code_once_when_the_browser_sends_the_callback_twice() {
        let fake = Arc::new(Fake::new(&["access-1"], &["access-1"]));
        let temp = Temp::new();
        // A reload or a double submit while the first exchange is still running.
        let (open, mut statuses, _) = browser(true, |url| vec![approved(url), approved(url)]);
        let auth = Arc::new(OAuth::new(OAuthOptions {
            open,
            ..options(&temp.file(), &fake)
        }));

        assert_eq!(
            auth.login(false).await,
            "Signed in to Figma as Ada (ada@example.com)."
        );
        assert_eq!(
            fake.paths()
                .iter()
                .filter(|p| *p == "/v1/oauth/token")
                .count(),
            1
        );
        let mut answers = [next(&mut statuses).await, next(&mut statuses).await];
        answers.sort();
        assert_eq!(answers, [200, 409]);
    }

    #[tokio::test]
    async fn answers_with_the_link_when_no_browser_can_be_opened() {
        let fake = Arc::new(Fake::new(&[], &[]));
        let temp = Temp::new();
        let auth = OAuth::new(OAuthOptions {
            open: Arc::new(|_: &str| false),
            ..options(&temp.file(), &fake)
        });
        let answer = auth.login(false).await;
        assert!(answer.starts_with(
            "Could not open a browser. Ask the user to open this link and sign in, then call auth_login again:\nhttps://www.figma.com/oauth?client_id=client"
        ));
    }

    #[tokio::test]
    async fn tells_the_user_to_sign_in_before_any_request_when_there_is_no_sign_in() {
        let fake = Arc::new(Fake::new(&[], &[]));
        let temp = Temp::new();
        let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));
        let fail = api(&auth, &fake).get("/v1/files/KEY").await.unwrap_err();
        assert_eq!(fail.status, 401);
        assert_eq!(fail.message, NOT_SIGNED_IN);
        assert!(fail.message.contains("Call auth_login"));
        assert_eq!(fake.calls(), []);
    }

    #[tokio::test]
    async fn refreshes_a_token_about_to_expire_before_using_it() {
        let fake = Arc::new(Fake::new(&["access-2"], &["access-2"]));
        let temp = Temp::new();
        store(&temp.file(), "access-1", now_ms() - 1.0, "client");
        let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));

        api(&auth, &fake).get("/v1/files/KEY").await.unwrap();
        assert_eq!(fake.paths(), ["/v1/oauth/token", "/v1/files/KEY"]);
        let calls = fake.calls();
        let basic = format!("Basic {}", STANDARD.encode("client:shh-secret"));
        assert_eq!(calls[0].auth.as_deref(), Some(basic.as_str()));
        assert_eq!(
            calls[0].body,
            "grant_type=refresh_token&refresh_token=refresh-1"
        );
        assert_eq!(calls[1].auth.as_deref(), Some("Bearer access-2"));
        let saved = read_json(&temp.file());
        assert_eq!(saved["accessToken"], "access-2");
        assert_eq!(saved["refreshToken"], "refresh-1");
    }

    #[tokio::test]
    async fn picks_up_a_token_another_kit_process_refreshed_without_refreshing_again() {
        let fake = Arc::new(Fake::new(&["access-1"], &[]));
        let temp = Temp::new();
        store(
            &temp.file(),
            "access-1",
            now_ms() + 80.0 * DAY as f64,
            "client",
        );
        let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));
        let http = api(&auth, &fake);
        http.get("/v1/files/KEY").await.unwrap();

        // Figma keeps one access token per user and app: the other process's refresh killed access-1.
        store(
            &temp.file(),
            "access-2",
            now_ms() + 90.0 * DAY as f64,
            "client",
        );
        *fake.tokens.lock().unwrap() = vec!["access-2".to_string()];
        fake.clear();
        http.get("/v1/files/KEY").await.unwrap();
        let calls: Vec<String> = fake
            .calls()
            .into_iter()
            .map(|c| format!("{} {}", c.path, c.auth.unwrap_or_default()))
            .collect();
        assert_eq!(
            calls,
            [
                "/v1/files/KEY Bearer access-1",
                "/v1/files/KEY Bearer access-2"
            ]
        );
    }

    #[tokio::test]
    async fn uses_a_token_another_kit_process_refreshed_before_its_own_refresh() {
        let fake = Arc::new(Fake::new(&["access-1", "access-2"], &["access-3"]));
        let temp = Temp::new();
        let now = Arc::new(AtomicU64::new(0));
        store(&temp.file(), "access-1", 1000.0, "client");
        let auth = Arc::new(OAuth::new(OAuthOptions {
            now: manual(&now),
            ..options(&temp.file(), &fake)
        }));
        let http = api(&auth, &fake);
        http.get("/v1/files/KEY").await.unwrap();

        store(&temp.file(), "access-2", 90.0 * DAY as f64, "client");
        now.store(2000, Ordering::SeqCst);
        fake.clear();
        http.get("/v1/files/KEY").await.unwrap();
        let calls = fake.calls();
        assert_eq!(fake.paths(), ["/v1/files/KEY"]);
        assert_eq!(calls[0].auth.as_deref(), Some("Bearer access-2"));
    }

    #[tokio::test]
    async fn refreshes_once_for_requests_made_at_the_same_time() {
        let fake = Arc::new(Fake::new(
            &["access-2", "access-3"],
            &["access-2", "access-3"],
        ));
        let temp = Temp::new();
        store(&temp.file(), "access-1", now_ms() - 1.0, "client");
        let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));
        let http = api(&auth, &fake);

        let (a, b) = tokio::join!(http.get("/v1/files/KEY"), http.get("/v1/files/KEY"));
        a.unwrap();
        b.unwrap();
        assert_eq!(
            fake.paths()
                .iter()
                .filter(|p| *p == "/v1/oauth/token")
                .count(),
            1
        );
        assert!(
            fake.calls()
                .iter()
                .all(|c| c.path != "/v1/files/KEY" || c.auth.as_deref() == Some("Bearer access-2"))
        );
    }

    #[tokio::test]
    async fn does_not_refresh_a_valid_token_when_only_the_file_is_off_limits() {
        let fake = Arc::new(Fake {
            file_status: Some(403),
            ..Fake::new(&["access-1"], &[])
        });
        let temp = Temp::new();
        store(
            &temp.file(),
            "access-1",
            now_ms() + 80.0 * DAY as f64,
            "client",
        );
        let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));
        let fail = api(&auth, &fake).get("/v1/files/KEY").await.unwrap_err();
        assert_eq!(fail.status, 403);
        assert!(fail.message.contains("the Figma sign-in"));
        assert_eq!(fake.paths(), ["/v1/files/KEY", "/v1/me"]);
    }

    #[tokio::test]
    async fn asks_for_a_new_sign_in_when_figma_refuses_the_refresh_token_without_showing_it() {
        let fake = Arc::new(Fake {
            refresh_status: Some(400),
            ..Fake::new(&[], &[])
        });
        let temp = Temp::new();
        store(
            &temp.file(),
            "access-1",
            now_ms() + 80.0 * DAY as f64,
            "client",
        );
        let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));
        let http = api(&auth, &fake);

        let first = http.get("/v1/files/KEY").await.unwrap_err();
        assert_eq!(first.status, 401);
        assert_eq!(first.message, EXPIRED);
        assert!(!temp.file().exists());
        fake.clear();
        let next = http.get("/v1/files/KEY").await.unwrap_err();
        assert_eq!(next.message, EXPIRED);
        assert_eq!(fake.calls(), []);
        let shown = format!("{first:?} {next:?}");
        for secret in ["refresh-1", "access-1", "shh-secret"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[tokio::test]
    async fn falls_back_once_to_the_legacy_refresh_endpoint_when_the_token_endpoint_lacks_the_grant()
     {
        for refusal in [(404, "not found"), (400, "unsupported_grant_type")] {
            let fake = Arc::new(Fake {
                token_refresh_refusal: Some(refusal),
                ..Fake::new(&["access-2"], &["access-2"])
            });
            let temp = Temp::new();
            store(&temp.file(), "access-1", now_ms() - 1.0, "client");
            let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));

            api(&auth, &fake).get("/v1/files/KEY").await.unwrap();
            assert_eq!(
                fake.paths(),
                ["/v1/oauth/token", "/v1/oauth/refresh", "/v1/files/KEY"],
                "{refusal:?}"
            );
            assert_eq!(fake.calls()[1].body, "refresh_token=refresh-1");
            assert_eq!(read_json(&temp.file())["accessToken"], "access-2");
        }
    }

    #[tokio::test]
    async fn does_not_try_the_legacy_endpoint_for_other_refusals() {
        let fake = Arc::new(Fake {
            token_refresh_refusal: Some((400, "invalid_client")),
            ..Fake::new(&["access-1"], &[])
        });
        let temp = Temp::new();
        store(&temp.file(), "access-1", now_ms() - 1.0, "client");
        let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));

        api(&auth, &fake).get("/v1/files/KEY").await.unwrap();
        assert_eq!(fake.paths(), ["/v1/oauth/token", "/v1/files/KEY"]);
    }

    #[test]
    fn recognises_a_token_endpoint_without_the_refresh_grant() {
        assert!(refresh_grant_unsupported(404, "404 Not Found"));
        assert!(refresh_grant_unsupported(
            400,
            r#"400 {"error":"unsupported_grant_type"}"#
        ));
        assert!(!refresh_grant_unsupported(400, "400 invalid_grant"));
        assert!(!refresh_grant_unsupported(500, "500"));
    }

    #[test]
    fn tells_a_dead_refresh_token_from_a_refusal_of_the_apps_own_credentials() {
        assert!(refresh_token_is_dead(400, "400 Invalid refresh token"));
        assert!(refresh_token_is_dead(401, "401 {\"error\":true}"));
        assert!(!refresh_token_is_dead(400, "400 invalid_client"));
        assert!(!refresh_token_is_dead(401, "401 Wrong client secret"));
        assert!(!refresh_token_is_dead(403, "403 Forbidden"));
        assert!(!refresh_token_is_dead(429, "429"));
        assert!(!refresh_token_is_dead(0, "no connection"));
    }

    #[tokio::test]
    async fn keeps_the_sign_in_when_figma_rate_limits_or_fails_the_refresh() {
        let port = port();
        for status in [429, 408, 500, 403] {
            let fake = Arc::new(Fake {
                refresh_status: Some(status),
                ..Fake::new(&["access-1"], &[])
            });
            let temp = Temp::new();
            store(&temp.file(), "access-1", now_ms() - 1.0, "client");
            let mut opts = options(&temp.file(), &fake);
            opts.port = port;
            let auth = Arc::new(OAuth::new(opts));

            // The token is still valid for a day: use it and try the refresh again later.
            api(&auth, &fake).get("/v1/files/KEY").await.unwrap();
            let saved = read_json(&temp.file());
            assert_eq!(saved["accessToken"], "access-1", "{status}");
            assert_eq!(saved["refreshToken"], "refresh-1", "{status}");
        }
    }

    #[tokio::test]
    async fn renews_a_short_lived_token_halfway_through_its_life_not_on_every_request() {
        let fake = Arc::new(Fake {
            lifetime: Some(3600),
            ..Fake::new(&["access-1", "access-2"], &["access-1", "access-2"])
        });
        let temp = Temp::new();
        let now = Arc::new(AtomicU64::new(1_000_000));
        store(&temp.file(), "access-0", 0.0, "client");
        let auth = Arc::new(OAuth::new(OAuthOptions {
            now: manual(&now),
            ..options(&temp.file(), &fake)
        }));
        let http = api(&auth, &fake);
        let paths = async || {
            fake.clear();
            http.get("/v1/files/KEY").await.unwrap();
            fake.paths()
        };

        assert_eq!(paths().await, ["/v1/oauth/token", "/v1/files/KEY"]);
        now.fetch_add(1_800_000 - 1, Ordering::SeqCst);
        assert_eq!(paths().await, ["/v1/files/KEY"]);
        now.fetch_add(1, Ordering::SeqCst);
        assert_eq!(paths().await, ["/v1/oauth/token", "/v1/files/KEY"]);
    }

    #[tokio::test]
    async fn renews_a_long_lived_token_a_day_before_it_expires_and_keeps_the_rest_of_the_file() {
        // Without `expires_in`, Figma's documented 90 days.
        let fake = Arc::new(Fake {
            lifetime: None,
            ..Fake::new(&["access-1"], &["access-1"])
        });
        let temp = Temp::new();
        let now = Arc::new(AtomicU64::new(1_000_000));
        let stored = r#"{"clientId":"client","device":"laptop","accessToken":"access-0","refreshToken":"refresh-1","refreshAt":0}"#;
        std::fs::write(temp.file(), stored).unwrap();
        let auth = Arc::new(OAuth::new(OAuthOptions {
            now: manual(&now),
            ..options(&temp.file(), &fake)
        }));

        api(&auth, &fake).get("/v1/files/KEY").await.unwrap();
        let saved = std::fs::read_to_string(temp.file()).unwrap();
        assert_eq!(
            saved,
            format!(
                r#"{{"clientId":"client","device":"laptop","accessToken":"access-1","refreshToken":"refresh-1","refreshAt":{}}}"#,
                1_000_000 + 89 * DAY
            )
        );
    }

    #[tokio::test]
    async fn ignores_a_sign_in_made_with_another_oauth_app() {
        let fake = Arc::new(Fake::new(&["access-1"], &[]));
        let temp = Temp::new();
        store(
            &temp.file(),
            "access-1",
            now_ms() + 80.0 * DAY as f64,
            "other-app",
        );
        let auth = Arc::new(OAuth::new(options(&temp.file(), &fake)));
        let fail = api(&auth, &fake).get("/v1/files/KEY").await.unwrap_err();
        assert_eq!(fail.message, NOT_SIGNED_IN);
    }

    #[tokio::test]
    async fn reports_the_account_already_signed_in_and_signs_in_again_only_when_forced() {
        let fake = Arc::new(Fake::new(&["access-1"], &[]));
        let temp = Temp::new();
        store(
            &temp.file(),
            "access-1",
            now_ms() + 80.0 * DAY as f64,
            "client",
        );
        let opened = Arc::new(AtomicUsize::new(0));
        let count = opened.clone();
        let auth = OAuth::new(OAuthOptions {
            open: Arc::new(move |_: &str| {
                count.fetch_add(1, Ordering::SeqCst);
                false
            }),
            ..options(&temp.file(), &fake)
        });

        assert_eq!(
            auth.login(false).await,
            "Already signed in to Figma as Ada (ada@example.com). Use force to sign in with another account."
        );
        assert_eq!(opened.load(Ordering::SeqCst), 0);
        assert!(
            auth.login(true)
                .await
                .starts_with("Could not open a browser.")
        );
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn picks_up_the_pending_sign_in_on_a_later_call() {
        let fake = Arc::new(Fake::new(&["access-1"], &["access-1"]));
        let temp = Temp::new();
        let opened = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = opened.clone();
        let auth = OAuth::new(OAuthOptions {
            open: Arc::new(move |url: &str| {
                seen.lock().unwrap().push(url.to_string());
                true
            }),
            login_wait: Duration::from_secs(1),
            ..options(&temp.file(), &fake)
        });

        let first = auth.login(false).await;
        let url = opened.lock().unwrap()[0].clone();
        assert_eq!(
            first,
            format!(
                "Still waiting for the user to finish signing in to Figma in the browser. If no page opened, ask them to open this link, then call auth_login again:\n{url}"
            )
        );
        // The user finishes in the browser while the next call waits.
        let status = tokio::spawn(browse(approved(&url)));
        assert_eq!(
            auth.login(false).await,
            "Signed in to Figma as Ada (ada@example.com)."
        );
        assert_eq!(status.await.unwrap(), 200);
        assert_eq!(opened.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn answers_only_the_callback_and_reports_a_sign_in_the_user_declined() {
        let fake = Arc::new(Fake::new(&[], &[]));
        let temp = Temp::new();
        let (open, mut statuses, _) = browser(false, |url| {
            let state = param(url, "state").unwrap();
            let favicon = param(url, "redirect_uri")
                .unwrap()
                .replace("/callback", "/favicon.ico");
            vec![
                favicon,
                redirect(url, &[("error", "access_denied"), ("state", &state)]),
            ]
        });
        let auth = OAuth::new(OAuthOptions {
            open,
            ..options(&temp.file(), &fake)
        });

        assert_eq!(
            auth.login(false).await,
            "Figma did not sign in: access_denied. Call auth_login to try again."
        );
        assert_eq!(next(&mut statuses).await, 404);
        assert_eq!(next(&mut statuses).await, 400);
        assert!(!fake.paths().iter().any(|p| p == "/v1/oauth/token"));
    }

    #[tokio::test]
    async fn reports_a_failed_code_exchange_without_showing_the_client_secret() {
        let fake = Arc::new(Fake {
            token_status: Some(400),
            ..Fake::new(&[], &[])
        });
        let temp = Temp::new();
        let (open, mut statuses, _) = browser(false, |url| vec![approved(url)]);
        let auth = OAuth::new(OAuthOptions {
            open,
            ..options(&temp.file(), &fake)
        });

        assert_eq!(
            auth.login(false).await,
            r#"Signing in to Figma failed: 400 {"error":"client *** is not allowed"}"#
        );
        assert_eq!(next(&mut statuses).await, 502);
        assert!(!temp.file().exists());
    }

    #[tokio::test]
    async fn says_so_when_another_sign_in_holds_the_callback_port() {
        let fake = Arc::new(Fake::new(&[], &[]));
        let temp = Temp::new();
        let opts = options(&temp.file(), &fake);
        let port = opts.port;
        let _busy = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let auth = OAuth::new(opts);
        assert_eq!(
            auth.login(false).await,
            format!(
                "Port {port} is busy, probably with a sign-in started by another kit session. Ask the user to finish that one in the browser (or wait 10 minutes), then call auth_login again."
            )
        );
    }

    #[test]
    fn explains_any_other_failure_to_open_the_callback_port() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "Permission denied");
        assert_eq!(
            bind_error(7390, &error),
            "Could not wait for the sign-in on port 7390: Permission denied"
        );
    }

    #[tokio::test]
    async fn gives_up_a_sign_in_nobody_finished_and_frees_its_port() {
        let fake = Arc::new(Fake::new(&[], &[]));
        let temp = Temp::new();
        let opts = options(&temp.file(), &fake);
        let port = opts.port;
        let auth = OAuth::new(opts);

        let pending = auth.inner.start(Duration::from_millis(50)).await.unwrap();
        let mut done = pending.done.clone();
        let answer = tokio::time::timeout(Duration::from_secs(5), done.wait_for(Option::is_some))
            .await
            .unwrap()
            .unwrap()
            .clone();
        assert_eq!(
            answer.as_deref(),
            Some("The Figma sign-in timed out. Call auth_login to try again.")
        );
        assert!(auth.inner.state().pending.is_none());
        let mut freed = false;
        for _ in 0..100 {
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                freed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(freed, "port {port} is still taken");
    }
}
