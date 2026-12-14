//! A Windows-approved helper starts one elevated child and handles close requests for that child.
//! The control page and OBS watcher run with the desktop user's permissions.

use crate::procs::{CloseWindows, END_SESSION_BUDGET, EndSession, SpawnError, Window, end_session, post_close, quote, same_path, show_windows, spawn_direct, spawn_error, tuck, wide};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows_sys::Win32::Foundation::{ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, GetLastError, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS, PeekNamedPipe};
use windows_sys::Win32::System::Threading::{GetProcessId, TerminateProcess, WaitForSingleObject};

pub const HELPER_ARG: &str = "--elevated-child";
const START: u8 = 0;
const CLOSE: u8 = 1;
const KILL: u8 = 2;
const END_SESSION: u8 = 3;
/// `procs::show_windows`, to the front or minimized.
const SHOW_FRONT: u8 = 4;
const SHOW_MINIMIZED: u8 = 5;
const POLL: Duration = Duration::from_millis(20);
const IDLE_POLL: Duration = Duration::from_millis(100);
const STARTUP: Duration = Duration::from_secs(10);
const REPLY: Duration = Duration::from_secs(1);

fn pipe_name(id: Uuid) -> String {
    format!(r"\\.\pipe\kosmik-stagehand-{id}")
}

struct Pipe(File);

