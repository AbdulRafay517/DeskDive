import asyncio
import logging
import os
import sys
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from types import ModuleType

from deskdive import apps as apps_mod
from deskdive.apps import StartApp, ToolUnavailable, match_app
from deskdive.browser import Browser
from deskdive.coords import FrameLike, frame_to_screen, screen_to_frame

logger = logging.getLogger(__name__)

_CONFIRM_MS = 15000
_POINT_RADIUS = 40
_POINT_MS = 2000


@dataclass
class ToolContext:
    native: ModuleType
    frame: FrameLike | None
    apps: list[StartApp]
    browser: Browser | None = None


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
    _decl("type_text", "Type text into the focused control.", {"text": {**_STR, "description": "Text to type"}}, ["text"]),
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
    "request_confirmation": _request_confirmation,
}


async def dispatch(name: str, args: Args, ctx: ToolContext) -> Result:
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
