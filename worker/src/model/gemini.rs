//! Gemini models, one streamed request per step.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::task::spawn_local;
use tokio::time::{sleep, timeout, Instant};

use super::{Brain, Call, Heard, ModelError, Outcome, CLOSE, KEEP_SCREENSHOTS, OLD_SCREENSHOT, TRIM_AT};
use crate::model::sdk::{GenerateApi, SdkError};
use crate::settings::is_hydrogen;
use crate::support::{b64, log, LocalFuture};
use crate::tools::overlay_host::OverlayHost;

const LOG: &str = "desksurf.brains";
const RATE_LIMIT_RETRIES: usize = 3;
const RATE_LIMIT_MAX_WAIT_S: f64 = 65.0; // per-minute quotas reset within a minute; longer waits mean a daily quota

fn blob(mime_type: &str, data: &[u8]) -> Value {
    json!({"inline_data": {"mime_type": mime_type, "data": b64::encode(data)}})
}

fn image(jpeg: &[u8]) -> Value {
    blob("image/jpeg", jpeg)
}

pub(super) fn generate_config(model: &str, instructions: &str, declarations: &[Value]) -> Value {
    let mut config = json!({
        "system_instruction": instructions,
        "tools": [{"function_declarations": declarations}],
        "automatic_function_calling": {"disable": true},
    });
    if is_hydrogen(model) {
        config["thinking_config"] = json!({"thinking_level": "LOW"});
    }
    config
}

/// The limits a quota error names, for example "GenerateRequestsPerDayPerProjectPerModel-FreeTier, limit 20".
pub(super) fn quota(error: &SdkError) -> Option<String> {
    let details = error.details["error"]["details"].as_array()?;
    let limits: Vec<String> = details.iter()
        .flat_map(|detail| detail["violations"].as_array().into_iter().flatten())
        .filter_map(|violation| {
            let id = violation["quotaId"].as_str()?;
            Some(violation["quotaValue"].as_str().map_or_else(|| id.into(), |value| format!("{id}, limit {value}")))
        })
        .collect();
    (!limits.is_empty()).then(|| limits.join("; "))
}

/// Seconds to wait before retrying a per-minute quota error, or None if waiting will not help.
fn retry_delay(error: &SdkError) -> Option<f64> {
    if error.status != Some(429) {
        return None;
    }
    let mut delay = None;
    for detail in error.details["error"]["details"].as_array()? {
        let kind = detail["@type"].as_str().unwrap_or_default();
        if kind.ends_with("google.rpc.QuotaFailure") {
            let mut violations = detail["violations"].as_array().into_iter().flatten();
            if violations.any(|v| v["quotaId"].as_str().is_some_and(|id| id.contains("PerDay"))) {
                return None;
            }
        } else if kind.ends_with("google.rpc.RetryInfo") {
            let text = detail["retryDelay"].as_str().unwrap_or_default();
            delay = text.strip_suffix('s').unwrap_or(text).parse::<f64>().ok().or(delay);
        }
    }
    // The server rounds the delay down.
    delay.filter(|seconds| (0.0..=RATE_LIMIT_MAX_WAIT_S).contains(seconds)).map(|seconds| seconds + 1.0)
}

fn is_user_message(content: &Value) -> bool {
    content["role"] == "user"
        && !content["parts"].as_array().into_iter().flatten().any(|part| part.get("function_response").is_some())
}

/// Leaves only the newest screenshots in the history.
fn prune(history: &mut [Value]) {
    let mut kept = 0;
    for content in history.iter_mut().rev().filter(|content| content["role"] == "user") {
        for part in content["parts"].as_array_mut().into_iter().flatten() {
            if let Some(response) = part.get_mut("function_response") {
                if response.get("parts").is_none() {
                    continue;
                }
                kept += 1;
                if kept > KEEP_SCREENSHOTS {
                    response.as_object_mut().map(|fields| fields.shift_remove("parts"));
                    response["response"]["screenshot"] = OLD_SCREENSHOT.into();
                }
            } else if part["inline_data"]["mime_type"].as_str().is_some_and(|mime| mime.starts_with("image/")) {
                kept += 1;
                if kept > KEEP_SCREENSHOTS {
                    *part = json!({"text": OLD_SCREENSHOT});
                }
            }
        }
    }
}

