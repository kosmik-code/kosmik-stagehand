//! "Browse…" on the page: Windows' own Open dialog, shown by this process (the page can't read full
//! paths from a browser file picker). One dialog at a time; it runs on its own thread with COM set up.

use crate::procs::wide;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_DONTADDTORECENT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SetForegroundWindow, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

static OPEN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, PartialEq)]
pub enum BrowseError {
    /// A dialog is already open.
    Busy,
    /// Windows couldn't show it.
    Failed,
}

/// Asks for a program file, starting in the folder of `current` when that folder exists.
/// `Ok(None)` when the dialog was cancelled.
pub async fn pick_program(current: String, title: String) -> Result<Option<String>, BrowseError> {
    if OPEN.swap(true, Ordering::SeqCst) {
        return Err(BrowseError::Busy);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(open_dialog(&current, &title));
    });
    let answer = rx.await.unwrap_or(Err(BrowseError::Failed));
    OPEN.store(false, Ordering::SeqCst);
    answer
}

/// The folder the dialog starts in: the current file's folder, or the folder itself, if it exists.
fn start_folder(current: &str) -> Option<String> {
    let p = Path::new(current.trim().trim_matches('"'));
    if current.trim().is_empty() {
        return None;
    }
    let dir = if p.is_dir() { Some(p) } else { p.parent().filter(|d| d.is_dir()) }?;
    Some(dir.to_string_lossy().into_owned())
}

fn open_dialog(current: &str, title: &str) -> Result<Option<String>, BrowseError> {
    // SAFETY: plain Win32 calls on this thread; every buffer handed to Windows outlives the call.
    unsafe {
        let com = CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
        // An invisible topmost owner in the middle of the screen: the dialog opens centred and above
        // the browser instead of behind it (this process isn't the one the user just clicked in).
        let class = wide("STATIC");
        let (cx, cy) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let owner = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST, class.as_ptr(), null(), WS_POPUP, cx / 2, cy / 3, 0, 0, null_mut(), null_mut(), null_mut(), null());
        if !owner.is_null() {
            SetForegroundWindow(owner);
        }
        let filter: Vec<u16> = "Programs (*.exe)\0*.exe\0All files\0*.*\0\0".encode_utf16().collect();
        let mut file = vec![0u16; 4096];
        let start = start_folder(current).map(|d| wide(&d));
        let title = wide(title);
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = owner;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file.as_mut_ptr();
        ofn.nMaxFile = file.len() as u32;
        ofn.lpstrInitialDir = start.as_ref().map_or(null(), |s| s.as_ptr());
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR | OFN_DONTADDTORECENT;
        let picked = GetOpenFileNameW(&mut ofn) != 0;
        if !owner.is_null() {
            DestroyWindow(owner);
        }
        if com >= 0 {
            CoUninitialize();
        }
        if !picked {
            // Cancel and a real failure both return 0; only a failure sets an extended error.
            let err = windows_sys::Win32::UI::Controls::Dialogs::CommDlgExtendedError();
            return if err == 0 { Ok(None) } else { Err(BrowseError::Failed) };
        }
        let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
        Ok(Some(String::from_utf16_lossy(&file[..len])))
    }
}

#[cfg(test)]
mod tests {
    use super::start_folder;

    #[test]
    fn starts_in_the_folder_of_the_current_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let file = dir.join("no-such-program.exe");
        assert_eq!(start_folder(&file.to_string_lossy()), Some(dir.to_string_lossy().into_owned()));
        assert_eq!(start_folder(&format!("\"{}\"", file.to_string_lossy())), Some(dir.to_string_lossy().into_owned()));
        assert_eq!(start_folder(&dir.to_string_lossy()), Some(dir.to_string_lossy().into_owned()));
        assert_eq!(start_folder(""), None);
        assert_eq!(start_folder(r"Z:\nowhere\at\all\x.exe"), None);
    }
}
