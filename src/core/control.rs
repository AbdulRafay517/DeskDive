//! Ownership of one desktop session at a time.
//!
//! Sessions run on one thread, as tasks of a LocalSet; only blocking desktop calls leave it.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::panic::resume_unwind;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Serialize;
use serde_json::json;
use tokio::sync::watch;
use tokio::task::{spawn_blocking, spawn_local};

use super::desk::Desk;
use super::log;
use super::overlay_host::OverlayHost;
use super::settings::Settings;

const LOG: &str = "desksurf.control";

pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    pub generation: u32,
    pub mode: &'static str,
    pub phase: &'static str,
    pub activity: Option<String>,
    pub error: Option<&'static str>,
    pub detail: Option<String>,
}

impl Status {
    /// The user has control and nothing is running.
    fn stopped(generation: u32) -> Self {
        Self { generation, mode: "user", phase: "stopped", activity: None, error: None, detail: None }
    }
}

/// What the native session indicator shows for a status.
fn overlay_status_name(status: &Status) -> Option<&str> {
    match (status.phase, status.mode) {
        ("error", _) => Some("error"),
        ("stopping", _) => Some("handoff"),
        ("stopped", _) => None,
        (_, mode) if mode != "agent" => None,
        ("starting", _) => Some("starting"),
        _ => status.activity.as_deref(),
    }
}

/// Why a call did not run: the user has taken control back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Blocked;

impl Blocked {
    pub const REASON: &'static str = "user_control";
}

#[derive(Debug, PartialEq)]
pub enum SessionError {
    /// The user took control back, or the session was told to stop.
    Cancelled,
    Failed { error_type: String, message: String },
}

impl SessionError {
    pub fn failed(error_type: impl Into<String>, message: impl ToString) -> Self {
        Self::Failed { error_type: error_type.into(), message: message.to_string() }
    }
}

impl From<Blocked> for SessionError {
    fn from(_: Blocked) -> Self {
        Self::Cancelled
    }
}

pub type SessionResult = Result<(), SessionError>;

type OnActivity = Box<dyn Fn(&str, Option<&str>)>;

struct Operation {
    token: u64,
    activity: &'static str,
    detail: Option<String>,
    external: bool,
}

struct Activity {
    current: String,
    operations: Vec<Operation>,
    next_token: u64,
}

/// One session's permission to act, and what it says it is doing.
pub struct SessionControl {
    desk: Arc<dyn Desk>,
    revoked: Arc<AtomicBool>,
    cancelled: watch::Sender<bool>,
    running: watch::Sender<usize>, // blocking calls that have not returned
    activity: RefCell<Activity>,
    notify: OnActivity,
}

/// Counts a blocking call until it has returned, whether or not anyone still waits for it.
struct Running(watch::Sender<usize>);

