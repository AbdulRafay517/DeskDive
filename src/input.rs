use std::mem::size_of;
use std::sync::{Mutex, MutexGuard};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, IsIconic, IsWindowVisible, PostMessageW, ShowWindowAsync, SwitchToThisWindow, WM_CLOSE,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE,
};

use crate::desktop::foreground;
use crate::gate::BlockReason;
use crate::hooks::{gate_check, INPUT_ADMISSION};
use crate::Blocked;

const WHEEL_DELTA: i32 = 120;
// How long the target app gets to read the clipboard before the user's text is restored. Nothing waits for this.
// ponytail: an app that takes longer still pastes the user's text; only delayed rendering would tell when it has read ours.
const PASTE_GRACE: Duration = Duration::from_secs(2);
// The least it gets when the clipboard is needed sooner.
const PASTE_MIN: Duration = Duration::from_millis(500);
// ponytail: a user who never goes idle gets user_active after this, so the agent looks again instead of hanging.
const USER_WAIT: Duration = Duration::from_secs(5);
// How long a window gets to come to the front.
const FOCUS_WAIT: Duration = Duration::from_secs(1);
// The longest a window gets to close before it is reported as still open.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

pub(crate) enum Fail {
    Blocked(&'static str),
    Os(String),
}

impl From<String> for Fail {
    fn from(s: String) -> Self {
        Fail::Os(s)
    }
}

pub(crate) fn to_py(f: Fail) -> PyErr {
    match f {
        Fail::Blocked(reason) => Blocked::new_err(reason),
        Fail::Os(msg) => PyRuntimeError::new_err(msg),
    }
}

fn gate() -> Result<(), Fail> {
    gate_check().map_err(|r| Fail::Blocked(r.as_str()))
}

// User input pauses the agent between actions instead of stopping it. Within an
// action admit still fails fast, so a held modifier never mixes with the user's keys.
pub(crate) fn wait_for_user() {
    let deadline = Instant::now() + USER_WAIT;
    while gate_check() == Err(BlockReason::UserActive) && Instant::now() < deadline {
        sleep(Duration::from_millis(50));
    }
}

pub(crate) fn admit<T>(action: impl FnOnce() -> Result<T, String>) -> Result<T, Fail> {
    let _admission = INPUT_ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
    gate()?;
    Ok(action()?)
}

pub fn parse_combo(combo: &str) -> Result<Vec<u16>, String> {
    let mut mods = Vec::new();
    let mut main = None;
    for part in combo.split('+') {
        let name = part.trim().to_ascii_lowercase();
        let modifier = match name.as_str() {
            "ctrl" => Some(0x11),
            "shift" => Some(0x10),
            "alt" => Some(0x12),
            "win" => Some(0x5B),
            _ => None,
        };
        if let Some(vk) = modifier {
            mods.push(vk);
            continue;
        }
        let vk = key_vk(&name).ok_or_else(|| format!("unknown key '{part}' in '{combo}'"))?;
        if main.replace(vk).is_some() {
            return Err(format!("more than one non-modifier key in '{combo}'"));
        }
    }
    mods.extend(main);
    if mods.is_empty() {
        return Err("empty key combo".into());
    }
    Ok(mods)
}

fn key_vk(name: &str) -> Option<u16> {
    let named = match name {
        "enter" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "backspace" => 0x08,
        "delete" => 0x2E,
        "space" => 0x20,
        "up" => 0x26,
        "down" => 0x28,
        "left" => 0x25,
        "right" => 0x27,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        _ => 0,
    };
    if named != 0 {
        return Some(named);
    }
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
        return (1..=12).contains(&n).then(|| 0x70 + n - 1);
    }
    match name.as_bytes() {
        [c @ (b'a'..=b'z')] => Some(u16::from(c.to_ascii_uppercase())),
        [c @ (b'0'..=b'9')] => Some(u16::from(*c)),
        _ => None,
    }
}

fn is_extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2E)
}

fn send(inputs: &[INPUT]) -> Result<(), String> {
    // SAFETY: `inputs` is a valid slice of fully initialised INPUT structs.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err(format!("SendInput injected {sent} of {} events", inputs.len()))
    }
}

