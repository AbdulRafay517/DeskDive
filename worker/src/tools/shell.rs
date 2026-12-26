//! One hidden PowerShell process, reused across commands (~30 ms against ~1.7 s for a cold start).

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};
use windows::Win32::UI::Shell::IsUserAnAdmin;

use crate::desktop::hooks::control_check;
use crate::support::{b64, lock};

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT: usize = 4000;
pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ponytail: keyword check only. The real boundary is that DeskSurf never runs elevated (is_elevated at startup),
// so nothing it starts has admin rights; this just keeps the model from raising UAC prompts.
static ELEVATION: LazyLock<Regex> = LazyLock::new(|| pattern(r#"-verb\s+['"]?runas|\bsudo\b|\brunas(\.exe)?\b"#));
// ponytail: keyword check, same as above. explorer.exe is the taskbar, the desktop and every folder window at once.
static KILLS_SHELL: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"(\b(stop-process|spps|kill|taskkill|tskill)\b|\.kill\(|\bterminate\b)[^;\n]*\bexplorer\b",
        r"|\bexplorer\b[^;\n]*(\b(stop-process|spps|kill|taskkill|tskill)\b|\.kill\(|\bterminate\b)",
    ))
});

// Loads what the first commands need (process and object cmdlets, the COM shell) so that none of them waits for it.
const WARM_COMMAND: &str =
    "$null = Get-Process -Id $PID | Select-Object Id; $null = New-Object -ComObject WScript.Shell";

// Persistent read-eval loop: each stdin line is "<token> <base64-utf8-command>".
// Output is framed with "<token> <base64-utf8-json>" on stdout so stray console writes never corrupt the protocol.
const WORKER_SCRIPT: &str = r#"
$ProgressPreference = 'SilentlyContinue'
$ConfirmPreference = 'None'
[Console]::InputEncoding = [Text.Encoding]::UTF8
[Console]::OutputEncoding = [Text.Encoding]::UTF8
while ($true) {
    $line = [Console]::In.ReadLine()
    if ($null -eq $line) { break }
    $sep = $line.IndexOf(' ')
    if ($sep -lt 1) { continue }
    $tok = $line.Substring(0, $sep)
    $cmd = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($line.Substring($sep + 1)))
    $Error.Clear()
    $global:LASTEXITCODE = 0
    $ok = $true
    $out = New-Object System.Text.StringBuilder
    $err = New-Object System.Text.StringBuilder
    try {
        $sb = [scriptblock]::Create($cmd)
        & $sb 2>&1 3>&1 6>&1 | ForEach-Object {
            if ($_ -is [System.Management.Automation.ErrorRecord]) {
                [void]$err.AppendLine($_.ToString())
                $ok = $false
            } else {
                $_
            }
        } | Out-String -Stream | ForEach-Object {
            [void]$out.AppendLine($_)
        }
        if (-not $?) { $ok = $false }
    } catch {
        [void]$err.AppendLine($_.ToString())
        $ok = $false
    }
    $code = if ($global:LASTEXITCODE -and $global:LASTEXITCODE -ne 0) {
        [int]$global:LASTEXITCODE
    } elseif (-not $ok) {
        1
    } else {
        0
    }
    $payload = ConvertTo-Json -Compress @{
        exit_code = $code
        output = $out.ToString()
        errors = $err.ToString()
    }
    $b64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($payload))
    [Console]::Out.WriteLine("$tok $b64")
    [Console]::Out.Flush()
}
"#;

fn pattern(source: &str) -> Regex {
    Regex::new(&format!("(?i){source}")).expect("the pattern is a constant")
}

/// Whether DeskSurf itself runs with admin rights.
pub fn is_elevated() -> bool {
    // SAFETY: IsUserAnAdmin has no preconditions.
    unsafe { IsUserAnAdmin() }.as_bool()
}

fn refusal(command: &str) -> Option<&'static str> {
    if ELEVATION.is_match(command) {
        return Some("commands that ask for admin rights are not allowed");
    }
    KILLS_SHELL.is_match(command).then_some(
        "stopping explorer.exe takes down the taskbar, the desktop and every folder window; close the one window instead",
    )
}

fn clip(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_OUTPUT) {
        None => text.to_owned(),
        Some((end, _)) => format!("{}\n[truncated, {} chars]", &text[..end], text.chars().count()),
    }
}

