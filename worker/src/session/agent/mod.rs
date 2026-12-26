//! The standard backend's agent: it keeps working while the user talks.
//!
//! A model without a live API answers one request at a time, so DeskSurf makes the conversation continuous. Listening,
//! screen capture and acting all run at once. Each clause the user finishes joins the very next model request, whether
//! the agent is idle or halfway through a task. Speech does not pause the work. The user can add to a task or redirect
//! it mid-flight. A correction ("no, ...", "wait, ...") cuts the current step short so it is handled at once. A bare
//! "stop" ends the task.
//!
//! Actions start as soon as the model has written them, while the rest of its reply is still arriving.
//!
//! An idle agent also starts on the first words of a request, before the user has finished it, once they mention an
//! app. Until then it may only open an app, and only once the app's name is complete. Every other action is held, and
//! runs only if the finished request turns out to be exactly what the model had heard.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};
use tokio::time::{timeout, Instant};

use crate::desktop::capture::Frame;
use crate::model::{Brain, Call, Heard, ModelError, Outcome};
use crate::session::control::Blocked;
use crate::session::dispatch::{dispatch, ToolContext};
use crate::support::log;
use crate::tools::registry::{has_error, label_unchanged, only_observes, patience_ms, shows_on_screen, CHANGED_CELLS, STILL_MS};

const LOG: &str = "desksurf.agent";
const MAX_STEPS: u32 = 30; // per instruction; anything the user says resets the count
const SETTLE: Duration = Duration::from_millis(700); // longest wait for a click, key press or typed text to show its result before the model sees the screen
const STALE_RECHECKS: u32 = 1; // in a row; after that the agent acts anyway, or a playing video would keep it from ever acting
const STALE_REASON: &str = "screen changed since you looked";
const NOTICE_MS: u64 = 4000;
const CAPTION_BASE_MS: u64 = 4000;
const CAPTION_MS_PER_CHAR: u64 = 50;
const CAPTION_MAX_MS: u64 = 15000;
const WHILE_WORKING: &str = "[said while you were working] ";
const STILL_SPEAKING: &str = "[still speaking] ";
const WHOLE_REQUEST: &str = "[whole request] ";
const FINISHED: &str = "[the user has finished: that was the whole request]";
const EARLY_WORDS: usize = 2; // enough to name an app: "open notepad"
const EARLY_MORE_WORDS: usize = 3; // how many more to wait for when the first ones led to nothing
const SPEECH_LOST: Duration = Duration::from_secs(3); // nothing more heard for this long: the rest of the request is not coming

fn phrase(pattern: &str) -> Regex {
    Regex::new(&format!("(?i){pattern}")).expect("the pattern is a constant")
}

// The whole utterance is a stop while busy: end the task and do not ask the model anything.
static STOP: LazyLock<Regex> = LazyLock::new(|| {
    phrase(r"^\W*(stop|cancel|never ?mind|hold on|that's enough)((\s+|\W+)(it|that|now|please|there))*\W*$")
});
// Leads with a correction while busy: cut the step in flight short, then let the model handle what was said.
static CORRECTION: LazyLock<Regex> =
    LazyLock::new(|| phrase(r"^\W*(no|nope|stop|wait|cancel|hold on|actually|not that|wrong)\b"));
static WORD: LazyLock<Regex> = LazyLock::new(|| phrase(r"\w+"));

/// How long a caption stays up.
pub fn caption_ms(text: &str) -> u64 {
    (CAPTION_BASE_MS + CAPTION_MS_PER_CHAR * text.chars().count() as u64).min(CAPTION_MAX_MS)
}

fn millis_since(started: Instant) -> u64 {
    (started.elapsed().as_secs_f64() * 1000.0).round_ties_even() as u64
}

/// Whether the screen just before a call matters: to check it is still current, or to see what the call changed.
fn needs_screen_before(name: &str) -> bool {
    !only_observes(name) && !matches!(name, "wait" | "run_powershell")
}

/// Whether a call depends on the screen the model saw when it made it.
fn screen_bound(name: &str) -> bool {
    // The others name their target: right whatever is on the screen.
    needs_screen_before(name) && !matches!(name, "launch_app" | "focus_window" | "close_window")
}

