//! Python inside the worker. Needs a Python 3.12 with the SDK packages: see "Run tests and linters" in the
//! development guide.

use std::ffi::CString;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use desksurf_native::model::sdk::{self, Kind, SdkError};
use pyo3::prelude::*;
use serde_json::json;

const PROBE: &str = r#"
import asyncio
from desksurf_sdk.errors import SdkError

class Probe:
    def __init__(self):
        self.events = []
    async def echo(self, value):
        await asyncio.sleep(0)
        return value
    async def size(self, data):
        return f"{type(data).__name__} {len(data)}"
    async def nothing(self):
        return None
    async def fail(self):
        raise SdkError("api", "slow down", code="slow_down", status=429, details='{"a": 1}', origin="RateLimitError")
    async def drop(self):
        raise SdkError("connection", "gone")
    async def crash(self):
        raise KeyError("x")
    async def forever(self):
        self.answer = asyncio.Future()  # held by the object, as a connection holds what it waits for
        await self.answer
    async def note(self, name):
        self.events.append(name)
    async def noted(self):
        return ",".join(self.events)
"#;

fn probe() -> Py<PyAny> {
    sdk::start().unwrap();
    sdk::start().unwrap(); // the second time there is nothing left to do
    Python::attach(|py| {
        let source = CString::new(PROBE).unwrap();
        let module = PyModule::from_code(py, &source, c"probe.py", c"probe").unwrap();
        module.getattr("Probe").unwrap().call0().unwrap().unbind()
    })
}

#[tokio::test]
async fn awaits_a_python_coroutine() {
    let probe = probe();
    assert_eq!(sdk::call::<String>(&probe, "echo", ("héllo",)).await.unwrap(), "héllo");
    assert_eq!(sdk::call::<Option<String>>(&probe, "nothing", ()).await.unwrap(), None);
}

#[tokio::test]
async fn an_sdk_error_keeps_its_fields() {
    let probe = probe();
    let error = sdk::call::<()>(&probe, "fail", ()).await.unwrap_err();
    assert_eq!(error, SdkError {
        kind: Kind::Api,
        code: Some("slow_down".into()),
        status: Some(429),
        message: "slow down".into(),
        details: Box::new(json!({"a": 1})),
        origin: "RateLimitError".into(),
    });
    assert_eq!(sdk::call::<()>(&probe, "drop", ()).await.unwrap_err().kind, Kind::Connection);
    let crash = sdk::call::<()>(&probe, "crash", ()).await.unwrap_err();
    assert_eq!((crash.kind, crash.origin.as_str()), (Kind::Runtime, "KeyError"));
}

#[test]
fn a_missing_package_is_a_runtime_error_not_a_crash() {
    sdk::start().unwrap();
    let error = sdk::import("desksurf_no_such_sdk").unwrap_err();
    assert_eq!((error.kind, error.origin.as_str()), (Kind::Runtime, "ModuleNotFoundError"));
}

#[tokio::test]
async fn giving_up_on_a_call_leaves_the_loop_usable() {
    let probe = probe();
    let endless = sdk::call::<()>(&probe, "forever", ());
    assert!(tokio::time::timeout(Duration::from_millis(50), endless).await.is_err());
    assert_eq!(sdk::call::<String>(&probe, "echo", ("still here",)).await.unwrap(), "still here");
}

#[tokio::test]
async fn calls_start_in_the_order_they_were_made_even_when_nobody_waits() {
    let probe = probe();
    for name in ["disconnect", "connect", "send"] {
        drop(sdk::call::<()>(&probe, "note", (name,)));
    }
    assert_eq!(sdk::call::<String>(&probe, "noted", ()).await.unwrap(), "disconnect,connect,send");
}

#[test]
fn both_wrappers_load() {
    sdk::Wrapper::responses("key").unwrap();
    sdk::Wrapper::transcription("key").unwrap();
    sdk::Wrapper::generate("key", "gemini-4-hydrogen", "{}").unwrap();
    sdk::Wrapper::live("key").unwrap();
    let error = sdk::Wrapper::generate("key", "gemini-4-hydrogen", "not json").err().unwrap();
    assert_eq!(error.kind, Kind::Runtime);
}

#[test]
#[ignore = "started by python_starts_while_the_control_channel_is_being_read"]
fn read_the_control_channel_and_start_python() {
    let (input, _output) = desksurf_native::take_stdio().unwrap();
    let (first, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(input).lines() {
            let _ = first.send(line);
        }
    });
    read.recv().unwrap().unwrap();
    sdk::start().unwrap();
    std::process::exit(7);
}

/// Python looks at the standard handles when it starts. Windows makes that wait for a read of the same pipe to end.
#[test]
fn python_starts_while_the_control_channel_is_being_read() {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "read_the_control_channel_and_start_python"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "hello").unwrap();
    let start = Instant::now();
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break Some(status),
            None if start.elapsed() > Duration::from_secs(30) => break None,
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let _ = child.kill();
    assert_eq!(status.and_then(|status| status.code()), Some(7));
}
