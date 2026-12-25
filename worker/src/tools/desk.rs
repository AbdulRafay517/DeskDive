//! The desktop as the core sees it: one trait, so that tests can put a fake in its place.

use serde_json::Value;

use crate::desktop::capture::{self, Frame};
use crate::desktop::{hooks, overlay};
use crate::tools::{self, apps::Helpers, Mark, Ticket};

pub trait Desk: Send + Sync {
    fn start(&self) -> Result<(), String>;
    fn stop(&self) -> Result<(), String>;
    fn set_agent_control(&self, enabled: bool);
    /// "cancel" or "user_took_over", oldest first.
    fn poll_event(&self) -> Option<&'static str>;
    fn cancel_decision(&self);

    fn capture_frame(&self) -> Result<Frame, String>;
    /// The screen once it has reacted to what was sent at sent_ms and held still, and whether it changed.
    fn await_screen(
        &self,
        sent_ms: f64,
        before: &Frame,
        still_ms: u32,
        timeout_ms: u32,
        patience_ms: u32,
    ) -> Result<(Frame, bool), String>;
    fn now_ms(&self) -> f64;
    fn backdrop_luma(&self) -> Option<Vec<u8>>;

    /// Announces the next call of a tool, before it goes to its own thread.
    fn begin_tool(&self, name: &str) -> Ticket;
    fn run_tool(&self, name: &str, args: &Value, seen: Option<&Frame>, ticket: &Ticket) -> Value;
    fn cancel_tool(&self, named_click: bool);
    fn configure_tools(&self, powershell: bool, raycast_hotkey: Option<&str>);
    fn load_start_apps(&self) -> Result<Vec<String>, String>;
    fn helpers(&self) -> Helpers;
    fn has_powershell(&self) -> bool;
    fn is_elevated(&self) -> bool;
    fn warm_shell(&self);
    fn stop_shell(&self);
    fn close_shell(&self);

    fn overlay_status(&self, name: Option<&str>, detail: Option<&str>);
    fn overlay_text(&self, text: &str, ms: u64, kind: &str);
    fn overlay_mark(&self, mark: &Mark) -> Result<(), String>;
    fn overlay_clear_marks(&self);
    fn overlay_clear(&self);
}

// The grid the Windows app picks its ink colours from.
const LUMA_GRID: (u32, u32) = (16, 9);

/// The desktop itself.
pub struct RealDesk;

impl Desk for RealDesk {
    fn start(&self) -> Result<(), String> {
        crate::desktop::start()
    }
    fn stop(&self) -> Result<(), String> {
        crate::desktop::stop()
    }
    fn set_agent_control(&self, enabled: bool) {
        hooks::set_agent_control(enabled);
    }
    fn poll_event(&self) -> Option<&'static str> {
        hooks::poll_event()
    }
    fn cancel_decision(&self) {
        hooks::abort_decision();
    }

    fn capture_frame(&self) -> Result<Frame, String> {
        capture::capture_frame()
    }
    fn await_screen(
        &self,
        sent_ms: f64,
        before: &Frame,
        still_ms: u32,
        timeout_ms: u32,
        patience_ms: u32,
    ) -> Result<(Frame, bool), String> {
        capture::await_screen(sent_ms, before, still_ms, timeout_ms, patience_ms)
    }
    fn now_ms(&self) -> f64 {
        capture::now_ms()
    }
    fn backdrop_luma(&self) -> Option<Vec<u8>> {
        capture::backdrop_luma(LUMA_GRID.0, LUMA_GRID.1)
    }

    fn begin_tool(&self, name: &str) -> Ticket {
        tools::begin(name)
    }
    fn run_tool(&self, name: &str, args: &Value, seen: Option<&Frame>, ticket: &Ticket) -> Value {
        tools::run(name, args, seen, ticket)
    }
    fn cancel_tool(&self, named_click: bool) {
        tools::cancel(named_click);
    }
    fn configure_tools(&self, powershell: bool, raycast_hotkey: Option<&str>) {
        tools::configure(powershell, raycast_hotkey);
    }
    fn load_start_apps(&self) -> Result<Vec<String>, String> {
        tools::load_start_apps()
    }
    fn helpers(&self) -> Helpers {
        tools::helpers()
    }
    fn has_powershell(&self) -> bool {
        tools::apps::which("powershell").is_some()
    }
    fn is_elevated(&self) -> bool {
        tools::shell::is_elevated()
    }
    fn warm_shell(&self) {
        tools::shell::warm();
    }
    fn stop_shell(&self) {
        tools::shell::stop();
    }
    fn close_shell(&self) {
        tools::shell::close();
    }

    fn overlay_status(&self, name: Option<&str>, detail: Option<&str>) {
        overlay::set_status(name, detail);
    }
    fn overlay_text(&self, text: &str, ms: u64, kind: &str) {
        overlay::show_text(text, ms, None, None, None, Some(kind), None);
    }
    fn overlay_mark(&self, mark: &Mark) -> Result<(), String> {
        let Mark { shape, points, ms, color, label, anchor } = mark;
        overlay::mark(shape, points.clone(), *ms, color.as_deref(), label.as_deref(), anchor.as_deref())
    }
    fn overlay_clear_marks(&self) {
        overlay::clear_marks();
    }
    fn overlay_clear(&self) {
        overlay::clear();
    }
}

