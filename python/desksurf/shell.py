import atexit
import base64
import ctypes
import json
import queue
import re
import subprocess
import sys
import threading
import time
import uuid
from collections.abc import Callable
from contextlib import AbstractContextManager, nullcontext, suppress

_TIMEOUT_S = 30.0
_MAX_OUTPUT = 4000
# ponytail: keyword check only. The real boundary is that DeskSurf never runs elevated (is_elevated at startup),
# so nothing it starts has admin rights; this just keeps the model from raising UAC prompts.
_ELEVATION = re.compile(r"-verb\s+['\"]?runas|\bsudo\b|\brunas(\.exe)?\b", re.IGNORECASE)
# ponytail: keyword check, same as above. explorer.exe is the taskbar, the desktop and every folder window at once.
_KILLS_SHELL = re.compile(
    r"(\b(stop-process|spps|kill|taskkill|tskill)\b|\.kill\(|\bterminate\b)[^;\n]*\bexplorer\b"
    r"|\bexplorer\b[^;\n]*(\b(stop-process|spps|kill|taskkill|tskill)\b|\.kill\(|\bterminate\b)",
    re.IGNORECASE,
)
_NO_WINDOW = subprocess.CREATE_NO_WINDOW if sys.platform == "win32" else 0

# Persistent read-eval loop: each stdin line is "<token> <base64-utf8-command>".
# Output is framed with "<token> <base64-utf8-json>" on stdout so stray console writes never corrupt the protocol.
_WORKER_SCRIPT = r"""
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
        & $sb 2>&1 | ForEach-Object {
            if ($_ -is [System.Management.Automation.ErrorRecord]) {
                [void]$err.AppendLine($_.ToString())
                $ok = $false
            } else {
                $s = if ($_ -is [string]) { $_ } else { ($_ | Out-String).TrimEnd("`r", "`n") }
                [void]$out.AppendLine($s)
            }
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
"""


def is_elevated() -> bool:
    if sys.platform != "win32":
        return False
    return bool(ctypes.windll.shell32.IsUserAnAdmin())


def _clip_text(text: str) -> str:
    text = text.strip()
    return text if len(text) <= _MAX_OUTPUT else text[:_MAX_OUTPUT] + f"\n[truncated, {len(text)} chars]"


class _PowerShellWorker:
    """Single hidden PowerShell process reused across calls (~30 ms vs ~1.7 s cold start)."""

    def __init__(self) -> None:
        encoded = base64.b64encode(_WORKER_SCRIPT.encode("utf-16-le")).decode("ascii")
        self.proc = subprocess.Popen(
            ["powershell", "-NoProfile", "-NonInteractive", "-NoLogo", "-EncodedCommand", encoded],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            creationflags=_NO_WINDOW,
        )
        self._lines: queue.Queue[bytes | None] = queue.Queue()
        self._reader = threading.Thread(target=self._pump_stdout, daemon=True)
        self._reader.start()

    def _pump_stdout(self) -> None:
        assert self.proc.stdout is not None
        try:
            for line in self.proc.stdout:
                self._lines.put(line)
        finally:
            self._lines.put(None)

    def alive(self) -> bool:
        return self.proc.poll() is None

    def run(self, command: str, timeout: float, admit: Callable[[], AbstractContextManager] = nullcontext) -> dict[str, object]:
        assert self.proc.stdin is not None
        token = uuid.uuid4().hex
        prefix = f"{token} ".encode("ascii")
        b64_cmd = base64.b64encode(command.encode("utf-8")).decode("ascii")
        with admit():
            self.proc.stdin.write(f"{token} {b64_cmd}\n".encode("ascii"))
            self.proc.stdin.flush()

        end = time.monotonic() + timeout
        while True:
            remaining = end - time.monotonic()
            if remaining <= 0:
                raise subprocess.TimeoutExpired("powershell", timeout)
            try:
                line = self._lines.get(timeout=remaining)
            except queue.Empty:
                raise subprocess.TimeoutExpired("powershell", timeout) from None
            if line is None:
                raise BrokenPipeError("PowerShell worker exited unexpectedly")
            if line.startswith(prefix):
                raw = base64.b64decode(line[len(prefix) :].strip())
                data = json.loads(raw.decode("utf-8", errors="replace"))
                return {
                    "exit_code": int(data.get("exit_code", 0)),
                    "output": _clip_text(str(data.get("output", ""))),
                    "errors": _clip_text(str(data.get("errors", ""))),
                }

    def close(self) -> None:
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
        except OSError:
            pass
        if self.proc.poll() is None:
            self.proc.kill()
            try:
                self.proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass


_LOCK = threading.Lock()
_WORKER: _PowerShellWorker | None = None


def stop_current() -> None:
    # The active call holds _LOCK while awaiting stdout. Kill the child without
    # taking that lock so the call can unwind. Admission prevents a new command.
    worker = _WORKER
    if worker is not None:
        try:
            worker.proc.kill()
        except OSError:
            pass


def close_shell() -> None:
    global _WORKER
    with _LOCK:
        if _WORKER is not None:
            _WORKER.close()
            _WORKER = None


atexit.register(close_shell)


def _get_worker(admit: Callable[[], AbstractContextManager] = nullcontext) -> _PowerShellWorker:
    global _WORKER
    if _WORKER is None or not _WORKER.alive():
        if _WORKER is not None:
            _WORKER.close()
        with admit():
            _WORKER = _PowerShellWorker()
    return _WORKER


# Loads what the first commands need (process and object cmdlets, the COM shell) so that none of them waits for it.
_WARM_COMMAND = "$null = Get-Process -Id $PID | Select-Object Id; $null = New-Object -ComObject WScript.Shell"


def warm(admit: Callable[[], AbstractContextManager] | None = None) -> None:
    """Start the background PowerShell worker early and run one command in it, so the first real command is fast."""
    with suppress(RuntimeError):  # the user holds control: the first command starts the shell instead
        run_powershell(_WARM_COMMAND, admit=admit)


def run_powershell(command: str, *, admit: Callable[[], AbstractContextManager] | None = None) -> dict[str, object]:
    if _ELEVATION.search(command):
        return {"error": "refused", "detail": "commands that ask for admin rights are not allowed"}
    if _KILLS_SHELL.search(command):
        detail = "stopping explorer.exe takes down the taskbar, the desktop and every folder window; close the one window instead"
        return {"error": "refused", "detail": detail}
    with _LOCK:
        worker = _get_worker() if admit is None else _get_worker(admit)
        try:
            return worker.run(command, _TIMEOUT_S) if admit is None else worker.run(command, _TIMEOUT_S, admit)
        except subprocess.TimeoutExpired:
            # ponytail: kills powershell itself; a program it started can outlive it.
            worker.close()
            _reset_worker(worker)
            return {"error": "timeout", "detail": f"no result within {_TIMEOUT_S:g} s"}
        except (BrokenPipeError, OSError):
            worker.close()
            _reset_worker(worker)
            # Retry once with a fresh worker if the previous one died (e.g. a prior command called `exit`).
            fresh = _get_worker() if admit is None else _get_worker(admit)
            try:
                return fresh.run(command, _TIMEOUT_S) if admit is None else fresh.run(command, _TIMEOUT_S, admit)
            except subprocess.TimeoutExpired:
                fresh.close()
                _reset_worker(fresh)
                return {"error": "timeout", "detail": f"no result within {_TIMEOUT_S:g} s"}


def _reset_worker(worker: _PowerShellWorker) -> None:
    global _WORKER
    if _WORKER is worker:
        _WORKER = None
