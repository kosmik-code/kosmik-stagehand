//! The launch engine: watches the process list for OBS and starts the active profile's programs one
//! after another. Each one waits for its condition; one retry at most; never a second copy; never elevated.

use crate::config::{App, Config};
use crate::log::line as log;
use crate::procs::{Os, Proc, SpawnError, folder_of};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::{Instant, sleep};

pub const OBS_EXES: [&str; 3] = ["obs64.exe", "obs32.exe", "obs.exe"];
/// How long Start everything waits for OBS to show up.
const OBS_WAIT: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq)]
pub enum StartError {
    /// A start is already running.
    Busy,
    NotFound,
    /// "<where>: <code>", like the config checks.
    Invalid(String),
}

/// Same program: the full path when Windows lets us read it, else the exe name.
pub fn is_program(p: &Proc, path: &str) -> bool {
    let norm = |s: &str| s.trim().replace('/', "\\").to_lowercase();
    let want = norm(path);
    match &p.path {
        Some(full) => norm(full) == want,
        None => want.rsplit('\\').next() == Some(p.exe.as_str()),
    }
}

/// One program's run state: "stopped" | "starting" | "running" | "failed" | "skipped" ("closing" is T4).
struct Run {
    state: &'static str,
    pid: Option<u32>,
    since_ms: u64,
    message: Option<&'static str>,
}

