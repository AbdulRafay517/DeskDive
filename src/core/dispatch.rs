//! Runs the tools the model calls: the ones of the desktop, and those of the browser bridge.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use serde_json::{json, Value};

use super::control::{Blocked, SessionControl};
use super::desk::Desk;
use super::log;
use super::overlay_host::OverlayHost;
use super::registry::{runs_in_background, tool_status};
use crate::capture::Frame;
use crate::tools::Ticket;

const LOG: &str = "desksurf.tools";

/// The tools of the browser bridge.
pub trait Browser {
    fn declarations(&self) -> &[Value];
    fn call(&self, name: String, args: Value) -> super::control::LocalFuture<'_, Result<Value, BrowserError>>;
}

/// The bridge did not carry out a call. Holds the kind of error only: its text can hold the bridge's URL, a secret.
#[derive(Debug)]
pub struct BrowserError(pub String);

/// What a session's tools need to know.
pub struct ToolContext {
    pub desk: Arc<dyn Desk>,
    pub overlay: Arc<OverlayHost>,
    pub control: Rc<SessionControl>,
    pub app_names: Vec<String>,
    pub powershell: bool, // off when DeskSurf itself runs elevated
    pub raycast: bool,
    pub everything: bool, // es.exe on PATH
    pub browser: Option<Rc<dyn Browser>>,
    pub(super) frame: RefCell<Option<Frame>>,
    pub(super) geometry_revision: Cell<u32>,
}

impl ToolContext {
    pub fn new(desk: Arc<dyn Desk>, overlay: Arc<OverlayHost>, control: Rc<SessionControl>) -> Self {
        Self {
            desk,
            overlay,
            control,
            app_names: Vec::new(),
            powershell: true,
            raycast: false,
            everything: false,
            browser: None,
            frame: RefCell::default(),
            geometry_revision: Cell::new(0),
        }
    }

    pub fn report(&self, activity: &str) {
        self.control.report(activity);
    }

    /// The latest screenshot.
    pub fn frame(&self) -> Option<Frame> {
        self.frame.borrow().clone()
    }

    /// Goes up whenever the screen's size changes: frames from before cannot be compared with later ones.
    pub fn geometry_revision(&self) -> u32 {
        self.geometry_revision.get()
    }

    pub fn update_frame(&self, frame: &Frame) {
        let before = self.frame.replace(Some(frame.clone()));
        if before.is_some_and(|before| before.geometry != frame.geometry) {
            self.geometry_revision.set(self.geometry_revision.get() + 1);
        }
    }

    /// Runs a blocking desktop call on another thread.
    pub async fn on_desk<T: Send + 'static>(&self, call: impl FnOnce(&dyn Desk) -> T + Send + 'static) -> Result<T, Blocked> {
        let desk = self.desk.clone();
        self.control.run_blocking(move || call(&*desk)).await
    }

    /// The browser bridge, if this is one of its tools.
    fn browser_with(&self, name: &str) -> Option<&Rc<dyn Browser>> {
        let is_its = |browser: &&Rc<dyn Browser>| browser.declarations().iter().any(|tool| tool["name"] == name);
        self.browser.as_ref().filter(is_its)
    }

    pub fn runs_in_background(&self, name: &str) -> bool {
        runs_in_background(name, self.browser_with(name).is_some())
    }
}

/// Tells the thread of a call that nobody waits for it any more, however that comes about.
struct Abandon(Ticket);

