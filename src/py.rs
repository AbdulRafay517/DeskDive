//! The Python face of the native modules. It goes away with the Python worker.

use std::time::Duration;

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;

use crate::input::Fail;
use crate::{capture, desktop, hooks, input, overlay, tools, uia};

pyo3::create_exception!(desksurf._native, Blocked, PyRuntimeError);

fn failed(message: String) -> PyErr {
    PyRuntimeError::new_err(message)
}

fn to_py(fail: Fail) -> PyErr {
    match fail {
        Fail::Blocked(reason) => Blocked::new_err(reason),
        Fail::Os(message) => failed(message),
    }
}

#[pyclass(frozen)]
pub struct Frame(capture::Frame);

#[pymethods]
impl Frame {
    #[getter]
    fn jpeg(&self) -> &[u8] {
        self.0.jpeg()
    }

    #[getter]
    fn seq(&self) -> u64 {
        self.0.seq
    }

    #[getter]
    fn composed_ms(&self) -> f64 {
        self.0.composed_ms
    }

    #[getter]
    fn geometry(&self) -> u64 {
        self.0.geometry
    }

    #[getter]
    fn width(&self) -> u32 {
        self.0.width
    }

    #[getter]
    fn height(&self) -> u32 {
        self.0.height
    }

    #[getter]
    fn screen_left(&self) -> i32 {
        self.0.screen_left
    }

    #[getter]
    fn screen_top(&self) -> i32 {
        self.0.screen_top
    }

    #[getter]
    fn screen_width(&self) -> u32 {
        self.0.screen_width
    }

    #[getter]
    fn screen_height(&self) -> u32 {
        self.0.screen_height
    }

    fn changed_cells(&self, other: &Frame) -> usize {
        self.0.changed_cells(&other.0)
    }
}

#[pyfunction]
fn start(py: Python<'_>) -> PyResult<()> {
    py.detach(crate::start).map_err(failed)
}

#[pyfunction]
fn stop(py: Python<'_>) -> PyResult<()> {
    py.detach(crate::stop).map_err(failed)
}

#[pyfunction]
fn now_ms() -> f64 {
    capture::now_ms()
}

#[pyfunction]
fn capture_frame(py: Python<'_>) -> PyResult<Frame> {
    py.detach(capture::capture_frame).map(Frame).map_err(failed)
}

#[pyfunction]
#[pyo3(signature = (after_ms, baseline, still_ms = 200, timeout_ms = 700, patience_ms = 0))]
fn await_screen(
    py: Python<'_>,
    after_ms: f64,
    baseline: &Frame,
    still_ms: u32,
    timeout_ms: u32,
    patience_ms: u32,
) -> PyResult<(Frame, bool)> {
    py.detach(|| capture::await_screen(after_ms, &baseline.0, still_ms, timeout_ms, patience_ms))
        .map(|(frame, changed)| (Frame(frame), changed))
        .map_err(failed)
}

#[pyfunction]
#[pyo3(signature = (cols = 16, rows = 9))]
fn backdrop_luma(py: Python<'_>, cols: u32, rows: u32) -> Option<Vec<u8>> {
    py.detach(|| capture::backdrop_luma(cols, rows))
}

