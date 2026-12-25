use std::future::Future;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::time::timeout;

use super::*;
use crate::session::control::testing::silent_control;
use crate::support::testing::local;
use crate::session::dispatch::testing::{context, FakeBrowser};
use crate::support::{lock, LocalFuture};
use crate::tools::desk::fake::FakeDesk;
use crate::voice::audio::{Mic, MicError};

type Answer<T> = LocalFuture<'static, Result<T, SdkError>>;

/// Records what is sent. Hands out one script of messages per connection, then breaks it or stays silent.
#[derive(Default)]
struct FakeLive {
    scripts: RefCell<VecDeque<Vec<Value>>>,
    messages: RefCell<VecDeque<Value>>,
    silent: bool, // connections do not break once their script is over
    notes: RefCell<Vec<String>>,
    responses: RefCell<Vec<(Value, Option<Vec<u8>>)>>,
    configs: RefCell<Vec<Value>>,
    disconnects: Cell<u32>,
}

fn answer<T: 'static>(value: Result<T, SdkError>) -> Answer<T> {
    Box::pin(async { value })
}

fn gone() -> SdkError {
    SdkError {
        kind: Kind::Connection, code: None, status: None, message: "gone".into(), details: Box::default(),
        origin: "ConnectionClosedError".into(),
    }
}

impl LiveApi for FakeLive {
    fn connect(&self, _: String, config: String) -> Answer<()> {
        self.configs.borrow_mut().push(serde_json::from_str(&config).unwrap());
        *self.messages.borrow_mut() = self.scripts.borrow_mut().pop_front().unwrap_or_default().into();
        answer(Ok(()))
    }
    fn send_audio(&self, _: Vec<u8>) -> Answer<()> {
        answer(Ok(()))
    }
    fn send_frame(&self, _: Vec<u8>) -> Answer<()> {
        answer(Ok(()))
    }
    fn send_tool_response(&self, response: String, jpeg: Option<Vec<u8>>) -> Answer<()> {
        self.responses.borrow_mut().push((serde_json::from_str(&response).unwrap(), jpeg));
        answer(Ok(()))
    }
    fn say(&self, text: String) -> Answer<()> {
        self.notes.borrow_mut().push(text);
        answer(Ok(()))
    }
    fn recv(&self) -> Answer<String> {
        match self.messages.borrow_mut().pop_front() {
            Some(message) => answer(Ok(message.to_string())),
            None if self.silent => Box::pin(std::future::pending()),
            None => answer(Err(gone())),
        }
    }
    fn disconnect(&self) -> Answer<()> {
        self.disconnects.set(self.disconnects.get() + 1);
        answer(Ok(()))
    }
    fn close(&self) -> Answer<()> {
        answer(Ok(()))
    }
}

impl FakeLive {
    fn silent() -> Self {
        Self { silent: true, ..Self::default() }
    }

    fn ids(&self) -> Vec<String> {
        self.responses.borrow().iter().map(|(response, _)| response["id"].as_str().unwrap().to_owned()).collect()
    }
}

struct Fixture {
    api: FakeLive,
    desk: Arc<FakeDesk>,
    ctx: ToolContext,
    resume: RefCell<Option<String>>,
}

fn fixture() -> Fixture {
    let desk = Arc::new(FakeDesk::default());
    let ctx = context(&desk);
    ctx.update_frame(&frame(1, 0));
    Fixture { api: FakeLive::silent(), desk, ctx, resume: RefCell::default() }
}

impl Fixture {
    fn connection(&self) -> Connection<'_> {
        Connection::new(&self.api, &self.ctx, &self.resume)
    }
}

/// Works through the calls of a connection while the script runs.
async fn working(c: &Connection<'_>, script: impl Future<Output = ()>) {
    let playing = async {
        tokio::select! {
            biased;
            () = script => {}
            _ = c.tool_worker(&c.tools.acting) => panic!("a worker stopped"),
            _ = c.tool_worker(&c.tools.observing) => panic!("a worker stopped"),
        }
    };
    timeout(Duration::from_secs(60), playing).await.expect("the script ends");
}