impl Running {
    fn new(count: &watch::Sender<usize>) -> Self {
        count.send_modify(|n| *n += 1);
        Self(count.clone())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl SessionControl {
    /// notify hears the activity to show, and its caption, whenever either may have changed.
    pub fn new(desk: Arc<dyn Desk>, notify: impl Fn(&str, Option<&str>) + 'static) -> Self {
        Self {
            desk,
            revoked: Arc::default(),
            cancelled: watch::Sender::new(false),
            running: watch::Sender::new(0),
            activity: RefCell::new(Activity { current: "starting".into(), operations: Vec::new(), next_token: 0 }),
            notify: Box::new(notify),
        }
    }

    pub fn allowed(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<(), Blocked> {
        if self.allowed() { Ok(()) } else { Err(Blocked) }
    }

    /// Takes the agent's control away: no call starts after this, and a running command is ended.
    pub fn revoke(&self) {
        if self.revoked.swap(true, Ordering::AcqRel) {
            return;
        }
        self.desk.set_agent_control(false);
        self.desk.stop_shell();
        self.cancelled.send_replace(true);
        if self.activity.borrow().operations.iter().any(|operation| operation.external) {
            log::info(LOG, "takeover stopped local dispatch with external work still in flight", json!({}));
        }
    }

    /// Returns once control has been revoked.
    pub async fn cancelled(&self) {
        // The sender lives in self, so this cannot fail.
        let _ = self.cancelled.subscribe().wait_for(|cancelled| *cancelled).await;
    }

    pub fn report(&self, activity: &str) {
        self.activity.borrow_mut().current = activity.into();
        self.emit();
    }

    fn emit(&self) {
        if !self.allowed() {
            return;
        }
        // Confirmation wins, then the newest active tool. Calls can finish out of order.
        let (visible, detail) = {
            let activity = self.activity.borrow();
            let running = &activity.operations;
            match running.iter().rev().find(|o| o.activity == "confirmation").or(running.last()) {
                Some(operation) => (operation.activity.to_owned(), operation.detail.clone()),
                None => (activity.current.clone(), None),
            }
        };
        (self.notify)(&visible, detail.as_deref());
    }

    /// Shows an activity until the guard is dropped.
    pub fn operation(&self, activity: &'static str, detail: Option<String>, external: bool) -> OperationGuard<'_> {
        let token = {
            let mut state = self.activity.borrow_mut();
            state.next_token += 1;
            let token = state.next_token;
            state.operations.push(Operation { token, activity, detail, external });
            token
        };
        self.emit();
        OperationGuard { control: self, token }
    }

    /// Runs a blocking desktop call on another thread, unless control has been revoked. The call is not interrupted
    /// when the caller stops waiting for it: drain waits for it instead.
    pub async fn run_blocking<T: Send + 'static>(&self, call: impl FnOnce() -> T + Send + 'static) -> Result<T, Blocked> {
        self.check()?;
        let revoked = self.revoked.clone();
        let running = Running::new(&self.running);
        let result = spawn_blocking(move || {
            let _running = running;
            if revoked.load(Ordering::Acquire) { Err(Blocked) } else { Ok(call()) }
        });
        result.await.unwrap_or_else(|error| resume_unwind(error.into_panic()))
    }

    /// Waits for every blocking call that has been started.
    pub async fn drain(&self) {
        let _ = self.running.subscribe().wait_for(|running| *running == 0).await;
    }
}

pub struct OperationGuard<'a> {
    control: &'a SessionControl,
    token: u64,
}

impl Drop for OperationGuard<'_> {
    fn drop(&mut self) {
        self.control.activity.borrow_mut().operations.retain(|operation| operation.token != self.token);
        self.control.emit();
    }
}

/// Runs one session until it ends or its control is revoked. It must return soon after that.
pub trait SessionRunner {
    fn run(&self, settings: Settings, control: Rc<SessionControl>) -> LocalFuture<'static, SessionResult>;
}

/// Runs a session and always hands the desktop back, also when the session panics.
pub async fn supervise(
    session: LocalFuture<'static, SessionResult>,
    control: &Rc<SessionControl>,
    desk: &Arc<dyn Desk>,
    overlay: &Arc<OverlayHost>,
) -> SessionResult {
    let outcome = spawn_local(session).await;
    control.revoke();
    // A blocking call can outlive the session that started it. Wait for it before the native stack can start again.
    control.drain().await;
    let (desk, overlay) = (desk.clone(), overlay.clone());
    let stopped = spawn_blocking(move || {
        desk.close_shell();
        desk.cancel_decision();
        overlay.clear();
        desk.stop()
    });
    let stopped = stopped.await.unwrap_or_else(|panic| Err(panic.to_string()));
    match outcome {
        Err(panic) => Err(SessionError::failed("panic", panic)),
        Ok(Err(failed @ SessionError::Failed { .. })) => Err(failed),
        Ok(ended) => stopped.map_err(|message| SessionError::failed("RuntimeError", message)).and(ended),
    }
}

struct Session {
    control: Rc<SessionControl>,
    ended: watch::Receiver<bool>,
}

struct Shared {
    status: RefCell<Status>,
    session: RefCell<Option<Session>>,
    on_status: Box<dyn Fn(&Status)>,
    desk: Arc<dyn Desk>,
    overlay: Arc<OverlayHost>,
}

impl Shared {
    fn sync_overlay(&self, status: &Status) {
        if !self.overlay.host_draws() {
            self.desk.overlay_status(overlay_status_name(status), status.detail.as_deref());
        }
    }

    fn publish(&self, status: Status) {
        if status.generation < self.status.borrow().generation || status == *self.status.borrow() {
            return;
        }
        self.sync_overlay(&status);
        *self.status.borrow_mut() = status.clone();
        (self.on_status)(&status);
    }

