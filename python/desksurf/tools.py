from __future__ import annotations

import asyncio
import logging
from collections.abc import Awaitable, Callable, Mapping
from contextlib import nullcontext
from dataclasses import dataclass, field
from types import ModuleType

from desksurf import overlay, shell
from desksurf.apps import StartApp, ToolUnavailable, match_app
from desksurf.browser import Browser
from desksurf.control import SessionControl
from desksurf.coords import FrameLike, frame_to_screen, screen_to_frame

logger = logging.getLogger(__name__)

_CONFIRM_MS = 15000
_POINT_MS = 2000
_MARK_S = 8.0
_WAIT_MAX_S = 4.0
_WAIT_HARD_MAX_S = 10.0
STILL_MS = 200  # the screen must hold still this long after it reacts: a dialog opens or closes after the first flicker
PATIENCE_MS = 800  # how much longer to wait while nothing at all has changed: a busy app can take over a second to react
_RAYCAST_OPEN_MS = 350  # longest wait for Raycast's window, which must be there before it takes typing
_RAYCAST_RESULTS_MS = 750  # and for the results of what was typed
_RAYCAST_STILL_MS = 500  # they arrive in parts, and Enter runs whatever is on top
_WAIT_POLL_S = 0.25
_CLICK_GAP_S = 0.08  # between the clicks of click_all, so that the app takes each one in
CHANGED_CELLS = 6  # of the 64x36 cells frames are compared on: a spinner, caret or the cursor stays at or below this; a new button or dialog does not


@dataclass
class ToolContext:
    native: ModuleType
    frame: FrameLike | None
    apps: list[StartApp]
    browser: Browser | None = None
    wait_baseline: FrameLike | None = None  # screen before a run of wait calls
    geometry_revision: int = 0
    # Ends a running wait at once: the model sent another action, or the server cancelled this one.
    superseded: asyncio.Event = field(default_factory=asyncio.Event)
    powershell: bool = True  # off when DeskSurf itself runs elevated
    raycast_hotkey: str | None = None  # set only when Raycast is installed
    everything: bool = False  # es.exe on PATH
    named_click_cancelled: asyncio.Event = field(default_factory=asyncio.Event)
    control: SessionControl | None = None

    activity: SessionControl = field(init=False)

    def __post_init__(self) -> None:
        # CLI sessions share the worker's activity tracking without taking over its admission checks.
        self.activity = self.control or SessionControl(self._show_activity)

    async def to_thread(self, fn, /, *args, **kwargs):
        if self.control is None:
            return await asyncio.to_thread(fn, *args, **kwargs)
        return await self.control.to_thread(fn, *args, **kwargs)

    def _show_activity(self, activity: str) -> None:
        update = getattr(self.native, "overlay_status", None)
        if callable(update):
            update(activity, self.activity.detail)

    def report(self, activity: str) -> None:
        self.activity.report(activity)

    def update_frame(self, frame: FrameLike) -> bool:
        """Replace the latest frame and invalidate stale baselines if capture geometry changed."""
        prev = self.frame
        self.frame = frame
        changed = prev is not None and prev.geometry != frame.geometry
        if changed:
            self.wait_baseline = None
            self.geometry_revision += 1
        return changed


def _decl(name: str, description: str, properties: Mapping[str, Mapping[str, object]], required: list[str]) -> dict:
    return {
        "name": name,
        "description": description,
        "parameters": {"type": "OBJECT", "properties": properties, "required": required},
    }


_STR = {"type": "STRING"}
_INT = {"type": "INTEGER"}
_BOOL = {"type": "BOOLEAN"}
_NEXT_STEP = {**_STR, "description": "For an unfinished request, the next user-requested step after checking this result"}
_X = {**_INT, "description": "0 (left edge) to 1000 (right edge), read from the latest screenshot"}
_Y = {**_INT, "description": "0 (top edge) to 1000 (bottom edge), read from the latest screenshot"}
_COLOR = {**_STR, "description": "Optional ink color name (black, white, red, orange, yellow, green, blue, purple, pink) or #RRGGBB"}

