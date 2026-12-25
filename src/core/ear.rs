//! Turns the microphone into Heard items for the standard backend while everything else keeps running.
//!
//! With an OpenAI key, speech streams to a live transcription session as it is spoken and each clause is committed at
//! the pause that ends it, so its transcript is ready moments after the user stops. Without one, each clause is handed
//! over as audio for a model that can hear (Gemini).

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::sleep;

use super::audio::{to_realtime_rate, wav, Mic, MicError, SpeechEvent, SpeechEvents, WebRtcVad};
use super::brain::Heard;
use super::control::{LocalFuture, SessionError};
use super::log;
use super::sdk::{Kind, SdkError, TranscriptionApi};

const LOG: &str = "desksurf.ear";
const REALTIME_RATE: usize = 24000;
const MIN_COMMIT_BYTES: usize = REALTIME_RATE * 2 / 10; // the server rejects a commit of under 100 ms
const RECONNECT: Duration = Duration::from_secs(1);
const TRANSCRIBE_PROMPT: &str = "Windows desktop voice commands. Common apps and sites: \
    Spotify, Brave, Chrome, Edge, YouTube, Discord, VS Code, PowerShell, Raycast, Terminal, Explorer, Notepad, Slack, GitHub.";

#[derive(Debug, PartialEq)]
pub enum EarError {
    Mic(MicError),
    Sdk(SdkError),
}

impl From<MicError> for EarError {
    fn from(error: MicError) -> Self {
        Self::Mic(error)
    }
}

impl From<SdkError> for EarError {
    fn from(error: SdkError) -> Self {
        Self::Sdk(error)
    }
}

impl From<EarError> for SessionError {
    fn from(error: EarError) -> Self {
        match error {
            EarError::Mic(error) => Self::failed("PortAudioError", error),
            EarError::Sdk(error) => Self::failed(error.origin.clone(), error),
        }
    }
}

/// Turns the microphone on.
pub type OpenMic<'a> = &'a dyn Fn() -> LocalFuture<'static, Result<Mic, MicError>>;

/// Who hears what the user says.
pub struct Listener<'a> {
    pub heard: &'a dyn Fn(Heard),
    /// The words so far, while the user is still speaking.
    pub words: Option<&'a dyn Fn(&str)>,
    /// The microphone is on and what it hears is being listened to.
    pub ready: &'a dyn Fn(),
}

fn transcription_session(model: &str) -> Value {
    json!({
        "type": "transcription",
        "audio": {
            "input": {
                "format": {"type": "audio/pcm", "rate": REALTIME_RATE},
                "transcription": {"model": model, "language": "en", "prompt": TRANSCRIBE_PROMPT},
                "turn_detection": null, // live transcription models have no VAD; we commit at each pause
            },
        },
    })
}

/// What was heard so far without the last word, which may still grow ("Not" -> "Notepad").
fn settled_words(text: &str) -> &str {
    let text = text.trim();
    if text.ends_with(['.', '?', '!']) { text } else { text.rsplit_once(' ').map_or("", |(settled, _)| settled) }
}

/// Listens through a live transcription session, which is opened again whenever it drops. Ends only with an error.
pub async fn hear_with_openai(
    api: &dyn TranscriptionApi,
    model: &str,
    open_mic: OpenMic<'_>,
    listener: &Listener<'_>,
) -> EarError {
    loop {
        let session = async {
            api.connect(transcription_session(model).to_string()).await?;
            log::info(LOG, "live transcription on", json!({"model": model}));
            tokio::select! {
                sent = send_speech(api, open_mic, listener) => sent,
                received = receive_transcripts(api, listener) => received,
            }
        };
        match session.await {
            Err(EarError::Sdk(error)) if error.kind != Kind::Runtime => {
                log::warning(LOG, "live transcription dropped, reconnecting", json!({"error_type": error.origin}));
            }
            Err(error) => return error,
            Ok(()) => {}
        }
        sleep(RECONNECT).await;
    }
}

async fn send_speech(api: &dyn TranscriptionApi, open_mic: OpenMic<'_>, listener: &Listener<'_>) -> Result<(), EarError> {
    let mut mic = open_mic().await?;
    (listener.ready)();
    let mut speech = SpeechEvents::new(WebRtcVad::default());
    let mut sent = 0;
    loop {
        for event in speech.feed(&mic.next().await?) {
            send_event(api, event, &mut sent).await?;
        }
    }
}