fn words(text: &str) -> Vec<String> {
    let text = text.to_lowercase();
    WORD.find_iter(&text).map(|word| word.as_str().to_owned()).collect()
}

/// Whether any word said is part of an app's name. Before a request is finished only an app can be opened.
fn mentions_app(said: &str, app_names: &[String]) -> bool {
    // ponytail: any shared word counts ("help" matches "Get Help"); a false match only costs the request it used to.
    let said: HashSet<String> = words(said).into_iter().collect();
    app_names.iter().any(|name| words(name).iter().any(|word| said.contains(word)))
}

/// Whether the user has finished naming the app: "Visual Studio" may still become "Visual Studio Code".
fn named_in_full(name: &str, said: &str, app_names: &[String], finished: bool) -> bool {
    let said = words(said);
    let Some(last) = words(name).pop() else { return false };
    let Some(at) = said.iter().position(|word| *word == last) else { return false };
    let Some(following) = said.get(at + 1) else { return finished };
    let longer = format!(" {last} {following} ");
    !app_names.iter().any(|app| format!(" {} ", words(app).join(" ")).contains(&longer))
}

fn is_rate_limit(error: &ModelError) -> bool {
    error.status_code == Some(429) || error.code.as_deref() == Some("429")
}

/// The last action that can show on screen: the screen just before it, when it was sent, and when it has had long
/// enough to show. Calls that show nothing leave this alone, so the action before them is still awaited.
#[derive(Clone)]
struct Awaited {
    before: Option<Frame>,
    sent_ms: f64,
    ready_at: Instant,
    patience_ms: u32,
}

pub struct Agent {
    brain: Rc<dyn Brain>,
    ctx: Rc<ToolContext>,
    inbox: RefCell<Vec<Heard>>,
    notes: RefCell<Vec<String>>,
    wake: Notify,
    thinking: RefCell<Option<Rc<Notify>>>, // cuts the request in flight short
    acting: RefCell<Option<String>>,
    working: Cell<bool>, // a task is under way: the last reply called a tool
    halt: Cell<bool>,
    seen: RefCell<Option<Frame>>, // the frame the model last saw; coordinates refer to it
    stale_left: Cell<u32>,
    hearing: RefCell<String>, // the words so far of what the user is saying now
    speech: Notify, // more words, or the finished request
    early: RefCell<Option<String>>, // the words being acted on before the user has finished
    early_matched: Cell<bool>, // they turned out to be the whole request
    early_words: Cell<usize>, // how many words the last early start had
    early_acted: Cell<bool>, // an early start did something, so the next one waits for a full sentence
    heard_early: Cell<bool>, // the model has seen the first words of the coming request
    replies: Option<mpsc::UnboundedSender<String>>, // gets everything the user is told
}

impl Agent {
    pub fn new(brain: Rc<dyn Brain>, ctx: Rc<ToolContext>) -> Self {
        Self {
            brain,
            ctx,
            inbox: RefCell::default(),
            notes: RefCell::default(),
            wake: Notify::new(),
            thinking: RefCell::default(),
            acting: RefCell::default(),
            working: Cell::new(false),
            halt: Cell::new(false),
            seen: RefCell::default(),
            stale_left: Cell::new(STALE_RECHECKS),
            hearing: RefCell::default(),
            speech: Notify::new(),
            early: RefCell::default(),
            early_matched: Cell::new(false),
            early_words: Cell::new(0),
            early_acted: Cell::new(false),
            heard_early: Cell::new(false),
            replies: None,
        }
    }

    /// Also hands over everything the agent tells the user.
    pub fn telling(self, replies: mpsc::UnboundedSender<String>) -> Self {
        Self { replies: Some(replies), ..self }
    }

    fn tell(&self, text: &str) {
        if let Some(replies) = &self.replies {
            let _ = replies.send(text.into()); // nobody listens any more once the session ends
        }
    }

    /// Something the model should know along with what the user says next.
    pub fn note(&self, text: &str) {
        self.notes.borrow_mut().push(text.into());
    }

    pub fn busy(&self) -> bool {
        self.working.get() || self.thinking.borrow().is_some() || self.acting.borrow().is_some()
    }

