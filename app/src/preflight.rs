//! The pre-flight check (S12): looks at OBS, its WebSocket, Discord, free disk space, the internet and
//! the active profile's programs. Read-only: it never starts, closes or changes anything, and of
//! OBS's files it only reads (never writes).
//!
//! Each item is `{id, status: "pass"|"warn"|"fail", reason: <code>, detail?}`; the page turns the
//! code into words. Of the OBS WebSocket settings only `server_enabled` and `server_port` are taken:
//! the password in the same file is never kept, returned or logged.

use crate::config::{App, Preflight};
use crate::engine::{OBS_EXES, is_program};
use crate::log::line as log;
use crate::procs::{Os, Proc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout, timeout_at};

pub const DISCORD_EXES: [&str; 3] = ["discord.exe", "discordptb.exe", "discordcanary.exe"];
/// What OBS uses when its config file names no port.
const WS_DEFAULT_PORT: u16 = 4455;
const WS_TIMEOUT: Duration = Duration::from_secs(1);
/// Each DNS lookup and each internet connect.
const NET_TIMEOUT: Duration = Duration::from_secs(3);
/// A drive that doesn't answer in this time (a sleeping network drive) counts as unreadable.
const DISK_TIMEOUT: Duration = Duration::from_secs(3);
/// No check runs longer than this, and they run side by side: a whole run takes about 5 s at most.
const RUN_LIMIT: Duration = Duration::from_millis(4500);
const GIB: u64 = 1024 * 1024 * 1024;
/// Two well-known hosts: one by name (needs DNS), one by address (doesn't).
const NET_HOST: &str = "twitch.tv";
const NET_IP: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443);

#[derive(Clone, Debug, Serialize)]
pub struct Item {
    pub id: &'static str,
    pub status: &'static str,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

fn item(id: &'static str, status: &'static str, reason: &'static str, detail: Option<Value>) -> Item {
    Item { id, status, reason, detail }
}

/// The only two fields read from obs-websocket's config.json. Every other field (the password among
/// them) is skipped by the parser and never stored.
#[derive(Deserialize)]
struct WsConfig {
    server_enabled: Option<bool>,
    server_port: Option<u16>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Runs every check, side by side, and answers `{ran_at_ms, items}`. `apps`: the active profile's
/// switched-on programs (the engine's list). Starts, closes and writes nothing.
pub async fn run(os: Arc<dyn Os>, settings: Preflight, apps: Vec<App>) -> Value {
    let list = os.clone();
    let looks = async {
        let (procs, startup) = tokio::task::spawn_blocking(move || (list.processes(), list.startup_programs())).await.unwrap_or_default();
        let obs_open = procs.iter().any(|p| OBS_EXES.contains(&p.exe.as_str()));
        let ws = websocket(&*os, obs_open).await;
        (procs, startup, obs_open, ws)
    };
    let ((procs, startup, obs_open, ws), disk, net) = tokio::join!(looks, disk(os.clone(), &settings), internet(&*os));
    let mut items = vec![
        if obs_open { item("obs_running", "pass", "obs_open", None) } else { item("obs_running", "warn", "obs_closed", None) },
        ws,
        discord(&procs),
        disk,
        net,
    ];
    items.extend(programs(&procs, &apps, &startup));
    let count = |s: &str| items.iter().filter(|i| i.status == s).count();
    let notes: Vec<String> = items.iter().filter(|i| i.status != "pass").map(|i| format!("{}: {}", i.id, i.reason)).collect();
    let notes = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join(", ")) };
    log(format!("Pre-flight check: {} pass, {} warn, {} fail{notes}", count("pass"), count("warn"), count("fail")));
    json!({ "ran_at_ms": now_ms(), "items": items })
}

fn discord(procs: &[Proc]) -> Item {
    if procs.iter().any(|p| DISCORD_EXES.contains(&p.exe.as_str())) {
        item("discord", "pass", "discord_open", None)
    } else {
        item("discord", "warn", "discord_closed", None)
    }
}