async fn send_event(api: &dyn TranscriptionApi, event: SpeechEvent, sent: &mut usize) -> Result<(), SdkError> {
    let pcm = match event {
        SpeechEvent::End => {
            log::info(LOG, "speech ended", json!({}));
            let long_enough = std::mem::take(sent) >= MIN_COMMIT_BYTES;
            return if long_enough { api.commit().await } else { api.clear().await };
        }
        SpeechEvent::Start(pcm) => {
            log::info(LOG, "speech started", json!({}));
            pcm
        }
        SpeechEvent::Audio(pcm) => pcm,
    };
    let audio = to_realtime_rate(&pcm);
    *sent += audio.len();
    api.append(audio).await
}

async fn receive_transcripts(api: &dyn TranscriptionApi, listener: &Listener<'_>) -> Result<(), EarError> {
    let mut so_far: HashMap<String, String> = HashMap::new();
    let words = |words: &str| {
        if let Some(on_words) = listener.words {
            on_words(words);
        }
    };
    loop {
        let event: Value = serde_json::from_str(&api.recv().await?).unwrap_or_default(); // written by our own wrapper
        let text = |name: &str| event[name].as_str().unwrap_or_default();
        match text("type") {
            "conversation.item.input_audio_transcription.delta" => {
                let heard = so_far.entry(text("item_id").into()).or_default();
                *heard += text("delta");
                words(settled_words(heard));
            }
            "conversation.item.input_audio_transcription.completed" => {
                so_far.remove(text("item_id"));
                let transcript = text("transcript").trim();
                if transcript.is_empty() {
                    words("");
                } else {
                    let count = transcript.split_whitespace().count();
                    log::info(LOG, "heard", json!({"text": transcript, "words": count}));
                    (listener.heard)(Heard::text(transcript));
                }
            }
            "error" => log::warning(LOG, "live transcription error", json!({"error": event["error"]["message"]})),
            _ => {}
        }
    }
}

