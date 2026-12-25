//! Runs the tools a model calls.

pub mod apps;
mod args;
mod coords;
pub mod shell;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::capture::{self, Frame, CHANGED_CELLS};
use crate::desktop::{self, Window};
use crate::hooks::{control_check, wait_decision};
use crate::input::{self, Fail};
use crate::overlay;
use crate::uia::{self, Hit};
use apps::{match_app, AppMatch, Helpers, StartApp};
use args::Tool;
use shell::ShellError;
use coords::{frame_to_screen, screen_to_frame, FrameGeom};

const CLICK_GAP: Duration = Duration::from_millis(80); // between the clicks of click_all, so that the app takes each one in

const CONFIRM_MS: u64 = 15_000;
const POINT_MS: u64 = 2000;
const SHAPES: [&str; 12] = [
    "arrow", "box", "bracket", "circle", "cross", "freehand", "highlight", "pointer", "spotlight", "steps", "tick", "underline",
];
const FIND_HITS: usize = 10;
const NAMED_CLICK_HITS: usize = 100;
const NEW_WINDOW: Duration = Duration::from_secs(5); // how long an app gets to open its window
const WAIT_MAX: f64 = 4.0;
const WAIT_LIMITS: (f64, f64) = (0.5, 10.0);
const WAIT_POLL: Duration = Duration::from_millis(250);
pub const STILL_MS: u32 = 200; // the screen must hold still this long after it reacts: a dialog opens or closes after the first flicker
const RAYCAST_OPEN_MS: u32 = 350; // longest wait for Raycast's window, which must be there before it takes typing
const RAYCAST_RESULTS_MS: u32 = 750; // and for the results of what was typed
const RAYCAST_STILL_MS: u32 = 500; // they arrive in parts, and Enter runs whatever is on top

const HANDLED: [&str; 20] = [
    "launch_app", "list_windows", "focus_window", "close_window", "hover", "click", "click_all", "click_named", "scroll", "press_keys",
    "type_text", "find_element", "wait", "look", "raycast", "run_powershell",
    "show_text", "point_at", "annotate", "request_confirmation",
];

