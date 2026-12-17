use std::sync::Once;

#[allow(dead_code)] // wired up by the hooks task
mod gate;

use pyo3::prelude::*;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

pyo3::create_exception!(deskdive._native, Blocked, pyo3::exceptions::PyRuntimeError);

static START: Once = Once::new();

#[pyfunction]
fn start(py: Python<'_>) {
    py.detach(|| {
        START.call_once(|| {
            // Fails harmlessly if the host process already fixed its DPI context.
            // SAFETY: plain Win32 call with a constant context handle.
            let _ = unsafe {
                SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            };
        });
    });
}

// ponytail: nothing to tear down yet; hooks/overlay tasks add shutdown here.
#[pyfunction]
fn stop() {}

#[pymodule]
mod _native {
    #[pymodule_export]
    use super::{start, stop, Blocked};
}
