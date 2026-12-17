use std::collections::VecDeque;
use std::time::{Duration, Instant};

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

const MAX_DEPTH: u32 = 12;
const BUDGET: Duration = Duration::from_millis(1500);

type Hit = (String, String, i32, i32);

fn automation() -> Result<UIAutomation, String> {
    // new() inits COM (MTA) on this thread; fall back if the thread is already STA.
    UIAutomation::new()
        .or_else(|_| UIAutomation::new_direct())
        .map_err(|e| format!("UI Automation init failed: {e}"))
}

fn foreground_window(ua: &UIAutomation, walker: &UITreeWalker) -> Result<UIElement, String> {
    let root = ua
        .get_root_element()
        .map_err(|e| format!("desktop root unavailable: {e}"))?;
    let mut cur = ua
        .get_focused_element()
        .map_err(|e| format!("no focused element: {e}"))?;
    // Climb to the direct child of the desktop; bounded in case the tree is cyclic.
    for _ in 0..64 {
        let Ok(parent) = walker.get_parent(&cur) else {
            break;
        };
        if ua.compare_elements(&parent, &root).unwrap_or(true) {
            break;
        }
        cur = parent;
    }
    Ok(cur)
}

fn hit(el: &UIElement, needle: &str) -> Option<Hit> {
    let name = el.get_name().ok()?;
    if !name.to_lowercase().contains(needle) || el.is_offscreen().unwrap_or(true) {
        return None;
    }
    let r = el.get_bounding_rectangle().ok()?;
    if r.get_right() <= r.get_left() || r.get_bottom() <= r.get_top() {
        return None;
    }
    let kind = el
        .get_control_type()
        .map_or_else(|_| "Unknown".into(), |t| format!("{t:?}"));
    Some((
        name,
        kind,
        (r.get_left() + r.get_right()) / 2,
        (r.get_top() + r.get_bottom()) / 2,
    ))
}

fn search(name: &str, limit: usize) -> Result<Vec<Hit>, String> {
    let ua = automation()?;
    let walker = ua
        .get_control_view_walker()
        .map_err(|e| format!("tree walker unavailable: {e}"))?;
    let window = foreground_window(&ua, &walker)?;
    let needle = name.to_lowercase();
    let deadline = Instant::now() + BUDGET;
    let mut hits = Vec::new();
    let mut queue = VecDeque::from([(window, 1u32)]);
    while let Some((el, depth)) = queue.pop_front() {
        if hits.len() >= limit || Instant::now() >= deadline {
            break;
        }
        hits.extend(hit(&el, &needle));
        if depth >= MAX_DEPTH {
            continue;
        }
        let mut next = walker.get_first_child(&el);
        while let Ok(child) = next {
            next = walker.get_next_sibling(&child);
            queue.push_back((child, depth + 1));
        }
    }
    hits.truncate(limit);
    Ok(hits)
}

#[pyfunction]
#[pyo3(signature = (name, limit = 10))]
pub fn find_elements(py: Python<'_>, name: String, limit: usize) -> PyResult<Vec<Hit>> {
    py.detach(|| search(&name, limit))
        .map_err(PyRuntimeError::new_err)
}