/// One item per program; running by the engine's rule (full path when readable, else the exe name).
/// A program that also starts with Windows by itself (`startup`) is a warning: Stagehand then finds
/// it already open, so it never closes it when OBS closes.
fn programs(procs: &[Proc], apps: &[App], startup: &[String]) -> Vec<Item> {
    if apps.is_empty() {
        return vec![item("programs", "pass", "no_programs", None)];
    }
    apps.iter()
        .map(|a| {
            let detail = Some(json!({ "app": a.id, "name": a.name }));
            if startup.iter().any(|s| crate::procs::same_path(s, &a.path)) {
                item("programs", "warn", "starts_with_windows", detail)
            } else if procs.iter().any(|p| is_program(p, &a.path)) {
                item("programs", "pass", "running", detail)
            } else {
                item("programs", "warn", "not_running", detail)
            }
        })
        .collect()
}

/// (enabled, port) from obs-websocket's config.json; None when it is missing or can't be read.
fn ws_settings(os: &dyn Os) -> Option<(bool, u16)> {
    let path = os.obs_config_dir()?.join(r"plugin_config\obs-websocket\config.json");
    let bytes = std::fs::read(path).ok()?;
    // Parse errors are never shown or logged: they could quote the file.
    let ws: WsConfig = serde_json::from_slice(&bytes).ok()?;
    Some((ws.server_enabled?, ws.server_port.unwrap_or(WS_DEFAULT_PORT)))
}

async fn websocket(os: &dyn Os, obs_open: bool) -> Item {
    let Some((enabled, port)) = ws_settings(os) else { return item("obs_websocket", "warn", "ws_unknown", None) };
    let detail = Some(json!({ "port": port }));
    if !enabled {
        return item("obs_websocket", "fail", "ws_disabled", detail);
    }
    if !obs_open {
        return item("obs_websocket", "warn", "ws_obs_closed", detail);
    }
    if os.connect(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port), WS_TIMEOUT).await {
        item("obs_websocket", "pass", "ws_ok", detail)
    } else {
        item("obs_websocket", "fail", "ws_not_answering", detail)
    }
}

/// "d", "D:", "d:\\Videos" -> "D:"; None without a drive letter (a network folder, a relative path).
fn drive_of(path: &str) -> Option<String> {
    let path = path.trim();
    let mut chars = path.chars();
    let letter = chars.next().filter(char::is_ascii_alphabetic)?;
    let rest = chars.as_str();
    (rest.is_empty() || rest == ":" || rest.starts_with(":\\") || rest.starts_with(":/")).then(|| format!("{}:", letter.to_ascii_uppercase()))
}

fn read_text(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).trim_start_matches('\u{feff}').to_string())
}