fn key_event(vk: u16, up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn mouse_event(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as _,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

// Best effort: a release must go out even if the first attempt fails.
fn release_keys(pressed: &[u16]) {
    for &vk in pressed.iter().rev() {
        let _ = send(&[key_event(vk, true)]);
    }
}

fn press_vks(vks: &[u16]) -> Result<(), Fail> {
    let mut pressed = Vec::with_capacity(vks.len());
    for &vk in vks {
        let step = admit(|| send(&[key_event(vk, false)]));
        if let Err(e) = step {
            release_keys(&pressed);
            return Err(e);
        }
        pressed.push(vk);
    }
    release_keys(&pressed);
    Ok(())
}

// Select-all and paste as one batch, which Windows keeps free of other input: the user cannot type between the two.
fn replace_with_paste() -> Result<(), Fail> {
    const CTRL: u16 = 0x11;
    let keys = [(CTRL, false), (0x41, false), (0x41, true), (0x56, false), (0x56, true), (CTRL, true)];
    admit(|| {
        send(&keys.map(|(vk, up)| key_event(vk, up))).inspect_err(|_| release_keys(&[CTRL, 0x41, 0x56]))
    })
}

fn virtual_desk_norm(x: i32, y: i32) -> (i32, i32) {
    // SAFETY: GetSystemMetrics has no preconditions.
    let (l, t, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let norm = |v: i32, origin: i32, size: i32| {
        (i64::from(v - origin) * 65535 / i64::from((size - 1).max(1))).clamp(0, 65535) as i32
    };
    (norm(x, l, w), norm(y, t, h))
}

fn move_to(x: i32, y: i32) -> Result<(), String> {
    let (nx, ny) = virtual_desk_norm(x, y);
    send(&[mouse_event(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        nx,
        ny,
        0,
    )])
}

fn click_inner(x: i32, y: i32, button: &str, double: bool) -> Result<(), Fail> {
    let (down, up) = match button {
        "left" => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        other => return Err(Fail::Os(format!("unknown mouse button '{other}'"))),
    };
    wait_for_user();
    admit(|| move_to(x, y))?;
    for _ in 0..if double { 2 } else { 1 } {
        admit(|| send(&[mouse_event(down, 0, 0, 0)]))?;
        // The up always follows its down; a button is never left held.
        send(&[mouse_event(up, 0, 0, 0)])?;
    }
    Ok(())
}

struct Pasted {
    text: String,
    users: Option<String>,
    at: Instant,
}

// The last paste, while the user's clipboard still has to be restored.
static PASTED: Mutex<Option<Pasted>> = Mutex::new(None);

fn pasted() -> MutexGuard<'static, Option<Pasted>> {
    PASTED.lock().unwrap_or_else(|e| e.into_inner())
}

// Puts the user's clipboard back now, once the target app has had the least time to read ours.
pub fn finish_paste() {
    let mut pending = pasted();
    if let Some(paste) = pending.take() {
        sleep(PASTE_MIN.saturating_sub(paste.at.elapsed()));
        paste.restore();
    }
}

impl Pasted {
    fn restore(self) {
        if let Ok(mut cb) = arboard::Clipboard::new() {
            restore_clipboard(&mut cb, &self.text, self.users);
        }
    }
}

fn uses_clipboard(vks: &[u16]) -> bool {
    let with_modifier = vks.contains(&0x11) || vks.contains(&0x5B);
    with_modifier && matches!(vks.last(), Some(0x43 | 0x56 | 0x58))
}

fn restore_clipboard(cb: &mut arboard::Clipboard, pasted: &str, old: Option<String>) {
    // Something copied since the paste is newer than what we saved, so it stays.
    if cb.get_text().ok().as_deref() != Some(pasted) {
        return;
    }
    let _ = match old {
        Some(text) => cb.set_text(text),
        None => cb.clear(),
    };
}

#[cfg(test)]
fn swap_paste(text: &str, paste: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    swap_paste_guarded(text, |cb, text| cb.set_text(text).map_err(|e| e.to_string()), paste)
}

fn swap_paste_guarded<E: From<String>>(
    text: &str,
    write: impl FnOnce(&mut arboard::Clipboard, &str) -> Result<(), E>,
    paste: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    finish_paste();
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    // ponytail: only text is preserved; an image or file list on the clipboard is cleared.
    let users = cb.get_text().ok();
    write(&mut cb, text)?;
    if let Err(e) = paste() {
        restore_clipboard(&mut cb, text, users);
        return Err(e);
    }
    let at = Instant::now();
    *pasted() = Some(Pasted { text: text.to_owned(), users, at });
    // The agent moves on while the target app reads the clipboard.
    thread::spawn(move || {
        sleep(PASTE_GRACE);
        // Restored under the lock, or a new paste could mistake our text for the user's.
        let mut pending = pasted();
        if let Some(paste) = pending.take_if(|paste| paste.at == at) {
            paste.restore();
        }
    });
    Ok(())
}

#[pyfunction]
#[pyo3(signature = (x, y, button = "left", double = false))]
pub fn click(py: Python<'_>, x: i32, y: i32, button: &str, double: bool) -> PyResult<()> {
    py.detach(|| click_inner(x, y, button, double)).map_err(to_py)
}

#[pyfunction]
pub fn hover(py: Python<'_>, x: i32, y: i32) -> PyResult<()> {
    py.detach(|| {
        wait_for_user();
        admit(|| move_to(x, y))
    })
    .map_err(to_py)
}

/// Brings a window to the front, restoring it if minimized. Returns whether Windows reports it in front.
#[pyfunction]
pub fn focus_window(py: Python<'_>, handle: isize) -> PyResult<bool> {
    py.detach(|| {
        let hwnd = HWND(handle as *mut _);
        wait_for_user();
        admit(|| {
            // SAFETY: both calls accept any handle value; a stale one is ignored.
            unsafe {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                }
                SwitchToThisWindow(hwnd, true);
            }
            Ok(())
        })?;
        let deadline = Instant::now() + FOCUS_WAIT;
        loop {
            if foreground() == hwnd {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            sleep(Duration::from_millis(20));
        }
    })
    .map_err(to_py)
}

/// Asks one window to close, as its own close button does. Returns whether it is gone; it may be asking to save instead.
#[pyfunction]
pub fn close_window(py: Python<'_>, handle: isize) -> PyResult<bool> {
    py.detach(|| {
        let hwnd = HWND(handle as *mut _);
        wait_for_user();
        admit(|| {
            // SAFETY: both calls accept any handle value; a stale one is reported as an error.
            unsafe {
                // Disabled while a dialog of its own is open: that has to be answered first.
                if IsWindowEnabled(hwnd).as_bool() {
                    PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).map_err(|e| format!("close window: {e}"))?;
                }
            }
            Ok(())
        })?;
        let deadline = Instant::now() + CLOSE_WAIT;
        // SAFETY: IsWindowVisible accepts any handle value. An app that keeps running may only hide its window.
        while unsafe { IsWindowVisible(hwnd) }.as_bool() {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            sleep(Duration::from_millis(20));
        }
        Ok(true)
    })
    .map_err(to_py)
}

#[pyfunction]
pub fn scroll(py: Python<'_>, x: i32, y: i32, notches: i32) -> PyResult<()> {
    py.detach(|| -> Result<(), Fail> {
        wait_for_user();
        admit(|| move_to(x, y))?;
        let delta = notches.saturating_mul(WHEEL_DELTA);
        admit(|| send(&[mouse_event(MOUSEEVENTF_WHEEL, 0, 0, delta)]))
    })
    .map_err(to_py)
}

#[pyfunction]
pub fn press_keys(py: Python<'_>, combo: &str) -> PyResult<()> {
    py.detach(|| {
        let vks = parse_combo(combo)?;
        if uses_clipboard(&vks) {
            finish_paste();
        }
        wait_for_user();
        press_vks(&vks)
    })
        .map_err(to_py)
}

/// Pastes text into the focused control, over all of its existing text when replace is set.
#[pyfunction]
#[pyo3(signature = (text, replace = false))]
pub fn paste_text(py: Python<'_>, text: &str, replace: bool) -> PyResult<()> {
    py.detach(|| {
        wait_for_user();
        swap_paste_guarded(
            text,
            |cb, text| admit(|| cb.set_text(text).map_err(|e| e.to_string())),
            || if replace { replace_with_paste() } else { press_vks(&[0x11, 0x56]) },
        )
    })
    .map_err(to_py)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combo_ctrl_shift_t() {
        assert_eq!(parse_combo("Ctrl+Shift+T").unwrap(), vec![0x11, 0x10, 0x54]);
    }

    #[test]
    fn combo_win_alone() {
        assert_eq!(parse_combo("win").unwrap(), vec![0x5B]);
    }

    #[test]
    fn combo_rejects_unknown() {
        assert!(parse_combo("ctrl+banana").is_err());
    }

    #[test]
    fn swap_paste_restores_clipboard() {
        let mut cb = arboard::Clipboard::new().unwrap();
        let users = cb.get_text().ok();
        cb.set_text("original").unwrap();
        let mut seen = String::new();
        swap_paste("héllo\n😀", || {
            seen = arboard::Clipboard::new().unwrap().get_text().unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, "héllo\n😀");
        finish_paste();
        assert_eq!(cb.get_text().unwrap(), "original");

        // Text copied right after a paste survives the restore. Same test, because the clipboard is shared.
        swap_paste("pasted", || Ok(())).unwrap();
        cb.set_text("copied since").unwrap();
        finish_paste();
        assert_eq!(cb.get_text().unwrap(), "copied since");

        cb.set_text("original").unwrap();
        assert!(swap_paste("failed", || Err("blocked".into())).is_err());
        assert_eq!(cb.get_text().unwrap(), "original");

        // Without being asked for, the clipboard comes back on its own.
        swap_paste("pasted", || Ok(())).unwrap();
        sleep(PASTE_MIN);
        assert_eq!(cb.get_text().unwrap(), "pasted");
        sleep(PASTE_GRACE);
        assert_eq!(cb.get_text().unwrap(), "original");
        if let Some(text) = users {
            cb.set_text(text).unwrap();
        }
    }

    #[test]
    fn clipboard_combos() {
        for combo in ["ctrl+c", "ctrl+shift+v", "ctrl+x", "win+v"] {
            assert!(uses_clipboard(&parse_combo(combo).unwrap()), "{combo}");
        }
        for combo in ["ctrl+enter", "enter", "v", "ctrl+a"] {
            assert!(!uses_clipboard(&parse_combo(combo).unwrap()), "{combo}");
        }
    }
}
