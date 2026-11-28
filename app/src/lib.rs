//! Kosmik Stagehand backend: watches for OBS, starts the stream software in order, and serves the
//! control page. The tray app (main.rs) is a thin shell around `start`.

pub mod browse;
pub mod config;
pub mod elevated;
pub mod engine;
pub mod hotkeys;
pub mod log;
pub mod preflight;
pub mod presets;
pub mod procs;
pub mod server;

use include_dir::{Dir, include_dir};
use std::path::PathBuf;
use std::sync::Arc;

/// The control page, built into the program.
pub static PUBLIC: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/../public");

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Kosmik Voice uses 7429 and Kosmik Layouts 7430.
pub const DEFAULT_PORT: u16 = 7431;
/// What the global hotkeys can do, with their out-of-the-box keys (changeable on the page; "" = off).
pub static HOTKEYS: [hotkeys::Action; 3] = [
    hotkeys::Action { id: "start_everything", default: "Ctrl+Alt+Shift+S" },
    hotkeys::Action { id: "stop_all", default: "" },
    hotkeys::Action { id: "next_profile", default: "" },
];

pub struct Options {
    pub port: u16,
    pub data_dir: PathBuf,
    /// Serve the page from this folder instead of the built-in copy (development).
    pub public_dir: Option<PathBuf>,
    pub update_check: bool,
}

/// %APPDATA%\Kosmik Stagehand
pub fn default_data_dir() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("Kosmik Stagehand")
}

impl Options {
    /// SH_PORT, SH_DATA_DIR, SH_PUBLIC_DIR and SH_UPDATE_CHECK=0. Empty values count as unset.
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Options {
            port: var("SH_PORT").and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT),
            data_dir: var("SH_DATA_DIR").map(PathBuf::from).unwrap_or_else(default_data_dir),
            public_dir: var("SH_PUBLIC_DIR").map(PathBuf::from),
            update_check: var("SH_UPDATE_CHECK").as_deref() != Some("0"),
        }
    }
}

pub struct App {
    pub url: String,
    pub data_dir: PathBuf,
    pub server: Arc<server::ServerHandle>,
    pub hotkeys: Arc<hotkeys::Hotkeys>,
    pub config: Arc<config::Config>,
    pub engine: Arc<engine::Engine>,
}

#[derive(Debug)]
pub enum StartError {
    PortBusy(u16),
    Other(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::PortBusy(p) => write!(f, "port {p} is in use"),
            StartError::Other(m) => f.write_str(m),
        }
    }
}

/// Starts everything on the current Tokio runtime.
pub async fn start(opts: Options) -> Result<App, StartError> {
    let other = |e: std::io::Error| StartError::Other(e.to_string());
    std::fs::create_dir_all(&opts.data_dir).map_err(other)?;
    log::to_file(&opts.data_dir.join("kosmik-stagehand.log"));
    log::line(format!("Kosmik Stagehand {VERSION}, data in {}", opts.data_dir.display()));

    // Bind first: if another copy is running, stop before starting anything.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", opts.port)).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse || e.raw_os_error() == Some(10013) { StartError::PortBusy(opts.port) } else { other(e) }
    })?;
    let hotkeys = hotkeys::Hotkeys::load(&opts.data_dir, &HOTKEYS);
    let config = config::Config::load(&opts.data_dir);
    let engine = engine::Engine::new(Arc::new(procs::WinOs::default()), config.clone(), std::time::Duration::from_secs(1));
    engine.watch();
    let public = match opts.public_dir {
        Some(dir) => server::PublicFiles::Disk(dir),
        None => server::PublicFiles::Embedded(&PUBLIC),
    };
    let server = Arc::new(server::start_server(listener, server::ServerOptions { public, hotkeys: hotkeys.clone(), config: config.clone(), engine: engine.clone() }).await.map_err(other)?);
    log::line(format!("Control page: {}/", server.url));
    Ok(App { url: server.url.clone(), data_dir: opts.data_dir, server, hotkeys, config, engine })
}
