//! The Windows side: which processes run, starting a program, and whether a port or web address
//! answers; for the pre-flight check also where OBS keeps its settings, free disk space, TCP connects
//! and DNS. `Os` is what the engine talks to: `WinOs` is the real one, `fake::FakeOs` the one tests drive.

use std::future::Future;
use std::net::SocketAddr;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

pub type Fut<'a> = Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
pub type Addrs<'a> = Pin<Box<dyn Future<Output = Vec<SocketAddr>> + Send + 'a>>;
pub type Quit<'a> = Pin<Box<dyn Future<Output = EndSession> + Send + 'a>>;

/// A running process: lower-case exe name, and its full path when Windows lets us read it.
#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub exe: String,
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SpawnError {
    NotFound,
    /// Windows error 740: the program asks for administrator rights.
    NeedsAdmin,
    AdminCancelled,
    Other(String),
}

impl SpawnError {
    /// The message code the page shows.
    pub fn code(&self) -> &'static str {
        match self {
            SpawnError::NotFound => "not_found",
            SpawnError::NeedsAdmin => "needs_admin",
            SpawnError::AdminCancelled => "admin_cancelled",
            SpawnError::Other(_) => "spawn_failed",
        }
    }
}

pub trait Os: Send + Sync {
    fn processes(&self) -> Vec<Proc>;
    /// Starts `path` directly, or through the Windows elevation prompt when requested.
    /// An empty working directory uses the executable's folder.
    /// `window`: how its windows start; minimized or hidden ones are also watched for a while (`tuck`).
    fn spawn(&self, path: &str, cwd: &str, args: &[String], window: Window, run_as_admin: bool) -> Result<u32, SpawnError>;
    /// Brings back the windows Stagehand hid for the process started as `pid`. `front`: its windows,
    /// hidden or not, are restored and brought to the front (the Show button); else only the hidden
    /// ones come back, minimized and without taking the focus (before closing it, or quitting).
    /// The number of windows, 0 when it has none (a tray program).
    fn show(&self, pid: u32, front: bool) -> u32;
    /// Sends WM_CLOSE (the window's X) to the process's real windows and reports access denials.
    fn close_windows(&self, pid: u32) -> CloseWindows;
    /// Asks the process to quit the way Windows does when signing out (see `end_session`).
    fn end_session(&self, pid: u32) -> Quit<'_>;
    fn kill(&self, pid: u32, path: &str) -> bool;
    /// Opens an http(s) address in the default browser.
    fn open_page(&self, url: &str) -> bool;
    /// The programs that start with Windows for this user (and aren't switched off in Task Manager),
    /// by full path. Read-only.
    fn startup_programs(&self) -> Vec<String>;
    fn port_open(&self, port: u16) -> Fut<'_>;
    fn url_ok<'a>(&'a self, url: &'a str) -> Fut<'a>;
    /// Where OBS keeps its settings (%APPDATA%\obs-studio). Only ever read, never written.
    fn obs_config_dir(&self) -> Option<PathBuf>;
    /// Bytes free for this user on the drive with this root ("D:\"); None when it can't be read.
    fn disk_free(&self, root: &str) -> Option<u64>;
    /// Whether `addr` takes a TCP connection within `timeout` (closed again at once).
    fn connect(&self, addr: SocketAddr, timeout: Duration) -> Fut<'_>;
    /// The addresses `host` resolves to (DNS) within `timeout`; empty when it doesn't.
    fn resolve<'a>(&'a self, host: &'a str, port: u16, timeout: Duration) -> Addrs<'a>;
}

/// How a started program's windows are shown (the program's `window` setting).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Window {
    #[default]
    Normal,
    /// In the taskbar, not on screen.
    Minimized,
    /// Not even in the taskbar: back with Show on the status board, or the program's own tray icon.
    Hidden,
}

impl Window {
    pub fn from_setting(s: &str) -> Self {
        match s {
            "minimized" => Window::Minimized,
            "hidden" => Window::Hidden,
            _ => Window::Normal,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Window::Normal => "normal",
            Window::Minimized => "minimized",
            Window::Hidden => "hidden",
        }
    }
}

#[derive(Default)]
pub struct CloseWindows {
    pub posted: u32,
    pub access_denied: bool,
}

/// How a process answered "Windows is closing you" (see `end_session`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EndSession {
    /// Windows that got the question.
    pub asked: u32,
    /// It said no (unsaved work, usually), or didn't answer in time: it was told it may stay.
    pub refused: bool,
    /// One of its windows is asking the user something (a "save changes?" after the X): not asked.
    pub asking_user: bool,
    pub access_denied: bool,
}

/// The program's folder (what an empty working folder means).
pub fn folder_of(path: &str) -> String {
    std::path::Path::new(path).parent().map(|p| p.display().to_string()).unwrap_or_default()
}

pub fn same_path(a: &str, b: &str) -> bool {
    let normalize = |path: &str| path.trim().replace('/', "\\").to_lowercase();
    normalize(a) == normalize(b)
}

/// One argument, quoted the way Windows programs split their command line.
pub fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        return arg.to_string();
    }
    let mut out = String::from('"');
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        // Backslashes only escape when a quote follows them.
        out.extend(std::iter::repeat_n('\\', if c == '"' { slashes * 2 + 1 } else { slashes }));
        out.push(c);
        slashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Keep the browser-facing controller at desktop privileges. An elevated invocation hands off