TOOL_DECLARATIONS: list[dict] = [
    _decl(
        "launch_app",
        "Start an installed app by its Start menu name. For an app that is already running this can open another window of it; "
        "to show a window that is already open, use list_windows and focus_window instead. "
        "Returns launched with the matched name and window_in_front, the title of the window Windows reports in front once "
        "the app has opened one: that shows the app is open and in front, with no further check. window_in_front is null "
        "when no new window came to the front in time. "
        "Returns error not_found, or error ambiguous with candidates to ask the user about. "
        "A window appearing afterwards does not show the app was running before.",
        {
            "name": {**_STR, "description": "App name as the Start menu shows it; part of the name works when only one app matches"},
            "next_step": _NEXT_STEP,
        },
        ["name"],
    ),
    _decl(
        "list_windows",
        "List every open window, front to back, including minimized ones and several windows of one app. Returns each "
        "window's id, app, title, minimized and in_front.",
        {},
        [],
    ),
    _decl(
        "focus_window",
        "Bring one open window to the front, restoring it if it is minimized. Returns ok when Windows reports it in front.",
        {"id": {**_INT, "description": "The window's id from list_windows"}},
        ["id"],
    ),
    _decl(
        "close_window",
        "Close one open window, whichever window is in front, as its own close button does. The app's other windows stay open. "
        "Returns closed with the window's title, or still_open with it when the window has not closed: the app may be asking "
        "to save.",
        {"id": {**_INT, "description": "The window's id from list_windows"}},
        ["id"],
    ),
    _decl(
        "hover",
        "Move the mouse to a point and leave it there without clicking, to show a tooltip, preview or hover menu.",
        {"x": _X, "y": _Y},
        ["x", "y"],
    ),
    _decl(
        "click",
        "Click the screen at a point. It lands on whatever is under that point at that moment, so take the point from the "
        "latest screenshot. Last resort: use a command, a keyboard shortcut or an element tool when one can reach the target.",
        {
            "x": _X,
            "y": _Y,
            "button": {**_STR, "description": "left (default), right or middle"},
            "double": {**_BOOL, "description": "true for a double click; default false"},
        },
        ["x", "y"],
    ),
    _decl(
        "click_all",
        "Click several points one after another, in order. Use it instead of one click per turn when every target is visible in "
        "the latest screenshot and no click moves, covers or changes the later targets, such as several buttons, keys or "
        "checkboxes of one window. The same point can appear more than once. The screenshot comes after the last click.",
        {
            "points": {
                "type": "ARRAY",
                "items": _INT,
                "description": "The points as a flat list x1, y1, x2, y2, ... (0-1000), read from the latest screenshot",
            },
        },
        ["points"],
    ),
    _decl(
        "click_named",
        "Click a Windows accessibility control in the foreground window by its exact visible label. Prefer this to "
        "estimating coordinates. Returns an error without clicking if there is no exact on-screen match or several "
        "different targets. Use find_element to check their names and roles.",
        {
            "name": {**_STR, "description": "Exact accessibility name, case-insensitive"},
            "role": {**_STR, "description": "Optional accessibility role from find_element, such as Button or ListItem"},
            "double": {**_BOOL, "description": "true for a double click; default false"},
        },
        ["name"],
    ),
    _decl(
        "scroll",
        "Turn the mouse wheel over a point; whatever is under that point scrolls.",
        {"x": _X, "y": _Y, "notches": {**_INT, "description": "Wheel notches: positive scrolls up, negative scrolls down"}},
        ["x", "y", "notches"],
    ),
    _decl(
        "press_keys",
        "Press one key or key combination. It goes to whichever window has focus at that moment, so see the intended window "
        "in front in the latest screenshot first; a combination such as alt+f4 acts on that window, whatever it is.",
        {
            "combo": {
                **_STR,
                "description": "Modifiers ctrl, shift, alt, win joined with + to at most one other key: a-z, 0-9, f1-f12, enter, tab, "
                "esc, backspace, delete, space, up, down, left, right, home, end, pageup, pagedown. Examples: ctrl+c, alt+tab, enter",
            }
        },
        ["combo"],
    ),
    _decl(
        "type_text",
        "Enter text, all at once, into the control that has keyboard focus at that moment. Put the focus in the intended field "
        "first and see it there in the latest screenshot.",
        {
            "text": {**_STR, "description": "The exact text to enter"},
            "replace": {**_BOOL, "description": "true selects the field's existing text first so the new text replaces it; default false"},
        },
        ["text"],
    ),
    _decl(
        "find_element",
        "Find controls by name in the window that is in front, through Windows accessibility. Returns each match's name, role "
        "and center x, y (0-1000), ready for click. An empty list means that window exposes no such control.",
        {"name": {**_STR, "description": "The control's visible name or label, or part of it; case does not matter"}},
        ["name"],
    ),
    _decl(
        "show_text",
        "Write a short note on the screen in handwriting for the user to read. Optionally place it near a specific screen "
        "coordinate (x, y in 0-1000) or screen zone; otherwise it places itself out of the way. It stays until your next "
        "action or until seconds pass.",
        {
            "text": {**_STR, "description": "Note text"},
            "seconds": {"type": "NUMBER", "description": "Display time, default 4"},
            "x": {"type": "INTEGER", "description": "Optional x (0-1000) to anchor the caption near a UI target"},
            "y": {"type": "INTEGER", "description": "Optional y (0-1000) to anchor the caption near a UI target"},
            "position": {
                **_STR,
                "description": "Optional screen zone: auto (default), top, bottom, center, top-left, top-right, bottom-left, bottom-right, near-cursor",
            },
            "color": _COLOR,
        },
        ["text"],
    ),
    _decl(
        "wait",
        "Wait briefly while an app or page loads (default 4 s, max 10 s). Returns screen_changed true as soon as the screen "
        "changes, false on timeout, or interrupted when another action arrives. Only call wait when something is visibly loading.",
        {"seconds": {"type": "NUMBER", "description": "Optional max seconds to wait (0.5 to 10, default 4)"}},
        [],
    ),
    _decl(
        "look",
        "Get a fresh screenshot of the screen as it is now, without doing anything to it. Use it to check a result, or when "
        "the user asks what is on the screen or whether something worked.",
        {},
        [],
    ),
    _decl(
        "point_at",
        "Draw a circle on the screen for 2 s to show the user where something is. It does not click.",
        {"x": _X, "y": _Y},
        ["x", "y"],
    ),
    _decl(
        "annotate",
        "Draw on the screen to show or teach the user something; it does not click. The mark stays until your next action "
        "or until seconds pass. Shapes: circle rings a target; arrow points at a target; underline marks text from x, y "
        "to x2, y2; box frames the region between corners x, y and x2, y2; highlight is a see-through marker over that "
        "region; spotlight dims everything except that region; steps puts numbered badges 1, 2, 3 at each point in order; "
        "pointer glides a pretend cursor to a target and taps it; tick and cross mark a target done or wrong; bracket "
        "groups the items from x, y down to x2, y2; freehand draws a pen line through points.",
        {
            "shape": {**_STR, "description": "circle, arrow, underline, box, highlight, spotlight, steps, pointer, tick, cross, bracket or freehand"},
            "x": _X,
            "y": _Y,
            "x2": {**_INT, "description": "Optional second point x (0-1000): the end or second corner"},
            "y2": {**_INT, "description": "Optional second point y (0-1000): the end or second corner"},
            "points": {
                "type": "ARRAY",
                "items": _INT,
                "description": "For steps and freehand: more points as a flat list x1, y1, x2, y2, ... (0-1000), after x, y",
            },
            "label": {**_STR, "description": "Optional short text written beside the mark"},
            "color": _COLOR,
            "seconds": {"type": "NUMBER", "description": "Display time if no action comes first, default 8"},
        },
        ["shape", "x", "y"],
    ),
    _decl(
        "request_confirmation",
        "Ask the user on screen to approve an action that sends, posts, buys or deletes; they answer with Enter or Esc within 15 s. "
        "Returns approved true or false; no answer is false. Approval only permits the action: you still have to perform it.",
        {"action": {**_STR, "description": "The action in plain words, shown to the user after 'Allow:'"}},
        ["action"],
    ),
]

