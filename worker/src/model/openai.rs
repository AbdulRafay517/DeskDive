//! OpenAI models, over one WebSocket that stays open.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::task::{spawn_local, JoinHandle};
use tokio::time::{sleep, timeout, Instant};

use super::{dropped, Brain, Call, Heard, ModelError, Outcome, CLOSE, KEEP_SCREENSHOTS, OLD_SCREENSHOT, TRIM_AT};
use crate::model::sdk::{ResponsesApi, SdkError};
use crate::settings::Settings;
use crate::support::{b64, log, LocalFuture};
use crate::support::pyjson::dumps;
use crate::tools::registry::openai_tool;

const LOG: &str = "desksurf.brains";
const CHAIN_SCREENSHOTS: usize = 10; // once the server holds more than this, start over from the pruned history
// Requests over 272k input tokens are billed at the long-context rate, so the context must stay under 250k. The gap
// to that limit leaves room for the tool results of one step, which arrive after the last compaction.
const COMPACT_TOKENS: u32 = 200_000;
const MAX_RESULT_CHARS: usize = 60_000;
// A dropped connection needs no wait; an overloaded server does.
const RETRY_AFTER: [Duration; 2] = [Duration::ZERO, Duration::from_secs(1)];
const TEMPORARY: [&str; 5] = [
    "previous_response_not_found", "websocket_connection_limit_reached", "server_error", "server_is_overloaded", "slow_down",
];
const SHOTS_KEPT: usize = 300;

enum Failure {
    Model(ModelError),
    Sdk(SdkError),
}

impl From<SdkError> for Failure {
    fn from(error: SdkError) -> Self {
        Self::Sdk(error)
    }
}

impl Failure {
    fn worth_retrying(&self) -> bool {
        match self {
            Self::Sdk(error) => dropped(error), // for example after an hour or a sleep
            Self::Model(error) => {
                error.code.as_deref().is_some_and(|code| TEMPORARY.contains(&code))
                    || error.status_code.is_some_and(|status| status >= 500)
            }
        }
    }

    fn error_type(&self) -> &str {
        match self {
            Self::Sdk(error) => &error.origin,
            Self::Model(_) => "ModelError",
        }
    }

    fn code(&self) -> Option<&str> {
        match self {
            Self::Sdk(_) => None,
            Self::Model(error) => error.code.as_deref(),
        }
    }
}

impl From<Failure> for ModelError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Sdk(error) => error.into(),
            Failure::Model(error) => error,
        }
    }
}

fn data_url(jpeg: &[u8]) -> String {
    format!("data:image/jpeg;base64,{}", b64::encode(jpeg))
}

fn screenshot(jpeg: &[u8]) -> Value {
    json!({"type": "input_image", "image_url": data_url(jpeg), "detail": "high"})
}

fn kind(item: &Value) -> &str {
    item["type"].as_str().unwrap_or_default()
}

// The parts of a message or of a tool's output.
fn parts(item: &Value) -> &[Value] {
    let list = |name: &str| item[name].as_array().filter(|parts| !parts.is_empty());
    list("content").or(list("output")).map_or(&[], Vec::as_slice)
}

fn count_screenshots(items: &[Value]) -> usize {
    items.iter().flat_map(parts).filter(|part| kind(part) == "input_image").count()
}

fn through_last_call(items: &[Value]) -> &[Value] {
    let end = items.iter().rposition(|item| kind(item) == "function_call").map_or(0, |last| last + 1);
    &items[..end]
}

/// History items for the debug log: the words, the calls and reasoning summaries, without screenshots or encrypted
/// reasoning.
fn readable(items: &[Value]) -> Vec<Value> {
    let line = |item: &Value| match kind(item) {
        "function_call" => Some(json!({"call": item["name"], "args": item["arguments"]})),
        "reasoning" => {
            let summary = item["summary"].as_array().filter(|parts| !parts.is_empty())?;
            Some(json!({"thinking": summary.iter().map(|part| &part["text"]).collect::<Vec<_>>()}))
        }
        other => {
            let texts: Vec<Value> = match item["output"].as_str() {
                Some(plain) => vec![plain.into()],
                None => parts(item).iter().map(|p| p.get("text").cloned().unwrap_or("[screenshot]".into())).collect(),
            };
            match item["role"].as_str() {
                _ if other == "function_call_output" => Some(json!({"result": texts})),
                Some(role) => Some(json!({role: texts})),
                None => None,
            }
        }
    };
    items.iter().filter_map(line).collect()
}

