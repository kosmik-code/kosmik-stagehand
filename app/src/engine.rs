//! The launch engine: watches the process list for OBS and starts the active profile's programs one
//! after another. Each one waits for its condition and avoids opening a second copy.
//!
//! When OBS closes, the programs Stagehand itself started in that OBS session are left, closed or asked
//! about (per program, else the general setting), last started first. A close is always the polite
//! one: WM_CLOSE (the window's X), then the question Windows asks programs at sign-out, which tray
//! programs answer by quitting. A force-kill happens only for a program with kill_if_stuck, only
//! for its own tracked pid, after its close timeout. Quitting Stagehand closes nothing.

use crate::config::{App, Config};
use crate::log::line as log;
use crate::procs::{Os, Proc, SpawnError, Window, folder_of, same_path};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::{Instant, sleep};

pub const OBS_EXES: [&str; 3] = ["obs64.exe", "obs32.exe", "obs.exe"];
/// How long a program gets to close from its X before it is asked the way Windows asks at sign-out
/// (at most half its close timeout).
const CLOSE_GRACE: Duration = Duration::from_secs(3);
/// How long Start everything waits for OBS to show up.
const OBS_WAIT: Duration = Duration::from_secs(60);
/// Crash restarts per program per OBS session.
const MAX_RESTARTS: u32 = 3;

#[derive(Debug, PartialEq)]
pub enum StartError {
    /// A start is already running.
    Busy,
    NotFound,
    /// "<where>: <code>", like the config checks.
    Invalid(String),
    /// Programs are being closed.
    Closing,
    /// Close / restart: the program has no running process Stagehand knows of.
    NotRunning,
    ForceUnavailable,
    /// An answer with no close question open.
    NoPrompt,
}

/// Shows the "close the programs?" tray notification (best effort; set by the tray app).
pub type Notifier = Arc<dyn Fn() + Send + Sync>;

/// Same program: the full path when Windows lets us read it, else the exe name.
pub fn is_program(p: &Proc, path: &str) -> bool {
    match &p.path {
        Some(full) => same_path(full, path),
        None => path.trim().rsplit(['\\', '/']).next().is_some_and(|exe| exe.to_lowercase() == p.exe),
    }
}

/// One program's run state: "stopped" | "starting" | "running" | "failed" | "skipped" | "closing".
struct Run {
    state: &'static str,
    pid: Option<u32>,
    since_ms: u64,
    message: Option<&'static str>,
    /// `Inner::seq` when it was set: a process list taken before this can't undo it.
    seq: u64,
}

#[derive(Default)]
struct Inner {
    /// None until the first look.
    obs: Option<bool>,
    runs: HashMap<String, Run>,
    /// A start is running, and which step it is at ("obs" or an app id).
    busy: bool,
    step: Option<String>,
    /// Why the last start ended early, or a tray Start everything was refused; cleared by the next start.
    message: Option<&'static str>,
    /// OBS opened while a start was running: the profile runs once that start ends (one at most).
    pending: bool,
    /// Start everything is waiting for OBS: OBS opening is its own doing, not a trigger.
    obs_wait: bool,
    /// Goes up with every change and every process list taken, so their order is known.
    seq: u64,
    /// The ticket of the process list `obs` comes from.
    obs_seq: u64,
    /// The start slot is held by a close (Close, Restart, or OBS closing), not a start.
    closing: bool,
    /// Goes up each time OBS opens: a new OBS session.
    session: u64,
    /// Programs Stagehand itself started in this OBS session (adopted ones never are): the only ones
    /// OBS closing may close, and the only ones restarted after a crash.
    launched: HashSet<String>,
    /// Programs Stagehand asked to close: their exit is no crash. Until they are started again.
    asked: HashSet<String>,
    /// Crash restarts in this OBS session, per program.
    restarts: HashMap<String, u32>,
    /// "Ask me": what would be closed, until it is answered or OBS opens again.
    prompt: Option<Prompt>,
    /// The next time OBS opens, the programs are not started (once; a test session). Not saved.
    skip_next: bool,
}

struct Prompt {
    /// In closing order.
    ids: Vec<String>,
    since_ms: u64,
}

impl Inner {
    /// Takes the start slot (also when a queued run takes it over).
    fn take_slot(&mut self, step: Option<&str>, obs_wait: bool) {
        self.busy = true;
        self.closing = false;
        self.step = step.map(String::from);
        self.message = None;
        self.obs_wait = obs_wait;
    }

    /// Takes the slot for closing programs (`chain.message` is a start's and stays).
    fn take_close_slot(&mut self) {
        self.busy = true;
        self.closing = true;
        self.step = None;
    }

    /// Why the slot can't be had right now.
    fn busy_err(&self) -> Option<StartError> {
        self.busy.then(|| if self.closing { StartError::Closing } else { StartError::Busy })
    }

    /// The live pid Stagehand knows for a program it could close (running, adopted, or failed but alive).
    fn tracked(&self, id: &str) -> Option<u32> {
        self.runs.get(id).filter(|r| matches!(r.state, "running" | "skipped" | "failed")).and_then(|r| r.pid)
    }

    /// The programs Stagehand started in this OBS session that still run, last started first: what
    /// OBS closing may close, and what Stop all closes.
    fn ours_last_first<'a>(&self, apps: &'a [App]) -> Vec<&'a App> {
        apps.iter().rev().filter(|a| self.launched.contains(&a.id) && self.tracked(&a.id).is_some()).collect()
    }

    /// Marks a program closing, and its coming exit as asked for. Its tracked pid, if it has one.
    fn mark_closing(&mut self, id: &str) -> Option<u32> {
        let pid = self.tracked(id)?;
        self.asked.insert(id.to_string());
        put(self, id, "closing", Some(pid), None);
        Some(pid)
    }

    /// What a process list taken with `ticket` says about OBS, unless a newer one already said it.
    /// The value before, when it was taken.
    fn record_obs(&mut self, ticket: u64, open: bool) -> Option<Option<bool>> {
        if ticket <= self.obs_seq {
            return None;
        }
        self.obs_seq = ticket;
        let was = self.obs.replace(open);
        if open && was != Some(true) {
            // A new OBS session: nothing started before it is Stagehand's to close or restart.
            self.session += 1;
            self.launched.clear();
            self.asked.clear();
            self.restarts.clear();
            if self.prompt.take().is_some() {
                log("OBS opened again before the close question was answered: nothing was closed");
            }
        }
        Some(was)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn put(i: &mut Inner, id: &str, state: &'static str, pid: Option<u32>, message: Option<&'static str>) {
    let pid_text = pid.map(|p| format!(" pid {p}")).unwrap_or_default();
    log(format!("{id}: {state}{pid_text}{}", message.map(|m| format!(" ({m})")).unwrap_or_default()));
    i.seq += 1;
    let seq = i.seq;
    i.runs.insert(id.to_string(), Run { state, pid, since_ms: now_ms(), message, seq });
    if pid.is_none() {
        // Nothing of it runs anymore: if it shows up again, Stagehand didn't start that one.
        i.launched.remove(id);
    }
}

fn is_obs(p: &Proc) -> bool {
    OBS_EXES.contains(&p.exe.as_str())
}

/// The `chain.message` code for a refused Start everything.
fn refusal(e: &StartError) -> &'static str {
    match e {
        StartError::Busy => "busy",
        StartError::Closing => "closing",
        StartError::Invalid(s) if s.ends_with(": required") => "obs_path_required",
        StartError::Invalid(s) if s.ends_with(": not_found") => "obs_not_found",
        StartError::Invalid(s) if s.ends_with(": needs_admin") => "obs_needs_admin",
        _ => "obs_spawn_failed",
    }
}

pub struct Engine {
    os: Arc<dyn Os>,
    config: Arc<Config>,
    every: Duration,
    rt: tokio::runtime::Handle,
    inner: Mutex<Inner>,
    notifier: Mutex<Option<Notifier>>,
}

impl Engine {
    /// `every`: how often the process list is read (1 s in the app). Call on the Tokio runtime.
    pub fn new(os: Arc<dyn Os>, config: Arc<Config>, every: Duration) -> Arc<Engine> {
        Arc::new(Engine { os, config, every, rt: tokio::runtime::Handle::current(), inner: Mutex::new(Inner::default()), notifier: Mutex::new(None) })
    }