Args = dict[str, object]
Result = dict[str, object]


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
    app = match.app

    def launch() -> str | None:
        admission = nullcontext() if ctx.control is None else ctx.control.admit()
        with admission:
            before = ctx.native.launch_app(app.app_id)
        return ctx.native.wait_for_new_window(before)  # outside the admission, so other work is not held up

    window = await ctx.to_thread(launch)
    if window is None:
        return {"ok": True, "launched": match.app.name, "window_in_front": None, "next": "No new window is in front yet."}
    return {"ok": True, "launched": match.app.name, "window_in_front": window}


async def _list_windows(args: Args, ctx: ToolContext) -> Result:
    windows = await ctx.to_thread(ctx.native.list_windows)
    return {
        "ok": True,
        "windows": [
            {"id": handle, "app": app, "title": title, "minimized": minimized, "in_front": in_front}
            for handle, app, title, minimized, in_front in windows
        ],
    }


async def _window_title(handle: int, ctx: ToolContext) -> str | None:
    return next((title for found, _, title, *_ in await ctx.to_thread(ctx.native.list_windows) if found == handle), None)


async def _focus_window(args: Args, ctx: ToolContext) -> Result:
    handle = int(_num(args, "id"))
    title = await _window_title(handle, ctx)
    if title is None:
        return {"error": "window_not_found"}
    if not await ctx.to_thread(ctx.native.focus_window, handle):
        return {"error": "not_in_front", "title": title}
    return {"ok": True, "window_in_front": title}


