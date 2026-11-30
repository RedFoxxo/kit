//! The one place kit talks to Figma: the credential header, one retry after a
//! refresh, redaction of every secret, and a `Res` for every outcome.

use std::pin::Pin;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::figma::auth::Auth;
use crate::format::js;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A failed request. HTTP failures are values, never panics.
#[derive(Debug, Clone, PartialEq)]
pub struct Fail {
    /// HTTP status, or 0 when no answer was received or it could not be read.
    pub status: u16,
    pub message: String,
    /// Seconds from Figma's `Retry-After`, when it sent one.
    pub retry_after: Option<f64>,
}

pub fn fail(status: u16, message: impl Into<String>) -> Fail {
    Fail {
        status,
        message: message.into(),
        retry_after: None,
    }
}

pub type Res<T> = Result<T, Fail>;

/// A downloaded file (a render, an image for the plugin).
#[derive(Debug, Clone, PartialEq)]
pub struct Download {
    pub data: Vec<u8>,
    pub content_type: String,
}

/// Default and largest download: a render or an image.
pub const MAX_DOWNLOAD: usize = 32 * 1024 * 1024;

/// Kit's requests to Figma as the tools make them. Tests replace it with routes.
pub trait Http: Send + Sync {
    /// GET a Figma API path (e.g. `/v1/files/KEY/meta`): the answer's body.
    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Res<Vec<u8>>>;
    /// POST JSON to a Figma API path: the answer's body.
    fn post<'a>(&'a self, path: &'a str, body: &'a Value) -> BoxFuture<'a, Res<Vec<u8>>>;
    /// GET an absolute URL as bytes. Sends no credential. Fails past `max` bytes
    /// without holding the rest.
    fn bytes<'a>(&'a self, url: &'a str, max: usize) -> BoxFuture<'a, Res<Download>>;
}

/// Parses an answer's body; a body that is not the expected JSON fails with status 0.
pub fn parse<T: DeserializeOwned>(body: &[u8]) -> Res<T> {
    serde_json::from_slice(body).map_err(|e| fail(0, e.to_string()))
}

/// GET and parse.
pub async fn get_json<T: DeserializeOwned>(http: &dyn Http, path: &str) -> Res<T> {
    parse(&http.get(path).await?)
}

// ---- The network, below the `Http` layer: what `fetch` is to the TypeScript build. ----

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl Request {
    pub fn get(url: impl Into<String>) -> Self {
        Request {
            method: "GET",
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }

    /// The header's value, by case-insensitive name.
    #[cfg(test)]
    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// An answer's body, read chunk by chunk so a download can stop early.
pub trait Body: Send {
    /// The next chunk, `None` at the end.
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>>;
}

pub struct Response {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Body>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The whole body.
    pub async fn bytes(mut self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        while let Some(chunk) = self.body.next().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// The whole body as text (invalid UTF-8 replaced).
    pub async fn text(self) -> Result<String, String> {
        Ok(String::from_utf8_lossy(&self.bytes().await?).into_owned())
    }
}

/// Sends requests: the network in the program, a fake Figma in tests.
pub trait Transport: Send + Sync {
    /// The answer, or why none came (no connection, TLS, …).
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>>;
}

/// (test) A body already in memory.
#[cfg(test)]
pub struct Full(Option<Vec<u8>>);

#[cfg(test)]
impl Full {
    pub fn body(bytes: impl Into<Vec<u8>>) -> Box<dyn Body> {
        Box::new(Full(Some(bytes.into())))
    }
}

#[cfg(test)]
impl Body for Full {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
        let chunk = self.0.take().filter(|c| !c.is_empty());
        Box::pin(async move { Ok(chunk) })
    }
}

/// The real network.
pub struct Network {
    client: reqwest::Client,
}

impl Network {
    pub fn new() -> Self {
        Network {
            client: reqwest::Client::new(),
        }
    }
}

struct Stream(reqwest::Response);

impl Body for Stream {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move {
            self.0
                .chunk()
                .await
                .map(|c| c.map(|b| b.to_vec()))
                .map_err(|e| error_chain(&e))
        })
    }
}

/// An error with its causes: reqwest's own message alone is "error sending request".
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        source = cause.source();
    }
    out
}