/// `key` in `[section]` of an INI text.
fn ini_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name.trim().eq_ignore_ascii_case(section);
        } else if inside && let Some((k, v)) = line.split_once('=') && k.trim().eq_ignore_ascii_case(key) {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// The drive OBS records to: the active profile from global.ini [Basic] (OBS 31 and later keep it in
/// user.ini), then its basic.ini: [Output] Mode=Simple -> [SimpleOutput] FilePath, Advanced ->
/// [AdvOut] RecFilePath. Only read.
fn obs_recording_drive(dir: &Path) -> Option<String> {
    let profile = ["global.ini", "user.ini"].iter().filter_map(|f| read_text(&dir.join(f))).find_map(|t| {
        ini_value(&t, "Basic", "ProfileDir").or_else(|| ini_value(&t, "Basic", "Profile")).filter(|p| !p.is_empty())
    })?;
    if profile.contains(['\\', '/']) || profile == ".." {
        return None;
    }
    let basic = read_text(&dir.join("basic").join("profiles").join(&profile).join("basic.ini"))?;
    let mode = ini_value(&basic, "Output", "Mode").unwrap_or_default();
    let path = if mode.eq_ignore_ascii_case("Advanced") { ini_value(&basic, "AdvOut", "RecFilePath") } else { ini_value(&basic, "SimpleOutput", "FilePath") }?;
    drive_of(&path)
}

async fn disk(os: Arc<dyn Os>, settings: &Preflight) -> Item {
    let min = settings.min_free_gb;
    let (drive, shown, source) = match settings.drive.trim() {
        "" => match os.obs_config_dir().and_then(|d| obs_recording_drive(&d)) {
            Some(d) => (Some(d.clone()), d, "obs"),
            None => (Some("C:".to_string()), "C:".to_string(), "default"),
        },
        set => (drive_of(set), drive_of(set).unwrap_or_else(|| set.to_string()), "setting"),
    };
    let free = match drive {
        Some(d) => {
            let root = format!("{d}\\");
            let reader = os.clone();
            timeout(DISK_TIMEOUT, tokio::task::spawn_blocking(move || reader.disk_free(&root))).await.ok().and_then(Result::ok).flatten()
        }
        None => None,
    };
    let Some(free) = free else {
        return item("disk", "warn", "drive_unknown", Some(json!({ "drive": shown, "min_free_gb": min, "source": source })));
    };
    let min_bytes = u64::from(min) * GIB;
    let free_gb = (free as f64 / GIB as f64 * 10.0).round() / 10.0;
    let detail = Some(json!({ "drive": shown, "free_gb": free_gb, "min_free_gb": min, "source": source }));
    match () {
        _ if free < min_bytes => item("disk", "fail", "low_space", detail),
        _ if free < min_bytes * 2 => item("disk", "warn", "space_getting_low", detail),
        _ => item("disk", "pass", "space_ok", detail),
    }
}

/// Either host takes a TCP connection on 443: online. Only the address one: DNS is the problem.
async fn internet(os: &dyn Os) -> Item {
    let deadline = Instant::now() + RUN_LIMIT;
    let by_name = async {
        let addrs = os.resolve(NET_HOST, 443, NET_TIMEOUT).await;
        let connect = async {
            for a in addrs.iter().take(2) {
                if os.connect(*a, NET_TIMEOUT).await {
                    return true;
                }
            }
            false
        };
        let ok = !addrs.is_empty() && timeout_at(deadline, connect).await.unwrap_or(false);
        (!addrs.is_empty(), ok)
    };
    let by_ip = async { timeout_at(deadline, os.connect(NET_IP, NET_TIMEOUT)).await.unwrap_or(false) };
    let ((resolved, by_name), by_ip) = tokio::join!(async { timeout_at(deadline, by_name).await.unwrap_or((false, false)) }, by_ip);
    match () {
        _ if by_name || (by_ip && resolved) => item("internet", "pass", "online", None),
        _ if by_ip => item("internet", "warn", "dns_problem", None),
        _ => item("internet", "fail", "offline", None),
    }
}

#[cfg(test)]
mod tests {
    use crate::server::tests::{Ctx, serve};
    use reqwest::Method as M;
    use serde_json::{Value, json};
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};

    const GIB: u64 = 1024 * 1024 * 1024;
    const SECRET: &str = "SECRET-DO-NOT-LEAK";
    const TWITCH: &str = "203.0.113.7:443";
    const CLOUDFLARE: &str = "1.1.1.1:443";

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn ws_config(enabled: bool, port: u16) -> String {
        json!({ "alerts_enabled": false, "auth_required": true, "first_load": false, "server_enabled": enabled, "server_password": SECRET, "server_port": port }).to_string()
    }

    /// A fake %APPDATA%\obs-studio: `files` are (path inside it, contents).
    fn obs_folder(c: &Ctx, files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (rel, text) in files {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        c.fake.set_obs_dir(dir.path());
        dir
    }

    const WS_JSON: &str = r"plugin_config\obs-websocket\config.json";

    /// Everything fine: OBS with its WebSocket on 4455, Discord, 500 GB free on C:, internet.
    async fn healthy() -> (Ctx, tempfile::TempDir) {
        let c = serve().await;
        c.fake.add("obs64.exe", Some(r"C:\Program Files\obs-studio\bin\64bit\obs64.exe"));
        c.fake.add("discord.exe", Some(r"C:\Users\me\AppData\Local\Discord\app-1.0\Discord.exe"));
        let dir = obs_folder(&c, &[(WS_JSON, &ws_config(true, 4455))]);
        c.fake.set_reachable(addr("127.0.0.1:4455"), true);
        c.fake.set_disk(r"C:\", 500 * GIB);
        c.fake.set_dns("twitch.tv", &[addr(TWITCH)]);
        c.fake.set_reachable(addr(TWITCH), true);
        c.fake.set_reachable(addr(CLOUDFLARE), true);
        (c, dir)
    }

    async fn run(c: &Ctx) -> Value {
        let (status, v) = c.json(M::POST, "/api/preflight", None).await;
        assert_eq!(status, 200, "{v}");
        v
    }

    fn item<'a>(v: &'a Value, id: &str) -> &'a Value {
        v["items"].as_array().unwrap_or_else(|| panic!("no items: {v}")).iter().find(|i| i["id"] == id).unwrap_or_else(|| panic!("no {id} in {v}"))
    }

    /// (status, reason) of one item.
    fn outcome(v: &Value, id: &str) -> (String, String) {
        let i = item(v, id);
        (i["status"].as_str().unwrap_or("").to_string(), i["reason"].as_str().unwrap_or("").to_string())
    }

    fn is(v: &Value, id: &str, status: &str, reason: &str) {
        assert_eq!(outcome(v, id), (status.to_string(), reason.to_string()), "{id}: {}", item(v, id));
    }

    // ------------------------------------------------------------ the whole run

    #[tokio::test]
    async fn all_good_lists_every_check_in_order_and_the_state_keeps_the_last_run() {
        let (c, _obs) = healthy().await;
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert!(s.as_object().unwrap().contains_key("preflight") && s["preflight"].is_null(), "{s}");
        let v = run(&c).await;
        let ids: Vec<&str> = v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["obs_running", "obs_websocket", "discord", "disk", "internet", "programs"]);
        assert!(v["items"].as_array().unwrap().iter().all(|i| i["status"] == "pass"), "{v}");
        assert!(v["ran_at_ms"].as_u64().is_some_and(|ms| ms > 1_700_000_000_000), "{v}");
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert_eq!(s["preflight"], v);
    }

    #[tokio::test]
    async fn the_run_needs_a_same_origin_request() {
        let (c, _obs) = healthy().await;
        let r = reqwest::Client::new().post(format!("{}/api/preflight", c.url)).header("Origin", "http://evil.example").send().await.unwrap();
        assert_eq!(r.status(), 403);
        let s = c.json(M::GET, "/api/state", None).await.1;
        assert!(s.as_object().unwrap().contains_key("preflight") && s["preflight"].is_null(), "nothing ran: {s}");
        assert_eq!(c.json(M::GET, "/api/preflight", None).await.0, 404);
    }

    // ------------------------------------------------------------ obs_running

    #[tokio::test]
    async fn obs_running_passes_when_an_obs_process_runs() {
        let c = serve().await;
        c.fake.add("obs.exe", None);
        is(&run(&c).await, "obs_running", "pass", "obs_open");
    }

    #[tokio::test]
    async fn obs_running_warns_obs_closed() {
        let c = serve().await;
        is(&run(&c).await, "obs_running", "warn", "obs_closed");
    }

    // ------------------------------------------------------------ obs_websocket

    #[tokio::test]
    async fn obs_websocket_passes_when_its_port_answers() {
        let (c, _obs) = healthy().await;
        let _obs = obs_folder(&c, &[(WS_JSON, &ws_config(true, 4460))]);
        c.fake.set_reachable(addr("127.0.0.1:4460"), true);
        let v = run(&c).await;
        is(&v, "obs_websocket", "pass", "ws_ok");
        assert_eq!(item(&v, "obs_websocket")["detail"], json!({ "port": 4460 }));
    }

    #[tokio::test]
    async fn obs_websocket_warns_unknown_when_its_config_is_missing_or_unreadable() {
        let c = serve().await;
        c.fake.add("obs64.exe", None);
        is(&run(&c).await, "obs_websocket", "warn", "ws_unknown");
        let _obs = obs_folder(&c, &[]);
        is(&run(&c).await, "obs_websocket", "warn", "ws_unknown");
        let _obs = obs_folder(&c, &[(WS_JSON, "{ not json")]);
        is(&run(&c).await, "obs_websocket", "warn", "ws_unknown");
    }

    #[tokio::test]
    async fn obs_websocket_fails_when_the_server_is_disabled() {
        let (c, _obs) = healthy().await;
        let _obs = obs_folder(&c, &[(WS_JSON, &ws_config(false, 4455))]);
        is(&run(&c).await, "obs_websocket", "fail", "ws_disabled");
    }

    #[tokio::test]
    async fn obs_websocket_fails_when_obs_runs_and_the_port_does_not_answer() {
        let (c, _obs) = healthy().await;
        c.fake.set_reachable(addr("127.0.0.1:4455"), false);
        let v = run(&c).await;
        is(&v, "obs_websocket", "fail", "ws_not_answering");
        assert_eq!(item(&v, "obs_websocket")["detail"], json!({ "port": 4455 }));
    }

    #[tokio::test]
    async fn obs_websocket_warns_when_enabled_but_obs_is_closed() {
        let c = serve().await;
        let _obs = obs_folder(&c, &[(WS_JSON, &ws_config(true, 4455))]);
        c.fake.set_reachable(addr("127.0.0.1:4455"), true);
        is(&run(&c).await, "obs_websocket", "warn", "ws_obs_closed");
    }

    // ------------------------------------------------------------ discord

    #[tokio::test]
    async fn discord_passes_for_each_discord_build() {
        for exe in ["discord.exe", "discordptb.exe", "discordcanary.exe"] {
            let c = serve().await;
            c.fake.add(exe, None);
            is(&run(&c).await, "discord", "pass", "discord_open");
        }
    }

    #[tokio::test]
    async fn discord_warns_discord_closed() {
        let c = serve().await;
        c.fake.add("discordbot-helper.exe", None);
        is(&run(&c).await, "discord", "warn", "discord_closed");
    }

    // ------------------------------------------------------------ disk

    #[tokio::test]
    async fn disk_uses_the_drive_from_the_settings() {
        let (c, _obs) = healthy().await;
        c.json(M::PUT, "/api/settings", Some(json!({ "preflight": { "drive": "d:", "min_free_gb": 20 } }))).await;
        c.fake.set_disk(r"D:\", 120 * GIB + GIB / 2);
        let v = run(&c).await;
        is(&v, "disk", "pass", "space_ok");
        assert_eq!(item(&v, "disk")["detail"], json!({ "drive": "D:", "free_gb": 120.5, "min_free_gb": 20, "source": "setting" }));
    }

    #[tokio::test]
    async fn disk_follows_obs_simple_output_and_warns_space_getting_low() {
        let (c, _obs) = healthy().await;
        let _obs = obs_folder(&c, &[
            ("global.ini", "\u{feff}[General]\nPre19Defaults=false\n\n[Basic]\nProfile=My Show\nSceneCollection=Main\n"),
            (r"basic\profiles\My Show\basic.ini", "[General]\nName=My Show\n\n[Output]\nMode=Simple\n\n[SimpleOutput]\nFilePath=E:\\Videos\n\n[AdvOut]\nRecFilePath=F:\\Rec\n"),
        ]);
        c.fake.set_disk(r"E:\", 30 * GIB);
        let v = run(&c).await;
        is(&v, "disk", "warn", "space_getting_low");
        assert_eq!(item(&v, "disk")["detail"], json!({ "drive": "E:", "free_gb": 30.0, "min_free_gb": 20, "source": "obs" }));
    }

    #[tokio::test]
    async fn disk_follows_obs_advanced_output_and_fails_low_space() {
        let (c, _obs) = healthy().await;
        let _obs = obs_folder(&c, &[
            ("global.ini", "[Basic]\nProfile=Stream (main)\nProfileDir=Stream_main\n"),
            (r"basic\profiles\Stream_main\basic.ini", "[Output]\nMode=Advanced\n[SimpleOutput]\nFilePath=E:\\Videos\n[AdvOut]\nRecFilePath=f:/Rec\n"),
        ]);
        c.fake.set_disk(r"F:\", 10 * GIB);
        let v = run(&c).await;
        is(&v, "disk", "fail", "low_space");
        assert_eq!(item(&v, "disk")["detail"], json!({ "drive": "F:", "free_gb": 10.0, "min_free_gb": 20, "source": "obs" }));
    }

    #[tokio::test]
    async fn disk_falls_back_to_c_when_the_obs_recording_folder_is_unknown() {
        let (c, _obs) = healthy().await;
        let v = run(&c).await;
        is(&v, "disk", "pass", "space_ok");
        assert_eq!(item(&v, "disk")["detail"], json!({ "drive": "C:", "free_gb": 500.0, "min_free_gb": 20, "source": "default" }));
        // A network folder has no drive letter: C: as well.
        let _obs = obs_folder(&c, &[("global.ini", "[Basic]\nProfileDir=Net\n"), (r"basic\profiles\Net\basic.ini", "[Output]\nMode=Simple\n[SimpleOutput]\nFilePath=\\\\nas\\rec\n")]);
        assert_eq!(item(&run(&c).await, "disk")["detail"]["source"], "default");
    }

    #[tokio::test]
    async fn disk_limits_below_the_minimum_fail_below_twice_it_warn() {
        let (c, _obs) = healthy().await;
        for (free, want) in [(20 * GIB - GIB / 10, ("fail", "low_space")), (20 * GIB, ("warn", "space_getting_low")), (40 * GIB - 1, ("warn", "space_getting_low")), (40 * GIB, ("pass", "space_ok"))] {
            c.fake.set_disk(r"C:\", free);
            let v = run(&c).await;
            assert_eq!(outcome(&v, "disk"), (want.0.to_string(), want.1.to_string()), "{free}: {}", item(&v, "disk"));
        }
        // No minimum: never low.
        c.json(M::PUT, "/api/settings", Some(json!({ "preflight": { "min_free_gb": 0 } }))).await;
        c.fake.set_disk(r"C:\", 0);
        is(&run(&c).await, "disk", "pass", "space_ok");
    }

    #[tokio::test]
    async fn disk_warns_drive_unknown_when_the_drive_cannot_be_read() {
        let (c, _obs) = healthy().await;
        c.json(M::PUT, "/api/settings", Some(json!({ "preflight": { "drive": "Q:" } }))).await;
        let v = run(&c).await;
        is(&v, "disk", "warn", "drive_unknown");
        assert_eq!(item(&v, "disk")["detail"], json!({ "drive": "Q:", "min_free_gb": 20, "source": "setting" }));
        c.json(M::PUT, "/api/settings", Some(json!({ "preflight": { "drive": "?" } }))).await;
        is(&run(&c).await, "disk", "warn", "drive_unknown");
    }

    // ------------------------------------------------------------ internet

    #[tokio::test]
    async fn internet_passes_when_either_host_connects() {
        let (c, _obs) = healthy().await;
        is(&run(&c).await, "internet", "pass", "online");
        c.fake.set_reachable(addr(TWITCH), false);
        is(&run(&c).await, "internet", "pass", "online");
        c.fake.set_reachable(addr(TWITCH), true);
        c.fake.set_reachable(addr(CLOUDFLARE), false);
        is(&run(&c).await, "internet", "pass", "online");
    }

    #[tokio::test]
    async fn internet_warns_dns_problem_when_only_the_address_connects() {
        let (c, _obs) = healthy().await;
        c.fake.set_dns("twitch.tv", &[]);
        is(&run(&c).await, "internet", "warn", "dns_problem");
    }

    #[tokio::test]
    async fn internet_fails_offline_when_both_fail() {
        let (c, _obs) = healthy().await;
        c.fake.set_reachable(addr(TWITCH), false);
        c.fake.set_reachable(addr(CLOUDFLARE), false);
        is(&run(&c).await, "internet", "fail", "offline");
        c.fake.set_dns("twitch.tv", &[]);
        is(&run(&c).await, "internet", "fail", "offline");
    }

    // ------------------------------------------------------------ programs

    async fn add_app(c: &Ctx, name: &str) -> String {
        let path = format!(r"C:\Tools\{name}.exe");
        let (status, s) = c.json(M::POST, "/api/apps", Some(json!({ "name": name, "path": path }))).await;
        assert_eq!(status, 200, "{s}");
        path
    }

    fn program_items(v: &Value) -> Vec<Value> {
        v["items"].as_array().unwrap().iter().filter(|i| i["id"] == "programs").cloned().collect()
    }

    #[tokio::test]
    async fn programs_pass_when_each_enabled_program_of_the_active_profile_runs() {
        let (c, _obs) = healthy().await;
        let one = add_app(&c, "One").await;
        let two = add_app(&c, "Two").await;
        c.fake.add("one.exe", Some(&one));
        c.fake.add("two.exe", Some(&two));
        let items = program_items(&run(&c).await);
        assert_eq!(items, [
            json!({ "id": "programs", "status": "pass", "reason": "running", "detail": { "app": "one", "name": "One" } }),
            json!({ "id": "programs", "status": "pass", "reason": "running", "detail": { "app": "two", "name": "Two" } }),
        ]);
    }

    #[tokio::test]
    async fn programs_warn_not_running_and_skip_switched_off_or_other_profile_ones() {
        let (c, _obs) = healthy().await;
        let one = add_app(&c, "One").await;
        add_app(&c, "Two").await;
        add_app(&c, "Off").await;
        c.json(M::PUT, "/api/apps/off", Some(json!({ "enabled": false }))).await;
        c.fake.add("one.exe", Some(&one));
        // Same exe name in another folder is not that program (the engine's rule).
        c.fake.add("two.exe", Some(r"D:\Elsewhere\Two.exe"));
        let items = program_items(&run(&c).await);
        assert_eq!(items, [
            json!({ "id": "programs", "status": "pass", "reason": "running", "detail": { "app": "one", "name": "One" } }),
            json!({ "id": "programs", "status": "warn", "reason": "not_running", "detail": { "app": "two", "name": "Two" } }),
        ]);
        // A profile without them: nothing of theirs is checked.
        c.json(M::POST, "/api/profiles", Some(json!({ "name": "Empty" }))).await;
        c.json(M::POST, "/api/profiles/active", Some(json!({ "id": "empty" }))).await;
        assert_eq!(program_items(&run(&c).await), [json!({ "id": "programs", "status": "pass", "reason": "no_programs" })]);
    }

    #[tokio::test]
    async fn programs_that_start_with_windows_by_themselves_are_a_warning() {
        let (c, _obs) = healthy().await;
        let one = add_app(&c, "One").await;
        let two = add_app(&c, "Two").await;
        c.fake.add("one.exe", Some(&one));
        c.fake.set_startup(&[&one.to_uppercase(), r"D:\Elsewhere\two.exe"]);
        let items = program_items(&run(&c).await);
        assert_eq!(items, [
            json!({ "id": "programs", "status": "warn", "reason": "starts_with_windows", "detail": { "app": "one", "name": "One" } }),
            json!({ "id": "programs", "status": "warn", "reason": "not_running", "detail": { "app": "two", "name": "Two" } }),
        ]);
        let _ = two;
    }

    #[tokio::test]
    async fn programs_pass_no_programs_when_the_profile_starts_none() {
        let (c, _obs) = healthy().await;
        assert_eq!(program_items(&run(&c).await), [json!({ "id": "programs", "status": "pass", "reason": "no_programs" })]);
    }

    // ------------------------------------------------------------ privacy and read-only

    #[tokio::test]
    async fn the_websocket_password_never_reaches_the_answer_the_state_or_the_log() {
        let (c, _obs) = healthy().await;
        let log = c.dir.path().join("preflight-test.log");
        crate::log::to_file(&log);
        let mut seen = Vec::new();
        for setup in [true, false] {
            // Answering, then not answering (each outcome builds its own item).
            c.fake.set_reachable(addr("127.0.0.1:4455"), setup);
            let r = c.call(M::POST, "/api/preflight", None).send().await.unwrap();
            assert_eq!(r.status(), 200);
            seen.push(r.text().await.unwrap());
            seen.push(c.call(M::GET, "/api/state", None).send().await.unwrap().text().await.unwrap());
        }
        let logged = std::fs::read_to_string(&log).unwrap();
        // Let go of the file so the test folder can be removed.
        crate::log::to_file(Path::new("NUL"));
        assert!(logged.contains("Pre-flight"), "the run is logged: {logged}");
        for text in seen.iter().chain([&logged]) {
            assert!(!text.contains(SECRET), "{text}");
            assert!(!text.contains("server_password") && !text.contains("auth_required"), "{text}");
        }
    }

    /// Every file under `dir`, with its bytes and last-change time.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>, std::time::SystemTime)> {
        let mut out = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    todo.push(p);
                } else {
                    let modified = std::fs::metadata(&p).unwrap().modified().unwrap();
                    out.push((p.clone(), std::fs::read(&p).unwrap(), modified));
                }
            }
        }
        out.sort();
        out
    }

    #[tokio::test]
    async fn a_run_changes_no_obs_file_and_starts_or_closes_nothing() {
        let (c, _old) = healthy().await;
        let path = add_app(&c, "Tool").await;
        let obs = obs_folder(&c, &[
            (WS_JSON, &ws_config(true, 4455)),
            ("global.ini", "[Basic]\nProfileDir=Main\n"),
            (r"basic\profiles\Main\basic.ini", "[Output]\nMode=Simple\n[SimpleOutput]\nFilePath=C:\\Videos\n"),
        ]);
        let before = snapshot(obs.path());
        let config = std::fs::read(c.dir.path().join("config.json")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let v = run(&c).await;
        is(&v, "obs_websocket", "pass", "ws_ok");
        is(&v, "programs", "warn", "not_running");
        assert_eq!(snapshot(obs.path()), before);
        assert_eq!(std::fs::read(c.dir.path().join("config.json")).unwrap(), config);
        assert!(c.fake.spawned().is_empty() && c.fake.count(&path) == 0, "nothing started");
        assert!(c.fake.closes().is_empty() && c.fake.kills().is_empty(), "nothing closed");
    }
}