#[pyfunction]
fn poll_event(py: Python<'_>) -> Option<&'static str> {
    py.detach(hooks::poll_event)
}

#[pyfunction]
fn await_decision(py: Python<'_>, timeout_ms: u64) -> bool {
    py.detach(|| hooks::wait_decision(timeout_ms))
}

#[pyfunction]
fn cancel_decision(py: Python<'_>) {
    py.detach(hooks::abort_decision);
}

#[pyfunction]
fn reset_gate(py: Python<'_>) {
    py.detach(hooks::reset_gate);
}

#[pyfunction]
fn set_agent_control(py: Python<'_>, enabled: bool) {
    py.detach(|| hooks::set_agent_control(enabled));
}

#[pyfunction]
#[pyo3(signature = (x, y, button = "left", double = false))]
fn click(py: Python<'_>, x: i32, y: i32, button: &str, double: bool) -> PyResult<()> {
    py.detach(|| input::click(x, y, button, double)).map_err(to_py)
}

#[pyfunction]
fn close_window(py: Python<'_>, handle: isize) -> PyResult<bool> {
    py.detach(|| input::close_window(handle)).map_err(to_py)
}

#[pyfunction]
fn press_keys(py: Python<'_>, combo: &str) -> PyResult<()> {
    py.detach(|| input::press_keys(combo)).map_err(to_py)
}

#[pyfunction]
#[pyo3(signature = (text, replace = false))]
fn paste_text(py: Python<'_>, text: &str, replace: bool) -> PyResult<()> {
    py.detach(|| input::paste_text(text, replace)).map_err(to_py)
}

#[pyfunction]
fn list_windows(py: Python<'_>) -> PyResult<Vec<desktop::Window>> {
    py.detach(desktop::list_windows).map_err(failed)
}

#[pyfunction]
fn window_in_front(py: Python<'_>) -> (isize, String) {
    py.detach(desktop::window_in_front)
}

#[pyfunction]
#[pyo3(signature = (before, timeout_ms = 5000))]
fn wait_for_new_window(py: Python<'_>, before: isize, timeout_ms: u64) -> Option<String> {
    py.detach(|| desktop::wait_for_new_window(before, Duration::from_millis(timeout_ms)))
}

#[pyfunction]
fn launch_app(py: Python<'_>, app_id: &str) -> PyResult<isize> {
    py.detach(|| desktop::launch_app(app_id)).map_err(to_py)
}

#[pyfunction]
#[pyo3(signature = (name, limit = 10))]
fn find_elements(py: Python<'_>, name: &str, limit: usize) -> PyResult<Vec<uia::Hit>> {
    py.detach(|| uia::find_elements(name, limit)).map_err(failed)
}

#[pyfunction]
#[pyo3(signature = (text, ms, *, kind = None))]
fn overlay_text(py: Python<'_>, text: &str, ms: u64, kind: Option<&str>) {
    py.detach(|| overlay::show_text(text, ms, None, None, None, kind, None));
}

#[pyfunction]
#[pyo3(signature = (shape, points, ms, color = None, label = None, anchor = None))]
fn overlay_mark(
    shape: &str,
    points: Vec<(i32, i32)>,
    ms: u64,
    color: Option<&str>,
    label: Option<&str>,
    anchor: Option<&str>,
) -> PyResult<()> {
    overlay::mark(shape, points, ms, color, label, anchor).map_err(PyValueError::new_err)
}

#[pyfunction]
fn overlay_clear_marks(py: Python<'_>) {
    py.detach(overlay::clear_marks);
}

#[pyfunction]
fn overlay_clear(py: Python<'_>) {
    py.detach(overlay::clear);
}

#[pyfunction]
#[pyo3(signature = (status = None, detail = None))]
fn overlay_status(py: Python<'_>, status: Option<&str>, detail: Option<&str>) {
    py.detach(|| overlay::set_status(status, detail));
}

/// Runs one tool. The arguments and the result cross as JSON, so that the Rust side is the same for every caller.
#[pyfunction]
fn run_tool<'py>(
    py: Python<'py>,
    name: &str,
    args: &Bound<'py, PyAny>,
    seen: Option<&Frame>,
) -> PyResult<Bound<'py, PyAny>> {
    let json = py.import("json")?;
    let args: String = json.call_method1("dumps", (args,))?.extract()?;
    let args = serde_json::from_str(&args).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let result = py.detach(|| tools::run(name, &args, seen.map(|frame| &frame.0)));
    json.call_method1("loads", (result.to_string(),))
}

#[pyfunction]
fn handles_tool(name: &str) -> bool {
    tools::handles(name)
}

/// Ends a running wait or click_all; with named_click, also a click_named that is still looking for its target.
#[pyfunction]
#[pyo3(signature = (named_click = false))]
fn cancel_tool(named_click: bool) {
    tools::cancel(named_click);
}

#[pymodule]
mod _native {
    #[pymodule_export]
    use super::{
        await_decision, await_screen, backdrop_luma, cancel_decision, cancel_tool, capture_frame, click, close_window,
        find_elements, handles_tool, launch_app, list_windows, now_ms, overlay_clear, overlay_clear_marks, overlay_mark,
        overlay_status, overlay_text, paste_text, poll_event, press_keys, reset_gate, run_tool, set_agent_control, start,
        stop, wait_for_new_window, window_in_front, Blocked, Frame,
    };
}