    fn finished(&self, outcome: SessionResult) {
        *self.session.borrow_mut() = None;
        let generation = self.status.borrow().generation;
        let Err(SessionError::Failed { error_type, .. }) = outcome else {
            return self.publish(Status::stopped(generation));
        };
        // The message stays out: it can hold what a provider said.
        log::error(LOG, "desktop session failed", json!({"error_type": error_type}));
        self.publish(Status {
            phase: "error",
            activity: Some("error".into()),
            error: Some("Agent session ended. Check Settings and try again."),
            ..Status::stopped(generation)
        });
    }
}

/// Starts and stops sessions for the Windows app, one at a time.
pub struct Controller {
    shared: Rc<Shared>,
    runner: Rc<dyn SessionRunner>,
    closed: Cell<bool>,
}

impl Controller {
    pub fn new(
        on_status: impl Fn(&Status) + 'static,
        runner: Rc<dyn SessionRunner>,
        desk: Arc<dyn Desk>,
        overlay: Arc<OverlayHost>,
    ) -> Self {
        desk.set_agent_control(false);
        let status = RefCell::new(Status::stopped(0));
        let shared = Shared { status, session: RefCell::default(), on_status: Box::new(on_status), desk, overlay };
        shared.sync_overlay(&shared.status.borrow());
        Self { shared: Rc::new(shared), runner, closed: Cell::new(false) }
    }

    pub fn status(&self) -> Status {
        self.shared.status.borrow().clone()
    }

    pub fn enable(&self, settings: Settings) {
        if self.closed.get() || self.shared.session.borrow().is_some() {
            return;
        }
        let generation = self.status().generation + 1;
        let weak = Rc::downgrade(&self.shared);
        let notify = move |activity: &str, detail: Option<&str>| {
            let Some(shared) = weak.upgrade() else { return };
            let status = shared.status.borrow().clone();
            if status.generation == generation && status.mode == "agent" {
                let phase = if activity == "starting" { "starting" } else { "active" };
                shared.publish(Status { phase, activity: Some(activity.into()), detail: detail.map(Into::into), ..status });
            }
        };
        let control = Rc::new(SessionControl::new(self.shared.desk.clone(), notify));
        self.shared.desk.set_agent_control(true);
        let (ending, ended) = watch::channel(false);
        *self.shared.session.borrow_mut() = Some(Session { control: control.clone(), ended });
        let (shared, runner) = (self.shared.clone(), self.runner.clone());
        spawn_local(async move {
            let outcome = if control.allowed() {
                let session = runner.run(settings, control.clone());
                supervise(session, &control, &shared.desk, &shared.overlay).await
            } else {
                Err(SessionError::Cancelled) // taken back before it began
            };
            shared.finished(outcome);
            ending.send_replace(true);
        });
        self.shared.publish(Status {
            mode: "agent",
            phase: "starting",
            activity: Some("starting".into()),
            ..Status::stopped(generation)
        });
    }

    pub fn disable(&self) {
        let status = self.status();
        let session = self.shared.session.borrow().as_ref().map(|session| session.control.clone());
        if let Some(control) = session.filter(|_| status.mode == "agent") {
            control.revoke();
            self.shared.publish(Status {
                phase: "stopping",
                activity: Some("handoff".into()),
                ..Status::stopped(status.generation)
            });
        }
    }