impl Drop for Abandon {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// Runs one tool and returns what to tell the model. Never fails: an error is a result like any other.
/// Dropping it ends the call before its next step.
pub async fn dispatch(name: &str, args: Value, ctx: &ToolContext) -> Value {
    let ticket = ctx.desk.begin_tool(name);
    let _abandon = Abandon(ticket.clone());
    let in_rust = crate::tools::handles(name);
    let browser = ctx.browser_with(name).filter(|_| !in_rust);
    if browser.is_none() && !in_rust {
        return json!({"error": "unknown_tool"});
    }
    let blocked = |_: Blocked| json!({"error": "blocked", "reason": Blocked::REASON});
    if let Err(taken_back) = ctx.control.check() {
        return blocked(taken_back);
    }
    let activity = if name == "request_confirmation" { "confirmation" } else { "acting" };
    let external = browser.is_some() || matches!(name, "run_powershell" | "launch_app");
    let _operation = ctx.control.operation(activity, Some(tool_status(name, &args)), external);
    if let Some(browser) = browser {
        ctx.overlay.clear_marks();
        return browser.call(name.into(), args).await.unwrap_or_else(|BrowserError(error_type)| {
            log::warning(LOG, "browser tool failed", json!({"tool": name, "error_type": error_type}));
            json!({"error": "failed", "detail": "Browser bridge request failed."})
        });
    }
    let (tool, seen) = (name.to_owned(), ctx.frame());
    let result = ctx.on_desk(move |desk| desk.run_tool(&tool, &args, seen.as_ref(), &ticket)).await.unwrap_or_else(blocked);
    if result["error"] == "failed" {
        log::error(LOG, "tool failed", json!({"tool": name, "exc": result["detail"]}));
    }
    result
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use crate::core::control::testing::silent_control;
    use crate::core::desk::fake::FakeDesk;

    pub fn context(desk: &Arc<FakeDesk>) -> ToolContext {
        let overlay = Arc::new(OverlayHost::new(desk.clone(), false));
        ToolContext::new(desk.clone(), overlay, silent_control(desk.clone()))
    }

    /// A bridge with one tool, read_page.
    pub struct FakeBrowser {
        pub declarations: Vec<Value>,
        pub calls: RefCell<Vec<(String, Value)>>,
        pub fails: bool,
    }

    impl FakeBrowser {
        pub fn new(fails: bool) -> Self {
            let read_page = json!({"name": "read_page", "description": "", "parameters_json_schema": {}});
            Self { declarations: vec![read_page], calls: RefCell::default(), fails }
        }
    }

    impl Browser for FakeBrowser {
        fn declarations(&self) -> &[Value] {
            &self.declarations
        }
        fn call(&self, name: String, args: Value) -> super::super::control::LocalFuture<'_, Result<Value, BrowserError>> {
            self.calls.borrow_mut().push((name, args));
            let answer = if self.fails { Err(BrowserError("Timeout".into())) } else { Ok(json!({"ok": true, "result": "1 link"})) };
            Box::pin(async { answer })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::testing::*;
    use super::*;
    use crate::core::control::testing::silent_control;
    use crate::core::desk::fake::FakeDesk;
    use crate::core::lock;

    fn frame(seq: u64, geometry: u64) -> Frame {
        let mut frame = Frame::fake(b"frame", seq, 0, (2560, 1440));
        frame.geometry = geometry;
        frame
    }

    #[tokio::test]
    async fn a_desktop_tool_runs_with_its_arguments() {
        let desk = Arc::new(FakeDesk::default());
        let ctx = context(&desk);
        assert_eq!(dispatch("click", json!({"x": 500, "y": 500}), &ctx).await, json!({"ok": true}));
        assert_eq!(*lock(&desk.tools_run), [("click".into(), json!({"x": 500, "y": 500}))]);
    }

    /// Taking control back drops the session: it must not take as long as the wait that was running.
    #[tokio::test]
    async fn a_call_nobody_waits_for_any_more_ends() {
        let desk = Arc::new(FakeDesk::default());
        let ctx = context(&desk);
        let given_up = timeout(Duration::from_millis(50), dispatch("wait", json!({"seconds": 10}), &ctx)).await;
        assert!(given_up.is_err() && lock(&desk.begun)[0].1.is_abandoned());
        timeout(Duration::from_secs(1), ctx.control.drain()).await.expect("the wait goes on");
    }

    #[tokio::test]
    async fn no_tool_starts_once_control_is_revoked() {
        let desk = Arc::new(FakeDesk::default());
        let ctx = context(&desk);
        ctx.control.revoke();
        assert_eq!(dispatch("click_named", json!({"name": "Open"}), &ctx).await,
            json!({"error": "blocked", "reason": "user_control"}));
        assert!(desk.tool_names().is_empty());
    }

    #[tokio::test]
    async fn the_status_is_shown_while_a_tool_runs() {
        let desk = Arc::new(FakeDesk::default());
        let shown = Rc::new(RefCell::new(Vec::<(String, Option<String>)>::new()));
        let seen = shown.clone();
        let control = SessionControl::new(desk.clone(), move |activity, detail| {
            seen.borrow_mut().push((activity.into(), detail.map(Into::into)));
        });
        let ctx = ToolContext { control: Rc::new(control), ..context(&desk) };
        ctx.report("thinking");
        dispatch("run_powershell", json!({"command": "echo hi"}), &ctx).await;
        dispatch("request_confirmation", json!({"action": "send"}), &ctx).await;
        let shown = shown.borrow().iter().map(|(a, d)| format!("{a} {d:?}")).collect::<Vec<_>>();
        assert_eq!(shown, [
            "thinking None", "acting Some(\"Running command\")", "thinking None", "confirmation Some(\"\")", "thinking None",
        ]);
    }

    #[tokio::test]
    async fn an_unknown_tool_is_reported() {
        let desk = Arc::new(FakeDesk::default());
        assert_eq!(dispatch("read_page", json!({}), &context(&desk)).await, json!({"error": "unknown_tool"}));
    }

    #[tokio::test]
    async fn browser_tools_go_to_the_bridge() {
        let desk = Arc::new(FakeDesk::default());
        let browser = Rc::new(FakeBrowser::new(false));
        let ctx = ToolContext { browser: Some(browser.clone()), ..context(&desk) };
        assert_eq!(dispatch("read_page", json!({"a": 1}), &ctx).await, json!({"ok": true, "result": "1 link"}));
        assert_eq!(*browser.calls.borrow(), [("read_page".into(), json!({"a": 1}))]);
        assert_eq!(desk.calls(), ["overlay_clear_marks"]);
        assert_eq!(lock(&desk.begun)[0].0, "read_page"); // so that a later wait does not compare with the screen before it
        assert!(ctx.runs_in_background("read_page") && !ctx.runs_in_background("click"));
        assert_eq!(dispatch("no_such_tool", json!({}), &ctx).await, json!({"error": "unknown_tool"}));
    }

    #[tokio::test]
    async fn a_failing_bridge_is_reported_without_its_error_text() {
        let desk = Arc::new(FakeDesk::default());
        let ctx = ToolContext { browser: Some(Rc::new(FakeBrowser::new(true))), ..context(&desk) };
        assert_eq!(dispatch("read_page", json!({}), &ctx).await,
            json!({"error": "failed", "detail": "Browser bridge request failed."}));
        assert_eq!(log::recorded::take(), [("browser tool failed".into(), json!({"tool": "read_page", "error_type": "Timeout"}))]);
    }

    #[test]
    fn the_geometry_revision_goes_up_only_when_the_geometry_changes() {
        let desk = Arc::new(FakeDesk::default());
        let ctx = ToolContext { control: silent_control(desk.clone()), ..context(&desk) };
        let revisions = [1, 1, 2].map(|geometry| {
            ctx.update_frame(&frame(geometry, geometry));
            ctx.geometry_revision()
        });
        assert_eq!(revisions, [0, 0, 1]);
    }
}