/// before loading configuration or serving requests, so a launch still goes through Windows UAC.
pub fn restart_unelevated() -> std::io::Result<bool> {
    use std::io::Error;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation, TokenPrimary};
    use windows_sys::Win32::System::Environment::GetCommandLineW;
    use windows_sys::Win32::System::Threading::{CreateProcessWithTokenW, GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

    fn token(process: HANDLE, access: u32) -> std::io::Result<OwnedHandle> {
        let mut h = std::ptr::null_mut();
        if unsafe { OpenProcessToken(process, access, &mut h) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(h) })
    }

    fn elevated(token: &OwnedHandle) -> std::io::Result<bool> {
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
        let mut returned = 0;
        if unsafe { GetTokenInformation(token.as_raw_handle(), TokenElevation, (&mut elevation as *mut TOKEN_ELEVATION).cast(), size, &mut returned) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(elevation.TokenIsElevated != 0)
    }

    if !elevated(&token(unsafe { GetCurrentProcess() }, TOKEN_QUERY)?)? {
        return Ok(false);
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(GetShellWindow(), &mut pid) };
    let shell = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if shell.is_null() {
        return Err(Error::last_os_error());
    }
    let shell = unsafe { OwnedHandle::from_raw_handle(shell) };
    let shell_token = token(shell.as_raw_handle(), TOKEN_DUPLICATE | TOKEN_QUERY)?;
    if elevated(&shell_token)? {
        return Err(Error::other("the Windows desktop is also running as administrator"));
    }
    let mut primary = std::ptr::null_mut();
    let access = TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY;
    if unsafe { DuplicateTokenEx(shell_token.as_raw_handle(), access, std::ptr::null(), SecurityImpersonation, TokenPrimary, &mut primary) } == 0 {
        return Err(Error::last_os_error());
    }
    let primary = unsafe { OwnedHandle::from_raw_handle(primary) };
    let exe: Vec<u16> = std::env::current_exe()?.as_os_str().encode_wide().chain(Some(0)).collect();
    let command = unsafe {
        let ptr = GetCommandLineW();
        let len = (0..).find(|&i| *ptr.add(i) == 0).unwrap();
        std::slice::from_raw_parts(ptr, len + 1).to_vec()
    };
    let mut command = command;
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    unsafe {
        if CreateProcessWithTokenW(primary.as_raw_handle(), 0, exe.as_ptr(), command.as_mut_ptr(), 0, std::ptr::null(), std::ptr::null(), &startup, &mut process) == 0 {
            return Err(Error::last_os_error());
        }
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(true)
}

fn image_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let path = process_image(h);
        CloseHandle(h);
        path
    }
}

fn process_image(h: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    use windows_sys::Win32::System::Threading::{PROCESS_NAME_WIN32, QueryFullProcessImageNameW};
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) } != 0;
    ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

pub(crate) fn spawn_error(code: u32, path: &str) -> SpawnError {
    match code {
        2 | 3 => SpawnError::NotFound,
        267 if !std::path::Path::new(path).exists() => SpawnError::NotFound,
        740 => SpawnError::NeedsAdmin,
        1223 => SpawnError::AdminCancelled,
        _ => SpawnError::Other(format!("error {code}: {}", std::io::Error::from_raw_os_error(code as i32))),
    }
}

/// One top-level window of a process.
struct TopWindow {
    hwnd: windows_sys::Win32::Foundation::HWND,
    #[cfg_attr(not(test), allow(dead_code))]
    visible: bool,
    /// Shown, not a tool window, has a size, and not owned by a shown window: what the person sees
    /// as the program's window (in the taskbar or Alt+Tab, minimized or not).
    main: bool,
    /// Shown and owned by a shown window: a dialog, such as "save changes?".
    dialog: bool,
}

/// The top-level windows of process `pid`, shown or hidden. Tray programs keep only hidden or tool
/// windows (the tray icon's, hotkeys', a single-instance window): closing those breaks the program
/// without ending it, so the close never goes to them.
fn top_windows(pid: u32) -> Vec<TopWindow> {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, WS_EX_TOOLWINDOW};
    struct Found {
        pid: u32,
        list: Vec<TopWindow>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let found = unsafe { &mut *(lparam as *mut Found) };
        let mut owner_pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner_pid) };
        if owner_pid == found.pid {
            let visible = unsafe { IsWindowVisible(hwnd) } != 0;
            let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
            let owned = !owner.is_null() && unsafe { IsWindowVisible(owner) } != 0;
            let tool = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW != 0;
            let mut r: RECT = unsafe { std::mem::zeroed() };
            let sized = unsafe { GetWindowRect(hwnd, &mut r) } != 0 && r.right > r.left && r.bottom > r.top;
            let main = visible && !owned && !tool && sized;
            found.list.push(TopWindow { hwnd, visible, main, dialog: visible && owned && sized });
        }
        1
    }
    let mut found = Found { pid, list: Vec::new() };
    unsafe { EnumWindows(Some(each), &mut found as *mut Found as LPARAM) };
    found.list
}

#[cfg(test)]
pub(crate) fn has_visible_window(pid: u32) -> bool {
    top_windows(pid).iter().any(|w| w.visible)
}

/// "http://host:port/path": a GET, and any answer below 500 counts. "https://": only whether host:port
/// takes a TCP connection (there is no TLS library here, and a listening server is what matters).
async fn check_url(url: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let lower = url.to_ascii_lowercase();
    let (tls, rest) = match () {
        _ if lower.starts_with("http://") => (false, &url[7..]),
        _ if lower.starts_with("https://") => (true, &url[8..]),
        _ => return false,
    };
    let rest = rest.split('#').next().unwrap_or("");
    let (authority, path) = rest.find('/').map_or((rest, "/"), |i| (&rest[..i], &rest[i..]));
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']').map_or((v6, ""), |(h, p)| (h, p)),
        None => authority.rsplit_once(':').map_or((authority, ""), |(h, p)| (h, p)),
    };
    let port = match port.trim_start_matches(':') {
        "" => if tls { 443 } else { 80 },
        p => match p.parse::<u16>() {
            Ok(p) => p,
            Err(_) => return false,
        },
    };
    let Ok(mut s) = tokio::net::TcpStream::connect((host, port)).await else { return false };
    if tls {
        return true;
    }
    let ask = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: KosmikStagehand\r\nConnection: close\r\n\r\n");
    if s.write_all(ask.as_bytes()).await.is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    while !buf.windows(2).any(|w| w == b"\r\n") && buf.len() < 2048 {
        match s.read(&mut chunk).await {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    let line = String::from_utf8_lossy(&buf);
    line.starts_with("HTTP/") && line.split(' ').nth(1).and_then(|c| c.get(..3)?.parse::<u16>().ok()).is_some_and(|c| c < 500)
}

const CONNECT: Duration = Duration::from_millis(500);
const URL_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) fn spawn_direct(path: &str, cwd: &str, args: &[String], minimized: bool) -> Result<(u32, OwnedHandle), u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;
    let mut line = format!("\"{path}\"");
    for arg in args {
        line.push(' ');
        line.push_str(&quote(arg));
    }
    let (app, dir, mut line) = (wide(path), wide(cwd), wide(&line));
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    if minimized {
        si.dwFlags = STARTF_USESHOWWINDOW;
        si.wShowWindow = SW_SHOWMINNOACTIVE as u16;
    }
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let dir_ptr = if cwd.is_empty() { std::ptr::null() } else { dir.as_ptr() };
    let ok = unsafe { CreateProcessW(app.as_ptr(), line.as_mut_ptr(), std::ptr::null(), std::ptr::null(), 0, CREATE_NEW_PROCESS_GROUP, std::ptr::null(), dir_ptr, &si, &mut pi) };
    if ok == 0 {
        return Err(unsafe { GetLastError() });
    }
    unsafe {
        CloseHandle(pi.hThread);
        Ok((pi.dwProcessId, OwnedHandle::from_raw_handle(pi.hProcess)))
    }
}

