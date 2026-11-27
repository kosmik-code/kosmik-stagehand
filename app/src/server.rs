//! Local HTTP server for the control page. Loopback only; every request needs a local Host header and
//! every change a same-origin Origin header, so other websites can neither read nor drive it.

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const MAX_JSON: usize = 256 * 1024;

/// The control page: built into the program, or read from a folder while developing.
pub enum PublicFiles {
    Embedded(&'static include_dir::Dir<'static>),
    Disk(PathBuf),
}

impl PublicFiles {
    fn get(&self, name: &str) -> Option<Cow<'static, [u8]>> {
        match self {
            PublicFiles::Embedded(dir) => dir.get_file(name).map(|f| Cow::Borrowed(f.contents())),
            PublicFiles::Disk(root) => {
                let path = root.join(name);
                path.is_file().then(|| std::fs::read(path).ok().map(Cow::Owned)).flatten()
            }
        }
    }
}

/// index.html, app.js... : one level, lowercase, known types only.
fn is_page_file(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else { return false };
    !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') && ["html", "js", "css", "svg"].contains(&ext)
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, e)| e) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        _ => "image/svg+xml",
    }
}

pub struct HttpError {
    status: u16,
    body: Value,
}

impl HttpError {
    pub fn new(status: u16, msg: &str) -> Self {
        HttpError { status, body: json!({ "error": msg }) }
    }
    pub fn with(status: u16, msg: &str, extra: Value) -> Self {
        let mut body = json!({ "error": msg });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        HttpError { status, body }
    }
}

type Res = Result<Response, HttpError>;

fn reply(status: u16, content_type: Option<&str>, body: impl Into<Body>) -> Response {
    let mut res = Response::new(body.into());
    *res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let h = res.headers_mut();
    h.insert("X-Content-Type-Options", HeaderValue::from_static("nosniff"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(ct) = content_type {
        if let Ok(v) = HeaderValue::from_str(ct) {
            h.insert(header::CONTENT_TYPE, v);
        }
        if ct.starts_with("text/html") {
            h.insert("Content-Security-Policy", HeaderValue::from_static("frame-ancestors 'self'"));
        }
    }
    res
}

fn json_reply(status: u16, body: &Value) -> Response {
    reply(status, Some("application/json; charset=utf-8"), body.to_string())
}

fn header_str(h: &HeaderMap, name: header::HeaderName) -> Option<String> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::to_lowercase)
}

/// Reads up to `limit` bytes. A bigger body is still read to the end (and dropped, up to a cap)
/// so the browser gets the 413 answer instead of a reset connection.
async fn read_body(req: Request, limit: usize) -> Result<Bytes, HttpError> {
    use futures_util::StreamExt;
    const DRAIN_CAP: usize = 16 * 1024 * 1024;
    let mut stream = req.into_body().into_data_stream();
    let mut buf = Vec::new();
    let mut total = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| HttpError::new(400, "invalid JSON"))?;
        total += chunk.len();
        if total <= limit {
            buf.extend_from_slice(&chunk);
        } else if total > DRAIN_CAP {
            break;
        }
    }
    if total > limit {
        return Err(HttpError::new(413, "payload too large"));
    }
    Ok(Bytes::from(buf))
}

async fn read_json(req: Request) -> Result<Value, HttpError> {
    if !header_str(req.headers(), header::CONTENT_TYPE).is_some_and(|ct| ct.starts_with("application/json")) {
        return Err(HttpError::new(415, "JSON body required"));
    }
    let body = read_body(req, MAX_JSON).await?;
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&body).map_err(|_| HttpError::new(400, "invalid JSON"))
}

pub type Installer = Arc<dyn Fn() + Send + Sync>;

struct AppState {
    public: PublicFiles,
    update: Mutex<Value>,
    installer: Mutex<Option<Installer>>,
    hosts: HashSet<String>,
    origins: HashSet<String>,
    hotkeys: Arc<crate::hotkeys::Hotkeys>,
}

impl AppState {
    /// Everything the page shows, in one answer.
    fn state(&self) -> Value {
        json!({
            "version": crate::VERSION,
            "update": self.update.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "hotkeys": self.hotkeys.view(),
        })
    }

    fn ok(&self, status: u16) -> Res {
        Ok(json_reply(status, &self.state()))
    }

    async fn api(&self, method: &Method, path: &str, _req: Request) -> Res {
        match (method.as_str(), path) {
            ("GET", "/api/state") => self.ok(200),
            _ => Err(HttpError::new(404, "not found")),
        }
    }
}

async fn route(st: &AppState, req: Request) -> Res {
    let host = header_str(req.headers(), header::HOST).unwrap_or_default();
    if !st.hosts.contains(&host) {
        return Err(HttpError::new(403, "forbidden host"));
    }
    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        let origin = header_str(req.headers(), header::ORIGIN).unwrap_or_default();
        if !st.origins.contains(&origin) {
            return Err(HttpError::new(403, "forbidden origin"));
        }
    }
    let path = req.uri().path().to_string();
    match (method.as_str(), path.as_str()) {
        ("POST", "/api/update/install") => {
            let installer = st.installer.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let Some(install) = installer else { return Err(HttpError::new(409, "no update to install")) };
            install();
            return st.ok(202);
        }
        ("PUT", "/api/hotkeys") => {
            let body = read_json(req).await?;
            let (id, key) = (body["id"].as_str().unwrap_or(""), body["key"].as_str().unwrap_or(""));
            return match st.hotkeys.set(id, key) {
                Ok(_) => st.ok(200),
                Err(code) => Err(HttpError::new(400, code)),
            };
        }
        ("POST", "/api/hotkeys/pause") => {
            let body = read_json(req).await?;
            st.hotkeys.pause(body["paused"].as_bool().unwrap_or(false));
            return st.ok(200);
        }
        _ => {}
    }
    if path.starts_with("/api/") {
        return st.api(&method, &path, req).await;
    }
    if method != Method::GET && method != Method::HEAD {
        return Err(HttpError::new(405, "method not allowed"));
    }
    let name = if path == "/" { "index.html" } else { path.trim_start_matches('/') };
    if !is_page_file(name) {
        return Err(HttpError::new(404, "not found"));
    }
    match st.public.get(name) {
        Some(bytes) => Ok(reply(200, Some(content_type(name)), Body::from(bytes))),
        None => Err(HttpError::new(404, "not found")),
    }
}

