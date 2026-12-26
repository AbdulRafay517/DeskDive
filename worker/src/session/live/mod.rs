//! The live backend: one Gemini Live session that hears, sees and calls tools at the same time.

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::convert::Infallible;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::time::{sleep, Instant};

use crate::desktop::capture::Frame;
use crate::model::sdk::{Kind, LiveApi, SdkError};
use crate::session::agent::caption_ms;
use crate::session::control::{Blocked, SessionError, SessionResult};
use crate::session::{declarations, escaped_twice, frame_loop, instruction, EscapedTwice};
use crate::session::dispatch::{dispatch, ToolContext};
use crate::support::log;
use crate::tools::registry::{has_error, label_unchanged, only_observes, patience_ms, shows_on_screen, CHANGED_CELLS, STILL_MS};
use crate::voice::ear::{EarError, OpenMic};

const LOG: &str = "desksurf.session";
const POLL_PERIOD: Duration = Duration::from_millis(50);
const MAX_RECONNECTS: usize = 5;
const RECONNECT_WINDOW: Duration = Duration::from_secs(60);
const SETTLE_MS: u32 = 700; // longest wait for an action to show its result before the model sees the screen
const WATCH_WINDOW: Duration = Duration::from_secs(30); // cold app launches can take 20 s+
const WATCH_POLL: Duration = Duration::from_secs(1);
const MAX_WAKES: u32 = 3; // per user request
// Measured on gemini-4-live: turn_complete arrives with every tool call, not when the model is finished, and the next
// step follows the tool result 3-10 s later. A wake inside that gap interrupts the step and restarts it.
const QUIET: Duration = Duration::from_secs(10);
const WAKE_NOTE: &str = "[screen changed. If the task is unfinished, continue it; otherwise say nothing]";
const CONTINUE_NOTE: &str = "[The latest tool result included a next step. Check the result and the user's latest request. \
    If that step is still needed and authorized, continue from the result. Otherwise say nothing.]";
const INTERRUPTED_NOTE: &str =
    "[connection dropped mid-action; unfinished actions were abandoned \u{2014} check the screen before continuing]";

/// Why a connection to the model ended.
#[derive(Debug, PartialEq)]
enum Ended {
    ByUser,
    /// It dropped, or the server is about to close it. Holds the kind of error for the log.
    Dropped(String),
    Failed(SessionError),
}

impl From<SdkError> for Ended {
    fn from(error: SdkError) -> Self {
        match error.kind {
            Kind::Runtime => Self::Failed(error.into()),
            Kind::Connection | Kind::Api => Self::Dropped(error.origin),
        }
    }
}

impl From<Blocked> for Ended {
    fn from(blocked: Blocked) -> Self {
        Self::Failed(blocked.into())
    }
}

/// A tool call from the model.
#[derive(Debug, PartialEq)]
struct FunctionCall {
    id: String,
    name: String,
    args: Value,
}

impl FunctionCall {
    fn new(call: &Value) -> Self {
        let text = |name: &str| call[name].as_str().unwrap_or_default().to_owned();
        let args = call.get("args").filter(|args| args.is_object()).cloned().unwrap_or_else(|| json!({}));
        Self { id: text("id"), name: text("name"), args }
    }

    /// The step the model said it would take after this one.
    fn next_step(&self) -> &str {
        if matches!(self.name.as_str(), "run_powershell" | "launch_app") {
            self.args["next_step"].as_str().unwrap_or_default().trim()
        } else {
            ""
        }
    }
}

struct Turn {
    caption: String,
    used_tools: bool, // acted since the user last spoke, or was still acting when they spoke
    // Screen watch: a model turn that acted and then ended is woken once the screen settles into something new, because
    // new video frames alone never give the model a turn.
    watch_until: Option<Instant>,
    watch_baseline: Option<Frame>,
    watch_geometry_revision: u32,
    wakes_left: u32,
    active_at: Option<Instant>, // last message from the server
}