/// A desktop that records what is done to it.
#[cfg(test)]
pub mod fake {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::support::lock;

    type Handler<T> = Mutex<Option<Box<dyn FnMut() -> T + Send>>>;
    type ToolHandler = Mutex<Option<Box<dyn Fn(&str, &Value) -> Value + Send>>>;

    pub struct FakeDesk {
        calls: Mutex<Vec<String>>,
        pub tools_run: Mutex<Vec<(String, Value)>>,
        pub awaited: Mutex<Vec<(u64, u32, u32, u32)>>, // baseline seq, still_ms, timeout_ms, patience_ms
        pub captions: Mutex<Vec<(String, u64, String)>>,
        pub statuses: Mutex<Vec<(Option<String>, Option<String>)>>,
        pub agent_control: AtomicBool,
        pub jpeg: Mutex<Vec<u8>>,
        pub cells: AtomicU64, // how far every captured frame differs from any other
        pub changed: AtomicBool, // what await_screen reports
        pub capture_fails: AtomicBool,
        pub elevated: AtomicBool,
        pub powershell: AtomicBool,
        pub helpers: Mutex<Helpers>,
        pub luma: Mutex<Option<Vec<u8>>>,
        pub events: Mutex<Vec<&'static str>>,
        pub on_capture: Handler<()>,
        pub on_tool: ToolHandler,
        wait_cancelled: AtomicBool,
        pub cancelled_tools: Mutex<Vec<bool>>,
        pub begun: Mutex<Vec<(String, Ticket)>>,
        seq: AtomicU64,
    }

    impl Default for FakeDesk {
        fn default() -> Self {
            Self {
                calls: Mutex::default(),
                tools_run: Mutex::default(),
                awaited: Mutex::default(),
                captions: Mutex::default(),
                statuses: Mutex::default(),
                agent_control: AtomicBool::new(true),
                jpeg: Mutex::new(b"after".to_vec()),
                cells: AtomicU64::new(0),
                changed: AtomicBool::new(true),
                capture_fails: AtomicBool::new(false),
                elevated: AtomicBool::new(false),
                powershell: AtomicBool::new(true),
                helpers: Mutex::new(Helpers { raycast: false, everything_cli: None, everything_app: false }),
                luma: Mutex::default(),
                events: Mutex::default(),
                on_capture: Mutex::default(),
                on_tool: Mutex::default(),
                wait_cancelled: AtomicBool::new(false),
                cancelled_tools: Mutex::default(),
                begun: Mutex::default(),
                seq: AtomicU64::new(0),
            }
        }
    }

    impl FakeDesk {
        fn log(&self, call: impl Into<String>) {
            lock(&self.calls).push(call.into());
        }

        pub fn calls(&self) -> Vec<String> {
            lock(&self.calls).clone()
        }

        pub fn tool_names(&self) -> Vec<String> {
            lock(&self.tools_run).iter().map(|(name, _)| name.clone()).collect()
        }

        pub fn shown(&self) -> Vec<String> {
            lock(&self.captions).iter().map(|(text, ..)| text.clone()).collect()
        }

        pub fn set_jpeg(&self, jpeg: &[u8]) {
            *lock(&self.jpeg) = jpeg.to_vec();
        }

        // A frame that differs by `cells` cells from every other: each lights them at its own brightness.
        fn frame(&self, cells: u64) -> Frame {
            let seq = self.seq.fetch_add(1, SeqCst) + 1;
            Frame::fake_lit(&lock(&self.jpeg), seq, cells as usize, 40 * (seq % 6) as u8 + 30, (1280, 720))
        }
    }

