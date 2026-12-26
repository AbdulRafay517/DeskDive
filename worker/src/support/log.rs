//! One JSON object per event on stderr, and the two log files under the user's profile.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Map, Value};

use crate::desktop::system::local_time;
use crate::support::lock;
use crate::support::pyjson::{dumps, dumps_unicode};

// The timing log is a file on the user's disk, so it holds only what is listed here: never words, paths or errors.
const TIMED: [&str; 13] = [
    "model selected", "speech started", "speech ended", "heard", "early start", "early end", "history resent",
    "model warmed", "model reply", "tool call", "screen settled", "stale screen", "step",
];
const TIMING_FIELDS: [&str; 18] = [
    "model", "fast", "words", "first_call_ms", "total_ms", "sent_items", "input_tokens", "cached_tokens", "service_tier",
    "tool", "ran_ms", "calls", "skipped", "matched", "settle_ms", "changed", "cells", "reason",
];
const TIMING_LOG_BYTES: u64 = 1_000_000;
const DEBUG_LOG_BYTES: u64 = 5_000_000;
// What was said, done and answered. It reaches no other log, not even stderr, unless the user asks for a debug log.
const TRANSCRIPT: &str = "desksurf.transcript";

/// A log file that keeps one older copy of itself.
struct Rotating {
    path: PathBuf,
    file: File,
    size: u64,
    limit: u64,
}

impl Rotating {
    fn open(path: &Path, limit: u64) -> io::Result<Self> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let size = file.metadata()?.len();
        Ok(Self { path: path.to_owned(), file, size, limit })
    }

    fn write(&mut self, line: &str) -> io::Result<()> {
        let bytes = line.len() as u64 + 1;
        if self.size > 0 && self.size + bytes >= self.limit {
            let mut older = self.path.clone().into_os_string();
            older.push(".1");
            // Windows lets an open file be renamed, because Rust opens files with delete sharing.
            fs::rename(&self.path, older)?;
            *self = Self::open(&self.path, self.limit)?;
        }
        self.file.write_all(format!("{line}\n").as_bytes())?;
        self.size += bytes;
        Ok(())
    }
}

#[derive(Default)]
struct Log {
    timing: Option<Rotating>,
    debug: Option<Rotating>,
}