    fn notice(&self, text: &str) {
        self.ctx.overlay.text(text, NOTICE_MS, "notice");
        self.tell(text);
    }

    /// The words so far, while the user is still speaking.
    pub fn hearing(&self, words: &str) {
        *self.hearing.borrow_mut() = words.into();
        self.speech.notify_one();
        if !self.busy() && self.can_start_early() {
            self.wake.notify_one();
        }
    }

    fn can_start_early(&self) -> bool {
        let hearing = self.hearing.borrow();
        let (count, last) = (hearing.split_whitespace().count(), self.early_words.get());
        if hearing.ends_with(['.', '?', '!']) {
            return count > last;
        }
        let enough = count >= if last > 0 { last + EARLY_MORE_WORDS } else { EARLY_WORDS };
        enough && !self.early_acted.get() && mentions_app(&hearing, &self.ctx.app_names)
    }

    /// One finished stretch of speech.
    pub fn heard(&self, heard: Heard) {
        let text = heard.text.clone().unwrap_or_default();
        self.hearing.borrow_mut().clear();
        self.early_words.set(0);
        self.early_acted.set(false);
        self.speech.notify_one();
        if self.early.borrow().is_some() && !self.early_matched.get() && self.inbox.borrow().is_empty() {
            // The rest of the request being acted on, so not an instruction to stop or change it.
        } else if self.busy() && STOP.is_match(&text) {
            log::info(LOG, "stopped by the user", json!({}));
            self.interrupt();
            self.halt.set(true);
            self.notice("Stopped.");
        } else if self.busy() && CORRECTION.is_match(&text) {
            self.interrupt();
        } else if self.acting.borrow().as_deref() == Some("wait") {
            self.ctx.desk.cancel_tool(false); // waiting is never worth delaying what the user just said
        }
        self.inbox.borrow_mut().push(heard);
        self.wake.notify_one();
    }

    fn interrupt(&self) {
        if let Some(thinking) = &*self.thinking.borrow() {
            thinking.notify_one();
        }
        if self.acting.borrow().is_some() {
            self.ctx.desk.cancel_tool(true);
            self.ctx.desk.cancel_decision();
            self.ctx.overlay.clear();
        }
    }

    /// Works through what the user says until the session ends. Returns only when control has been taken back.
    pub async fn run(&self) -> Blocked {
        match self.work().await {
            Err(blocked) => blocked,
        }
    }

    async fn work(&self) -> Result<std::convert::Infallible, Blocked> {
        let mut pending: Vec<Outcome> = Vec::new();
        let mut steps = 0;
        loop {
            if pending.is_empty() && self.inbox.borrow().is_empty() && self.notes.borrow().is_empty() {
                if self.can_start_early() {
                    pending = self.start_early().await?;
                    continue;
                }
                self.ctx.report("listening");
                self.wake.notified().await;
                continue;
            }
            // Tool results carry the screenshot taken after the action; a request needs one of its own.
            let jpeg = if pending.is_empty() { self.look_again().await? } else { None };
            let (heard, notes) = (self.inbox.take(), self.notes.take());
            if !pending.is_empty() {
                self.brain.results(std::mem::take(&mut pending));
            }
            if !heard.is_empty() || !notes.is_empty() {
                if !heard.is_empty() {
                    steps = 0;
                }
                self.brain.hear(&self.introduce(heard), &notes, jpeg.as_deref());
            }
            if self.halt.take() {
                self.working.set(false);
                continue;
            }
            if steps >= MAX_STEPS {
                self.working.set(false);
                self.notice(&format!("Paused after {steps} steps. Speak to continue."));
                continue;
            }
            pending = self.step().await?;
            steps += u32::from(!pending.is_empty());
        }
    }

    /// Tells the model how what was said relates to what it is doing.
    fn introduce(&self, mut heard: Vec<Heard>) -> Vec<Heard> {
        if self.working.get() {
            for text in heard.iter_mut().filter_map(|heard| heard.text.as_mut()).filter(|text| !text.is_empty()) {
                text.insert_str(0, WHILE_WORKING);
            }
        } else if let Some(first) = heard.first_mut().filter(|_| self.heard_early.get()) {
            *first = Heard::text(format!("{WHOLE_REQUEST}{}", first.text.as_deref().unwrap_or_default()));
            self.heard_early.set(false);
        }
        heard
    }