impl Pipe {
    fn listen(id: Uuid) -> io::Result<Self> {
        let name = wide(&pipe_name(id));
        let handle = unsafe {
            CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS, 1, 512, 512, 0, null())
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { File::from_raw_handle(handle) }))
    }

    fn accept(&self, helper_pid: u32) -> io::Result<()> {
        let deadline = Instant::now() + STARTUP;
        loop {
            let ok = unsafe { ConnectNamedPipe(self.0.as_raw_handle(), null_mut()) };
            let error = if ok == 0 { unsafe { GetLastError() } } else { 0 };
            if ok != 0 || error == ERROR_PIPE_CONNECTED {
                let mut pid = 0;
                if unsafe { GetNamedPipeClientProcessId(self.0.as_raw_handle(), &mut pid) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                return if pid == helper_pid { Ok(()) } else { Err(io::Error::other("unexpected client on the launch pipe")) };
            }
            if error != ERROR_PIPE_LISTENING {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the launch helper did not connect"));
            }
            sleep(POLL);
        }
    }

    fn connect(id: Uuid, controller: u32) -> io::Result<Self> {
        // The unelevated server may identify this client and cannot impersonate its token.
        let file = OpenOptions::new().read(true).write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION).open(pipe_name(id))?;
        let mut pid = 0;
        if unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if pid != controller {
            return Err(io::Error::other("unexpected owner of the launch pipe"));
        }
        Ok(Self(file))
    }

    fn available(&self) -> io::Result<usize> {
        let mut bytes = 0;
        if unsafe { PeekNamedPipe(self.0.as_raw_handle(), null_mut(), 0, null_mut(), &mut bytes, null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(bytes as usize)
    }

    fn read<const N: usize>(&mut self, timeout: Duration) -> io::Result<[u8; N]> {
        let deadline = Instant::now() + timeout;
        while self.available()? < N {
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the launch helper did not reply"));
            }
            sleep(POLL);
        }
        let mut bytes = [0; N];
        self.0.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn reply(&mut self, flag: bool, value: u32) -> io::Result<()> {
        self.reply_flags(u8::from(flag), value)
    }

    fn reply_flags(&mut self, flags: u8, value: u32) -> io::Result<()> {
        let mut bytes = [flags, 0, 0, 0, 0];
        bytes[1..].copy_from_slice(&value.to_le_bytes());
        self.0.write_all(&bytes)
    }

    fn receive(&mut self, timeout: Duration) -> io::Result<(bool, u32)> {
        self.receive_flags(timeout).map(|(flags, value)| (flags != 0, value))
    }

    fn receive_flags(&mut self, timeout: Duration) -> io::Result<(u8, u32)> {
        let [flags, a, b, c, d] = self.read(timeout)?;
        Ok((flags, u32::from_le_bytes([a, b, c, d])))
    }
}

#[derive(Default)]
pub(crate) struct Children {
    managed: Mutex<HashMap<u32, (String, Pipe)>>,
}

impl Children {
    pub(crate) fn spawn(&self, path: &str, cwd: &str, args: &[String], window: Window) -> Result<u32, SpawnError> {
        let os_error = |err: io::Error| SpawnError::Other(err.to_string());
        if !Path::new(path).is_file() {
            return Err(SpawnError::NotFound);
        }
        let id = Uuid::new_v4();
        let mut pipe = Pipe::listen(id).map_err(os_error)?;
        let id_arg = id.to_string();
        let controller = std::process::id().to_string();
        let argv = [HELPER_ARG, &id_arg, &controller, window.as_str(), path, cwd];
        let helper = approve_helper(argv.into_iter().chain(args.iter().map(String::as_str)))?;
        let helper_pid = unsafe { GetProcessId(helper.as_raw_handle()) };
        if helper_pid == 0 {
            return Err(os_error(io::Error::last_os_error()));
        }
        pipe.accept(helper_pid).map_err(os_error)?;
        pipe.0.write_all(&[START]).map_err(os_error)?;
        let (started, pid_or_error) = pipe.receive(STARTUP).map_err(os_error)?;
        if !started {
            return Err(spawn_error(pid_or_error, path));
        }
        self.managed.lock().unwrap().insert(pid_or_error, (path.to_string(), pipe));
        Ok(pid_or_error)
    }

    pub(crate) fn reap(&self) {
        self.managed.lock().unwrap().retain(|_, (_, pipe)| pipe.available().is_ok());
    }

    fn request(&self, pid: u32, command: u8, want_path: Option<&str>) -> Option<(bool, u32)> {
        let mut managed = self.managed.lock().unwrap();
        let (path, pipe) = managed.get_mut(&pid)?;
        if want_path.is_some_and(|want| !same_path(path, want)) {
            return Some((false, 0));
        }
        let result = pipe.0.write_all(&[command]).and_then(|_| pipe.receive(REPLY));
        if result.is_err() {
            managed.remove(&pid);
        }
        result.ok()
    }

    pub(crate) fn close(&self, pid: u32) -> Option<CloseWindows> {
        self.request(pid, CLOSE, None).map(|(access_denied, posted)| CloseWindows { posted, access_denied })
    }

    pub(crate) fn kill(&self, pid: u32, path: &str) -> Option<bool> {
        self.request(pid, KILL, Some(path)).map(|(killed, _)| killed)
    }

    /// `procs::show_windows` run by the helper: Windows keeps Stagehand from moving an elevated
    /// program's windows itself.
    pub(crate) fn show(&self, pid: u32, front: bool) -> Option<u32> {
        self.request(pid, if front { SHOW_FRONT } else { SHOW_MINIMIZED }, None).map(|(_, shown)| shown)
    }

    /// `procs::end_session` run by the helper, which may talk to the elevated child's windows. It takes
    /// seconds, so the child is out of the list meanwhile (the list isn't locked that long).
    pub(crate) fn end_session(&self, pid: u32) -> Option<EndSession> {
        let (path, mut pipe) = self.managed.lock().unwrap().remove(&pid)?;
        let result = pipe.0.write_all(&[END_SESSION]).and_then(|_| pipe.receive_flags(END_SESSION_BUDGET * 2));
        let (flags, asked) = result.ok()?;
        self.managed.lock().unwrap().insert(pid, (path, pipe));
        Some(unpack(flags, asked))
    }
}

fn pack(r: EndSession) -> u8 {
    u8::from(r.refused) | u8::from(r.asking_user) << 1 | u8::from(r.access_denied) << 2
}

fn unpack(flags: u8, asked: u32) -> EndSession {
    EndSession { asked, refused: flags & 1 != 0, asking_user: flags & 2 != 0, access_denied: flags & 4 != 0 }
}

fn approve_helper<'a>(args: impl Iterator<Item = &'a str>) -> Result<OwnedHandle, SpawnError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let exe = std::env::current_exe().map_err(|err| SpawnError::Other(err.to_string()))?;
    let file: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let verb = wide("runas");
    let params = wide(&args.map(quote).collect::<Vec<_>>().join(" "));
    let com = unsafe { CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) };
    if com < 0 && com != RPC_E_CHANGED_MODE {
        return Err(SpawnError::Other(format!("could not initialize Windows shell: {com:#x}")));
    }
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = SW_HIDE;
    let result = unsafe {
        if ShellExecuteExW(&mut info) == 0 {
            Err(spawn_error(GetLastError(), &exe.to_string_lossy()))
        } else if info.hProcess.is_null() {
            Err(SpawnError::Other("Windows returned no launch helper handle".into()))
        } else {
            Ok(OwnedHandle::from_raw_handle(info.hProcess))
        }
    };
    if com >= 0 {
        unsafe { CoUninitialize() };
    }
    result
}