impl Default for Turn {
    fn default() -> Self {
        Self {
            caption: String::new(),
            used_tools: false,
            watch_until: None,
            watch_baseline: None,
            watch_geometry_revision: 0,
            wakes_left: MAX_WAKES,
            active_at: None,
        }
    }
}

/// Calls that run one at a time, in the order the model sent them.
#[derive(Default)]
struct Lane {
    queue: RefCell<VecDeque<Rc<FunctionCall>>>,
    queued: Notify,
    running: RefCell<Option<Rc<FunctionCall>>>,
}

impl Lane {
    fn put(&self, call: Rc<FunctionCall>) {
        self.queue.borrow_mut().push_back(call);
        self.queued.notify_one();
    }

    /// The next call, which counts as running from here on.
    async fn next(&self) -> Rc<FunctionCall> {
        loop {
            let next = self.queue.borrow_mut().pop_front();
            if let Some(call) = next {
                *self.running.borrow_mut() = Some(call.clone());
                return call;
            }
            self.queued.notified().await;
        }
    }

    fn busy(&self) -> bool {
        self.running.borrow().is_some() || !self.queue.borrow().is_empty()
    }

    fn runs(&self, name: &str) -> bool {
        self.running.borrow().as_ref().is_some_and(|call| call.name == name)
    }
}

#[derive(Default)]
struct Tools {
    // Calls that act on the desktop have one lane, calls that only observe another. Measured on gemini-4-live: asked
    // about the screen while a 12 s command ran, the model called look to answer; in the acting lane that look, and the
    // answer with it, waited for the command to finish.
    acting: Lane,
    observing: Lane,
    cancelled: RefCell<HashSet<String>>,
    replied_at: Cell<Option<Instant>>, // last tool result sent
    continuation_call: RefCell<Option<Rc<FunctionCall>>>,
    continuation_ready: Cell<bool>,
    continuation_used: Cell<bool>, // one recovery wake per user request
}

impl Tools {
    fn busy(&self) -> bool {
        self.acting.busy() || self.observing.busy()
    }

    fn is_cancelled(&self, call: &FunctionCall) -> bool {
        self.cancelled.borrow().contains(&call.id)
    }

    fn continues(&self, call: &Rc<FunctionCall>) -> bool {
        self.continuation_call.borrow().as_ref().is_some_and(|waiting| Rc::ptr_eq(waiting, call))
    }
}

/// What one connection needs.
struct Connection<'a> {
    api: &'a dyn LiveApi,
    ctx: &'a ToolContext,
    turn: RefCell<Turn>,
    tools: Tools,
    resume: &'a RefCell<Option<String>>, // continues the conversation on another connection
}

fn within(since: Option<Instant>, limit: Duration) -> bool {
    since.is_some_and(|since| since.elapsed() < limit)
}

/// Tool arguments for the log. Typed text can be a password; only its length is logged.
fn loggable(args: &Value) -> Value {
    let mut args = args.clone();
    if let Some(text) = args.get_mut("text") {
        let length = text.as_str().map_or_else(|| text.to_string().chars().count(), |text| text.chars().count());
        *text = format!("<{length} chars>").into();
    }
    args
}

/// When the model gets to hear a result. None for a blocking call: it is waiting for this result and nothing else.
fn scheduling(name: &str, result: &Value, ctx: &ToolContext) -> Option<&'static str> {
    if !ctx.runs_in_background(name) {
        return None;
    }
    // A wait the model replaced with a newer action is only recorded. That action's result gives the model its turn; a
    // second, competing one must not start.
    // Any other result must give the model a turn, or the task stops here. WHEN_IDLE and not INTERRUPT: the only thing
    // the model can be doing while a background call runs is answering the user, and a result must not cut that off.
    Some(if result.get("interrupted").is_some() { "SILENT" } else { "WHEN_IDLE" })
}