pub(super) enum ShellError {
    Blocked(&'static str),
    Broken(String), // the worker died or never started
}

enum Failure {
    TimedOut,
    Error(ShellError),
}

impl From<ShellError> for Failure {
    fn from(error: ShellError) -> Self {
        Self::Error(error)
    }
}

struct Worker {
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    lines: Mutex<Receiver<Vec<u8>>>,
}

fn broken(error: impl ToString) -> ShellError {
    ShellError::Broken(error.to_string())
}

impl Worker {
    fn start() -> Result<Self, ShellError> {
        let utf16: Vec<u8> = WORKER_SCRIPT.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-NoLogo", "-EncodedCommand", &b64::encode(&utf16)])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(broken)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(broken("the PowerShell pipes are missing"));
        };
        let (sender, lines) = mpsc::channel();
        // Ends, and with it the channel, when the process does.
        thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n') {
                if line.map_or(true, |line| sender.send(line).is_err()) {
                    return;
                }
            }
        });
        Ok(Self { child: Mutex::new(child), stdin: Mutex::new(stdin), lines: Mutex::new(lines) })
    }

    fn is_alive(&self) -> bool {
        matches!(lock(&self.child).try_wait(), Ok(None))
    }

    fn kill(&self) {
        let _ = lock(&self.child).kill(); // it may be gone already
    }

    fn run(&self, command: &str, timeout: Duration) -> Result<Value, Failure> {
        static TOKEN: AtomicU64 = AtomicU64::new(0);
        let token = format!("{:x}-{:x} ", std::process::id(), TOKEN.fetch_add(1, Ordering::Relaxed));
        // Taking control back kills the worker, so a write that has passed this check cannot reach a live one afterwards.
        control_check().map_err(ShellError::Blocked)?;
        let mut stdin = lock(&self.stdin);
        stdin.write_all(format!("{token}{}\n", b64::encode(command.as_bytes())).as_bytes()).map_err(broken)?;
        stdin.flush().map_err(broken)?;
        drop(stdin);

        let end = Instant::now() + timeout;
        let lines = lock(&self.lines);
        loop {
            let line = lines.recv_timeout(end.saturating_duration_since(Instant::now())).map_err(|e| match e {
                RecvTimeoutError::Timeout => Failure::TimedOut,
                RecvTimeoutError::Disconnected => broken("PowerShell worker exited unexpectedly").into(),
            })?;
            if let Some(payload) = line.strip_prefix(token.as_bytes()) {
                return parse_reply(payload)
                    .ok_or_else(|| broken("PowerShell worker sent an unreadable reply").into());
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let mut child = lock(&self.child);
        let _ = child.kill();
        let _ = child.wait(); // a killed process ends at once
    }
}

fn parse_reply(payload: &[u8]) -> Option<Value> {
    let json = b64::decode(std::str::from_utf8(payload).ok()?)?;
    let reply: Value = serde_json::from_str(&String::from_utf8_lossy(&json)).ok()?;
    Some(json!({
        "exit_code": reply["exit_code"].as_i64().unwrap_or(0),
        "output": clip(reply["output"].as_str().unwrap_or_default()),
        "errors": clip(reply["errors"].as_str().unwrap_or_default()),
    }))
}

#[derive(Default)]
pub(super) struct Shell {
    running: Mutex<()>, // one command at a time
    worker: Mutex<Option<Arc<Worker>>>, // held only for a moment, so that stop never waits for a command
}

impl Shell {
    fn worker(&self) -> Result<Arc<Worker>, ShellError> {
        let mut worker = lock(&self.worker);
        if let Some(alive) = worker.as_ref().filter(|w| w.is_alive()) {
            return Ok(alive.clone());
        }
        control_check().map_err(ShellError::Blocked)?;
        Ok(worker.insert(Arc::new(Worker::start()?)).clone())
    }

    fn try_run(&self, command: &str, timeout: Duration) -> Result<Value, Failure> {
        let result = self.worker()?.run(command, timeout);
        if matches!(result, Err(Failure::TimedOut | Failure::Error(ShellError::Broken(_)))) {
            // ponytail: kills powershell itself; a program it started can outlive it.
            self.stop();
            *lock(&self.worker) = None;
        }
        result
    }

    fn run_within(&self, command: &str, timeout: Duration) -> Result<Value, ShellError> {
        if let Some(detail) = refusal(command) {
            return Ok(json!({"error": "refused", "detail": detail}));
        }
        let _running = lock(&self.running);
        let mut result = self.try_run(command, timeout);
        if matches!(result, Err(Failure::Error(ShellError::Broken(_)))) {
            // Retry once with a fresh worker if the previous one died (e.g. a prior command called `exit`).
            result = self.try_run(command, timeout);
        }
        match result {
            Ok(reply) => Ok(reply),
            Err(Failure::TimedOut) => {
                Ok(json!({"error": "timeout", "detail": format!("no result within {} s", timeout.as_secs())}))
            }
            Err(Failure::Error(error)) => Err(error),
        }
    }

    pub(super) fn run(&self, command: &str) -> Result<Value, ShellError> {
        self.run_within(command, TIMEOUT)
    }

    fn stop(&self) {
        if let Some(worker) = lock(&self.worker).as_ref() {
            worker.kill();
        }
    }

    fn close(&self) {
        let _running = lock(&self.running);
        *lock(&self.worker) = None;
    }
}

pub(super) static SHELL: LazyLock<Shell> = LazyLock::new(Shell::default);

/// Starts the background PowerShell worker early and runs one command in it, so that the first real command is fast.
pub fn warm() {
    let _ = SHELL.run(WARM_COMMAND); // a failure shows again, and is reported, with the first real command
}

/// Ends the running command, if any, without waiting for it.
pub fn stop() {
    SHELL.stop();
}

/// Ends the worker once no command is running.
pub fn close() {
    SHELL.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Shell {
        fn ok(&self, command: &str) -> Value {
            self.run_within(command, TIMEOUT).unwrap_or_else(|_| panic!("{command} did not run"))
        }
    }

    #[test]
    fn runs_commands_and_reports_exit_codes_and_errors() {
        let shell = Shell::default();
        assert_eq!(shell.ok("Write-Output 'héllo 😀'"), json!({"exit_code": 0, "output": "héllo 😀", "errors": ""}));
        let bad = shell.ok("Get-Item 'C:\\definitely\\not\\here'");
        assert!(bad["exit_code"] == 1 && bad["errors"] != "");
        let table = shell.ok("Get-Process -Id $PID | Select-Object Id,ProcessName | Format-Table -AutoSize");
        assert!(table["exit_code"] == 0 && table["output"].as_str().unwrap().contains("ProcessName"));
        let streams = shell.ok("Write-Host 'one'; Write-Output 'two'; Write-Warning 'three'");
        let lines: Vec<&str> = streams["output"].as_str().unwrap().lines().map(str::trim).collect();
        assert_eq!(lines, ["one", "two", "three"]);
        let split = shell.ok("Write-Host 'shown'; Write-Error 'broken'");
        assert!(split["exit_code"] == 1 && split["output"] == "shown");
        assert!(split["errors"].as_str().unwrap().contains("broken"));
    }

    #[test]
    fn a_command_that_ends_the_worker_does_not_break_the_next_one() {
        let shell = Shell::default();
        // The worker dies without an answer, also on the retry.
        assert!(matches!(shell.run_within("exit 3", TIMEOUT), Err(ShellError::Broken(_))));
        assert_eq!(shell.ok("Write-Output ok")["output"], "ok");
    }

    #[test]
    fn times_out_and_then_works_again() {
        let shell = Shell::default();
        shell.ok("Write-Output warm");
        let late = shell.run_within("Start-Sleep -Seconds 5", Duration::from_secs(1));
        assert!(late.is_ok_and(|r| r == json!({"error": "timeout", "detail": "no result within 1 s"})));
        assert_eq!(shell.ok("Write-Output ok")["output"], "ok");
    }

    #[test]
    fn stop_does_not_wait_for_the_running_command() {
        let shell = Arc::new(Shell::default());
        shell.ok("Write-Output warm");
        let running = thread::spawn({
            let shell = shell.clone();
            move || {
                let _running = lock(&shell.running);
                shell.try_run("Start-Sleep 20", TIMEOUT).is_err()
            }
        });
        while shell.running.try_lock().is_ok() {
            thread::yield_now();
        }
        let started = Instant::now();
        while !running.is_finished() {
            shell.stop();
            thread::sleep(Duration::from_millis(20));
        }
        assert!(running.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn refuses_commands_that_ask_for_admin() {
        for command in ["Start-Process notepad -Verb RunAs", "sudo net user", "runas /user:admin cmd"] {
            assert_eq!(refusal(command), Some("commands that ask for admin rights are not allowed"), "{command}");
        }
    }

    #[test]
    fn refuses_to_stop_the_windows_shell() {
        for command in [
            r#"Stop-Process -Name "explorer" -Force -ErrorAction SilentlyContinue; Start-Process "spotify:""#,
            "Get-Process explorer | Stop-Process",
            "taskkill /f /im explorer.exe",
            "(Get-Process explorer).Kill()",
        ] {
            assert!(refusal(command).is_some_and(|r| r.starts_with("stopping explorer.exe")), "{command}");
        }
    }

    #[test]
    fn other_uses_of_explorer_and_stop_process_still_run() {
        for command in [r#"Start-Process explorer "$HOME\Downloads""#, "Stop-Process -Name notepad; Start-Process explorer"] {
            assert_eq!(refusal(command), None, "{command}");
        }
    }

    #[test]
    fn clip_marks_truncation() {
        let long = "a".repeat(5000);
        assert_eq!(clip(&long), format!("{}\n[truncated, 5000 chars]", "a".repeat(4000)));
        assert_eq!(clip("  ok  "), "ok");
    }
}