pub struct GeminiBrain {
    api: Rc<dyn GenerateApi>,
    model: String,
    overlay: Arc<OverlayHost>,
    history: RefCell<Vec<Value>>, // Content items as JSON: images and thought signatures are base64
}

/// Files a reply in the history once it is over, whole or cut short.
struct Reply<'a> {
    brain: &'a GeminiBrain,
    parts: RefCell<Vec<Value>>,
    finish_reason: RefCell<Option<String>>,
    received: Cell<bool>, // read to its end, or to an error
}

impl Reply<'_> {
    fn is_whole(&self) -> bool {
        self.received.get() && self.finish_reason.borrow().as_deref() == Some("STOP")
    }
}

impl Drop for Reply<'_> {
    fn drop(&mut self) {
        if !self.received.get() {
            let stopped = self.brain.api.stop();
            spawn_local(async move {
                let _ = stopped.await; // whatever it answers, nobody reads that reply any more
            });
        }
        let mut parts = self.parts.take();
        if !self.is_whole() {
            let last_call = parts.iter().rposition(|part| part.get("function_call").is_some());
            parts.truncate(last_call.map_or(0, |last| last + 1));
        }
        if !parts.is_empty() {
            // Keeps the function calls with their thought signatures.
            self.brain.history.borrow_mut().push(json!({"role": "model", "parts": parts}));
        }
    }
}

impl GeminiBrain {
    pub fn new(api: Rc<dyn GenerateApi>, model: &str, overlay: Arc<OverlayHost>) -> Self {
        Self { api, model: model.into(), overlay, history: RefCell::default() }
    }

    /// Reads one reply, handing over its text and calls as they arrive.
    async fn receive(&self, reply: &Reply<'_>, on_text: &dyn Fn(&str), on_call: &dyn Fn(Call)) -> Result<(), SdkError> {
        let mut caption = String::new();
        let contents = Value::from(self.history.borrow().clone()).to_string();
        self.api.start(contents).await?;
        while let Some(chunk) = self.api.next().await? {
            let mut chunk: Value = serde_json::from_str(&chunk).unwrap_or_default(); // written by our own wrapper
            if let Some(reason) = chunk["finish_reason"].as_str() {
                *reply.finish_reason.borrow_mut() = Some(reason.into());
            }
            let Value::Array(parts) = chunk["parts"].take() else { continue };
            for part in parts {
                reply.parts.borrow_mut().push(part.clone());
                if let Some(call) = part.get("function_call") {
                    let text = |name: &str| call[name].as_str().unwrap_or_default().to_owned();
                    let args = call.get("args").filter(|args| args.is_object()).cloned().unwrap_or_else(|| json!({}));
                    on_call(Call { id: text("id"), name: text("name"), args });
                } else if let (Some(text), false) = (part["text"].as_str(), part["thought"] == true) {
                    if !text.is_empty() {
                        caption += text;
                        on_text(&caption);
                    }
                }
            }
        }
        Ok(())
    }

    async fn stream(&self, on_text: &dyn Fn(&str), on_call: &dyn Fn(Call)) -> Result<(), SdkError> {
        let started = Instant::now();
        let reply = Reply {
            brain: self,
            parts: RefCell::default(),
            finish_reason: RefCell::default(),
            received: Cell::new(false),
        };
        let received = self.receive(&reply, on_text, on_call).await;
        reply.received.set(true);
        let _ = self.api.stop().await;
        received?;
        if !reply.is_whole() {
            log::warning(LOG, "model response incomplete", json!({"finish_reason": *reply.finish_reason.borrow()}));
        }
        let total_ms = (started.elapsed().as_secs_f64() * 1000.0).round_ties_even() as u64;
        log::info(LOG, "model reply", json!({"total_ms": total_ms}));
        Ok(())
    }
}

