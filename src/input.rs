use std::mem::size_of;
use std::thread::sleep;
use std::time::Duration;

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::hooks::gate_check;
use crate::Blocked;

const WHEEL_DELTA: i32 = 120;
const VK_RETURN: u16 = 0x0D;
// Up to this many chars are typed as Unicode key events and never touch the clipboard.
const UNICODE_MAX_CHARS: usize = 200;
// Clipboard path only: how long the target app gets to read the clipboard before it is restored.
const PASTE_SETTLE: Duration = Duration::from_millis(500);

enum Fail {
    Blocked(&'static str),
    Os(String),
}

impl From<String> for Fail {
    fn from(s: String) -> Self {
        Fail::Os(s)
    }
}

fn to_py(f: Fail) -> PyErr {
    match f {
        Fail::Blocked(reason) => Blocked::new_err(reason),
        Fail::Os(msg) => PyRuntimeError::new_err(msg),
    }
}

fn gate() -> Result<(), Fail> {
    gate_check().map_err(|r| Fail::Blocked(r.as_str()))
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

fn unicode_event(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wScan: unit,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

// One group of key events per typed char: line breaks become Enter, everything else UTF-16 units.
fn char_inputs(text: &str) -> Vec<Vec<INPUT>> {
    text.replace("\r\n", "\n")
        .chars()
        .map(|c| match c {
            '\n' | '\r' => vec![key_event(VK_RETURN, false), key_event(VK_RETURN, true)],
            c => c
                .encode_utf16(&mut [0; 2])
                .iter()
                .flat_map(|&u| [unicode_event(u, false), unicode_event(u, true)])
                .collect(),
        })
        .collect()
}

fn type_unicode(text: &str) -> Result<(), Fail> {
    for group in char_inputs(text) {
        gate()?;
        send(&group)?;
    }
    Ok(())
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
        let step = gate().and_then(|()| Ok(send(&[key_event(vk, false)])?));
        if let Err(e) = step {
            release_keys(&pressed);
            return Err(e);
        }
        pressed.push(vk);
    }
    release_keys(&pressed);
    Ok(())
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
    gate()?;
    move_to(x, y)?;
    for _ in 0..if double { 2 } else { 1 } {
        gate()?;
        send(&[mouse_event(down, 0, 0, 0)])?;
        // The up always follows its down; a button is never left held.
        send(&[mouse_event(up, 0, 0, 0)])?;
    }
    Ok(())
}

pub fn swap_paste(text: &str, paste: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    // ponytail: only text is preserved; an image or file list on the clipboard is cleared.
    let old = cb.get_text().ok();
    cb.set_text(text).map_err(|e| e.to_string())?;
    let pasted = paste();
    // ponytail: fixed settle time; an app slower than this pastes the restored text. Only text over
    // UNICODE_MAX_CHARS comes here; poll the target for the paste if that proves too slow.
    sleep(PASTE_SETTLE);
    let restored = match old {
        Some(t) => cb.set_text(t),
        None => cb.clear(),
    };
    pasted?;
    restored.map_err(|e| e.to_string())
}

#[pyfunction]
#[pyo3(signature = (x, y, button = "left", double = false))]
pub fn click(py: Python<'_>, x: i32, y: i32, button: &str, double: bool) -> PyResult<()> {
    py.detach(|| click_inner(x, y, button, double)).map_err(to_py)
}

#[pyfunction]
pub fn scroll(py: Python<'_>, x: i32, y: i32, notches: i32) -> PyResult<()> {
    py.detach(|| -> Result<(), Fail> {
        gate()?;
        move_to(x, y)?;
        let delta = notches.saturating_mul(WHEEL_DELTA);
        Ok(send(&[mouse_event(MOUSEEVENTF_WHEEL, 0, 0, delta)])?)
    })
    .map_err(to_py)
}

#[pyfunction]
pub fn press_keys(py: Python<'_>, combo: &str) -> PyResult<()> {
    py.detach(|| press_vks(&parse_combo(combo)?))
        .map_err(to_py)
}

#[pyfunction]
pub fn paste_text(py: Python<'_>, text: &str) -> PyResult<()> {
    py.detach(|| -> Result<(), Fail> {
        gate()?;
        if text.chars().count() <= UNICODE_MAX_CHARS {
            return type_unicode(text);
        }
        let mut blocked = None;
        let pasted = swap_paste(text, || {
            press_vks(&[0x11, 0x56]).map_err(|f| match f {
                Fail::Blocked(r) => {
                    blocked = Some(r);
                    format!("blocked: {r}")
                }
                Fail::Os(m) => m,
            })
        });
        match blocked {
            Some(r) => Err(Fail::Blocked(r)),
            None => Ok(pasted?),
        }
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

    fn decode(groups: &[Vec<INPUT>]) -> Vec<(u16, u16, bool)> {
        groups
            .iter()
            .flatten()
            // SAFETY: char_inputs only builds keyboard INPUTs.
            .map(|i| unsafe { i.Anonymous.ki })
            .map(|k| (k.wVk.0, k.wScan, k.dwFlags.contains(KEYEVENTF_KEYUP)))
            .collect()
    }

    #[test]
    fn unicode_inputs_cover_newlines_and_surrogates() {
        let groups = char_inputs("é\r\n😀\n");
        assert_eq!(groups.len(), 4); // é, Enter, 😀, Enter
        assert_eq!(
            decode(&groups),
            [
                (0, 0xE9, false),
                (0, 0xE9, true),
                (VK_RETURN, 0, false),
                (VK_RETURN, 0, true),
                (0, 0xD83D, false),
                (0, 0xD83D, true),
                (0, 0xDE00, false),
                (0, 0xDE00, true),
                (VK_RETURN, 0, false),
                (VK_RETURN, 0, true),
            ]
        );
        let unicode = &groups[0][0];
        // SAFETY: keyboard INPUT built above.
        assert!(unsafe { unicode.Anonymous.ki }.dwFlags.contains(KEYEVENTF_UNICODE));
    }

    #[test]
    fn swap_paste_restores_clipboard() {
        let mut cb = arboard::Clipboard::new().unwrap();
        cb.set_text("original").unwrap();
        let mut seen = String::new();
        swap_paste("héllo\n😀", || {
            seen = arboard::Clipboard::new().unwrap().get_text().unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, "héllo\n😀");
        assert_eq!(cb.get_text().unwrap(), "original");
    }
}
