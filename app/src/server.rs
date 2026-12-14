//! Local HTTP server for the control page. Loopback only; every request needs a local Host header and
//! every change a same-origin Origin header, so other websites can neither read nor drive it.
//! The one exception is the Stream Deck hooks (`/hook/<token>/<action>`): a Stream Deck sends no
//! Origin, so there the secret token in the address is what lets a call through.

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
/// The hooks without an id; `restart/<app id>` and `profile/<profile id>` come after them.
const HOOKS: [&str; 4] = ["start-everything", "start-programs", "stop-all", "preflight"];

/// Equal secrets, in a time that doesn't depend on where they differ. An empty one never matches.
fn same_secret(given: &str, secret: &str) -> bool {
    let (a, b) = (given.as_bytes(), secret.as_bytes());
    if a.len() != b.len() || b.is_empty() {
        return false;
    }
    std::hint::black_box(a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y))) == 0
}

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
    port: u16,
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
            "skip_next": self.engine.skip_next(),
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

    /// Runs the read-only pre-flight check and keeps its result ({ran_at_ms, items}) as state.preflight.
    async fn preflight(&self) -> Value {
        let result = crate::preflight::run(self.engine.os(), self.config.get().preflight, self.engine.profile_apps()).await;
        *self.preflight.lock().unwrap_or_else(|e| e.into_inner()) = result.clone();
        result
    }

    /// For the page's Stream Deck card: `{base, actions}`; a hook's address is base + action.
    fn hooks_view(&self) -> Value {
        let c = self.config.get();
        let mut actions: Vec<String> = HOOKS.iter().map(|a| a.to_string()).collect();
        actions.extend(c.apps.iter().map(|a| format!("restart/{}", a.id)));
        actions.extend(c.profiles.iter().map(|p| format!("profile/{}", p.id)));
        json!({ "base": format!("http://127.0.0.1:{}/hook/{}/", self.port, c.hooks_token), "actions": actions })
    }

    /// `/hook/<token>/<action>` (`rest` is what follows "/hook/"). A wrong or missing token, an unknown
    /// action or another method is the same 404 as any unknown address, so nothing is given away. The
    /// answer is small ({ok, action, ...}) or the engine's refusal; never the token, never the state.
    async fn hook(&self, method: &Method, rest: &str) -> Res {
        let not_found = || HttpError::new(404, "not found");
        let (token, action) = rest.split_once('/').unwrap_or((rest, ""));
        if !same_secret(token, &self.config.get().hooks_token) {
            crate::log::line("hook refused: unknown address (an old or mistyped Stream Deck address?)");
            return Err(not_found());
        }
        if method != Method::GET && method != Method::POST {
            return Err(not_found());
        }
        let (name, id) = match action.split('/').collect::<Vec<_>>().as_slice() {
            [a] if HOOKS.contains(a) => (*a, ""),
            [a @ ("restart" | "profile"), id] if crate::config::is_slug(id) => (*a, *id),
            _ => {
                crate::log::line("hook refused: unknown action");
                return Err(not_found());
            }
        };
        let label = if id.is_empty() { name.to_string() } else { format!("{name}/{id}") };
        crate::log::line(format!("hook {label}"));
        let r = self.run_hook(name, id).await;
        if let Err(e) = &r {
            crate::log::line(format!("hook {label}: refused ({} {})", e.status, e.body["error"].as_str().unwrap_or("")));
        }
        r
    }

    async fn run_hook(&self, name: &str, id: &str) -> Res {
        let mut answer = json!({ "ok": true, "action": name });
        match name {
            // A Stream Deck can't show a refusal: like the tray's, it is kept for the page.
            "start-everything" => self.engine.start_everything_noted()?,
            "start-programs" => self.engine.start_programs()?,
            "stop-all" => answer["closing"] = json!(self.engine.stop_all()?),
            "restart" => {
                self.engine.restart_app(id)?;
                answer["id"] = json!(id);
            }
            "profile" => {
                self.config.update(|c| c.set_active(id))?;
                answer["id"] = json!(id);
            }
            _ => {
                let result = self.preflight().await;
                let items = result["items"].as_array().cloned().unwrap_or_default();
                for status in ["pass", "warn", "fail"] {
                    answer[status] = json!(items.iter().filter(|i| i["status"] == status).count());
                }
            }
        }
        Ok(json_reply(200, &answer))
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
            ("POST", ["apps", id, "force-close"]) => {
                let body = read_json(req).await?;
                let pid = body["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
                let Some((pid, since_ms)) = pid.zip(body["since_ms"].as_u64()) else {
                    return Err(invalid("force_close: invalid_type".into()));
                };
                self.started(self.engine.force_close_app(id, pid, since_ms))
            }
            ("POST", ["apps", id, "restart"]) => self.started(self.engine.restart_app(id)),
            // {shown: windows brought back}; 0 means it has none to show (a tray program).
            ("POST", ["apps", id, "show"]) => {
                let shown = self.engine.show_app(id).await.map_err(HttpError::from)?;
                Ok(json_reply(200, &json!({ "shown": shown })))
            }
            ("POST", ["close", "answer"]) => {
                let body = read_json(req).await?;
                self.started(self.engine.answer_close(body.get("close").and_then(Value::as_bool)))
            }
            ("POST", ["start", "everything"]) => self.started(self.engine.start_everything()),
            ("POST", ["start", "programs"]) => self.started(self.engine.start_programs()),
            // { on: bool }: skip the programs (once) the next time OBS opens.
            ("POST", ["skip-next"]) => {
                let body = read_json(req).await?;
                let on = body.get("on").and_then(Value::as_bool).ok_or_else(|| HttpError::new(400, "on: invalid_type"))?;
                self.engine.set_skip_next(on);
                self.ok(200)
            }
            // Read-only: answers the result itself ({ran_at_ms, items}), also kept as state.preflight.
            ("POST", ["preflight"]) => Ok(json_reply(200, &self.preflight().await)),
            // Windows' Open dialog for a program file: { current, title } -> { path } (null = cancelled).
            ("POST", ["browse"]) => {
                let body = read_json(req).await?;
                let text = |k: &str| body[k].as_str().unwrap_or("").chars().take(1024).collect::<String>();
                match crate::browse::pick_program(text("current"), text("title")).await {
                    Ok(path) => Ok(json_reply(200, &json!({ "path": path }))),
                    Err(crate::browse::BrowseError::Busy) => Err(HttpError::new(409, "browse_busy")),
                    Err(crate::browse::BrowseError::Failed) => Err(HttpError::new(500, "browse_failed")),
                }
            }
            // The hook addresses hold the secret token: only for the page (no CORS, so another site
            // can't read the answer), never in the state.
            ("GET", ["hooks"]) => Ok(json_reply(200, &self.hooks_view())),
            ("POST", ["hooks", "token"]) => {
                let token = crate::config::new_token();
                cfg.update(|c| {
                    c.hooks_token = token;
                    Ok(())
                })?;
                crate::log::line("hooks: new addresses made; the old ones no longer work");
                Ok(json_reply(200, &self.hooks_view()))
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
                    if let Some(pages) = body.get("pages") {
                        let list: Vec<String> = serde_json::from_value(pages.clone()).map_err(|_| ChangeError::Invalid(vec![format!("profile:{id}.pages: invalid_type")]))?;
                        p.pages = list.iter().map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect();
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
            StartError::ForceUnavailable => HttpError::new(409, "force_unavailable"),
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
    let path = req.uri().path().to_string();
    let origin = header_str(req.headers(), header::ORIGIN);
    if path == "/hook" || path.starts_with("/hook/") {
        // No Origin is fine (a Stream Deck sends none); another website's is not.
        if origin.as_ref().is_some_and(|o| !st.origins.contains(o)) {
            return Err(HttpError::new(403, "forbidden origin"));
        }
        return st.hook(&method, path.strip_prefix("/hook/").unwrap_or("")).await;
    }
    if method != Method::GET && method != Method::HEAD && !origin.is_some_and(|o| st.origins.contains(&o)) {
        return Err(HttpError::new(403, "forbidden origin"));
    }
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
    /// Before this copy ends (an update): the windows Stagehand hid come back (`Engine::release_windows`).
    pub fn release_windows(&self) {
        self.state.engine.release_windows();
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
    let state = Arc::new(AppState { public: opts.public, update: Mutex::new(Value::Null), installer: Mutex::new(None), port, hosts, origins, hotkeys: opts.hotkeys, config: opts.config, engine: opts.engine, preflight: Mutex::new(Value::Null) });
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
        assert_eq!(cfg["profiles"][1], json!({ "id": "recording-only", "name": "Recording only", "apps": [], "pages": [] }));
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
        c.refused(M::PUT, "/api/profiles/testing", json!({ "pages": ["ftp://x"] }), 400, "profile:testing.pages: invalid_url").await;
        let pages = c.ok(M::PUT, "/api/profiles/testing", Some(json!({ "pages": [" https://dashboard.twitch.tv/ ", ""] }))).await;
        assert_eq!(pages["profiles"].as_array().unwrap().iter().find(|p| p["id"] == "testing").unwrap()["pages"], json!(["https://dashboard.twitch.tv/"]));
        assert_eq!(cfg["profiles"][1], json!({ "id": "testing", "name": "Tests", "apps": ["two", "one"], "pages": [] }));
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
        for p in ["/api/apps/nope/close", "/api/apps/nope/restart", "/api/apps/nope/show"] {
            assert_eq!(c.json(M::POST, p, None).await.0, 404, "{p}");
        }
        c.ok(M::POST, "/api/apps", Some(json!({ "name": "Tool", "path": r"C:\T\tool.exe", "wait": { "kind": "process", "timeout_secs": 5 } }))).await;
        for p in ["/api/apps/tool/close", "/api/apps/tool/restart", "/api/apps/tool/show"] {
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
        // Show answers how many windows came back.
        assert_eq!(c.json(M::POST, "/api/apps/tool/show", None).await, (200, json!({ "shown": 1 })));
    }

    #[tokio::test]
    async fn force_close_checks_the_run_from_the_status_board() {
        let c = serve().await;
        let url = "/api/apps/tool/force-close";
        c.ok(M::POST, "/api/apps", Some(custom("tool"))).await;
        c.fake.on_close(r"C:\Tools\tool.exe", crate::procs::fake::Close::NoWindow);
        c.ok(M::POST, "/api/apps/tool/start", None).await;
        c.engine.idle().await;
        c.ok(M::POST, "/api/apps/tool/close", None).await;
        c.engine.idle().await;

        let query = c.json(M::GET, "/api/state", None).await.1;
        let run = &query["engine"]["apps"][0];
        assert_eq!(run["message"], "no_window");
        assert_eq!(c.json(M::POST, url, Some(json!({ "pid": run["pid"] }))).await.0, 400);
        assert_eq!(c.json(M::POST, url, Some(json!({ "pid": run["pid"], "since_ms": 0 }))).await, (409, json!({ "error": "force_unavailable" })));
        c.ok(M::POST, url, Some(json!({ "pid": run["pid"], "since_ms": run["since_ms"] }))).await;
        c.engine.idle().await;
        assert_eq!(c.engine.view()["apps"][0]["message"], "killed");
    }

    // ------------------------------------------------------------ hotkeys (T7)

    #[tokio::test]
    async fn hotkeys_show_their_defaults_and_the_page_sets_and_clears_them() {
        let c = serve().await;
        let hk = |s: &Value| s["hotkeys"].clone();
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert_eq!(hk(&s), json!([
            { "id": "start_everything", "key": "Ctrl+Alt+Shift+S", "default": "Ctrl+Alt+Shift+S", "error": null },
            { "id": "stop_all", "key": "", "default": "", "error": null },
            { "id": "next_profile", "key": "", "default": "", "error": null },
        ]));
        let (status, s) = c.json(M::PUT, "/api/hotkeys", Some(json!({ "id": "stop_all", "key": "shift+alt+ctrl+x" }))).await;
        assert_eq!((status, hk(&s)[1]["key"].as_str()), (200, Some("Ctrl+Alt+Shift+X")));
        for (body, code) in [
            (json!({ "id": "next_profile", "key": "Ctrl+Alt+Shift+X" }), "in_use_here"),
            (json!({ "id": "next_profile", "key": "Shift+N" }), "needs_modifier"),
            (json!({ "id": "next_profile", "key": "Ctrl+Space" }), "unsupported_key"),
            (json!({ "id": "nope", "key": "Alt+1" }), "unknown_action"),
        ] {
            let (status, r) = c.json(M::PUT, "/api/hotkeys", Some(body.clone())).await;
            assert_eq!((status, r["error"].as_str()), (400, Some(code)), "{body}");
        }
        let (status, s) = c.json(M::PUT, "/api/hotkeys", Some(json!({ "id": "start_everything", "key": "" }))).await;
        assert_eq!((status, hk(&s)[0]["key"].as_str()), (200, Some("")), "off");
        c.json(M::PUT, "/api/hotkeys", Some(json!({ "id": "next_profile", "key": "F13" }))).await;
        let s = c.json(M::GET, "/api/state", None).await.1;
        let keys: Vec<String> = hk(&s).as_array().unwrap().iter().map(|k| k["key"].as_str().unwrap().to_string()).collect();
        assert_eq!(keys, ["", "Ctrl+Alt+Shift+X", "F13"]);
        // Kept after a restart; a change still needs the page's Origin.
        let again = crate::hotkeys::Hotkeys::load(c.dir.path(), &crate::HOTKEYS);
        assert_eq!((again.key("start_everything"), again.key("stop_all"), again.key("next_profile")), (String::new(), "Ctrl+Alt+Shift+X".into(), "F13".into()));
        let r = c.http.put(format!("{}/api/hotkeys", c.url)).header("Content-Type", "application/json").body(r#"{"id":"stop_all","key":""}"#).send().await.unwrap();
        assert_eq!(r.status(), 403);
        assert_eq!(c.srv.state.hotkeys.key("stop_all"), "Ctrl+Alt+Shift+X");
    }

    // ------------------------------------------------------------ Stream Deck hooks (T7)

    const UNKNOWN: &str = r#"{"error":"not found"}"#;

    impl Ctx {
        fn token(&self) -> String {
            serde_json::from_slice::<Value>(&self.disk()).unwrap()["hooks_token"].as_str().unwrap().to_string()
        }
        /// A call the way a Stream Deck makes it: no Origin header. Status, content type and body.
        async fn bare(&self, method: M, p: &str) -> (u16, String, String) {
            let r = self.http.request(method, format!("{}{p}", self.url)).send().await.unwrap();
            let ct = r.headers().get("content-type").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
            (r.status().as_u16(), ct, r.text().await.unwrap())
        }
        /// A hook with the right token: status and answer.
        async fn hook(&self, method: M, action: &str) -> (u16, Value) {
            let (status, _, body) = self.bare(method, &format!("/hook/{}/{action}", self.token())).await;
            assert!(!body.contains(&self.token()), "{action}: {body}");
            (status, serde_json::from_str(&body).unwrap_or(Value::Null))
        }
        fn quick_close(&self, exe: &str) {
            self.fake.on_close(exe, crate::procs::fake::Close::ExitAfter(std::time::Duration::ZERO));
        }
    }

    fn program(name: &str) -> Value {
        json!({ "name": name, "path": format!(r"C:\T\{name}.exe"), "wait": { "kind": "process", "timeout_secs": 5 } })
    }

    #[tokio::test]
    async fn every_hook_does_its_action_without_an_origin_header() {
        let c = serve().await;
        for name in ["one", "two"] {
            c.ok(M::POST, "/api/apps", Some(program(name))).await;
            c.quick_close(&format!(r"C:\T\{name}.exe"));
        }
        c.ok(M::POST, "/api/profiles", Some(json!({ "name": "Testing" }))).await;
        c.ok(M::PUT, "/api/settings", Some(json!({ "obs": { "path": "" } }))).await;

        assert_eq!(c.hook(M::GET, "start-programs").await, (200, json!({ "ok": true, "action": "start-programs" })));
        c.engine.idle().await;
        assert_eq!((c.fake.count(r"C:\T\one.exe"), c.fake.count(r"C:\T\two.exe")), (1, 1));
        let pid = |s: &Value, i: usize| s["engine"]["apps"][i]["pid"].as_u64().unwrap() as u32;
        let s = c.json(M::GET, "/api/state", None).await.1;
        let one = pid(&s, 0);

        assert_eq!(c.hook(M::POST, "restart/one").await, (200, json!({ "ok": true, "action": "restart", "id": "one" })));
        c.engine.idle().await;
        assert_eq!(c.fake.closes(), [one]);
        assert_eq!(c.fake.count(r"C:\T\one.exe"), 2);
        let s = c.json(M::GET, "/api/state", None).await.1;
        let (one, two) = (pid(&s, 0), pid(&s, 1));

        assert_eq!(c.hook(M::GET, "profile/testing").await, (200, json!({ "ok": true, "action": "profile", "id": "testing" })));
        assert_eq!(c.config().await["active_profile"], "testing");
        assert_eq!(serde_json::from_slice::<Value>(&c.disk()).unwrap()["active_profile"], "testing");

        let (status, r) = c.hook(M::GET, "preflight").await;
        assert_eq!((status, r["ok"].as_bool(), r["action"].as_str()), (200, Some(true), Some("preflight")), "{r}");
        let items = c.json(M::GET, "/api/state", None).await.1["preflight"]["items"].as_array().unwrap().clone();
        let n = |st: &str| items.iter().filter(|i| i["status"] == st).count();
        assert_eq!((r["pass"].as_u64(), r["warn"].as_u64(), r["fail"].as_u64()), (Some(n("pass") as u64), Some(n("warn") as u64), Some(n("fail") as u64)));
        assert_eq!(r.as_object().unwrap().len(), 5, "a small answer: {r}");

        assert_eq!(c.hook(M::GET, "stop-all").await, (200, json!({ "ok": true, "action": "stop-all", "closing": ["two", "one"] })));
        c.engine.idle().await;
        assert_eq!(c.fake.closes()[1..], [two, one]);
        assert!(c.fake.kills().is_empty());

        // Start everything: a refusal answers like the page's button and is kept for the page.
        let (status, r) = c.hook(M::GET, "start-everything").await;
        assert_eq!((status, r), (400, json!({ "error": "invalid data", "errors": ["obs.path: required"] })));
        assert_eq!(c.json(M::GET, "/api/state", None).await.1["engine"]["chain"]["message"], "obs_path_required");
        c.ok(M::PUT, "/api/settings", Some(json!({ "obs": { "path": r"C:\OBS\obs64.exe" } }))).await;
        assert_eq!(c.hook(M::POST, "start-everything").await, (200, json!({ "ok": true, "action": "start-everything" })));
        c.engine.idle().await;
        assert_eq!(c.fake.count(r"C:\OBS\obs64.exe"), 1);
        assert_eq!(c.json(M::GET, "/api/state", None).await.1["obs"]["running"], true);

        // Unknown ids: the same 404 as any unknown address, and nothing changes.
        let disk = c.disk();
        for action in ["restart/nope", "profile/nope"] {
            let (status, ct, body) = c.bare(M::GET, &format!("/hook/{}/{action}", c.token())).await;
            assert_eq!((status, ct.as_str(), body.as_str()), (404, "application/json; charset=utf-8", UNKNOWN), "{action}");
        }
        assert_eq!(c.disk(), disk);
        assert_eq!(c.config().await["active_profile"], "testing");
        // Restart of a program that isn't running: the engine's own answer.
        let (status, r) = c.hook(M::GET, "restart/one").await;
        assert_eq!((status, r), (409, json!({ "error": "not_running" })));
    }

    #[tokio::test]
    async fn a_wrong_missing_or_empty_token_is_404_like_any_unknown_address_and_does_nothing() {
        let c = serve().await;
        c.ok(M::POST, "/api/apps", Some(program("one"))).await;
        c.ok(M::POST, "/api/profiles", Some(json!({ "name": "Testing" }))).await;
        let unknown = c.bare(M::GET, "/api/nothing").await;
        assert_eq!((unknown.0, unknown.2.as_str()), (404, UNKNOWN));
        assert_eq!(c.bare(M::GET, "/nothing.js").await, unknown);
        let token = c.token();
        assert_eq!(token.len(), 32);
        let mut flipped = token.clone().into_bytes();
        flipped[31] = if flipped[31] == b'0' { b'1' } else { b'0' };
        let flipped = String::from_utf8(flipped).unwrap();
        let mut first = token.clone().into_bytes();
        first[0] = if first[0] == b'a' { b'b' } else { b'a' };
        let first = String::from_utf8(first).unwrap();
        let (disk, spawned) = (c.disk(), c.fake.spawned().len());
        let paths = [
            format!("/hook/{flipped}/start-programs"),
            format!("/hook/{first}/stop-all"),
            format!("/hook/{}/start-programs", token.to_uppercase()),
            format!("/hook/{}/start-programs", &token[..31]),
            format!("/hook/{token}0/start-programs"),
            format!("/hook/{flipped}/profile/testing"),
            "/hook/start-programs".into(),
            "/hook//start-programs".into(),
            "/hook/".into(),
            "/hook".into(),
            format!("/hook/{token}"),
            format!("/hook/{token}/"),
            format!("/hook/{token}/explode"),
            format!("/hook/{token}/restart"),
            format!("/hook/{token}/restart/"),
            format!("/hook/{token}/profile/"),
            format!("/hook/{token}/start-programs/"),
            format!("/hook/{token}/start-programs/now"),
            format!("/hook/{token}/Start-Programs"),
        ];
        for p in &paths {
            for m in [M::GET, M::POST] {
                assert_eq!(c.bare(m.clone(), p).await, unknown, "{m} {p}");
            }
        }
        for m in [M::PUT, M::DELETE] {
            assert_eq!(c.bare(m.clone(), &format!("/hook/{token}/start-programs")).await, unknown, "{m}");
        }
        c.engine.idle().await;
        assert_eq!(c.fake.spawned().len(), spawned, "nothing started");
        assert!(c.fake.closes().is_empty() && c.fake.kills().is_empty(), "nothing closed");
        assert_eq!(c.disk(), disk, "config unchanged");
        assert_eq!(c.config().await["active_profile"], "stream", "profile/testing with a wrong token switched nothing");
    }

    #[tokio::test]
    async fn hooks_keep_the_host_guard_and_api_changes_still_need_the_origin() {
        let c = serve().await;
        c.ok(M::POST, "/api/apps", Some(program("one"))).await;
        let token = c.token();
        let p = format!("/hook/{token}/start-programs");
        assert_eq!(raw_status(c.port, "evil.example", &p).await, 403);
        assert_eq!(raw_status(c.port, &format!("evil.example:{}", c.port), &p).await, 403);
        // Another website's page can't drive it either, even with the address.
        let r = c.http.post(format!("{}{p}", c.url)).header("Origin", "http://evil.example").send().await.unwrap();
        assert_eq!(r.status(), 403);
        assert!(c.fake.spawned().is_empty());
        // The page's own API still needs its Origin for changes.
        for (m, api) in [(M::POST, "/api/start/programs"), (M::POST, "/api/hooks/token"), (M::POST, "/api/profiles/active")] {
            assert_eq!(c.bare(m.clone(), api).await.0, 403, "{m} {api}");
        }
        assert!(c.fake.spawned().is_empty());
        assert_eq!(c.token(), token);
        // A raw request with only a local Host, as a Stream Deck sends it.
        assert_eq!(raw_status(c.port, &format!("127.0.0.1:{}", c.port), &p).await, 200);
        c.engine.idle().await;
        assert_eq!(c.fake.count(r"C:\T\one.exe"), 1);
    }

    #[tokio::test]
    async fn hook_answers_the_state_and_the_log_never_hold_the_token() {
        let c = serve().await;
        c.ok(M::POST, "/api/apps", Some(program("one"))).await;
        c.quick_close(r"C:\T\one.exe");
        let token = c.token();
        let wrong = format!("{}ffff", &token[..28]);
        let log = c.dir.path().join("hooks-test.log");
        crate::log::to_file(&log);
        let mut seen = Vec::new();
        for action in ["start-programs", "stop-all", "restart/nope", "profile/nope", "preflight", "explode"] {
            seen.push(c.bare(M::GET, &format!("/hook/{token}/{action}")).await.2);
            c.engine.idle().await;
        }
        seen.push(c.bare(M::GET, &format!("/hook/{wrong}/stop-all")).await.2);
        seen.push(c.call(M::GET, "/api/state", None).send().await.unwrap().text().await.unwrap());
        let logged = std::fs::read_to_string(&log).unwrap();
        // Let go of the file so the test folder can be removed.
        crate::log::to_file(std::path::Path::new("NUL"));
        assert!(logged.contains("hook start-programs") && logged.contains("hook stop-all"), "each call is logged: {logged}");
        for text in seen.iter().chain([&logged]) {
            assert!(!text.contains(&token) && !text.contains(&wrong), "{text}");
            assert!(!text.contains("/hook/"), "no address: {text}");
            assert!(!text.contains("hooks_token"), "{text}");
        }
    }

    #[tokio::test]
    async fn the_page_reads_and_renews_the_hook_addresses() {
        let c = serve().await;
        c.ok(M::POST, "/api/apps", Some(program("one"))).await;
        let old = c.token();
        let (status, h) = c.json(M::GET, "/api/hooks", None).await;
        assert_eq!(status, 200);
        assert_eq!(h, json!({
            "base": format!("http://127.0.0.1:{}/hook/{old}/", c.port),
            "actions": ["start-everything", "start-programs", "stop-all", "preflight", "restart/one", "profile/stream"],
        }));
        let (status, h) = c.json(M::POST, "/api/hooks/token", None).await;
        assert_eq!(status, 200, "{h}");
        let new = c.token();
        assert_ne!(new, old);
        assert!(new.len() == 32 && new.bytes().all(|b| b.is_ascii_hexdigit()), "{new}");
        assert_eq!(h["base"], format!("http://127.0.0.1:{}/hook/{new}/", c.port));
        assert_eq!(h["actions"][4], "restart/one");
        assert_eq!(c.json(M::GET, "/api/hooks", None).await.1["base"], h["base"]);
        // The old addresses stop working at once; the new ones work.
        assert_eq!(c.bare(M::GET, &format!("/hook/{old}/start-programs")).await.2, UNKNOWN);
        assert!(c.fake.spawned().is_empty());
        assert_eq!(c.hook(M::GET, "start-programs").await.0, 200);
        c.engine.idle().await;
        assert_eq!(c.fake.count(r"C:\T\one.exe"), 1);
        let state = c.call(M::GET, "/api/state", None).send().await.unwrap().text().await.unwrap();
        assert!(!state.contains(&new) && !state.contains(&old) && !state.contains("hooks_token"));
        // The rest of the config is untouched.
        assert_eq!(c.config().await["apps"][0]["id"], "one");
    }

    #[tokio::test]
    async fn the_stop_all_hook_closes_only_launched_programs_last_first_and_waits_its_turn() {
        let c = serve().await;
        assert_eq!(c.hook(M::GET, "stop-all").await, (200, json!({ "ok": true, "action": "stop-all", "closing": [] })), "nothing launched");
        for name in ["a", "b", "c"] {
            c.ok(M::POST, "/api/apps", Some(program(name))).await;
        }
        // c stays open after the close and has no kill_if_stuck; a closes at once; b was already running.
        c.ok(M::PUT, "/api/apps/c", Some(json!({ "close_timeout_secs": 1 }))).await;
        c.fake.on_close(r"C:\T\c.exe", crate::procs::fake::Close::Ignore);
        c.quick_close(r"C:\T\a.exe");
        let b = c.fake.add("b.exe", Some(r"C:\T\b.exe"));
        c.hook(M::GET, "start-programs").await;
        c.engine.idle().await;
        let s = c.json(M::GET, "/api/state", None).await.1;
        let apps = s["engine"]["apps"].as_array().unwrap().clone();
        assert_eq!(apps[1]["state"], "skipped");
        let (a, cc) = (apps[0]["pid"].as_u64().unwrap() as u32, apps[2]["pid"].as_u64().unwrap() as u32);
        assert_eq!(c.hook(M::GET, "stop-all").await, (200, json!({ "ok": true, "action": "stop-all", "closing": ["c", "a"] })));
        for action in ["stop-all", "start-programs", "restart/a"] {
            assert_eq!(c.hook(M::GET, action).await, (409, json!({ "error": "programs are being closed" })), "{action}");
        }
        c.engine.idle().await;
        assert_eq!(c.fake.closes(), [cc, a]);
        assert!(c.fake.kills().is_empty(), "no kill without kill_if_stuck");
        let s = c.json(M::GET, "/api/state", None).await.1;
        let st = |i: usize| (s["engine"]["apps"][i]["state"].as_str().unwrap().to_string(), s["engine"]["apps"][i]["message"].clone());
        assert_eq!((st(0), st(1), st(2)), (("stopped".into(), Value::Null), ("skipped".into(), json!("already_running")), ("running".into(), json!("still_open"))));
        use crate::procs::Os as _;
        assert!(c.fake.processes().iter().any(|p| p.pid == b));
        // During a start: busy.
        c.ok(M::POST, "/api/apps", Some(json!({ "name": "slow", "path": r"C:\T\slow.exe", "enabled": true, "wait": { "kind": "delay", "value": "3" } }))).await;
        c.ok(M::POST, "/api/apps/slow/start", None).await;
        assert_eq!(c.hook(M::GET, "stop-all").await, (409, json!({ "error": "a start is already running" })));
        c.engine.idle().await;
        assert_eq!(c.fake.closes(), [cc, a]);
    }

    #[test]
    fn same_secret_matches_only_equal_non_empty() {
        assert!(super::same_secret("abc", "abc"));
        assert!(!super::same_secret("", ""));
        assert!(!super::same_secret("abd", "abc"));
        assert!(!super::same_secret("ab", "abc"));
        assert!(!super::same_secret("abcd", "abc"));
    }

    #[tokio::test]
    async fn hooks_refuse_foreign_and_null_origins_and_send_no_cors() {
        let c = serve().await;
        c.ok(M::POST, "/api/apps", Some(program("one"))).await;
        let p = format!("{}/hook/{}/start-programs", c.url, c.token());
        for o in ["http://evil.example", "null", "http://localhost:1"] {
            assert_eq!(c.http.get(&p).header("Origin", o).send().await.unwrap().status(), 403, "{o}");
        }
        assert!(c.fake.spawned().is_empty());
        let r = c.http.get(format!("{}/api/hooks", c.url)).header("Origin", "http://evil.example").send().await.unwrap();
        assert!(r.headers().get("access-control-allow-origin").is_none());
        let r = c.http.post(format!("{}/api/hooks/token", c.url)).header("Origin", "http://evil.example").send().await.unwrap();
        assert_eq!(r.status(), 403);
    }
}