fn config(handle: Option<&str>, ctx: &ToolContext) -> Value {
    // Stated for every tool: which behavior an undeclared function gets differs between Live models.
    let declared = declarations(ctx).into_iter().map(|mut declaration| {
        let slow = ctx.runs_in_background(declaration["name"].as_str().unwrap_or_default());
        declaration["behavior"] = if slow { "NON_BLOCKING" } else { "BLOCKING" }.into();
        declaration
    });
    json!({
        "response_modalities": ["AUDIO"],
        "system_instruction": instruction(ctx, false),
        "tools": [{"function_declarations": declared.collect::<Vec<_>>()}],
        "context_window_compression": {"sliding_window": {}},
        "session_resumption": handle.map_or_else(|| json!({}), |handle| json!({"handle": handle})),
        "input_audio_transcription": {},
        "output_audio_transcription": {},
    })
}

impl<'a> Connection<'a> {
    fn new(api: &'a dyn LiveApi, ctx: &'a ToolContext, resume: &'a RefCell<Option<String>>) -> Self {
        Self { api, ctx, turn: RefCell::default(), tools: Tools::default(), resume }
    }

    // Live models only answer in audio; the audio is dropped and its transcript is shown as a caption instead.
    fn handle_content(&self, content: &Value) {
        let (ctx, tools) = (self.ctx, &self.tools);
        let transcript = |name: &str| content[name]["text"].as_str().filter(|text| !text.is_empty());
        let is_set = |name: &str| content[name] == true;
        let mut turn = self.turn.borrow_mut();
        if let Some(heard) = transcript("input_transcription") {
            ctx.report("thinking");
            log::info(LOG, "user", json!({"text": heard}));
            turn.watch_until = None;
            turn.wakes_left = MAX_WAKES;
            *tools.continuation_call.borrow_mut() = None;
            tools.continuation_used.set(false);
            // Measured on gemini-4-live: speech cancels a pending blocking call (tool_call_cancellation), but a
            // non-blocking one keeps running and the model answers beside it. That call's result still belongs to the
            // task, so the task counts as acted on and the screen watch can arm after the spoken reply.
            turn.used_tools = tools.busy();
        }
        // Speaking does not stop the watch: a model that says "opening Spotify" and stops still needs waking.
        if let Some(chunk) = transcript("output_transcription") {
            turn.caption += chunk;
            log::info(LOG, "model", json!({"text": chunk}));
            if !tools.acting.runs("request_confirmation") { // the prompt owns the caption until the user decides
                ctx.overlay.text(turn.caption.trim(), caption_ms(&turn.caption), "reply");
            }
        }
        let (done, interrupted) = (is_set("turn_complete"), is_set("interrupted"));
        if done && turn.used_tools && turn.wakes_left > 0 {
            if let Some(frame) = ctx.frame() {
                turn.watch_until = Some(Instant::now() + WATCH_WINDOW);
                turn.watch_baseline = Some(frame);
                turn.watch_geometry_revision = ctx.geometry_revision();
            }
        }
        if interrupted {
            log::info(LOG, "model interrupted", json!({}));
            *tools.continuation_call.borrow_mut() = None;
        }
        if interrupted || done {
            ctx.report("listening");
            turn.caption.clear();
        }
    }

    fn cancel_calls(&self, ids: &[String]) {
        let (desk, tools) = (&self.ctx.desk, &self.tools);
        tools.cancelled.borrow_mut().extend(ids.iter().cloned());
        let among = |call: &RefCell<Option<Rc<FunctionCall>>>| call.borrow().as_ref().is_some_and(|call| ids.contains(&call.id));
        if among(&tools.continuation_call) {
            *tools.continuation_call.borrow_mut() = None;
        }
        if among(&tools.acting.running) || among(&tools.observing.running) {
            // The running actions that can still be stopped: a named click that is looking for its target, a pending
            // confirmation and a wait.
            desk.cancel_tool(among(&tools.acting.running) && tools.acting.runs("click_named"));
            desk.cancel_decision();
        }
        let mut sorted = ids.to_vec();
        sorted.sort();
        log::info(LOG, "tool calls cancelled", json!({"ids": sorted}));
    }