#[derive(Default)]
struct Inner {
    /// None until the first look.
    obs: Option<bool>,
    runs: HashMap<String, Run>,
    /// A start is running, and which step it is at ("obs" or an app id).
    busy: bool,
    step: Option<String>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn put(i: &mut Inner, id: &str, state: &'static str, pid: Option<u32>, message: Option<&'static str>) {
    let pid_text = pid.map(|p| format!(" pid {p}")).unwrap_or_default();
    log(format!("{id}: {state}{pid_text}{}", message.map(|m| format!(" ({m})")).unwrap_or_default()));
    i.runs.insert(id.to_string(), Run { state, pid, since_ms: now_ms(), message });
}

pub struct Engine {
    os: Arc<dyn Os>,
    config: Arc<Config>,
    every: Duration,
    rt: tokio::runtime::Handle,
    inner: Mutex<Inner>,
}

impl Engine {
    /// `every`: how often the process list is read (1 s in the app). Call on the Tokio runtime.
    pub fn new(os: Arc<dyn Os>, config: Arc<Config>, every: Duration) -> Arc<Engine> {
        Arc::new(Engine { os, config, every, rt: tokio::runtime::Handle::current(), inner: Mutex::new(Inner::default()) })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads the process list every `every` from now on.
    pub fn watch(self: &Arc<Self>) {
        let e = self.clone();
        self.rt.spawn(async move {
            loop {
                e.tick();
                sleep(e.every).await;
            }
        });
    }

    /// One look at the process list: OBS opened or closed, and started programs that went away.
    pub fn tick(self: &Arc<Self>) {
        let procs = self.os.processes();
        let obs = procs.iter().any(|p| OBS_EXES.contains(&p.exe.as_str()));
        let was = {
            let mut i = self.lock();
            let gone: Vec<String> = i
                .runs
                .iter()
                .filter(|(_, r)| matches!(r.state, "running" | "skipped") && r.pid.is_some_and(|pid| !procs.iter().any(|p| p.pid == pid)))
                .map(|(id, _)| id.clone())
                .collect();
            for id in gone {
                put(&mut i, &id, "stopped", None, None);
            }
            i.obs.replace(obs)
        };
        match (was, obs) {
            (None, true) => log("OBS is already open: nothing is started until it opens again, or Start is used"),
            (Some(false), true) => {
                let _ = self.start_profile("OBS opened");
            }
            (Some(true), false) => log("OBS closed"),
            _ => {}
        }
    }

    /// Takes the one start slot.
    fn begin(&self, why: &str, step: Option<&str>) -> Result<(), StartError> {
        let mut i = self.lock();
        if i.busy {
            log(format!("{why}: ignored, a start is already running"));
            return Err(StartError::Busy);
        }
        log(format!("{why}: starting"));
        i.busy = true;
        i.step = step.map(String::from);
        Ok(())
    }

    fn end(&self) {
        let mut i = self.lock();
        i.busy = false;
        i.step = None;
    }

    /// Whether OBS runs right now; also what the watcher compares with, so OBS showing up because of
    /// Start everything (or before it) is not seen later as "OBS opened".
    fn obs_now(&self) -> bool {
        let open = self.os.processes().iter().any(|p| OBS_EXES.contains(&p.exe.as_str()));
        self.lock().obs = Some(open);
        open
    }

    /// The active profile's switched-on programs, in list order.
    fn profile_apps(&self) -> Vec<App> {
        let c = self.config.get();
        let ids = c.profiles.iter().find(|p| p.id == c.active_profile).map(|p| p.apps.clone()).unwrap_or_default();
        c.apps.into_iter().filter(|a| a.enabled && ids.contains(&a.id)).collect()
    }

    /// Runs the start in the background: `one` program, or the active profile's.
    fn chain(self: &Arc<Self>, one: Option<App>) {
        let e = self.clone();
        self.rt.spawn(async move {
            let apps = one.map_or_else(|| e.profile_apps(), |a| vec![a]);
            e.run(apps).await;
            e.end();
        });
    }

    fn start_profile(self: &Arc<Self>, why: &str) -> Result<(), StartError> {
        self.begin(why, None)?;
        self.chain(None);
        Ok(())
    }

    /// The active profile's programs, without touching OBS.
    pub fn start_programs(self: &Arc<Self>) -> Result<(), StartError> {
        self.start_profile("Start the programs")
    }

    /// One program, whether or not it is in the active profile.
    pub fn start_app(self: &Arc<Self>, id: &str) -> Result<(), StartError> {
        let app = self.config.get().apps.into_iter().find(|a| a.id == id).ok_or(StartError::NotFound)?;
        if app.path.trim().is_empty() {
            return Err(StartError::Invalid(format!("app:{id}.path: required")));
        }
        self.begin(&format!("Start {id}"), Some(id))?;
        self.chain(Some(app));
        Ok(())
    }

    /// OBS first (unless it is open already), then the active profile's programs.
    pub fn start_everything(self: &Arc<Self>) -> Result<(), StartError> {
        self.begin("Start everything", Some("obs"))?;
        if self.obs_now() {
            log("OBS is open already");
            self.chain(None);
            return Ok(());
        }
        let obs = self.config.get().obs;
        if obs.path.trim().is_empty() {
            log("OBS could not be started: no OBS program set");
            self.end();
            return Err(StartError::Invalid("obs.path: required".into()));
        }
        // OBS looks for its files next to obs64.exe, so it starts in its own folder.
        if let Err(err) = self.os.spawn(&obs.path, &folder_of(&obs.path), &obs.args, false) {
            log(format!("OBS could not be started: {err:?}"));
            self.end();
            return Err(StartError::Invalid(format!("obs.path: {}", err.code())));
        }
        log("OBS started; waiting for it to open");
        let e = self.clone();
        self.rt.spawn(async move {
            let deadline = Instant::now() + OBS_WAIT;
            while !e.obs_now() {
                if Instant::now() >= deadline {
                    log("OBS didn't open within 60 s; the programs were not started");
                    return e.end();
                }
                sleep(e.every).await;
            }
            e.run(e.profile_apps()).await;
            e.end();
        });
        Ok(())
    }

    async fn run(&self, apps: Vec<App>) {
        for app in apps {
            self.lock().step = Some(app.id.clone());
            self.launch(&app).await;
        }
        log("start finished");
    }

    fn set(&self, id: &str, state: &'static str, pid: Option<u32>, message: Option<&'static str>) {
        put(&mut self.lock(), id, state, pid, message);
    }

    fn find(&self, app: &App) -> Option<u32> {
        self.os.processes().iter().find(|p| is_program(p, &app.path)).map(|p| p.pid)
    }

    /// Starts one program: skipped when it already runs, at most one retry, failed with a reason.
    async fn launch(&self, app: &App) {
        let mut why = "spawn_failed";
        for attempt in 0..2 {
            let retry = (attempt == 1).then_some("retry");
            let pid = match self.find(app) {
                Some(pid) if attempt == 0 => return self.set(&app.id, "skipped", Some(pid), Some("already_running")),
                // Still running from the first try: wait for it again, never a second copy.
                Some(pid) => pid,
                None => match self.os.spawn(&app.path, &app.cwd, &app.args, app.window == "minimized") {
                    Ok(pid) => pid,
                    // Asking again would only bring the same refusal (or a UAC prompt loop).
                    Err(SpawnError::NeedsAdmin) => return self.set(&app.id, "failed", None, Some("needs_admin")),
                    Err(err) => {
                        log(format!("{}: could not be started: {err:?}", app.id));
                        why = err.code();
                        continue;
                    }
                },
            };
            self.set(&app.id, "starting", Some(pid), retry);
            if self.wait(app).await {
                return self.set(&app.id, "running", Some(self.find(app).unwrap_or(pid)), None);
            }
            why = "timeout";
        }
        self.set(&app.id, "failed", None, Some(why));
    }

    /// True once the program's wait-for condition holds, false when its timeout runs out.
    async fn wait(&self, app: &App) -> bool {
        let w = &app.wait;
        if w.kind == "delay" {
            sleep(Duration::from_secs(w.value.trim().parse().unwrap_or(0))).await;
            return true;
        }
        let deadline = Instant::now() + Duration::from_secs(w.timeout_secs.into());
        loop {
            let ok = match w.kind.as_str() {
                "port" => self.os.port_open(w.value.trim().parse().unwrap_or(0)).await,
                "url" => self.os.url_ok(w.value.trim()).await,
                _ => self.find(app).is_some(),
            };
            if ok {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(self.every).await;
        }
    }

    /// `{running}` for the page's OBS pill.
    pub fn obs_view(&self) -> Value {
        json!({ "running": self.lock().obs.unwrap_or(false) })
    }

    /// `{apps: [{id, state, pid, since_ms, message}], chain: {running, step}}`, apps in list order.
    pub fn view(&self) -> Value {
        let apps = self.config.get().apps;
        let i = self.lock();
        let apps: Vec<Value> = apps
            .iter()
            .map(|a| match i.runs.get(&a.id) {
                Some(r) => json!({ "id": a.id, "state": r.state, "pid": r.pid, "since_ms": r.since_ms, "message": r.message }),
                None => json!({ "id": a.id, "state": "stopped", "pid": null, "since_ms": null, "message": null }),
            })
            .collect();
        json!({ "apps": apps, "chain": { "running": i.busy, "step": i.step } })
    }

    /// Waits until no start is running.
    pub async fn idle(&self) {
        while self.lock().busy {
            sleep(self.every).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::SpawnError;
    use crate::procs::fake::{FakeOs, Outcome};
    use serde_json::json;
    use tokio::time::sleep;

    const OBS: &str = r"C:\OBS\bin\64bit\obs64.exe";

    struct T {
        os: Arc<FakeOs>,
        e: Arc<Engine>,
        cfg: Arc<Config>,
        _dir: tempfile::TempDir,
    }

    fn path(id: &str) -> String {
        format!(r"C:\T\{id}.exe")
    }

    fn app(id: &str, kind: &str, value: &str, timeout_secs: u32) -> App {
        let wait = crate::config::Wait { kind: kind.into(), value: value.into(), timeout_secs };
        App { name: id.into(), path: path(id), wait, ..App::default() }
    }

    fn setup(apps: Vec<App>) -> T {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load(dir.path());
        cfg.update(|c| {
            c.obs.path = OBS.into();
            c.obs.args = vec!["--startreplaybuffer".into()];
            for a in apps {
                c.add_app(a);
            }
            Ok(())
        })
        .unwrap();
        let os = FakeOs::new();
        let e = Engine::new(os.clone(), cfg.clone(), Duration::from_secs(1));
        T { os, e, cfg, _dir: dir }
    }

    impl T {
        fn run(&self, id: &str) -> Value {
            self.e.view()["apps"].as_array().unwrap().iter().find(|a| a["id"] == id).cloned().unwrap()
        }
        fn state(&self, id: &str) -> (String, Value) {
            let r = self.run(id);
            (r["state"].as_str().unwrap().to_string(), r["message"].clone())
        }
        fn spawned_paths(&self) -> Vec<String> {
            self.os.spawned().into_iter().map(|s| s.path).collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn starts_in_order_and_each_wait_kind_holds() {
        let t = setup(vec![app("a", "process", "", 30), app("b", "port", "9100", 30), app("c", "url", "http://127.0.0.1:9200/", 30), app("d", "delay", "3", 30), app("e", "process", "", 30)]);
        t.os.script(&path("a"), vec![Outcome::Appear(Duration::from_secs(2))]);
        t.os.set_port(9100, true);
        t.os.set_url("http://127.0.0.1:9200/", true);
        t.e.start_programs().unwrap();
        assert_eq!(t.e.view()["chain"]["running"], true);
        t.e.idle().await;
        assert_eq!(t.spawned_paths(), ["a", "b", "c", "d", "e"].map(path));
        let at: Vec<u64> = t.os.spawned().iter().map(|s| s.at.as_secs()).collect();
        // b waits for a's process (2 s); c and d go at once; e after d's 3 s.
        assert_eq!(at, [0, 2, 2, 2, 5]);
        for id in ["a", "b", "c", "d", "e"] {
            assert_eq!(t.state(id), ("running".into(), Value::Null), "{id}");
            assert!(t.run(id)["pid"].is_u64() && t.run(id)["since_ms"].is_u64(), "{id}");
        }
        assert_eq!(t.e.view()["chain"], json!({ "running": false, "step": null }));
        let s = &t.os.spawned()[0];
        assert_eq!((s.cwd.as_str(), s.minimized), ("", false));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_that_times_out_is_retried_once_then_failed_and_the_chain_goes_on() {
        let t = setup(vec![app("p", "process", "", 5), app("q", "port", "9300", 5), app("r", "url", "http://127.0.0.1:9400/", 5), app("s", "delay", "0", 5)]);
        t.os.script(&path("p"), vec![Outcome::Never, Outcome::Never]);
        t.os.script(&path("r"), vec![Outcome::Never, Outcome::Never]);
        t.e.start_programs().unwrap();
        t.e.idle().await;
        for id in ["p", "q", "r"] {
            assert_eq!(t.state(id), ("failed".into(), json!("timeout")), "{id}");
        }
        assert_eq!(t.state("s").0, "running");
        // q's process kept running after the first wait, so the retry waits again instead of a second copy.
        assert_eq!(["p", "q", "r", "s"].map(|id| t.os.count(&path(id))), [2, 1, 2, 1]);
        assert_eq!(t.os.spawned().last().unwrap().at.as_secs(), 30);
    }

    #[tokio::test(start_paused = true)]
    async fn start_errors_get_one_retry_except_needs_admin() {
        let t = setup(vec![app("nf", "process", "", 5), app("nf2", "process", "", 5), app("adm", "process", "", 5), app("oth", "process", "", 5)]);
        t.os.script(&path("nf"), vec![Outcome::Fail(SpawnError::NotFound), Outcome::Fail(SpawnError::NotFound)]);
        t.os.script(&path("nf2"), vec![Outcome::Fail(SpawnError::NotFound)]);
        t.os.script(&path("adm"), vec![Outcome::Fail(SpawnError::NeedsAdmin), Outcome::Fail(SpawnError::NeedsAdmin)]);
        t.os.script(&path("oth"), vec![Outcome::Fail(SpawnError::Other("error 5".into())); 2]);
        t.e.start_programs().unwrap();
        t.e.idle().await;
        assert_eq!(t.state("nf"), ("failed".into(), json!("not_found")));
        assert_eq!(t.state("nf2"), ("running".into(), Value::Null));
        assert_eq!(t.state("adm"), ("failed".into(), json!("needs_admin")));
        assert_eq!(t.state("oth"), ("failed".into(), json!("spawn_failed")));
        assert_eq!(["nf", "nf2", "adm", "oth"].map(|id| t.os.count(&path(id))), [2, 2, 1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn running_programs_are_adopted_and_only_the_profile_starts() {
        let mut off = app("off", "process", "", 5);
        off.enabled = false;
        let t = setup(vec![app("run1", "process", "", 5), app("run2", "port", "9500", 5), app("other", "process", "", 5), off, app("out", "process", "", 5)]);
        t.cfg.update(|c| c.profile_mut("stream").map(|p| p.apps.retain(|a| a != "out"))).unwrap();
        let run1 = t.os.add("run1.exe", Some(r"c:\t\RUN1.EXE"));
        let run2 = t.os.add("run2.exe", None);
        t.os.add("other.exe", Some(r"D:\Elsewhere\other.exe"));
        t.e.start_programs().unwrap();
        t.e.idle().await;
        assert_eq!(t.state("run1"), ("skipped".into(), json!("already_running")));
        assert_eq!(t.run("run1")["pid"], run1);
        assert_eq!(t.state("run2"), ("skipped".into(), json!("already_running")));
        assert_eq!(t.run("run2")["pid"], run2);
        assert_eq!(t.state("other").0, "running");
        assert_eq!(t.state("off"), ("stopped".into(), Value::Null));
        assert_eq!(t.state("out"), ("stopped".into(), Value::Null));
        assert_eq!(t.spawned_paths(), [path("other")]);
        // Starting one program by hand doesn't make a second copy either.
        t.e.start_app("run1").unwrap();
        t.e.idle().await;
        t.e.start_app("out").unwrap();
        t.e.idle().await;
        assert_eq!(t.spawned_paths(), [path("other"), path("out")]);
        assert_eq!(t.e.start_app("nope"), Err(StartError::NotFound));
    }

    #[tokio::test(start_paused = true)]
    async fn obs_opening_starts_the_profile_once_and_programs_that_exit_stop() {
        let t = setup(vec![app("a", "process", "", 5)]);
        t.e.tick();
        t.e.tick();
        assert_eq!(t.e.obs_view(), json!({ "running": false }));
        assert!(t.os.spawned().is_empty());
        t.os.add("obs64.exe", Some(OBS));
        t.e.tick();
        t.e.idle().await;
        t.e.tick();
        t.e.tick();
        t.e.idle().await;
        assert_eq!(t.e.obs_view(), json!({ "running": true }));
        assert_eq!(t.spawned_paths(), [path("a")]);
        let pid = t.run("a")["pid"].as_u64().unwrap() as u32;
        assert_eq!(t.state("a").0, "running");
        t.os.kill(pid);
        t.e.tick();
        assert_eq!(t.state("a"), ("stopped".into(), Value::Null));
        sleep(Duration::from_secs(5)).await;
        t.e.tick();
        assert_eq!(t.os.count(&path("a")), 1, "no crash restart in T3");
    }

    #[tokio::test(start_paused = true)]
    async fn obs_already_open_when_stagehand_starts_does_not_start_anything() {
        let t = setup(vec![app("a", "process", "", 5)]);
        t.os.add("obs64.exe", Some(OBS));
        t.e.watch();
        sleep(Duration::from_secs(5)).await;
        assert_eq!(t.e.obs_view(), json!({ "running": true }));
        assert!(t.os.spawned().is_empty());
        // Start everything with OBS open starts only the programs.
        t.e.start_everything().unwrap();
        t.e.idle().await;
        assert_eq!(t.spawned_paths(), [path("a")]);
    }

    #[tokio::test(start_paused = true)]
    async fn start_everything_opens_obs_in_its_folder_then_the_programs_once() {
        let t = setup(vec![app("a", "process", "", 5)]);
        t.os.script(OBS, vec![Outcome::Appear(Duration::from_secs(3))]);
        t.e.watch();
        sleep(Duration::from_millis(1500)).await;
        t.e.start_everything().unwrap();
        assert_eq!(t.e.view()["chain"], json!({ "running": true, "step": "obs" }));
        assert_eq!(t.e.start_programs(), Err(StartError::Busy));
        t.e.idle().await;
        sleep(Duration::from_secs(5)).await;
        let s = t.os.spawned();
        assert_eq!(t.spawned_paths(), [OBS.to_string(), path("a")]);
        assert_eq!((s[0].cwd.as_str(), s[0].args.clone(), s[0].minimized), (r"C:\OBS\bin\64bit", vec!["--startreplaybuffer".to_string()], false));
        assert!(s[1].at >= s[0].at + Duration::from_secs(3), "{s:?}");
        assert_eq!(t.state("a").0, "running");
        assert_eq!(t.e.obs_view(), json!({ "running": true }));
    }

    #[tokio::test(start_paused = true)]
    async fn start_everything_needs_an_obs_path() {
        let t = setup(vec![app("a", "process", "", 5)]);
        t.cfg.update(|c| Ok(c.obs.path.clear())).unwrap();
        assert_eq!(t.e.start_everything(), Err(StartError::Invalid("obs.path: required".into())));
        assert_eq!(t.e.view()["chain"]["running"], false);
        t.os.script(OBS, vec![Outcome::Fail(SpawnError::NotFound)]);
        t.cfg.update(|c| Ok(c.obs.path = OBS.into())).unwrap();
        assert_eq!(t.e.start_everything(), Err(StartError::Invalid("obs.path: not_found".into())));
        assert_eq!(t.e.view()["chain"]["running"], false);
        assert_eq!(t.spawned_paths(), [OBS]);
    }
}