async def _close_window(args: Args, ctx: ToolContext) -> Result:
    handle = int(_num(args, "id"))
    title = await _window_title(handle, ctx)
    if title is None:
        return {"error": "window_not_found"}
    return {"ok": True, "closed" if await ctx.to_thread(ctx.native.close_window, handle) else "still_open": title}


async def _hover(args: Args, ctx: ToolContext) -> Result:
    x, y = frame_to_screen(_num(args, "x"), _num(args, "y"), _need_frame(ctx))
    await ctx.to_thread(ctx.native.hover, x, y)
    return {"ok": True}


async def _click(args: Args, ctx: ToolContext) -> Result:
    x, y = frame_to_screen(_num(args, "x"), _num(args, "y"), _need_frame(ctx))
    await ctx.to_thread(ctx.native.click, x, y, str(args.get("button", "left")), bool(args.get("double", False)))
    return {"ok": True}


async def _click_all(args: Args, ctx: ToolContext) -> Result:
    flat = args["points"]
    if not isinstance(flat, list) or not flat or len(flat) % 2:
        return {"error": "points_not_in_pairs"}
    frame = _need_frame(ctx)
    points = [frame_to_screen(float(x), float(y), frame) for x, y in zip(flat[0::2], flat[1::2])]
    ctx.superseded.clear()
    for i, (x, y) in enumerate(points):
        if i:
            await asyncio.sleep(_CLICK_GAP_S)
            if ctx.superseded.is_set():
                return {"error": "interrupted", "clicked": i}
        await ctx.to_thread(ctx.native.click, x, y)
    return {"ok": True, "clicked": len(points)}


def _on_frame(x: int, y: int, frame: FrameLike) -> bool:
    return (
        frame.screen_left <= x < frame.screen_left + frame.screen_width
        and frame.screen_top <= y < frame.screen_top + frame.screen_height
    )


async def _click_named(args: Args, ctx: ToolContext) -> Result:
    frame = _need_frame(ctx)
    name = str(args["name"]).strip()
    if not name:
        return {"error": "element_not_found"}
    role = str(args.get("role", "")).strip().casefold()
    ctx.named_click_cancelled.clear()
    found = await ctx.to_thread(ctx.native.find_elements, name, 100)
    if ctx.named_click_cancelled.is_set():
        return {"error": "blocked", "reason": "cancelled"}
    targets = {
        (x, y)
        for label, kind, x, y in found
        if label.strip().casefold() == name.casefold()
        and (not role or kind.casefold() == role)
        and _on_frame(x, y, frame)
    }
    if len(targets) != 1:
        return {"error": "element_ambiguous" if targets else "element_not_found"}
    ((x, y),) = targets
    await ctx.to_thread(ctx.native.click, x, y, "left", bool(args.get("double", False)))
    return {"ok": True, "clicked": name}


async def _scroll(args: Args, ctx: ToolContext) -> Result:
    x, y = frame_to_screen(_num(args, "x"), _num(args, "y"), _need_frame(ctx))
    await ctx.to_thread(ctx.native.scroll, x, y, int(_num(args, "notches")))
    return {"ok": True}


async def _press_keys(args: Args, ctx: ToolContext) -> Result:
    await ctx.to_thread(ctx.native.press_keys, str(args["combo"]))
    return {"ok": True}