    fn enqueue(&self, call: FunctionCall) {
        let call = Rc::new(call);
        if only_observes(&call.name) {
            return self.tools.observing.put(call);
        }
        if !matches!(call.name.as_str(), "show_text" | "point_at") {
            let continues = !call.next_step().is_empty();
            *self.tools.continuation_call.borrow_mut() = continues.then(|| call.clone());
            self.tools.continuation_ready.set(false);
        }
        self.tools.acting.put(call);
        // A wait still running when the model sends its next action would hold that action back for up to 10 s; the
        // model has moved on, so the wait ends now.
        self.ctx.desk.cancel_tool(false);
    }

    fn handle_message(&self, message: &Value) -> Result<(), Ended> {
        let update = &message["session_resumption_update"];
        if let (true, Some(handle)) = (update["resumable"] == true, update["new_handle"].as_str()) {
            if !handle.is_empty() {
                *self.resume.borrow_mut() = Some(handle.into());
            }
        }
        if let Some(go_away) = message.get("go_away") {
            log::info(LOG, "go_away received", json!({"time_left": go_away["time_left"]}));
            return Err(Ended::Dropped("_Reconnect".into()));
        }
        let (tool_call, content) = (message.get("tool_call"), message.get("server_content"));
        if tool_call.is_some() || content.is_some() {
            self.turn.borrow_mut().active_at = Some(Instant::now());
        }
        if let Some(tool_call) = tool_call {
            {
                let mut turn = self.turn.borrow_mut();
                turn.used_tools = true;
                turn.watch_until = None;
            }
            for call in tool_call["function_calls"].as_array().into_iter().flatten() {
                self.enqueue(FunctionCall::new(call));
            }
        }
        if let Some(cancellation) = message.get("tool_call_cancellation") {
            let ids = cancellation["ids"].as_array().into_iter().flatten();
            self.cancel_calls(&ids.filter_map(|id| id.as_str().map(Into::into)).collect::<Vec<_>>());
        }
        if let Some(content) = content {
            self.handle_content(content);
        }
        Ok(())
    }

    async fn receive_loop(&self) -> Result<Infallible, Ended> {
        loop {
            let message = self.api.recv().await?;
            self.handle_message(&serde_json::from_str(&message).unwrap_or_default())?; // written by our own wrapper
        }
    }

    /// Wakes the model when it has stopped although there is something left to do.
    async fn watch_loop(&self) -> Result<Infallible, Ended> {
        let mut previous: Option<Frame> = None;
        loop {
            sleep(WATCH_POLL).await;
            if let Some(note) = self.look_for_a_reason_to_wake(&mut previous) {
                self.api.say(note.into()).await?;
            }
        }
    }

