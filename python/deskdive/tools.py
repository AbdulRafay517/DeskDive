import asyncio
import io
import logging
import os
import sys
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from types import ModuleType

from PIL import Image, ImageChops

from deskdive import apps as apps_mod
from deskdive import shell
from deskdive.apps import StartApp, ToolUnavailable, match_app
from deskdive.browser import Browser
from deskdive.coords import FrameLike, frame_to_screen, screen_to_frame

logger = logging.getLogger(__name__)

_CONFIRM_MS = 15000
_POINT_RADIUS = 40
_POINT_MS = 2000
_WAIT_MAX_S = 10.0
_RAYCAST_OPEN_S = 0.6  # Raycast's window needs a moment before it takes typing
_RAYCAST_RUN_S = 0.4
_WAIT_POLL_S = 0.25
_THUMB = (64, 36)  # 20x20 px cells on a 1280x720 frame
_CELL_DELTA = 24
_CHANGED_CELLS = 6  # a spinner, caret or the cursor stays at or below this; a new button or dialog does not


@dataclass
class ToolContext:
    native: ModuleType
    frame: FrameLike | None
    apps: list[StartApp]
    browser: Browser | None = None
    wait_baseline: bytes | None = None  # screen before a run of wait calls
    user_spoke: asyncio.Event = field(default_factory=asyncio.Event)  # ends a running wait at once
    powershell: bool = True  # off when DeskDive itself runs elevated
    raycast_hotkey: str | None = None  # set only when Raycast is installed


def _decl(name: str, description: str, properties: dict[str, dict[str, str]], required: list[str]) -> dict:
    return {
        "name": name,
        "description": description,
        "parameters": {"type": "OBJECT", "properties": properties, "required": required},
    }


_STR = {"type": "STRING"}
_INT = {"type": "INTEGER"}

TOOL_DECLARATIONS: list[dict] = [
    _decl("launch_app", "Launch an installed app by name.", {"name": {**_STR, "description": "App name"}}, ["name"]),
    _decl("find_files", "Search files by name with Everything.", {"query": {**_STR, "description": "Search text"}}, ["query"]),
    _decl("open_target", "Open a file, folder or URL with its default app.", {"target": {**_STR, "description": "Path or URL"}}, ["target"]),
    _decl(
        "click",
        "Click at a screen point; x and y are 0-1000 across the frame.",
        {
            "x": {**_INT, "description": "0 (left edge) to 1000 (right edge)"},
            "y": {**_INT, "description": "0 (top edge) to 1000 (bottom edge)"},
            "button": {**_STR, "description": "left, right or middle"},
            "double": {"type": "BOOLEAN", "description": "Double click"},
        },
        ["x", "y"],
    ),
    _decl(
        "scroll",
        "Scroll at a screen point (x, y 0-1000); positive notches scroll up.",
        {"x": _INT, "y": _INT, "notches": {**_INT, "description": "Wheel notches, + is up"}},
        ["x", "y", "notches"],
    ),
    _decl("press_keys", "Press a key combination, e.g. ctrl+c or alt+tab.", {"combo": {**_STR, "description": "Key combo"}}, ["combo"]),
    _decl(
        "type_text",
        "Type text into the focused control.",
        {
            "text": {**_STR, "description": "Text to type"},
            "replace": {"type": "BOOLEAN", "description": "Select the field's existing text first so the new text replaces it"},
        },
        ["text"],
    ),
    _decl(
        "find_element",
        "Find UI elements by name in the foreground window; returns their centers as x, y 0-1000.",
        {"name": {**_STR, "description": "Element name"}},
        ["name"],
    ),
    _decl(
        "show_text",
        "Show a short caption on screen.",
        {"text": _STR, "seconds": {"type": "NUMBER", "description": "Display time, default 4"}},
        ["text"],
    ),
    _decl(
        "wait",
        "Wait up to 10 s while an app or page loads. Returns early when the screen changes; look at the screen again before acting.",
        {},
        [],
    ),
    _decl("point_at", "Draw a circle at a screen point (x, y 0-1000).", {"x": _INT, "y": _INT}, ["x", "y"]),
    _decl(
        "request_confirmation",
        "Ask the user to approve a risky action; returns approved true/false.",
        {"action": {**_STR, "description": "What you are about to do"}},
        ["action"],
    ),
]