    impl Desk for FakeDesk {
        fn start(&self) -> Result<(), String> {
            self.log("start");
            Ok(())
        }
        fn stop(&self) -> Result<(), String> {
            self.log("stop");
            Ok(())
        }
        fn set_agent_control(&self, enabled: bool) {
            self.agent_control.store(enabled, SeqCst);
            self.log(format!("agent_control {enabled}"));
        }
        fn poll_event(&self) -> Option<&'static str> {
            let mut events = lock(&self.events);
            if events.is_empty() { None } else { Some(events.remove(0)) }
        }
        fn cancel_decision(&self) {
            self.log("cancel_decision");
        }

        fn capture_frame(&self) -> Result<Frame, String> {
            if self.capture_fails.load(SeqCst) {
                return Err("no frame received from capture session".into());
            }
            if let Some(hook) = lock(&self.on_capture).as_mut() {
                hook();
            }
            Ok(self.frame(self.cells.load(SeqCst)))
        }
        fn await_screen(
            &self,
            _sent_ms: f64,
            before: &Frame,
            still_ms: u32,
            timeout_ms: u32,
            patience_ms: u32,
        ) -> Result<(Frame, bool), String> {
            lock(&self.awaited).push((before.seq, still_ms, timeout_ms, patience_ms));
            let changed = self.changed.load(SeqCst);
            Ok((self.frame(if changed { 40 } else { self.cells.load(SeqCst) }), changed))
        }
        fn now_ms(&self) -> f64 {
            5.0
        }
        fn backdrop_luma(&self) -> Option<Vec<u8>> {
            lock(&self.luma).clone()
        }

        // A wait lasts until it is cancelled; every other tool succeeds at once, unless on_tool says otherwise.
        fn begin_tool(&self, name: &str) -> Ticket {
            self.wait_cancelled.store(false, SeqCst);
            let ticket = Ticket::default();
            lock(&self.begun).push((name.into(), ticket.clone()));
            ticket
        }
        fn run_tool(&self, name: &str, args: &Value, _seen: Option<&Frame>, ticket: &Ticket) -> Value {
            lock(&self.tools_run).push((name.into(), args.clone()));
            if let Some(answer) = lock(&self.on_tool).as_ref() {
                return answer(name, args);
            }
            if name != "wait" {
                return json!({"ok": true});
            }
            for _ in 0..600 {
                if ticket.is_abandoned() || self.wait_cancelled.load(SeqCst) {
                    return json!({"screen_changed": false, "interrupted": "replaced by a newer action"});
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            json!({"screen_changed": false})
        }
        fn cancel_tool(&self, named_click: bool) {
            lock(&self.cancelled_tools).push(named_click);
            self.wait_cancelled.store(true, SeqCst);
        }
        fn configure_tools(&self, powershell: bool, raycast_hotkey: Option<&str>) {
            self.log(format!("configure {powershell} {raycast_hotkey:?}"));
        }
        fn load_start_apps(&self) -> Result<Vec<String>, String> {
            Ok(vec!["Notepad".into(), "Visual Studio".into(), "Visual Studio Code".into()])
        }
        fn helpers(&self) -> Helpers {
            lock(&self.helpers).clone()
        }
        fn has_powershell(&self) -> bool {
            self.powershell.load(SeqCst)
        }
        fn is_elevated(&self) -> bool {
            self.elevated.load(SeqCst)
        }
        fn warm_shell(&self) {
            self.log("warm_shell");
        }
        fn stop_shell(&self) {
            self.log("stop_shell");
        }
        fn close_shell(&self) {
            self.log("close_shell");
        }

        fn overlay_status(&self, name: Option<&str>, detail: Option<&str>) {
            lock(&self.statuses).push((name.map(Into::into), detail.map(Into::into)));
        }
        fn overlay_text(&self, text: &str, ms: u64, kind: &str) {
            lock(&self.captions).push((text.into(), ms, kind.into()));
        }
        fn overlay_mark(&self, mark: &Mark) -> Result<(), String> {
            self.log(format!("overlay_mark {} {:?} {}", mark.shape, mark.points, mark.ms));
            Ok(())
        }
        fn overlay_clear_marks(&self) {
            self.log("overlay_clear_marks");
        }
        fn overlay_clear(&self) {
            self.log("overlay_clear");
        }
    }
}