async fn handle(State(st): State<Arc<AppState>>, req: Request) -> Response {
    match route(&st, req).await {
        Ok(r) => r,
        Err(e) => json_reply(e.status, &e.body),
    }
}

pub struct ServerOptions {
    pub public: PublicFiles,
    pub hotkeys: Arc<crate::hotkeys::Hotkeys>,
}

pub struct ServerHandle {
    pub url: String,
    pub port: u16,
    state: Arc<AppState>,
    task: tokio::task::JoinHandle<()>,
}

impl ServerHandle {
    /// Update status for the page ({state, via, latest...}).
    pub fn set_update(&self, v: Value) {
        *self.state.update.lock().unwrap_or_else(|e| e.into_inner()) = v;
    }
    /// What the page's "Install now" button runs.
    pub fn set_installer(&self, f: Installer) {
        *self.state.installer.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }
    pub fn close(&self) {
        self.task.abort();
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.close();
    }
}

/// Serves on an already bound loopback listener (binding first lets the caller report a busy port).
pub async fn start_server(listener: TcpListener, opts: ServerOptions) -> std::io::Result<ServerHandle> {
    let port = listener.local_addr()?.port();
    let hosts: HashSet<String> = [format!("127.0.0.1:{port}"), format!("localhost:{port}")].into();
    let origins = hosts.iter().map(|h| format!("http://{h}")).collect();
    let state = Arc::new(AppState { public: opts.public, update: Mutex::new(Value::Null), installer: Mutex::new(None), hosts, origins, hotkeys: opts.hotkeys });
    let app = axum::Router::new().fallback(handle).with_state(state.clone());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(ServerHandle { url: format!("http://127.0.0.1:{port}"), port, state, task })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use reqwest::Method as M;

    pub struct Ctx {
        pub url: String,
        pub port: u16,
        pub srv: ServerHandle,
        http: reqwest::Client,
        pub dir: tempfile::TempDir,
    }

    impl Ctx {
        pub fn call(&self, method: M, p: &str, body: Option<Value>) -> reqwest::RequestBuilder {
            let mut r = self.http.request(method, format!("{}{p}", self.url)).header("Origin", &self.url);
            if let Some(b) = body {
                r = r.header("Content-Type", "application/json").body(b.to_string());
            }
            r
        }
        pub async fn json(&self, method: M, p: &str, body: Option<Value>) -> (u16, Value) {
            let r = self.call(method, p, body).send().await.unwrap();
            let s = r.status().as_u16();
            (s, r.json().await.unwrap_or(Value::Null))
        }
    }

    pub async fn serve() -> Ctx {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hotkeys = crate::hotkeys::Hotkeys::load(dir.path(), &crate::HOTKEYS);
        let srv = start_server(listener, ServerOptions { public: PublicFiles::Embedded(&crate::PUBLIC), hotkeys }).await.unwrap();
        Ctx { url: srv.url.clone(), port: srv.port, srv, http: reqwest::Client::new(), dir }
    }

    pub async fn raw_status(port: u16, host: &str, path: &str) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out.split(' ').nth(1).unwrap().parse().unwrap()
    }

    #[tokio::test]
    async fn serves_the_page_and_the_state() {
        let c = serve().await;
        let page = c.call(M::GET, "/", None).send().await.unwrap();
        assert_eq!(page.status(), 200);
        assert!(page.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
        assert!(page.text().await.unwrap().contains("Stagehand"));
        let (status, s) = c.json(M::GET, "/api/state", None).await;
        assert_eq!(status, 200);
        assert_eq!(s["version"], crate::VERSION);
        assert_eq!(s["update"], Value::Null);
        c.srv.set_update(json!({ "state": "current", "via": "app" }));
        assert_eq!(c.json(M::GET, "/api/state", None).await.1["update"]["state"], "current");
    }

    #[tokio::test]
    async fn refuses_other_hosts_origins_and_unknown_files() {
        let c = serve().await;
        assert_eq!(raw_status(c.port, "evil.example", "/api/state").await, 403);
        assert_eq!(raw_status(c.port, &format!("127.0.0.1:{}", c.port), "/api/state").await, 200);
        let r = c.http.post(format!("{}/api/update/install", c.url)).header("Origin", "http://evil.example").send().await.unwrap();
        assert_eq!(r.status(), 403);
        assert_eq!(c.call(M::GET, "/../Cargo.toml", None).send().await.unwrap().status(), 404);
        assert_eq!(c.call(M::GET, "/api/nothing", None).send().await.unwrap().status(), 404);
        assert_eq!(c.json(M::POST, "/api/update/install", None).await.0, 409);
    }
}
