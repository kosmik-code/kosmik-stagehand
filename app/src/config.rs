//! The saved setup: which programs start and in which order, the profiles, and the OBS and pre-flight
//! settings, kept in config.json in the data folder. Every change is checked first, then written
//! (`.tmp` + rename), then swapped in, so a rejected change leaves the file and memory as they were.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

pub const MAX_APPS: usize = 30;
pub const MAX_PROFILES: usize = 10;
pub const MAX_NAME: usize = 60;
pub const DEFAULT_OBS_PATH: &str = r"C:\Program Files\obs-studio\bin\64bit\obs64.exe";

/// What has to hold before the next program starts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wait {
    /// "process" | "port" | "url" | "delay"
    pub kind: String,
    /// Port number, URL or seconds; ignored for "process".
    pub value: String,
    pub timeout_secs: u32,
}

impl Default for Wait {
    fn default() -> Self {
        Wait { kind: "process".into(), value: String::new(), timeout_secs: 30 }
    }
}

/// One program of the startup list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct App {
    pub id: String,
    pub name: String,
    pub path: String,
    /// "" = the program's folder.
    pub cwd: String,
    pub args: Vec<String>,
    /// "normal" | "minimized" | "hidden" (see `procs::Window`)
    pub window: String,
    pub run_as_admin: bool,
    pub enabled: bool,
    pub wait: Wait,
    /// "default" (the global setting) | "leave" | "close"
    pub on_obs_close: String,
    pub close_timeout_secs: u32,
    pub kill_if_stuck: bool,
    pub restart_on_crash: bool,
    /// "" = none (e.g. the Kosmik Voice editor).
    pub open_url: String,
}

impl Default for App {
    fn default() -> Self {
        App {
            id: String::new(),
            name: String::new(),
            path: String::new(),
            cwd: String::new(),
            args: Vec::new(),
            window: "normal".into(),
            run_as_admin: false,
            enabled: true,
            wait: Wait::default(),
            on_obs_close: "default".into(),
            close_timeout_secs: 10,
            kill_if_stuck: false,
            restart_on_crash: false,
            open_url: String::new(),
        }
    }
}

/// A named startup list; the order comes from `apps`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub apps: Vec<String>,
    /// Web pages opened in the default browser once its programs have started (a stream dashboard,
    /// the chat pop-out). http(s) only.
    pub pages: Vec<String>,
}

pub const MAX_PAGES: usize = 10;
const MAX_URL: usize = 2000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Obs {
    pub path: String,
    pub args: Vec<String>,
    /// "leave" | "close" | "ask"
    pub on_close: String,
}