    /// Ends the session, if any, and allows no other. Returns once the desktop has been handed back.
    pub async fn shutdown(&self) {
        self.closed.set(true);
        self.disable();
        let ended = self.shared.session.borrow().as_ref().map(|session| session.ended.clone());
        if let Some(mut ended) = ended {
            let _ = ended.wait_for(|ended| *ended).await;
        }
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// A control whose notifications nobody hears.
    pub fn silent_control(desk: Arc<dyn Desk>) -> Rc<SessionControl> {
        Rc::new(SessionControl::new(desk, |_, _| {}))
    }

    /// Runs a test the way sessions run: on one thread, with local tasks.
    pub async fn local<T>(test: impl Future<Output = T>) -> T {
        tokio::task::LocalSet::new().run_until(test).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::testing::*;
    use super::*;
    use crate::core::desk::fake::FakeDesk;

    type Run = Box<dyn Fn(Rc<SessionControl>) -> LocalFuture<'static, SessionResult>>;

    struct Runner(Run);

    impl SessionRunner for Runner {
        fn run(&self, _: Settings, control: Rc<SessionControl>) -> LocalFuture<'static, SessionResult> {
            (self.0)(control)
        }
    }

    fn settings() -> Settings {
        let env = |name: &str| (name == "OPENAI_API_KEY").then(|| "test-key".to_owned());
        Settings::from_values(&Default::default(), &env, true).unwrap()
    }

    struct Fixture {
        controller: Controller,
        desk: Arc<FakeDesk>,
        statuses: Rc<RefCell<Vec<Status>>>,
    }

    fn controller_with(run: impl Fn(Rc<SessionControl>) -> LocalFuture<'static, SessionResult> + 'static) -> Fixture {
        controller_for(run, false)
    }

    fn controller_for(
        run: impl Fn(Rc<SessionControl>) -> LocalFuture<'static, SessionResult> + 'static,
        host_draws: bool,
    ) -> Fixture {
        let desk = Arc::new(FakeDesk::default());
        let overlay = Arc::new(OverlayHost::new(desk.clone(), host_draws));
        let statuses: Rc<RefCell<Vec<Status>>> = Rc::default();
        let seen = statuses.clone();
        let on_status = move |status: &Status| seen.borrow_mut().push(status.clone());
        let controller = Controller::new(on_status, Rc::new(Runner(Box::new(run))), desk.clone(), overlay);
        Fixture { controller, desk, statuses }
    }

    impl Fixture {
        async fn wait_for_phase(&self, phase: &str) {
            let reached = async {
                while self.controller.status().phase != phase {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            timeout(Duration::from_secs(2), reached).await.expect(phase);
        }

        fn control_changes(&self) -> Vec<String> {
            self.desk.calls().into_iter().filter(|call| call.starts_with("agent_control")).collect()
        }
    }

    #[tokio::test]
    async fn disable_before_start_never_enters_the_session() {
        local(async {
            let entered = Rc::new(Cell::new(false));
            let seen = entered.clone();
            let f = controller_with(move |_| {
                seen.set(true);
                Box::pin(async { Ok(()) })
            });
            f.controller.enable(settings());
            assert_eq!(f.controller.status().phase, "starting");
            f.controller.disable();
            assert_eq!(f.controller.status().phase, "stopping");
            f.controller.enable(settings());
            assert_eq!(f.controller.status().phase, "stopping");
            f.controller.shutdown().await;
            assert_eq!(f.controller.status().phase, "stopped");
            assert!(!entered.get());
            assert_eq!(f.control_changes(), ["agent_control false", "agent_control true", "agent_control false"]);
        }).await;
    }

    #[tokio::test]
    async fn takeover_drains_the_old_session_before_an_explicit_restart() {
        local(async {
            let may_stop = Rc::new(Notify::new());
            let gate = may_stop.clone();
            let f = controller_with(move |control| {
                let gate = gate.clone();
                Box::pin(async move {
                    control.report("listening");
                    control.cancelled().await;
                    gate.notified().await;
                    Err(SessionError::Cancelled)
                })
            });
            f.controller.enable(settings());
            f.wait_for_phase("active").await;
            assert_eq!((f.controller.status().generation, f.controller.status().activity.as_deref()), (1, Some("listening")));
            f.controller.disable();
            assert_eq!(f.controller.status().mode, "user");
            f.controller.enable(settings());
            assert_eq!((f.controller.status().generation, f.controller.status().phase), (1, "stopping"));
            may_stop.notify_one();
            f.wait_for_phase("stopped").await;

            may_stop.notify_one();
            f.controller.enable(settings());
            assert_eq!(f.controller.status().generation, 2);
            f.controller.shutdown().await;
            let phases: Vec<&str> = f.statuses.borrow().iter().map(|status| status.phase).collect();
            assert_eq!(phases, ["starting", "active", "stopping", "stopped", "starting", "stopping", "stopped"]);
            assert_eq!(f.control_changes().len(), 5);
        }).await;
    }

    #[tokio::test]
    async fn a_failed_session_returns_a_redacted_error() {
        local(async {
            let f = controller_with(|_| Box::pin(async { Err(SessionError::failed("APIError", "sensitive provider error")) }));
            f.controller.enable(settings());
            f.wait_for_phase("error").await;
            let status = f.controller.status();
            assert_eq!((status.mode, status.error), ("user", Some("Agent session ended. Check Settings and try again.")));
            let logged = log::recorded::take();
            assert!(logged.contains(&("desktop session failed".into(), json!({"error_type": "APIError"}))));
        }).await;
    }

    #[tokio::test]
    async fn a_panicking_session_still_hands_control_back() {
        local(async {
            let f = controller_with(|_| Box::pin(async { panic!("boom") }));
            f.controller.enable(settings());
            f.wait_for_phase("error").await;
            assert_eq!(f.controller.status().error, Some("Agent session ended. Check Settings and try again."));
            assert!(!f.desk.agent_control.load(Ordering::SeqCst));
            let calls = f.desk.calls();
            assert_eq!(calls[calls.len() - 5..], ["stop_shell", "close_shell", "cancel_decision", "overlay_clear", "stop"]);
            f.controller.enable(settings()); // the worker is still usable
            assert_eq!(f.controller.status().generation, 2);
        }).await;
    }

    #[tokio::test]
    async fn the_native_stack_stops_only_after_running_calls_have_returned() {
        local(async {
            let f = controller_with(|control| {
                Box::pin(async move {
                    let slow = control.run_blocking(|| std::thread::sleep(Duration::from_millis(100)));
                    let _ = timeout(Duration::from_millis(10), slow).await; // no longer awaited, still running
                    control.report("listening");
                    Err(SessionError::Cancelled)
                })
            });
            let started = std::time::Instant::now();
            f.controller.enable(settings());
            f.wait_for_phase("stopped").await;
            assert!(started.elapsed() >= Duration::from_millis(100));
        }).await;
    }

    #[tokio::test]
    async fn no_call_starts_after_control_is_revoked() {
        let desk = Arc::new(FakeDesk::default());
        let control = silent_control(desk.clone());
        assert_eq!(control.run_blocking(|| 1).await, Ok(1));
        control.revoke();
        control.revoke();
        assert_eq!(control.run_blocking(|| 1).await, Err(Blocked));
        assert_eq!(desk.calls(), ["agent_control false", "stop_shell"]);
        control.cancelled().await;
    }

    #[test]
    fn overlapping_activity_restores_the_current_label_and_respects_takeover() {
        type Shown = (String, Option<String>);
        let events: Rc<RefCell<Vec<Shown>>> = Rc::default();
        let seen = events.clone();
        let owner = SessionControl::new(Arc::new(FakeDesk::default()), move |activity, detail| {
            seen.borrow_mut().push((activity.into(), detail.map(Into::into)));
        });
        let last = || events.borrow().last().cloned().unwrap();
        let shown = |activity: &str, detail: Option<&str>| (activity.to_owned(), detail.map(str::to_owned));
        owner.report("listening");
        {
            let _opening = owner.operation("acting", Some("Opening Notepad".into()), false);
            {
                let _confirming = owner.operation("confirmation", None, false);
                let _checking = owner.operation("acting", Some("Checking screen".into()), false);
                assert_eq!(last(), shown("confirmation", None));
            }
            assert_eq!(last(), shown("acting", Some("Opening Notepad")));
        }
        assert_eq!(last(), shown("listening", None));
        let count = {
            let _typing = owner.operation("acting", Some("Typing".into()), false);
            owner.revoke();
            events.borrow().len()
        };
        assert_eq!(events.borrow().len(), count);
    }

    #[test]
    fn the_host_gets_detail_changes_and_the_native_label_only_without_a_host() {
        for host_draws in [true, false] {
            let f = controller_for(|_| Box::pin(async { Ok(()) }), host_draws);
            let active = |detail: &str| Status {
                mode: "agent", phase: "active", activity: Some("acting".into()), detail: Some(detail.into()),
                ..Status::stopped(1)
            };
            f.controller.shared.publish(active("Opening Notepad"));
            f.controller.shared.publish(active("Typing"));
            f.controller.shared.publish(Status::stopped(1));
            let details: Vec<Option<String>> = f.statuses.borrow().iter().map(|status| status.detail.clone()).collect();
            assert_eq!(details, [Some("Opening Notepad".into()), Some("Typing".into()), None]);
            let native = super::super::lock(&f.desk.statuses).len();
            assert_eq!(native, if host_draws { 0 } else { 4 }); // the first is the state at the start
        }
    }

    #[test]
    fn the_indicator_follows_the_status() {
        let status = |mode, phase, activity: &str| Status { mode, phase, activity: Some(activity.into()), ..Status::stopped(1) };
        for (status, expected) in [
            (status("user", "error", "error"), Some("error")),
            (status("user", "stopping", "handoff"), Some("handoff")),
            (Status::stopped(1), None),
            (status("agent", "starting", "starting"), Some("starting")),
            (status("agent", "active", "thinking"), Some("thinking")),
        ] {
            assert_eq!(overlay_status_name(&status), expected);
        }
    }
}