    fn look_for_a_reason_to_wake(&self, previous: &mut Option<Frame>) -> Option<&'static str> {
        let (ctx, tools) = (self.ctx, &self.tools);
        let mut turn = self.turn.borrow_mut();
        let baseline = turn.watch_baseline.clone();
        if turn.watch_geometry_revision != ctx.geometry_revision() {
            turn.watch_until = None;
            turn.watch_baseline = None;
            *previous = None;
        }
        let working = tools.busy() || within(turn.active_at, QUIET) || within(tools.replied_at.get(), QUIET);
        let step_left = tools.continuation_call.borrow().is_some() && tools.continuation_ready.get();
        if !working && step_left && !tools.continuation_used.get() {
            // The model can narrate a partial result, or stay silent, and leave the declared next step pending.
            tools.continuation_used.set(true);
            turn.watch_until = None;
            log::info(LOG, "tool continuation stalled; waking the model", json!({}));
            return Some(CONTINUE_NOTE);
        }
        let watching = turn.watch_until.is_some_and(|until| Instant::now() <= until);
        let (Some(current), Some(baseline), true) = (ctx.frame(), baseline, watching && !working) else {
            *previous = None;
            return None;
        };
        let changed = current.changed_cells(&baseline) > CHANGED_CELLS;
        // Wake only once the change has settled, not mid splash screen; steady motion (video) never settles.
        let settled = previous.as_ref().is_some_and(|previous| current.changed_cells(previous) <= CHANGED_CELLS);
        *previous = Some(current);
        if !(changed && settled) {
            return None;
        }
        turn.watch_until = None;
        turn.wakes_left -= 1;
        log::info(LOG, "screen settled after the model stopped; waking it", json!({"wakes_left": turn.wakes_left}));
        Some(WAKE_NOTE)
    }

    async fn capture(&self, when: &str) -> Result<Option<Frame>, Blocked> {
        Ok(self.ctx.on_desk(|desk| desk.capture_frame()).await?.map_err(|error| {
            log::warning(LOG, &format!("frame capture {when} tool failed"), json!({"exc": error}));
        }).ok())
    }

    /// The screen just before a call that may change it. None for a call that cannot: its result has nothing to wait for.
    async fn screen_before(&self, name: &str) -> Result<Option<Frame>, Blocked> {
        if !shows_on_screen(name) && name != "run_powershell" {
            return Ok(None);
        }
        self.capture("before").await
    }

    /// The screen once it has reacted to a call and held still.
    async fn screen_after(&self, before: Option<Frame>, sent_ms: f64, patience_ms: u32) -> Result<Option<Frame>, Blocked> {
        // Measured on gemini-4-live: frames streamed while a call is pending do reach the model, but at one frame a
        // second the newest can predate the action. This one is taken after the action has settled, so the model judges
        // the step from its result and not from the screen as it was before.
        let frame = match before {
            None => self.capture("after").await?,
            Some(before) => {
                let settle = move |desk: &dyn crate::tools::desk::Desk| desk.await_screen(sent_ms, &before, STILL_MS, SETTLE_MS, patience_ms);
                self.ctx.on_desk(settle).await?.map(|(frame, _)| frame).map_err(|error| {
                    log::warning(LOG, "frame capture after tool failed", json!({"exc": error}));
                }).ok()
            }
        };
        if let Some(frame) = &frame {
            self.ctx.update_frame(frame);
        }
        Ok(frame)
    }

    /// Holds a look back until the action it was sent along with has shown. A long-running call does not hold it.
    async fn let_action_show(&self, lane: &Lane) {
        let acting = &self.tools.acting;
        while std::ptr::eq(lane, &self.tools.observing) && acting.busy() {
            if acting.running.borrow().as_ref().is_some_and(|running| self.ctx.runs_in_background(&running.name)) {
                return;
            }
            sleep(POLL_PERIOD).await;
        }
    }

    async fn tool_worker(&self, lane: &Lane) -> Result<Infallible, Ended> {
        loop {
            let call = lane.next().await;
            self.run_call(&call, lane).await?;
            *lane.running.borrow_mut() = None;
        }
    }

    async fn run_call(&self, call: &Rc<FunctionCall>, lane: &Lane) -> Result<(), Ended> {
        let (ctx, tools, name) = (self.ctx, &self.tools, call.name.as_str());
        let before = self.screen_before(name).await?;
        if tools.is_cancelled(call) {
            log::info(LOG, "tool call skipped: cancelled", json!({"tool": name}));
            return Ok(());
        }
        let (started, sent_ms) = (Instant::now(), ctx.desk.now_ms());
        let result = dispatch(name, call.args.clone(), ctx).await;
        log::info(LOG, "tool call", json!({
            "tool": name,
            "tool_args": loggable(&call.args),
            "error": result.get("error"),
            "approved": result.get("approved"),
            "ran_ms": (started.elapsed().as_secs_f64() * 1000.0).round_ties_even() as u64,
        }));
        if tools.is_cancelled(call) {
            return Ok(());
        }
        self.let_action_show(lane).await;
        let after = self.screen_after(before.clone(), sent_ms, patience_ms(name, &result)).await?;
        if tools.is_cancelled(call) {
            return Ok(());
        }
        let mut result = match &after {
            Some(after) => label_unchanged(name, result, before.as_ref(), after),
            None => result,
        };
        if tools.continues(call) {
            result["next_step"] = call.next_step().into();
        }
        let scheduling = scheduling(name, &result, ctx);
        let mut response = json!({"id": call.id, "name": name, "response": result});
        if let Some(scheduling) = scheduling {
            response["scheduling"] = scheduling.into();
        }
        let jpeg = after.map(|frame| frame.jpeg().to_vec());
        self.api.send_tool_response(response.to_string(), jpeg).await?;
        tools.replied_at.set(Some(Instant::now()));
        if tools.continues(call) {
            let blocked = has_error(&result) && result["error"] == "blocked";
            tools.continuation_ready.set(scheduling == Some("WHEN_IDLE") && !blocked);
        }
        Ok(())
    }

    async fn mic_loop(&self, open_mic: OpenMic<'_>) -> Result<Infallible, Ended> {
        let lost = |error| Ended::Failed(EarError::Mic(error).into());
        let mut mic = open_mic().await.map_err(lost)?;
        loop {
            self.api.send_audio(mic.next().await.map_err(lost)?).await?;
        }
    }

    async fn run(&self, model: &str, open_mic: OpenMic<'_>, interrupted: bool) -> Ended {
        let resumed = self.resume.borrow().clone();
        let settings = config(resumed.as_deref(), self.ctx).to_string();
        if let Err(error) = self.api.connect(model.into(), settings).await {
            return error.into();
        }
        self.ctx.report("listening");
        log::info(LOG, "connected", json!({"model": model, "resumed": resumed.is_some()}));
        // The resume handle is never issued mid-function-call, so abandoned call ids are unknown to the resumed session;
        // a response for them would be rejected. Tell the model in a note instead.
        if interrupted {
            if let Err(error) = self.api.say(INTERRUPTED_NOTE.into()).await {
                return error.into();
            }
        }
        let send_frame = async |frame: &Frame| self.api.send_frame(frame.jpeg().to_vec()).await.map_err(Ended::from);
        let ended: Result<Infallible, Ended> = tokio::select! {
            biased;
            EscapedTwice = escaped_twice(&*self.ctx.desk) => Err(Ended::ByUser),
            ended = self.receive_loop() => ended,
            ended = self.mic_loop(open_mic) => ended,
            ended = frame_loop(self.ctx, send_frame) => ended,
            ended = self.watch_loop() => ended,
            ended = self.tool_worker(&self.tools.acting) => ended,
            ended = self.tool_worker(&self.tools.observing) => ended,
        };
        match ended {
            Err(ended) => ended,
        }
    }
}