/// Hands over each clause as a recording. Ends only with an error.
pub async fn hear_audio(open_mic: OpenMic<'_>, listener: &Listener<'_>) -> EarError {
    let listening = async {
        let mut mic = open_mic().await?;
        (listener.ready)();
        let mut speech = SpeechEvents::new(WebRtcVad::default());
        let mut recording = Vec::new();
        loop {
            for event in speech.feed(&mic.next().await?) {
                match event {
                    SpeechEvent::Start(pcm) | SpeechEvent::Audio(pcm) => recording.extend(pcm),
                    SpeechEvent::End => {
                        (listener.heard)(Heard { text: None, audio: Some(wav(&std::mem::take(&mut recording))) });
                    }
                }
            }
        }
    };
    let stopped: Result<std::convert::Infallible, MicError> = listening.await;
    match stopped {
        Err(error) => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    use tokio::sync::mpsc;

    use super::*;
    use crate::core::testing::golden_json;

    type Answer<T> = LocalFuture<'static, Result<T, SdkError>>;

    /// Records what is sent. Hands out events, then breaks the connection or stays silent.
    #[derive(Default)]
    struct FakeTranscription {
        events: RefCell<VecDeque<Value>>,
        breaks: bool,
        sent: RefCell<Vec<String>>,
    }

    fn done() -> Answer<()> {
        Box::pin(async { Ok(()) })
    }

    fn gone() -> SdkError {
        SdkError {
            kind: Kind::Connection, code: None, status: None, message: "gone".into(), details: Box::default(),
            origin: "ConnectionClosedError".into(),
        }
    }

    impl FakeTranscription {
        fn log(&self, call: impl Into<String>) -> Answer<()> {
            self.sent.borrow_mut().push(call.into());
            done()
        }
    }

    impl TranscriptionApi for FakeTranscription {
        fn connect(&self, _: String) -> Answer<()> {
            self.log("connect")
        }
        fn append(&self, pcm: Vec<u8>) -> Answer<()> {
            self.log(format!("append {}", pcm.len()))
        }
        fn commit(&self) -> Answer<()> {
            self.log("commit")
        }
        fn clear(&self) -> Answer<()> {
            self.log("clear")
        }
        fn recv(&self) -> Answer<String> {
            match self.events.borrow_mut().pop_front() {
                Some(event) => Box::pin(async move { Ok(event.to_string()) }),
                None if self.breaks => Box::pin(async { Err(gone()) }),
                None => Box::pin(std::future::pending()),
            }
        }
        fn close(&self) -> Answer<()> {
            done()
        }
    }

    #[test]
    fn the_session_matches_the_python_worker() {
        assert_eq!(transcription_session("gpt-live-transcribe"), golden_json("transcription_session.json"));
    }

    #[test]
    fn only_finished_words_are_used_early() {
        for (heard, settled) in [
            ("", ""),
            ("Open", ""),
            ("Open Not", "Open"), // "Not" may still become "Notepad"
            ("Open Notepad and", "Open Notepad"),
            ("Open Notepad.", "Open Notepad."),
        ] {
            assert_eq!(settled_words(heard), settled);
        }
    }

    #[tokio::test]
    async fn words_are_passed_on_while_the_user_speaks() {
        let kind = "conversation.item.input_audio_transcription.";
        let delta = |item: &str, text: &str| json!({"type": format!("{kind}delta"), "item_id": item, "delta": text});
        let completed = |item: &str, text: &str| json!({"type": format!("{kind}completed"), "item_id": item, "transcript": text});
        let events = [
            delta("a", "Open"), delta("a", " Notepad"), delta("a", " and"), delta("a", " type"),
            completed("a", "Open Notepad and type hi."), delta("b", "Hm"), completed("b", " "),
        ];
        let api = FakeTranscription { events: RefCell::new(events.into()), breaks: true, ..Default::default() };
        let seen = RefCell::<Vec<String>>::default();
        let listener = Listener {
            heard: &|heard| seen.borrow_mut().push(format!("final: {}", heard.text.unwrap())),
            words: Some(&|words| seen.borrow_mut().push(words.into())),
            ready: &|| {},
        };
        assert_eq!(receive_transcripts(&api, &listener).await, Err(gone().into()));
        // A transcript that turns out empty clears what was heard, so nothing keeps waiting for it.
        assert_eq!(*seen.borrow(), ["", "Open", "Open Notepad", "Open Notepad and", "final: Open Notepad and type hi.", "", ""]);
    }

    #[tokio::test]
    async fn a_short_utterance_is_cleared_not_committed() {
        let api = FakeTranscription::default();
        let mut sent = 0;
        // 20 ms at 16 kHz become 960 bytes at 24 kHz: five of them reach the 4800 the server wants.
        for frames in [4, 5] {
            for _ in 0..frames {
                send_event(&api, SpeechEvent::Audio(vec![0; 640]), &mut sent).await.unwrap();
            }
            send_event(&api, SpeechEvent::End, &mut sent).await.unwrap();
        }
        let sent: Vec<String> = api.sent.take().into_iter().filter(|call| !call.starts_with("append")).collect();
        assert_eq!(sent, ["clear", "commit"]);
    }

    fn silent_listener<'a>() -> Listener<'a> {
        Listener { heard: &|_| {}, words: None, ready: &|| {} }
    }

    #[tokio::test]
    async fn a_microphone_that_fails_ends_listening_with_an_error() {
        let unplugged = || -> LocalFuture<'static, Result<Mic, MicError>> {
            let (sender, chunks) = mpsc::unbounded_channel();
            sender.send(vec![0; 1280]).unwrap();
            Box::pin(async { Ok(Mic::fake(chunks)) })
        };
        assert_eq!(hear_audio(&unplugged, &silent_listener()).await, EarError::Mic(MicError::Lost));
        let api = FakeTranscription::default();
        assert_eq!(hear_with_openai(&api, "m", &unplugged, &silent_listener()).await, EarError::Mic(MicError::Lost));
        let missing = || -> LocalFuture<'static, Result<Mic, MicError>> {
            Box::pin(async { Err(MicError::Unavailable("none".into())) })
        };
        let ready = Cell::new(false);
        let listener = Listener { ready: &|| ready.set(true), ..silent_listener() };
        assert_eq!(hear_audio(&missing, &listener).await, EarError::Mic(MicError::Unavailable("none".into())));
        assert!(!ready.get());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_session_is_opened_again_after_a_second() {
        let api = FakeTranscription { breaks: true, ..Default::default() };
        let quiet = || -> LocalFuture<'static, Result<Mic, MicError>> { Box::pin(std::future::pending()) };
        let listener = silent_listener();
        let listening = hear_with_openai(&api, "m", &quiet, &listener);
        assert!(tokio::time::timeout(Duration::from_millis(2500), listening).await.is_err());
        assert_eq!(*api.sent.borrow(), ["connect"; 3]);
    }
}