/// Debug log only: writes the newest screenshot of a request beside the log. Returns the file's name.
fn save_shot(items: &[Value], folder: Option<&Path>) -> Option<String> {
    let folder = folder?;
    let shot = items.iter().flat_map(parts).rfind(|part| kind(part) == "input_image")?;
    let jpeg = b64::decode(shot["image_url"].as_str()?.split_once(',')?.1)?;
    let name = format!("{}.jpg", log::time_name());
    fs::create_dir_all(folder).ok()?;
    fs::write(folder.join(&name), jpeg).ok()?;
    // ponytail: the folder is listed on every request; fine for a few hundred files.
    let mut shots: Vec<_> = fs::read_dir(folder).ok()?
        .filter_map(|entry| Some((entry.as_ref().ok()?.metadata().ok()?.modified().ok()?, entry.ok()?.path())))
        .filter(|(_, path)| path.extension().is_some_and(|extension| extension == "jpg"))
        .collect();
    shots.sort();
    for (_, old) in shots.iter().rev().skip(SHOTS_KEPT) {
        fs::remove_file(old).ok()?;
    }
    Some(name)
}

fn text_of(value: &Value) -> Option<String> {
    value.as_str().map(Into::into)
}

fn openai_error(event: &Value) -> ModelError {
    let message = |error: &Value| text_of(&error["message"]).unwrap_or_default();
    if kind(event) == "error" {
        let error = event.get("error").filter(|error| error.is_object()).unwrap_or(event);
        return ModelError { message: message(error), code: text_of(&error["code"]), status_code: event["status"].as_i64(), quota: None };
    }
    let response = &event["response"];
    if let Some(error) = response.get("error").filter(|error| error.is_object()) {
        let limited = error["code"] == "rate_limit_exceeded";
        return ModelError { message: message(error), code: text_of(&error["code"]), status_code: limited.then_some(429), quota: None };
    }
    let status = response["status"].as_str().unwrap_or("None");
    ModelError { message: format!("response {status}: {}", response["incomplete_details"]), ..ModelError::default() }
}

/// Reads one reply into output, handing over its text and calls as they arrive. Returns the finished response.
async fn receive_reply(
    api: &dyn ResponsesApi,
    output: &RefCell<Vec<Value>>,
    on_text: &dyn Fn(&str),
    on_call: &dyn Fn(Call),
) -> Result<Value, Failure> {
    let unreadable = |what: serde_json::Error| {
        Failure::Model(ModelError { message: format!("unreadable reply: {what}"), ..ModelError::default() })
    };
    let mut caption = String::new();
    loop {
        let mut event: Value = serde_json::from_str(&api.recv().await?).map_err(unreadable)?;
        match kind(&event) {
            "response.output_text.delta" => {
                caption += event["delta"].as_str().unwrap_or_default();
                on_text(&caption);
            }
            "response.output_item.done" => {
                let item = event["item"].take();
                if kind(&item) != "function_call" {
                    output.borrow_mut().push(item);
                } else if item["status"].as_str().is_none_or(|status| status == "completed") {
                    let arguments = item["arguments"].as_str().filter(|text| !text.is_empty()).unwrap_or("{}");
                    let call = Call {
                        id: text_of(&item["call_id"]).unwrap_or_default(),
                        name: text_of(&item["name"]).unwrap_or_default(),
                        args: serde_json::from_str(arguments).map_err(unreadable)?,
                    };
                    output.borrow_mut().push(item);
                    on_call(call);
                }
            }
            "response.completed" => return Ok(event["response"].take()),
            "response.failed" | "response.incomplete" | "error" => return Err(Failure::Model(openai_error(&event))),
            _ => {}
        }
    }
}

#[derive(Default)]
struct History {
    items: Vec<Value>,
    previous: Option<String>, // the response to continue from; None sends the whole history
    sent: usize,              // how many items the server already has
}

impl History {
    fn prune(&mut self) {
        let mut kept = 0;
        for item in self.items.iter_mut().rev() {
            let field = if item["role"] == "user" { "content" } else { "output" };
            let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) else { continue };
            for part in parts.iter_mut().filter(|part| kind(part) == "input_image") {
                kept += 1;
                if kept > KEEP_SCREENSHOTS {
                    *part = json!({"type": "input_text", "text": OLD_SCREENSHOT});
                } else if kept > 1 {
                    part["detail"] = "low".into();
                }
            }
        }
    }

    fn trim(&mut self) {
        let summary = self.items.first().filter(|item| kind(item) == "compaction").cloned();
        self.items.drain(..self.items.len() / 2);
        let start = self.items.iter().position(|item| item["role"] == "user"); // never start mid tool call
        self.items.drain(..start.unwrap_or(self.items.len()));
        self.items.splice(..0, summary);
        self.previous = None;
    }

    fn remember(&mut self, output: Vec<Value>) {
        match output.iter().rposition(|item| kind(item) == "compaction") {
            None => self.items.extend(output),
            Some(summary) => {
                log::info(LOG, "conversation compacted", json!({}));
                self.items = output[summary..].to_vec(); // it stands in for everything before it
            }
        }
    }
}