/// How long a started program's windows are watched: at most `TUCK_FOR`, and `TUCK_SETTLE` after its
/// first window was dealt with (a splash screen comes before the real window). A window is put back at
/// most `TUCK_TRIES` times: the program may show it again as it starts, but a person restoring it
/// by hand soon wins.
const TUCK_FOR: Duration = Duration::from_secs(60);
const TUCK_SETTLE: Duration = Duration::from_secs(10);
const TUCK_POLL: Duration = Duration::from_millis(50);
const TUCK_TRIES: u8 = 3;

/// Per started process: the windows Stagehand hid, and whether it still watches for new ones.
#[derive(Default)]
struct Tucked {
    hidden: Vec<isize>,
    watching: bool,
}

static TUCKED: std::sync::Mutex<Option<std::collections::HashMap<u32, Tucked>>> = std::sync::Mutex::new(None);

fn tucked<R>(f: impl FnOnce(&mut std::collections::HashMap<u32, Tucked>) -> R) -> R {
    let mut map = TUCKED.lock().unwrap_or_else(|e| e.into_inner());
    f(map.get_or_insert_with(Default::default))
}

/// Many programs ignore "start minimized", so after starting one Stagehand watches its windows for a
/// while (on its own thread) and minimizes or hides each one that shows up. `child` is the handle
/// from the launch: when it has exited, there is nothing left to watch.
pub(crate) fn tuck(pid: u32, child: OwnedHandle, window: Window) {
    if window == Window::Normal {
        return;
    }
    tucked(|m| m.insert(pid, Tucked { hidden: Vec::new(), watching: true }));
    std::thread::spawn(move || {
        tuck_windows(pid, &child, window == Window::Hidden);
        tucked(|m| {
            if let Some(t) = m.get_mut(&pid) {
                t.watching = false;
            }
            if m.get(&pid).is_some_and(|t| t.hidden.is_empty()) {
                m.remove(&pid);
            }
        });
    });
}

fn tuck_windows(pid: u32, child: &OwnedHandle, hide: bool) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SW_HIDE, SW_MINIMIZE, ShowWindowAsync};
    let start = std::time::Instant::now();
    let mut first: Option<std::time::Instant> = None;
    let mut tries: std::collections::HashMap<isize, u8> = Default::default();
    loop {
        let still = tucked(|m| m.get(&pid).is_some_and(|t| t.watching));
        let alive = unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } == WAIT_TIMEOUT;
        if !still || !alive || start.elapsed() > TUCK_FOR || first.is_some_and(|f| f.elapsed() > TUCK_SETTLE) {
            return;
        }
        for w in top_windows(pid).into_iter().filter(|w| w.main) {
            first.get_or_insert_with(std::time::Instant::now);
            // A main window is a shown one: hidden windows need hiding, minimized ones are done.
            if !hide && unsafe { IsIconic(w.hwnd) } != 0 {
                continue;
            }
            let n = tries.entry(w.hwnd as isize).or_default();
            if *n >= TUCK_TRIES {
                continue;
            }
            *n += 1;
            // Async: a program that hangs as it starts never holds Stagehand up. Minimizing hands the
            // focus back to the window before it (OBS, or the game), hiding too.
            unsafe { ShowWindowAsync(w.hwnd, if hide { SW_HIDE } else { SW_MINIMIZE }) };
            if hide {
                tucked(|m| {
                    let t = m.entry(pid).or_default();
                    if !t.hidden.contains(&(w.hwnd as isize)) {
                        t.hidden.push(w.hwnd as isize);
                    }
                });
            }
        }
        std::thread::sleep(TUCK_POLL);
    }
}

/// `Os::show` on this machine: stops the watching, brings back the windows Stagehand hid (if they
/// still belong to `pid`), and with `front` also restores the program's other windows and brings the
/// first one to the front. Waits a moment so the windows are shown when it returns (a close may follow).
pub(crate) fn show_windows(pid: u32, front: bool) -> u32 {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsIconic, IsWindow, SW_RESTORE, SW_SHOW, SW_SHOWMINNOACTIVE, ShowWindowAsync};
    let hidden = tucked(|m| m.remove(&pid)).map(|t| t.hidden).unwrap_or_default();
    let ours = |h: HWND| {
        let mut owner = 0u32;
        unsafe { IsWindow(h) != 0 && GetWindowThreadProcessId(h, &mut owner) != 0 && owner == pid }
    };
    let mut list: Vec<HWND> = hidden.into_iter().map(|h| h as HWND).filter(|h| ours(*h)).collect();
    if front {
        for w in top_windows(pid).into_iter().filter(|w| w.main) {
            if !list.contains(&w.hwnd) {
                list.push(w.hwnd);
            }
        }
    }
    for &h in &list {
        let how = match () {
            _ if !front => SW_SHOWMINNOACTIVE,
            _ if unsafe { IsIconic(h) } != 0 => SW_RESTORE,
            _ => SW_SHOW,
        };
        unsafe { ShowWindowAsync(h, how) };
    }
    if !list.is_empty() {
        std::thread::sleep(Duration::from_millis(150));
    }
    if let (true, Some(&h)) = (front, list.first()) {
        bring_to_front(h);
    }
    list.len() as u32
}

/// Windows lets only the program in front give the focus away, and that is the browser here. Sharing
/// its input for a moment (the usual way round it) lets the window come to the front, not just flash.
fn bring_to_front(h: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow};
    unsafe {
        let me = GetCurrentThreadId();
        let front = GetWindowThreadProcessId(GetForegroundWindow(), std::ptr::null_mut());
        let attached = front != 0 && front != me && AttachThreadInput(me, front, 1) != 0;
        BringWindowToTop(h);
        SetForegroundWindow(h);
        if attached {
            AttachThreadInput(me, front, 0);
        }
    }
}

/// Posts the same close message as the window's X to the program's own windows (`TopWindow::main`),
/// never to hidden helper windows.
pub(crate) fn post_close(pid: u32) -> CloseWindows {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError};
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    let mut result = CloseWindows::default();
    for w in top_windows(pid).into_iter().filter(|w| w.main) {
        if unsafe { PostMessageW(w.hwnd, WM_CLOSE, 0, 0) } != 0 {
            result.posted += 1;
        } else if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            result.access_denied = true;
        }
    }
    result
}

/// How long one window gets to answer during `end_session`, and all of them together.
const END_SESSION_ANSWER: u32 = 3000;
pub(crate) const END_SESSION_BUDGET: Duration = Duration::from_secs(10);