async def _type_text(args: Args, ctx: ToolContext) -> Result:
    await ctx.to_thread(ctx.native.paste_text, str(args["text"]), bool(args.get("replace")))
    return {"ok": True}


async def _find_element(args: Args, ctx: ToolContext) -> Result:
    frame = _need_frame(ctx)
    found = await ctx.to_thread(ctx.native.find_elements, str(args["name"]))
    elements = []
    for name, role, sx, sy in found:
        if _on_frame(sx, sy, frame):
            fx, fy = screen_to_frame(sx, sy, frame)
            elements.append({"name": name, "role": role, "x": fx, "y": fy})
    return {"ok": True, "elements": elements}


def _opt_str(args: Args, key: str) -> str | None:
    value = str(args.get(key) or "").strip()
    return value or None


async def _show_text(args: Args, ctx: ToolContext) -> Result:
    ms = int(_num(args, "seconds", 4) * 1000)
    points: list[tuple[int, int]] = []
    if args.get("x") is not None and args.get("y") is not None and ctx.frame is not None:
        points.append(frame_to_screen(_num(args, "x"), _num(args, "y"), ctx.frame))
    await ctx.to_thread(
        overlay.mark,
        ctx.native,
        "text",
        points,
        ms,
        color=_opt_str(args, "color"),
        label=str(args["text"]),
        anchor=_opt_str(args, "position"),
        _pass_color=True,
        _pass_label=True,
        _pass_anchor=True,
    )
    return {"ok": True}


_SHAPES = frozenset(
    {"circle", "arrow", "underline", "box", "highlight", "spotlight", "steps", "pointer", "tick", "cross", "bracket", "freehand"}
)


def _frame_points(args: Args) -> list[tuple[float, float]]:
    flat = [_num(args, "x"), _num(args, "y")]
    if args.get("x2") is not None and args.get("y2") is not None:
        flat += [_num(args, "x2"), _num(args, "y2")]
    extra = args.get("points")
    if isinstance(extra, list):
        flat += [float(v) for v in extra]
    return list(zip(flat[0::2], flat[1::2]))  # an unpaired trailing number is dropped


async def _annotate(args: Args, ctx: ToolContext) -> Result:
    frame = _need_frame(ctx)
    shape = str(args["shape"]).strip().lower()
    if shape not in _SHAPES:
        return {"error": "unknown_shape", "shapes": sorted(_SHAPES)}
    points = [frame_to_screen(fx, fy, frame) for fx, fy in _frame_points(args)]
    ms = int(_num(args, "seconds", _MARK_S) * 1000)
    await ctx.to_thread(
        overlay.mark,
        ctx.native,
        shape,
        points,
        ms,
        color=_opt_str(args, "color"),
        label=_opt_str(args, "label"),
        _pass_color=True,
        _pass_label=True,
    )
    return {"ok": True}


async def _wait(args: Args, ctx: ToolContext) -> Result:
    # Compare with the screen before the first of consecutive waits, so a change in the gap between two waits still counts.
    start = _need_frame(ctx) if ctx.wait_baseline is None else ctx.wait_baseline
    ctx.wait_baseline = start
    ctx.superseded.clear()
    limit = _WAIT_MAX_S
    if "seconds" in args and args["seconds"] is not None:
        limit = max(0.5, min(float(_num(args, "seconds", _WAIT_MAX_S)), _WAIT_HARD_MAX_S))
    loop = asyncio.get_running_loop()
    deadline = loop.time() + limit
    while True:
        if ctx.superseded.is_set():
            return {"screen_changed": False, "interrupted": "replaced by a newer action"}
        current = _need_frame(ctx)
        if current.seq != start.seq and current.changed_cells(start) > CHANGED_CELLS:
            ctx.wait_baseline = None
            return {"screen_changed": True}
        if loop.time() >= deadline:
            return {"screen_changed": False, "next": "Nothing changed yet. Call wait again to keep waiting."}
        await asyncio.sleep(_WAIT_POLL_S)


async def _look(args: Args, ctx: ToolContext) -> Result:
    return {"ok": True}  # the screenshot is attached to every tool result


async def _point_at(args: Args, ctx: ToolContext) -> Result:
    point = frame_to_screen(_num(args, "x"), _num(args, "y"), _need_frame(ctx))
    await ctx.to_thread(overlay.mark, ctx.native, "circle", [point], _POINT_MS)
    return {"ok": True}