/// Keeps one WebSocket open and sends only what is new; the server continues from its previous response.
///
/// The full history also stays here, because the server's copy lives only as long as the connection.
pub struct OpenAiBrain {
    api: Rc<dyn ResponsesApi>,
    request: Value, // what every request has in common
    history: RefCell<History>,
    reasons: Cell<bool>, // the model refused to work without reasoning
    replying: Mutex<()>, // one reply at a time on the connection
    closing: RefCell<Vec<JoinHandle<()>>>,
}

/// Ends a reply that is not read to its end: the call it had handed over last stays in the history, the connection goes.
struct Reply<'a> {
    brain: &'a OpenAiBrain,
    output: &'a RefCell<Vec<Value>>,
    finished: Cell<bool>,
}

impl Drop for Reply<'_> {
    fn drop(&mut self) {
        if !self.finished.get() {
            self.brain.disconnect();
            let kept = through_last_call(&self.output.borrow()).to_vec();
            self.brain.history.borrow_mut().remember(kept);
        }
    }
}

fn millis_since(started: Instant) -> u64 {
    (started.elapsed().as_secs_f64() * 1000.0).round_ties_even() as u64
}

impl OpenAiBrain {
    pub fn new(api: Rc<dyn ResponsesApi>, settings: &Settings, instructions: &str, declarations: &[Value]) -> Self {
        let mut request = json!({
            "type": "response.create",
            "model": settings.model,
            "instructions": instructions,
            "tools": declarations.iter().map(openai_tool).collect::<Vec<_>>(),
            "parallel_tool_calls": true,
            "reasoning": {"effort": settings.reasoning},
            "store": false,
            "include": ["reasoning.encrypted_content"],
            "context_management": [{"type": "compaction", "compact_threshold": COMPACT_TOKENS}],
        });
        // The debug log asks for a summary of the model's reasoning; nothing else does, since it only adds output.
        if log::transcript_on() {
            request["reasoning"]["summary"] = "auto".into();
        }
        if settings.fast {
            request["service_tier"] = "priority".into();
        }
        Self { api, request, history: RefCell::default(), reasons: Cell::new(false), replying: Mutex::new(()), closing: RefCell::default() }
    }

    /// What every request starts from.
    fn common(&self) -> Value {
        let mut request = self.request.clone();
        if self.reasons.get() {
            request["reasoning"]["effort"] = "low".into();
        }
        request
    }

    /// Whether the model refused the request because it always reasons. From then on it is asked for as little as it can.
    fn must_reason(&self, failure: &Failure) -> bool {
        let refused = failure.code() == Some("unsupported_value") && self.request["reasoning"]["effort"] == "none";
        refused && !self.reasons.replace(true)
    }

    fn next_request(&self) -> Value {
        let mut history = self.history.borrow_mut();
        if history.previous.is_none() || count_screenshots(&history.items) > CHAIN_SCREENSHOTS {
            if history.sent > 0 {
                let reason = if history.previous.is_some() { "screenshots" } else { "reset" };
                log::info(LOG, "history resent", json!({"reason": reason}));
            }
            history.prune();
            history.previous = None;
            history.sent = 0;
        }
        let mut request = self.common();
        if let Some(previous) = &history.previous {
            request["previous_response_id"] = previous.as_str().into();
        }
        request["input"] = history.items[history.sent..].into();
        request
    }

    // Closing ends a reply still being written. It waits for the server, so it must not hold up the next request.
    fn disconnect(&self) {
        self.history.borrow_mut().previous = None;
        let closed = self.api.disconnect();
        let mut closing = self.closing.borrow_mut();
        closing.retain(|task| !task.is_finished());
        closing.push(spawn_local(async move {
            let _ = closed.await; // a connection that does not close cleanly is gone all the same
        }));
    }

