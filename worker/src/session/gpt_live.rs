//! GPT-Live as the ears of the standard agent.
//!
//! GPT-Live hears the user all the time and decides when they want something done. It cannot see the screen over this
//! connection and has no tools: it delegates to us, and the agent does the work with its own model, as it does for
//! transcribed speech. A delegation says only that there is work; what was said comes from the transcript.
//!
//! Like every reply in DeskSurf, GPT-Live's are shown and not played.

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{sleep, Instant};

use crate::model::sdk::{Kind, ResponsesApi, SdkError};
use crate::model::Heard;
use crate::session::agent::{caption_ms, Agent};
use crate::session::control::SessionError;
use crate::support::{b64, log};
use crate::tools::overlay_host::OverlayHost;
use crate::voice::audio::{MicError, SpeechEvent, SpeechEvents, WebRtcVad};
use crate::voice::ear::{EarError, OpenMic};

const LOG: &str = "desksurf.ear";
const MIC_RATE: u32 = 16000;
const MAX_RECONNECTS: usize = 5;
const RECONNECT_WINDOW: Duration = Duration::from_secs(60);
const MAX_UPDATE_CHARS: usize = 1000; // the server takes 500 tokens at a time

const INSTRUCTIONS: &str = "\
You are the voice of DeskSurf, an agent that operates the user's Windows desktop while they watch. Your words are \
shown on the screen as a short note, never played. Answer in the user's language, in one short sentence.

Backchannel policy: Make no backchannels.

Interruption policy: Stop when the user interrupts. Listen to what they say.

Delegation policy:
Backend tools:
- Desktop: sees the screen, and works in every app, window, file, setting and web page on this computer.

Delegate to the backend when:
- The user asks for anything to be done, found, opened, written or changed.
- The user asks about their computer, or about what is on the screen.
- The user adds to a request, corrects it, or says to stop, wait or cancel.
- The user answers a question the backend asked, even with a single word.
- The answer needs current information or careful reasoning.

Do not delegate when:
- The user only greets you, thanks you or makes small talk.
- The speech is not meant for you.

You cannot see the screen or act yourself. Delegate to the backend before giving an answer that depends on it, and say \
nothing while it works: the user sees its progress. Never say that something is done unless the backend has said so.";

/// How a Live session is set up.
fn session(model: &str) -> Value {
    let mut instructions = INSTRUCTIONS.to_owned();
    if model == "gpt-live-1" {
        // The first model hands work over by writing this token, and has to be told so.
        instructions = instructions
            .replace("Do not delegate when", "Do not generate <|SpawnThinking|> when")
            .replace("Delegate to the backend", "Generate <|SpawnThinking|>");
    }
    json!({
        "model": model,
        "instructions": instructions,
        "audio": {"format": {"type": "audio/pcm", "rate": MIC_RATE}},
        // The longest there is: time for quiet() to keep GPT-Live from announcing each piece of work.
        "delegation": {"type": "client", "acknowledgement_delay_ms": 800},
    })
}

fn update(delegation: Option<&str>, content: &str) -> String {
    let content: String = content.chars().take(MAX_UPDATE_CHARS).collect();
    json!({"type": "session.thinking.append", "delegation_id": delegation, "content": content}).to_string()
}

enum Ended {
    /// It dropped, or reached its longest duration. Holds the reason for the log.
    Dropped(String),
    Failed(SessionError),
}

impl From<SdkError> for Ended {
    fn from(error: SdkError) -> Self {
        if error.kind == Kind::Runtime { Self::Failed(error.into()) } else { Self::Dropped(error.origin) }
    }
}

impl From<MicError> for Ended {
    fn from(error: MicError) -> Self {
        Self::Failed(EarError::Mic(error).into())
    }
}

/// What has been said and not yet handed to the agent.
#[derive(Default)]
struct Said {
    user: RefCell<String>,
    voice: RefCell<String>,
    caption: RefCell<String>,
    delegation: RefCell<Option<String>>,
    delegated_ms: Cell<i64>, // when the last work was handed over, on the session's clock
    owed: Cell<bool>, // work was handed over before any of its words arrived
}