impl Transport for Network {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
        Box::pin(async move {
            let method = reqwest::Method::from_bytes(request.method.as_bytes())
                .map_err(|e| e.to_string())?;
            let mut builder = self.client.request(method, &request.url);
            for (name, value) in &request.headers {
                builder = builder.header(name, value);
            }
            if let Some(body) = request.body {
                builder = builder.body(body);
            }
            let response = builder.send().await.map_err(|e| error_chain(&e))?;
            let status = response.status();
            Ok(Response {
                status: status.as_u16(),
                status_text: status.canonical_reason().unwrap_or("").to_string(),
                headers: response
                    .headers()
                    .iter()
                    .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
                    .collect(),
                body: Box::new(Stream(response)),
            })
        })
    }
}

// ---- Figma's API over a transport, with a credential. ----

pub struct Api {
    auth: Arc<dyn Auth>,
    base: String,
    net: Arc<dyn Transport>,
}

impl Api {
    pub fn new(auth: Arc<dyn Auth>, base: impl Into<String>, net: Arc<dyn Transport>) -> Self {
        Api {
            auth,
            base: base.into(),
            net,
        }
    }

    fn redact(&self, text: &str) -> String {
        redact(text, &self.auth.secrets())
    }

    /// Figma's refusal as a `Fail`: its `err` or `message`, else the start of the body.
    async fn failure(&self, response: Response) -> Fail {
        let status = response.status;
        let status_text = response.status_text.clone();
        let retry = response
            .header("retry-after")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|r| r.is_finite() && *r > 0.0);
        let body = self.redact(&response.text().await.unwrap_or_default());
        let mut message = js::slice_units(&body, 300).to_string();
        if message.is_empty() {
            message = status_text;
        }
        if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(&body) {
            let picked = [parsed.get("err"), parsed.get("message")]
                .into_iter()
                .flatten()
                .find(|v| !v.is_null());
            if let Some(v) = picked {
                message = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
            }
        }
        Fail {
            status,
            message: hint(status, &message, self.auth.label()),
            retry_after: retry,
        }
    }

    /// Sends an authenticated request; when Figma refuses the credential and a newer
    /// one is ready, sends it once more.
    async fn call(&self, method: &'static str, path: &str, body: Option<Vec<u8>>) -> Res<Vec<u8>> {
        let mut attempt = 0;
        loop {
            let (name, value) = self.auth.header().await.map_err(|m| fail(401, m))?;
            let mut request = Request {
                method,
                url: format!("{}{path}", self.base),
                headers: vec![
                    (name, value.clone()),
                    (
                        "User-Agent".into(),
                        format!("kit/{}", env!("CARGO_PKG_VERSION")),
                    ),
                ],
                body: body.clone(),
            };
            if body.is_some() {
                request
                    .headers
                    .push(("Content-Type".into(), "application/json".into()));
            }
            let response = match self.net.send(request).await {
                Ok(r) => r,
                Err(e) => return Err(fail(0, self.redact(&e))),
            };
            if (response.status == 401 || response.status == 403) && attempt == 0 {
                attempt += 1;
                if self.auth.rejected(&value).await {
                    continue;
                }
                // The credential could not be renewed: say what to do instead of Figma's bare refusal.
                if let Err(message) = self.auth.header().await {
                    return Err(fail(401, message));
                }
            }
            if !response.ok() {
                return Err(self.failure(response).await);
            }
            return response.bytes().await.map_err(|e| fail(0, self.redact(&e)));
        }
    }
}

impl Http for Api {
    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Res<Vec<u8>>> {
        Box::pin(self.call("GET", path, None))
    }

    fn post<'a>(&'a self, path: &'a str, body: &'a Value) -> BoxFuture<'a, Res<Vec<u8>>> {
        Box::pin(self.call("POST", path, Some(body.to_string().into_bytes())))
    }

    fn bytes<'a>(&'a self, url: &'a str, max: usize) -> BoxFuture<'a, Res<Download>> {
        Box::pin(async move {
            let too_big = || {
                fail(
                    0,
                    format!("larger than {} MB", js::round(max as f64 / 1024.0 / 1024.0)),
                )
            };
            let mut response = self
                .net
                .send(Request::get(url))
                .await
                .map_err(|e| fail(0, e))?;
            if !response.ok() {
                // Any URL can be asked for: its body and a hint about the Figma credential have no place in the answer.
                let message = format!("{} {}", response.status, response.status_text);
                return Err(fail(response.status, message.trim()));
            }
            let declared = response
                .header("content-length")
                .and_then(|v| v.trim().parse::<f64>().ok());
            if declared.is_some_and(|n| n > max as f64) {
                return Err(too_big());
            }
            let content_type = response
                .header("content-type")
                .unwrap_or("application/octet-stream")
                .to_string();
            let mut data = Vec::new();
            while let Some(chunk) = response.body.next().await.map_err(|e| fail(0, e))? {
                if data.len() + chunk.len() > max {
                    return Err(too_big());
                }
                data.extend_from_slice(&chunk);
            }
            Ok(Download { data, content_type })
        })
    }
}

