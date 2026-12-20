use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pyo3::prelude::*;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLKHF_UP, LLMHF_INJECTED, MSG,
    MSLLHOOKSTRUCT, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_QUIT,
};

use crate::gate::{BlockReason, Gate, GateEvent};

const VK_RETURN: u32 = 0x0D;
const VK_ESCAPE: u32 = 0x1B;

#[derive(Default)]
struct State {
    gate: Gate,
    events: VecDeque<GateEvent>,
    deciding: bool,
    decision: Option<bool>,
    swallow_up: Option<u32>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        gate: Gate::new(),
        ..Default::default()
    })
});
// This lock orders ownership changes against action starts without holding the
// hook state lock during SendInput. Windows can call a low-level hook during a send.
pub(crate) static INPUT_ADMISSION: Mutex<()> = Mutex::new(());
static DECIDED: Condvar = Condvar::new();
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
static THREAD: Mutex<Option<(u32, JoinHandle<()>)>> = Mutex::new(None);

fn now_ms() -> u64 {
    EPOCH.elapsed().as_millis() as u64
}

// A panic while holding the lock must not take the hook proc down with it.
fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn gate_check() -> Result<(), BlockReason> {
    state().gate.check(now_ms())
}

// Returns true when the key must be swallowed.
fn on_key(vk: u32, up: bool, injected: bool) -> bool {
    if injected {
        return false;
    }
    let mut s = state();
    if up {
        return s.swallow_up.take_if(|v| *v == vk).is_some();
    }
    if s.deciding && (vk == VK_RETURN || vk == VK_ESCAPE) {
        // Decision keys are an answer, not user activity: Enter must not block the action it confirms.
        s.deciding = false;
        s.decision = Some(vk == VK_RETURN);
        s.swallow_up = Some(vk);
        DECIDED.notify_all();
        return true;
    }
    if let Some(ev) = s.gate.on_key(vk == VK_ESCAPE, false, now_ms()) {
        s.events.push_back(ev);
    }
    false
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT owned by the system.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if on_key(
            k.vkCode,
            k.flags.contains(LLKHF_UP),
            k.flags.contains(LLKHF_INJECTED),
        ) {
            return LRESULT(1);
        }
    }
    // SAFETY: forwarding the unmodified hook arguments.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT owned by the system.
        let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        // Every WH_MOUSE_LL message is a real move, button or wheel event.
        let injected = m.flags & LLMHF_INJECTED != 0;
        let mut s = state();
        if let Some(ev) = s.gate.on_mouse(injected, now_ms()) {
            s.events.push_back(ev);
        }
    }
    // SAFETY: forwarding the unmodified hook arguments.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn hook_thread(ready: mpsc::Sender<Result<u32, String>>) {
    let mut msg = MSG::default();
    // SAFETY: plain Win32 calls on this thread; hooks are removed before it exits.
    unsafe {
        // Create this thread's message queue before anyone can PostThreadMessageW to it.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0);
        let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
        let (kb, ms) = match (kb, ms) {
            (Ok(kb), Ok(ms)) => (kb, ms),
            (kb, ms) => {
                let err = format!(
                    "SetWindowsHookExW failed: {:?} {:?}",
                    kb.as_ref().err(),
                    ms.as_ref().err()
                );
                for h in [kb, ms].into_iter().flatten() {
                    let _ = UnhookWindowsHookEx(h);
                }
                let _ = ready.send(Err(err));
                return;
            }
        };
        let _ = ready.send(Ok(GetCurrentThreadId()));
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
        let _ = UnhookWindowsHookEx(kb);
        let _ = UnhookWindowsHookEx(ms);
    }
}

pub(crate) fn start_hooks() -> Result<(), String> {
    let mut t = THREAD.lock().unwrap_or_else(|e| e.into_inner());
    if t.is_some() {
        return Ok(());
    }
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("deskdive-hooks".into())
        .spawn(move || hook_thread(tx))
        .map_err(|e| e.to_string())?;
    let tid = rx.recv().map_err(|e| e.to_string()).and_then(|r| r);
    match tid {
        Ok(tid) => {
            *t = Some((tid, handle));
            Ok(())
        }
        Err(e) => {
            let _ = handle.join();
            Err(e)
        }
    }
}

pub(crate) fn stop_hooks() -> Result<(), String> {
    let Some((tid, handle)) = THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return Ok(());
    };
    // SAFETY: tid is our live hook thread, which owns a message queue.
    unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) }.map_err(|e| e.to_string())?;
    handle
        .join()
        .map_err(|_| "hook thread panicked".to_string())
}

#[pyfunction]
pub fn poll_event(py: Python<'_>) -> Option<&'static str> {
    py.detach(|| {
        state().events.pop_front().map(|e| match e {
            GateEvent::Cancel => "cancel",
            GateEvent::UserTookOver => "user_took_over",
        })
    })
}

fn wait_decision(timeout_ms: u64) -> bool {
    let mut s = state();
    if matches!(s.gate.check(now_ms()), Err(BlockReason::UserControl)) {
        return false;
    }
    s.deciding = true;
    s.decision = None;
    let (mut s, _) = DECIDED
        .wait_timeout_while(s, Duration::from_millis(timeout_ms), |s| {
            s.decision.is_none()
        })
        .unwrap_or_else(|e| e.into_inner());
    s.deciding = false;
    s.decision.take().unwrap_or(false)
}

#[pyfunction]
pub fn await_decision(py: Python<'_>, timeout_ms: u64) -> bool {
    py.detach(|| wait_decision(timeout_ms))
}

// Answers a pending await_decision with "no"; a no-op when nothing is waiting.
fn abort_decision() {
    let mut s = state();
    if s.deciding {
        s.deciding = false;
        s.decision = Some(false);
        DECIDED.notify_all();
    }
}

#[pyfunction]
pub fn cancel_decision(py: Python<'_>) {
    py.detach(abort_decision);
}

#[pyfunction]
pub fn reset_gate(py: Python<'_>) {
    py.detach(|| {
        let mut s = state();
        s.gate.reset();
        s.events.clear();
    });
}

#[pyfunction]
pub fn set_agent_control(py: Python<'_>, enabled: bool) {
    py.detach(|| {
        let _admission = INPUT_ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = state();
        s.gate.set_agent_control(enabled);
        s.events.clear();
        if !enabled && s.deciding {
            s.deciding = false;
            s.decision = Some(false);
            DECIDED.notify_all();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_answers_pending_decision_with_no() {
        abort_decision(); // nothing pending: must not leave a stale answer behind
        let waiter = std::thread::spawn(|| wait_decision(15_000));
        while !state().deciding {
            std::thread::yield_now();
        }
        let started = Instant::now();
        abort_decision();
        assert!(!waiter.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