struct Connection<'a> {
    api: &'a dyn ResponsesApi,
    agent: &'a Agent,
    overlay: &'a OverlayHost,
    said: Said,
}

impl Connection<'_> {
    fn user_said(&self, words: &str, start_ms: i64) {
        self.said.caption.borrow_mut().clear();
        self.said.user.borrow_mut().push_str(words);
        // Transcripts can arrive after the delegation they belong to.
        if self.said.owed.get() || start_ms < self.said.delegated_ms.get() {
            self.hand_over();
        }
    }

    fn voice_said(&self, words: &str) {
        self.said.voice.borrow_mut().push_str(words);
        let mut caption = self.said.caption.borrow_mut();
        caption.push_str(words);
        // While the agent works, its own words and prompts own the caption.
        if !self.agent.busy() && !caption.trim().is_empty() {
            self.overlay.text(caption.trim(), caption_ms(&caption), "reply");
        }
    }

    /// Gives the agent what the user has said since the last time.
    fn hand_over(&self) {
        let user = self.said.user.take();
        let user = user.trim();
        self.said.owed.set(user.is_empty());
        if user.is_empty() {
            return;
        }
        let voice = self.said.voice.take();
        if !voice.trim().is_empty() {
            // What the user answers can be a question of GPT-Live's.
            self.agent.note(&format!("[the voice assistant, which cannot act, said: {}]", voice.trim()));
        }
        log::info(LOG, "heard", json!({"text": user, "words": user.split_whitespace().count()}));
        self.agent.heard(Heard::text(user));
    }

    async fn receive(&self) -> Result<Infallible, Ended> {
        loop {
            let event = self.next_event().await?;
            let words = event["delta"].as_str().unwrap_or_default();
            match event["type"].as_str().unwrap_or_default() {
                "session.input_transcript.delta" => self.user_said(words, event["start_ms"].as_i64().unwrap_or(i64::MAX)),
                "session.output_transcript.delta" => self.voice_said(words),
                "session.delegation.created" => {
                    let id = event["delegation"]["id"].as_str();
                    *self.said.delegation.borrow_mut() = id.map(Into::into);
                    self.said.delegated_ms.set(event["offset_ms"].as_i64().unwrap_or_default());
                    self.hand_over();
                    self.api.send(update(id, "")).await?; // an empty update cancels the announcement
                }
                "error" => log::warning(LOG, "GPT-Live error", event["error"].clone()),
                "session.closed" => return Err(Ended::Dropped(event["reason"].as_str().unwrap_or("closed").into())),
                _ => {}
            }
        }
    }

    async fn next_event(&self) -> Result<Value, SdkError> {
        Ok(serde_json::from_str(&self.api.recv().await?).unwrap_or_default()) // written by our own wrapper
    }

    async fn start(&self, model: &str) -> Result<(), Ended> {
        self.api.connect().await?;
        self.api.send(json!({"type": "session.start", "session": session(model)}).to_string()).await?;
        loop {
            let event = self.next_event().await?;
            match event["type"].as_str().unwrap_or_default() {
                "session.started" => return Ok(()),
                "error" => {
                    let error = &event["error"];
                    log::warning(LOG, "GPT-Live did not start", error.clone());
                    let message = error["message"].as_str().unwrap_or("GPT-Live did not start");
                    return Err(Ended::Failed(SessionError::failed("APIError", message)));
                }
                "session.closed" => return Err(Ended::Dropped(event["reason"].as_str().unwrap_or("closed").into())),
                _ => {}
            }
        }
    }

    async fn send_speech(&self, open_mic: OpenMic<'_>, ready: &dyn Fn()) -> Result<Infallible, Ended> {
        let mut mic = open_mic().await?;
        ready();
        // For the timing log only: GPT-Live decides for itself when the user has finished, and does not say when.
        let mut speech = SpeechEvents::new(WebRtcVad::default());
        loop {
            let pcm = mic.next().await?;
            for event in speech.feed(&pcm) {
                match event {
                    SpeechEvent::Start(_) => log::info(LOG, "speech started", json!({})),
                    SpeechEvent::End => log::info(LOG, "speech ended", json!({})),
                    SpeechEvent::Audio(_) => {}
                }
            }
            let audio = b64::encode(&pcm);
            self.api.send(json!({"type": "session.input_audio.append", "audio": audio}).to_string()).await?;
        }
    }

    /// Tells GPT-Live what the agent has told the user, so that it can talk about it.
    async fn send_replies(&self, replies: &mut UnboundedReceiver<String>) -> Result<Infallible, Ended> {
        while let Some(reply) = replies.recv().await {
            let delegation = self.said.delegation.borrow().clone();
            self.api.send(update(delegation.as_deref(), &reply)).await?;
        }
        std::future::pending().await
    }
}

