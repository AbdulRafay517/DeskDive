use std::ffi::c_void;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowLongW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, GWL_EXSTYLE, SW_SHOWNORMAL, WS_EX_TOOLWINDOW,
};

use crate::input::{admit, to_py, wait_for_user, Fail};

const WINDOW_POLL: Duration = Duration::from_millis(50);

type Window = (isize, String, String, bool, bool);

pub(crate) fn foreground() -> HWND {
    // SAFETY: GetForegroundWindow has no preconditions.
    unsafe { GetForegroundWindow() }
}

fn title(hwnd: HWND) -> String {
    let mut text = [0u16; 256];
    // SAFETY: the call writes at most text.len() characters; a stale handle yields 0.
    let len = unsafe { GetWindowTextW(hwnd, &mut text) };
    String::from_utf16_lossy(&text[..len.max(0) as usize])
}

fn app_name(path: &str) -> String {
    Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn executable(hwnd: HWND) -> String {
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    let mut pid = 0;
    // SAFETY: every pointer outlives its call, len holds the buffer's size, and the process handle is closed once.
    let found = unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let found = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        found
    };
    found.map_or_else(|_| String::new(), |()| String::from_utf16_lossy(&path[..len as usize]))
}

// Suspended Store apps stay "visible" but cloaked.
// ponytail: windows on other virtual desktops are cloaked too, so they are left out.
fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: the attribute is a DWORD, and cloaked outlives the call.
    let _ = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast::<c_void>(), size_of::<u32>() as u32)
    };
    cloaked != 0
}

unsafe extern "system" fn collect(hwnd: HWND, found: LPARAM) -> BOOL {
    // SAFETY: all_windows passes a pointer to a Vec that lives until EnumWindows returns.
    unsafe { (*(found.0 as *mut Vec<HWND>)).push(hwnd) };
    true.into()
}

fn all_windows() -> Result<Vec<HWND>, String> {
    let mut found: Vec<HWND> = Vec::new();
    // SAFETY: collect only uses the pointer while this call runs.
    unsafe { EnumWindows(Some(collect), LPARAM(&raw mut found as isize)) }.map_err(|e| format!("list windows: {e}"))?;
    Ok(found)
}

/// Every titled window the user can switch to, front to back, including minimized ones, as
/// (handle, app, title, minimized, in_front).
#[pyfunction]
pub fn list_windows(py: Python<'_>) -> PyResult<Vec<Window>> {
    py.detach(|| {
        let front = foreground();
        let windows = all_windows()?.into_iter().filter_map(|hwnd| {
            // SAFETY: both calls accept any handle value.
            let hidden = unsafe {
                !IsWindowVisible(hwnd).as_bool() || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
            };
            if hidden || is_cloaked(hwnd) {
                return None;
            }
            let title = title(hwnd);
            // SAFETY: IsIconic accepts any handle value.
            let minimized = unsafe { IsIconic(hwnd) }.as_bool();
            (!title.is_empty()).then(|| (hwnd.0 as isize, app_name(&executable(hwnd)), title, minimized, hwnd == front))
        });
        Ok(windows.collect())
    })
    .map_err(|e: String| PyRuntimeError::new_err(e))
}

/// The handle and title of the foreground window: (0, "") when there is none.
#[pyfunction]
pub fn window_in_front(py: Python<'_>) -> (isize, String) {
    py.detach(|| {
        let hwnd = foreground();
        (hwnd.0 as isize, title(hwnd))
    })
}

/// Waits for a titled window other than before to come to the front. Returns its title, or None if none came in time.
#[pyfunction]
#[pyo3(signature = (before, timeout_ms = 5000))]
pub fn wait_for_new_window(py: Python<'_>, before: isize, timeout_ms: u64) -> Option<String> {
    py.detach(|| {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            let hwnd = foreground();
            if !hwnd.is_invalid() && hwnd.0 as isize != before {
                let title = title(hwnd);
                if !title.is_empty() {
                    return Some(title);
                }
            }
            sleep(WINDOW_POLL);
        }
        None
    })
}

fn open(app_id: &str) -> Result<(), String> {
    let target = HSTRING::from(format!("shell:AppsFolder\\{app_id}"));
    // SAFETY: target is a NUL-terminated string that outlives the call; the null arguments are documented as optional.
    let code = unsafe { ShellExecuteW(None, PCWSTR::null(), &target, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    // Documented: anything above 32 is success.
    match code.0 as isize {
        33.. => Ok(()),
        code => Err(format!("start app: ShellExecute error {code}")),
    }
}

/// Starts an installed app by its Start menu id. Returns the window that was in front just before, read only once the
/// user has paused, so that a window they switch to meanwhile is not taken for the app's.
#[pyfunction]
pub fn launch_app(py: Python<'_>, app_id: &str) -> PyResult<isize> {
    py.detach(|| {
        wait_for_user();
        // Only checked, not held: Windows can take a while to start an app, and holding it would delay the user
        // taking control back.
        admit(|| Ok(()))?;
        let before = foreground().0 as isize;
        open(app_id).map_err(Fail::Os)?;
        Ok(before)
    })
    .map_err(to_py)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_name_is_the_executable_stem() {
        assert_eq!(app_name(r"C:\Program Files\App\Some App.exe"), "Some App");
        assert_eq!(app_name(""), "");
    }
}