fn timestamp() -> String {
    let t = local_time();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02},{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// The time of day as a file name: hours, minutes, seconds and milliseconds.
pub fn time_name() -> String {
    timestamp()[11..].replace(':', "").replace(',', "-")
}

fn entry(level: &str, logger: &str, msg: &str, fields: &Value) -> Value {
    let mut entry = json!({"ts": timestamp(), "level": level, "logger": logger, "msg": msg});
    if let (Some(entry), Some(fields)) = (entry.as_object_mut(), fields.as_object()) {
        entry.extend(fields.clone());
    }
    entry
}

fn timing_entry(msg: &str, fields: &Value) -> Option<Value> {
    if !TIMED.contains(&msg) {
        return None;
    }
    let mut entry = Map::from_iter([("ts".to_owned(), timestamp().into()), ("msg".to_owned(), msg.into())]);
    entry.extend(TIMING_FIELDS.iter().filter_map(|&name| Some((name.to_owned(), fields.get(name)?.clone()))));
    Some(entry.into())
}

impl Log {
    fn event(&mut self, level: &str, logger: &str, msg: &str, fields: &Value) {
        // A log that cannot be written must not stop the agent.
        let _ = writeln!(io::stderr(), "{}", dumps_unicode(&entry(level, logger, msg, fields)));
        if let Some((log, entry)) = self.timing.as_mut().zip(timing_entry(msg, fields)) {
            let _ = log.write(&dumps(&entry));
        }
        // The app does not keep stderr, so this is the only record of what went wrong.
        if let Some(log) = self.debug.as_mut().filter(|_| level != "INFO") {
            let _ = log.write(&dumps_unicode(&entry(level, logger, msg, fields)));
        }
    }

    fn transcript(&mut self, msg: &str, fields: &Value) {
        if let Some(log) = &mut self.debug {
            let _ = log.write(&dumps_unicode(&entry("INFO", TRANSCRIPT, msg, fields)));
        }
    }

    fn open(&mut self, timing: Option<&Path>, debug: Option<&Path>) -> Vec<(&'static str, io::Error)> {
        let mut failures = Vec::new();
        let mut opened = |path: Option<&Path>, limit, missing| {
            let result = path.map(|path| Rotating::open(path, limit)).transpose();
            result.unwrap_or_else(|error| {
                failures.push((missing, error));
                None
            })
        };
        self.timing = opened(timing, TIMING_LOG_BYTES, "no timing log");
        self.debug = opened(debug, DEBUG_LOG_BYTES, "no debug log");
        failures
    }
}

static LOG: LazyLock<Mutex<Log>> = LazyLock::new(Mutex::default);

/// Opens the log files. One that cannot be opened is left out.
pub fn init(timing: Option<&Path>, debug: Option<&Path>) {
    let failures = lock(&LOG).open(timing, debug);
    for (msg, error) in failures {
        warning("desksurf.logging_config", msg, json!({"error_type": format!("{:?}", error.kind())}));
    }
}

fn event(level: &str, logger: &str, msg: &str, fields: Value) {
    #[cfg(test)]
    recorded::add(msg, &fields);
    lock(&LOG).event(level, logger, msg, &fields);
}

pub fn info(logger: &str, msg: &str, fields: Value) {
    event("INFO", logger, msg, fields);
}

pub fn warning(logger: &str, msg: &str, fields: Value) {
    event("WARNING", logger, msg, fields);
}

pub fn error(logger: &str, msg: &str, fields: Value) {
    event("ERROR", logger, msg, fields);
}

/// Writes to the debug log only.
pub fn transcript(msg: &str, fields: Value) {
    lock(&LOG).transcript(msg, &fields);
}

pub fn transcript_on() -> bool {
    lock(&LOG).debug.is_some()
}

/// Where the debug log keeps the screenshots it refers to.
pub fn debug_shot_dir() -> Option<PathBuf> {
    lock(&LOG).debug.as_ref().map(|log| log.path.with_file_name("debug-shots"))
}

/// What the current test thread has logged.
#[cfg(test)]
pub mod recorded {
    use std::cell::RefCell;

    use serde_json::Value;

    thread_local!(static EVENTS: RefCell<Vec<(String, Value)>> = const { RefCell::new(Vec::new()) });

    pub(super) fn add(msg: &str, fields: &Value) {
        EVENTS.with_borrow_mut(|events| events.push((msg.to_owned(), fields.clone())));
    }

    pub fn take() -> Vec<(String, Value)> {
        EVENTS.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::testing::TempDir;

    fn lines(path: &Path) -> Vec<Value> {
        fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    #[test]
    fn the_timing_log_keeps_timings_but_never_what_was_said_or_done() {
        let folder = TempDir::new();
        let path = folder.path().join("logs").join("timing.log");
        let mut log = Log::default();
        assert!(log.open(Some(&path), None).is_empty());
        log.event("INFO", "t", "heard", &json!({"text": "my private words"}));
        log.event("INFO", "t", "tool call", &json!({"tool": "type_text", "error": "secret detail", "ran_ms": 12, "tool_args": {}}));
        log.event("INFO", "t", "something private in an unknown message", &json!({}));
        log.event("WARNING", "t", "model request failed", &json!({"exc": "sk-secret"}));
        let mut written = lines(&path);
        for line in &mut written {
            assert_eq!(line.as_object_mut().unwrap().shift_remove("ts").unwrap().as_str().unwrap().len(), 23);
        }
        assert_eq!(written, [json!({"msg": "heard"}), json!({"msg": "tool call", "tool": "type_text", "ran_ms": 12})]);
    }

    #[test]
    fn an_unwritable_log_does_not_stop_the_agent() {
        let folder = TempDir::new();
        let blocker = folder.path().join("file");
        fs::write(&blocker, "").unwrap();
        let mut log = Log::default();
        let failures = log.open(Some(&blocker.join("timing.log")), Some(&folder.path().join("debug.log")));
        assert_eq!(failures.iter().map(|(msg, _)| *msg).collect::<Vec<_>>(), ["no timing log"]);
        log.event("INFO", "t", "heard", &json!({}));
        assert!(log.timing.is_none() && log.debug.is_some());
    }

    #[test]
    fn the_transcript_is_written_only_when_a_debug_log_is_asked_for() {
        let folder = TempDir::new();
        let (timing, debug) = (folder.path().join("timing.log"), folder.path().join("debug.log"));
        let mut log = Log::default();
        log.transcript("reply", &json!({"output": "lost"}));
        log.open(Some(&timing), Some(&debug));
        log.event("INFO", "t", "heard", &json!({}));
        log.transcript("reply", &json!({"output": [{"assistant": ["Opening Notepad."]}]}));
        let written = lines(&debug);
        assert_eq!(written.len(), 1);
        assert_eq!((&written[0]["msg"], &written[0]["logger"]), (&json!("reply"), &json!("desksurf.transcript")));
        assert_eq!(written[0]["output"], json!([{"assistant": ["Opening Notepad."]}]));
        assert_eq!(lines(&timing).len(), 1);
    }

    #[test]
    fn the_debug_log_has_what_went_wrong() {
        let folder = TempDir::new();
        let debug = folder.path().join("debug.log");
        let mut log = Log::default();
        log.open(None, Some(&debug));
        log.event("INFO", "t", "tool call", &json!({}));
        log.event("WARNING", "t", "model request failed", &json!({"exc": "429"}));
        let written = lines(&debug);
        assert_eq!(written.len(), 1);
        assert_eq!((&written[0]["level"], &written[0]["exc"]), (&json!("WARNING"), &json!("429")));
    }

    #[test]
    fn a_full_log_is_kept_once() {
        let folder = TempDir::new();
        let path = folder.path().join("timing.log");
        let mut log = Rotating::open(&path, 20).unwrap();
        for line in ["first line", "second line", "third line"] {
            log.write(line).unwrap();
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "third line\n");
        assert_eq!(fs::read_to_string(folder.path().join("timing.log.1")).unwrap(), "second line\n");
        assert_eq!(Rotating::open(&path, 20).unwrap().size, 11);
    }
}