async fn until(done: impl Fn() -> bool) {
    while !done() {
        sleep(Duration::from_millis(5)).await;
    }
}

fn frame(seq: u64, cells: usize) -> Frame {
    Frame::fake(b"frame", seq, cells, (1280, 720))
}

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({"tool_call": {"function_calls": [{"id": id, "name": name, "args": args}]}})
}

fn said(text: &str) -> Value {
    json!({"input_transcription": {"text": text}})
}

fn reply(text: &str, done: bool) -> Value {
    json!({"output_transcription": {"text": text}, "turn_complete": done})
}

fn done() -> Value {
    json!({"turn_complete": true})
}

/// What the model is sent for one call whose tool returns result.
async fn respond(f: &Fixture, name: &str, result: Value) -> (Value, Option<Vec<u8>>) {
    *lock(&f.desk.on_tool) = Some(Box::new(move |_, _| result.clone()));
    let c = f.connection();
    c.handle_message(&call("a", name, json!({}))).unwrap();
    working(&c, until(|| !f.api.responses.borrow().is_empty())).await;
    f.api.responses.borrow_mut().remove(0)
}

#[tokio::test]
async fn cancelled_calls_are_skipped() {
    let f = fixture();
    let c = f.connection();
    c.cancel_calls(&["a".into()]);
    c.handle_message(&call("a", "press_keys", json!({"combo": "ctrl+v"}))).unwrap();
    c.handle_message(&call("b", "press_keys", json!({"combo": "enter"}))).unwrap();
    working(&c, until(|| !c.tools.busy())).await;
    assert_eq!(*lock(&f.desk.tools_run), [("press_keys".into(), json!({"combo": "enter"}))]);
    assert_eq!(f.api.ids(), ["b"]);
}

#[tokio::test]
async fn a_cancellation_reaches_the_running_call() {
    for (name, cancelled) in [("request_confirmation", false), ("click_named", true), ("wait", false)] {
        let f = fixture();
        let c = f.connection();
        *c.tools.acting.running.borrow_mut() = Some(Rc::new(FunctionCall::new(&json!({"id": "a", "name": name}))));
        c.handle_message(&json!({"tool_call_cancellation": {"ids": ["b", "a"]}})).unwrap();
        assert_eq!(*lock(&f.desk.cancelled_tools), [cancelled], "{name}");
        assert_eq!(f.desk.calls(), ["cancel_decision"]);
        assert!(log::recorded::take().contains(&("tool calls cancelled".into(), json!({"ids": ["a", "b"]}))));
    }
    let f = fixture();
    f.connection().cancel_calls(&["other".into()]);
    assert!(lock(&f.desk.cancelled_tools).is_empty());
}

#[test]
fn a_reply_is_shown_as_a_growing_caption() {
    let f = fixture();
    let c = f.connection();
    c.handle_content(&reply("Opening", false));
    c.handle_content(&reply(" Notepad.", true));
    c.handle_content(&reply("Done.", false));
    assert_eq!(f.desk.shown(), ["Opening", "Opening Notepad.", "Done."]);
}

#[test]
fn a_reply_is_hidden_while_confirming() {
    let f = fixture();
    let c = f.connection();
    let asking = FunctionCall::new(&json!({"id": "1", "name": "request_confirmation"}));
    *c.tools.acting.running.borrow_mut() = Some(Rc::new(asking));
    c.handle_content(&reply("Waiting for you.", false));
    assert!(f.desk.shown().is_empty());
}

#[test]
fn the_watch_arms_only_after_a_turn_that_acted() {
    let f = fixture();
    let c = f.connection();
    c.handle_content(&done());
    assert!(c.turn.borrow().watch_until.is_none());
    c.handle_message(&json!({"tool_call": {}})).unwrap();
    c.handle_content(&done());
    // Measured order from gemini-4-live: tool_call, turn_complete, then the spoken reply, then turn_complete again.
    c.handle_content(&reply("Sure, opening Spotify.", false));
    c.handle_content(&done());
    let turn = c.turn.borrow();
    assert!(turn.watch_until.is_some() && turn.watch_baseline.as_ref().unwrap().seq == 1);
}