    async fn stream(&self, output: &RefCell<Vec<Value>>, on_text: &dyn Fn(&str), on_call: &dyn Fn(Call)) -> Result<(), Failure> {
        let reply = Reply { brain: self, output, finished: Cell::new(false) };
        let replying = self.replying.lock().await;
        let started = Instant::now(); // a warm-up still in flight is not part of this reply's time
        let first_call_ms = Cell::new(None);
        let timed = |call: Call| {
            first_call_ms.set(first_call_ms.get().or(Some(millis_since(started))));
            on_call(call);
        };
        self.api.connect().await?;
        let request = self.next_request();
        self.api.send(request.to_string()).await?;
        let input = request["input"].as_array().map_or(&[][..], Vec::as_slice);
        if log::transcript_on() {
            let shot = save_shot(input, log::debug_shot_dir().as_deref());
            log::transcript("request", json!({"input": readable(input), "shot": shot}));
        }
        let response = receive_reply(&*self.api, output, on_text, &timed).await?;
        drop(replying);
        reply.finished.set(true);
        if log::transcript_on() {
            log::transcript("reply", json!({"output": readable(&output.borrow())}));
        }
        {
            let mut history = self.history.borrow_mut();
            history.remember(output.take());
            history.previous = text_of(&response["id"]);
            history.sent = history.items.len();
        }
        let usage = &response["usage"];
        log::info(LOG, "model reply", json!({
            "first_call_ms": first_call_ms.get(),
            "total_ms": millis_since(started),
            "sent_items": input.len(),
            "input_tokens": usage["input_tokens"],
            "cached_tokens": usage["input_tokens_details"]["cached_tokens"],
            "service_tier": response["service_tier"],
        }));
        Ok(())
    }

    async fn send_warm_up(&self) -> Result<bool, Failure> {
        self.api.connect().await?;
        let _replying = self.replying.lock().await;
        if !self.history.borrow().items.is_empty() {
            return Ok(false); // the user was quicker: their request does the warming
        }
        // A throwaway request. The provider then holds the instructions and tools ready, which the first request of a
        // session otherwise waits a second or two for. It joins neither history nor chain.
        let mut request = self.common();
        request["input"] = json!([{"role": "user", "content": [{"type": "input_text", "text": "Reply with OK."}]}]);
        request["tool_choice"] = "none".into();
        self.api.send(request.to_string()).await?;
        receive_reply(&*self.api, &RefCell::default(), &|_| {}, &|_| {}).await?;
        Ok(true)
    }
}

