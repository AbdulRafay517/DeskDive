//! Runs the tools a model calls.

mod args;
mod coords;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::thread::sleep;
use std::time::Duration;

use serde_json::{json, Value};

use crate::capture::Frame;
use crate::desktop::{self, Window};
use crate::input::{self, Fail};
use args::Tool;
use coords::{frame_to_screen, FrameGeom};

const CLICK_GAP: Duration = Duration::from_millis(80); // between the clicks of click_all, so that the app takes each one in

const HANDLED: [&str; 10] = [
    "list_windows", "focus_window", "close_window", "hover", "click", "click_all", "scroll", "press_keys", "type_text", "look",
];

#[derive(Debug)]
enum ToolError {
    Unknown,
    NoFrame,
    PointsNotInPairs,
    BadArguments(String),
    Blocked(&'static str),
    Failed(String),
}

impl From<Fail> for ToolError {
    fn from(fail: Fail) -> Self {
        match fail {
            Fail::Blocked(reason) => Self::Blocked(reason),
            Fail::Os(message) => Self::Failed(message),
        }
    }
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl ToolError {
    fn into_result(self) -> Value {
        match self {
            Self::Unknown => json!({"error": "unknown_tool"}),
            Self::NoFrame => json!({"error": "no_frame"}),
            Self::PointsNotInPairs => json!({"error": "points_not_in_pairs"}),
            Self::BadArguments(detail) => json!({"error": "bad_arguments", "detail": detail}),
            Self::Blocked(reason) => json!({"error": "blocked", "reason": reason}),
            Self::Failed(detail) => json!({"error": "failed", "detail": detail}),
        }
    }
}

/// What the tools do to the desktop. Tests put a recording fake in its place.
trait Native: Send + Sync {
    fn click(&self, x: i32, y: i32, button: &str, double: bool) -> Result<(), Fail>;
    fn hover(&self, x: i32, y: i32) -> Result<(), Fail>;
    fn scroll(&self, x: i32, y: i32, notches: i32) -> Result<(), Fail>;
    fn press_keys(&self, combo: &str) -> Result<(), Fail>;
    fn paste_text(&self, text: &str, replace: bool) -> Result<(), Fail>;
    fn list_windows(&self) -> Result<Vec<Window>, String>;
    fn focus_window(&self, id: isize) -> Result<bool, Fail>;
    fn close_window(&self, id: isize) -> Result<bool, Fail>;
}

struct Desktop;

impl Native for Desktop {
    fn click(&self, x: i32, y: i32, button: &str, double: bool) -> Result<(), Fail> {
        input::click(x, y, button, double)
    }
    fn hover(&self, x: i32, y: i32) -> Result<(), Fail> {
        input::hover(x, y)
    }
    fn scroll(&self, x: i32, y: i32, notches: i32) -> Result<(), Fail> {
        input::scroll(x, y, notches)
    }
    fn press_keys(&self, combo: &str) -> Result<(), Fail> {
        input::press_keys(combo)
    }
    fn paste_text(&self, text: &str, replace: bool) -> Result<(), Fail> {
        input::paste_text(text, replace)
    }
    fn list_windows(&self) -> Result<Vec<Window>, String> {
        desktop::list_windows()
    }
    fn focus_window(&self, id: isize) -> Result<bool, Fail> {
        input::focus_window(id)
    }
    fn close_window(&self, id: isize) -> Result<bool, Fail> {
        input::close_window(id)
    }
}

struct Executor<N> {
    native: N,
    // Ends a running click_all at once: the model sent another action, or the user or the server cancelled this one.
    superseded: AtomicBool,
}

static EXECUTOR: LazyLock<Executor<Desktop>> = LazyLock::new(|| Executor::new(Desktop));

/// Runs one tool. Coordinates refer to `seen`, the frame the model saw.
pub fn run(name: &str, args: &Value, seen: Option<&Frame>) -> Value {
    EXECUTOR.run(name, args, seen)
}

/// Whether `run` knows this tool.
pub fn handles(name: &str) -> bool {
    HANDLED.contains(&name)
}

/// Ends a running click_all.
pub fn cancel(_named_click: bool) {
    EXECUTOR.superseded.store(true, Ordering::Release);
}

impl<N: Native> Executor<N> {
    fn new(native: N) -> Self {
        Self { native, superseded: AtomicBool::new(false) }
    }