#[test]
fn user_speech_stops_the_watch_and_refills_the_wakes() {
    let f = fixture();
    let c = f.connection();
    *c.turn.borrow_mut() = Turn { watch_until: Some(Instant::now() + WATCH_WINDOW), wakes_left: 0, used_tools: true, ..Turn::default() };
    c.handle_content(&said("What time is it?"));
    assert_eq!((c.turn.borrow().watch_until, c.turn.borrow().wakes_left), (None, MAX_WAKES));
    c.handle_content(&reply("It is noon.", false));
    c.handle_content(&done());
    assert!(c.turn.borrow().watch_until.is_none()); // a chat-only reply
    assert_eq!(f.desk.shown(), ["It is noon."]); // the user knows what they said; only the reply is shown
    assert!(lock(&f.desk.cancelled_tools).is_empty()); // and a wait goes on
}

/// Watches a screen that went from loading to loaded, for three polls. Returns the notes said.
async fn watched(f: &Fixture, c: &Connection<'_>) -> Vec<String> {
    {
        let mut turn = c.turn.borrow_mut();
        turn.watch_until = Some(Instant::now() + WATCH_WINDOW);
        turn.watch_baseline = Some(frame(1, 0));
    }
    f.ctx.update_frame(&frame(2, 40));
    let _ = timeout(WATCH_POLL * 3 + POLL_PERIOD, c.watch_loop()).await;
    f.api.notes.take()
}

#[tokio::test(start_paused = true)]
async fn the_model_is_woken_once_the_screen_has_settled_into_something_new() {
    let f = fixture();
    let c = f.connection();
    assert_eq!(watched(&f, &c).await, [WAKE_NOTE]);
    assert_eq!(c.turn.borrow().wakes_left, MAX_WAKES - 1);
}

#[tokio::test(start_paused = true)]
async fn a_model_that_is_still_working_is_not_woken() {
    // Measured: turn_complete comes with every tool call and the next step 3-10 s after the tool result.
    let f = fixture();
    let c = f.connection();
    c.tools.replied_at.set(Some(Instant::now()));
    assert!(watched(&f, &c).await.is_empty());
    let c = f.connection();
    c.handle_message(&json!({"server_content": done()})).unwrap();
    assert!(watched(&f, &c).await.is_empty());
    let c = f.connection();
    c.tools.replied_at.set(Some(Instant::now()));
    sleep(QUIET).await;
    assert_eq!(watched(&f, &c).await, [WAKE_NOTE]);
}

#[tokio::test(start_paused = true)]
async fn the_watch_is_disarmed_when_the_screen_changes_its_size() {
    let f = fixture();
    let c = f.connection();
    c.handle_message(&json!({"tool_call": {}})).unwrap();
    c.handle_content(&done());
    sleep(QUIET).await;
    let mut resized = frame(2, 40);
    resized.geometry = 2;
    f.ctx.update_frame(&resized);
    let _ = timeout(WATCH_POLL * 3, c.watch_loop()).await;
    assert!(c.turn.borrow().watch_until.is_none() && c.turn.borrow().watch_baseline.is_none());
    assert!(f.api.notes.borrow().is_empty());
}

#[tokio::test]
async fn a_result_carries_the_screen_after_the_action() {
    let f = fixture();
    let (response, jpeg) = respond(&f, "click", json!({"ok": true})).await;
    assert_eq!(response, json!({"id": "a", "name": "click", "response": {"ok": true}}));
    assert_eq!(jpeg.as_deref(), Some(&b"after"[..]));
    assert_eq!(f.ctx.frame().unwrap().jpeg(), b"after");
    assert_eq!(*lock(&f.desk.awaited), [(1, 200, 700, 800)]);
}

#[tokio::test]
async fn a_command_gets_no_extra_time_to_show_on_screen() {
    let f = fixture();
    let (response, _) = respond(&f, "run_powershell", json!({"exit_code": 0})).await;
    assert_eq!(response["scheduling"], "WHEN_IDLE");
    assert_eq!(*lock(&f.desk.awaited), [(1, 200, 700, 0)]);
}

