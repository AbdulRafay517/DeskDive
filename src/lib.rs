use std::sync::Once;

mod capture;
mod desktop;
mod gate;
mod hooks;
mod input;
mod ink;
mod overlay;
mod uia;

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

pyo3::create_exception!(desksurf._native, Blocked, pyo3::exceptions::PyRuntimeError);

static START: Once = Once::new();

type Step<'a> = (&'a dyn Fn() -> Result<(), String>, &'a dyn Fn() -> Result<(), String>);

// Runs each (start, stop) step in order; on failure, stops the steps already started, newest first.
fn start_all(steps: &[Step<'_>]) -> Result<(), String> {
    for (i, (start, _)) in steps.iter().enumerate() {
        if let Err(e) = start() {
            for (_, stop) in steps[..i].iter().rev() {
                let _ = stop();
            }
            return Err(e);
        }
    }
    Ok(())
}

#[pyfunction]
fn start(py: Python<'_>) -> PyResult<()> {
    py.detach(|| {
        START.call_once(|| {
            // Fails harmlessly if the host process already fixed its DPI context.
            // SAFETY: plain Win32 call with a constant context handle.
            let _ = unsafe {
                SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            };
        });
        start_all(&[
            (&hooks::start_hooks, &hooks::stop_hooks),
            (&capture::start_capture, &capture::stop_capture),
            (&overlay::start_overlay, &overlay::stop_overlay),
        ])
    })
    .map_err(PyRuntimeError::new_err)
}

#[pyfunction]
fn stop(py: Python<'_>) -> PyResult<()> {
    py.detach(|| {
        input::finish_paste();
        overlay::stop_overlay()
            .and(capture::stop_capture())
            .and(hooks::stop_hooks())
    })
        .map_err(PyRuntimeError::new_err)
}

#[pymodule]
mod _native {
    #[pymodule_export]
    use super::capture::{await_screen, backdrop_luma, capture_frame, now_ms, Frame};
    #[pymodule_export]
    use super::desktop::{launch_app, list_windows, wait_for_new_window, window_in_front};
    #[pymodule_export]
    use super::hooks::{await_decision, cancel_decision, poll_event, reset_gate, set_agent_control};
    #[pymodule_export]
    use super::input::{click, close_window, focus_window, hover, paste_text, press_keys, scroll};
    #[pymodule_export]
    use super::overlay::{overlay_clear, overlay_clear_marks, overlay_mark, overlay_status, overlay_text};
    #[pymodule_export]
    use super::uia::find_elements;
    #[pymodule_export]
    use super::{start, stop, Blocked};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn start_all_rolls_back_started_steps() {
        let cell = RefCell::new(Vec::new());
        let log = &cell;
        let ok = |name: &'static str| move || -> Result<(), String> {
            log.borrow_mut().push(name);
            Ok(())
        };
        let fail = || -> Result<(), String> { Err("capture failed".into()) };
        let (a_start, a_stop, c_stop) = (ok("a+"), ok("a-"), ok("c-"));
        let (b_start, b_stop) = (ok("b+"), ok("b-"));
        let err = start_all(&[(&a_start, &a_stop), (&b_start, &b_stop), (&fail, &c_stop)]);
        assert_eq!(err, Err("capture failed".to_string()));
        assert_eq!(*cell.borrow(), ["a+", "b+", "b-", "a-"]);
    }
}