#[derive(Debug)]
enum ToolError {
    Unknown,
    NoFrame,
    PointsNotInPairs,
    BadArguments(String),
    Blocked(&'static str),
    Unavailable(&'static str),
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

impl From<ShellError> for ToolError {
    fn from(error: ShellError) -> Self {
        match error {
            ShellError::Blocked(reason) => Self::Blocked(reason),
            ShellError::Broken(message) => Self::Failed(message),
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
            Self::Unavailable(detail) => json!({"error": "unavailable", "detail": detail}),
            Self::Failed(detail) => json!({"error": "failed", "detail": detail}),
        }
    }
}

/// A mark to draw over the screen, in screen pixels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mark {
    pub shape: String,
    pub points: Vec<(i32, i32)>,
    pub ms: u64,
    pub color: Option<String>,
    pub label: Option<String>,
    pub anchor: Option<String>,
}

/// Shows words and marks on top of the desktop.
pub trait Presenter: Send + Sync {
    fn text(&self, text: &str, ms: u64, kind: &str) -> Result<(), String>;
    fn mark(&self, mark: &Mark) -> Result<(), String>;
    fn clear_marks(&self) -> Result<(), String>;
    fn clear(&self) -> Result<(), String>;
}

struct NativeOverlay;

impl Presenter for NativeOverlay {
    fn text(&self, text: &str, ms: u64, kind: &str) -> Result<(), String> {
        overlay::show_text(text, ms, None, None, None, Some(kind), None);
        Ok(())
    }
    fn mark(&self, mark: &Mark) -> Result<(), String> {
        let Mark { shape, points, ms, color, label, anchor } = mark;
        overlay::mark(shape, points.clone(), *ms, color.as_deref(), label.as_deref(), anchor.as_deref())
    }
    fn clear_marks(&self) -> Result<(), String> {
        overlay::clear_marks();
        Ok(())
    }
    fn clear(&self) -> Result<(), String> {
        overlay::clear();
        Ok(())
    }
}

static PRESENTER: LazyLock<Mutex<Arc<dyn Presenter>>> = LazyLock::new(|| Mutex::new(Arc::new(NativeOverlay)));

/// Sends the drawings of the tools somewhere else than the native overlay. None goes back to it.
pub fn set_presenter(presenter: Option<Arc<dyn Presenter>>) {
    *lock(&PRESENTER) = presenter.unwrap_or_else(|| Arc::new(NativeOverlay));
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
    fn find_elements(&self, name: &str, limit: usize) -> Result<Vec<Hit>, String>;
    fn capture_frame(&self) -> Result<Frame, String>;
    // The newest frame once the screen has reacted to what was sent at sent_ms and held still, or at the time limit.
    fn await_screen(&self, sent_ms: f64, before: &Frame, still_ms: u32, timeout_ms: u32) -> Result<Frame, String>;
    fn now_ms(&self) -> f64;
    fn run_powershell(&self, command: &str) -> Result<Value, ShellError>;
    // Returns the window that was in front just before.
    fn launch_app(&self, app_id: &str) -> Result<isize, Fail>;
    fn wait_for_new_window(&self, before: isize) -> Option<String>;
    fn presenter(&self) -> Arc<dyn Presenter>;
    // The user's answer to a question on screen; no answer in time is a no.
    fn await_decision(&self, timeout_ms: u64) -> Result<bool, Fail>;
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
    fn find_elements(&self, name: &str, limit: usize) -> Result<Vec<Hit>, String> {
        uia::find_elements(name, limit)
    }
    fn capture_frame(&self) -> Result<Frame, String> {
        capture::capture_frame()
    }
    fn await_screen(&self, sent_ms: f64, before: &Frame, still_ms: u32, timeout_ms: u32) -> Result<Frame, String> {
        capture::await_screen(sent_ms, before, still_ms, timeout_ms, 0).map(|(frame, _)| frame)
    }
    fn now_ms(&self) -> f64 {
        capture::now_ms()
    }
    fn run_powershell(&self, command: &str) -> Result<Value, ShellError> {
        shell::SHELL.run(command)
    }
    fn launch_app(&self, app_id: &str) -> Result<isize, Fail> {
        desktop::launch_app(app_id)
    }
    fn wait_for_new_window(&self, before: isize) -> Option<String> {
        desktop::wait_for_new_window(before, NEW_WINDOW)
    }
    fn presenter(&self) -> Arc<dyn Presenter> {
        lock(&PRESENTER).clone()
    }
    fn await_decision(&self, timeout_ms: u64) -> Result<bool, Fail> {
        let approved = wait_decision(timeout_ms);
        control_check().map_err(Fail::Blocked)?; // taking control back also ends the question
        Ok(approved)
    }
}

struct Config {
    powershell: bool, // off when DeskSurf itself runs elevated
    raycast_hotkey: Option<String>, // set only when Raycast is installed
}

impl Default for Config {
    fn default() -> Self {
        Self { powershell: true, raycast_hotkey: None }
    }
}

/// One call of a tool. It is taken before the call goes to its own thread, so that no cancel after that is missed.
#[derive(Clone, Default)]
pub struct Ticket {
    superseded: u64,
    named_click_cancelled: u64,
    abandoned: Arc<AtomicBool>,
}

impl Ticket {
    /// Nobody waits for the call any more: what it has not done yet must not happen.
    pub fn abandon(&self) {
        self.abandoned.store(true, Ordering::Release);
    }

    pub fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }
}

struct Executor<N> {
    native: N,
    // How often wait and click_all, and how often click_named, have been cancelled: see Ticket.
    superseded: AtomicU64,
    named_click_cancelled: AtomicU64,
    // The screen before a run of wait calls, so that a change in the gap between two waits still counts.
    wait_baseline: Mutex<Option<Frame>>,
    config: Mutex<Config>,
    apps: Mutex<Vec<StartApp>>,
}

// Nothing that holds these locks can leave its data half-written.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

static EXECUTOR: LazyLock<Executor<Desktop>> = LazyLock::new(|| Executor::new(Desktop));

/// Announces the next call of a tool.
pub fn begin(name: &str) -> Ticket {
    EXECUTOR.begin(name)
}

/// Runs one tool. Coordinates refer to `seen`, the frame the model saw.
pub fn run(name: &str, args: &Value, seen: Option<&Frame>, ticket: &Ticket) -> Value {
    EXECUTOR.run(name, args, seen, ticket)
}

/// Whether `run` knows this tool.
pub fn handles(name: &str) -> bool {
    HANDLED.contains(&name)
}

/// Ends a running wait or click_all; with named_click, also a click_named that is still looking for its target.
pub fn cancel(named_click: bool) {
    EXECUTOR.cancel(named_click);
}

/// Says which optional tools this machine has.
pub fn configure(powershell: bool, raycast_hotkey: Option<&str>) {
    *lock(&EXECUTOR.config) = Config { powershell, raycast_hotkey: raycast_hotkey.map(Into::into) };
}

/// Reads the apps in the Start menu, for launch_app to find. Returns their names.
pub fn load_start_apps() -> Result<Vec<String>, String> {
    let apps = apps::load()?;
    let names = apps.iter().map(|app| app.name.clone()).collect();
    *lock(&EXECUTOR.apps) = apps;
    Ok(names)
}

/// The optional helpers on this machine. Looks at the apps that were loaded.
pub fn helpers() -> Helpers {
    apps::helpers(&lock(&EXECUTOR.apps))
}

impl<N: Native> Executor<N> {
    fn new(native: N) -> Self {
        Self {
            native,
            superseded: AtomicU64::new(0),
            named_click_cancelled: AtomicU64::new(0),
            wait_baseline: Mutex::default(),
            config: Mutex::default(),
            apps: Mutex::default(),
        }
    }

