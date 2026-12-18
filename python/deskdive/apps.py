import difflib
import json
import logging
import os
import subprocess
import sys
from dataclasses import dataclass

logger = logging.getLogger(__name__)

_POWERSHELL_TIMEOUT_S = 10
_ES_TIMEOUT_S = 5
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


def launch_app(app: StartApp) -> None:
    if sys.platform != "win32":
        raise ToolUnavailable("launch_app needs Windows")
    os.startfile(f"shell:AppsFolder\\{app.app_id}")


def find_files(query: str, limit: int = 20) -> list[str]:
    try:
        result = subprocess.run(
            ["es.exe", "-n", str(limit), query],
            capture_output=True,
            text=True,
            timeout=_ES_TIMEOUT_S,
            check=False,
        )
    except FileNotFoundError as exc:
        raise ToolUnavailable("Everything (es.exe) is not installed or not on PATH") from exc
    except subprocess.TimeoutExpired:
        logger.warning("es.exe timed out", extra={"query": query})
        return []
    return [line.strip() for line in result.stdout.splitlines() if line.strip()]