impl Default for Obs {
    fn default() -> Self {
        let path = if Path::new(DEFAULT_OBS_PATH).is_file() { DEFAULT_OBS_PATH.to_string() } else { String::new() };
        Obs { path, args: Vec::new(), on_close: "leave".into() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preflight {
    pub min_free_gb: u32,
    /// "" = the drive of the OBS recordings if known, else C:.
    pub drive: String,
}

impl Default for Preflight {
    fn default() -> Self {
        Preflight { min_free_gb: 20, drive: String::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigData {
    /// In start order.
    pub apps: Vec<App>,
    pub profiles: Vec<Profile>,
    pub active_profile: String,
    pub obs: Obs,
    pub preflight: Preflight,
    /// Secret for the HTTP hooks (T7); never shown on the page.
    pub hooks_token: String,
}

impl Default for ConfigData {
    fn default() -> Self {
        ConfigData {
            apps: Vec::new(),
            profiles: vec![Profile { id: "stream".into(), name: "Stream".into(), ..Profile::default() }],
            active_profile: "stream".into(),
            obs: Obs::default(),
            preflight: Preflight::default(),
            hooks_token: String::new(),
        }
    }
}

/// Why a change was not made. Invalid holds "<where>: <code>" strings, e.g. "app:obs.name: required".
#[derive(Debug, PartialEq)]
pub enum ChangeError {
    NotFound(&'static str),
    Invalid(Vec<String>),
    Io(String),
}

/// Lowercase letters, digits and dashes, 40 at most: every app and profile id.
pub fn is_slug(s: &str) -> bool {
    s.len() <= 40
        && s.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// "Streamer.bot" -> "streamer-bot"; `fallback` when nothing usable is left.
pub fn slugify(name: &str, fallback: &str) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(36);
    let out = out.trim_end_matches('-');
    if out.is_empty() { fallback.to_string() } else { out.to_string() }
}

/// `base`, or `base-2`, `base-3`... whichever is not taken yet.
fn unique_id<'a>(base: String, taken: impl Iterator<Item = &'a str> + Clone) -> String {
    let free = |id: &str| !taken.clone().any(|t| t == id);
    if free(&base) {
        return base;
    }
    (2..).map(|n| format!("{base}-{n}")).find(|id| free(id)).unwrap_or(base)
}

fn is_http_url(s: &str) -> bool {
    ["http://", "https://"].iter().any(|p| s.len() > p.len() && s.is_char_boundary(p.len()) && s[..p.len()].eq_ignore_ascii_case(p))
}

fn check_name(errs: &mut Vec<String>, at: &str, name: &str) {
    if name.trim().is_empty() {
        errs.push(format!("{at}.name: required"));
    } else if name.chars().count() > MAX_NAME {
        errs.push(format!("{at}.name: too_long"));
    }
}

fn check_app(errs: &mut Vec<String>, a: &App) {
    let at = format!("app:{}", a.id);
    let mut err = |field: &str, code: &str| errs.push(format!("{at}.{field}: {code}"));
    if !is_slug(&a.id) {
        err("id", "invalid_slug");
    }
    if a.enabled && a.path.trim().is_empty() {
        err("path", "required");
    }
    if a.run_as_admin && !a.path.trim().is_empty() {
        let path = Path::new(a.path.trim());
        if !path.is_absolute() || !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
            err("path", "admin_exe_required");
        }
    }
    if !["normal", "minimized", "hidden"].contains(&a.window.as_str()) {
        err("window", "invalid_choice");
    }
    let number = |min: u32, max: u32| match a.wait.value.trim().parse::<u32>() {
        Err(_) => Some("not_a_number"),
        Ok(n) if n < min || n > max => Some("out_of_range"),
        Ok(_) => None,
    };
    let value = match a.wait.kind.as_str() {
        "process" => None,
        "port" => number(1, 65535),
        "delay" => number(0, 600),
        "url" => (!is_http_url(a.wait.value.trim())).then_some("invalid_url"),
        _ => {
            err("wait.kind", "invalid_choice");
            None
        }
    };
    if let Some(code) = value {
        err("wait.value", code);
    }
    if !(1..=600).contains(&a.wait.timeout_secs) {
        err("wait.timeout_secs", "out_of_range");
    }
    if !(1..=120).contains(&a.close_timeout_secs) {
        err("close_timeout_secs", "out_of_range");
    }
    if !["default", "leave", "close"].contains(&a.on_obs_close.as_str()) {
        err("on_obs_close", "invalid_choice");
    }
    if !a.open_url.is_empty() && !is_http_url(&a.open_url) {
        err("open_url", "invalid_url");
    }
    check_name(errs, &at, &a.name);
}

/// A new secret for the hook addresses: a random UUID v4 as 32 hex digits.
pub fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

impl ConfigData {
    /// The out-of-the-box setup, with a new hooks token.
    pub fn fresh() -> Self {
        ConfigData { hooks_token: new_token(), ..ConfigData::default() }
    }

    /// Every problem, as "<where>: <code>"; empty = fine.
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if self.apps.len() > MAX_APPS {
            errs.push("apps: too_many".into());
        }
        for (i, a) in self.apps.iter().enumerate() {
            check_app(&mut errs, a);
            if self.apps[..i].iter().any(|b| b.id == a.id) {
                errs.push(format!("app:{}.id: duplicate", a.id));
            }
        }
        if self.profiles.is_empty() {
            errs.push("profiles: required".into());
        }
        if self.profiles.len() > MAX_PROFILES {
            errs.push("profiles: too_many".into());
        }
        for (i, p) in self.profiles.iter().enumerate() {
            let at = format!("profile:{}", p.id);
            if !is_slug(&p.id) {
                errs.push(format!("{at}.id: invalid_slug"));
            }
            if self.profiles[..i].iter().any(|q| q.id == p.id) {
                errs.push(format!("{at}.id: duplicate"));
            }
            check_name(&mut errs, &at, &p.name);
            if p.apps.iter().any(|id| !self.apps.iter().any(|a| a.id == *id)) {
                errs.push(format!("{at}.apps: unknown_app"));
            }
            if p.pages.len() > MAX_PAGES {
                errs.push(format!("{at}.pages: too_many"));
            }
            if p.pages.iter().any(|u| !is_http_url(u) || u.len() > MAX_URL || u.chars().any(|c| c.is_whitespace() || c.is_control())) {
                errs.push(format!("{at}.pages: invalid_url"));
            }
        }
        if !self.profiles.iter().any(|p| p.id == self.active_profile) {
            errs.push("active_profile: unknown_profile".into());
        }
        if !["leave", "close", "ask"].contains(&self.obs.on_close.as_str()) {
            errs.push("obs.on_close: invalid_choice".into());
        }
        if self.preflight.min_free_gb > 10000 {
            errs.push("preflight.min_free_gb: out_of_range".into());
        }
        errs
    }

    /// Appends the program with a fresh id made from its name, and adds it to the active profile.
    pub fn add_app(&mut self, mut app: App) -> String {
        app.id = unique_id(slugify(&app.name, "app"), self.apps.iter().map(|a| a.id.as_str()));
        let id = app.id.clone();
        self.apps.push(app);
        let active = self.active_profile.clone();
        if let Ok(p) = self.profile_mut(&active) {
            p.apps.push(id.clone());
        }
        id
    }

    pub fn app(&self, id: &str) -> Result<&App, ChangeError> {
        self.apps.iter().find(|a| a.id == id).ok_or(ChangeError::NotFound("app"))
    }

    pub fn app_mut(&mut self, id: &str) -> Result<&mut App, ChangeError> {
        self.apps.iter_mut().find(|a| a.id == id).ok_or(ChangeError::NotFound("app"))
    }

    /// Removes the program from the list and from every profile.
    pub fn remove_app(&mut self, id: &str) -> Result<(), ChangeError> {
        let i = self.apps.iter().position(|a| a.id == id).ok_or(ChangeError::NotFound("app"))?;
        self.apps.remove(i);
        for p in &mut self.profiles {
            p.apps.retain(|a| a != id);
        }
        Ok(())
    }

    /// Moves the program to position `to` (past the end = last).
    pub fn move_app(&mut self, id: &str, to: usize) -> Result<(), ChangeError> {
        let i = self.apps.iter().position(|a| a.id == id).ok_or(ChangeError::NotFound("app"))?;
        let app = self.apps.remove(i);
        self.apps.insert(to.min(self.apps.len()), app);
        Ok(())
    }

    /// A new, empty profile; returns its id.
    pub fn add_profile(&mut self, name: &str) -> String {
        let id = unique_id(slugify(name, "profile"), self.profiles.iter().map(|p| p.id.as_str()));
        self.profiles.push(Profile { id: id.clone(), name: name.to_string(), ..Profile::default() });
        id
    }

    pub fn profile_mut(&mut self, id: &str) -> Result<&mut Profile, ChangeError> {
        self.profiles.iter_mut().find(|p| p.id == id).ok_or(ChangeError::NotFound("profile"))
    }

    /// Deleting the active profile makes the first remaining one active; the last one stays.
    pub fn remove_profile(&mut self, id: &str) -> Result<(), ChangeError> {
        let i = self.profiles.iter().position(|p| p.id == id).ok_or(ChangeError::NotFound("profile"))?;
        if self.profiles.len() == 1 {
            return Err(ChangeError::Invalid(vec!["profiles: last_profile".into()]));
        }
        self.profiles.remove(i);
        if self.active_profile == id {
            self.active_profile = self.profiles[0].id.clone();
        }
        Ok(())
    }

    pub fn set_active(&mut self, id: &str) -> Result<(), ChangeError> {
        if !self.profiles.iter().any(|p| p.id == id) {
            return Err(ChangeError::NotFound("profile"));
        }
        self.active_profile = id.to_string();
        Ok(())
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn write_atomic(file: &Path, data: &ConfigData) -> std::io::Result<()> {
    let tmp = file.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(data).map_err(std::io::Error::other)? + "\n";
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, file)
}

/// The config store: one copy in memory, the file on disk, and a revision others can watch.
pub struct Config {
    file: PathBuf,
    data: Mutex<ConfigData>,
    revision: watch::Sender<u64>,
}

impl Config {
    /// Reads config.json. Missing = defaults; unreadable JSON, or a setup that fails the checks =
    /// moved aside as config.broken-<ms>.json, and defaults. A new setup is saved at once so the
    /// hooks token stays the same from then on.
    pub fn load(dir: &Path) -> Arc<Config> {
        let file = dir.join("config.json");
        let (mut data, mut save) = match std::fs::read(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (ConfigData::fresh(), true),
            Err(e) => {
                crate::log::line(format!("config.json could not be read ({e}); using the defaults for now"));
                (ConfigData::fresh(), false)
            }
            Ok(bytes) => {
                let parsed = serde_json::from_slice::<ConfigData>(&bytes).map_err(|e| e.to_string()).and_then(|d| match d.validate() {
                    errs if errs.is_empty() => Ok(d),
                    errs => Err(errs.join(", ")),
                });
                match parsed {
                    Ok(d) => (d, false),
                    Err(why) => {
                        let aside = dir.join(format!("config.broken-{}.json", now_ms()));
                        match std::fs::rename(&file, &aside) {
                            Ok(()) => crate::log::line(format!("config.json is broken ({why}); moved aside as {} and started with the defaults", aside.display())),
                            Err(e) => crate::log::line(format!("config.json is broken ({why}) and could not be moved aside ({e}); started with the defaults")),
                        }
                        (ConfigData::fresh(), true)
                    }
                }
            }
        };
        if data.hooks_token.is_empty() {
            data.hooks_token = ConfigData::fresh().hooks_token;
            save = true;
        }
        if save && let Err(e) = write_atomic(&file, &data) {
            crate::log::line(format!("config.json could not be saved: {e}"));
        }
        Arc::new(Config { file, data: Mutex::new(data), revision: watch::channel(0).0 })
    }

    pub fn get(&self) -> ConfigData {
        self.data.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// What the page sees: everything but the hooks token.
    pub fn view(&self) -> Value {
        let mut v = serde_json::to_value(self.get()).unwrap_or(Value::Null);
        if let Some(o) = v.as_object_mut() {
            o.remove("hooks_token");
        }
        v
    }

    /// Makes the profile after the active one active (after the last one, the first), and saves.
    /// The id of the one now active.
    pub fn next_profile(&self) -> Result<String, ChangeError> {
        self.update(|c| {
            let at = c.profiles.iter().position(|p| p.id == c.active_profile).unwrap_or(0);
            let next = c.profiles.get((at + 1) % c.profiles.len().max(1)).map(|p| p.id.clone()).ok_or(ChangeError::NotFound("profile"))?;
            c.set_active(&next)?;
            Ok(next)
        })
    }

    /// Bumped after every saved change.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    /// Applies `f` to a copy, checks it, writes it, and only then makes it the current config.
    pub fn update<T>(&self, f: impl FnOnce(&mut ConfigData) -> Result<T, ChangeError>) -> Result<T, ChangeError> {
        let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = data.clone();
        let out = f(&mut next)?;
        let errs = next.validate();
        if !errs.is_empty() {
            return Err(ChangeError::Invalid(errs));
        }
        write_atomic(&self.file, &next).map_err(|e| ChangeError::Io(e.to_string()))?;
        *data = next;
        drop(data);
        self.revision.send_modify(|n| *n += 1);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, name: &str) -> App {
        App { id: id.into(), name: name.into(), path: r"C:\x\y.exe".into(), ..App::default() }
    }

    fn broken_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("config.broken-"))
            .collect()
    }

    #[test]
    fn missing_file_gives_defaults_and_a_kept_token() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(dir.path());
        let d = c.get();
        assert!(d.apps.is_empty());
        assert_eq!(d.profiles, vec![Profile { id: "stream".into(), name: "Stream".into(), ..Profile::default() }]);
        assert_eq!(d.active_profile, "stream");
        assert_eq!(d.obs.on_close, "leave");
        let obs = if Path::new(DEFAULT_OBS_PATH).is_file() { DEFAULT_OBS_PATH } else { "" };
        assert_eq!(d.obs.path, obs);
        assert_eq!(d.preflight, Preflight { min_free_gb: 20, drive: String::new() });
        assert!(d.hooks_token.len() >= 32, "token: {:?}", d.hooks_token);
        assert!(dir.path().join("config.json").is_file());
        assert_eq!(Config::load(dir.path()).get().hooks_token, d.hooks_token);
        assert!(c.view().get("hooks_token").is_none());
    }

    #[test]
    fn broken_file_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), "{ not json").unwrap();
        let c = Config::load(dir.path());
        assert_eq!(c.get().profiles[0].id, "stream");
        assert!(c.get().apps.is_empty());
        let moved = broken_files(dir.path());
        assert_eq!(moved.len(), 1);
        assert_eq!(std::fs::read_to_string(&moved[0]).unwrap(), "{ not json");
        let saved: ConfigData = serde_json::from_str(&std::fs::read_to_string(dir.path().join("config.json")).unwrap()).unwrap();
        assert_eq!(saved, c.get());
    }

