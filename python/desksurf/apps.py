import ctypes
import difflib
import json
import logging
import os
import shutil
import subprocess
import sys
import time
from ctypes import wintypes
from dataclasses import dataclass
from pathlib import Path

logger = logging.getLogger(__name__)

_POWERSHELL_TIMEOUT_S = 10
_MAX_CANDIDATES = 5


class ToolUnavailable(RuntimeError):
    pass


@dataclass(frozen=True)
class StartApp:
    name: str
    app_id: str


@dataclass(frozen=True)
class AppMatch:
    app: StartApp | None
    candidates: list[StartApp]


def parse_start_apps(json_text: str) -> list[StartApp]:
    if not json_text.strip():
        return []
    data = json.loads(json_text)
    items = data if isinstance(data, list) else [data]
    return [StartApp(item["Name"], item["AppID"]) for item in items]


def load_start_apps() -> list[StartApp]:
    try:
        result = subprocess.run(
            ["powershell", "-NoProfile", "-Command", "Get-StartApps | ConvertTo-Json -Compress"],
            capture_output=True,
            text=True,
            timeout=_POWERSHELL_TIMEOUT_S,
            check=True,
        )
        return parse_start_apps(result.stdout)
    except (OSError, subprocess.SubprocessError, ValueError, KeyError):
        logger.exception("failed to load start apps")
        return []


def match_app(query: str, apps: list[StartApp]) -> AppMatch:
    q = query.strip().lower()
    if not q:
        return AppMatch(None, [])
    exact = [a for a in apps if a.name.lower() == q]
    if exact:
        return AppMatch(exact[0], [])
    hits = [a for a in apps if q in a.name.lower()]
    if len(hits) == 1:
        return AppMatch(hits[0], [])
    if hits:
        return AppMatch(None, hits[:_MAX_CANDIDATES])
    by_name = {a.name.lower(): a for a in apps}
    close = difflib.get_close_matches(q, list(by_name), n=_MAX_CANDIDATES, cutoff=0.6)
    return AppMatch(None, [by_name[n] for n in close])


def find_raycast(apps: list[StartApp]) -> StartApp | None:
    return next((a for a in apps if a.name.lower() == "raycast"), None)


def find_everything_cli() -> str | None:
    """Locate es.exe (Everything's CLI), checking PATH and common Windows install directories."""
    on_path = shutil.which("es") or shutil.which("es.exe")
    if on_path:
        return on_path
    if sys.platform != "win32":
        return None
    candidates = [
        Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Everything" / "es.exe",
        Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Everything 1.5a" / "es.exe",
        Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / "Everything" / "es.exe",
        Path(os.environ.get("LOCALAPPDATA", "")) / "Microsoft" / "WinGet" / "Links" / "es.exe",
        Path(os.environ.get("USERPROFILE", "")) / "scoop" / "shims" / "es.exe",
        Path(r"C:\ProgramData\chocolatey\bin\es.exe"),
    ]
    for path in candidates:
        if path.is_file():
            return str(path)
    return None


def has_everything_app(apps: list[StartApp]) -> bool:
    if any(a.name.lower().startswith("everything") for a in apps):
        return True
    if sys.platform != "win32":
        return False
    pf = Path(os.environ.get("ProgramFiles", r"C:\Program Files"))
    return (pf / "Everything" / "Everything.exe").is_file() or (pf / "Everything 1.5a" / "Everything64.exe").is_file()


_WINDOW_WAIT_S = 5.0  # longest a started app gets to put a window in front; the wait ends as soon as one is
_WINDOW_POLL_S = 0.05


def window_in_front() -> tuple[int, str]:
    """The handle and title of the foreground window: (0, "") when there is none."""
    if sys.platform != "win32":
        return 0, ""
    user32 = ctypes.windll.user32
    user32.GetForegroundWindow.restype = ctypes.c_void_p
    user32.GetWindowTextW.argtypes = [ctypes.c_void_p, ctypes.c_wchar_p, ctypes.c_int]
    handle = user32.GetForegroundWindow() or 0
    title = ctypes.create_unicode_buffer(256)
    user32.GetWindowTextW(handle, title, len(title))
    return handle, title.value


