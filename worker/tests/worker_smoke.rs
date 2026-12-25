//! Starts the built worker the way the Windows app does.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

struct Worker {
    process: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Worker {
    fn start() -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_desksurf-core"))
            .arg("--desktop-worker")
            .env("DESKSURF_HOST_OVERLAY", "1")
            .env("LOCALAPPDATA", env!("CARGO_TARGET_TMPDIR")) // the user's own logs stay as they are
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        Self { input: process.stdin.take(), process, output }
    }

    fn send(&mut self, request: Value) {
        writeln!(self.input.as_mut().unwrap(), "{request}").unwrap();
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.process.wait().unwrap().code()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.process.kill();
    }
}

#[test]
fn the_worker_says_hello_and_answers() {
    let mut worker = Worker::start();
    assert_eq!(worker.read()["type"], "hello");
    worker.send(json!({"version": 1, "id": 1, "command": "get_state"}));
    assert_eq!(worker.read()["state"]["mode"], "user");
    worker.send(json!({"version": 1, "id": 2, "command": "validate_settings", "settings": {"DESKSURF_BACKEND": "nope"}}));
    let reply = worker.read();
    assert_eq!((&reply["id"], &reply["issue"]["field"]), (&json!(2), &json!("DESKSURF_BACKEND")));
    worker.send(json!({"version": 1, "id": 3, "command": "shutdown"}));
    assert_eq!(worker.read()["id"], 3);
    assert_eq!(worker.exit_code(), Some(0));
}

#[test]
fn the_worker_ends_when_the_app_does() {
    let mut worker = Worker::start();
    worker.read();
    drop(worker.input.take());
    assert_eq!(worker.exit_code(), Some(0));
}

#[test]
fn a_broken_request_ends_the_worker_with_an_error() {
    let mut worker = Worker::start();
    worker.read();
    worker.send(json!("nonsense"));
    assert_eq!(worker.exit_code(), Some(1));
}