#[tokio::test]
async fn an_unchanged_screen_is_reported() {
    for (name, result, reported) in [
        ("click", json!({"ok": true}), json!({"ok": true, "screen": "unchanged"})),
        ("click", json!({"error": "blocked"}), json!({"error": "blocked"})),
        ("run_powershell", json!({"exit_code": 0}), json!({"exit_code": 0})),
    ] {
        let f = fixture();
        f.desk.changed.store(false, SeqCst);
        assert_eq!(respond(&f, name, result).await.0["response"], reported);
    }
}

#[tokio::test]
async fn a_look_is_answered_with_the_screen_as_it_is_now() {
    let f = fixture();
    assert_eq!(respond(&f, "look", json!({"ok": true})).await.1.as_deref(), Some(&b"after"[..]));
    assert!(lock(&f.desk.awaited).is_empty());
}

#[tokio::test]
async fn a_look_sent_with_an_action_shows_the_screen_after_it() {
    let f = fixture();
    f.desk.set_jpeg(b"before the click");
    let desk = Arc::downgrade(&f.desk);
    *lock(&f.desk.on_tool) = Some(Box::new(move |name, _| {
        if name == "click" {
            std::thread::sleep(Duration::from_millis(600)); // longer than any fixed pause would cover
            desk.upgrade().unwrap().set_jpeg(b"clicked");
        }
        json!({"ok": true})
    }));
    let c = f.connection();
    c.handle_message(&call("c", "click", json!({}))).unwrap();
    c.handle_message(&call("l", "look", json!({}))).unwrap();
    working(&c, until(|| f.api.responses.borrow().len() == 2)).await;
    let responses = f.api.responses.borrow();
    let (_, jpeg) = responses.iter().find(|(response, _)| response["id"] == "l").unwrap();
    assert_eq!(jpeg.as_deref(), Some(&b"clicked"[..]));
}

#[test]
fn the_tool_log_shows_arguments_but_not_typed_text() {
    assert_eq!(loggable(&json!({"x": 500, "y": 120})), json!({"x": 500, "y": 120}));
    assert_eq!(loggable(&json!({"text": "hunter2", "ref": 3})), json!({"text": "<7 chars>", "ref": 3}));
}

#[test]
fn slow_tools_are_declared_non_blocking() {
    let f = fixture();
    let ctx = ToolContext { raycast: true, browser: Some(Rc::new(FakeBrowser::new(false))), ..context(&f.desk) };
    let config = config(Some("handle"), &ctx);
    let declared = config["tools"][0]["function_declarations"].as_array().unwrap();
    let named = |behavior: &str| -> Vec<&str> {
        declared.iter().filter(|d| d["behavior"] == behavior).map(|d| d["name"].as_str().unwrap()).collect()
    };
    assert_eq!(named("NON_BLOCKING"), ["launch_app", "wait", "run_powershell", "read_page"]);
    for name in ["click", "press_keys", "type_text", "scroll", "raycast", "request_confirmation"] {
        assert!(named("BLOCKING").contains(&name));
    }
    assert_eq!(config["session_resumption"], json!({"handle": "handle"}));
    assert_eq!(config["response_modalities"], json!(["AUDIO"]));
}

#[tokio::test]
async fn a_pending_wait_goes_on_while_the_user_talks() {
    // Measured on gemini-4-live: the server does not cancel a non-blocking call when the user speaks.
    let f = fixture();
    let c = f.connection();
    c.handle_message(&call("w", "wait", json!({}))).unwrap();
    working(&c, async {
        until(|| f.desk.tool_names() == ["wait"]).await;
        c.handle_content(&said("How long will this take?"));
        c.handle_content(&reply("A few seconds.", true));
        sleep(Duration::from_millis(200)).await;
        assert!(c.tools.acting.runs("wait") && f.api.ids().is_empty());
        assert!(c.turn.borrow().watch_until.is_some()); // the task is still in progress, so the screen watch stays armed
        f.desk.cancel_tool(false);
    }).await;
}

use crate::tools::desk::Desk;