    /// Acts on the words so far. Returns results only if they were the whole request, so that the task goes on.
    async fn start_early(&self) -> Result<Vec<Outcome>, Blocked> {
        let so_far = self.hearing.borrow().clone();
        self.early_words.set(so_far.split_whitespace().count());
        *self.early.borrow_mut() = Some(so_far.clone());
        self.early_matched.set(false);
        self.heard_early.set(true);
        log::info(LOG, "early start", json!({"words": self.early_words.get()}));
        let jpeg = self.look_again().await?;
        self.brain.hear(&[Heard::text(format!("{STILL_SPEAKING}{so_far}"))], &[], jpeg.as_deref());
        let outcomes = self.step().await;
        *self.early.borrow_mut() = None;
        let outcomes = outcomes?;
        log::info(LOG, "early end", json!({"calls": outcomes.len(), "matched": self.early_matched.get()}));
        if self.early_matched.get() {
            self.heard_early.set(false);
            self.notes.borrow_mut().push(FINISHED.into());
            return Ok(outcomes);
        }
        self.working.set(false);
        self.early_acted.set(!outcomes.is_empty() && self.inbox.borrow().is_empty());
        if !outcomes.is_empty() {
            self.brain.results(outcomes);
        }
        Ok(Vec::new())
    }

    /// Holds a call made early until it is safe to run, or until it is clear that it should not.
    async fn allowed_now(&self, call: &Call) -> bool {
        loop {
            if let Some(allowed) = self.judge_early(call) {
                return allowed;
            }
            if timeout(SPEECH_LOST, self.speech.notified()).await.is_err() {
                return false;
            }
        }
    }

    /// Whether a call may run, or None while that depends on what the user says next.
    fn judge_early(&self, call: &Call) -> Option<bool> {
        let early = self.early.borrow();
        let Some(early) = early.as_ref().filter(|_| !self.early_matched.get()) else { return Some(true) };
        let mut inbox = self.inbox.borrow_mut();
        let finished = !inbox.is_empty();
        let said = match inbox.first() {
            Some(heard) => heard.text.clone().unwrap_or_default(),
            None => self.hearing.borrow().clone(),
        };
        if finished && words(&said) == words(early) {
            inbox.remove(0);
            self.early_matched.set(true);
            return Some(true);
        }
        let app = call.args["name"].as_str().unwrap_or_default();
        if call.name == "launch_app" && named_in_full(app, &said, &self.ctx.app_names, finished) {
            return Some(true);
        }
        finished.then_some(false)
    }

    async fn step(&self) -> Result<Vec<Outcome>, Blocked> {
        let started = Instant::now();
        let (calls, queue) = mpsc::unbounded_channel();
        let (finished, outcomes) = tokio::join!(self.think(calls), self.act(queue));
        let outcomes = outcomes?;
        if !outcomes.is_empty() {
            log::info(LOG, "step", json!({
                "calls": outcomes.len(),
                "skipped": outcomes.iter().filter(|outcome| outcome.result["error"] == "skipped").count(),
                "total_ms": millis_since(started),
            }));
        } else if finished {
            self.working.set(false);
        }
        Ok(outcomes)
    }

    /// Queues the model's calls as they arrive, then closes the queue. False if the user cut the request short.
    async fn think(&self, calls: mpsc::UnboundedSender<Call>) -> bool {
        let handed_over = Cell::new(false);
        let on_call = |call: Call| {
            handed_over.set(true);
            let _ = calls.send(call); // the queue is read until it closes
        };
        let reply = RefCell::new(String::new());
        let on_text = |text: &str| {
            let text = text.trim();
            if !text.is_empty() {
                *reply.borrow_mut() = text.into();
                self.ctx.overlay.text(text, caption_ms(text), "reply");
            }
        };
        self.ctx.report("thinking");
        let cut_short = Rc::new(Notify::new());
        *self.thinking.borrow_mut() = Some(cut_short.clone());
        let result = tokio::select! {
            biased;
            () = cut_short.notified() => None,
            result = self.brain.think(&on_text, &on_call) => Some(result),
        };
        *self.thinking.borrow_mut() = None;
        let Some(result) = result else {
            log::info(LOG, "step cut short by the user", json!({}));
            return false;
        };
        let reply = reply.take();
        if !reply.is_empty() {
            self.tell(&reply);
        }
        if let Err(error) = result {
            log::warning(LOG, "model request failed", json!({"exc": error.message}));
            if !handed_over.get() { // else the task goes on from the results of the calls that did arrive
                self.notice(&match &error.quota {
                    Some(quota) if is_rate_limit(&error) => format!("Model quota exhausted: {quota}."),
                    _ if is_rate_limit(&error) => "Model quota exhausted. Check your plan's rate limits.".into(),
                    _ => "Model request failed. Speak again to continue.".to_owned(),
                });
            }
        }
        true
    }