impl Brain for GeminiBrain {
    fn warm(&self) -> LocalFuture<'_, ()> {
        Box::pin(async {}) // plain HTTP requests: nothing to open ahead of time
    }

    fn hear(&self, heard: &[Heard], notes: &[String], jpeg: Option<&[u8]>) {
        let said = heard.iter().filter_map(|heard| match (&heard.text, &heard.audio) {
            (Some(text), _) if !text.is_empty() => Some(json!({"text": text})),
            (_, Some(audio)) => Some(blob("audio/wav", audio)),
            _ => None,
        });
        let mut parts: Vec<Value> = notes.iter().map(|note| json!({"text": note})).chain(said).collect();
        if parts.is_empty() {
            return;
        }
        let mut history = self.history.borrow_mut();
        if history.len() > TRIM_AT {
            let half = history.len() / 2;
            history.drain(..half);
            let start = history.iter().position(is_user_message).unwrap_or(history.len());
            history.drain(..start);
        }
        parts.extend(jpeg.map(image));
        history.push(json!({"role": "user", "parts": parts}));
    }

    fn results(&self, outcomes: Vec<Outcome>) {
        let part = |outcome: Outcome| {
            let mut response = json!({"name": outcome.call.name, "response": outcome.result});
            if !outcome.call.id.is_empty() {
                response["id"] = outcome.call.id.into();
            }
            if let Some(jpeg) = &outcome.jpeg {
                response["parts"] = json!([image(jpeg)]);
            }
            json!({"function_response": response})
        };
        let parts: Vec<Value> = outcomes.into_iter().map(part).collect();
        self.history.borrow_mut().push(json!({"role": "user", "parts": parts}));
    }

    fn think<'a>(
        &'a self,
        on_text: &'a dyn Fn(&str),
        on_call: &'a dyn Fn(Call),
    ) -> LocalFuture<'a, Result<(), ModelError>> {
        Box::pin(async move {
            prune(&mut self.history.borrow_mut());
            let mut attempts = 0;
            loop {
                let items = self.history.borrow().len();
                let Err(error) = self.stream(on_text, on_call).await else { return Ok(()) };
                let handed_over = self.history.borrow().len() != items;
                let delay = retry_delay(&error).filter(|_| !handed_over && attempts < RATE_LIMIT_RETRIES);
                let Some(delay) = delay else { return Err(error.into()) };
                attempts += 1;
                let seconds = delay.round_ties_even();
                log::warning(LOG, "model rate limited", json!({"model": self.model, "retry_in_s": seconds as u64}));
                let notice = format!("Gemini rate limit reached. Continuing in {seconds} s.");
                self.overlay.text(&notice, (delay * 1000.0).round_ties_even() as u64, "notice");
                sleep(Duration::from_secs_f64(delay)).await;
            }
        })
    }

    fn close(&self) -> LocalFuture<'_, ()> {
        Box::pin(async {
            let _ = timeout(CLOSE, self.api.close()).await;
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::model::sdk::Kind;
    use crate::support::testing::local;
    use crate::tools::desk::fake::FakeDesk;

    #[derive(Clone)]
    enum Step {
        Chunk(Value),
        Fails(SdkError),
        Silence,
    }

    /// Plays one script of chunks per request.
    #[derive(Default)]
    struct FakeGenerate {
        scripts: RefCell<VecDeque<VecDeque<Step>>>,
        sent: RefCell<Vec<Value>>,
        stops: Cell<u32>,
    }

    type Answer<T> = LocalFuture<'static, Result<T, SdkError>>;

    impl GenerateApi for FakeGenerate {
        fn start(&self, contents: String) -> Answer<()> {
            self.sent.borrow_mut().push(serde_json::from_str(&contents).unwrap());
            Box::pin(async { Ok(()) })
        }
        fn next(&self) -> Answer<Option<String>> {
            let mut scripts = self.scripts.borrow_mut();
            let step = scripts.front_mut().and_then(VecDeque::pop_front);
            if matches!(step, None | Some(Step::Fails(_))) {
                scripts.pop_front();
            }
            match step {
                None => Box::pin(async { Ok(None) }),
                Some(Step::Chunk(chunk)) => Box::pin(async move { Ok(Some(chunk.to_string())) }),
                Some(Step::Fails(error)) => Box::pin(async { Err(error) }),
                Some(Step::Silence) => Box::pin(std::future::pending()),
            }
        }
        fn stop(&self) -> Answer<()> {
            self.stops.set(self.stops.get() + 1);
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> Answer<()> {
            Box::pin(std::future::pending())
        }
    }

    fn brain(scripts: Vec<Vec<Step>>) -> (Rc<FakeGenerate>, GeminiBrain, Arc<FakeDesk>) {
        let scripts = scripts.into_iter().map(VecDeque::from).collect();
        let api = Rc::new(FakeGenerate { scripts: RefCell::new(scripts), ..FakeGenerate::default() });
        let desk = Arc::new(FakeDesk::default());
        let overlay = Arc::new(OverlayHost::new(desk.clone(), false));
        (api.clone(), GeminiBrain::new(api, "gemini-4-hydrogen", overlay), desk)
    }

    fn chunk(parts: Value, finish_reason: Option<&str>) -> Step {
        Step::Chunk(json!({"finish_reason": finish_reason, "parts": parts}))
    }

    fn look() -> Value {
        json!({"function_call": {"id": "c1", "name": "look", "args": {}}, "thought_signature": "AP8Q"})
    }

    #[test]
    fn a_quota_error_names_its_limit() {
        let id = "GenerateRequestsPerDayPerProjectPerModel-FreeTier";
        let mut error = limited(id, "30s");
        assert_eq!(super::quota(&error).unwrap(), id);
        for detail in error.details["error"]["details"].as_array_mut().unwrap() {
            if let Some(violation) = detail.pointer_mut("/violations/0") {
                violation["quotaValue"] = "20".into();
            }
        }
        assert_eq!(ModelError::from(error).quota.unwrap(), format!("{id}, limit 20"));
        assert_eq!(super::quota(&SdkError { details: Box::default(), ..limited(id, "1s") }), None);
    }

    fn limited(id: &str, delay: &str) -> SdkError {
        let details = json!({"error": {"code": 429, "details": [
            {"@type": "type.googleapis.com/google.rpc.QuotaFailure", "violations": [{"quotaId": id}]},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": delay},
        ]}});
        SdkError { kind: Kind::Api, code: None, status: Some(429), message: "quota".into(), details: Box::new(details), origin: "ClientError".into() }
    }

    const PER_MINUTE: &str = "GenerateRequestsPerMinutePerProjectPerModel-FreeTier";
    const PER_DAY: &str = "GenerateRequestsPerDayPerProjectPerModel-FreeTier";

    #[test]
    fn only_a_per_minute_quota_is_worth_waiting_for() {
        assert_eq!(retry_delay(&limited(PER_MINUTE, "12s")), Some(13.0));
        assert_eq!(retry_delay(&limited(PER_MINUTE, "65s")), Some(66.0));
        assert_eq!(retry_delay(&limited(PER_MINUTE, "66s")), None);
        assert_eq!(retry_delay(&limited(PER_MINUTE, "soon")), None);
        assert_eq!(retry_delay(&limited(PER_DAY, "12s")), None);
        assert_eq!(retry_delay(&SdkError { status: Some(503), ..limited(PER_MINUTE, "12s") }), None);
        assert_eq!(retry_delay(&SdkError { details: Box::default(), ..limited(PER_MINUTE, "12s") }), None);
    }

    #[tokio::test]
    async fn calls_are_handed_over_and_only_a_usable_reply_is_kept() {
        for (finish, kept) in [
            ("STOP", json!([look(), {"text": "hm", "thought": true}, {"text": "after"}])),
            ("MAX_TOKENS", json!([look()])), // cut short: keep the call that ran, drop what followed it
        ] {
            local(async {
                let script = vec![
                    chunk(json!([]), None), chunk(json!([look()]), None),
                    chunk(json!([{"text": "hm", "thought": true}, {"text": "after"}]), Some(finish)),
                ];
                let (api, brain, _) = brain(vec![script]);
                let (texts, calls) = (RefCell::<Vec<String>>::default(), RefCell::<Vec<Call>>::default());
                brain.think(&|text| texts.borrow_mut().push(text.into()), &|call| calls.borrow_mut().push(call)).await.unwrap();
                assert_eq!(*texts.borrow(), ["after"]);
                assert_eq!(*calls.borrow(), [Call { id: "c1".into(), name: "look".into(), args: json!({}) }]);
                assert_eq!(*brain.history.borrow(), [json!({"role": "model", "parts": kept})]);
                assert_eq!(api.stops.get(), 1);
            }).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_per_minute_quota_is_waited_out_three_times() {
        local(async {
            let limited = || vec![Step::Fails(limited(PER_MINUTE, "12s"))];
            let (api, first, desk) = brain(vec![limited(), vec![chunk(json!([{"text": "ok"}]), Some("STOP"))]]);
            let started = Instant::now();
            first.think(&|_| {}, &|_| {}).await.unwrap();
            assert_eq!((started.elapsed(), api.sent.borrow().len()), (Duration::from_secs(13), 2));
            let notice = ("Gemini rate limit reached. Continuing in 13 s.".to_owned(), 13000, "notice".to_owned());
            assert_eq!(*crate::support::lock(&desk.captions), [notice]);

            let (api, second, _) = brain(vec![limited(), limited(), limited(), limited()]);
            assert_eq!(second.think(&|_| {}, &|_| {}).await.unwrap_err().status_code, Some(429));
            assert_eq!(api.sent.borrow().len(), 1 + RATE_LIMIT_RETRIES);
        }).await;
    }

    #[tokio::test]
    async fn a_quota_error_after_a_call_is_not_retried() {
        local(async {
            let (api, brain, _) = brain(vec![vec![chunk(json!([look()]), None), Step::Fails(limited(PER_MINUTE, "12s"))]]);
            assert!(brain.think(&|_| {}, &|_| {}).await.is_err());
            assert_eq!((api.sent.borrow().len(), brain.history.borrow().len()), (1, 1));
        }).await;
    }

    #[tokio::test(start_paused = true)]
    async fn giving_up_on_a_reply_stops_it_and_keeps_the_last_call() {
        local(async {
            let (api, brain, _) = brain(vec![vec![chunk(json!([look(), {"text": "and"}]), None), Step::Silence]]);
            let thinking = brain.think(&|_| {}, &|_| {});
            assert!(timeout(Duration::from_millis(100), thinking).await.is_err());
            assert_eq!(api.stops.get(), 1);
            assert_eq!(*brain.history.borrow(), [json!({"role": "model", "parts": [look()]})]);
            let started = Instant::now();
            brain.close().await; // the client never answers
            assert!(started.elapsed() <= Duration::from_secs(1));
        }).await;
    }

    #[test]
    fn old_screenshots_are_pruned() {
        let (_, brain, _) = brain(vec![]);
        brain.hear(&[Heard::text("go")], &["note".into()], Some(b"first"));
        let result = |id: &str| Outcome {
            call: Call { id: id.into(), name: "look".into(), args: json!({}) }, result: json!({"ok": true}), jpeg: Some(b"shot".to_vec()),
        };
        for id in ["0", "1", "2", ""] {
            brain.results(vec![result(id)]);
        }
        let mut history = brain.history.borrow_mut();
        prune(&mut history);
        assert_eq!(history[0]["parts"], json!([{"text": "note"}, {"text": "go"}, {"text": "[older screenshot removed]"}]));
        assert_eq!(history[1]["parts"][0]["function_response"], json!({
            "id": "0", "name": "look", "response": {"ok": true, "screenshot": "[older screenshot removed]"},
        }));
        let last = &history[4]["parts"][0]["function_response"];
        assert!(last.get("id").is_none());
        assert_eq!(last["parts"], json!([{"inline_data": {"mime_type": "image/jpeg", "data": "c2hvdA=="}}]));
    }

    #[test]
    fn a_long_history_is_trimmed_at_something_the_user_said() {
        let (_, brain, _) = brain(vec![]);
        let result = || Outcome { call: Call { id: String::new(), name: "look".into(), args: json!({}) }, result: json!({}), jpeg: None };
        for i in 0..=TRIM_AT {
            if i == 80 { brain.hear(&[Heard::text("kept")], &[], None) } else { brain.results(vec![result()]) }
        }
        brain.hear(&[Heard { text: None, audio: Some(b"wav".to_vec()) }], &[], None);
        let history = brain.history.borrow();
        assert_eq!(history[0]["parts"][0]["text"], "kept");
        assert_eq!(history.len(), TRIM_AT + 1 - 80 + 1);
        assert_eq!(history.last().unwrap()["parts"], json!([{"inline_data": {"mime_type": "audio/wav", "data": "d2F2"}}]));
    }

    #[test]
    fn only_the_standard_model_is_asked_to_think_little() {
        let config = generate_config("models/gemini-4-hydrogen", "sys", &[json!({"name": "look"})]);
        assert_eq!(config["thinking_config"], json!({"thinking_level": "LOW"}));
        assert_eq!(config["tools"], json!([{"function_declarations": [{"name": "look"}]}]));
        assert!(generate_config("gemini-4-live", "sys", &[]).get("thinking_config").is_none());
    }
}
