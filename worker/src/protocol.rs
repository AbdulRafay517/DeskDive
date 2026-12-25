//! The private control channel to the Windows app: one JSON object per line, both ways.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::rc::Rc;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, Notify};
use tokio::time::timeout;

use crate::session::control::{Controller, Status};
use crate::settings::Settings;
use crate::support::{log, LocalFuture};
use crate::support::pyjson::dumps_compact;
use crate::tools::overlay_host::OverlayHost;

const LOG: &str = "desksurf.desktop_worker";
const VERSION: i64 = 1;
const MAX_FRAME: usize = 65536;
const MAX_ID: i64 = 2_147_483_647;
const QUEUED_FRAMES: usize = 256;
const FINISH: Duration = Duration::from_secs(1);
const SETTINGS: [&str; 10] = [
    "GEMINI_API_KEY",
    "OPENAI_API_KEY",
    "DESKSURF_MODEL",
    "DESKSURF_BACKEND",
    "DESKSURF_BROWSER_MCP_URL",
    "DESKSURF_RAYCAST_HOTKEY",
    "DESKSURF_START_HOTKEY",
    "DESKSURF_TRANSCRIBE_MODEL",
    "DESKSURF_REASONING",
    "DESKSURF_SPEED",
];

/// The host sent an invalid frame or the channel cannot carry more frames.
#[derive(Debug, PartialEq)]
pub struct ProtocolError(&'static str);

type SettingValues = HashMap<String, Option<String>>;

#[derive(Debug, PartialEq)]
enum Command {
    GetState,
    ValidateSettings(SettingValues),
    TakeControl,
    GiveControl(SettingValues),
    Shutdown,
}

#[derive(Debug, PartialEq)]
pub struct Request {
    id: i64,
    command: Command,
}

/// JSON in which no object repeats a field. serde_json alone keeps the last one.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = Strict;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON without repeated fields")
            }
            fn visit_unit<E>(self) -> Result<Strict, E> {
                Ok(Strict(Value::Null))
            }
            fn visit_bool<E>(self, value: bool) -> Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_i64<E>(self, value: i64) -> Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_u64<E>(self, value: u64) -> Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_f64<E>(self, value: f64) -> Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_str<E>(self, value: &str) -> Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Strict, A::Error> {
                let mut list = Vec::new();
                while let Some(Strict(item)) = items.next_element()? {
                    list.push(item);
                }
                Ok(Strict(list.into()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Strict, A::Error> {
                let mut object = Map::new();
                while let Some((name, Strict(value))) = fields.next_entry::<String, _>()? {
                    if object.insert(name, value).is_some() {
                        return Err(A::Error::custom("duplicate field"));
                    }
                }
                Ok(Strict(object.into()))
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

fn read_settings(request: &Map<String, Value>) -> Result<SettingValues, ProtocolError> {
    let Some(settings) = request.get("settings") else { return Ok(HashMap::new()) };
    let settings = settings.as_object().ok_or(ProtocolError("invalid settings"))?;
    if settings.keys().any(|name| !SETTINGS.contains(&name.as_str())) {
        return Err(ProtocolError("invalid settings"));
    }
    let text = |(name, value): (&String, &Value)| match value {
        Value::Null => Ok((name.clone(), None)),
        Value::String(text) => Ok((name.clone(), Some(text.clone()))),
        _ => Err(ProtocolError("invalid setting value")),
    };
    settings.iter().map(text).collect()
}

/// Reads one line from the host, newline included.
pub fn read_request(frame: &[u8]) -> Result<Request, ProtocolError> {
    if frame.len() > MAX_FRAME || !frame.ends_with(b"\n") {
        return Err(ProtocolError("invalid frame"));
    }
    let Strict(request) = serde_json::from_slice(frame).map_err(|_| ProtocolError("invalid JSON"))?;
    let request = request.as_object().ok_or(ProtocolError("invalid request"))?;
    let field = |name: &str| request.get(name);
    if field("version").and_then(Value::as_i64) != Some(VERSION) {
        return Err(ProtocolError("invalid protocol version"));
    }
    let id = field("id").and_then(Value::as_i64).filter(|id| (1..=MAX_ID).contains(id));
    let id = id.ok_or(ProtocolError("invalid request ID"))?;
    let mode = field("mode").and_then(Value::as_str);
    let (command, extra): (_, &[&str]) = match field("command").and_then(Value::as_str) {
        Some("get_state") => (Command::GetState, &[]),
        Some("shutdown") => (Command::Shutdown, &[]),
        Some("validate_settings") => (Command::ValidateSettings(HashMap::new()), &["settings"]),
        Some("set_mode") if mode == Some("user") => (Command::TakeControl, &["mode"]),
        Some("set_mode") if mode == Some("agent") => (Command::GiveControl(HashMap::new()), &["mode", "settings"]),
        Some("set_mode") => return Err(ProtocolError("invalid mode")),
        _ => return Err(ProtocolError("invalid command")),
    };
    if request.keys().any(|name| !["version", "id", "command"].contains(&name.as_str()) && !extra.contains(&name.as_str())) {
        return Err(ProtocolError("unexpected field"));
    }
    let command = match command {
        Command::ValidateSettings(_) => Command::ValidateSettings(read_settings(request)?),
        Command::GiveControl(_) => Command::GiveControl(read_settings(request)?),
        other => other,
    };
    Ok(Request { id, command })
}

/// What the request loop needs from session control.
pub trait Sessions {
    fn enable(&self, settings: Settings);
    fn disable(&self);
    fn status(&self) -> Status;
    fn shutdown(&self) -> LocalFuture<'_, ()>;
}

impl Sessions for Controller {
    fn enable(&self, settings: Settings) {
        Self::enable(self, settings);
    }
    fn disable(&self) {
        Self::disable(self);
    }
    fn status(&self) -> Status {
        Self::status(self)
    }
    fn shutdown(&self) -> LocalFuture<'_, ()> {
        Box::pin(Self::shutdown(self))
    }
}

/// Frames to the host, written by a thread of their own.
#[derive(Clone)]
struct Output {
    frames: SyncSender<Option<Vec<u8>>>,
    failed: Arc<Notify>,
    closed: Arc<Notify>,
}

impl Output {
    fn new(mut pipe: impl Write + Send + 'static) -> Self {
        let (frames, queue) = sync_channel::<Option<Vec<u8>>>(QUEUED_FRAMES);
        let output = Self { frames, failed: Arc::default(), closed: Arc::default() };
        let (failed, closed) = (output.failed.clone(), output.closed.clone());
        thread::spawn(move || {
            while let Ok(Some(frame)) = queue.recv() {
                if pipe.write_all(&frame).and_then(|()| pipe.flush()).is_err() {
                    failed.notify_one();
                    break;
                }
            }
            closed.notify_one();
        });
        output
    }

    fn send(&self, frame: Vec<u8>) {
        if self.frames.try_send(Some(frame)).is_err() {
            self.failed.notify_one();
        }
    }

    fn emit(&self, kind: &str, status: &Status, extra: Value) {
        let mut frame = json!({"version": VERSION, "type": kind, "state": status});
        if let (Some(frame), Value::Object(extra)) = (frame.as_object_mut(), extra) {
            frame.extend(extra);
        }
        self.send((dumps_compact(&frame) + "\n").into_bytes());
    }

    fn emit_overlay(&self, payload: Value) {
        let frame = dumps_compact(&json!({"version": VERSION, "type": "overlay", "overlay": payload})) + "\n";
        if frame.len() > MAX_FRAME {
            return log::warning(LOG, "dropped oversized overlay frame", json!({"bytes": frame.len()}));
        }
        self.send(frame.into_bytes());
    }

    /// Lets the frames already queued go out, unless the host no longer reads them.
    async fn finish(&self) {
        if self.frames.try_send(None).is_ok() {
            let _ = timeout(FINISH, self.closed.notified()).await;
        }
    }
}

fn read_frame(input: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut frame = Vec::new();
    input.take(MAX_FRAME as u64 + 1).read_until(b'\n', &mut frame)?;
    Ok(frame)
}

/// Requests from the host, in order. The channel closes at the end of input.
fn start_reader(input: impl Read + Send + 'static) -> mpsc::Receiver<Result<Request, ProtocolError>> {
    let (sender, requests) = mpsc::channel(1);
    thread::spawn(move || {
        let mut input = BufReader::new(input);
        loop {
            let request = match read_frame(&mut input) {
                Ok(frame) if frame.is_empty() => return,
                Ok(frame) => read_request(&frame),
                Err(_) => Err(ProtocolError("control channel read failed")),
            };
            let failed = request.is_err();
            if sender.blocking_send(request).is_err() || failed {
                return;
            }
        }
    });
    requests
}

/// Carries out a request. Returns what the reply says beyond the status.
fn handle(command: Command, sessions: &impl Sessions) -> Value {
    let env = |name: &str| std::env::var(name).ok();
    let (values, enabling) = match command {
        Command::GetState => return json!({}),
        Command::TakeControl | Command::Shutdown => {
            sessions.disable();
            return json!({});
        }
        Command::ValidateSettings(values) => (values, false),
        Command::GiveControl(values) => (values, true),
    };
    match Settings::from_values(&values, &env, enabling) {
        Err(error) => return json!({"issue": {"field": error.field, "message": error.message}}),
        Ok(settings) if enabling => sessions.enable(settings),
        Ok(_) => {}
    }
    json!({})
}

/// Serves the host until it closes the channel or asks for a shutdown. Returns the exit code of the worker.
/// make_sessions gets the function that tells the host about a new status.
pub async fn serve<S: Sessions>(
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    overlay: Arc<OverlayHost>,
    make_sessions: impl FnOnce(Rc<dyn Fn(&Status)>) -> S,
) -> i32 {
    let output = Output::new(output);
    if overlay.host_draws() {
        let host = output.clone();
        overlay.set_sink(Some(Arc::new(move |payload| host.emit_overlay(payload))));
    }
    let states = output.clone();
    let sessions = make_sessions(Rc::new(move |status| states.emit("state", status, json!({}))));
    output.emit("hello", &sessions.status(), json!({}));
    let mut requests = start_reader(input);
    let result = loop {
        let request = tokio::select! {
            biased;
            () = output.failed.notified() => break 1,
            request = requests.recv() => request,
        };
        let request = match request {
            None => break 0,
            Some(Err(_)) => break 1,
            Some(Ok(request)) => request,
        };
        let last = request.command == Command::Shutdown;
        let mut reply = json!({"id": request.id});
        if let (Some(reply), Value::Object(extra)) = (reply.as_object_mut(), handle(request.command, &sessions)) {
            reply.extend(extra);
        }
        output.emit("reply", &sessions.status(), reply);
        if last {
            break 0;
        }
    };
    sessions.shutdown().await;
    overlay.set_sink(None);
    output.finish().await;
    if result != 0 {
        log::warning(LOG, "desktop control channel closed unexpectedly", json!({}));
    }
    result
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::Mutex;

    use super::*;
    use crate::support::testing::local;
    use crate::support::lock;
    use crate::tools::desk::{fake::FakeDesk, Desk};
    use crate::tools::Mark;

    fn frame(id: Value, command: &str, extra: Value) -> Vec<u8> {
        let mut request = json!({"version": 1, "id": id, "command": command});
        request.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        format!("{request}\n").into_bytes()
    }

    fn agent(settings: Value) -> Value {
        json!({"mode": "agent", "settings": settings})
    }

    #[test]
    fn invalid_requests_are_rejected() {
        let mut long = vec![b' '; MAX_FRAME];
        long.push(b'\n');
        for (data, reason) in [
            (b"\xff\n".to_vec(), "invalid JSON"),
            (b"{}".to_vec(), "invalid frame"),
            (long, "invalid frame"),
            (b"[]\n".to_vec(), "invalid request"),
            (b"{\"version\":1,\"id\":1,\"id\":2,\"command\":\"get_state\"}\n".to_vec(), "invalid JSON"),
            (b"{\"version\":1.0,\"id\":1,\"command\":\"get_state\"}\n".to_vec(), "invalid protocol version"),
            (frame(json!(0), "get_state", json!({})), "invalid request ID"),
            (frame(json!(2_147_483_648_i64), "get_state", json!({})), "invalid request ID"),
            (frame(json!(true), "get_state", json!({})), "invalid request ID"),
            (frame(json!(1), "future_command", json!({})), "invalid command"),
            (frame(json!(1), "set_mode", json!({"mode": "other"})), "invalid mode"),
            (frame(json!(1), "set_mode", json!({"mode": "user", "settings": {}})), "unexpected field"),
            (frame(json!(1), "get_state", json!({"mode": "user"})), "unexpected field"),
            (frame(json!(1), "set_mode", agent(json!({"unknown": "private"}))), "invalid settings"),
            (frame(json!(1), "validate_settings", json!({"settings": {"GEMINI_API_KEY": ["private"]}})), "invalid setting value"),
        ] {
            assert_eq!(read_request(&data), Err(ProtocolError(reason)), "{}", String::from_utf8_lossy(&data[..data.len().min(80)]));
        }
        assert_eq!(read_request(&frame(json!(MAX_ID), "shutdown", json!({}))), Ok(Request { id: MAX_ID, command: Command::Shutdown }));
    }

    /// Everything the worker wrote.
    #[derive(Clone, Default)]
    struct Written(Arc<Mutex<Vec<u8>>>);

    impl Write for Written {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FakeSessions {
        status: RefCell<Status>,
        on_status: Rc<dyn Fn(&Status)>,
        on_enable: Box<dyn Fn()>,
        closed: Rc<Cell<bool>>,
    }

    fn status(generation: u32, mode: &'static str, phase: &'static str) -> Status {
        Status { generation, mode, phase, activity: None, error: None, detail: None }
    }

    impl FakeSessions {
        fn set(&self, status: Status) {
            (self.on_status)(&status);
            *self.status.borrow_mut() = status;
        }
    }

    impl Sessions for FakeSessions {
        fn enable(&self, settings: Settings) {
            assert_eq!(settings.api_key, "private");
            self.set(status(1, "agent", "starting"));
            (self.on_enable)();
        }
        fn disable(&self) {
            if self.status().mode == "agent" {
                self.set(status(1, "user", "stopped"));
            }
        }
        fn status(&self) -> Status {
            self.status.borrow().clone()
        }
        fn shutdown(&self) -> LocalFuture<'_, ()> {
            self.disable();
            self.closed.set(true);
            Box::pin(async {})
        }
    }

    /// Serves these requests. Returns the exit code and the messages written.
    async fn served(requests: Vec<u8>, overlay: Arc<OverlayHost>, on_enable: impl Fn() + 'static) -> (i32, Vec<Value>) {
        let (written, closed) = (Written::default(), Rc::new(Cell::new(false)));
        let was_closed = closed.clone();
        let code = local(serve(io::Cursor::new(requests), written.clone(), overlay, |on_status| FakeSessions {
            status: RefCell::new(status(0, "user", "stopped")),
            on_status,
            on_enable: Box::new(on_enable),
            closed,
        })).await;
        assert!(was_closed.get());
        let text = String::from_utf8(lock(&written.0).clone()).unwrap();
        assert!(!text.contains("private"));
        (code, text.lines().map(|line| serde_json::from_str(line).unwrap()).collect())
    }

    fn no_host() -> Arc<OverlayHost> {
        Arc::new(OverlayHost::new(Arc::new(FakeDesk::default()), false))
    }

    fn live() -> Value {
        agent(json!({"DESKSURF_MODEL": "gemini-4-live", "GEMINI_API_KEY": "private", "DESKSURF_BACKEND": null}))
    }

    #[tokio::test]
    async fn status_validation_and_end_of_input() {
        let requests = [
            frame(json!(1), "get_state", json!({})),
            frame(json!(2), "validate_settings", json!({"settings": {"DESKSURF_BACKEND": "private"}})),
            frame(json!(3), "validate_settings", json!({"settings": {
                "GEMINI_API_KEY": null, "DESKSURF_START_HOTKEY": "Ctrl+Alt+Space", "DESKSURF_BACKEND": null,
            }})),
            frame(json!(4), "set_mode", live()),
        ].concat();
        let (code, messages) = served(requests, no_host(), || {}).await;
        assert_eq!(code, 0);
        let kinds: Vec<&str> = messages.iter().map(|m| m["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["hello", "reply", "reply", "reply", "state", "reply", "state"]);
        assert_eq!(messages[0].to_string(),
            r#"{"version":1,"type":"hello","state":{"generation":0,"mode":"user","phase":"stopped","activity":null,"error":null,"detail":null}}"#);
        assert_eq!((&messages[1]["id"], messages[1].get("issue")), (&json!(1), None));
        assert_eq!(messages[2]["issue"]["field"], "DESKSURF_BACKEND");
        assert_eq!(messages[3].get("issue"), None);
        assert_eq!(messages[4]["state"]["phase"], "starting");
        assert_eq!(messages[6]["state"]["mode"], "user");
    }

    #[tokio::test]
    async fn a_malformed_channel_ends_the_active_session() {
        let requests = [frame(json!(1), "set_mode", live()), b"private\n".to_vec()].concat();
        let (code, messages) = served(requests, no_host(), || {}).await;
        assert_eq!((code, &messages.last().unwrap()["state"]["mode"]), (1, &json!("user")));
    }

    #[tokio::test]
    async fn shutdown_ends_the_loop_after_its_reply() {
        let requests = [frame(json!(1), "shutdown", json!({})), frame(json!(2), "get_state", json!({}))].concat();
        let (code, messages) = served(requests, no_host(), || {}).await;
        assert_eq!((code, messages.len(), &messages[1]["id"]), (0, 2, &json!(1)));
    }

    #[tokio::test]
    async fn the_host_gets_overlay_frames_until_the_channel_closes() {
        let desk = Arc::new(FakeDesk::default());
        let overlay = Arc::new(OverlayHost::new(desk.clone() as Arc<dyn Desk>, true));
        let drawing = overlay.clone();
        let (code, messages) = served(frame(json!(1), "set_mode", live()), overlay.clone(), move || {
            drawing.text("Allow: send?  Enter = yes, Esc = no", 15000, "confirm");
            drawing.mark(&Mark { shape: "circle".into(), points: vec![(100, 100)], ms: 2000, ..Mark::default() }).unwrap();
            drawing.mark(&Mark { shape: "x".repeat(MAX_FRAME), ..Mark::default() }).unwrap(); // too long to send
            drawing.clear();
        }).await;
        assert_eq!(code, 0);
        let drawn: Vec<&Value> = messages.iter().filter(|m| m["type"] == "overlay").map(|m| &m["overlay"]).collect();
        assert_eq!(drawn.iter().map(|o| o["action"].as_str().unwrap()).collect::<Vec<_>>(), ["text", "mark", "clear"]);
        assert_eq!((&drawn[0]["kind"], &drawn[1]["shape"]), (&json!("confirm"), &json!("circle")));
        overlay.clear();
        assert_eq!(desk.calls(), ["overlay_clear"]); // back to the native overlay
    }

    #[tokio::test]
    async fn a_host_that_stops_reading_ends_the_worker() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        struct Silent;
        impl Read for Silent {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                thread::sleep(Duration::from_secs(600));
                Ok(0)
            }
        }
        let sessions = |on_status| FakeSessions {
            status: RefCell::new(status(0, "user", "stopped")), on_status, on_enable: Box::new(|| {}), closed: Rc::default(),
        };
        assert_eq!(timeout(Duration::from_secs(5), local(serve(Silent, Broken, no_host(), sessions))).await, Ok(1));
    }
}