    #[test]
    fn rejected_change_leaves_file_memory_and_revision_alone() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(dir.path());
        let rev = c.subscribe();
        c.update(|d| Ok(d.add_app(app("", "Streamer.bot")))).unwrap();
        assert_eq!(*rev.borrow(), 1);
        let file = dir.path().join("config.json");
        let (bytes, before) = (std::fs::read(&file).unwrap(), c.get());
        let cases: Vec<(Box<dyn Fn(&mut ConfigData)>, &str)> = vec![
            (Box::new(|d| d.apps.push(app("streamer-bot", "Again"))), "app:streamer-bot.id: duplicate"),
            (Box::new(|d| d.apps.push(app("Bad Id", "X"))), "app:Bad Id.id: invalid_slug"),
            (Box::new(|d| d.profiles.push(Profile { id: "stream".into(), name: "Dup".into(), ..Profile::default() })), "profile:stream.id: duplicate"),
            (Box::new(|d| d.profiles.push(Profile { id: "-x".into(), name: "X".into(), ..Profile::default() })), "profile:-x.id: invalid_slug"),
            (Box::new(|d| d.profiles[0].pages = vec!["file:///C:/x.html".into()]), "profile:stream.pages: invalid_url"),
            (Box::new(|d| d.profiles[0].pages = vec!["https://a b".into()]), "profile:stream.pages: invalid_url"),
            (Box::new(|d| d.profiles[0].pages = vec!["https://x.tv/".into(); 11]), "profile:stream.pages: too_many"),
            (Box::new(|d| d.active_profile = "nope".into()), "active_profile: unknown_profile"),
            (Box::new(|d| d.profiles.clear()), "profiles: required"),
        ];
        for (f, want) in cases {
            match c.update(|d| {
                f(d);
                Ok(())
            }) {
                Err(ChangeError::Invalid(errs)) => assert!(errs.iter().any(|e| e == want), "{want}: {errs:?}"),
                other => panic!("{want}: {other:?}"),
            }
            assert_eq!(std::fs::read(&file).unwrap(), bytes, "{want}");
            assert_eq!(c.get(), before, "{want}");
            assert_eq!(*rev.borrow(), 1, "{want}");
        }
    }

    #[test]
    fn next_profile_goes_round_and_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(dir.path());
        assert_eq!(c.next_profile(), Ok("stream".to_string()), "one profile: it stays");
        c.update(|d| Ok((d.add_profile("Recording only"), d.add_profile("Testing")))).unwrap();
        let rev = c.subscribe();
        let seen: Vec<String> = (0..4).map(|_| c.next_profile().unwrap()).collect();
        assert_eq!(seen, ["recording-only", "testing", "stream", "recording-only"]);
        assert_eq!(c.get().active_profile, "recording-only");
        assert!(rev.has_changed().unwrap());
        let saved: ConfigData = serde_json::from_str(&std::fs::read_to_string(dir.path().join("config.json")).unwrap()).unwrap();
        assert_eq!(saved.active_profile, "recording-only");
        let token = c.get().hooks_token;
        assert_eq!(saved.hooks_token, token, "the hooks token is kept");
    }

    #[test]
    fn ids_are_slugs_made_unique() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(dir.path());
        let a = c.update(|d| Ok(d.add_app(app("ignored", "Streamer.bot")))).unwrap();
        let b = c.update(|d| Ok(d.add_app(app("", "Streamer.bot")))).unwrap();
        let x = c.update(|d| Ok(d.add_app(app("", "  ¡¡ !! ")))).unwrap();
        assert_eq!((a.as_str(), b.as_str(), x.as_str()), ("streamer-bot", "streamer-bot-2", "app"));
        let p = c.update(|d| Ok(d.add_profile("Stream"))).unwrap();
        assert_eq!(p, "stream-2");
        assert_eq!(c.get().profiles[0].apps, vec!["streamer-bot", "streamer-bot-2", "app"]);
        let saved: ConfigData = serde_json::from_str(&std::fs::read_to_string(dir.path().join("config.json")).unwrap()).unwrap();
        assert_eq!(saved, c.get());
    }
}