/// `text` with every secret replaced by `***`.
pub fn redact(text: &str, secrets: &[String]) -> String {
    secrets
        .iter()
        .filter(|s| !s.is_empty())
        .fold(text.to_string(), |out, secret| {
            out.replace(secret.as_str(), "***")
        })
}

fn hint(status: u16, message: &str, credential: &str) -> String {
    match status {
        403 => format!(
            "{message} (check that {credential} is valid, has the needed scopes and can open this file)"
        ),
        404 => {
            format!("{message} (wrong file key or node id, or {credential} cannot see the file)")
        }
        429 => format!("{message} (Figma rate limit; wait before retrying)"),
        _ => message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::figma::auth::TokenAuth;

    /// A body that never ends, counting the chunks read from it.
    struct Endless(Arc<AtomicUsize>);

    impl Body for Endless {
        fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Some(vec![0; 64 * 1024])) })
        }
    }

    /// Answers every request with the response `make` builds.
    struct Fixed(Box<dyn Fn() -> Response + Send + Sync>);

    impl Transport for Fixed {
        fn send(&self, _request: Request) -> BoxFuture<'_, Result<Response, String>> {
            let response = (self.0)();
            Box::pin(async move { Ok(response) })
        }
    }

    fn api(make: impl Fn() -> Response + Send + Sync + 'static) -> Api {
        Api::new(
            Arc::new(TokenAuth("figd_secret".into())),
            "https://api.test",
            Arc::new(Fixed(Box::new(make))),
        )
    }

    fn response(
        status: u16,
        status_text: &str,
        headers: &[(&str, &str)],
        body: Box<dyn Body>,
    ) -> Response {
        Response {
            status,
            status_text: status_text.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body,
        }
    }

    const MB: usize = 1024 * 1024;

    #[tokio::test]
    async fn stops_a_download_larger_than_the_limit_instead_of_holding_it_in_memory() {
        let pulled = Arc::new(AtomicUsize::new(0));
        let counter = pulled.clone();
        let http = api(move || response(200, "OK", &[], Box::new(Endless(counter.clone()))));
        let failed = http
            .bytes("https://img.test/big.png", MB)
            .await
            .unwrap_err();
        assert_eq!(failed.message, "larger than 1 MB");
        assert!(pulled.load(Ordering::SeqCst) < 40);
    }

    #[tokio::test]
    async fn refuses_a_download_whose_declared_size_is_over_the_limit_before_reading_it() {
        let length = (5 * MB).to_string();
        let http =
            api(move || response(200, "OK", &[("content-length", &length)], Full::body("x")));
        assert_eq!(
            http.bytes("https://img.test/big.png", MB)
                .await
                .unwrap_err()
                .message,
            "larger than 1 MB"
        );
    }

    #[tokio::test]
    async fn reports_a_failed_download_without_the_body_or_a_hint_about_the_credential() {
        let http = api(|| response(403, "Forbidden", &[], Full::body("internal secret page")));
        assert_eq!(
            http.bytes("http://10.0.0.1/admin", MAX_DOWNLOAD).await,
            Err(fail(403, "403 Forbidden"))
        );
    }

    #[tokio::test]
    async fn explains_figmas_refusals_and_hides_the_token() {
        let http = api(|| {
            response(
                429,
                "",
                &[("Retry-After", "30")],
                Full::body(r#"{"status":429,"err":"Rate limit for figd_secret"}"#),
            )
        });
        let failed = http.get("/v1/files/K").await.unwrap_err();
        assert_eq!(
            failed.message,
            "Rate limit for *** (Figma rate limit; wait before retrying)"
        );
        assert_eq!(failed.retry_after, Some(30.0));

        let http = api(|| response(404, "Not Found", &[], Full::body("")));
        assert_eq!(
            http.get("/v1/files/K").await.unwrap_err().message,
            "Not Found (wrong file key or node id, or FIGMA_TOKEN cannot see the file)"
        );
    }
}