async def _request_confirmation(args: Args, ctx: ToolContext) -> Result:
    text = f"Allow: {args['action']}?  Enter = yes, Esc = no"
    await ctx.to_thread(overlay.text, ctx.native, text, _CONFIRM_MS, kind="confirm")
    approved = await ctx.to_thread(ctx.native.await_decision, _CONFIRM_MS)
    await ctx.to_thread(overlay.clear, ctx.native)
    return {"approved": bool(approved)}


POWERSHELL_DECLARATION = _decl(
    "run_powershell",
    "Run a PowerShell command or script hidden in the background, without admin rights. It acts on what the command names, "
    "whichever window is in front. Returns exit_code, output and errors (each cut at 4000 characters), or error refused for a "
    "command that asks for admin rights or stops explorer.exe, or error timeout after 30 s.",
    {
        "command": {**_STR, "description": "PowerShell command or script; it runs non-interactively and cannot answer prompts"},
        "next_step": _NEXT_STEP,
    },
    ["command"],
)
RAYCAST_DECLARATION = _decl(
    "raycast",
    "Open Raycast, the Spotlight-style launcher, and enter a query, replacing any query already there. "
    "The returned screenshot shows the results.",
    {
        "query": {**_STR, "description": "What to search for or which command to run"},
        "run": {**_BOOL, "description": "true presses Enter to run the top result; false (default) leaves the results open to look at"},
    },
    ["query"],
)


# Tools that can take seconds. They are declared non-blocking, so the model keeps hearing and answering the user while
# one runs. The rest stay blocking: input tools finish at once, raycast is a short burst of keys into whatever has focus,
# and request_confirmation is a gate the model must not talk or act past. Browser calls are all slow by this measure:
# their names are only known at run time and each may take up to the bridge's 20 s timeout.
_BACKGROUND = frozenset({"wait", "run_powershell", "launch_app"})


# Tools that read the desktop and change nothing, so they need no place in the order of actions.
_OBSERVES = frozenset({"look", "find_element", "list_windows"})

# Tools that draw on the overlay. Every other tool that is not an observation is an action, and an action wipes the
# marks: they described the screen as it was before it.
_DRAWS = frozenset({"show_text", "point_at", "annotate"})


def only_observes(name: str) -> bool:
    return name in _OBSERVES


def shows_on_screen(name: str) -> bool:
    """Whether a tool's effect is expected on the desktop, so that an unchanged screen says something about it."""
    # The overlay is left out of screen captures. A command answers with its output, and wait reports on its own.
    return name not in _OBSERVES | _DRAWS | {"wait", "run_powershell", "request_confirmation"}


def patience_ms(name: str, result: Result) -> int:
    return PATIENCE_MS if shows_on_screen(name) and not result.get("error") else 0


def label_unchanged(name: str, result: Result, before: FrameLike | None, after: FrameLike) -> Result:
    """The result, saying so if the action worked as far as its tool knows but no part of the screen has changed."""
    # A single cell is enough here: a ticked box or a short word is an effect, though too small to be a new screen.
    # Browser tools answer from the page itself.
    if before is None or name not in _HANDLERS or not shows_on_screen(name) or result.get("error"):
        return result
    if after.changed_cells(before):
        return result
    return {**result, "screen": "unchanged"}


def runs_in_background(name: str, ctx: ToolContext | None) -> bool:
    browser = ctx.browser if ctx else None
    return name in _BACKGROUND or (browser is not None and name in browser.names)


def optional_declarations(ctx: ToolContext) -> list[dict]:
    return ([POWERSHELL_DECLARATION] if ctx.powershell else []) + ([RAYCAST_DECLARATION] if ctx.raycast_hotkey else [])


async def _run_powershell(args: Args, ctx: ToolContext) -> Result:
    if not ctx.powershell:
        raise ToolUnavailable("PowerShell is off because DeskSurf is running as administrator")
    command = str(args["command"])
    if ctx.control is None:
        return await ctx.to_thread(shell.run_powershell, command)
    return await ctx.to_thread(shell.run_powershell, command, admit=ctx.control.admit)