#[tokio::test]
async fn the_next_action_ends_a_pending_wait_without_a_second_turn() {
    let f = fixture();
    let c = f.connection();
    c.handle_message(&call("w", "wait", json!({}))).unwrap();
    working(&c, async {
        until(|| f.desk.tool_names() == ["wait"]).await;
        sleep(Duration::from_millis(20)).await;
        c.handle_message(&call("k", "press_keys", json!({"combo": "esc"}))).unwrap();
        until(|| f.api.responses.borrow().len() == 2).await;
    }).await;
    let responses = f.api.responses.borrow();
    let (replaced, pressed) = (&responses[0].0, &responses[1].0);
    assert_eq!((&replaced["id"], &replaced["scheduling"]), (&json!("w"), &json!("SILENT")));
    assert!(replaced["response"].get("interrupted").is_some());
    assert_eq!((&pressed["id"], pressed.get("scheduling")), (&json!("k"), None));
}

#[tokio::test]
async fn a_look_is_answered_while_a_slow_call_is_still_running() {
    // Measured on gemini-4-live: asked about the screen mid-command, the model calls look to answer.
    let f = fixture();
    let c = f.connection();
    c.handle_message(&call("w", "wait", json!({}))).unwrap();
    working(&c, async {
        until(|| f.desk.tool_names() == ["wait"]).await;
        c.handle_message(&call("l", "look", json!({}))).unwrap();
        until(|| !f.api.ids().is_empty()).await;
        assert!(f.api.ids() == ["l"] && c.tools.acting.runs("wait")); // the wait goes on
        f.desk.cancel_tool(false);
    }).await;
}

#[tokio::test]
async fn a_cancelled_wait_ends_unanswered() {
    let f = fixture();
    let c = f.connection();
    c.handle_message(&call("w", "wait", json!({}))).unwrap();
    working(&c, async {
        until(|| f.desk.tool_names() == ["wait"]).await;
        sleep(Duration::from_millis(20)).await;
        c.handle_message(&json!({"tool_call_cancellation": {"ids": ["w"]}})).unwrap();
        until(|| !c.tools.busy()).await;
    }).await;
    assert!(f.api.ids().is_empty());
}

#[tokio::test]
async fn a_stalled_background_result_continues_only_the_current_request() {
    for new_input in [None, Some("user"), Some("action"), Some("cancel"), Some("interrupted")] {
        let f = fixture();
        *lock(&f.desk.on_tool) = Some(Box::new(|_, _| json!({"exit_code": 0})));
        let c = f.connection();
        let closing = json!({"command": "close", "next_step": " Reopen the app. "});
        c.handle_message(&call("close", "run_powershell", closing)).unwrap();
        working(&c, async {
            until(|| f.api.ids() == ["close"]).await;
            c.handle_content(&reply("Closing the app.", true));
            match new_input {
                Some("user") => c.handle_content(&said("Never mind.")),
                Some("action") => {
                    c.handle_message(&call("open", "launch_app", json!({"name": "App"}))).unwrap();
                    until(|| f.api.ids().len() == 2).await;
                }
                Some("cancel") => c.cancel_calls(&["close".into()]),
                Some(_) => c.handle_content(&json!({"interrupted": true})),
                None => {}
            }
        }).await;
        let (response, _) = &f.api.responses.borrow()[0];
        assert_eq!(response["response"], json!({"exit_code": 0, "next_step": "Reopen the app."}));
        assert_eq!(response["scheduling"], "WHEN_IDLE");
        // Long after the model's last sign of life.
        c.turn.borrow_mut().active_at = None;
        c.tools.replied_at.set(None);
        c.turn.borrow_mut().watch_until = None;
        let expected = if new_input.is_none() { Some(CONTINUE_NOTE) } else { None };
        assert_eq!(c.look_for_a_reason_to_wake(&mut None), expected, "{new_input:?}");
        assert_eq!(c.look_for_a_reason_to_wake(&mut None), None); // once per request
    }
}

