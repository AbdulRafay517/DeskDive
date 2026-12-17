use std::sync::Once;

mod capture;
mod gate;
mod hooks;
mod input;
mod overlay;
mod uia;

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

pyo3::create_exception!(deskdive._native, Blocked, pyo3::exceptions::PyRuntimeError);

static START: Once = Once::new();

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
        hooks::start_hooks()
            .and_then(|()| capture::start_capture())
            .and_then(|()| overlay::start_overlay())
    })
    .map_err(PyRuntimeError::new_err)
}

#[pyfunction]
fn stop(py: Python<'_>) -> PyResult<()> {
    py.detach(|| {
        overlay::stop_overlay()
            .and(capture::stop_capture())
            .and(hooks::stop_hooks())
    })
        .map_err(PyRuntimeError::new_err)
}

#[pymodule]
mod _native {
    #[pymodule_export]
    use super::capture::{capture_frame, Frame};
    #[pymodule_export]
    use super::hooks::{await_decision, poll_event, reset_gate};
    #[pymodule_export]
    use super::input::{click, paste_text, press_keys, scroll};
    #[pymodule_export]
    use super::overlay::{overlay_circle, overlay_clear, overlay_text};
    #[pymodule_export]
    use super::uia::find_elements;
    #[pymodule_export]
    use super::{start, stop, Blocked};
}