/// Entry point for the one-shot helper. Its command line defines what UAC is approving.
pub fn run_helper(argv: &[String]) -> io::Result<()> {
    let [id, controller, window, path, cwd, args @ ..] = argv else {
        return Err(io::Error::other("missing elevated launch arguments"));
    };
    let id = id.parse().map_err(io::Error::other)?;
    let controller = controller.parse().map_err(io::Error::other)?;
    let mut pipe = Pipe::connect(id, controller)?;
    if pipe.read(STARTUP)? != [START] {
        return Err(io::Error::other("invalid elevated launch command"));
    }
    let window = Window::from_setting(window);
    let (pid, child) = match spawn_direct(path, cwd, args, window != Window::Normal) {
        Ok(child) => child,
        Err(code) => return pipe.reply(false, code),
    };
    if window != Window::Normal {
        // The watcher gets its own handle; this one tells the helper when its child is gone.
        if let Ok(watch) = child.try_clone() {
            tuck(pid, watch, window);
        }
    }
    pipe.reply(true, pid)?;
    let served = serve_child(pipe, pid, &child);
    // Stagehand quit (or the pipe broke) with the child still running: never leave it hidden.
    if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } == WAIT_TIMEOUT {
        show_windows(pid, false);
    }
    served
}

fn serve_child(mut pipe: Pipe, pid: u32, child: &OwnedHandle) -> io::Result<()> {
    while unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } == WAIT_TIMEOUT {
        let Ok(available) = pipe.available() else { break };
        if available == 0 {
            sleep(IDLE_POLL);
            continue;
        }
        // The caller can only act on the handle created by this launch, with no path or PID input.
        match pipe.read(REPLY)? {
            [CLOSE] => {
                let CloseWindows { posted, access_denied } = post_close(pid);
                pipe.reply(access_denied, posted)?;
            }
            [END_SESSION] => {
                let r = end_session(pid);
                pipe.reply_flags(pack(r), r.asked)?;
            }
            [command @ (SHOW_FRONT | SHOW_MINIMIZED)] => {
                let shown = show_windows(pid, command == SHOW_FRONT);
                pipe.reply(true, shown)?;
            }
            [KILL] => {
                let killed = unsafe { TerminateProcess(child.as_raw_handle(), 1) } != 0;
                pipe.reply(killed, 0)?;
            }
            _ => return Err(io::Error::other("invalid elevated child command")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::has_visible_window;

    #[test]
    fn helper_routes_close_to_its_own_child() {
        let path = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        let id = Uuid::new_v4();
        let mut pipe = Pipe::listen(id).unwrap();
        let controller = std::process::id();
        let worker = std::thread::spawn(move || run_helper(&[
            id.to_string(), controller.to_string(), "minimized".into(), path.into(), String::new(),
            "-NoProfile".into(), "-Command".into(),
            "Add-Type -AssemblyName System.Windows.Forms; [void][System.Windows.Forms.Form]::new().ShowDialog()".into(),
        ]));
        pipe.accept(controller).unwrap();
        pipe.0.write_all(&[START]).unwrap();
        let (started, pid) = pipe.receive(STARTUP).unwrap();
        assert!(started, "Windows error {pid}");
        let children = Children::default();
        children.managed.lock().unwrap().insert(pid, (path.into(), pipe));
        let deadline = Instant::now() + STARTUP;
        while !has_visible_window(pid) && Instant::now() < deadline {
            sleep(POLL);
        }
        assert_eq!(children.kill(pid, r"C:\different.exe"), Some(false));
        let closed = children.close(pid).is_some_and(|r| r.posted > 0 && !r.access_denied);
        let deadline = Instant::now() + REPLY * 5;
        while !worker.is_finished() && Instant::now() < deadline {
            sleep(POLL);
        }
        let exited = worker.is_finished();
        if !exited {
            children.kill(pid, path);
        }
        drop(children);
        worker.join().unwrap().unwrap();
        assert!(closed && exited, "the helper did not close its child's window");
    }
}