#[tokio::test]
async fn a_blocked_step_is_not_continued() {
    let f = fixture();
    *lock(&f.desk.on_tool) = Some(Box::new(|_, _| json!({"error": "blocked", "reason": "user_active"})));
    let c = f.connection();
    c.handle_message(&call("a", "launch_app", json!({"name": "App", "next_step": "type"}))).unwrap();
    working(&c, until(|| !f.api.ids().is_empty() && !c.tools.busy())).await;
    assert!(!c.tools.continuation_ready.get());
}

fn quiet_mic() -> LocalFuture<'static, Result<Mic, MicError>> {
    Box::pin(async {
        let (sender, chunks) = mpsc::unbounded_channel();
        std::mem::forget(sender); // stays on
        Ok(Mic::fake(chunks))
    })
}

#[tokio::test(start_paused = true)]
async fn a_dropped_connection_is_resumed_and_told_what_was_abandoned() {
    let f = fixture();
    let update = json!({"session_resumption_update": {"resumable": true, "new_handle": "h1"}});
    let api = FakeLive {
        scripts: RefCell::new(vec![vec![update, call("w", "wait", json!({})), json!({"go_away": {"time_left": "1s"}})]].into()),
        ..FakeLive::default()
    };
    let desk = f.desk.clone();
    *lock(&desk.on_tool) = Some(Box::new(|_, _| json!({"ok": true})));
    let result = local(run(&api, "gemini-4-live", &quiet_mic, &f.ctx)).await;
    // The connections after that break at once: five more tries, each a second later than the last.
    assert!(matches!(result, Err(SessionError::Failed { .. })));
    let configs = api.configs.borrow();
    assert_eq!((configs.len(), api.disconnects.get()), (1 + MAX_RECONNECTS, 1 + MAX_RECONNECTS as u32));
    assert_eq!(configs[0]["session_resumption"], json!({}));
    assert!(configs[1..].iter().all(|config| config["session_resumption"] == json!({"handle": "h1"})));
    assert_eq!(*api.notes.borrow(), [INTERRUPTED_NOTE]);
    let logged: Vec<String> = log::recorded::take().into_iter().map(|(msg, _)| msg).collect();
    assert_eq!(logged.last().unwrap(), "giving up: too many reconnects");
}

#[tokio::test(start_paused = true)]
async fn reconnecting_waits_a_little_longer_each_time() {
    let f = fixture();
    let started = Instant::now();
    let _ = local(run(&FakeLive::default(), "gemini-4-live", &quiet_mic, &f.ctx)).await;
    assert_eq!(started.elapsed().as_secs(), 1 + 2 + 3 + 4);
}

#[tokio::test(start_paused = true)]
async fn escape_twice_ends_the_session() {
    let f = fixture();
    let session = local(run(&f.api, "gemini-4-live", &quiet_mic, &f.ctx));
    lock(&f.desk.events).extend(["user_took_over", "cancel"]);
    assert_eq!(timeout(Duration::from_secs(1), session).await, Ok(Ok(())));
    assert_eq!(f.api.disconnects.get(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_microphone_that_breaks_ends_the_session() {
    let f = fixture();
    let unplugged = || -> LocalFuture<'static, Result<Mic, MicError>> {
        Box::pin(async { Ok(Mic::fake(mpsc::unbounded_channel().1)) })
    };
    let result = local(run(&f.api, "gemini-4-live", &unplugged, &f.ctx)).await;
    assert!(matches!(result, Err(SessionError::Failed { .. })));
    assert_eq!(f.api.disconnects.get(), 1);
}

#[tokio::test(start_paused = true)]
async fn taking_over_ends_a_session_that_never_answers() {
    let f = fixture();
    let control = silent_control(f.desk.clone());
    let ctx = ToolContext { control: control.clone(), ..context(&f.desk) };
    let session = local(async {
        tokio::select! {
            biased;
            () = control.cancelled() => {}
            _ = run(&f.api, "gemini-4-live", &quiet_mic, &ctx) => panic!("the session ended by itself"),
        }
    });
    let taking_over = async {
        sleep(Duration::from_millis(50)).await;
        control.revoke();
    };
    let ended = timeout(Duration::from_secs(1), async { tokio::join!(session, taking_over) }).await;
    assert!(ended.is_ok());
}
