//! Local HTTP server for the control page. Loopback only; every request needs a local Host header and
//! every change a same-origin Origin header, so other websites can neither read nor drive it.

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use crate::config::{App, ChangeError};
use crate::engine::{Engine, StartError};
use serde::Serialize;
use serde::de::DeserializeOwned;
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
    config: Arc<crate::config::Config>,
    engine: Arc<Engine>,
    /// The last pre-flight result ({ran_at_ms, items}); null until the first run.
    preflight: Mutex<Value>,
}

impl AppState {
    /// Everything the page shows, in one answer.
    fn state(&self) -> Value {
        json!({
            "version": crate::VERSION,
            "update": self.update.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "hotkeys": self.hotkeys.view(),
            "config": self.config.view(),
            "obs": self.engine.obs_view(),
            "engine": self.engine.view(),
            "close_prompt": self.engine.prompt_view(),
            "preflight": self.preflight.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        })
    }

    /// Answers a start with the full state, or why it was refused.
    fn started(&self, r: Result<(), StartError>) -> Res {
        r.map_err(HttpError::from)?;
        self.ok(200)
    }

    fn ok(&self, status: u16) -> Res {
        Ok(json_reply(status, &self.state()))
    }

    /// Answers a config change with the full state, or why it was refused.
    fn changed<T>(&self, r: Result<T, ChangeError>) -> Res {
        r.map_err(HttpError::from)?;
        self.ok(200)
    }

    async fn api(&self, method: &Method, path: &str, req: Request) -> Res {
        let segs: Vec<&str> = path.trim_start_matches("/api/").split('/').collect();
        let cfg = &self.config;
        match (method.as_str(), segs.as_slice()) {
            ("GET", ["state"]) => self.ok(200),
            ("GET", ["presets"]) => Ok(json_reply(200, &crate::presets::view_all())),
            ("POST", ["apps"]) => {
                let body = read_json(req).await?;
                let app = match body.get("preset") {
                    Some(key) => {
                        let p = key.as_str().and_then(crate::presets::find).ok_or_else(|| HttpError::new(404, "not found"))?;
                        p.to_app(p.found_path())
                    }
                    None => serde_json::from_value::<App>(body).map_err(|_| invalid("app: invalid_type".into()))?,
                };
                self.changed(cfg.update(|c| Ok(c.add_app(app))))
            }
            ("PUT", ["apps", id]) => {
                let body = read_json(req).await?;
                self.changed(cfg.update(|c| {
                    let next: App = merged(c.app(id)?, &body, &format!("app:{id}"))?;
                    *c.app_mut(id)? = App { id: id.to_string(), ..next };
                    Ok(())
                }))
            }
            ("DELETE", ["apps", id]) => self.changed(cfg.update(|c| c.remove_app(id))),
            ("POST", ["apps", id, "start"]) => self.started(self.engine.start_app(id)),
            ("POST", ["apps", id, "close"]) => self.started(self.engine.close_app(id)),
            ("POST", ["apps", id, "restart"]) => self.started(self.engine.restart_app(id)),
            ("POST", ["close", "answer"]) => {
                let body = read_json(req).await?;
                self.started(self.engine.answer_close(body.get("close").and_then(Value::as_bool)))
            }
            ("POST", ["start", "everything"]) => self.started(self.engine.start_everything()),
            ("POST", ["start", "programs"]) => self.started(self.engine.start_programs()),
            // Read-only: answers the result itself ({ran_at_ms, items}), also kept as state.preflight.
            ("POST", ["preflight"]) => {
                let result = crate::preflight::run(self.engine.os(), cfg.get().preflight, self.engine.profile_apps()).await;
                *self.preflight.lock().unwrap_or_else(|e| e.into_inner()) = result.clone();
                Ok(json_reply(200, &result))
            }
            ("POST", ["apps", id, "move"]) => {
                let body = read_json(req).await?;
                let to = body["to"].as_u64().ok_or_else(|| invalid("to: invalid_type".into()))?;
                self.changed(cfg.update(|c| c.move_app(id, usize::try_from(to).unwrap_or(usize::MAX))))
            }
            ("POST", ["profiles"]) => {
                let body = read_json(req).await?;
                let name = body["name"].as_str().unwrap_or("").trim().to_string();
                self.changed(cfg.update(|c| Ok(c.add_profile(&name))))
            }
            ("POST", ["profiles", "active"]) => {
                let body = read_json(req).await?;
                let id = body["id"].as_str().unwrap_or("").to_string();
                self.changed(cfg.update(|c| c.set_active(&id)))
            }
            ("PUT", ["profiles", id]) => {
                let body = read_json(req).await?;
                self.changed(cfg.update(|c| {
                    let p = c.profile_mut(id)?;
                    if let Some(name) = body.get("name") {
                        p.name = name.as_str().ok_or_else(|| ChangeError::Invalid(vec![format!("profile:{id}.name: invalid_type")]))?.trim().to_string();
                    }
                    if let Some(apps) = body.get("apps") {
                        let list: Vec<String> = serde_json::from_value(apps.clone()).map_err(|_| ChangeError::Invalid(vec![format!("profile:{id}.apps: invalid_type")]))?;
                        p.apps.clear();
                        for a in list {
                            if !p.apps.contains(&a) {
                                p.apps.push(a);
                            }
                        }
                    }
                    Ok(())
                }))
            }
            ("DELETE", ["profiles", id]) => self.changed(cfg.update(|c| c.remove_profile(id))),
            ("PUT", ["settings"]) => {
                let body = read_json(req).await?;
                self.changed(cfg.update(|c| {
                    if let Some(obs) = body.get("obs") {
                        c.obs = merged(&c.obs, obs, "obs")?;
                    }
                    if let Some(pf) = body.get("preflight") {
                        c.preflight = merged(&c.preflight, pf, "preflight")?;
                    }
                    Ok(())
                }))
            }
            _ => Err(HttpError::new(404, "not found")),
        }
    }
}

