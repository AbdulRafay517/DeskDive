import base64
import ctypes
import re
import subprocess
import sys

_TIMEOUT_S = 30
_MAX_OUTPUT = 4000
# ponytail: keyword check only. The real boundary is that DeskDive never runs elevated (is_elevated at startup),
# so nothing it starts has admin rights; this just keeps the model from raising UAC prompts.
_ELEVATION = re.compile(r"-verb\s+['\"]?runas|\bsudo\b|\brunas(\.exe)?\b", re.IGNORECASE)
# ponytail: keyword check, same as above. explorer.exe is the taskbar, the desktop and every folder window at once.
_KILLS_SHELL = re.compile(
    r"(\b(stop-process|spps|kill|taskkill|tskill)\b|\.kill\(|\bterminate\b)[^;\n]*\bexplorer\b"
    r"|\bexplorer\b[^;\n]*(\b(stop-process|spps|kill)\b|\.kill\(|\bterminate\b)",
    re.IGNORECASE,
)
_PRELUDE = "$ProgressPreference = 'SilentlyContinue'; [Console]::OutputEncoding = [Text.Encoding]::UTF8; "
_NO_WINDOW = subprocess.CREATE_NO_WINDOW if sys.platform == "win32" else 0


def is_elevated() -> bool:
    if sys.platform != "win32":
        return False
    return bool(ctypes.windll.shell32.IsUserAnAdmin())


def _clip(data: bytes) -> str:
    text = data.decode("utf-8", errors="replace").strip()
    return text if len(text) <= _MAX_OUTPUT else text[:_MAX_OUTPUT] + f"\n[truncated, {len(text)} chars]"


def run_powershell(command: str) -> dict[str, object]:
    if _ELEVATION.search(command):
        return {"error": "refused", "detail": "commands that ask for admin rights are not allowed"}
    if _KILLS_SHELL.search(command):
        detail = "stopping explorer.exe takes down the taskbar, the desktop and every folder window; close the one window instead"
        return {"error": "refused", "detail": detail}
    # -EncodedCommand avoids every quoting problem between Python, the command line and PowerShell.
    encoded = base64.b64encode((_PRELUDE + command).encode("utf-16-le")).decode("ascii")
    try:
        done = subprocess.run(
            ["powershell", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
            capture_output=True,
            stdin=subprocess.DEVNULL,
            timeout=_TIMEOUT_S,
            creationflags=_NO_WINDOW,
            check=False,
        )
    except subprocess.TimeoutExpired:
        # ponytail: kills powershell itself; a program it started can outlive it.
        return {"error": "timeout", "detail": f"no result within {_TIMEOUT_S} s"}
    return {"exit_code": done.returncode, "output": _clip(done.stdout), "errors": _clip(done.stderr)}