    fn run(&self, name: &str, args: &Value, seen: Option<&Frame>) -> Value {
        args::parse(name, args).and_then(|tool| self.execute(tool, seen)).unwrap_or_else(ToolError::into_result)
    }

    fn execute(&self, tool: Tool, seen: Option<&Frame>) -> Result<Value, ToolError> {
        let geom = || seen.map(FrameGeom::from).ok_or(ToolError::NoFrame);
        let on_screen = |(x, y): (f64, f64)| Ok::<_, ToolError>(frame_to_screen(x, y, &geom()?));
        match tool {
            Tool::ListWindows => return self.list_windows(),
            Tool::FocusWindow { id } => return self.focus_window(id),
            Tool::CloseWindow { id } => return self.close_window(id),
            Tool::ClickAll { points } => return self.click_all(&points, &geom()?),
            Tool::Hover { at } => {
                let (x, y) = on_screen(at)?;
                self.native.hover(x, y)?;
            }
            Tool::Click { at, button, double } => {
                let (x, y) = on_screen(at)?;
                self.native.click(x, y, &button, double)?;
            }
            Tool::Scroll { at, notches } => {
                let (x, y) = on_screen(at)?;
                self.native.scroll(x, y, notches)?;
            }
            Tool::PressKeys { combo } => self.native.press_keys(&combo)?,
            Tool::TypeText { text, replace } => self.native.paste_text(&text, replace)?,
            Tool::Look => {} // the screenshot is attached to every tool result
            _ => return Err(ToolError::Unknown),
        }
        Ok(json!({"ok": true}))
    }

    fn list_windows(&self) -> Result<Value, ToolError> {
        let windows: Vec<Value> = self.native.list_windows()?.into_iter()
            .map(|(id, app, title, minimized, in_front)| {
                json!({"id": id, "app": app, "title": title, "minimized": minimized, "in_front": in_front})
            })
            .collect();
        Ok(json!({"ok": true, "windows": windows}))
    }

    fn window_title(&self, id: isize) -> Result<Option<String>, ToolError> {
        Ok(self.native.list_windows()?.into_iter().find(|(found, ..)| *found == id).map(|(_, _, title, ..)| title))
    }

    fn focus_window(&self, id: isize) -> Result<Value, ToolError> {
        let Some(title) = self.window_title(id)? else { return Ok(json!({"error": "window_not_found"})) };
        if !self.native.focus_window(id)? {
            return Ok(json!({"error": "not_in_front", "title": title}));
        }
        Ok(json!({"ok": true, "window_in_front": title}))
    }

    fn close_window(&self, id: isize) -> Result<Value, ToolError> {
        let Some(title) = self.window_title(id)? else { return Ok(json!({"error": "window_not_found"})) };
        let outcome = if self.native.close_window(id)? { "closed" } else { "still_open" };
        Ok(json!({"ok": true, outcome: title}))
    }

    fn click_all(&self, points: &[(f64, f64)], geom: &FrameGeom) -> Result<Value, ToolError> {
        self.superseded.store(false, Ordering::Release);
        for (i, &(x, y)) in points.iter().enumerate() {
            if i > 0 {
                sleep(CLICK_GAP);
                if self.superseded.load(Ordering::Acquire) {
                    return Ok(json!({"error": "interrupted", "clicked": i}));
                }
            }
            let (x, y) = frame_to_screen(x, y, geom);
            self.native.click(x, y, "left", false)?;
        }
        Ok(json!({"ok": true, "clicked": points.len()}))
    }
}

#[cfg(test)]
mod tests;