fn invalid(error: String) -> HttpError {
    HttpError::from(ChangeError::Invalid(vec![error]))
}

impl From<StartError> for HttpError {
    fn from(e: StartError) -> Self {
        match e {
            StartError::Busy => HttpError::new(409, "a start is already running"),
            StartError::NotFound => HttpError::new(404, "not found"),
            StartError::Invalid(error) => invalid(error),
            StartError::Closing => HttpError::new(409, "programs are being closed"),
            StartError::NotRunning => HttpError::new(409, "not_running"),
            StartError::NoPrompt => HttpError::new(409, "no close question is open"),
        }
    }
}

impl From<ChangeError> for HttpError {
    fn from(e: ChangeError) -> Self {
        match e {
            ChangeError::NotFound(_) => HttpError::new(404, "not found"),
            ChangeError::Invalid(errors) => HttpError::with(400, "invalid data", json!({ "errors": errors })),
            ChangeError::Io(msg) => {
                crate::log::line(format!("config.json could not be saved: {msg}"));
                HttpError::new(500, "could not save")
            }
        }
    }
}

/// `current` with the fields of the `patch` object laid over it ("id" is never taken from it).
fn merged<T: Serialize + DeserializeOwned>(current: &T, patch: &Value, at: &str) -> Result<T, ChangeError> {
    let bad = || ChangeError::Invalid(vec![format!("{at}: invalid_type")]);
    let (Ok(Value::Object(mut base)), Some(patch)) = (serde_json::to_value(current), patch.as_object()) else { return Err(bad()) };
    for (k, v) in patch {
        if k != "id" {
            base.insert(k.clone(), v.clone());
        }
    }
    serde_json::from_value(Value::Object(base)).map_err(|_| bad())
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
    pub config: Arc<crate::config::Config>,
    pub engine: Arc<Engine>,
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
    let state = Arc::new(AppState { public: opts.public, update: Mutex::new(Value::Null), installer: Mutex::new(None), hosts, origins, hotkeys: opts.hotkeys, config: opts.config, engine: opts.engine, preflight: Mutex::new(Value::Null) });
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
        pub fake: Arc<crate::procs::fake::FakeOs>,
        pub engine: Arc<Engine>,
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
        let config = crate::config::Config::load(dir.path());
        // Never the real Windows calls here: a test must not start OBS or anything else.
        let fake = crate::procs::fake::FakeOs::new();
        let engine = Engine::new(fake.clone(), config.clone(), std::time::Duration::from_secs(1));
        let srv = start_server(listener, ServerOptions { public: PublicFiles::Embedded(&crate::PUBLIC), hotkeys, config, engine: engine.clone() }).await.unwrap();
        Ctx { url: srv.url.clone(), port: srv.port, srv, http: reqwest::Client::new(), dir, fake, engine }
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
        let r = c.http.post(format!("{}/api/apps", c.url)).header("Content-Type", "application/json").body(r#"{"preset":"streamerbot"}"#).send().await.unwrap();
        assert_eq!(r.status(), 403);
    }

    // ------------------------------------------------------------ config API

    fn custom(name: &str) -> Value {
        json!({ "name": name, "path": format!(r"C:\Tools\{name}.exe"), "args": ["--quiet"] })
    }

    impl Ctx {
        fn disk(&self) -> Vec<u8> {
            std::fs::read(self.dir.path().join("config.json")).unwrap()
        }
        async fn config(&self) -> Value {
            self.json(M::GET, "/api/state", None).await.1["config"].clone()
        }
        async fn ok(&self, method: M, p: &str, body: Option<Value>) -> Value {
            let (status, s) = self.json(method, p, body.clone()).await;
            assert_eq!(status, 200, "{p} {body:?}: {s}");
            s["config"].clone()
        }
        /// The change is refused with `status` (and `error` in the list for 400), and nothing moved.
        async fn refused(&self, method: M, p: &str, body: Value, status: u16, error: &str) {
            let (disk, before) = (self.disk(), self.config().await);
            let (got, res) = self.json(method, p, Some(body.clone())).await;
            assert_eq!(got, status, "{p} {body}: {res}");
            if status == 400 {
                assert_eq!(res["error"], "invalid data", "{p} {body}");
                let errs: Vec<&str> = res["errors"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
                assert!(errs.contains(&error), "{p} {body}: want {error}, got {errs:?}");
            }
            assert_eq!(self.disk(), disk, "file changed: {p} {body}");
            assert_eq!(self.config().await, before, "state changed: {p} {body}");
        }
    }

    #[tokio::test]
    async fn invalid_changes_are_refused_and_change_nothing() {
        let c = serve().await;
        c.ok(M::POST, "/api/apps", Some(custom("Tool"))).await;
        let long = "x".repeat(61);
        let cases = [
            (json!({ "name": "" }), "app:tool.name: required"),
            (json!({ "name": long }), "app:tool.name: too_long"),
            (json!({ "path": "", "enabled": true }), "app:tool.path: required"),
            (json!({ "window": "maximized" }), "app:tool.window: invalid_choice"),
            (json!({ "wait": { "kind": "magic" } }), "app:tool.wait.kind: invalid_choice"),
            (json!({ "wait": { "kind": "port", "value": "70000" } }), "app:tool.wait.value: out_of_range"),
            (json!({ "wait": { "kind": "port", "value": "0" } }), "app:tool.wait.value: out_of_range"),
            (json!({ "wait": { "kind": "port", "value": "web" } }), "app:tool.wait.value: not_a_number"),
            (json!({ "wait": { "kind": "url", "value": "ftp://x" } }), "app:tool.wait.value: invalid_url"),
            (json!({ "wait": { "kind": "delay", "value": "601" } }), "app:tool.wait.value: out_of_range"),
            (json!({ "wait": { "kind": "process", "timeout_secs": 0 } }), "app:tool.wait.timeout_secs: out_of_range"),
            (json!({ "wait": { "kind": "process", "timeout_secs": 601 } }), "app:tool.wait.timeout_secs: out_of_range"),
            (json!({ "close_timeout_secs": 0 }), "app:tool.close_timeout_secs: out_of_range"),
            (json!({ "close_timeout_secs": 121 }), "app:tool.close_timeout_secs: out_of_range"),
            (json!({ "on_obs_close": "kill" }), "app:tool.on_obs_close: invalid_choice"),
            (json!({ "open_url": "javascript:alert(1)" }), "app:tool.open_url: invalid_url"),
            (json!({ "enabled": "yes" }), "app:tool: invalid_type"),
        ];
        for (body, error) in cases {
            c.refused(M::PUT, "/api/apps/tool", body, 400, error).await;
        }
        // The limits are reached through valid steps, then the next one is refused.
        for i in 2..=30 {
            c.ok(M::POST, "/api/apps", Some(custom(&format!("Tool {i}")))).await;
        }
        c.refused(M::POST, "/api/apps", custom("One too many"), 400, "apps: too_many").await;
        for i in 2..=10 {
            c.ok(M::POST, "/api/profiles", Some(json!({ "name": format!("Profile {i}") }))).await;
        }
        c.refused(M::POST, "/api/profiles", json!({ "name": "Eleven" }), 400, "profiles: too_many").await;
        c.refused(M::PUT, "/api/profiles/stream", json!({ "name": " " }), 400, "profile:stream.name: required").await;
        c.refused(M::PUT, "/api/profiles/stream", json!({ "apps": ["tool", "nope"] }), 400, "profile:stream.apps: unknown_app").await;
        c.refused(M::PUT, "/api/settings", json!({ "obs": { "on_close": "sometimes" } }), 400, "obs.on_close: invalid_choice").await;
        c.refused(M::PUT, "/api/settings", json!({ "preflight": { "min_free_gb": 10001 } }), 400, "preflight.min_free_gb: out_of_range").await;
        // Unknown ids are 404 and change nothing either.
        c.refused(M::PUT, "/api/apps/nope", json!({ "name": "X" }), 404, "").await;
        c.refused(M::DELETE, "/api/apps/nope", json!({}), 404, "").await;
        c.refused(M::POST, "/api/apps/nope/move", json!({ "to": 0 }), 404, "").await;
        c.refused(M::POST, "/api/apps", json!({ "preset": "nope" }), 404, "").await;
        c.refused(M::PUT, "/api/profiles/nope", json!({ "name": "X" }), 404, "").await;
        c.refused(M::DELETE, "/api/profiles/nope", json!({}), 404, "").await;
        c.refused(M::POST, "/api/profiles/active", json!({ "id": "nope" }), 404, "").await;
    }

    #[tokio::test]
    async fn presets_fill_the_entry_and_join_the_active_profile() {
        let c = serve().await;
        let (status, presets) = c.json(M::GET, "/api/presets", None).await;
        assert_eq!(status, 200);
        let keys: Vec<&str> = presets.as_array().unwrap().iter().map(|p| p["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["streamerbot", "speakerbot", "kosmik-voice", "kosmik-layouts", "streamlinkr"]);
        let voice = &presets[2];
        assert_eq!((voice["name"].as_str(), voice["exe"].as_str()), (Some("Kosmik Voice"), Some("kosmik-voice.exe")));
        assert_eq!(voice["open_url"], "http://127.0.0.1:7429/editor/");
        assert_eq!(voice["wait"]["kind"], "process");
        assert!(voice["found_path"].is_null() || voice["found_path"].as_str().unwrap().ends_with("kosmik-voice.exe"));

        let cfg = c.ok(M::POST, "/api/profiles", Some(json!({ "name": "Recording only" }))).await;
        assert_eq!(cfg["profiles"][1], json!({ "id": "recording-only", "name": "Recording only", "apps": [] }));
        c.ok(M::POST, "/api/profiles/active", Some(json!({ "id": "recording-only" }))).await;
        let cfg = c.ok(M::POST, "/api/apps", Some(json!({ "preset": "kosmik-voice" }))).await;
        let app = &cfg["apps"][0];
        assert_eq!(app["id"], "kosmik-voice");
        assert_eq!(app["name"], "Kosmik Voice");
        assert_eq!(app["open_url"], "http://127.0.0.1:7429/editor/");
        assert_eq!(app["wait"]["kind"], "process");
        assert_eq!(app["path"], voice["found_path"].as_str().unwrap_or(""));
        assert_eq!(app["enabled"], !voice["found_path"].is_null());
        assert_eq!(cfg["profiles"][1]["apps"], json!(["kosmik-voice"]));
        assert_eq!(cfg["profiles"][0]["apps"], json!([]));
        let cfg = c.ok(M::POST, "/api/apps", Some(json!({ "preset": "kosmik-voice" }))).await;
        assert_eq!(cfg["apps"][1]["id"], "kosmik-voice-2");
        let cfg = c.ok(M::POST, "/api/apps", Some(json!({ "preset": "streamerbot" }))).await;
        assert_eq!((cfg["apps"][2]["id"].as_str(), cfg["apps"][2]["path"].as_str(), cfg["apps"][2]["enabled"].as_bool()), (Some("streamer-bot"), Some(""), Some(false)));
        let saved: Value = serde_json::from_slice(&c.disk()).unwrap();
        assert_eq!(saved["apps"], cfg["apps"]);
    }

    #[tokio::test]
    async fn edit_move_and_delete_programs() {
        let c = serve().await;
        for name in ["One", "Two", "Three"] {
            c.ok(M::POST, "/api/apps", Some(custom(name))).await;
        }
        let cfg = c.ok(M::POST, "/api/apps/three/move", Some(json!({ "to": 0 }))).await;
        let ids = |cfg: &Value| cfg["apps"].as_array().unwrap().iter().map(|a| a["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(&cfg), ["three", "one", "two"]);
        let cfg = c.ok(M::POST, "/api/apps/three/move", Some(json!({ "to": 99 }))).await;
        assert_eq!(ids(&cfg), ["one", "two", "three"]);

        let edit = json!({ "id": "renamed", "name": "Uno", "cwd": r"D:\Work", "window": "minimized", "wait": { "kind": "port", "value": "8080", "timeout_secs": 45 }, "on_obs_close": "close", "close_timeout_secs": 20, "kill_if_stuck": true, "restart_on_crash": true, "open_url": "http://127.0.0.1:9000/" });
        let cfg = c.ok(M::PUT, "/api/apps/one", Some(edit)).await;
        let one = &cfg["apps"][0];
        assert_eq!(one["id"], "one");
        assert_eq!(one["name"], "Uno");
        assert_eq!(one["path"], r"C:\Tools\One.exe");
        assert_eq!(one["args"], json!(["--quiet"]));
        assert_eq!(one["wait"], json!({ "kind": "port", "value": "8080", "timeout_secs": 45 }));
        assert_eq!((one["window"].as_str(), one["on_obs_close"].as_str(), one["kill_if_stuck"].as_bool()), (Some("minimized"), Some("close"), Some(true)));
        // A switched-off entry may have no program yet.
        let cfg = c.ok(M::PUT, "/api/apps/two", Some(json!({ "enabled": false, "path": "" }))).await;
        assert_eq!((cfg["apps"][1]["enabled"].as_bool(), cfg["apps"][1]["path"].as_str()), (Some(false), Some("")));

        c.ok(M::POST, "/api/profiles", Some(json!({ "name": "Testing" }))).await;
        let cfg = c.ok(M::PUT, "/api/profiles/testing", Some(json!({ "name": "Tests", "apps": ["two", "one", "two"] }))).await;
        assert_eq!(cfg["profiles"][1], json!({ "id": "testing", "name": "Tests", "apps": ["two", "one"] }));
        let cfg = c.ok(M::DELETE, "/api/apps/two", None).await;
        assert_eq!(ids(&cfg), ["one", "three"]);
        assert_eq!(cfg["profiles"][0]["apps"], json!(["one", "three"]));
        assert_eq!(cfg["profiles"][1]["apps"], json!(["one"]));
        let saved: Value = serde_json::from_slice(&c.disk()).unwrap();
        assert_eq!(saved["profiles"], cfg["profiles"]);
    }

    #[tokio::test]
    async fn profiles_switch_and_the_last_one_stays() {
        let c = serve().await;
        c.ok(M::POST, "/api/profiles", Some(json!({ "name": "Recording only" }))).await;
        c.ok(M::POST, "/api/profiles", Some(json!({ "name": "Testing" }))).await;
        let cfg = c.ok(M::POST, "/api/profiles/active", Some(json!({ "id": "testing" }))).await;
        assert_eq!(cfg["active_profile"], "testing");
        let cfg = c.ok(M::DELETE, "/api/profiles/testing", None).await;
        assert_eq!(cfg["active_profile"], "stream");
        let cfg = c.ok(M::DELETE, "/api/profiles/recording-only", None).await;
        assert_eq!(cfg["active_profile"], "stream");
        c.refused(M::DELETE, "/api/profiles/stream", json!({}), 400, "profiles: last_profile").await;
        let saved: Value = serde_json::from_slice(&c.disk()).unwrap();
        assert_eq!(saved["active_profile"], "stream");
    }

    #[tokio::test]
    async fn settings_change_and_the_hooks_token_stays_private() {
        let c = serve().await;
        let token = serde_json::from_slice::<Value>(&c.disk()).unwrap()["hooks_token"].as_str().unwrap().to_string();
        assert!(token.len() >= 32);
        let before = c.config().await;
        let body = json!({ "obs": { "on_close": "ask", "args": ["--startreplaybuffer"] }, "preflight": { "min_free_gb": 50, "drive": "D:" } });
        let cfg = c.ok(M::PUT, "/api/settings", Some(body)).await;
        assert_eq!(cfg["obs"], json!({ "path": before["obs"]["path"], "args": ["--startreplaybuffer"], "on_close": "ask" }));
        assert_eq!(cfg["preflight"], json!({ "min_free_gb": 50, "drive": "D:" }));
        let cfg = c.ok(M::PUT, "/api/settings", Some(json!({ "preflight": { "min_free_gb": 0 } }))).await;
        assert_eq!(cfg["preflight"], json!({ "min_free_gb": 0, "drive": "D:" }));
        assert_eq!(cfg["obs"]["on_close"], "ask");
        let saved: Value = serde_json::from_slice(&c.disk()).unwrap();
        assert_eq!(saved["preflight"], cfg["preflight"]);
        assert_eq!(saved["hooks_token"], token.as_str());
        let text = c.call(M::GET, "/api/state", None).send().await.unwrap().text().await.unwrap();
        assert!(!text.contains(&token) && !text.contains("hooks_token"));
        assert!(cfg.get("hooks_token").is_none());
    }

    // ------------------------------------------------------------ start API

    #[tokio::test]
    async fn start_actions_answer_with_the_state_and_one_start_runs_at_a_time() {
        let c = serve().await;
        c.ok(M::PUT, "/api/settings", Some(json!({ "obs": { "path": "" } }))).await;
        c.refused(M::POST, "/api/start/everything", json!({}), 400, "obs.path: required").await;
        assert!(c.fake.spawned().is_empty());
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert_eq!(s["obs"], json!({ "running": false }));
        assert_eq!(s["engine"], json!({ "apps": [], "chain": { "running": false, "step": null, "message": null } }));

        c.ok(M::POST, "/api/apps", Some(json!({ "name": "Slow", "path": r"C:\T\slow.exe", "wait": { "kind": "delay", "value": "5" } }))).await;
        let (status, s) = c.json(M::POST, "/api/start/programs", None).await;
        assert_eq!(status, 200);
        assert_eq!(s["engine"]["chain"]["running"], true);
        assert_eq!(s["config"]["apps"][0]["id"], "slow");
        for p in ["/api/start/programs", "/api/start/everything", "/api/apps/slow/start"] {
            let (status, body) = c.json(M::POST, p, None).await;
            assert_eq!((status, body["error"].as_str()), (409, Some("a start is already running")), "{p}");
        }
        assert_eq!(c.json(M::POST, "/api/apps/nope/start", None).await.0, 404);
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert_eq!((s["engine"]["apps"][0]["id"].as_str(), s["engine"]["apps"][0]["state"].as_str()), (Some("slow"), Some("starting")));
        assert_eq!(c.fake.count(r"C:\T\slow.exe"), 1);
    }

    // ------------------------------------------------------------ close API

    #[tokio::test]
    async fn close_actions_answer_with_the_state_and_refuse_with_404_409_and_400() {
        let c = serve().await;
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert!(s.as_object().unwrap().contains_key("close_prompt") && s["close_prompt"].is_null(), "{s}");
        let (status, body) = c.json(M::POST, "/api/close/answer", Some(json!({ "close": true }))).await;
        assert_eq!((status, body["error"].as_str()), (409, Some("no close question is open")));
        for p in ["/api/apps/nope/close", "/api/apps/nope/restart"] {
            assert_eq!(c.json(M::POST, p, None).await.0, 404, "{p}");
        }
        c.ok(M::POST, "/api/apps", Some(json!({ "name": "Tool", "path": r"C:\T\tool.exe", "wait": { "kind": "process", "timeout_secs": 5 } }))).await;
        for p in ["/api/apps/tool/close", "/api/apps/tool/restart"] {
            let (status, body) = c.json(M::POST, p, None).await;
            assert_eq!((status, body["error"].as_str()), (409, Some("not_running")), "{p}");
        }
        // OBS opens (the watcher starts Tool) and closes with "ask me".
        c.ok(M::PUT, "/api/settings", Some(json!({ "obs": { "on_close": "ask" } }))).await;
        c.engine.tick().await;
        let obs = c.fake.add("obs64.exe", Some(r"C:\OBS\obs64.exe"));
        c.engine.tick().await;
        c.engine.idle().await;
        c.fake.exit(obs);
        c.engine.tick().await;
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert_eq!(s["close_prompt"]["ids"], json!(["tool"]), "{s}");
        c.refused(M::POST, "/api/close/answer", json!({ "close": "yes" }), 400, "close: invalid_type").await;
        let (status, s) = c.json(M::POST, "/api/close/answer", Some(json!({ "close": false }))).await;
        assert_eq!(status, 200);
        assert_eq!((s["close_prompt"].clone(), s["engine"]["apps"][0]["state"].as_str()), (Value::Null, Some("running")));
        assert_eq!(c.json(M::POST, "/api/close/answer", Some(json!({ "close": false }))).await.0, 409);
        // Closing one program by hand answers with the state; nothing else runs meanwhile.
        let (status, s) = c.json(M::POST, "/api/apps/tool/close", None).await;
        assert_eq!((status, s["engine"]["apps"][0]["state"].as_str()), (200, Some("closing")));
        for p in ["/api/apps/tool/restart", "/api/apps/tool/close", "/api/start/programs"] {
            let (status, body) = c.json(M::POST, p, None).await;
            assert_eq!((status, body["error"].as_str()), (409, Some("programs are being closed")), "{p}");
        }
        c.engine.idle().await;
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert_eq!(s["engine"]["apps"][0]["state"], "stopped");
        assert_eq!(c.fake.kills(), Vec::<u32>::new());
        // Restart: closed, then started again.
        c.ok(M::POST, "/api/apps/tool/start", None).await;
        c.engine.idle().await;
        let (status, _) = c.json(M::POST, "/api/apps/tool/restart", None).await;
        assert_eq!(status, 200);
        c.engine.idle().await;
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert_eq!(s["engine"]["apps"][0]["state"], "running");
        assert_eq!(c.fake.count(r"C:\T\tool.exe"), 3);
    }
}
