//! Ready-made entries for the stream tools Stagehand knows. A preset is only a starting point: its
//! install paths are looked up (read-only) and never assumed; portable tools have none to look up.

use crate::config::{App, Wait};
use serde_json::{Value, json};
use std::path::Path;

pub struct Preset {
    pub key: &'static str,
    pub name: &'static str,
    pub exe: &'static str,
    /// What it's started with: the Kosmik apps take --autostart, so starting them opens no browser tab.
    pub args: &'static [&'static str],
    pub open_url: &'static str,
    /// Where an installer usually puts it; %VAR% is an environment variable.
    pub candidates: &'static [&'static str],
}

pub static PRESETS: [Preset; 5] = [
    Preset { key: "streamerbot", name: "Streamer.bot", exe: "Streamer.bot.exe", args: &[], open_url: "", candidates: &[] },
    Preset { key: "speakerbot", name: "Speaker.bot", exe: "Speaker.bot.exe", args: &[], open_url: "", candidates: &[] },
    Preset {
        key: "kosmik-voice",
        name: "Kosmik Voice",
        exe: "kosmik-voice.exe",
        args: &["--autostart"],
        open_url: "http://127.0.0.1:7429/editor/",
        candidates: &[r"%LOCALAPPDATA%\Kosmik Voice\kosmik-voice.exe"],
    },
    Preset {
        key: "kosmik-layouts",
        name: "Kosmik Layouts",
        exe: "kosmik-layouts.exe",
        args: &["--autostart"],
        open_url: "http://127.0.0.1:7430/",
        candidates: &[r"%LOCALAPPDATA%\Kosmik Layouts\kosmik-layouts.exe"],
    },
    Preset {
        key: "streamlinkr",
        name: "StreamLinkr",
        exe: "streamlinkr-desktop.exe",
        args: &[],
        open_url: "",
        candidates: &[r"%ProgramFiles%\StreamLinkr-Desktop\streamlinkr-desktop.exe", r"%LOCALAPPDATA%\Programs\StreamLinkr-Desktop\streamlinkr-desktop.exe"],
    },
];

pub fn find(key: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.key == key)
}

/// The first candidate that exists, with %VAR% filled in; a candidate whose variable is unset is skipped.
pub fn resolve(candidates: &[&str], env: impl Fn(&str) -> Option<String>, exists: impl Fn(&Path) -> bool) -> Option<String> {
    candidates.iter().filter_map(|c| expand(c, &env)).find(|p| exists(Path::new(p)))
}

/// "%LOCALAPPDATA%\X" -> "C:\Users\me\AppData\Local\X"; None when a variable is unset or empty.
fn expand(template: &str, env: &impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut out = String::new();
    let mut parts = template.split('%');
    out.push_str(parts.next()?);
    while let Some(var) = parts.next() {
        out.push_str(&env(var).filter(|v| !v.is_empty())?);
        out.push_str(parts.next()?);
    }
    Some(out)
}

impl Preset {
    pub fn wait(&self) -> Wait {
        Wait::default()
    }

    pub fn found_path(&self) -> Option<String> {
        resolve(self.candidates, |v| std::env::var(v).ok(), Path::is_file)
    }

    /// A new entry from this preset; it starts switched off when the program was not found.
    pub fn to_app(&self, found: Option<String>) -> App {
        let path = found.unwrap_or_default();
        App { name: self.name.into(), enabled: !path.is_empty(), path, args: self.args.iter().map(|a| a.to_string()).collect(), wait: self.wait(), open_url: self.open_url.into(), ..App::default() }
    }

    pub fn view(&self) -> Value {
        json!({ "key": self.key, "name": self.name, "exe": self.exe, "args": self.args, "found_path": self.found_path(), "wait": self.wait(), "open_url": self.open_url })
    }
}

pub fn view_all() -> Value {
    Value::Array(PRESETS.iter().map(Preset::view).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_first_existing_candidate() {
        let env = |v: &str| (v == "LOCALAPPDATA").then(|| r"C:\Users\me\AppData\Local".to_string());
        let c = [r"%ProgramFiles%\A\a.exe", r"%LOCALAPPDATA%\B\b.exe", r"%LOCALAPPDATA%\C\c.exe"];
        let found = resolve(&c, env, |p| p.to_string_lossy().ends_with(r"\b.exe") || p.to_string_lossy().ends_with(r"\c.exe"));
        assert_eq!(found.as_deref(), Some(r"C:\Users\me\AppData\Local\B\b.exe"));
        assert_eq!(resolve(&c, env, |_| false), None);
        assert_eq!(resolve(&[], env, |_| true), None);
    }

    #[test]
    fn preset_entries_start_off_unless_found() {
        let voice = find("kosmik-voice").unwrap();
        let off = voice.to_app(None);
        assert_eq!((off.name.as_str(), off.path.as_str(), off.enabled), ("Kosmik Voice", "", false));
        assert_eq!(off.open_url, "http://127.0.0.1:7429/editor/");
        assert_eq!(off.args, ["--autostart"], "no editor tab each time it starts");
        assert!(find("streamerbot").unwrap().to_app(None).args.is_empty());
        assert_eq!(off.wait.kind, "process");
        let on = voice.to_app(Some(r"C:\v\kosmik-voice.exe".into()));
        assert_eq!((on.path.as_str(), on.enabled), (r"C:\v\kosmik-voice.exe", true));
        assert_eq!(find("kosmik-layouts").unwrap().open_url, "http://127.0.0.1:7430/");
        assert!(find("streamerbot").unwrap().candidates.is_empty() && find("speakerbot").unwrap().candidates.is_empty());
        assert!(find("nope").is_none());
    }
}