/// What Windows does to a program when signing out, and what installers do through the Restart
/// Manager: WM_QUERYENDSESSION ("may I close you?") to every top-level window of the process, then
/// WM_ENDSESSION: "yes, close" when all agreed, else "never mind". Both carry ENDSESSION_CLOSEAPP
/// (only this program is closing, not Windows). Tray programs that ignore the X quit on this.
/// Not sent while the program shows a dialog (its answer to the X is up to the person). Blocks for
/// up to `END_SESSION_BUDGET` (a window gets `END_SESSION_ANSWER`, a hung one none).
pub(crate) fn end_session(pid: u32) -> EndSession {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError};
    use windows_sys::Win32::UI::WindowsAndMessaging::{ENDSESSION_CLOSEAPP, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_ENDSESSION, WM_QUERYENDSESSION};
    let mut out = EndSession::default();
    let windows = top_windows(pid);
    if windows.iter().any(|w| w.dialog) {
        out.asking_user = true;
        return out;
    }
    let deadline = std::time::Instant::now() + END_SESSION_BUDGET;
    let send = |hwnd, msg, wparam: usize| -> Result<isize, u32> {
        let mut answer = 0usize;
        let ok = unsafe { SendMessageTimeoutW(hwnd, msg, wparam, ENDSESSION_CLOSEAPP as isize, SMTO_ABORTIFHUNG, END_SESSION_ANSWER, &mut answer) };
        if ok == 0 { Err(unsafe { GetLastError() }) } else { Ok(answer as isize) }
    };
    let mut asked = Vec::new();
    for w in &windows {
        if std::time::Instant::now() >= deadline {
            out.refused = true;
            break;
        }
        match send(w.hwnd, WM_QUERYENDSESSION, 0) {
            Ok(yes) => {
                asked.push(w.hwnd);
                out.refused |= yes == 0;
            }
            Err(ERROR_ACCESS_DENIED) => out.access_denied = true,
            // Gone meanwhile, hung or busy: no answer is no.
            Err(_) => out.refused |= unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(w.hwnd) } != 0,
        }
    }
    out.asked = asked.len() as u32;
    for hwnd in asked {
        // A program that agreed may exit inside this call: no answer is expected.
        let _ = send(hwnd, WM_ENDSESSION, usize::from(!out.refused));
    }
    out
}

/// HKCU\...\Run: what starts with Windows for this user. An entry switched off in Task Manager
/// (StartupApproved, first byte odd) doesn't count.
fn startup_programs() -> Vec<String> {
    use windows_sys::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW};
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    let open = |path: &str| -> Option<HKEY> {
        let mut key: HKEY = std::ptr::null_mut();
        (unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide(path).as_ptr(), 0, KEY_READ, &mut key) } == 0).then_some(key)
    };
    let Some(run) = open(RUN) else { return Vec::new() };
    let approved = open(APPROVED);
    let mut out = Vec::new();
    for i in 0.. {
        let mut name = [0u16; 512];
        let mut name_len = name.len() as u32;
        let mut data = [0u16; 2048];
        let mut data_len = (data.len() * 2) as u32;
        let mut kind = 0u32;
        let r = unsafe { RegEnumValueW(run, i, name.as_mut_ptr(), &mut name_len, std::ptr::null(), &mut kind, data.as_mut_ptr().cast(), &mut data_len) };
        if r == 259 {
            break; // no more values
        }
        // REG_SZ (1) or REG_EXPAND_SZ (2); a value too big to read is skipped.
        if r != 0 || !(kind == 1 || kind == 2) {
            continue;
        }
        let mut flags = [0u8; 12];
        let mut flags_len = flags.len() as u32;
        let off = approved.is_some_and(|k| {
            let read = unsafe { RegQueryValueExW(k, name.as_ptr(), std::ptr::null(), std::ptr::null_mut(), flags.as_mut_ptr(), &mut flags_len) };
            read == 0 && flags_len > 0 && flags[0] % 2 == 1
        });
        let chars = (data_len as usize / 2).min(data.len());
        let command = String::from_utf16_lossy(&data[..chars]);
        if let Some(exe) = command_exe(command.trim_end_matches('\0')).filter(|_| !off) {
            out.push(exe);
        }
    }
    unsafe {
        RegCloseKey(run);
        if let Some(k) = approved {
            RegCloseKey(k);
        }
    }
    out
}

/// The program a command line runs: `"C:\a b\x.exe" --flag` or `C:\x.exe --flag` -> the .exe path.
pub fn command_exe(command: &str) -> Option<String> {
    let c = command.trim();
    if let Some(rest) = c.strip_prefix('"') {
        return rest.split('"').next().map(str::to_string).filter(|p| !p.is_empty());
    }
    let lower = c.to_ascii_lowercase();
    lower.find(".exe").map(|i| c[..i + 4].to_string())
}

/// The real Windows calls.
#[derive(Default)]
pub struct WinOs {
    elevated: Arc<crate::elevated::Children>,
}