/// Runs a live session, connecting again whenever it drops, until the user ends it.
pub async fn run(api: &dyn LiveApi, model: &str, open_mic: OpenMic<'_>, ctx: &ToolContext) -> SessionResult {
    let resume = RefCell::default();
    let mut attempts: Vec<Instant> = Vec::new();
    let mut interrupted = false;
    loop {
        let connection = Connection::new(api, ctx, &resume);
        let ended = connection.run(model, open_mic, interrupted).await;
        let _ = api.disconnect().await; // it may be gone already
        interrupted = connection.tools.busy();
        if let Ended::Dropped(error_type) = &ended {
            log::warning(LOG, "session ended, reconnecting", json!({"error_type": error_type}));
        }
        ctx.desk.cancel_decision();
        ctx.overlay.clear();
        match ended {
            Ended::ByUser => return Ok(()),
            Ended::Failed(error) => return Err(error),
            Ended::Dropped(_) => {}
        }
        attempts.retain(|attempt| attempt.elapsed() < RECONNECT_WINDOW);
        if attempts.len() >= MAX_RECONNECTS {
            log::error(LOG, "giving up: too many reconnects", json!({"attempts": attempts.len()}));
            return Err(SessionError::failed("RuntimeError", "desktop session exited"));
        }
        attempts.push(Instant::now());
        ctx.report("reconnecting");
        sleep(Duration::from_secs(attempts.len() as u64 - 1)).await;
    }
}

#[cfg(test)]
mod tests;