/// Listens through GPT-Live, connecting again when it drops. Ends only with an error: at once if the first session
/// cannot start, since then the key or the model does not allow it.
pub async fn hear(
    api: &dyn ResponsesApi,
    model: &str,
    open_mic: OpenMic<'_>,
    agent: &Agent,
    overlay: &OverlayHost,
    replies: &mut UnboundedReceiver<String>,
    ready: &dyn Fn(),
) -> SessionError {
    let mut started = false;
    let mut attempts: Vec<Instant> = Vec::new();
    loop {
        let connection = Connection { api, agent, overlay, said: Said::default() };
        let session = async {
            connection.start(model).await?;
            started = true;
            log::info(LOG, "GPT-Live on", json!({"model": model}));
            tokio::select! {
                ended = connection.receive() => ended,
                ended = connection.send_speech(open_mic, ready) => ended,
                ended = connection.send_replies(replies) => ended,
            }
        };
        let ended: Result<Infallible, Ended> = session.await;
        let _ = api.disconnect().await; // it may be gone already
        let reason = match ended {
            Err(Ended::Failed(error)) => return error,
            Err(Ended::Dropped(reason)) => reason,
        };
        log::warning(LOG, "GPT-Live dropped", json!({"error_type": reason}));
        attempts.retain(|attempt| attempt.elapsed() < RECONNECT_WINDOW);
        if !started || attempts.len() >= MAX_RECONNECTS {
            return SessionError::failed(reason, "GPT-Live cannot be reached");
        }
        attempts.push(Instant::now());
        sleep(Duration::from_secs(attempts.len() as u64 - 1)).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::sync::Arc;

    use tokio::sync::mpsc;
    use tokio::time::timeout;

    use super::*;
    use crate::model::{Brain, Call, ModelError, Outcome};
    use crate::session::dispatch::testing::context;
    use crate::support::testing::local;
    use crate::support::{lock, LocalFuture};
    use crate::tools::desk::fake::FakeDesk;
    use crate::voice::audio::Mic;

    type Answer<T> = LocalFuture<'static, Result<T, SdkError>>;

    /// Hands out one list of events per connection, then breaks it. A null stays silent.
    #[derive(Default)]
    struct FakeLive {
        sessions: RefCell<VecDeque<VecDeque<Value>>>,
        current: RefCell<VecDeque<Value>>,
        sent: RefCell<Vec<Value>>,
    }

    impl ResponsesApi for FakeLive {
        fn connect(&self) -> Answer<()> {
            *self.current.borrow_mut() = self.sessions.borrow_mut().pop_front().unwrap_or_default();
            Box::pin(async { Ok(()) })
        }
        fn send(&self, request: String) -> Answer<()> {
            self.sent.borrow_mut().push(serde_json::from_str(&request).unwrap());
            Box::pin(async { Ok(()) })
        }
        fn recv(&self) -> Answer<String> {
            let event = self.current.borrow_mut().pop_front();
            Box::pin(async move {
                match event {
                    Some(Value::Null) => std::future::pending().await,
                    Some(event) => Ok(event.to_string()),
                    None => Err(SdkError {
                        kind: Kind::Connection, code: None, status: None, message: "gone".into(), details: Box::default(),
                        origin: "ConnectionClosedError".into(),
                    }),
                }
            })
        }
        fn disconnect(&self) -> Answer<()> {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> Answer<()> {
            Box::pin(async { Ok(()) })
        }
    }

    /// Remembers what it is told and answers "Done.".
    #[derive(Default)]
    struct FakeBrain(RefCell<Vec<String>>);

    impl Brain for FakeBrain {
        fn warm(&self) -> LocalFuture<'_, ()> {
            Box::pin(async {})
        }
        fn hear(&self, heard: &[Heard], notes: &[String], _: Option<&[u8]>) {
            self.0.borrow_mut().extend(notes.iter().cloned().chain(heard.iter().filter_map(|heard| heard.text.clone())));
        }
        fn results(&self, _: Vec<Outcome>) {}
        fn think<'a>(&'a self, on_text: &'a dyn Fn(&str), _: &'a dyn Fn(Call)) -> LocalFuture<'a, Result<(), ModelError>> {
            on_text("Done.");
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> LocalFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    fn started() -> Value {
        json!({"type": "session.started"})
    }

    fn user(words: &str, start_ms: i64) -> Value {
        json!({"type": "session.input_transcript.delta", "delta": words, "start_ms": start_ms, "end_ms": start_ms + 200})
    }

    fn voice(words: &str) -> Value {
        json!({"type": "session.output_transcript.delta", "delta": words, "start_ms": 0, "end_ms": 1})
    }

    fn delegated(id: &str, offset_ms: i64) -> Value {
        json!({"type": "session.delegation.created", "offset_ms": offset_ms, "delegation": {"id": id, "target": "client"}})
    }

    struct Played {
        told: Vec<String>, // what the agent's model was told
        sent: Vec<Value>, // without the microphone's audio
        audio: usize,
        captions: Vec<String>,
        ended: Option<SessionError>,
    }

    async fn play(sessions: Vec<Vec<Value>>) -> Played {
        play_with(sessions, &[1, 0]).await
    }

    async fn play_with(sessions: Vec<Vec<Value>>, audio: &[u8]) -> Played {
        let api = FakeLive { sessions: RefCell::new(sessions.into_iter().map(Into::into).collect()), ..FakeLive::default() };
        let desk = Arc::new(FakeDesk::default());
        let ctx = Rc::new(context(&desk));
        let brain = Rc::new(FakeBrain::default());
        let (tell, mut replies) = mpsc::unbounded_channel();
        let agent = Agent::new(brain.clone(), ctx.clone()).telling(tell);
        let open_mic = || -> LocalFuture<'static, Result<Mic, MicError>> {
            let (sender, chunks) = mpsc::unbounded_channel();
            sender.send(audio.to_vec()).unwrap();
            std::mem::forget(sender); // stays on
            Box::pin(async { Ok(Mic::fake(chunks)) })
        };
        let ended = local(async {
            let session = async {
                tokio::select! {
                    ended = hear(&api, "gpt-live-1.2", &open_mic, &agent, &ctx.overlay, &mut replies, &|| {}) => ended,
                    _ = agent.run() => panic!("control was not taken back"),
                }
            };
            timeout(Duration::from_millis(500), session).await.ok()
        }).await;
        let (audio, sent) = api.sent.take().into_iter().partition::<Vec<_>, _>(|event| event["type"] == "session.input_audio.append");
        let captions = lock(&desk.captions).iter().map(|(text, ..)| text.clone()).collect();
        Played { told: brain.0.take(), sent, audio: audio.len(), captions, ended }
    }

    #[test]
    fn the_session_uses_our_own_agent_and_the_microphones_format() {
        let session_1_2 = session("gpt-live-1.2");
        assert_eq!(session_1_2["model"], "gpt-live-1.2");
        assert_eq!(session_1_2["audio"], json!({"format": {"type": "audio/pcm", "rate": 16000}}));
        assert_eq!(session_1_2["delegation"]["type"], "client");
        assert!(!session_1_2["instructions"].as_str().unwrap().contains("SpawnThinking"));
        let first = session("gpt-live-1");
        let first = first["instructions"].as_str().unwrap();
        assert!(first.contains("\nGenerate <|SpawnThinking|> when:") && first.contains("\nDo not generate <|SpawnThinking|> when:"));
    }

    #[tokio::test]
    async fn delegated_speech_goes_to_the_agent_and_its_reply_back() {
        let played = play(vec![vec![
            started(), user("Open", 0), user(" Notepad.", 200), delegated("d1", 400), Value::Null,
        ]]).await;
        assert_eq!(played.told, ["Open Notepad."]);
        assert_eq!(played.audio, 1);
        assert_eq!(played.sent[0]["type"], "session.start");
        assert_eq!(played.sent[1..], [
            json!({"type": "session.thinking.append", "delegation_id": "d1", "content": ""}),
            json!({"type": "session.thinking.append", "delegation_id": "d1", "content": "Done."}),
        ]);
        assert!(played.ended.is_none());
    }

    #[tokio::test]
    async fn the_log_has_when_the_user_spoke() {
        // A 150 Hz buzz, which sounds like a voice to the detector, and then a pause.
        let buzz = (0..8000).map(|n| if n % 107 < 12 { 12000_i16 } else { -1500 });
        let audio: Vec<u8> = buzz.chain(std::iter::repeat_n(0, 8000)).flat_map(i16::to_le_bytes).collect();
        log::recorded::take();
        let played = play_with(vec![vec![started(), Value::Null]], &audio).await;
        assert_eq!(played.audio, 1); // everything is sent, pauses too
        let logged: Vec<String> = log::recorded::take().into_iter().map(|(msg, _)| msg).collect();
        assert_eq!(logged.iter().filter(|msg| msg.starts_with("speech")).collect::<Vec<_>>(), ["speech started", "speech ended"]);
    }

    #[tokio::test]
    async fn small_talk_is_shown_and_stays_out_of_the_agent() {
        let played = play(vec![vec![started(), user("Hi", 0), voice("Hel"), voice("lo!"), Value::Null]]).await;
        assert!(played.told.is_empty());
        assert_eq!(played.captions.last().unwrap(), "Hello!");
    }

    #[tokio::test]
    async fn an_answer_comes_with_the_question() {
        let played = play(vec![vec![
            started(), voice("Which browser?"), user("Brave.", 900), delegated("d1", 1200), Value::Null,
        ]]).await;
        assert_eq!(played.told, ["[the voice assistant, which cannot act, said: Which browser?]", "Brave."]);
    }

    #[tokio::test]
    async fn words_that_arrive_after_their_delegation_are_not_lost() {
        let none_yet = play(vec![vec![started(), delegated("d1", 900), user("Stop.", 900), Value::Null]]).await;
        assert_eq!(none_yet.told, ["Stop."]);
        let some = play(vec![vec![
            started(), user("Open the", 0), delegated("d1", 900), user(" browser.", 600), user(" Thanks.", 2000), Value::Null,
        ]]).await;
        assert_eq!(some.told.join(" ").replace("[said while you were working] ", ""), "Open the browser.");
    }

    #[tokio::test]
    async fn a_model_the_key_may_not_use_ends_the_session() {
        let refused = json!({"type": "error", "error": {"code": "model_not_found", "message": "no access"}});
        let ended = play(vec![vec![refused]]).await.ended;
        assert_eq!(ended, Some(SessionError::failed("APIError", "no access")));
        assert!(play(vec![vec![]]).await.ended.is_some()); // nor is a first connection that fails tried again
    }

    #[tokio::test]
    async fn a_session_that_ends_is_followed_by_another() {
        let expired = json!({"type": "session.closed", "reason": "expired"});
        let played = play(vec![vec![started(), expired], vec![started(), user("Go.", 0), delegated("d2", 300), Value::Null]]).await;
        assert_eq!(played.told, ["Go."]);
        assert!(played.ended.is_none());
    }
}