Args = dict[str, object]
Result = dict[str, object]


def open_target(target: str) -> None:
    if sys.platform != "win32":
        raise ToolUnavailable("open_target needs Windows")
    os.startfile(target)


def _num(args: Args, key: str, default: float | None = None) -> float:
    return float(str(args.get(key, default)))


def _need_frame(ctx: ToolContext) -> FrameLike:
    if ctx.frame is None:
        raise _NoFrame
    return ctx.frame


class _NoFrame(Exception):
    pass


async def _launch_app(args: Args, ctx: ToolContext) -> Result:
    match = match_app(str(args["name"]), ctx.apps)
    if match.app is None:
        if match.candidates:
            return {"error": "ambiguous", "candidates": [a.name for a in match.candidates]}
        return {"error": "not_found"}
    await asyncio.to_thread(apps_mod.launch_app, match.app)
    return {"ok": True, "launched": match.app.name}


async def _find_files(args: Args, ctx: ToolContext) -> Result:
    return {"ok": True, "files": await asyncio.to_thread(apps_mod.find_files, str(args["query"]))}


async def _open_target(args: Args, ctx: ToolContext) -> Result:
    await asyncio.to_thread(open_target, str(args["target"]))
    return {"ok": True}


async def _click(args: Args, ctx: ToolContext) -> Result:
    x, y = frame_to_screen(_num(args, "x"), _num(args, "y"), _need_frame(ctx))
    await asyncio.to_thread(ctx.native.click, x, y, str(args.get("button", "left")), bool(args.get("double", False)))
    return {"ok": True}


async def _scroll(args: Args, ctx: ToolContext) -> Result:
    x, y = frame_to_screen(_num(args, "x"), _num(args, "y"), _need_frame(ctx))
    await asyncio.to_thread(ctx.native.scroll, x, y, int(_num(args, "notches")))
    return {"ok": True}


async def _press_keys(args: Args, ctx: ToolContext) -> Result:
    await asyncio.to_thread(ctx.native.press_keys, str(args["combo"]))
    return {"ok": True}


async def _type_text(args: Args, ctx: ToolContext) -> Result:
    if args.get("replace"):
        await asyncio.to_thread(ctx.native.press_keys, "ctrl+a")
    await asyncio.to_thread(ctx.native.paste_text, str(args["text"]))
    return {"ok": True}


async def _find_element(args: Args, ctx: ToolContext) -> Result:
    frame = _need_frame(ctx)
    found = await asyncio.to_thread(ctx.native.find_elements, str(args["name"]))
    elements = []
    for name, role, sx, sy in found:
        on_frame = (
            frame.screen_left <= sx < frame.screen_left + frame.screen_width
            and frame.screen_top <= sy < frame.screen_top + frame.screen_height
        )
        if on_frame:
            fx, fy = screen_to_frame(sx, sy, frame)
            elements.append({"name": name, "role": role, "x": fx, "y": fy})
    return {"ok": True, "elements": elements}


async def _show_text(args: Args, ctx: ToolContext) -> Result:
    ms = int(_num(args, "seconds", 4) * 1000)
    await asyncio.to_thread(ctx.native.overlay_text, str(args["text"]), ms)
    return {"ok": True}


def _thumb(jpeg: bytes) -> Image.Image:
    return Image.open(io.BytesIO(jpeg)).convert("L").resize(_THUMB)


def screen_changed(before: bytes, after: bytes) -> bool:
    diff = ImageChops.difference(_thumb(before), _thumb(after)).tobytes()
    moved = sum(1 for d in diff if d > _CELL_DELTA)
    return moved > _CHANGED_CELLS


async def _wait(args: Args, ctx: ToolContext) -> Result:
    # Compare with the screen before the first of consecutive waits, so a change in the gap between two waits still counts.
    start = ctx.wait_baseline or _need_frame(ctx).jpeg
    ctx.wait_baseline = start
    ctx.user_spoke.clear()
    loop = asyncio.get_running_loop()
    deadline = loop.time() + _WAIT_MAX_S
    while True:
        if ctx.user_spoke.is_set():
            return {"screen_changed": False, "interrupted": "user spoke"}
        current = _need_frame(ctx).jpeg
        if current is not start and await asyncio.to_thread(screen_changed, start, current):
            ctx.wait_baseline = None
            return {"screen_changed": True}
        if loop.time() >= deadline:
            return {"screen_changed": False, "next": "Nothing changed yet. Call wait again to keep waiting."}
        await asyncio.sleep(_WAIT_POLL_S)