    fn cancel(&self, named_click: bool) {
        self.superseded.fetch_add(1, Ordering::AcqRel);
        if named_click {
            self.named_click_cancelled.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn begin(&self, name: &str) -> Ticket {
        if name != "wait" {
            *lock(&self.wait_baseline) = None;
        }
        Ticket {
            superseded: self.superseded.load(Ordering::Acquire),
            named_click_cancelled: self.named_click_cancelled.load(Ordering::Acquire),
            abandoned: Arc::default(),
        }
    }

    fn is_superseded(&self, ticket: &Ticket) -> bool {
        ticket.is_abandoned() || self.superseded.load(Ordering::Acquire) != ticket.superseded
    }

    fn run(&self, name: &str, args: &Value, seen: Option<&Frame>, ticket: &Ticket) -> Value {
        args::parse(name, args).and_then(|tool| self.execute(tool, seen, ticket)).unwrap_or_else(ToolError::into_result)
    }

    fn execute(&self, tool: Tool, seen: Option<&Frame>, ticket: &Ticket) -> Result<Value, ToolError> {
        if tool.is_action() {
            self.native.presenter().clear_marks()?; // they described the screen as it was before the action
        }
        let geom = || seen.map(FrameGeom::from).ok_or(ToolError::NoFrame);
        let on_screen = |(x, y): (f64, f64)| Ok::<_, ToolError>(frame_to_screen(x, y, &geom()?));
        match tool {
            Tool::LaunchApp { name } => return self.launch_app(&name),
            Tool::ListWindows => return self.list_windows(),
            Tool::FocusWindow { id } => return self.focus_window(id),
            Tool::CloseWindow { id } => return self.close_window(id),
            Tool::ClickAll { points } => return self.click_all(&points, &geom()?, ticket),
            Tool::ClickNamed { name, role, double } => return self.click_named(&name, &role, double, &geom()?, ticket),
            Tool::FindElement { name } => return self.find_element(&name, &geom()?),
            Tool::Wait { seconds } => return self.wait(wait_limit(seconds), seen, ticket),
            Tool::RunPowershell { command } => return self.run_powershell(&command),
            Tool::Raycast { query, run } => self.raycast(&query, run, ticket)?,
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
            Tool::ShowText { text, seconds, at, position, color } => {
                let points = at.zip(seen).map(|((x, y), frame)| frame_to_screen(x, y, &frame.into()));
                self.native.presenter().mark(&Mark {
                    shape: "text".into(),
                    points: points.into_iter().collect(),
                    ms: millis(seconds),
                    color,
                    label: Some(text),
                    anchor: position,
                })?;
            }
            Tool::PointAt { at } => {
                let points = vec![on_screen(at)?];
                self.native.presenter().mark(&Mark { shape: "circle".into(), points, ms: POINT_MS, ..Mark::default() })?;
            }
            Tool::Annotate { shape, points, label, color, seconds } => {
                let geom = geom()?;
                if !SHAPES.contains(&shape.as_str()) {
                    return Ok(json!({"error": "unknown_shape", "shapes": SHAPES}));
                }
                let points = points.into_iter().map(|(x, y)| frame_to_screen(x, y, &geom)).collect();
                self.native.presenter().mark(&Mark { shape, points, ms: millis(seconds), color, label, anchor: None })?;
            }
            Tool::RequestConfirmation { action } => {
                let presenter = self.native.presenter();
                presenter.text(&format!("Allow: {action}?  Enter = yes, Esc = no"), CONFIRM_MS, "confirm")?;
                let approved = self.native.await_decision(CONFIRM_MS)?;
                presenter.clear()?;
                return Ok(json!({"approved": approved}));
            }
        }
        Ok(json!({"ok": true}))
    }

    fn launch_app(&self, query: &str) -> Result<Value, ToolError> {
        let app = {
            let apps = lock(&self.apps);
            match match_app(query, &apps) {
                AppMatch::One(app) => app.clone(),
                AppMatch::Candidates(names) if names.is_empty() => return Ok(json!({"error": "not_found"})),
                AppMatch::Candidates(names) => return Ok(json!({"error": "ambiguous", "candidates": names})),
            }
        };
        let before = self.native.launch_app(&app.app_id)?;
        let window = self.native.wait_for_new_window(before);
        let mut result = json!({"ok": true, "launched": app.name, "window_in_front": window});
        if window.is_none() {
            result["next"] = "No new window is in front yet.".into();
        }
        Ok(result)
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

    fn click_all(&self, points: &[(f64, f64)], geom: &FrameGeom, ticket: &Ticket) -> Result<Value, ToolError> {
        for (i, &(x, y)) in points.iter().enumerate() {
            if i > 0 {
                sleep(CLICK_GAP);
                if self.is_superseded(ticket) {
                    return Ok(json!({"error": "interrupted", "clicked": i}));
                }
            }
            let (x, y) = frame_to_screen(x, y, geom);
            self.native.click(x, y, "left", false)?;
        }
        Ok(json!({"ok": true, "clicked": points.len()}))
    }

    fn click_named(
        &self,
        name: &str,
        role: &str,
        double: bool,
        geom: &FrameGeom,
        ticket: &Ticket,
    ) -> Result<Value, ToolError> {
        if name.is_empty() {
            return Ok(json!({"error": "element_not_found"}));
        }
        let found = self.native.find_elements(name, NAMED_CLICK_HITS)?;
        if ticket.is_abandoned() || self.named_click_cancelled.load(Ordering::Acquire) != ticket.named_click_cancelled {
            return Err(ToolError::Blocked("cancelled"));
        }
        let (x, y) = match pick_target(&found, name, role, geom) {
            Ok(point) => point,
            Err(error) => return Ok(json!({"error": error})),
        };
        self.native.click(x, y, "left", double)?;
        Ok(json!({"ok": true, "clicked": name}))
    }

    fn find_element(&self, name: &str, geom: &FrameGeom) -> Result<Value, ToolError> {
        let elements: Vec<Value> = self.native.find_elements(name, FIND_HITS)?.into_iter()
            .filter(|&(_, _, x, y)| geom.contains(x, y))
            .map(|(name, role, x, y)| {
                let (x, y) = screen_to_frame(x, y, geom);
                json!({"name": name, "role": role, "x": x, "y": y})
            })
            .collect();
        Ok(json!({"ok": true, "elements": elements}))
    }

    fn wait(&self, limit: Duration, seen: Option<&Frame>, ticket: &Ticket) -> Result<Value, ToolError> {
        let deadline = Instant::now() + limit;
        let start = {
            let mut baseline = lock(&self.wait_baseline);
            // A frame of another screen size cannot be compared.
            if baseline.as_ref().zip(seen).is_some_and(|(old, now)| old.geometry != now.geometry) {
                *baseline = None;
            }
            baseline.get_or_insert(seen.ok_or(ToolError::NoFrame)?.clone()).clone()
        };
        loop {
            if self.is_superseded(ticket) {
                return Ok(json!({"screen_changed": false, "interrupted": "replaced by a newer action"}));
            }
            // A capture that fails is no change: the wait goes on until its limit.
            let current = self.native.capture_frame().ok();
            if current.is_some_and(|now| now.seq != start.seq && now.changed_cells(&start) > CHANGED_CELLS) {
                *lock(&self.wait_baseline) = None;
                return Ok(json!({"screen_changed": true}));
            }
            if Instant::now() >= deadline {
                return Ok(json!({"screen_changed": false, "next": "Nothing changed yet. Call wait again to keep waiting."}));
            }
            sleep(WAIT_POLL);
        }
    }

    fn run_powershell(&self, command: &str) -> Result<Value, ToolError> {
        if !lock(&self.config).powershell {
            return Err(ToolError::Unavailable("PowerShell is off because DeskSurf is running as administrator"));
        }
        Ok(self.native.run_powershell(command)?)
    }

    fn raycast(&self, query: &str, run: bool, ticket: &Ticket) -> Result<(), ToolError> {
        let wanted = || if ticket.is_abandoned() { Err(ToolError::Blocked("cancelled")) } else { Ok(()) };
        let hotkey = lock(&self.config).raycast_hotkey.clone();
        let hotkey = hotkey.ok_or(ToolError::Unavailable("Raycast is not installed"))?;
        let before = self.native.capture_frame()?;
        let sent_ms = self.native.now_ms();
        self.native.press_keys(&hotkey)?;
        let opened = self.native.await_screen(sent_ms, &before, STILL_MS, RAYCAST_OPEN_MS)?;
        wanted()?;
        let sent_ms = self.native.now_ms();
        self.native.paste_text(query, true)?;
        if run {
            self.native.await_screen(sent_ms, &opened, RAYCAST_STILL_MS, RAYCAST_RESULTS_MS)?;
            wanted()?;
            self.native.press_keys("enter")?;
        }
        Ok(())
    }
}

fn millis(seconds: f64) -> u64 {
    (seconds * 1000.0) as u64
}

fn wait_limit(seconds: Option<f64>) -> Duration {
    Duration::from_secs_f64(seconds.map_or(WAIT_MAX, |s| s.clamp(WAIT_LIMITS.0, WAIT_LIMITS.1)))
}

// The one point on screen that carries exactly this label, whatever its case.
fn pick_target(found: &[Hit], name: &str, role: &str, geom: &FrameGeom) -> Result<(i32, i32), &'static str> {
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    let mut targets = found.iter()
        .filter(|(label, kind, x, y)| {
            same(label.trim(), name) && (role.is_empty() || same(kind, role)) && geom.contains(*x, *y)
        })
        .map(|&(_, _, x, y)| (x, y));
    let first = targets.next().ok_or("element_not_found")?;
    if targets.any(|other| other != first) { Err("element_ambiguous") } else { Ok(first) }
}

#[cfg(test)]
mod tests;