    fn interrupted_batch(&self) -> Option<String> {
        if self.halt.get() {
            return Some("stopped by user".into());
        }
        let redirects = |heard: &Heard| heard.text.as_deref().is_some_and(|text| CORRECTION.is_match(text));
        self.inbox.borrow().iter().any(redirects).then(|| "redirected by user".into())
    }

    async fn act(&self, mut calls: mpsc::UnboundedReceiver<Call>) -> Result<Vec<Outcome>, Blocked> {
        let mut outcomes: Vec<Outcome> = Vec::new();
        let mut stop_reason: Option<String> = None;
        let mut last_ran: Option<usize> = None; // the outcome of the last call that ran
        let mut acted = false; // whether a call of this step may already have changed the screen
        let mut awaited = Awaited { before: None, sent_ms: 0.0, ready_at: Instant::now(), patience_ms: 0 };
        while let Some(call) = calls.recv().await {
            if outcomes.is_empty() {
                self.working.set(true);
                self.ctx.report("acting");
            }
            let mut current = None;
            if stop_reason.is_none() && !self.allowed_now(&call).await {
                stop_reason = Some("the user had not finished the request".into());
            }
            if stop_reason.is_none() {
                let follows_an_action = last_ran.is_some_and(|last| !only_observes(&outcomes[last].call.name));
                if follows_an_action && !only_observes(&call.name) {
                    self.await_screen(&awaited).await?; // a menu to open, suggestions for the text
                }
                if needs_screen_before(&call.name) {
                    current = self.capture().await?;
                }
                // Checked last: nothing below waits before the action starts, so a "stop" cannot slip in between.
                stop_reason = self.interrupted_batch();
            }
            let mut fresh_jpeg = None;
            let stale = current.as_ref().filter(|frame| stop_reason.is_none() && !acted && self.is_stale(&call.name, frame));
            if let Some(frame) = stale {
                stop_reason = Some(STALE_REASON.into());
                self.stale_left.set(self.stale_left.get() - 1);
                *self.seen.borrow_mut() = Some(frame.clone());
                fresh_jpeg = Some(frame.jpeg().to_vec());
            }
            if let Some(reason) = &stop_reason {
                outcomes.push(Outcome { call, result: json!({"error": "skipped", "reason": reason}), jpeg: fresh_jpeg });
                continue;
            }
            if !only_observes(&call.name) {
                acted = true;
                self.stale_left.set(STALE_RECHECKS);
            }
            if call.name != "wait" && !self.aim_at_what_was_seen() {
                outcomes.push(Outcome { call, result: json!({"error": "screen_geometry_changed"}), jpeg: None });
                stop_reason = Some("screen_geometry_changed".into());
                continue;
            }
            let shows = shows_on_screen(&call.name);
            if shows {
                awaited.before = current.or_else(|| self.seen.borrow().clone());
                awaited.sent_ms = self.ctx.desk.now_ms();
            }
            let result = self.run_call(&call).await;
            let failed = has_error(&result);
            if shows {
                awaited.ready_at = Instant::now() + if failed { Duration::ZERO } else { SETTLE }; // nothing to wait for
                awaited.patience_ms = patience_ms(&call.name, &result);
            }
            stop_reason = if failed {
                Some(format!("earlier tool {} failed", call.name))
            } else if call.name == "request_confirmation" && result["approved"] != true {
                Some("confirmation declined".into())
            } else {
                self.interrupted_batch()
            };
            last_ran = Some(outcomes.len());
            outcomes.push(Outcome { call, result, jpeg: None });
        }
        if let Some(last) = last_ran {
            self.show_result(&mut outcomes[last], &awaited).await?;
        }
        Ok(outcomes)
    }