impl Os for WinOs {
    fn processes(&self) -> Vec<Proc> {
        self.elevated.reap();
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
        let mut out = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return out;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut e) != 0;
            while ok {
                let end = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
                let exe = String::from_utf16_lossy(&e.szExeFile[..end]).to_lowercase();
                if e.th32ProcessID != 0 && !exe.is_empty() {
                    out.push(Proc { pid: e.th32ProcessID, exe, path: image_path(e.th32ProcessID) });
                }
                ok = Process32NextW(snap, &mut e) != 0;
            }
            CloseHandle(snap);
        }
        out
    }

    fn spawn(&self, path: &str, cwd: &str, args: &[String], window: Window, run_as_admin: bool) -> Result<u32, SpawnError> {
        let default_dir;
        let dir = if cwd.trim().is_empty() {
            default_dir = folder_of(path);
            &default_dir
        } else {
            cwd
        };
        if run_as_admin {
            return self.elevated.spawn(path, dir, args, window);
        }
        // Hidden ones start minimized too, so they don't flash up before they are hidden.
        let (pid, child) = spawn_direct(path, dir, args, window != Window::Normal).map_err(|code| spawn_error(code, path))?;
        tuck(pid, child, window);
        Ok(pid)
    }

    fn show(&self, pid: u32, front: bool) -> u32 {
        self.elevated.show(pid, front).unwrap_or_else(|| show_windows(pid, front))
    }

    /// The polite close: WM_CLOSE (what the window's X does) to the program's own windows. Posted, so a
    /// program asking "save changes?" never blocks Stagehand.
    fn close_windows(&self, pid: u32) -> CloseWindows {
        self.elevated.close(pid).unwrap_or_else(|| post_close(pid))
    }

    /// Blocks for a while (windows get time to answer), so it runs off the async threads.
    fn end_session(&self, pid: u32) -> Quit<'_> {
        let elevated = self.elevated.clone();
        Box::pin(async move { tokio::task::spawn_blocking(move || elevated.end_session(pid).unwrap_or_else(|| end_session(pid))).await.unwrap_or_default() })
    }

    /// Verify the image on the handle used to terminate the tracked process.
    fn kill(&self, pid: u32, path: &str) -> bool {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess};
        if let Some(killed) = self.elevated.kill(pid, path) {
            return killed;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                return false;
            }
            let ok = process_image(h).is_some_and(|image| same_path(&image, path)) && TerminateProcess(h, 1) != 0;
            CloseHandle(h);
            ok
        }
    }

    fn open_page(&self, url: &str) -> bool {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return false;
        }
        let (verb, target) = (wide("open"), wide(url));
        // Above 32 means it worked.
        unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) as isize > 32 }
    }

    fn startup_programs(&self) -> Vec<String> {
        startup_programs()
    }

    fn port_open(&self, port: u16) -> Fut<'_> {
        Box::pin(async move { matches!(tokio::time::timeout(CONNECT, tokio::net::TcpStream::connect(("127.0.0.1", port))).await, Ok(Ok(_))) })
    }

    fn url_ok<'a>(&'a self, url: &'a str) -> Fut<'a> {
        Box::pin(async move { tokio::time::timeout(URL_TIMEOUT, check_url(url)).await.unwrap_or(false) })
    }

    fn obs_config_dir(&self) -> Option<PathBuf> {
        std::env::var_os("APPDATA").filter(|a| !a.is_empty()).map(|a| PathBuf::from(a).join("obs-studio"))
    }

    fn disk_free(&self, root: &str) -> Option<u64> {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetThreadErrorMode};
        let root = wide(root);
        let (mut free, mut old) = (0u64, 0u32);
        unsafe {
            // An empty card reader just fails the call instead of showing an "insert a disk" box.
            let set = SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut old) != 0;
            let ok = GetDiskFreeSpaceExW(root.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) != 0;
            if set {
                SetThreadErrorMode(old, std::ptr::null_mut());
            }
            ok.then_some(free)
        }
    }

    fn connect(&self, addr: SocketAddr, timeout: Duration) -> Fut<'_> {
        Box::pin(async move { matches!(tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await, Ok(Ok(_))) })
    }

    fn resolve<'a>(&'a self, host: &'a str, port: u16, timeout: Duration) -> Addrs<'a> {
        Box::pin(async move {
            match tokio::time::timeout(timeout, tokio::net::lookup_host((host, port))).await {
                Ok(Ok(addrs)) => addrs.collect(),
                _ => Vec::new(),
            }
        })
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::{Arc, Mutex};
    use tokio::time::Instant;

    /// What one start of a program does.
    #[derive(Clone)]
    pub enum Outcome {
        /// Starts: its pid is listed at once (as Windows does), and it is recognised as the program
        /// (exe name and path) after this long, like a program still loading or a launcher handing off.
        Appear(Duration),
        /// Starts, but its process is gone at once and never shows up.
        Never,
        Fail(SpawnError),
    }

    /// What a program does when it is asked to close (WM_CLOSE to its windows, then the sign-out
    /// question, `end_session`).
    #[derive(Clone)]
    pub enum Close {
        /// Has one window and exits this long after the close.
        ExitAfter(Duration),
        /// Has one window and stays open whatever it is asked (a hung program).
        Ignore,
        /// Has no top-level window at all, so nothing gets either.
        NoWindow,
        /// A tray program: no window of its own, so no WM_CLOSE; exits this long after the sign-out question.
        Tray(Duration),
        /// Hides to the tray on the X, exits this long after the sign-out question.
        HidesOnClose(Duration),
        /// Has one window, ignores the X and says no to the sign-out question (unsaved work).
        Refuses,
        /// Shows "save changes?" on the X and waits for the person.
        AsksUser,
    }

    /// Runs once, right after the next process list is taken and before it is returned.
    pub type Hook = Box<dyn FnOnce() + Send>;

    #[derive(Clone, Debug, PartialEq)]
    pub struct Spawned {
        pub path: String,
        pub cwd: String,
        pub args: Vec<String>,
        pub window: Window,
        pub run_as_admin: bool,
        /// Since the fake was made.
        pub at: Duration,
    }

    #[derive(Default)]
    struct St {
        /// Each process, and from when it is recognised as its program.
        procs: Vec<(Instant, Proc)>,
        after_list: Option<Hook>,
        next_pid: u32,
        script: HashMap<String, VecDeque<Outcome>>,
        spawned: Vec<Spawned>,
        ports: HashSet<u16>,
        urls: HashSet<String>,
        /// How each program (by path) answers a close; unscripted ones exit 1 s after it.
        on_close: HashMap<String, Close>,
        /// Pids that exit at that time (they were asked to close).
        exits: HashMap<u32, Instant>,
        /// Every close_windows, end_session and kill call, in order.
        closes: Vec<u32>,
        end_sessions: Vec<u32>,
        /// Every show call: (pid, front).
        shows: Vec<(u32, bool)>,
        /// Pages opened, in order, and what starts with Windows.
        pages: Vec<String>,
        startup: Vec<String>,
        kills: Vec<u32>,
        /// Pids showing "save changes?" after their close.
        asking: HashSet<u32>,
        /// The pre-flight probes: none of them reach the real machine.
        obs_dir: Option<std::path::PathBuf>,
        disks: HashMap<String, u64>,
        dns: HashMap<String, Vec<SocketAddr>>,
        reachable: HashSet<SocketAddr>,
    }

    pub struct FakeOs {
        st: Mutex<St>,
        t0: Instant,
    }

    impl St {
        /// How the running process `pid` answers a close; unscripted ones exit 1 s after it.
        fn how(&self, pid: u32) -> Option<Close> {
            let p = self.procs.iter().find(|(_, p)| p.pid == pid).map(|(_, p)| p)?;
            let how = self.on_close.iter().find(|(path, _)| p.path.as_deref() == Some(path.as_str()) || exe_of(path) == p.exe).map(|(_, c)| c.clone());
            Some(how.unwrap_or(Close::ExitAfter(Duration::from_secs(1))))
        }
    }

    fn exe_of(path: &str) -> String {
        path.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
    }

    impl FakeOs {
        pub fn new() -> Arc<FakeOs> {
            Arc::new(FakeOs { st: Mutex::new(St { next_pid: 1000, ..St::default() }), t0: Instant::now() })
        }
        fn st(&self) -> std::sync::MutexGuard<'_, St> {
            self.st.lock().unwrap()
        }
        /// The next starts of `path` do these, in order; after that a start appears at once.
        pub fn script(&self, path: &str, outcomes: Vec<Outcome>) {
            self.st().script.insert(path.to_string(), outcomes.into());
        }
        /// A process that is already running.
        pub fn add(&self, exe: &str, path: Option<&str>) -> u32 {
            let mut st = self.st();
            st.next_pid += 1;
            let pid = st.next_pid;
            st.procs.push((Instant::now(), Proc { pid, exe: exe.to_string(), path: path.map(String::from) }));
            pid
        }
        /// `f` runs right after the next process list is taken (to put a change between a look and its use).
        pub fn after_next_list(&self, f: impl FnOnce() + Send + 'static) {
            self.st().after_list = Some(Box::new(f));
        }
        pub fn set_port(&self, port: u16, open: bool) {
            let mut st = self.st();
            if open { st.ports.insert(port) } else { st.ports.remove(&port) };
        }
        pub fn set_url(&self, url: &str, ok: bool) {
            let mut st = self.st();
            if ok { st.urls.insert(url.to_string()) } else { st.urls.remove(url) };
        }
        pub fn spawned(&self) -> Vec<Spawned> {
            self.st().spawned.clone()
        }
        pub fn count(&self, path: &str) -> usize {
            self.st().spawned.iter().filter(|s| s.path == path).count()
        }
        /// How the program at `path` answers a close from now on.
        pub fn on_close(&self, path: &str, c: Close) {
            self.st().on_close.insert(path.to_string(), c);
        }
        /// The process ends by itself (a crash, or the user closing it): not a kill.
        pub fn exit(&self, pid: u32) {
            self.st().procs.retain(|(_, p)| p.pid != pid);
        }
        /// Process `pid` ends and Windows hands its number to a new process at once (pid reuse).
        pub fn reuse(&self, pid: u32, exe: &str, path: Option<&str>) {
            let mut st = self.st();
            st.procs.retain(|(_, p)| p.pid != pid);
            st.exits.remove(&pid);
            st.procs.push((Instant::now(), Proc { pid, exe: exe.to_string(), path: path.map(String::from) }));
        }
        /// Pids close_windows was called for.
        pub fn closes(&self) -> Vec<u32> {
            self.st().closes.clone()
        }
        /// Pages opened in the browser, in order.
        pub fn pages(&self) -> Vec<String> {
            self.st().pages.clone()
        }
        /// What starts with Windows from now on.
        pub fn set_startup(&self, paths: &[&str]) {
            self.st().startup = paths.iter().map(|p| p.to_string()).collect();
        }
        /// Pids end_session was called for.
        pub fn shows(&self) -> Vec<(u32, bool)> {
            self.st().shows.clone()
        }

        pub fn end_sessions(&self) -> Vec<u32> {
            self.st().end_sessions.clone()
        }
        /// Pids kill was called for.
        pub fn kills(&self) -> Vec<u32> {
            self.st().kills.clone()
        }
        /// The folder that stands for %APPDATA%\obs-studio (none by default).
        pub fn set_obs_dir(&self, dir: &std::path::Path) {
            self.st().obs_dir = Some(dir.to_path_buf());
        }
        /// Free bytes on the drive with this root ("D:\"); unknown roots can't be read.
        pub fn set_disk(&self, root: &str, free: u64) {
            self.st().disks.insert(root.to_string(), free);
        }
        /// What `host` resolves to; unknown hosts don't resolve.
        pub fn set_dns(&self, host: &str, addrs: &[SocketAddr]) {
            self.st().dns.insert(host.to_string(), addrs.to_vec());
        }
        /// Whether `addr` takes a TCP connection.
        pub fn set_reachable(&self, addr: SocketAddr, ok: bool) {
            let mut st = self.st();
            if ok { st.reachable.insert(addr) } else { st.reachable.remove(&addr) };
        }
    }

    impl Os for FakeOs {
        fn processes(&self) -> Vec<Proc> {
            let now = Instant::now();
            let (list, hook) = {
                let mut st = self.st();
                let gone: Vec<u32> = st.exits.iter().filter(|(_, at)| **at <= now).map(|(pid, _)| *pid).collect();
                for pid in gone {
                    st.exits.remove(&pid);
                    st.procs.retain(|(_, p)| p.pid != pid);
                }
                let list = st.procs.iter().map(|(at, p)| if *at <= now { p.clone() } else { Proc { pid: p.pid, exe: String::new(), path: None } }).collect();
                (list, st.after_list.take())
            };
            if let Some(f) = hook {
                f();
            }
            list
        }

        fn spawn(&self, path: &str, cwd: &str, args: &[String], window: Window, run_as_admin: bool) -> Result<u32, SpawnError> {
            let mut st = self.st();
            let at = Instant::now() - self.t0;
            st.spawned.push(Spawned { path: path.into(), cwd: cwd.into(), args: args.to_vec(), window, run_as_admin, at });
            let outcome = st.script.get_mut(path).and_then(VecDeque::pop_front).unwrap_or(Outcome::Appear(Duration::ZERO));
            st.next_pid += 1;
            let pid = st.next_pid;
            match outcome {
                Outcome::Fail(e) => Err(e),
                Outcome::Never => Ok(pid),
                Outcome::Appear(d) => {
                    st.procs.push((Instant::now() + d, Proc { pid, exe: exe_of(path), path: Some(path.into()) }));
                    Ok(pid)
                }
            }
        }

        /// A running process has one window, unless it has none (`Close::Tray`, `Close::NoWindow`).
        fn show(&self, pid: u32, front: bool) -> u32 {
            let mut st = self.st();
            st.shows.push((pid, front));
            let tray = matches!(st.how(pid), Some(Close::Tray(_) | Close::NoWindow));
            u32::from(st.procs.iter().any(|(_, p)| p.pid == pid) && !tray)
        }

        fn close_windows(&self, pid: u32) -> CloseWindows {
            let mut st = self.st();
            st.closes.push(pid);
            let Some(how) = st.how(pid) else { return CloseWindows::default() };
            let posted = match how {
                Close::ExitAfter(d) => {
                    st.exits.entry(pid).or_insert(Instant::now() + d);
                    1
                }
                Close::Ignore | Close::HidesOnClose(_) | Close::Refuses => 1,
                Close::AsksUser => {
                    st.asking.insert(pid);
                    1
                }
                Close::NoWindow | Close::Tray(_) => 0,
            };
            CloseWindows { posted, access_denied: false }
        }

        fn end_session(&self, pid: u32) -> Quit<'_> {
            let mut st = self.st();
            st.end_sessions.push(pid);
            let r = match st.how(pid) {
                None | Some(Close::NoWindow) => EndSession::default(),
                Some(_) if st.asking.contains(&pid) => EndSession { asking_user: true, ..Default::default() },
                Some(Close::Tray(d) | Close::HidesOnClose(d)) => {
                    st.exits.entry(pid).or_insert(Instant::now() + d);
                    EndSession { asked: 1, ..Default::default() }
                }
                Some(Close::ExitAfter(_) | Close::Ignore) => EndSession { asked: 1, ..Default::default() },
                Some(Close::Refuses | Close::AsksUser) => EndSession { asked: 1, refused: true, ..Default::default() },
            };
            Box::pin(async move { r })
        }

        fn kill(&self, pid: u32, path: &str) -> bool {
            let mut st = self.st();
            st.kills.push(pid);
            let before = st.procs.len();
            st.procs.retain(|(_, p)| p.pid != pid || !p.path.as_deref().is_some_and(|p| same_path(p, path)));
            st.procs.len() < before
        }

        fn open_page(&self, url: &str) -> bool {
            self.st().pages.push(url.to_string());
            true
        }

        fn startup_programs(&self) -> Vec<String> {
            self.st().startup.clone()
        }

        fn port_open(&self, port: u16) -> Fut<'_> {
            let open = self.st().ports.contains(&port);
            Box::pin(async move { open })
        }

        fn url_ok<'a>(&'a self, url: &'a str) -> Fut<'a> {
            let ok = self.st().urls.contains(url);
            Box::pin(async move { ok })
        }

        fn obs_config_dir(&self) -> Option<std::path::PathBuf> {
            self.st().obs_dir.clone()
        }

        fn disk_free(&self, root: &str) -> Option<u64> {
            self.st().disks.get(root).copied()
        }

        fn connect(&self, addr: SocketAddr, _timeout: Duration) -> Fut<'_> {
            let ok = self.st().reachable.contains(&addr);
            Box::pin(async move { ok })
        }

        fn resolve<'a>(&'a self, host: &'a str, port: u16, _timeout: Duration) -> Addrs<'a> {
            let addrs = self.st().dns.get(host).map(|a| a.iter().map(|x| SocketAddr::new(x.ip(), port)).collect()).unwrap_or_default();
            Box::pin(async move { addrs })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_for_windows() {
        assert_eq!(quote("--quiet"), "--quiet");
        assert_eq!(quote(""), r#""""#);
        assert_eq!(quote(r"C:\My Files\a b"), r#""C:\My Files\a b""#);
        assert_eq!(quote(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn lists_this_process_with_its_full_path() {
        let me = std::process::id();
        let exe = std::env::current_exe().unwrap().display().to_string();
        let list = WinOs::default().processes();
        let p = list.iter().find(|p| p.pid == me).expect("this test process is listed");
        assert_eq!(p.exe, exe.rsplit('\\').next().unwrap().to_lowercase());
        assert!(p.path.as_deref().is_some_and(|path| path.eq_ignore_ascii_case(&exe)), "{:?} vs {exe}", p.path);
    }

    #[test]
    fn spawns_a_harmless_program_minimized_and_reports_missing_ones() {
        let ping = r"C:\Windows\System32\PING.EXE";
        let args = ["-n".to_string(), "3".into(), "127.0.0.1".into()];
        let pid = WinOs::default().spawn(ping, r"C:\Windows\Temp", &args, Window::Minimized, false).expect("ping starts");
        let listed = WinOs::default().processes().into_iter().find(|p| p.pid == pid);
        WinOs::default().kill(pid, ping);
        let p = listed.expect("ping is listed");
        assert_eq!(p.exe, "ping.exe");
        assert!(p.path.is_some_and(|path| path.eq_ignore_ascii_case(ping)));
        assert_eq!(WinOs::default().spawn(r"C:\Windows\System32\no-such-program-sh.exe", "", &[], Window::Normal, false), Err(SpawnError::NotFound));
        assert_eq!(WinOs::default().spawn(r"C:\No Such Folder SH\x.exe", "", &[], Window::Normal, false), Err(SpawnError::NotFound));
    }

    const POWERSHELL: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";

    /// A throwaway PowerShell window this test starts itself: the close must end it. Nothing else is
    /// closed, and if it is still open the test kills that one process only.
    #[test]
    fn closes_a_harmless_window_politely() {
        use std::os::windows::process::CommandExt;
        use std::time::Instant;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut child = std::process::Command::new(POWERSHELL)
            .args(["-NoProfile", "-Command", "Add-Type -AssemblyName System.Windows.Forms; [void][System.Windows.Forms.Form]::new().ShowDialog()"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("powershell starts");
        let pid = child.id();
        let fail = |child: &mut std::process::Child, why: String| -> ! {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{why}");
        };
        let t0 = Instant::now();
        while !has_visible_window(pid) {
            if child.try_wait().ok().flatten().is_some() || t0.elapsed() > Duration::from_secs(30) {
                fail(&mut child, format!("the test window never showed up ({:?})", t0.elapsed()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let sent = WinOs::default().close_windows(pid).posted;
        let t1 = Instant::now();
        while child.try_wait().ok().flatten().is_none() {
            if t1.elapsed() > Duration::from_secs(10) {
                fail(&mut child, format!("still open 10 s after the close ({sent} windows got it)"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(sent >= 1, "{sent}");
    }

    /// A throwaway PowerShell window started hidden: Stagehand hides it as it shows up, and brings it
    /// back (minimized, so the test takes no focus). Then it is closed, or killed if it stays.
    #[test]
    fn a_program_started_hidden_is_hidden_and_comes_back() {
        use std::time::Instant;
        use windows_sys::Win32::UI::WindowsAndMessaging::IsIconic;
        let os = WinOs::default();
        // Application.Run, as a program's main window: a ShowDialog form ends when it is hidden.
        let args = ["-NoProfile", "-Command", "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Application]::Run([System.Windows.Forms.Form]::new())"].map(String::from);
        let pid = os.spawn(POWERSHELL, "", &args, Window::Hidden, false).expect("powershell starts");
        let hidden = || tucked(|m| m.get(&pid).map(|t| t.hidden.clone()).unwrap_or_default());
        let t0 = Instant::now();
        while hidden().is_empty() && t0.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(300));
        let was_hidden = !hidden().is_empty() && !has_visible_window(pid);
        let shown = os.show(pid, false);
        let back = top_windows(pid).iter().any(|w| w.main && unsafe { IsIconic(w.hwnd) } != 0);
        os.close_windows(pid);
        let t1 = Instant::now();
        while os.processes().iter().any(|p| p.pid == pid) && t1.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(100));
        }
        os.kill(pid, POWERSHELL);
        assert!(was_hidden, "the window was not hidden ({:?})", t0.elapsed());
        assert!(shown == 1 && back, "the window did not come back minimized ({shown})");
        assert!(tucked(|m| !m.contains_key(&pid)), "nothing is kept once it is shown");
    }

    /// A throwaway PowerShell window started minimized ends up minimized, whether or not it listens to
    /// the request. Then it is closed, or killed if it stays.
    #[test]
    fn a_program_started_minimized_is_minimized() {
        use std::time::Instant;
        use windows_sys::Win32::UI::WindowsAndMessaging::IsIconic;
        let os = WinOs::default();
        let args = ["-NoProfile", "-Command", "Add-Type -AssemblyName System.Windows.Forms; $f = [System.Windows.Forms.Form]::new(); $f.WindowState = 'Normal'; [System.Windows.Forms.Application]::Run($f)"].map(String::from);
        let pid = os.spawn(POWERSHELL, "", &args, Window::Minimized, false).expect("powershell starts");
        let t0 = Instant::now();
        let minimized = || top_windows(pid).iter().any(|w| w.main && unsafe { IsIconic(w.hwnd) } != 0);
        while !minimized() && t0.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let ok = minimized() && !top_windows(pid).iter().any(|w| w.main && unsafe { IsIconic(w.hwnd) } == 0);
        os.close_windows(pid);
        let t1 = Instant::now();
        while os.processes().iter().any(|p| p.pid == pid) && t1.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(100));
        }
        os.kill(pid, POWERSHELL);
        assert!(ok, "the window is not minimized ({:?})", t0.elapsed());
    }

    /// A throwaway PowerShell window that hides on any close but Windows ending, like a program going to
    /// the tray: the X only hides it, and the sign-out question ends it. If it is still open the test
    /// kills that one process.
    #[test]
    fn a_program_that_hides_on_its_x_quits_when_asked_as_at_sign_out() {
        use std::os::windows::process::CommandExt;
        use std::time::Instant;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = "Add-Type -AssemblyName System.Windows.Forms; $f = [System.Windows.Forms.Form]::new(); \
            $f.add_FormClosing({ param($s, $e) if ($e.CloseReason -ne 'WindowsShutDown') { $e.Cancel = $true; $s.Hide() } }); \
            [System.Windows.Forms.Application]::Run($f)";
        let mut child = std::process::Command::new(POWERSHELL)
            .args(["-NoProfile", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("powershell starts");
        let pid = child.id();
        let fail = |child: &mut std::process::Child, why: String| -> ! {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{why}");
        };
        let t0 = Instant::now();
        while !has_visible_window(pid) {
            if child.try_wait().ok().flatten().is_some() || t0.elapsed() > Duration::from_secs(30) {
                fail(&mut child, format!("the test window never showed up ({:?})", t0.elapsed()));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let sent = WinOs::default().close_windows(pid).posted;
        let t1 = Instant::now();
        while has_visible_window(pid) {
            if t1.elapsed() > Duration::from_secs(10) {
                fail(&mut child, "the X did not hide it".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if child.try_wait().ok().flatten().is_some() {
            panic!("it should only have hidden");
        }
        assert_eq!(WinOs::default().close_windows(pid).posted, 0, "a hidden program has no window for the X");
        let asked = end_session(pid);
        let t2 = Instant::now();
        while child.try_wait().ok().flatten().is_none() {
            if t2.elapsed() > Duration::from_secs(10) {
                fail(&mut child, format!("still open 10 s after the sign-out question ({asked:?})"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(sent >= 1 && asked.asked >= 1 && !asked.refused, "{sent} {asked:?}");
    }

    #[test]
    fn finds_the_program_in_a_startup_command() {
        assert_eq!(command_exe(r#""C:\Program Files\A\a.exe" --autostart"#).as_deref(), Some(r"C:\Program Files\A\a.exe"));
        assert_eq!(command_exe(r"C:\Users\me\AppData\Local\Kosmik Voice\kosmik-voice.exe --autostart").as_deref(), Some(r"C:\Users\me\AppData\Local\Kosmik Voice\kosmik-voice.exe"));
        assert_eq!(command_exe(r"C:\X\Y.EXE"), Some(r"C:\X\Y.EXE".into()));
        assert_eq!(command_exe("rundll32 something"), None);
        assert_eq!(command_exe(r#""""#), None);
        // The real list reads without failing.
        let _ = WinOs::default().startup_programs();
    }

    #[tokio::test]
    async fn ports_and_urls_answer_or_not() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Answers 204 on /ok, 503 elsewhere.
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let status = if buf[..n].starts_with(b"GET /ok ") { "204 No Content" } else { "503 Busy" };
                let _ = s.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes()).await;
            }
        });
        assert!(WinOs::default().port_open(port).await);
        assert!(WinOs::default().url_ok(&format!("http://127.0.0.1:{port}/ok")).await);
        assert!(!WinOs::default().url_ok(&format!("http://127.0.0.1:{port}/busy")).await);
        assert!(WinOs::default().url_ok(&format!("https://127.0.0.1:{port}/")).await, "https only checks the connection");
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free = closed.local_addr().unwrap().port();
        drop(closed);
        assert!(!WinOs::default().port_open(free).await);
        assert!(!WinOs::default().url_ok(&format!("http://127.0.0.1:{free}/")).await);
    }

    #[test]
    fn reads_the_free_space_of_c_and_not_of_a_missing_drive() {
        let free = WinOs::default().disk_free(r"C:\").expect("C: can be read");
        assert!(free > 0, "{free}");
        let missing = ('D'..='Z').rev().find(|l| !std::path::Path::new(&format!(r"{l}:\")).exists()).expect("a free drive letter");
        assert_eq!(WinOs::default().disk_free(&format!(r"{missing}:\")), None);
    }

    #[tokio::test]
    async fn connects_to_a_listener_and_not_to_a_closed_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(WinOs::default().connect(addr, Duration::from_secs(1)).await);
        drop(listener);
        assert!(!WinOs::default().connect(addr, Duration::from_secs(1)).await);
        assert_eq!(WinOs::default().resolve("127.0.0.1", 443, Duration::from_secs(1)).await, vec![SocketAddr::from(([127, 0, 0, 1], 443))]);
    }
}