impl Brain for OpenAiBrain {
    fn warm(&self) -> LocalFuture<'_, ()> {
        Box::pin(async {
            let started = Instant::now();
            match self.send_warm_up().await {
                Ok(true) => log::info(LOG, "model warmed", json!({"total_ms": millis_since(started)})),
                Ok(false) => {}
                Err(failure) => {
                    self.must_reason(&failure);
                    // The first request connects again and reports what is wrong.
                    self.disconnect();
                    log::warning(LOG, "could not warm the model up", json!({"error_type": failure.error_type()}));
                }
            }
        })
    }

    fn hear(&self, heard: &[Heard], notes: &[String], jpeg: Option<&[u8]>) {
        let said = heard.iter().filter_map(|heard| heard.text.as_ref()).filter(|text| !text.is_empty());
        let text = notes.iter().chain(said).map(String::as_str).collect::<Vec<_>>().join("\n");
        if text.is_empty() {
            return;
        }
        let mut history = self.history.borrow_mut();
        if history.items.len() > TRIM_AT {
            history.trim();
        }
        let mut content = vec![json!({"type": "input_text", "text": text})];
        content.extend(jpeg.map(screenshot));
        history.items.push(json!({"role": "user", "content": content}));
    }

    fn results(&self, outcomes: Vec<Outcome>) {
        let items = outcomes.into_iter().map(|outcome| {
            let mut text = dumps(&outcome.result); // ASCII, so characters are bytes
            if text.len() > MAX_RESULT_CHARS {
                text.truncate(MAX_RESULT_CHARS);
                text += " [cut: result too long]";
            }
            let mut output = vec![json!({"type": "input_text", "text": text})];
            output.extend(outcome.jpeg.as_deref().map(screenshot));
            json!({"type": "function_call_output", "call_id": outcome.call.id, "output": output})
        });
        self.history.borrow_mut().items.extend(items);
    }

    fn think<'a>(
        &'a self,
        on_text: &'a dyn Fn(&str),
        on_call: &'a dyn Fn(Call),
    ) -> LocalFuture<'a, Result<(), ModelError>> {
        Box::pin(async move {
            let output = RefCell::default();
            let mut waits = RETRY_AFTER.into_iter();
            loop {
                let Err(failure) = self.stream(&output, on_text, on_call).await else { return Ok(()) };
                let handed_over = !through_last_call(&output.borrow()).is_empty();
                if !handed_over && self.must_reason(&failure) {
                    output.borrow_mut().clear();
                    continue;
                }
                let wait = waits.next().filter(|_| !handed_over && failure.worth_retrying());
                let Some(wait) = wait else { return Err(failure.into()) };
                let fields = json!({"error_type": failure.error_type(), "code": failure.code()});
                log::warning(LOG, "model request interrupted, retrying", fields);
                sleep(wait).await;
                output.borrow_mut().clear();
            }
        })
    }

    fn close(&self) -> LocalFuture<'_, ()> {
        Box::pin(async {
            let closing = self.closing.take();
            let _ = timeout(CLOSE, async {
                let _ = self.api.close().await; // also ends a connection that is open
                for task in closing {
                    let _ = task.await;
                }
            }).await;
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::model::sdk::Kind;
    use crate::support::testing::local;
    use crate::support::testing::TempDir;

    #[derive(Clone)]
    enum Step {
        Event(Value),
        Fails(SdkError),
        Silence,
    }

    /// Plays one script of events per connection.
    #[derive(Default)]
    struct FakeResponses {
        scripts: RefCell<VecDeque<Vec<Step>>>,
        open: Rc<RefCell<Option<VecDeque<Step>>>>,
        sent: RefCell<Vec<Value>>,
        disconnects: Rc<Cell<u32>>,
    }

    type Answer<T> = LocalFuture<'static, Result<T, SdkError>>;

    fn answer<T: 'static>(value: Result<T, SdkError>) -> Answer<T> {
        Box::pin(async { value })
    }

    impl ResponsesApi for FakeResponses {
        fn connect(&self) -> Answer<()> {
            if self.open.borrow().is_none() {
                match self.scripts.borrow_mut().pop_front() {
                    Some(script) => *self.open.borrow_mut() = Some(script.into()),
                    None => return answer(Err(gone())),
                }
            }
            answer(Ok(()))
        }
        fn send(&self, request: String) -> Answer<()> {
            self.sent.borrow_mut().push(serde_json::from_str(&request).unwrap());
            answer(Ok(()))
        }
        fn recv(&self) -> Answer<String> {
            match self.open.borrow_mut().as_mut().and_then(VecDeque::pop_front).expect("the script goes on") {
                Step::Event(event) => answer(Ok(event.to_string())),
                Step::Fails(error) => answer(Err(error)),
                Step::Silence => Box::pin(std::future::pending()),
            }
        }
        fn disconnect(&self) -> Answer<()> {
            if self.open.take().is_some() {
                self.disconnects.set(self.disconnects.get() + 1);
            }
            answer(Ok(()))
        }
        fn close(&self) -> Answer<()> {
            self.disconnect()
        }
    }

    fn sdk_error(kind: Kind, status: Option<i64>) -> SdkError {
        SdkError { kind, code: None, status, message: "gone".into(), details: Box::default(), origin: "ConnectionClosedError".into() }
    }

    fn gone() -> SdkError {
        sdk_error(Kind::Connection, None)
    }

    fn item(item: Value) -> Step {
        Step::Event(json!({"type": "response.output_item.done", "item": item}))
    }

    fn call_item(id: &str) -> Step {
        item(json!({"type": "function_call", "call_id": id, "name": "look", "arguments": "{}", "status": "completed"}))
    }

    fn completed(id: &str) -> Step {
        Step::Event(json!({"type": "response.completed", "response": {"id": id}}))
    }

    fn error(code: &str, status: i64) -> Step {
        Step::Event(json!({"type": "error", "error": {"message": "m", "code": code}, "status": status}))
    }

    fn settings(fast: bool) -> Settings {
        let env = |name: &str| match name {
            "OPENAI_API_KEY" => Some("key".to_owned()),
            "DESKSURF_SPEED" => fast.then(|| "fast".to_owned()),
            _ => None,
        };
        Settings::from_values(&Default::default(), &env, true).unwrap()
    }

    fn brain(scripts: Vec<Vec<Step>>) -> (Rc<FakeResponses>, OpenAiBrain) {
        let api = Rc::new(FakeResponses { scripts: RefCell::new(scripts.into()), ..FakeResponses::default() });
        (api.clone(), OpenAiBrain::new(api, &settings(false), "sys", &[]))
    }

    fn hear(brain: &OpenAiBrain, text: &str, jpeg: Option<&[u8]>) {
        brain.hear(&[Heard::text(text)], &[], jpeg);
    }

    async fn think(brain: &OpenAiBrain) -> (Vec<Call>, Result<(), ModelError>) {
        let calls = RefCell::new(Vec::new());
        let result = brain.think(&|_| {}, &|call| calls.borrow_mut().push(call)).await;
        (calls.into_inner(), result)
    }

    fn types(items: &[Value]) -> Vec<&str> {
        items.iter().map(|item| item["type"].as_str().or(item["role"].as_str()).unwrap()).collect()
    }

    fn look(id: &str) -> Call {
        Call { id: id.into(), name: "look".into(), args: json!({}) }
    }

    fn outcome(id: &str, result: Value) -> Outcome {
        Outcome { call: look(id), result, jpeg: None }
    }

    #[test]
    fn old_screenshots_are_pruned() {
        let (_, brain) = brain(vec![]);
        for i in 0..KEEP_SCREENSHOTS + 2 {
            hear(&brain, &format!("turn {i}"), Some(b"img"));
        }
        let mut history = brain.history.borrow_mut();
        history.prune();
        let details: Vec<&Value> = history.items.iter().flat_map(parts).filter(|p| kind(p) == "input_image").map(|p| &p["detail"]).collect();
        assert_eq!(details, ["low", "low", "high"]);
        assert_eq!(history.items[0]["content"][1], json!({"type": "input_text", "text": "[older screenshot removed]"}));
    }

    #[tokio::test]
    async fn only_new_items_are_sent_on_an_open_connection() {
        local(async {
            let (api, brain) = brain(vec![vec![call_item("c1"), completed("r1"), completed("r2")]]);
            hear(&brain, "hi", Some(b"img"));
            assert_eq!(think(&brain).await, (vec![look("c1")], Ok(())));
            brain.results(vec![outcome("c1", json!({"ok": true, "t": "é"}))]);
            think(&brain).await.1.unwrap();
            let sent = api.sent.borrow();
            assert!(sent[0].get("previous_response_id").is_none() && sent[0].get("service_tier").is_none());
            assert_eq!(sent[1]["previous_response_id"], "r1");
            // The result reads the way Python's json.dumps writes it.
            assert_eq!(sent[1]["input"], json!([{
                "type": "function_call_output", "call_id": "c1",
                "output": [{"type": "input_text", "text": r#"{"ok": true, "t": "\u00e9"}"#}],
            }]));
        }).await;
    }

    #[tokio::test]
    async fn text_is_handed_over_as_it_grows() {
        local(async {
            let delta = |text: &str| Step::Event(json!({"type": "response.output_text.delta", "delta": text}));
            let (_, brain) = brain(vec![vec![delta("Open"), delta("ing"), completed("r1")]]);
            hear(&brain, "hi", None);
            let texts = RefCell::<Vec<String>>::default();
            brain.think(&|text| texts.borrow_mut().push(text.into()), &|_| {}).await.unwrap();
            assert_eq!(*texts.borrow(), ["Open", "Opening"]);
        }).await;
    }

    #[test]
    fn fast_mode_and_compaction_are_requested() {
        let brain = OpenAiBrain::new(Rc::new(FakeResponses::default()), &settings(true), "sys", &[]);
        let request = brain.next_request();
        assert_eq!((&request["service_tier"], &request["reasoning"]), (&json!("priority"), &json!({"effort": "none"})));
        assert!(request["context_management"][0]["compact_threshold"].as_u64().unwrap() < 250_000);
    }

    #[tokio::test]
    async fn the_history_is_resent_after_a_dropped_connection() {
        local(async {
            let (api, brain) = brain(vec![vec![completed("r1"), Step::Fails(gone())], vec![completed("r2")]]);
            for text in ["one", "two"] {
                hear(&brain, text, None);
                think(&brain).await.1.unwrap();
            }
            let sent = api.sent.borrow();
            assert_eq!(sent[1]["previous_response_id"], "r1");
            assert!(sent[2].get("previous_response_id").is_none());
            assert_eq!(sent[2]["input"].as_array().unwrap().len(), 2);
        }).await;
    }

    #[tokio::test]
    async fn nothing_is_retried_once_a_call_was_handed_over() {
        local(async {
            let reasoning = || item(json!({"type": "reasoning"}));
            let (api, brain) = brain(vec![vec![reasoning(), call_item("c1"), reasoning(), Step::Fails(gone())]]);
            hear(&brain, "hi", None);
            let (calls, result) = think(&brain).await;
            assert!(result.is_err());
            assert_eq!((calls.len(), api.sent.borrow().len()), (1, 1));
            // The trailing reasoning item is dropped: the API rejects reasoning without the item it led to.
            assert_eq!(types(&brain.history.borrow().items), ["user", "reasoning", "function_call"]);
        }).await;
    }

    #[tokio::test]
    async fn giving_up_on_a_reply_keeps_the_history_valid_and_drops_the_connection() {
        local(async {
            let (api, brain) = brain(vec![vec![call_item("c1"), Step::Silence]]);
            hear(&brain, "hi", None);
            assert!(timeout(Duration::from_millis(20), think(&brain)).await.is_err());
            assert_eq!(api.disconnects.get(), 1);
            assert_eq!(types(&brain.history.borrow().items), ["user", "function_call"]);
        }).await;
    }

    #[tokio::test(start_paused = true)]
    async fn closing_does_not_wait_for_a_server_that_never_answers() {
        struct Stuck;
        impl ResponsesApi for Stuck {
            fn connect(&self) -> Answer<()> {
                answer(Ok(()))
            }
            fn send(&self, _: String) -> Answer<()> {
                answer(Ok(()))
            }
            fn recv(&self) -> Answer<String> {
                Box::pin(std::future::pending())
            }
            fn disconnect(&self) -> Answer<()> {
                Box::pin(std::future::pending())
            }
            fn close(&self) -> Answer<()> {
                Box::pin(std::future::pending())
            }
        }
        local(async {
            let brain = OpenAiBrain::new(Rc::new(Stuck), &settings(false), "sys", &[]);
            hear(&brain, "hi", None);
            assert!(timeout(Duration::from_millis(20), think(&brain)).await.is_err());
            let started = Instant::now();
            brain.close().await;
            assert!(started.elapsed() <= Duration::from_secs(1));
        }).await;
    }

    #[tokio::test]
    async fn compaction_replaces_older_history() {
        local(async {
            let (_, brain) = brain(vec![vec![item(json!({"type": "compaction"})), call_item("c1"), completed("r1")]]);
            hear(&brain, "long story", Some(b"img"));
            think(&brain).await.1.unwrap();
            assert_eq!(types(&brain.history.borrow().items), ["compaction", "function_call"]);
        }).await;
    }

    #[tokio::test]
    async fn the_chain_starts_over_before_screenshots_pile_up() {
        local(async {
            let replies = (0..=CHAIN_SCREENSHOTS).map(|i| completed(&format!("r{i}"))).collect();
            let (api, brain) = brain(vec![replies]);
            for i in 0..=CHAIN_SCREENSHOTS {
                hear(&brain, &i.to_string(), Some(b"img"));
                think(&brain).await.1.unwrap();
            }
            let sent = api.sent.borrow();
            let (last, chained) = sent[1..].split_last().unwrap();
            assert!(chained.iter().all(|request| request.get("previous_response_id").is_some()));
            assert!(last.get("previous_response_id").is_none());
            assert_eq!(count_screenshots(last["input"].as_array().unwrap()), KEEP_SCREENSHOTS);
        }).await;
    }

    #[test]
    fn a_long_history_is_trimmed_at_a_user_message() {
        let (_, brain) = brain(vec![]);
        brain.history.borrow_mut().items.push(json!({"type": "compaction"}));
        for i in 0..TRIM_AT {
            brain.results(vec![outcome(&i.to_string(), json!({}))]);
            if i == 70 {
                hear(&brain, "kept", None);
            }
        }
        hear(&brain, "new", None);
        let history = brain.history.borrow();
        assert_eq!(types(&history.items)[..2], ["compaction", "user"]);
        assert_eq!(history.items[1]["content"][0]["text"], "kept");
        assert_eq!(history.items.len(), 1 + 1 + (TRIM_AT - 71) + 1);
    }

    #[test]
    fn an_oversized_result_is_cut() {
        let (_, brain) = brain(vec![]);
        brain.results(vec![outcome("c1", json!({"result": "x".repeat(1_000_000)}))]);
        let text = brain.history.borrow().items[0]["output"][0]["text"].as_str().unwrap().to_owned();
        assert_eq!(text.len(), MAX_RESULT_CHARS + " [cut: result too long]".len());
    }

    #[tokio::test(start_paused = true)]
    async fn an_overloaded_server_is_retried_twice() {
        local(async {
            let busy = || vec![error("server_is_overloaded", 503)];
            let (api, first) = brain(vec![busy(), busy(), vec![completed("r1")]]);
            hear(&first, "hi", None);
            let started = Instant::now();
            think(&first).await.1.unwrap();
            assert_eq!((api.sent.borrow().len(), started.elapsed()), (3, Duration::from_secs(1)));
            let (_, second) = brain(vec![busy(), busy(), busy()]);
            hear(&second, "hi", None);
            assert_eq!(think(&second).await.1.unwrap_err().code.as_deref(), Some("server_is_overloaded"));
        }).await;
    }

    #[tokio::test]
    async fn a_model_that_always_reasons_is_asked_again_with_low_reasoning() {
        let refused = || Step::Event(json!({"type": "error", "status": 400, "error": {"code": "unsupported_value", "message": "none"}}));
        local(async {
            let (api, brain) = brain(vec![vec![refused()], vec![completed("r1"), completed("r2")]]);
            for _ in 0..2 {
                brain.hear(&[Heard::text("go")], &[], None);
                assert_eq!(brain.think(&|_| {}, &|_| {}).await, Ok(()));
            }
            let efforts: Vec<Value> = api.sent.borrow().iter().map(|request| request["reasoning"]["effort"].clone()).collect();
            assert_eq!(efforts, ["none", "low", "low"]);
        }).await;
        local(async {
            let (_, brain) = brain(vec![vec![refused()], vec![refused()]]);
            brain.hear(&[Heard::text("go")], &[], None);
            assert!(brain.think(&|_| {}, &|_| {}).await.is_err());
        }).await;
    }

    #[tokio::test]
    async fn a_rejected_request_is_not_retried() {
        local(async {
            for (step, status) in [(error("invalid_value", 400), 400), (Step::Fails(sdk_error(Kind::Api, Some(429))), 429)] {
                let (api, brain) = brain(vec![vec![step]]);
                hear(&brain, "hi", None);
                assert_eq!(think(&brain).await.1.unwrap_err().status_code, Some(status));
                assert_eq!(api.sent.borrow().len(), 1);
            }
        }).await;
    }

    #[test]
    fn errors_keep_what_the_provider_said() {
        let failed = |error: Value| json!({"type": "response.failed", "response": {"status": "failed", "error": error}});
        let limited = openai_error(&failed(json!({"code": "rate_limit_exceeded", "message": "slow"})));
        assert_eq!((limited.status_code, limited.message.as_str()), (Some(429), "slow"));
        assert_eq!(openai_error(&failed(json!({"code": "x", "message": "m"}))).status_code, None);
        assert_eq!(openai_error(&json!({"type": "error", "message": "flat", "code": "c"})).message, "flat");
        let cut = json!({"type": "response.incomplete", "response": {"status": "incomplete", "incomplete_details": {"reason": "r"}}});
        assert!(openai_error(&cut).message.starts_with("response incomplete: "));
    }

    #[tokio::test]
    async fn the_warm_up_stays_out_of_the_history_and_the_chain() {
        local(async {
            let (api, brain) = brain(vec![vec![completed("warm"), completed("r1")]]);
            brain.warm().await;
            assert!(brain.history.borrow().items.is_empty());
            hear(&brain, "hi", None);
            think(&brain).await.1.unwrap();
            let sent = api.sent.borrow();
            assert_eq!((&sent[0]["tool_choice"], &sent[0]["instructions"]), (&json!("none"), &sent[1]["instructions"]));
            assert!(sent[1].get("previous_response_id").is_none());
            assert_eq!(types(sent[1]["input"].as_array().unwrap()), ["user"]);
        }).await;
    }

    #[tokio::test]
    async fn the_warm_up_is_skipped_when_the_user_was_quicker_and_may_fail() {
        local(async {
            let (api, quick) = brain(vec![vec![]]);
            hear(&quick, "hi", None);
            quick.warm().await;
            assert!(api.sent.borrow().is_empty());
            let (_, unreachable) = brain(vec![]);
            log::recorded::take();
            unreachable.warm().await;
            let logged = ("could not warm the model up".into(), json!({"error_type": "ConnectionClosedError"}));
            assert_eq!(log::recorded::take(), [logged]);
        }).await;
    }

    #[test]
    fn readable_history_has_no_screenshots_or_reasoning() {
        let items = [
            json!({"role": "user", "content": [{"type": "input_text", "text": "open notepad"}, {"type": "input_image", "image_url": "data:x"}]}),
            json!({"type": "reasoning", "encrypted_content": "secret"}),
            json!({"type": "reasoning", "encrypted_content": "secret", "summary": [{"type": "summary_text", "text": "Notepad is not open."}]}),
            json!({"type": "function_call", "name": "launch_app", "arguments": "{\"name\": \"Notepad\"}", "call_id": "c1"}),
            json!({"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": "{\"ok\": true}"}]}),
        ];
        assert_eq!(readable(&items), [
            json!({"user": ["open notepad", "[screenshot]"]}),
            json!({"thinking": ["Notepad is not open."]}),
            json!({"call": "launch_app", "args": "{\"name\": \"Notepad\"}"}),
            json!({"result": ["{\"ok\": true}"]}),
        ]);
    }

    #[test]
    fn the_debug_log_keeps_the_newest_screenshot_of_a_request() {
        let items = [
            json!({"role": "user", "content": [{"type": "input_text", "text": "hi"}, screenshot(b"old")]}),
            json!({"type": "function_call_output", "call_id": "c1", "output": [screenshot(b"new")]}),
            json!({"type": "function_call_output", "call_id": "c2", "output": "plain"}),
        ];
        assert_eq!(save_shot(&items, None), None); // no debug log: nothing is written
        let folder = TempDir::new();
        let shots = folder.path().join("debug-shots");
        let name = save_shot(&items, Some(&shots)).unwrap();
        assert_eq!(fs::read(shots.join(name)).unwrap(), b"new");
        assert_eq!(save_shot(&items[2..], Some(&shots)), None);
    }
}