@dataclass(frozen=True)
class OpenWindow:
    handle: int
    app: str
    title: str
    minimized: bool
    in_front: bool


_GWL_EXSTYLE = -20
_WS_EX_TOOLWINDOW = 0x80
_DWMWA_CLOAKED = 14
_PROCESS_QUERY_LIMITED_INFORMATION = 0x1000


def list_windows() -> list[OpenWindow]:
    """Every titled window the user can switch to, front to back, including minimized ones."""
    if sys.platform != "win32":
        return []
    # Private library handles: argtypes set on ctypes.windll would leak into every other user of it.
    user32, kernel32, dwmapi = (ctypes.WinDLL(name) for name in ("user32", "kernel32", "dwmapi"))
    callback = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    user32.EnumWindows.argtypes = [callback, wintypes.LPARAM]
    user32.GetForegroundWindow.restype = wintypes.HWND
    for name in ("IsWindowVisible", "IsIconic"):
        getattr(user32, name).argtypes = [wintypes.HWND]
    user32.GetWindowLongW.argtypes = [wintypes.HWND, ctypes.c_int]
    user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, wintypes.LPDWORD]
    dwmapi.DwmGetWindowAttribute.argtypes = [wintypes.HWND, wintypes.DWORD, wintypes.LPVOID, wintypes.DWORD]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.QueryFullProcessImageNameW.argtypes = [wintypes.HANDLE, wintypes.DWORD, wintypes.LPWSTR, wintypes.LPDWORD]
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]

    def app_name(handle: int) -> str:
        pid = wintypes.DWORD()
        user32.GetWindowThreadProcessId(handle, ctypes.byref(pid))
        process = kernel32.OpenProcess(_PROCESS_QUERY_LIMITED_INFORMATION, False, pid.value)
        if not process:
            return ""
        path = ctypes.create_unicode_buffer(1024)
        size = wintypes.DWORD(len(path))
        kernel32.QueryFullProcessImageNameW(process, 0, path, ctypes.byref(size))
        kernel32.CloseHandle(process)
        return Path(path.value).stem

    front = user32.GetForegroundWindow()
    found: list[OpenWindow] = []

    def visit(handle: int, _: int) -> bool:
        if not user32.IsWindowVisible(handle) or user32.GetWindowLongW(handle, _GWL_EXSTYLE) & _WS_EX_TOOLWINDOW:
            return True
        # Suspended Store apps stay "visible" but cloaked.
        # ponytail: windows on other virtual desktops are cloaked too, so they are left out.
        cloaked = wintypes.DWORD()
        dwmapi.DwmGetWindowAttribute(handle, _DWMWA_CLOAKED, ctypes.byref(cloaked), ctypes.sizeof(cloaked))
        title = ctypes.create_unicode_buffer(256)
        user32.GetWindowTextW(handle, title, len(title))
        if title.value and not cloaked.value:
            found.append(OpenWindow(handle, app_name(handle), title.value, bool(user32.IsIconic(handle)), handle == front))
        return True

    user32.EnumWindows(callback(visit), 0)
    return found


def wait_for_new_window(before: int) -> str | None:
    """Wait briefly for a window other than before to come to the front. Returns its title, or None if none came."""
    end = time.monotonic() + _WINDOW_WAIT_S
    while time.monotonic() < end:
        handle, title = window_in_front()
        if handle and handle != before and title:
            return title
        time.sleep(_WINDOW_POLL_S)
    return None


def launch_app(app: StartApp) -> None:
    if sys.platform != "win32":
        raise ToolUnavailable("launch_app needs Windows")
    os.startfile(f"shell:AppsFolder\\{app.app_id}")