    /// What shows the "close the programs?" tray notification when OBS closes with "ask me".
    pub fn set_notifier(&self, f: Notifier) {
        *self.notifier.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// The saved setup (programs, profiles, hooks token), for the tray and the page.
    pub fn config(&self) -> Arc<Config> {
        self.config.clone()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads the process list every `every` from now on.
    pub fn watch(self: &Arc<Self>) {
        let e = self.clone();
        self.rt.spawn(async move {
            loop {
                e.tick().await;
                sleep(e.every).await;
            }
        });
    }

    /// A number for a process list about to be taken: changes made after it are newer than the list.
    fn ticket(&self) -> u64 {
        let mut i = self.lock();
        i.seq += 1;
        i.seq
    }

    /// One look at the process list: OBS opened or closed, and started programs that went away.
    /// A program counts as gone only when its pid is gone, no process runs its program file, and (for
    /// port / URL waits) its condition no longer holds: a launcher may hand off to another process.
    /// The look never undoes a change made after it was taken (a start marking a program running, or
    /// Start everything seeing OBS open).
    /// A program Stagehand started with restart_on_crash that exits by itself while OBS stays open is
    /// started again, 3 times per OBS session at most (then failed "crash_limit"). Stagehand can't tell a
    /// crash from the user closing it by hand: both count, which is why it is opt-in.
    pub async fn tick(self: &Arc<Self>) {
        let ticket = self.ticket();
        let procs = self.os.processes();
        let apps = self.config.get().apps;
        let alive = |pid: Option<u32>| pid.is_some_and(|pid| procs.iter().any(|p| p.pid == pid));
        let mut maybe_gone = Vec::new();
        {
            let mut i = self.lock();
            let Inner { runs, launched, .. } = &mut *i;
            for (id, r) in runs.iter_mut() {
                let watched = matches!(r.state, "running" | "skipped") || (r.state == "failed" && r.pid.is_some());
                if !watched || r.seq >= ticket || alive(r.pid) {
                    continue;
                }
                let app = apps.iter().find(|a| a.id == *id);
                if let Some(p) = app.and_then(|a| procs.iter().find(|p| is_program(p, &a.path))) {
                    log(format!("{id}: now pid {}", p.pid));
                    r.pid = Some(p.pid);
                    if matches!(r.message, Some("still_open" | "no_window" | "close_access_denied" | "force_failed")) {
                        r.message = None;
                    }
                    // Another process than the one Stagehand started: adopted, never Stagehand's to
                    // close on OBS closing or to restart after a crash.
                    if launched.remove(id) {
                        log(format!("{id}: pid {} is not the copy Stagehand started; it counts as adopted", p.pid));
                    }
                    continue;
                }
                maybe_gone.push((id.clone(), app.map(|a| a.wait.clone())));
            }
        }
        let mut answering = Vec::new();
        for (id, wait) in maybe_gone {
            let holds = match wait {
                Some(w) if w.kind == "port" => self.os.port_open(w.value.trim().parse().unwrap_or(0)).await,
                Some(w) if w.kind == "url" => self.os.url_ok(w.value.trim()).await,
                _ => false,
            };
            answering.push((id, holds));
        }
        let obs = procs.iter().any(is_obs);
        let mut crashed = Vec::new();
        let was = {
            let mut i = self.lock();
            for (id, holds) in answering {
                match i.runs.get_mut(&id) {
                    // Changed since the look: the newer state stands.
                    Some(r) if r.seq >= ticket => {}
                    // Its port or page still answers: still running, with no live pid to show.
                    Some(r) if holds => r.pid = None,
                    Some(_) => {
                        // OBS open in this look and the one before: it exited while OBS was running.
                        let restart = obs && i.obs == Some(true) && i.launched.contains(&id) && !i.asked.contains(&id);
                        match apps.iter().find(|a| a.id == id && a.restart_on_crash).filter(|_| restart) {
                            Some(a) => {
                                let n = i.restarts.entry(id.clone()).or_insert(0);
                                if *n >= MAX_RESTARTS {
                                    log(format!("{id}: exited again while OBS is open; it was restarted {MAX_RESTARTS} times in this OBS session already, so it stays closed"));
                                    put(&mut i, &id, "failed", None, Some("crash_limit"));
                                } else {
                                    *n += 1;
                                    log(format!("{id}: exited while OBS is open; restarting it ({n} of {MAX_RESTARTS} in this OBS session)"));
                                    put(&mut i, &id, "stopped", None, None);
                                    crashed.push(a.clone());
                                }
                            }
                            None => put(&mut i, &id, "stopped", None, None),
                        }
                    }
                    None => {}
                }
            }
            i.record_obs(ticket, obs)
        };
        for app in crashed {
            self.crash_restart(app);
        }
        // None: a newer look already said whether OBS runs.
        match (was, obs) {
            (Some(None), true) => log("OBS is already open: nothing is started until it opens again, or Start is used"),
            (Some(Some(false)), true) => self.obs_opened(),
            (Some(Some(true)), false) => self.obs_closed(),
            _ => {}
        }
    }

    /// Takes the slot if it is free and `wanted` still holds (for a close when `closing`, else a start
    /// of `step`). None: not wanted anymore; Some(false): busy.
    fn try_take(&self, closing: bool, step: Option<&str>, wanted: &(dyn Fn(&Inner) -> bool + Sync)) -> Option<bool> {
        let mut i = self.lock();
        if !wanted(&i) {
            return None;
        }
        if i.busy {
            return Some(false);
        }
        if closing { i.take_close_slot() } else { i.take_slot(step, false) }
        Some(true)
    }

    /// `try_take` until it gets the slot (true) or it isn't wanted anymore (false).
    async fn take_when_free(&self, closing: bool, step: Option<&str>, wanted: &(dyn Fn(&Inner) -> bool + Sync)) -> bool {
        loop {
            match self.try_take(closing, step, wanted) {
                Some(true) => return true,
                None => return false,
                Some(false) => sleep(self.every).await,
            }
        }
    }

    /// Starts a crashed program again with the usual rules, once the slot is free, as long as OBS is
    /// still open (same session) and nothing started it meanwhile.
    fn crash_restart(self: &Arc<Self>, app: App) {
        let session = self.lock().session;
        let id = app.id.clone();
        let wanted = move |i: &Inner| i.session == session && i.obs == Some(true) && i.runs.get(&id).is_some_and(|r| r.state == "stopped");
        let taken = self.try_take(false, Some(&app.id), &wanted);
        let e = self.clone();
        self.rt.spawn(async move {
            let go = match taken {
                Some(true) => true,
                Some(false) => e.take_when_free(false, Some(&app.id), &wanted).await,
                None => false,
            };
            if !go {
                return log(format!("{}: not restarted after all (OBS closed, or it was started meanwhile)", app.id));
            }
            e.launch(&app).await;
            e.end();
        });
    }

    /// The watcher saw OBS close: per program Stagehand started in this session, leave it, close it, or
    /// ask (the general setting unless the program has its own), last started first.
    fn obs_closed(self: &Arc<Self>) {
        let c = self.config.get();
        let (close, ask, session) = {
            let i = self.lock();
            let (mut close, mut ask) = (Vec::new(), Vec::new());
            for a in i.ours_last_first(&c.apps) {
                match if a.on_obs_close == "default" { c.obs.on_close.as_str() } else { a.on_obs_close.as_str() } {
                    "close" => close.push(a.id.clone()),
                    "ask" => ask.push(a.id.clone()),
                    _ => {}
                }
            }
            (close, ask, i.session)
        };
        log(match (close.is_empty(), ask.is_empty()) {
            (true, true) => "OBS closed".to_string(),
            _ => format!("OBS closed: closing [{}], asking about [{}]", close.join(", "), ask.join(", ")),
        });
        if !ask.is_empty() {
            self.lock().prompt = Some(Prompt { ids: ask, since_ms: now_ms() });
            let notify = self.notifier.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(notify) = notify {
                notify();
            }
        }
        if !close.is_empty() {
            let taken = self.try_take(true, None, &|_| true) == Some(true);
            self.close_in_turn(close, session, taken, true);
        }
    }

    /// Closes these programs one after another in the background, in the slot (`taken`: already held),
    /// and stops early when OBS opens again. `obs_close`: because OBS closed (see `close_pid`).
    fn close_in_turn(self: &Arc<Self>, ids: Vec<String>, session: u64, taken: bool, obs_close: bool) {
        let e = self.clone();
        self.rt.spawn(async move {
            let same = move |i: &Inner| i.session == session;
            if !taken && !e.take_when_free(true, None, &same).await {
                return log("OBS opened again before the programs could be closed: none were closed");
            }
            for id in ids {
                // Removed from the list meanwhile: not Stagehand's to close anymore.
                let Ok(app) = e.app(&id) else { continue };
                let pid = {
                    let mut i = e.lock();
                    if i.session != session {
                        log("OBS opened again: the rest are left open");
                        break;
                    }
                    // Checked now, not when the list was made: a copy the user started since is not
                    // Stagehand's to close.
                    if !i.launched.contains(&id) {
                        log(format!("{id}: not the copy Stagehand started anymore; left open"));
                        continue;
                    }
                    i.mark_closing(&id)
                };
                if let Some(pid) = pid {
                    e.close_pid(&app, pid, session, obs_close).await;
                }
            }
            e.end();
        });
    }

    /// The polite close of one program already marked closing, the best way Windows has without a kill:
    /// WM_CLOSE to its own windows (the X), and when it is still running a moment later (a tray program
    /// with no window, or one that hides to the tray on the X) the sign-out question Windows itself asks
    /// (`Os::end_session`), all within its close timeout. Still open then: killed only with
    /// kill_if_stuck, else left running ("still_open", or "no_window" when nothing of it could be
    /// asked). Returns its new state.
    /// `session`: the OBS session the close began in; `obs_close`: it is closing because OBS closed.
    /// Right before a kill it looks again: no kill when OBS opened again (a new session, or for an
    /// OBS-close OBS running again), nor when `pid` no longer runs this program (a reused pid).
    async fn close_pid(&self, app: &App, pid: u32, session: u64, obs_close: bool) -> &'static str {
        let id = app.id.as_str();
        let alive = || self.os.processes().iter().any(|p| p.pid == pid && is_program(p, &app.path));
        let timeout = Duration::from_secs(app.close_timeout_secs.into());
        let deadline = Instant::now() + timeout;
        // A hidden window can't be closed like one on screen: back first, minimized.
        if app.window == "hidden" && alive() {
            self.os.show(pid, false);
        }
        let close = if alive() { self.os.close_windows(pid) } else { Default::default() };
        let mut windows = close.posted;
        log(format!("{id}: asked to close (WM_CLOSE to {windows} windows of pid {pid})"));
        // The X gets a moment first; with no window to get it, straight on to the sign-out question.
        let ask_at = if windows == 0 { Instant::now() } else { Instant::now() + CLOSE_GRACE.min(timeout / 2) };
        let mut access_denied = close.access_denied;
        let mut asked = false;
        loop {
            if !alive() {
                self.set(id, "stopped", None, None);
                return "stopped";
            }
            if !asked && Instant::now() >= ask_at {
                asked = true;
                let q = self.os.end_session(pid).await;
                windows += q.asked;
                access_denied |= q.access_denied;
                log(match q {
                    _ if q.asking_user => format!("{id}: still open and showing a question after the close; left to the person, not asked again"),
                    _ if q.refused => format!("{id}: asked to quit as Windows does at sign-out ({} windows); it said no or didn't answer", q.asked),
                    _ => format!("{id}: asked to quit as Windows does at sign-out ({} windows)", q.asked),
                });
                if windows == 0 && !q.asking_user && alive() {
                    if access_denied {
                        self.set(id, "running", Some(pid), Some("close_access_denied"));
                        return "running";
                    }
                    if !app.kill_if_stuck {
                        self.set(id, "running", Some(pid), Some("no_window"));
                        return "running";
                    }
                }
                continue;
            }
            if Instant::now() >= deadline {
                break;
            }
            sleep(self.every).await;
        }
        let why = if windows == 0 { "no_window" } else { "still_open" };
        if !app.kill_if_stuck {
            log(format!("{id}: still open after {} s; left running (force-closing is off for it)", app.close_timeout_secs));
            self.set(id, "running", Some(pid), Some(why));
            return "running";
        }
        // Only the pid Stagehand tracks for this program, still marked closing by this close.
        let (ours, same_session) = {
            let i = self.lock();
            (i.runs.get(id).is_some_and(|r| r.state == "closing" && r.pid == Some(pid)), i.session == session)
        };
        let procs = self.os.processes();
        if ours && (!same_session || (obs_close && procs.iter().any(is_obs))) {
            log(format!("{id}: still open after {} s; OBS opened again, so it is not force-closed and stays running", app.close_timeout_secs));
            self.set(id, "running", Some(pid), Some(why));
            return "running";
        }
        if ours && !procs.iter().any(|p| p.pid == pid && is_program(p, &app.path)) {
            log(format!("{id}: pid {pid} no longer runs {}; not force-closed", app.path));
            self.set(id, "stopped", None, None);
            return "stopped";
        }
        if ours && self.os.kill(pid, &app.path) {
            log(format!("{id}: still open after {} s; force-closed pid {pid} (kill_if_stuck is on)", app.close_timeout_secs));
            self.set(id, "stopped", None, Some("killed"));
            return "stopped";
        }
        log(format!("{id}: still open after {} s and could not be force-closed", app.close_timeout_secs));
        self.set(id, "running", Some(pid), Some(why));
        "running"
    }

    fn app(&self, id: &str) -> Result<App, StartError> {
        self.config.get().apps.into_iter().find(|a| a.id == id).ok_or(StartError::NotFound)
    }

    /// Takes the slot to close `id` by hand and marks it closing. Busy, then nothing to close.
    /// Its tracked pid and the OBS session.
    fn take_for_close(&self, id: &str, why: &str) -> Result<(u32, u64), StartError> {
        let mut i = self.lock();
        if let Some(e) = i.busy_err() {
            log(format!("{why}: ignored, {}", if i.closing { "programs are being closed" } else { "a start is running" }));
            return Err(e);
        }
        let Some(pid) = i.mark_closing(id) else { return Err(StartError::NotRunning) };
        i.take_close_slot();
        let session = i.session;
        drop(i);
        log(format!("{why}: closing it"));
        Ok((pid, session))
    }

    /// Closes one program politely, by hand: any program with a live tracked pid, adopted ones too.
    /// Unknown id 404, busy 409, nothing to close 409 "not_running".
    pub fn close_app(self: &Arc<Self>, id: &str) -> Result<(), StartError> {
        let app = self.app(id)?;
        let (pid, session) = self.take_for_close(id, &format!("Close {id}"))?;
        let e = self.clone();
        self.rt.spawn(async move {
            e.close_pid(&app, pid, session, false).await;
            e.end();
        });
        Ok(())
    }

    /// One explicit force-close after a failed polite close. Match the run shown at confirmation.
    pub fn force_close_app(self: &Arc<Self>, id: &str, pid: u32, since_ms: u64) -> Result<(), StartError> {
        let app = self.app(id)?;
        let mut i = self.lock();
        if let Some(e) = i.busy_err() {
            return Err(e);
        }
        let eligible = i.runs.get(id).is_some_and(|r| {
            r.state == "running" && r.pid == Some(pid) && r.since_ms == since_ms
                && matches!(r.message, Some("still_open" | "no_window" | "force_failed"))
        });
        if !eligible {
            return Err(StartError::ForceUnavailable);
        }
        i.mark_closing(id);
        i.take_close_slot();
        drop(i);
        let e = self.clone();
        self.rt.spawn(async move {
            let alive = || e.os.processes().iter().any(|p| p.pid == pid && is_program(p, &app.path));
            if alive() && e.os.kill(pid, &app.path) {
                e.set(&app.id, "stopped", None, Some("killed"));
            } else if alive() {
                e.set(&app.id, "running", Some(pid), Some("force_failed"));
            } else {
                e.set(&app.id, "stopped", None, None);
            }
            e.end();
        });
        Ok(())
    }

    /// Show on the status board: the program's windows back on screen and in front, hidden ones too.
    /// Any program with a live tracked pid (adopted ones too), also while a start or close runs.
    /// Unknown id 404, nothing running 409 "not_running"; else how many windows (0: it has none).
    pub async fn show_app(&self, id: &str) -> Result<u32, StartError> {
        self.app(id)?;
        let pid = {
            let i = self.lock();
            i.runs.get(id).filter(|r| matches!(r.state, "running" | "skipped" | "failed" | "starting")).and_then(|r| r.pid)
        };
        let Some(pid) = pid else { return Err(StartError::NotRunning) };
        let os = self.os.clone();
        let shown = tokio::task::spawn_blocking(move || os.show(pid, true)).await.unwrap_or(0);
        log(format!("Show {id}: {shown} windows of pid {pid}"));
        Ok(shown)
    }

    /// Quitting Stagehand closes nothing, and leaves nothing hidden: the windows it hid come back,
    /// minimized.
    pub fn release_windows(&self) {
        let apps = self.config.get().apps;
        let pids: Vec<u32> = {
            let i = self.lock();
            apps.iter().filter(|a| a.window == "hidden").filter_map(|a| i.runs.get(&a.id).and_then(|r| r.pid)).collect()
        };
        for pid in pids {
            self.os.show(pid, false);
        }
    }

    /// Closes one program politely, then starts it again once it is gone (same rules as Close).
    pub fn restart_app(self: &Arc<Self>, id: &str) -> Result<(), StartError> {
        let app = self.app(id)?;
        let (pid, session) = self.take_for_close(id, &format!("Restart {id}"))?;
        let e = self.clone();
        self.rt.spawn(async move {
            if e.close_pid(&app, pid, session, false).await == "stopped" {
                e.lock().take_slot(Some(&app.id), false);
                log(format!("{}: closed; starting it again", app.id));
                e.launch(&app).await;
            } else {
                log(format!("{}: still open, so it isn't started again", app.id));
            }
            e.end();
        });
        Ok(())
    }

    /// The answer to the "close the programs?" question. No question 409, a non-boolean answer 400,
    /// "close" while the slot is busy 409 (the question stays).
    pub fn answer_close(self: &Arc<Self>, close: Option<bool>) -> Result<(), StartError> {
        let mut i = self.lock();
        if i.prompt.is_none() {
            return Err(StartError::NoPrompt);
        }
        let Some(close) = close else { return Err(StartError::Invalid("close: invalid_type".into())) };
        if !close {
            i.prompt = None;
            drop(i);
            log("Close question answered: they stay open");
            return Ok(());
        }
        if let Some(e) = i.busy_err() {
            return Err(e);
        }
        let ids = i.prompt.take().map(|p| p.ids).unwrap_or_default();
        i.take_close_slot();
        let session = i.session;
        drop(i);
        log(format!("Close question answered: closing [{}]", ids.join(", ")));
        self.close_in_turn(ids, session, true, true);
        Ok(())
    }

    /// Stop all (Stream Deck hook, hotkey): closes what OBS closing with "close" would close, whatever the
    /// OBS-close setting says. Only the programs Stagehand started in this OBS session (never adopted
    /// ones), last started first, the polite way, with the same rules and checks as an OBS close; a kill
    /// only for kill_if_stuck ones. OBS itself is not touched, and may stay open. Busy 409. The ids it
    /// closes; none = nothing to do (the slot stays free).
    pub fn stop_all(self: &Arc<Self>) -> Result<Vec<String>, StartError> {
        let apps = self.config.get().apps;
        let mut i = self.lock();
        if let Some(e) = i.busy_err() {
            log(format!("Stop all: ignored, {}", if i.closing { "programs are being closed" } else { "a start is running" }));
            return Err(e);
        }
        let ids: Vec<String> = i.ours_last_first(&apps).into_iter().map(|a| a.id.clone()).collect();
        if ids.is_empty() {
            drop(i);
            log("Stop all: nothing Stagehand started is running");
            return Ok(ids);
        }
        i.take_close_slot();
        let session = i.session;
        drop(i);
        log(format!("Stop all: closing [{}]", ids.join(", ")));
        // Not an OBS close: OBS being open doesn't block a kill_if_stuck kill; a new OBS session still does.
        self.close_in_turn(ids.clone(), session, true, false);
        Ok(ids)
    }

    /// `{ids, since_ms}` while the close question is open, else null.
    pub fn prompt_view(&self) -> Value {
        self.lock().prompt.as_ref().map_or(Value::Null, |p| json!({ "ids": p.ids, "since_ms": p.since_ms }))
    }

    /// The watcher saw OBS open: run the profile now, or once the running start ends.
    fn obs_opened(self: &Arc<Self>) {
        let mut i = self.lock();
        if i.obs_wait {
            drop(i);
            return log("OBS opened: Start everything goes on with the programs");
        }
        if std::mem::take(&mut i.skip_next) {
            // Also drops a run queued behind a start that is still going.
            i.pending = false;
            drop(i);
            return log("OBS opened: the programs are not started this time (skip once was on)");
        }
        if i.busy {
            let queued = std::mem::replace(&mut i.pending, true);
            drop(i);
            return log(if queued { "OBS opened again while a start is running: the profile still runs once after it" } else { "OBS opened while a start is running: the profile runs right after it" });
        }
        i.take_slot(None, false);
        drop(i);
        log("OBS opened: starting");
        self.chain_profile();
    }

    /// Takes the one start slot.
    fn begin(&self, why: &str, step: Option<&str>, obs_wait: bool) -> Result<(), StartError> {
        let mut i = self.lock();
        if let Some(e) = i.busy_err() {
            log(format!("{why}: ignored, {}", if i.closing { "programs are being closed" } else { "a start is already running" }));
            return Err(e);
        }
        log(format!("{why}: starting"));
        i.take_slot(step, obs_wait);
        Ok(())
    }

    /// Frees the start slot, or hands it to the profile run OBS opening asked for meanwhile.
    fn end(self: &Arc<Self>) {
        let mut i = self.lock();
        if std::mem::take(&mut i.pending) {
            i.take_slot(None, false);
            drop(i);
            log("OBS opened during that start: starting the profile now");
            return self.chain_profile();
        }
        i.busy = false;
        i.closing = false;
        i.step = None;
        i.obs_wait = false;
    }

    /// Whether OBS runs right now, and whether process `pid` is still alive. Also what the watcher
    /// compares with, so OBS showing up because of Start everything (or before it) is not seen later
    /// as "OBS opened".
    fn look_obs(self: &Arc<Self>, pid: Option<u32>) -> (bool, bool) {
        let ticket = self.ticket();
        let procs = self.os.processes();
        let open = procs.iter().any(is_obs);
        let was = self.lock().record_obs(ticket, open);
        if was == Some(Some(true)) && !open {
            self.obs_closed();
        }
        (open, pid.is_some_and(|pid| procs.iter().any(|p| p.pid == pid)))
    }

    fn obs_now(self: &Arc<Self>) -> bool {
        self.look_obs(None).0
    }

    /// The Windows side it talks to (the pre-flight check reads the same one).
    pub fn os(&self) -> Arc<dyn Os> {
        self.os.clone()
    }

    /// The active profile's switched-on programs, in list order.
    pub fn profile_apps(&self) -> Vec<App> {
        self.profile_start().0
    }

    fn profile_start(&self) -> (Vec<App>, Vec<String>) {
        let config = self.config.get();
        let Some(profile) = config.profiles.into_iter().find(|profile| profile.id == config.active_profile) else {
            return Default::default();
        };
        let apps = config.apps.into_iter().filter(|app| app.enabled && profile.apps.contains(&app.id)).collect();
        (apps, profile.pages)
    }

    /// Whether the next OBS opening skips the programs.
    pub fn skip_next(&self) -> bool {
        self.lock().skip_next
    }

    /// Skip the programs (once) the next time OBS opens, or don't after all.
    pub fn set_skip_next(&self, on: bool) {
        let was = std::mem::replace(&mut self.lock().skip_next, on);
        if was != on {
            log(if on { "The programs won't start the next time OBS opens (once)" } else { "The programs start again when OBS opens" });
        }
    }

    fn chain_profile(self: &Arc<Self>) {
        let (apps, pages) = self.profile_start();
        self.chain(apps, pages);
    }

    fn chain(self: &Arc<Self>, apps: Vec<App>, pages: Vec<String>) {
        let e = self.clone();
        self.rt.spawn(async move {
            e.run(apps, pages).await;
            e.end();
        });
    }

    /// The active profile's programs, without touching OBS.
    pub fn start_programs(self: &Arc<Self>) -> Result<(), StartError> {
        self.begin("Start the programs", None, false)?;
        self.chain_profile();
        Ok(())
    }

    /// One program, whether or not it is in the active profile. Unknown id, then busy, then invalid.
    pub fn start_app(self: &Arc<Self>, id: &str) -> Result<(), StartError> {
        let app = self.app(id)?;
        if let Some(e) = self.lock().busy_err() {
            log(format!("Start {id}: ignored, a start or close is already running"));
            return Err(e);
        }
        if app.path.trim().is_empty() {
            return Err(StartError::Invalid(format!("app:{id}.path: required")));
        }
        self.begin(&format!("Start {id}"), Some(id), false)?;
        self.chain(vec![app], Vec::new());
        Ok(())
    }

    /// Start everything for a caller that can't show the answer (the tray): a refusal is kept in
    /// `chain.message` for the page.
    pub fn start_everything_noted(self: &Arc<Self>) -> Result<(), StartError> {
        let r = self.start_everything();
        if let Err(e) = &r {
            self.lock().message = Some(refusal(e));
        }
        r
    }

    /// OBS first (unless it is open already), then the active profile's programs. When the OBS it
    /// started is gone at once, or isn't seen within 60 s, the programs aren't started (`chain.message`
    /// says why), and the watcher still starts them if OBS opens later.
    pub fn start_everything(self: &Arc<Self>) -> Result<(), StartError> {
        self.begin("Start everything", Some("obs"), true)?;
        let (apps, pages) = self.profile_start();
        if self.obs_now() {
            log("OBS is open already");
            self.lock().obs_wait = false;
            self.chain(apps, pages);
            return Ok(());
        }
        let obs = self.config.get().obs;
        if obs.path.trim().is_empty() {
            log("OBS could not be started: no OBS program set");
            self.end();
            return Err(StartError::Invalid("obs.path: required".into()));
        }
        // OBS looks for its files next to obs64.exe, so it starts in its own folder.
        let pid = match self.os.spawn(&obs.path, &folder_of(&obs.path), &obs.args, Window::Normal, false) {
            Ok(pid) => pid,
            Err(err) => {
                log(format!("OBS could not be started: {err:?}"));
                self.end();
                return Err(StartError::Invalid(format!("obs.path: {}", err.code())));
            }
        };
        log(format!("OBS started (pid {pid}); waiting for it to open"));
        let e = self.clone();
        self.rt.spawn(async move {
            let deadline = Instant::now() + OBS_WAIT;
            loop {
                let (open, alive) = e.look_obs(Some(pid));
                if open {
                    break;
                }
                let why = match () {
                    _ if !alive => "obs_exited",
                    _ if Instant::now() >= deadline => "obs_not_seen",
                    _ => {
                        sleep(e.every).await;
                        continue;
                    }
                };
                log(match why {
                    "obs_exited" => "OBS closed right after it was started and no OBS is open; the programs were not started now, the watcher still starts them if OBS opens later",
                    _ => "OBS didn't open within 60 s; the programs were not started now, the watcher still starts them if OBS opens later",
                });
                e.lock().message = Some(why);
                return e.end();
            }
            e.lock().obs_wait = false;
            e.run(apps, pages).await;
            e.end();
        });
        Ok(())
    }

    async fn run(&self, apps: Vec<App>, pages: Vec<String>) {
        for app in apps {
            self.lock().step = Some(app.id.clone());
            self.launch(&app).await;
        }
        for url in pages {
            let os = self.os.clone();
            let page = url.clone();
            let opened = tokio::task::spawn_blocking(move || os.open_page(&page)).await.unwrap_or(false);
            log(if opened { format!("Opened {url}") } else { format!("Couldn't open {url}") });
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
        let mut last = None;
        let attempts = if app.run_as_admin { 1 } else { 2 };
        for attempt in 0..attempts {
            let retry = (attempt == 1).then_some("retry");
            let pid = match self.find(app) {
                Some(pid) if attempt == 0 => {
                    let mut i = self.lock();
                    // Not the copy Stagehand started: someone else's, so never Stagehand's to close.
                    if i.runs.get(&app.id).and_then(|r| r.pid) != Some(pid) {
                        i.launched.remove(&app.id);
                    }
                    return put(&mut i, &app.id, "skipped", Some(pid), Some("already_running"));
                }
                // Still running from the first try: wait for it again, never a second copy.
                Some(pid) => pid,
                None => match self.spawn_app(app).await {
                    Ok(pid) => {
                        let mut i = self.lock();
                        i.launched.insert(app.id.clone());
                        i.asked.remove(&app.id);
                        pid
                    }
                    Err(SpawnError::NeedsAdmin) => return self.set(&app.id, "failed", None, Some("needs_admin")),
                    Err(err) => {
                        log(format!("{}: could not be started: {err:?}", app.id));
                        why = err.code();
                        continue;
                    }
                },
            };
            last = Some(pid);
            self.set(&app.id, "starting", Some(pid), retry);
            if self.wait(app).await {
                return self.set(&app.id, "running", Some(self.find(app).unwrap_or(pid)), None);
            }
            why = "timeout";
        }
        // Still alive (only not ready in time): keep its pid, so the poll sees when it goes away.
        let procs = self.os.processes();
        let live = last.filter(|pid| procs.iter().any(|p| p.pid == *pid)).or_else(|| procs.iter().find(|p| is_program(p, &app.path)).map(|p| p.pid));
        self.set(&app.id, "failed", live, Some(why));
    }

    async fn spawn_app(&self, app: &App) -> Result<u32, SpawnError> {
        if !app.run_as_admin {
            return self.os.spawn(&app.path, &app.cwd, &app.args, Window::from_setting(&app.window), false);
        }
        self.set(&app.id, "starting", None, Some("awaiting_admin"));
        // UAC can wait for the user. Keep the HTTP server and watcher responsive.
        let os = self.os.clone();
        let app = app.clone();
        tokio::task::spawn_blocking(move || os.spawn(&app.path, &app.cwd, &app.args, Window::from_setting(&app.window), true))
            .await
            .map_err(|e| SpawnError::Other(e.to_string()))?
    }

    /// True once the program's wait-for condition holds, false when its timeout runs out.
    /// Accepted limitation: a port / URL wait keeps waiting its whole timeout even when the started
    /// process dies at once, because a launcher stub may exit after handing off to the real program.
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

    /// `{apps: [{id, state, pid, since_ms, message}], chain: {running, step, message}}`, apps in list order.
    /// A close holding the slot isn't a start: `chain.running` stays false (its program shows "closing").
    pub fn view(&self) -> Value {
        let apps = self.config.get().apps;
        let i = self.lock();
        let apps: Vec<Value> = apps
            .iter()
            .map(|a| match i.runs.get(&a.id) {
                Some(r) => json!({ "id": a.id, "state": r.state, "pid": r.pid, "since_ms": r.since_ms, "message": r.message, "launched": i.launched.contains(&a.id) }),
                None => json!({ "id": a.id, "state": "stopped", "pid": null, "since_ms": null, "message": null, "launched": false }),
            })
            .collect();
        json!({ "apps": apps, "chain": { "running": i.busy && !i.closing, "step": i.step, "message": i.message } })
    }

    /// Waits until no start or close is running.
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
        assert_eq!(t.e.view()["chain"], json!({ "running": false, "step": null, "message": null }));
        let s = &t.os.spawned()[0];
        assert_eq!((s.cwd.as_str(), s.window), ("", Window::Normal));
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
        assert_eq!(t.run("run1")["launched"], false);
        assert_eq!(t.run("other")["launched"], true);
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
        t.e.tick().await;
        t.e.tick().await;
        assert_eq!(t.e.obs_view(), json!({ "running": false }));
        assert!(t.os.spawned().is_empty());
        t.os.add("obs64.exe", Some(OBS));
        t.e.tick().await;
        t.e.idle().await;
        t.e.tick().await;
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(t.e.obs_view(), json!({ "running": true }));
        assert_eq!(t.spawned_paths(), [path("a")]);
        let pid = t.run("a")["pid"].as_u64().unwrap() as u32;
        assert_eq!(t.state("a").0, "running");
        t.os.exit(pid);
        t.e.tick().await;
        assert_eq!(t.state("a"), ("stopped".into(), Value::Null));
        sleep(Duration::from_secs(5)).await;
        t.e.tick().await;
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
        assert_eq!(t.e.view()["chain"], json!({ "running": true, "step": "obs", "message": null }));
        assert_eq!(t.e.start_programs(), Err(StartError::Busy));
        t.e.idle().await;
        sleep(Duration::from_secs(5)).await;
        let s = t.os.spawned();
        assert_eq!(t.spawned_paths(), [OBS.to_string(), path("a")]);
        assert_eq!((s[0].cwd.as_str(), s[0].args.clone(), s[0].window), (r"C:\OBS\bin\64bit", vec!["--startreplaybuffer".to_string()], Window::Normal));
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

    // ------------------------------------------------------------ T3b

    fn chain_message(t: &T) -> Value {
        t.e.view()["chain"]["message"].clone()
    }

    #[tokio::test(start_paused = true)]
    async fn f1_obs_opening_during_a_start_runs_the_profile_once_right_after() {
        let t = setup(vec![app("a", "process", "", 5), app("slow", "delay", "5", 30)]);
        t.e.tick().await;
        t.e.start_app("slow").unwrap();
        let obs = t.os.add("obs64.exe", Some(OBS));
        t.e.tick().await;
        // OBS closes and opens again during the same start: still one queued run.
        t.os.exit(obs);
        t.e.tick().await;
        t.os.add("obs64.exe", Some(OBS));
        t.e.tick().await;
        assert_eq!(t.os.count(&path("a")), 0, "nothing more starts while the slot is busy");
        t.e.idle().await;
        assert_eq!(t.os.count(&path("a")), 1);
        assert_eq!(t.os.count(&path("slow")), 1);
        // One queued run, not two: a second one would show a as skipped.
        assert_eq!(t.state("a"), ("running".into(), Value::Null));
        assert_eq!(t.state("slow"), ("skipped".into(), json!("already_running")));
        assert_eq!(t.e.view()["chain"]["running"], false);
    }

    #[tokio::test(start_paused = true)]
    async fn f2_a_look_taken_before_a_newer_change_does_not_undo_it() {
        let t = setup(vec![app("a", "process", "", 5), app("b", "process", "", 5)]);
        t.cfg.update(|c| c.profile_mut("stream").map(|p| p.apps.retain(|x| x == "a"))).unwrap();
        t.e.tick().await;
        // OBS opens through Start everything right after the watcher's look (which still says closed).
        let (os, e) = (t.os.clone(), t.e.clone());
        t.os.after_next_list(move || {
            os.add("obs64.exe", Some(OBS));
            e.start_everything().unwrap();
        });
        t.e.tick().await;
        assert_eq!(t.e.obs_view(), json!({ "running": true }), "no phantom OBS close");
        t.e.tick().await;
        t.e.idle().await;
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(t.os.count(&path("a")), 1);
        assert_eq!(t.state("a"), ("running".into(), Value::Null), "no second run from a flap");
        // b is marked running (by its start) right after the watcher's look, which doesn't list it yet.
        let (os, e) = (t.os.clone(), t.e.clone());
        t.os.after_next_list(move || {
            let pid = os.add("b.exe", Some(&path("b")));
            e.set("b", "running", Some(pid), None);
        });
        t.e.tick().await;
        assert_eq!(t.state("b").0, "running", "a fresh running app is not marked stopped");
        t.e.tick().await;
        assert_eq!(t.state("b").0, "running");
    }

    #[tokio::test(start_paused = true)]
    async fn f3_a_running_app_whose_pid_exits_stays_running_while_its_program_or_condition_lives() {
        let t = setup(vec![app("pt", "port", "9700", 5), app("u", "url", "http://127.0.0.1:9800/", 5), app("dl", "delay", "0", 5)]);
        t.os.set_port(9700, true);
        t.os.set_url("http://127.0.0.1:9800/", true);
        t.e.start_programs().unwrap();
        t.e.idle().await;
        let pid = |id: &str| t.run(id)["pid"].as_u64().unwrap() as u32;
        let (pt, u, dl) = (pid("pt"), pid("u"), pid("dl"));
        // Launcher stubs: the spawned pid exits; dl's program goes on under another pid.
        let dl2 = t.os.add("dl.exe", Some(&path("dl")));
        for p in [pt, u, dl] {
            t.os.exit(p);
        }
        t.e.tick().await;
        for id in ["pt", "u", "dl"] {
            assert_eq!(t.state(id).0, "running", "{id}");
        }
        assert_eq!(t.run("dl")["pid"], dl2);
        // Gone for real: no pid, no program, no answer.
        t.os.set_port(9700, false);
        t.os.set_url("http://127.0.0.1:9800/", false);
        t.os.exit(dl2);
        t.e.tick().await;
        for id in ["pt", "u", "dl"] {
            assert_eq!(t.state(id), ("stopped".into(), Value::Null), "{id}");
        }
        assert_eq!(t.spawned_paths(), ["pt", "u", "dl"].map(path), "nothing is started by the poll");
    }

    #[tokio::test(start_paused = true)]
    async fn f4_failed_keeps_a_live_pid_and_goes_to_stopped_when_it_exits() {
        let t = setup(vec![app("q", "port", "9600", 5)]);
        t.e.start_programs().unwrap();
        t.e.idle().await;
        assert_eq!(t.state("q"), ("failed".into(), json!("timeout")));
        assert_eq!(t.os.count(&path("q")), 1, "the retry waited for the same process");
        let pid = t.run("q")["pid"].as_u64().expect("the live pid is kept") as u32;
        t.e.tick().await;
        assert_eq!(t.state("q"), ("failed".into(), json!("timeout")));
        t.os.exit(pid);
        t.e.tick().await;
        assert_eq!(t.state("q"), ("stopped".into(), Value::Null));
        assert_eq!(t.run("q")["pid"], Value::Null);
    }

    #[tokio::test(start_paused = true)]
    async fn f5_start_everything_stops_waiting_when_the_obs_it_started_exits() {
        let t = setup(vec![app("a", "process", "", 5)]);
        t.os.script(OBS, vec![Outcome::Never]);
        let t0 = Instant::now();
        t.e.start_everything().unwrap();
        assert_eq!(chain_message(&t), Value::Null);
        t.e.idle().await;
        assert!(Instant::now() - t0 < Duration::from_secs(5), "{:?}", Instant::now() - t0);
        assert_eq!(t.e.view()["chain"], json!({ "running": false, "step": null, "message": "obs_exited" }));
        assert_eq!(t.spawned_paths(), [OBS]);
        // The next start clears it.
        t.e.start_programs().unwrap();
        assert_eq!(chain_message(&t), Value::Null);
    }

    #[tokio::test(start_paused = true)]
    async fn f5_start_everything_where_obs_never_appears_frees_the_slot_and_the_watcher_still_picks_it_up() {
        let t = setup(vec![app("a", "process", "", 5)]);
        // The OBS process stays alive but isn't seen as OBS until 90 s.
        t.os.script(OBS, vec![Outcome::Appear(Duration::from_secs(90))]);
        t.e.watch();
        sleep(Duration::from_millis(1500)).await;
        let t0 = Instant::now();
        t.e.start_everything().unwrap();
        t.e.idle().await;
        let waited = Instant::now() - t0;
        assert!(waited >= Duration::from_secs(60) && waited < Duration::from_secs(63), "{waited:?}");
        assert_eq!(t.e.view()["chain"], json!({ "running": false, "step": null, "message": "obs_not_seen" }));
        assert_eq!(t.spawned_paths(), [OBS], "no program is started");
        assert_eq!(t.e.start_programs().map(|_| ()), Ok(()), "the slot is free");
        t.e.idle().await;
        assert_eq!(t.spawned_paths(), [OBS.to_string(), path("a")]);
        t.os.exit(t.run("a")["pid"].as_u64().unwrap() as u32);
        sleep(Duration::from_secs(40)).await;
        t.e.idle().await;
        assert_eq!(t.e.obs_view(), json!({ "running": true }));
        assert_eq!(t.spawned_paths(), [OBS.to_string(), path("a"), path("a")], "the watcher ran the profile when OBS opened");
        assert_eq!(chain_message(&t), Value::Null);
    }

    #[tokio::test(start_paused = true)]
    async fn f6_start_app_answers_busy_before_invalid() {
        let t = setup(vec![app("slow", "delay", "5", 30), app("nopath", "process", "", 5)]);
        t.cfg.update(|c| c.app_mut("nopath").map(|a| {
            a.path.clear();
            a.enabled = false;
        }))
        .unwrap();
        assert_eq!(t.e.start_app("nopath"), Err(StartError::Invalid("app:nopath.path: required".into())));
        t.e.start_app("slow").unwrap();
        assert_eq!(t.e.start_app("nopath"), Err(StartError::Busy));
        assert_eq!(t.e.start_app("nope"), Err(StartError::NotFound));
        t.e.idle().await;
    }

    #[tokio::test(start_paused = true)]
    async fn f7_tray_refusals_are_kept_in_chain_message() {
        let t = setup(vec![app("slow", "delay", "5", 30)]);
        t.cfg.update(|c| Ok(c.obs.path.clear())).unwrap();
        assert_eq!(t.e.start_everything_noted(), Err(StartError::Invalid("obs.path: required".into())));
        assert_eq!(t.e.view()["chain"], json!({ "running": false, "step": null, "message": "obs_path_required" }));
        t.cfg.update(|c| Ok(c.obs.path = OBS.into())).unwrap();
        let cases = [(SpawnError::NotFound, "obs_not_found"), (SpawnError::NeedsAdmin, "obs_needs_admin"), (SpawnError::Other("error 5".into()), "obs_spawn_failed")];
        for (err, code) in cases {
            t.os.script(OBS, vec![Outcome::Fail(err)]);
            assert!(t.e.start_everything_noted().is_err());
            assert_eq!(chain_message(&t), json!(code));
            assert_eq!(t.e.view()["chain"]["running"], false);
        }
        t.e.start_programs().unwrap();
        assert_eq!(chain_message(&t), Value::Null, "cleared at the next start");
        assert_eq!(t.e.start_everything_noted(), Err(StartError::Busy));
        assert_eq!(t.e.view()["chain"], json!({ "running": true, "step": null, "message": "busy" }));
        t.e.idle().await;
        // A refusal from the page (it gets its own answer) isn't kept.
        t.e.start_programs().unwrap();
        assert_eq!(t.e.start_everything(), Err(StartError::Busy));
        assert_eq!(chain_message(&t), Value::Null);
        t.e.idle().await;
        assert_eq!(t.os.count(OBS), 3);
    }

    // ------------------------------------------------------------ T4

    use crate::procs::fake::Close;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pid_of(t: &T, id: &str) -> u32 {
        t.run(id)["pid"].as_u64().unwrap_or_else(|| panic!("{id} has no pid")) as u32
    }

    impl T {
        /// OBS opens and the watcher runs the profile. OBS's pid.
        async fn open_obs(&self) -> u32 {
            let obs = self.os.add("obs64.exe", Some(OBS));
            self.e.tick().await;
            self.e.idle().await;
            obs
        }
        /// OBS closes, the watcher sees it, and whatever that sets off ends.
        async fn close_obs(&self, obs: u32) {
            self.os.exit(obs);
            self.e.tick().await;
            self.e.idle().await;
        }
        fn on_obs_close(&self, global: &str) {
            self.cfg.update(|c| Ok(c.obs.on_close = global.into())).unwrap();
        }
        fn alive(&self, pid: u32) -> bool {
            self.os.processes().iter().any(|p| p.pid == pid)
        }
    }

    fn with(id: &str, f: impl FnOnce(&mut App)) -> App {
        let mut a = app(id, "process", "", 5);
        f(&mut a);
        a
    }

    #[tokio::test(start_paused = true)]
    async fn t4_obs_closing_with_leave_closes_nothing() {
        let t = setup(vec![app("a", "process", "", 5), app("b", "process", "", 5)]);
        t.e.tick().await;
        let obs = t.open_obs().await;
        t.close_obs(obs).await;
        sleep(Duration::from_secs(30)).await;
        t.e.tick().await;
        assert_eq!((t.os.closes(), t.os.kills()), (vec![], vec![]));
        assert_eq!((t.state("a"), t.state("b")), (("running".into(), Value::Null), ("running".into(), Value::Null)));
        assert_eq!(t.e.prompt_view(), Value::Null);
    }

    #[tokio::test(start_paused = true)]
    async fn t4_obs_closing_with_close_closes_politely_in_reverse_order_without_kill_or_restart() {
        let t = setup(vec![app("a", "process", "", 5), app("b", "process", "", 5), with("c", |a| (a.restart_on_crash, a.kill_if_stuck) = (true, true))]);
        t.on_obs_close("close");
        t.os.on_close(&path("a"), Close::ExitAfter(Duration::from_secs(2)));
        t.os.on_close(&path("b"), Close::ExitAfter(Duration::from_secs(1)));
        t.os.on_close(&path("c"), Close::ExitAfter(Duration::from_secs(3)));
        t.e.tick().await;
        let obs = t.open_obs().await;
        let pids = ["a", "b", "c"].map(|id| pid_of(&t, id));
        let t0 = Instant::now();
        t.os.exit(obs);
        t.e.tick().await;
        // The close runs in the background.
        sleep(Duration::from_millis(100)).await;
        assert_eq!(t.state("c").0, "closing");
        assert_eq!(t.state("a").0, "running", "one after another");
        t.e.idle().await;
        assert!(Instant::now() - t0 >= Duration::from_secs(6), "{:?}", Instant::now() - t0);
        assert_eq!(t.os.closes(), [pids[2], pids[1], pids[0]]);
        assert_eq!(t.os.kills(), Vec::<u32>::new());
        for id in ["a", "b", "c"] {
            assert_eq!(t.state(id), ("stopped".into(), Value::Null), "{id}");
        }
        sleep(Duration::from_secs(10)).await;
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(["a", "b", "c"].map(|id| t.os.count(&path(id))), [1, 1, 1], "no restart after a close");
    }

    #[tokio::test(start_paused = true)]
    async fn t4_programs_stagehand_did_not_start_in_this_obs_session_are_never_closed_when_obs_closes() {
        let t = setup(vec![app("a", "process", "", 5), with("d", |a| a.on_obs_close = "close".into()), with("pre", |a| a.on_obs_close = "close".into())]);
        t.on_obs_close("close");
        let d = t.os.add("d.exe", Some(&path("d")));
        t.e.tick().await;
        // Started by Stagehand, but before this OBS session.
        t.e.start_app("pre").unwrap();
        t.e.idle().await;
        let obs = t.open_obs().await;
        assert_eq!(t.state("d"), ("skipped".into(), json!("already_running")));
        assert_eq!(t.state("pre"), ("skipped".into(), json!("already_running")));
        let (a, pre) = (pid_of(&t, "a"), pid_of(&t, "pre"));
        t.close_obs(obs).await;
        assert_eq!(t.os.closes(), [a], "only a");
        assert_eq!(t.state("a"), ("stopped".into(), Value::Null));
        assert!(t.alive(pre));
        assert!(t.alive(d));
        assert_eq!(t.state("d").0, "skipped");
        assert_eq!(t.state("pre").0, "skipped");
    }

    #[tokio::test(start_paused = true)]
    async fn t4_ask_opens_a_prompt_and_no_answer_closes_nothing() {
        let t = setup(vec![app("a", "process", "", 5), app("b", "process", "", 5), app("d", "process", "", 5)]);
        t.on_obs_close("ask");
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        t.e.set_notifier(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }));
        t.os.add("d.exe", Some(&path("d")));
        t.e.tick().await;
        let obs = t.open_obs().await;
        assert_eq!(t.e.prompt_view(), Value::Null);
        t.close_obs(obs).await;
        let p = t.e.prompt_view();
        assert_eq!(p["ids"], json!(["b", "a"]), "what would close, in closing order; not the adopted d");
        assert!(p["since_ms"].is_u64(), "{p}");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one tray notification");
        for _ in 0..5 {
            sleep(Duration::from_secs(30)).await;
            t.e.tick().await;
        }
        assert_eq!(t.os.closes(), Vec::<u32>::new());
        assert_eq!((t.state("a").0, t.state("b").0), ("running".into(), "running".into()));
        assert_eq!(t.e.prompt_view()["ids"], json!(["b", "a"]), "still waiting");
        // OBS opens again: the question is gone, and nothing was closed.
        t.open_obs().await;
        assert_eq!(t.e.prompt_view(), Value::Null);
        assert_eq!(t.e.answer_close(Some(true)), Err(StartError::NoPrompt));
        assert_eq!(t.e.answer_close(Some(false)), Err(StartError::NoPrompt));
        assert_eq!((t.os.closes(), t.os.kills()), (vec![], vec![]));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn t4_answering_the_prompt_closes_or_keeps_the_programs() {
        for close in [false, true] {
            let t = setup(vec![app("a", "process", "", 5), app("b", "process", "", 5)]);
            t.on_obs_close("ask");
            t.e.tick().await;
            let obs = t.open_obs().await;
            let (a, b) = (pid_of(&t, "a"), pid_of(&t, "b"));
            t.close_obs(obs).await;
            assert_eq!(t.e.answer_close(None), Err(StartError::Invalid("close: invalid_type".into())));
            assert_eq!(t.e.prompt_view()["ids"], json!(["b", "a"]), "a bad answer keeps the question");
            t.e.answer_close(Some(close)).unwrap();
            assert_eq!(t.e.prompt_view(), Value::Null, "{close}");
            t.e.idle().await;
            if close {
                assert_eq!(t.os.closes(), [b, a]);
                assert_eq!((t.state("a"), t.state("b")), (("stopped".into(), Value::Null), ("stopped".into(), Value::Null)));
            } else {
                assert_eq!(t.os.closes(), Vec::<u32>::new());
                assert_eq!((t.state("a").0, t.state("b").0), ("running".into(), "running".into()));
            }
            assert_eq!(t.e.answer_close(Some(true)), Err(StartError::NoPrompt));
            assert_eq!(t.os.kills(), Vec::<u32>::new());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn t4_a_program_setting_beats_the_general_one_both_ways() {
        // List order: keep, shut, dflt.
        let cases: [(&str, &[&str], Value); 3] = [("leave", &["shut"], Value::Null), ("close", &["dflt", "shut"], Value::Null), ("ask", &["shut"], json!(["dflt"]))];
        for (global, closed, asked) in cases {
            let t = setup(vec![with("keep", |a| a.on_obs_close = "leave".into()), with("shut", |a| a.on_obs_close = "close".into()), app("dflt", "process", "", 5)]);
            t.on_obs_close(global);
            t.e.tick().await;
            let obs = t.open_obs().await;
            let want: Vec<u32> = closed.iter().map(|id| pid_of(&t, id)).collect();
            t.close_obs(obs).await;
            assert_eq!(t.os.closes(), want, "{global}");
            assert_eq!(t.e.prompt_view()["ids"], asked, "{global}");
            assert_eq!(t.state("keep").0, "running", "{global}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn t4_a_program_that_ignores_the_close_is_killed_only_with_kill_if_stuck() {
        let t = setup(vec![with("k", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 5)), with("s", |a| a.close_timeout_secs = 5)]);
        t.on_obs_close("close");
        t.os.on_close(&path("k"), Close::Ignore);
        t.os.on_close(&path("s"), Close::Ignore);
        t.e.tick().await;
        let obs = t.open_obs().await;
        let (k, s) = (pid_of(&t, "k"), pid_of(&t, "s"));
        let t0 = Instant::now();
        t.close_obs(obs).await;
        assert!(Instant::now() - t0 >= Duration::from_secs(10), "each waits its 5 s: {:?}", Instant::now() - t0);
        assert_eq!(t.os.closes(), [s, k]);
        assert_eq!(t.os.kills(), [k], "never s, which has no kill_if_stuck");
        assert_eq!(t.state("k"), ("stopped".into(), json!("killed")));
        assert_eq!(t.run("k")["pid"], Value::Null);
        assert_eq!(t.state("s"), ("running".into(), json!("still_open")));
        assert_eq!(t.run("s")["pid"], s);
        t.e.tick().await;
        assert_eq!(t.state("s"), ("running".into(), json!("still_open")));
        assert!(t.alive(s));
    }

    #[tokio::test(start_paused = true)]
    async fn t4_a_program_without_windows_is_left_running_unless_kill_if_stuck() {
        let t = setup(vec![with("nw", |a| a.close_timeout_secs = 4), with("nk", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 4))]);
        t.on_obs_close("close");
        t.os.on_close(&path("nw"), Close::NoWindow);
        t.os.on_close(&path("nk"), Close::NoWindow);
        t.e.tick().await;
        let obs = t.open_obs().await;
        let (nw, nk) = (pid_of(&t, "nw"), pid_of(&t, "nk"));
        let t0 = Instant::now();
        t.close_obs(obs).await;
        assert!(Instant::now() - t0 >= Duration::from_secs(4), "nk is killed only after its timeout");
        assert_eq!(t.os.closes(), [nk, nw]);
        assert_eq!(t.os.kills(), [nk]);
        assert_eq!(t.state("nk"), ("stopped".into(), json!("killed")));
        assert_eq!(t.state("nw"), ("running".into(), json!("no_window")));
        assert_eq!(t.run("nw")["pid"], nw);
        assert!(t.alive(nw));
    }

    #[tokio::test(start_paused = true)]
    async fn t4_tray_programs_are_asked_to_quit_as_windows_does_at_sign_out() {
        let t = setup(vec![app("tray", "process", "", 5), with("hides", |a| a.close_timeout_secs = 10), app("win", "process", "", 5)]);
        t.on_obs_close("close");
        t.os.on_close(&path("tray"), Close::Tray(Duration::from_secs(1)));
        t.os.on_close(&path("hides"), Close::HidesOnClose(Duration::from_secs(1)));
        t.e.tick().await;
        let obs = t.open_obs().await;
        let (tray, hides, win) = (pid_of(&t, "tray"), pid_of(&t, "hides"), pid_of(&t, "win"));
        let t0 = Instant::now();
        t.os.exit(obs);
        t.e.tick().await;
        t.e.idle().await;
        let took = Instant::now() - t0;
        assert_eq!(t.os.closes(), [win, hides, tray]);
        // win closes from its X; hides gets the X 3 s first; tray has no window, so it is asked at once.
        assert_eq!(t.os.end_sessions(), [hides, tray]);
        assert!(took >= Duration::from_secs(6) && took < Duration::from_secs(8), "{took:?}");
        assert_eq!(t.os.kills(), Vec::<u32>::new());
        for id in ["tray", "hides", "win"] {
            assert_eq!(t.state(id), ("stopped".into(), Value::Null), "{id}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn t4_a_program_asking_the_user_or_refusing_is_left_open() {
        let t = setup(vec![with("ask", |a| a.close_timeout_secs = 4), with("no", |a| a.close_timeout_secs = 4)]);
        t.on_obs_close("close");
        t.os.on_close(&path("ask"), Close::AsksUser);
        t.os.on_close(&path("no"), Close::Refuses);
        t.e.tick().await;
        let obs = t.open_obs().await;
        let (ask, no) = (pid_of(&t, "ask"), pid_of(&t, "no"));
        t.close_obs(obs).await;
        assert_eq!(t.os.end_sessions(), [no, ask], "both get the question; ask's fake shows a dialog, so it isn't asked");
        assert_eq!(t.state("ask"), ("running".into(), json!("still_open")));
        assert_eq!(t.state("no"), ("running".into(), json!("still_open")));
        assert!(t.alive(ask) && t.alive(no));
        assert!(t.os.kills().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_profile_run_opens_its_pages_after_the_programs_and_a_single_start_does_not() {
        let t = setup(vec![app("a", "process", "", 5)]);
        t.cfg.update(|c| Ok(c.profiles[0].pages = vec!["https://dashboard.twitch.tv/".into(), "https://www.twitch.tv/popout/me/chat".into()])).unwrap();
        t.e.tick().await;
        t.e.start_app("a").unwrap();
        t.e.idle().await;
        assert!(t.os.pages().is_empty(), "one program alone opens no pages");
        let obs = t.open_obs().await;
        assert_eq!(t.os.pages(), ["https://dashboard.twitch.tv/", "https://www.twitch.tv/popout/me/chat"]);
        t.os.exit(obs);
        t.e.tick().await;
        t.e.start_programs().unwrap();
        t.e.idle().await;
        assert_eq!(t.os.pages().len(), 4, "Start the programs opens them too");
    }

    #[tokio::test(start_paused = true)]
    async fn switching_profiles_after_start_keeps_the_original_programs_and_pages() {
        let t = setup(vec![app("a", "process", "", 5)]);
        t.cfg.update(|config| {
            config.profiles[0].pages = vec!["https://stream.example/".into()];
            let other = config.add_profile("Recording");
            config.profile_mut(&other)?.pages = vec!["https://recording.example/".into()];
            Ok(())
        }).unwrap();
        t.e.start_programs().unwrap();
        t.cfg.update(|config| config.set_active("recording")).unwrap();
        t.e.idle().await;
        assert_eq!(t.spawned_paths(), [path("a")]);
        assert_eq!(t.os.pages(), ["https://stream.example/"]);
        t.e.start_programs().unwrap();
        t.e.idle().await;
        assert_eq!(t.os.pages(), ["https://stream.example/", "https://recording.example/"]);
    }

    #[tokio::test(start_paused = true)]
    async fn skip_once_leaves_the_programs_alone_for_one_obs_opening() {
        let t = setup(vec![app("a", "process", "", 5)]);
        t.e.tick().await;
        t.e.set_skip_next(true);
        assert!(t.e.skip_next());
        let obs = t.open_obs().await;
        assert_eq!(t.os.count(&path("a")), 0, "skipped this time");
        assert!(!t.e.skip_next(), "only once");
        t.close_obs(obs).await;
        t.open_obs().await;
        assert_eq!(t.os.count(&path("a")), 1, "the next OBS opening starts them again");
        t.e.set_skip_next(true);
        t.e.set_skip_next(false);
        assert!(!t.e.skip_next());
    }

    #[tokio::test(start_paused = true)]
    async fn force_close_requires_the_run_that_failed_to_close() {
        let t = setup(vec![with("tray", |a| a.close_timeout_secs = 2)]);
        t.os.on_close(&path("tray"), Close::Ignore);
        t.e.start_app("tray").unwrap();
        t.e.idle().await;
        let pid = pid_of(&t, "tray");
        let since = || t.run("tray")["since_ms"].as_u64().unwrap();
        assert_eq!(t.e.force_close_app("tray", pid, since()), Err(StartError::ForceUnavailable));
        t.e.close_app("tray").unwrap();
        t.e.idle().await;
        assert_eq!(t.state("tray").1, "still_open");
        assert_eq!(t.e.force_close_app("tray", pid, since() - 1), Err(StartError::ForceUnavailable));
        assert_eq!(t.e.force_close_app("tray", pid + 1, since()), Err(StartError::ForceUnavailable));
        assert!(t.os.kills().is_empty());
        let other = t.os.add("tray.exe", Some(&path("tray")));
        t.e.force_close_app("tray", pid, since()).unwrap();
        t.e.idle().await;
        assert_eq!(t.os.kills(), [pid]);
        assert!(t.alive(other));
        assert_eq!(t.state("tray"), ("stopped".into(), json!("killed")));
        assert!(!t.cfg.get().apps[0].kill_if_stuck);
    }

    #[tokio::test]
    async fn declining_elevation_skips_the_retry_and_starts_the_next_program() {
        let t = setup(vec![with("admin", |a| {
            a.run_as_admin = true;
            a.window = "minimized".into();
            a.args.push("one argument".into());
        }), app("regular", "process", "", 30)]);
        t.os.script(&path("admin"), vec![Outcome::Fail(SpawnError::AdminCancelled)]);
        t.e.start_programs().unwrap();
        t.e.idle().await;
        let spawned = t.os.spawned();
        assert_eq!(t.spawned_paths(), [path("admin"), path("regular")]);
        assert!(spawned[0].run_as_admin && spawned[0].window == Window::Minimized);
        assert_eq!(spawned[0].args, ["one argument"]);
        assert!(!spawned[1].run_as_admin);
        assert_eq!(t.state("admin"), ("failed".into(), json!("admin_cancelled")));
        assert_eq!(t.state("regular").0, "running");
    }

    #[tokio::test(start_paused = true)]
    async fn t4_a_crashed_program_is_restarted_up_to_3_times_per_obs_session_then_crash_limit() {
        let t = setup(vec![with("r", |a| a.restart_on_crash = true)]);
        t.e.tick().await;
        t.open_obs().await;
        for n in 1..=3 {
            t.os.exit(pid_of(&t, "r"));
            t.e.tick().await;
            t.e.idle().await;
            assert_eq!(t.state("r"), ("running".into(), Value::Null), "restart {n}");
            assert_eq!(t.os.count(&path("r")), n + 1);
        }
        t.os.exit(pid_of(&t, "r"));
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(t.state("r"), ("failed".into(), json!("crash_limit")));
        assert_eq!(t.run("r")["pid"], Value::Null);
        for _ in 0..5 {
            sleep(Duration::from_secs(5)).await;
            t.e.tick().await;
        }
        assert_eq!(t.os.count(&path("r")), 4, "not started again");
        assert_eq!(t.os.kills(), Vec::<u32>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn t4_no_crash_restart_while_obs_is_closed() {
        let t = setup(vec![with("r", |a| a.restart_on_crash = true)]);
        t.e.tick().await;
        let obs = t.open_obs().await;
        t.close_obs(obs).await;
        t.os.exit(pid_of(&t, "r"));
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(t.state("r"), ("stopped".into(), Value::Null));
        assert_eq!(t.os.count(&path("r")), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn t4_no_crash_restart_after_stagehand_closed_it() {
        let t = setup(vec![with("r", |a| a.restart_on_crash = true), with("q", |a| (a.restart_on_crash, a.close_timeout_secs) = (true, 3))]);
        t.os.on_close(&path("q"), Close::Ignore);
        t.e.tick().await;
        t.open_obs().await;
        t.e.close_app("r").unwrap();
        t.e.idle().await;
        assert_eq!(t.state("r"), ("stopped".into(), Value::Null));
        // q stays open after the close (say, it asks to save), then the user closes it.
        t.e.close_app("q").unwrap();
        t.e.idle().await;
        assert_eq!(t.state("q"), ("running".into(), json!("still_open")));
        t.os.exit(pid_of(&t, "q"));
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(t.state("q"), ("stopped".into(), Value::Null));
        sleep(Duration::from_secs(5)).await;
        t.e.tick().await;
        assert_eq!((t.os.count(&path("r")), t.os.count(&path("q"))), (1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn t4_no_crash_restart_without_restart_on_crash() {
        let t = setup(vec![app("a", "process", "", 5), with("r", |a| a.restart_on_crash = true)]);
        t.e.tick().await;
        t.open_obs().await;
        t.os.exit(pid_of(&t, "a"));
        t.os.exit(pid_of(&t, "r"));
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(t.state("a"), ("stopped".into(), Value::Null));
        assert_eq!((t.os.count(&path("a")), t.os.count(&path("r"))), (1, 2), "only r, which has the flag");
    }

    #[tokio::test(start_paused = true)]
    async fn t4_the_crash_count_starts_again_when_obs_opens() {
        let t = setup(vec![with("r", |a| a.restart_on_crash = true)]);
        t.e.tick().await;
        let obs = t.open_obs().await;
        for _ in 0..4 {
            t.os.exit(pid_of(&t, "r"));
            t.e.tick().await;
            t.e.idle().await;
        }
        assert_eq!(t.state("r"), ("failed".into(), json!("crash_limit")));
        t.close_obs(obs).await;
        t.open_obs().await;
        assert_eq!(t.os.count(&path("r")), 5, "the profile starts it with OBS");
        t.os.exit(pid_of(&t, "r"));
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(t.state("r"), ("running".into(), Value::Null));
        assert_eq!(t.os.count(&path("r")), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn t4_close_and_restart_one_program_by_hand() {
        let t = setup(vec![app("a", "process", "", 5), app("d", "process", "", 5), app("slow", "delay", "5", 30)]);
        t.cfg.update(|c| c.profile_mut("stream").map(|p| p.apps.retain(|x| x != "slow"))).unwrap();
        let d = t.os.add("d.exe", Some(&path("d")));
        t.e.tick().await;
        t.open_obs().await;
        assert_eq!(t.e.close_app("nope"), Err(StartError::NotFound));
        assert_eq!(t.e.restart_app("nope"), Err(StartError::NotFound));
        assert_eq!(t.e.close_app("slow"), Err(StartError::NotRunning));
        assert_eq!(t.e.restart_app("slow"), Err(StartError::NotRunning));
        // An adopted program closes too when asked by hand.
        t.e.close_app("d").unwrap();
        assert_eq!(t.state("d").0, "closing");
        t.e.idle().await;
        assert_eq!(t.state("d"), ("stopped".into(), Value::Null));
        assert_eq!(t.os.closes(), [d]);
        assert_eq!(t.e.close_app("d"), Err(StartError::NotRunning));
        assert_eq!(t.e.restart_app("d"), Err(StartError::NotRunning));
        // Restart: closed, then started again.
        let a1 = pid_of(&t, "a");
        t.e.restart_app("a").unwrap();
        t.e.idle().await;
        assert_eq!(t.os.closes(), [d, a1]);
        assert!(!t.alive(a1));
        assert_eq!(t.os.count(&path("a")), 2);
        assert_eq!(t.state("a"), ("running".into(), Value::Null));
        assert_ne!(pid_of(&t, "a"), a1);
        // Not while a start runs.
        t.e.start_app("slow").unwrap();
        assert_eq!(t.e.close_app("a"), Err(StartError::Busy));
        assert_eq!(t.e.restart_app("a"), Err(StartError::Busy));
        t.e.idle().await;
        // Not while a close runs, and no start either.
        t.os.on_close(&path("a"), Close::ExitAfter(Duration::from_secs(4)));
        t.e.close_app("a").unwrap();
        assert_eq!(t.e.close_app("slow"), Err(StartError::Closing));
        assert_eq!(t.e.restart_app("slow"), Err(StartError::Closing));
        assert_eq!(t.e.start_app("d"), Err(StartError::Closing));
        assert_eq!(t.e.start_programs(), Err(StartError::Closing));
        assert_eq!(t.e.view()["chain"]["running"], false, "a close is not a start");
        t.e.idle().await;
        assert_eq!(t.state("a"), ("stopped".into(), Value::Null));
        assert_eq!(t.os.kills(), Vec::<u32>::new());
        assert_eq!(t.os.count(&path("a")), 2, "no crash restart after a close by hand");
    }

    #[tokio::test(start_paused = true)]
    async fn programs_start_minimized_or_hidden_and_show_brings_them_to_the_front() {
        let t = setup(vec![with("h", |a| a.window = "hidden".into()), with("m", |a| a.window = "minimized".into()), app("n", "process", "", 5), with("tray", |a| a.window = "hidden".into()), app("off", "process", "", 5)]);
        t.cfg.update(|c| c.profile_mut("stream").map(|p| p.apps.retain(|x| x != "off"))).unwrap();
        t.os.on_close(&path("tray"), Close::Tray(Duration::from_secs(1)));
        t.e.start_programs().unwrap();
        t.e.idle().await;
        let windows: Vec<Window> = t.os.spawned().iter().map(|s| s.window).collect();
        assert_eq!(windows, [Window::Hidden, Window::Minimized, Window::Normal, Window::Hidden]);
        assert_eq!(t.e.show_app("h").await, Ok(1));
        assert_eq!(t.e.show_app("n").await, Ok(1), "any running program can be brought to the front");
        assert_eq!(t.e.show_app("tray").await, Ok(0), "a tray program has no window to show");
        assert_eq!(t.e.show_app("off").await, Err(StartError::NotRunning));
        assert_eq!(t.e.show_app("nope").await, Err(StartError::NotFound));
        assert_eq!(t.os.shows(), [(pid_of(&t, "h"), true), (pid_of(&t, "n"), true), (pid_of(&t, "tray"), true)]);
    }

    #[tokio::test(start_paused = true)]
    async fn hidden_windows_come_back_before_a_close_and_when_stagehand_quits() {
        let t = setup(vec![with("h", |a| a.window = "hidden".into()), with("h2", |a| a.window = "hidden".into()), app("n", "process", "", 5)]);
        t.e.start_programs().unwrap();
        t.e.idle().await;
        let (h, h2) = (pid_of(&t, "h"), pid_of(&t, "h2"));
        t.e.close_app("n").unwrap();
        t.e.idle().await;
        assert_eq!(t.os.shows(), [], "a program on screen is closed as it is");
        t.e.close_app("h").unwrap();
        t.e.idle().await;
        assert_eq!(t.os.shows(), [(h, false)]);
        assert_eq!(t.os.closes().last(), Some(&h), "shown first, then closed");
        assert_eq!(t.state("h").0, "stopped");
        t.e.release_windows();
        assert_eq!(t.os.shows(), [(h, false), (h2, false)], "only the hidden program still running");
    }

    #[tokio::test(start_paused = true)]
    async fn t4_a_kill_only_ever_targets_the_programs_own_tracked_pid() {
        let t = setup(vec![with("k", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 3)), with("x", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 5)), app("pt", "port", "9900", 5)]);
        t.os.on_close(&path("k"), Close::Ignore);
        t.os.on_close(&path("x"), Close::ExitAfter(Duration::from_secs(2)));
        t.os.set_port(9900, true);
        t.e.tick().await;
        let obs = t.open_obs().await;
        let (k, x, pt) = (pid_of(&t, "k"), pid_of(&t, "x"), pid_of(&t, "pt"));
        // Second copies the user opened: never Stagehand's to close or kill.
        let k2 = t.os.add("k.exe", Some(&path("k")));
        let x2 = t.os.add("x.exe", Some(&path("x")));
        t.e.close_app("k").unwrap();
        t.e.idle().await;
        assert_eq!(t.state("k"), ("stopped".into(), json!("killed")));
        // x's own process exits in time while its second copy keeps running: no kill.
        t.e.close_app("x").unwrap();
        t.e.idle().await;
        assert_eq!(t.state("x"), ("stopped".into(), Value::Null));
        // pt's process handed off: its port answers but there is no pid of its own to close.
        t.os.exit(pt);
        t.e.tick().await;
        assert_eq!((t.state("pt").0.as_str(), t.run("pt")["pid"].clone()), ("running", Value::Null));
        assert_eq!(t.e.close_app("pt"), Err(StartError::NotRunning));
        assert_eq!(t.os.closes(), [k, x]);
        assert_eq!(t.os.kills(), [k]);
        assert!(t.alive(k2) && t.alive(x2) && t.alive(obs));
    }

    // ------------------------------------------------------------ T4b

    // B1 / S4, L12
    #[tokio::test(start_paused = true)]
    async fn t4b_b1_a_stale_close_answer_never_closes_an_adopted_copy() {
        let t = setup(vec![with("a", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 3))]);
        t.on_obs_close("ask");
        t.e.tick().await;
        let obs = t.open_obs().await;
        t.close_obs(obs).await;
        assert_eq!(t.e.prompt_view()["ids"], json!(["a"]));
        t.e.close_app("a").unwrap();
        t.e.idle().await;
        let mine = t.os.add("a.exe", Some(&path("a")));
        t.os.on_close(&path("a"), Close::Ignore);
        t.e.start_app("a").unwrap();
        t.e.idle().await;
        assert_eq!(t.state("a"), ("skipped".into(), json!("already_running")));
        let n = t.os.closes().len();
        let _ = t.e.answer_close(Some(true));
        t.e.idle().await;
        assert_eq!(t.os.closes().len(), n);
        assert!(t.os.kills().is_empty() && t.alive(mine));
    }

    // A1 / S4, S6
    #[tokio::test(start_paused = true)]
    async fn t4b_a1_obs_close_never_closes_a_second_copy_inherited_after_ours_exits() {
        let t = setup(vec![with("a", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 3))]);
        t.on_obs_close("close");
        t.os.on_close(&path("a"), Close::Ignore);
        t.e.tick().await;
        let obs = t.open_obs().await;
        let own = pid_of(&t, "a");
        let user = t.os.add("a.exe", Some(&path("a")));
        t.os.exit(own);
        t.e.tick().await;
        assert_eq!((t.state("a").0.as_str(), pid_of(&t, "a")), ("running", user), "status follows the new pid");
        t.close_obs(obs).await;
        assert!(!t.os.closes().contains(&user));
        assert!(t.os.kills().is_empty() && t.alive(user));
    }

    // A2 / S4, S6: OBS opens again while a stuck program waits out its close timeout.
    #[tokio::test(start_paused = true)]
    async fn t4b_a2_no_kill_when_obs_opens_again_during_the_close() {
        for watcher_saw_it in [false, true] {
            let t = setup(vec![with("a", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 5))]);
            t.on_obs_close("close");
            t.os.on_close(&path("a"), Close::Ignore);
            t.e.tick().await;
            let obs = t.open_obs().await;
            let a = pid_of(&t, "a");
            t.os.exit(obs);
            t.e.tick().await;
            sleep(Duration::from_millis(1500)).await;
            assert_eq!(t.state("a").0, "closing", "{watcher_saw_it}");
            t.os.add("obs64.exe", Some(OBS));
            if watcher_saw_it {
                t.e.tick().await;
            }
            t.e.idle().await;
            assert_eq!(t.os.closes(), [a], "{watcher_saw_it}");
            assert!(t.os.kills().is_empty() && t.alive(a), "{watcher_saw_it}");
            if !watcher_saw_it {
                assert_eq!(t.state("a"), ("running".into(), json!("still_open")));
                assert_eq!(pid_of(&t, "a"), a);
            }
        }
    }

    // ------------------------------------------------------------ T7: Stop all

    #[tokio::test(start_paused = true)]
    async fn t7_stop_all_closes_only_what_stagehand_started_last_first_whatever_the_obs_setting() {
        for global in ["leave", "ask", "close"] {
            let t = setup(vec![app("a", "process", "", 5), app("b", "process", "", 5), with("c", |a| a.on_obs_close = "leave".into())]);
            t.on_obs_close(global);
            let b = t.os.add("b.exe", Some(&path("b")));
            t.e.tick().await;
            t.open_obs().await;
            assert_eq!(t.state("b"), ("skipped".into(), json!("already_running")), "{global}");
            let (a, c) = (pid_of(&t, "a"), pid_of(&t, "c"));
            assert_eq!(t.e.stop_all(), Ok(vec!["c".to_string(), "a".to_string()]), "{global}");
            // The close runs in the background.
            sleep(Duration::from_millis(100)).await;
            assert_eq!(t.state("c").0, "closing", "{global}");
            assert_eq!(t.state("a").0, "running", "{global}: one after another");
            assert_eq!(t.e.view()["chain"]["running"], false, "a close is not a start");
            t.e.idle().await;
            assert_eq!(t.os.closes(), [c, a], "{global}: never the adopted b");
            assert!(t.os.kills().is_empty() && t.alive(b), "{global}");
            assert_eq!((t.state("a"), t.state("c")), (("stopped".into(), Value::Null), ("stopped".into(), Value::Null)), "{global}");
            assert_eq!(t.state("b").0, "skipped", "{global}");
            assert_eq!(t.e.prompt_view(), Value::Null, "{global}");
            // Nothing of Stagehand's runs anymore: nothing to do, and the slot stays free.
            assert_eq!(t.e.stop_all(), Ok(vec![]), "{global}");
            assert_eq!(t.e.view()["chain"]["running"], false);
            t.e.idle().await;
            assert_eq!(t.os.closes().len(), 2, "{global}");
            sleep(Duration::from_secs(5)).await;
            t.e.tick().await;
            t.e.idle().await;
            assert_eq!(["a", "c"].map(|id| t.os.count(&path(id))), [1, 1], "{global}: no crash restart after Stop all");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn t7_stop_all_with_nothing_started_does_nothing() {
        let t = setup(vec![app("a", "process", "", 5)]);
        let a = t.os.add("a.exe", Some(&path("a")));
        t.e.tick().await;
        assert_eq!(t.e.stop_all(), Ok(vec![]));
        t.e.start_programs().unwrap();
        t.e.idle().await;
        assert_eq!(t.state("a"), ("skipped".into(), json!("already_running")));
        assert_eq!(t.e.stop_all(), Ok(vec![]), "an adopted copy is not Stagehand's to close");
        t.e.idle().await;
        assert!(t.os.closes().is_empty() && t.os.kills().is_empty() && t.alive(a));
    }

    #[tokio::test(start_paused = true)]
    async fn t7_stop_all_kills_only_with_kill_if_stuck_and_keeps_every_guard() {
        let t = setup(vec![with("k", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 3)), with("s", |a| a.close_timeout_secs = 3), with("nw", |a| a.close_timeout_secs = 3)]);
        t.os.on_close(&path("k"), Close::Ignore);
        t.os.on_close(&path("s"), Close::Ignore);
        t.os.on_close(&path("nw"), Close::NoWindow);
        t.e.tick().await;
        // OBS stays open: Stop all is not an OBS close, so a stuck kill_if_stuck program is still force-closed.
        let obs = t.open_obs().await;
        let (k, s, nw) = (pid_of(&t, "k"), pid_of(&t, "s"), pid_of(&t, "nw"));
        assert_eq!(t.e.stop_all(), Ok(vec!["nw".to_string(), "s".to_string(), "k".to_string()]));
        t.e.idle().await;
        assert_eq!(t.os.closes(), [nw, s, k]);
        assert_eq!(t.os.kills(), [k], "never s or nw, which have no kill_if_stuck");
        assert_eq!(t.state("k"), ("stopped".into(), json!("killed")));
        assert_eq!(t.state("s"), ("running".into(), json!("still_open")));
        assert_eq!(t.state("nw"), ("running".into(), json!("no_window")));
        assert!(t.alive(s) && t.alive(nw) && t.alive(obs));
    }

    #[tokio::test(start_paused = true)]
    async fn t7_stop_all_does_not_kill_when_obs_opens_again_or_the_pid_was_reused() {
        // A2: OBS opens (a new OBS session) while a stuck program waits out its close timeout.
        let t = setup(vec![with("k", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 5))]);
        t.os.on_close(&path("k"), Close::Ignore);
        t.e.tick().await;
        t.e.start_programs().unwrap();
        t.e.idle().await;
        let k = pid_of(&t, "k");
        assert_eq!(t.e.stop_all(), Ok(vec!["k".to_string()]));
        sleep(Duration::from_millis(1500)).await;
        t.os.add("obs64.exe", Some(OBS));
        t.e.tick().await;
        t.e.idle().await;
        assert_eq!(t.os.closes(), [k]);
        assert!(t.os.kills().is_empty() && t.alive(k));
        // A3: the pid now runs another program.
        let t = setup(vec![with("k", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 3))]);
        t.os.on_close(&path("k"), Close::Ignore);
        t.e.start_programs().unwrap();
        t.e.idle().await;
        let k = pid_of(&t, "k");
        t.e.stop_all().unwrap();
        sleep(Duration::from_millis(1500)).await;
        t.os.reuse(k, "other.exe", Some(r"C:\Other\other.exe"));
        t.e.idle().await;
        assert!(t.os.kills().is_empty() && t.alive(k));
    }

    #[tokio::test(start_paused = true)]
    async fn t7_stop_all_shares_the_start_and_close_slot() {
        let t = setup(vec![app("a", "process", "", 5), app("slow", "delay", "5", 30)]);
        t.cfg.update(|c| c.profile_mut("stream").map(|p| p.apps.retain(|x| x == "a"))).unwrap();
        t.e.start_programs().unwrap();
        t.e.idle().await;
        t.e.start_app("slow").unwrap();
        assert_eq!(t.e.stop_all(), Err(StartError::Busy));
        t.e.idle().await;
        assert!(t.os.closes().is_empty());
        t.os.on_close(&path("a"), Close::ExitAfter(Duration::from_secs(3)));
        assert_eq!(t.e.stop_all(), Ok(vec!["slow".to_string(), "a".to_string()]));
        assert_eq!(t.e.stop_all(), Err(StartError::Closing));
        assert_eq!(t.e.start_programs(), Err(StartError::Closing));
        assert_eq!(t.e.start_everything(), Err(StartError::Closing));
        t.e.idle().await;
        assert_eq!(t.os.closes().len(), 2);
        assert!(t.os.kills().is_empty());
    }

    // A3 / S6: the tracked pid is reused by another program before the kill.
    #[tokio::test(start_paused = true)]
    async fn t4b_a3_no_kill_when_the_pid_now_runs_another_program() {
        for other_path in [Some(r"C:\Other\other.exe"), None] {
            let t = setup(vec![with("k", |a| (a.kill_if_stuck, a.close_timeout_secs) = (true, 3))]);
            t.os.on_close(&path("k"), Close::Ignore);
            t.e.start_app("k").unwrap();
            t.e.idle().await;
            let k = pid_of(&t, "k");
            t.e.close_app("k").unwrap();
            sleep(Duration::from_millis(1500)).await;
            t.os.reuse(k, "other.exe", other_path);
            t.e.idle().await;
            assert_eq!(t.os.closes(), [k], "{other_path:?}");
            assert!(t.os.kills().is_empty() && t.alive(k), "{other_path:?}");
            assert_eq!(t.state("k"), ("stopped".into(), Value::Null), "{other_path:?}");
        }
    }
}