async def _point_at(args: Args, ctx: ToolContext) -> Result:
    x, y = frame_to_screen(_num(args, "x"), _num(args, "y"), _need_frame(ctx))
    await asyncio.to_thread(ctx.native.overlay_circle, x, y, _POINT_RADIUS, _POINT_MS)
    return {"ok": True}


async def _request_confirmation(args: Args, ctx: ToolContext) -> Result:
    text = f"Allow: {args['action']}?  Enter = yes, Esc = no"
    await asyncio.to_thread(ctx.native.overlay_text, text, _CONFIRM_MS)
    approved = await asyncio.to_thread(ctx.native.await_decision, _CONFIRM_MS)
    await asyncio.to_thread(ctx.native.overlay_clear)
    return {"approved": bool(approved)}


POWERSHELL_DECLARATION = _decl(
    "run_powershell",
    "Run a PowerShell command hidden in the background, without admin rights, and return its output, errors and exit code.",
    {"command": {**_STR, "description": "PowerShell command or script"}},
    ["command"],
)
RAYCAST_DECLARATION = _decl(
    "raycast",
    "Open Raycast, the Spotlight-style launcher, and type a query into it.",
    {
        "query": {**_STR, "description": "What to search for or which command to run"},
        "run": {"type": "BOOLEAN", "description": "Press Enter to run the top result; false leaves the results open to look at"},
    },
    ["query"],
)


def optional_declarations(ctx: ToolContext) -> list[dict]:
    return ([POWERSHELL_DECLARATION] if ctx.powershell else []) + ([RAYCAST_DECLARATION] if ctx.raycast_hotkey else [])


async def _run_powershell(args: Args, ctx: ToolContext) -> Result:
    if not ctx.powershell:
        raise ToolUnavailable("PowerShell is off because DeskDive is running as administrator")
    return await asyncio.to_thread(shell.run_powershell, str(args["command"]))


async def _raycast(args: Args, ctx: ToolContext) -> Result:
    if ctx.raycast_hotkey is None:
        raise ToolUnavailable("Raycast is not installed")
    await asyncio.to_thread(ctx.native.press_keys, ctx.raycast_hotkey)
    await asyncio.sleep(_RAYCAST_OPEN_S)
    await asyncio.to_thread(ctx.native.press_keys, "ctrl+a")
    await asyncio.to_thread(ctx.native.paste_text, str(args["query"]))
    if args.get("run"):
        await asyncio.sleep(_RAYCAST_RUN_S)
        await asyncio.to_thread(ctx.native.press_keys, "enter")
    return {"ok": True}


_HANDLERS: dict[str, Callable[[Args, ToolContext], Awaitable[Result]]] = {
    "launch_app": _launch_app,
    "find_files": _find_files,
    "open_target": _open_target,
    "click": _click,
    "scroll": _scroll,
    "press_keys": _press_keys,
    "type_text": _type_text,
    "find_element": _find_element,
    "show_text": _show_text,
    "point_at": _point_at,
    "wait": _wait,
    "run_powershell": _run_powershell,
    "raycast": _raycast,
    "request_confirmation": _request_confirmation,
}


async def dispatch(name: str, args: Args, ctx: ToolContext) -> Result:
    if name != "wait":
        ctx.wait_baseline = None
    handler = _HANDLERS.get(name)
    browser = ctx.browser
    is_browser_tool = handler is None and browser is not None and name in browser.names
    if handler is None and not is_browser_tool:
        return {"error": "unknown_tool"}
    try:
        if handler is None and browser is not None:
            return await browser.call(name, args)
        assert handler is not None
        return await handler(args, ctx)
    except _NoFrame:
        return {"error": "no_frame"}
    except ctx.native.Blocked as e:
        return {"error": "blocked", "reason": str(e)}
    except ToolUnavailable as e:
        return {"error": "unavailable", "detail": str(e)}
    except Exception as e:
        logger.exception("tool failed", extra={"tool": name})
        return {"error": "failed", "detail": str(e)}