    /// Makes coordinates refer to the frame the model actually saw. False if the screen's size has changed since.
    fn aim_at_what_was_seen(&self) -> bool {
        let Some(seen) = self.seen.borrow().clone() else { return true };
        if self.ctx.frame().is_some_and(|frame| frame.geometry != seen.geometry) {
            *self.seen.borrow_mut() = None;
            return false;
        }
        self.ctx.update_frame(&seen);
        true
    }

    async fn run_call(&self, call: &Call) -> Value {
        *self.acting.borrow_mut() = Some(call.name.clone());
        let started = Instant::now();
        let result = dispatch(&call.name, call.args.clone(), &self.ctx).await;
        *self.acting.borrow_mut() = None;
        log::info(LOG, "tool call", json!({
            "tool": call.name, "error": result.get("error"), "ran_ms": millis_since(started),
        }));
        result
    }

    /// Attaches the screen as the last call to run left it, once it has settled.
    async fn show_result(&self, last: &mut Outcome, awaited: &Awaited) -> Result<(), Blocked> {
        let ended = Instant::now();
        let (frame, changed) = self.await_screen(awaited).await?;
        log::info(LOG, "screen settled", json!({
            "tool": last.call.name, "settle_ms": millis_since(ended), "changed": changed,
        }));
        if let Some(frame) = frame {
            last.result = label_unchanged(&last.call.name, last.result.take(), awaited.before.as_ref(), &frame);
            last.jpeg = Some(frame.jpeg().to_vec());
            *self.seen.borrow_mut() = Some(frame);
        }
        Ok(())
    }

    /// Whether the screen a call depends on has changed since the model decided on it.
    fn is_stale(&self, name: &str, current: &Frame) -> bool {
        let seen = self.seen.borrow();
        let Some(seen) = seen.as_ref().filter(|seen| screen_bound(name) && seen.seq != current.seq) else { return false };
        if self.stale_left.get() == 0 {
            return false;
        }
        let cells = current.changed_cells(seen);
        if cells > CHANGED_CELLS {
            log::info(LOG, "stale screen", json!({"cells": cells}));
        }
        cells > CHANGED_CELLS
    }

    /// The screen as it is now, for the model to see: coordinates in its reply refer to this frame.
    async fn look_again(&self) -> Result<Option<Vec<u8>>, Blocked> {
        let frame = self.capture().await?.or_else(|| self.ctx.frame());
        let jpeg = frame.as_ref().map(|frame| frame.jpeg().to_vec());
        *self.seen.borrow_mut() = frame;
        Ok(jpeg)
    }

    /// The screen once it has reacted to an action and held still, or once its time is up, and whether it changed.
    ///
    /// A screen on which nothing has changed by then gets up to patience_ms more.
    async fn await_screen(&self, awaited: &Awaited) -> Result<(Option<Frame>, bool), Blocked> {
        let Awaited { before, sent_ms, ready_at, patience_ms } = awaited.clone();
        let Some(before) = before else { return Ok((self.capture().await?, false)) };
        let left_ms = (ready_at.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0).round_ties_even() as u32;
        let waited = self.ctx.on_desk(move |desk| desk.await_screen(sent_ms, &before, STILL_MS, left_ms, patience_ms));
        Ok(match waited.await? {
            Ok((frame, changed)) => {
                self.ctx.update_frame(&frame);
                (Some(frame), changed)
            }
            Err(error) => {
                log::warning(LOG, "waiting for the screen failed", json!({"exc": error}));
                (None, false)
            }
        })
    }

    async fn capture(&self) -> Result<Option<Frame>, Blocked> {
        Ok(match self.ctx.on_desk(|desk| desk.capture_frame()).await? {
            Ok(frame) => {
                self.ctx.update_frame(&frame);
                Some(frame)
            }
            Err(error) => {
                log::warning(LOG, "frame capture failed", json!({"exc": error}));
                None
            }
        })
    }
}

#[cfg(test)]
mod tests;
