//! The Windows side: which processes run, starting a program, and whether a port or web address
//! answers. `Os` is what the engine talks to: `WinOs` is the real one, `fake::FakeOs` the one tests drive.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub type Fut<'a> = Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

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
    Other(String),
}

impl SpawnError {
    /// The message code the page shows.
    pub fn code(&self) -> &'static str {
        match self {
            SpawnError::NotFound => "not_found",
            SpawnError::NeedsAdmin => "needs_admin",
            SpawnError::Other(_) => "spawn_failed",
        }
    }
}

pub trait Os: Send + Sync {
    fn processes(&self) -> Vec<Proc>;
    /// Starts `path` itself (no shell, no elevation); `cwd` "" = the program's folder.
    fn spawn(&self, path: &str, cwd: &str, args: &[String], minimized: bool) -> Result<u32, SpawnError>;
    /// Sends WM_CLOSE to the process's top-level windows; how many got it.
    fn close_windows(&self, pid: u32) -> u32;
    fn kill(&self, pid: u32) -> bool;
    fn port_open(&self, port: u16) -> Fut<'_>;
    fn url_ok<'a>(&'a self, url: &'a str) -> Fut<'a>;
}

/// The program's folder (what an empty working folder means).
pub fn folder_of(path: &str) -> String {
    std::path::Path::new(path).parent().map(|p| p.display().to_string()).unwrap_or_default()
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

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn image_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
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

/// The real Windows calls.
pub struct WinOs;

impl Os for WinOs {
    fn processes(&self) -> Vec<Proc> {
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

    fn spawn(&self, path: &str, cwd: &str, args: &[String], minimized: bool) -> Result<u32, SpawnError> {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CreateProcessW, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW};
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;
        let dir = if cwd.trim().is_empty() { folder_of(path) } else { cwd.to_string() };
        let mut line = format!("\"{path}\"");
        for a in args {
            line.push(' ');
            line.push_str(&quote(a));
        }
        let (app, dir_w, mut line) = (wide(path), wide(&dir), wide(&line));
        let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        if minimized {
            si.dwFlags = STARTF_USESHOWWINDOW;
            si.wShowWindow = SW_SHOWMINNOACTIVE as u16;
        }
        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let dir_ptr = if dir.is_empty() { std::ptr::null() } else { dir_w.as_ptr() };
        // The program itself (no shell, so no "runas"), no inherited handles, the user's own rights.
        let ok = unsafe { CreateProcessW(app.as_ptr(), line.as_mut_ptr(), std::ptr::null(), std::ptr::null(), 0, CREATE_NEW_PROCESS_GROUP, std::ptr::null(), dir_ptr, &si, &mut pi) } != 0;
        if !ok {
            return Err(match unsafe { GetLastError() } {
                2 | 3 => SpawnError::NotFound,
                // "The directory name is invalid" because the program's own folder is missing.
                267 if !std::path::Path::new(path).exists() => SpawnError::NotFound,
                740 => SpawnError::NeedsAdmin,
                code => SpawnError::Other(format!("error {code}: {}", std::io::Error::from_raw_os_error(code as i32))),
            });
        }
        unsafe {
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
        }
        Ok(pi.dwProcessId)
    }

    /// Closing programs is T4; nothing calls this yet.
    fn close_windows(&self, _pid: u32) -> u32 {
        0
    }

    fn kill(&self, pid: u32) -> bool {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                return false;
            }
            let ok = TerminateProcess(h, 1) != 0;
            CloseHandle(h);
            ok
        }
    }

    fn port_open(&self, port: u16) -> Fut<'_> {
        Box::pin(async move { matches!(tokio::time::timeout(CONNECT, tokio::net::TcpStream::connect(("127.0.0.1", port))).await, Ok(Ok(_))) })
    }

    fn url_ok<'a>(&'a self, url: &'a str) -> Fut<'a> {
        Box::pin(async move { tokio::time::timeout(URL_TIMEOUT, check_url(url)).await.unwrap_or(false) })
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

    /// Runs once, right after the next process list is taken and before it is returned.
    pub type Hook = Box<dyn FnOnce() + Send>;

    #[derive(Clone, Debug, PartialEq)]
    pub struct Spawned {
        pub path: String,
        pub cwd: String,
        pub args: Vec<String>,
        pub minimized: bool,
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
    }

    pub struct FakeOs {
        st: Mutex<St>,
        t0: Instant,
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
    }

    impl Os for FakeOs {
        fn processes(&self) -> Vec<Proc> {
            let now = Instant::now();
            let (list, hook) = {
                let mut st = self.st();
                let list = st.procs.iter().map(|(at, p)| if *at <= now { p.clone() } else { Proc { pid: p.pid, exe: String::new(), path: None } }).collect();
                (list, st.after_list.take())
            };
            if let Some(f) = hook {
                f();
            }
            list
        }

        fn spawn(&self, path: &str, cwd: &str, args: &[String], minimized: bool) -> Result<u32, SpawnError> {
            let mut st = self.st();
            let at = Instant::now() - self.t0;
            st.spawned.push(Spawned { path: path.into(), cwd: cwd.into(), args: args.to_vec(), minimized, at });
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

        fn close_windows(&self, _pid: u32) -> u32 {
            0
        }

        fn kill(&self, pid: u32) -> bool {
            let mut st = self.st();
            let before = st.procs.len();
            st.procs.retain(|(_, p)| p.pid != pid);
            st.procs.len() < before
        }

        fn port_open(&self, port: u16) -> Fut<'_> {
            let open = self.st().ports.contains(&port);
            Box::pin(async move { open })
        }

        fn url_ok<'a>(&'a self, url: &'a str) -> Fut<'a> {
            let ok = self.st().urls.contains(url);
            Box::pin(async move { ok })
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
        let list = WinOs.processes();
        let p = list.iter().find(|p| p.pid == me).expect("this test process is listed");
        assert_eq!(p.exe, exe.rsplit('\\').next().unwrap().to_lowercase());
        assert!(p.path.as_deref().is_some_and(|path| path.eq_ignore_ascii_case(&exe)), "{:?} vs {exe}", p.path);
    }

    #[test]
    fn spawns_a_harmless_program_minimized_and_reports_missing_ones() {
        let ping = r"C:\Windows\System32\PING.EXE";
        let args = ["-n".to_string(), "3".into(), "127.0.0.1".into()];
        let pid = WinOs.spawn(ping, r"C:\Windows\Temp", &args, true).expect("ping starts");
        let listed = WinOs.processes().into_iter().find(|p| p.pid == pid);
        WinOs.kill(pid);
        let p = listed.expect("ping is listed");
        assert_eq!(p.exe, "ping.exe");
        assert!(p.path.is_some_and(|path| path.eq_ignore_ascii_case(ping)));
        assert_eq!(WinOs.spawn(r"C:\Windows\System32\no-such-program-sh.exe", "", &[], false), Err(SpawnError::NotFound));
        assert_eq!(WinOs.spawn(r"C:\No Such Folder SH\x.exe", "", &[], false), Err(SpawnError::NotFound));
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
        assert!(WinOs.port_open(port).await);
        assert!(WinOs.url_ok(&format!("http://127.0.0.1:{port}/ok")).await);
        assert!(!WinOs.url_ok(&format!("http://127.0.0.1:{port}/busy")).await);
        assert!(WinOs.url_ok(&format!("https://127.0.0.1:{port}/")).await, "https only checks the connection");
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free = closed.local_addr().unwrap().port();
        drop(closed);
        assert!(!WinOs.port_open(free).await);
        assert!(!WinOs.url_ok(&format!("http://127.0.0.1:{free}/")).await);
    }
}