async def _raycast(args: Args, ctx: ToolContext) -> Result:
    if ctx.raycast_hotkey is None:
        raise ToolUnavailable("Raycast is not installed")
    before = await ctx.to_thread(ctx.native.capture_frame)
    sent_ms = ctx.native.now_ms()
    await ctx.to_thread(ctx.native.press_keys, ctx.raycast_hotkey)
    opened, _ = await ctx.to_thread(ctx.native.await_screen, sent_ms, before, STILL_MS, _RAYCAST_OPEN_MS)
    sent_ms = ctx.native.now_ms()
    await ctx.to_thread(ctx.native.paste_text, str(args["query"]), True)
    if args.get("run"):
        await ctx.to_thread(ctx.native.await_screen, sent_ms, opened, _RAYCAST_STILL_MS, _RAYCAST_RESULTS_MS)
        await ctx.to_thread(ctx.native.press_keys, "enter")
    return {"ok": True}


_HANDLERS: dict[str, Callable[[Args, ToolContext], Awaitable[Result]]] = {
    "launch_app": _launch_app,
    "list_windows": _list_windows,
    "focus_window": _focus_window,
    "close_window": _close_window,
    "hover": _hover,
    "click": _click,
    "click_all": _click_all,
    "click_named": _click_named,
    "scroll": _scroll,
    "press_keys": _press_keys,
    "type_text": _type_text,
    "find_element": _find_element,
    "show_text": _show_text,
    "look": _look,
    "point_at": _point_at,
    "annotate": _annotate,
    "wait": _wait,
    "run_powershell": _run_powershell,
    "raycast": _raycast,
    "request_confirmation": _request_confirmation,
}


def _trim(value: object, limit: int = 32) -> str:
    text = " ".join(str(value or "").split())
    return text if len(text) <= limit else text[: limit - 1] + "\u2026"


def tool_status(name: str, args: Args) -> str:
    """Short human-readable caption while a tool is running; empty for tools that own the overlay."""
    if name in {"show_text", "request_confirmation"}:
        return ""
    if name == "launch_app":
        return f"Opening {_trim(args.get('name') or 'app')}"
    if name == "run_powershell":
        return "Running command"
    if name == "wait":
        return "Waiting for screen"
    if name == "look":
        return "Checking screen"
    if name == "list_windows":
        return "Checking windows"
    if name == "focus_window":
        return "Switching window"
    if name == "close_window":
        return "Closing window"
    if name == "hover":
        return "Hovering"
    if name == "raycast":
        query = _trim(args.get("query"))
        return f"Raycast: {query}" if query else "Opening Raycast"
    if name == "click_named":
        label = _trim(args.get("name"))
        return f"Clicking {label}" if label else "Clicking"
    if name in {"click", "click_all"}:
        return "Clicking"
    if name == "type_text":
        return "Typing"
    if name == "press_keys":
        combo = _trim(args.get("combo"))
        return f"Pressing {combo}" if combo else "Pressing keys"
    if name == "scroll":
        return "Scrolling"
    if name == "find_element":
        label = _trim(args.get("name"))
        return f"Looking for {label}" if label else "Looking for control"
    if name in {"new_page", "navigate_page"}:
        return "Opening page"
    if name == "read_page":
        return "Reading page"
    if name in {"click_element", "fill_element"}:
        return "Updating page"
    return f"Running {name.replace('_', ' ')}"


async def dispatch(name: str, args: Args, ctx: ToolContext) -> Result:
    if name != "wait":
        ctx.wait_baseline = None
    handler = _HANDLERS.get(name)
    browser = ctx.browser
    is_browser_tool = handler is None and browser is not None and name in browser.names
    if handler is None and not is_browser_tool:
        return {"error": "unknown_tool"}
    try:
        if ctx.control is not None:
            ctx.control.check()
        activity = "confirmation" if name == "request_confirmation" else "acting"
        with ctx.activity.operation(
            activity, detail=tool_status(name, args), external=is_browser_tool or name in {"run_powershell", "launch_app"}
        ):
            if not only_observes(name) and name not in _DRAWS and name != "wait":
                overlay.clear_marks(ctx.native)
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
        if is_browser_tool:
            logger.warning("browser tool failed", extra={"tool": name, "error_type": type(e).__name__})
            return {"error": "failed", "detail": "Browser bridge request failed."}
        logger.exception("tool failed", extra={"tool": name})
        return {"error": "failed", "detail": str(e)}
