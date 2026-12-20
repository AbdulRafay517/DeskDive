"""The standard backend's agent: it keeps working while the user talks.

A model without a live API answers one request at a time, so DeskDive makes the conversation continuous. Listening,
screen capture and acting all run at once. Each clause the user finishes joins the very next model request, whether
the agent is idle or halfway through a task. Speech does not pause the work. The user can add to a task or redirect
it mid-flight. A correction ("no, ...", "wait, ...") cuts the current step short so it is handled at once. A bare
"stop" ends the task.
"""

import asyncio
import logging
import re
import time

from deskdive import _native
from deskdive.brains import Brain, Call, Heard, Outcome, Reply
from deskdive.coords import FrameLike, frame_to_screen
from deskdive.tools import ToolContext, dispatch, only_observes

logger = logging.getLogger(__name__)

MAX_STEPS = 30  # per instruction; anything the user says resets the count
_SETTLE_S = 0.35  # let a click or launch render before showing the model the result
_FAST_SETTLE_S = 0.12  # typing, key presses and shell commands settle faster
_BATCH_STEP_S = 0.08  # brief pause between batched UI actions (e.g. click -> type -> enter)
_FAST_TOOLS = frozenset({"type_text", "press_keys", "run_powershell", "scroll"})
_NOTICE_MS = 4000
_STATUS_MS = 15000  # long enough to stay visible during slow commands or waits; replaced on the next step
_PARTIAL_MS = 2500
_CAPTION_BASE_MS = 4000
_CAPTION_MS_PER_CHAR = 50
_CAPTION_MAX_MS = 15000
TOOK_OVER_NOTE = "[the user took over the mouse/keyboard, so your last action was stopped. Wait for the user.]"
_WHILE_WORKING = "[said while you were working] "

# The whole utterance is a stop while busy: end the task and do not ask the model anything.
_STOP = re.compile(r"^\W*(stop|cancel|never ?mind|hold on|that's enough)((\s+|\W+)(it|that|now|please|there))*\W*$", re.IGNORECASE)
# Leads with a correction while busy: cut the step in flight short, then let the model handle what was said.
_CORRECTION = re.compile(r"^\W*(no|nope|stop|wait|cancel|hold on|actually|not that|wrong)\b", re.IGNORECASE)


def caption_ms(text: str) -> int:
    return min(_CAPTION_BASE_MS + _CAPTION_MS_PER_CHAR * len(text), _CAPTION_MAX_MS)


def _trim(value: object, limit: int = 32) -> str:
    text = str(value or "").strip()
    return text if len(text) <= limit else text[: limit - 1] + "\u2026"


def tool_status(call: Call) -> str:
    """Short human-readable caption while a tool is running; empty for tools that own the overlay."""
    name = call.name
    if name in {"show_text", "request_confirmation"}:
        return ""
    if name == "launch_app":
        return f"Opening {_trim(call.args.get('name') or 'app')}..."
    if name == "run_powershell":
        return "Running command..."
    if name == "wait":
        return "Waiting for screen..."
    if name == "look":
        return "Checking screen..."
    if name == "raycast":
        query = _trim(call.args.get("query"))
        return f"Raycast: {query}..." if query else "Opening Raycast..."
    if name == "click_named":
        label = _trim(call.args.get("name"))
        return f"Clicking {label}..." if label else "Clicking..."
    if name == "click":
        return "Clicking..."
    if name == "type_text":
        return "Typing..."
    if name == "press_keys":
        combo = _trim(call.args.get("combo"))
        return f"Pressing {combo}..." if combo else "Pressing keys..."
    if name == "scroll":
        return "Scrolling..."
    if name == "find_element":
        label = _trim(call.args.get("name"))
        return f"Looking for {label}..." if label else "Looking for control..."
    if name in {"new_page", "navigate_page"}:
        return "Opening page..."
    if name == "read_page":
        return "Reading page..."
    if name in {"click_element", "fill_element"}:
        return "Updating page..."
    return f"Running {name.replace('_', ' ')}..."


def _call_screen_point(call: Call, frame: FrameLike | None) -> tuple[int, int] | None:
    if frame is None or call.name not in {"click", "scroll", "point_at"}:
        return None
    x, y = call.args.get("x"), call.args.get("y")
    if x is None or y is None:
        return None
    try:
        return frame_to_screen(float(str(x)), float(str(y)), frame)
    except (TypeError, ValueError):
        return None


def _is_rate_limit(error: Exception) -> bool:
    return getattr(error, "code", None) == 429 or getattr(error, "status_code", None) == 429


class Agent:
    def __init__(self, brain: Brain, ctx: ToolContext, *, max_steps: int = MAX_STEPS) -> None:
        self.brain = brain
        self.ctx = ctx
        self.max_steps = max_steps
        self._inbox: list[Heard] = []
        self._notes: list[str] = []
        self._wake = asyncio.Event()
        self._thinking: asyncio.Task[Reply] | None = None
        self._acting: str | None = None
        self._working = False  # a task is under way: the last reply called a tool
        self._halt = False
        self._seen: FrameLike | None = None  # the frame the model last saw; coordinates refer to it

    @property
    def busy(self) -> bool:
        return self._working or self._thinking is not None or self._acting is not None

    def heard(self, heard: Heard) -> None:
        text = heard.text or ""
        if self.busy and _STOP.match(text):
            logger.info("stopped by the user")
            self._interrupt()
            self._halt = True
            _native.overlay_text("Stopped.", _NOTICE_MS, kind="notice")
        elif self.busy and _CORRECTION.match(text):
            self._interrupt()
        elif self._acting == "wait":
            self.ctx.superseded.set()  # waiting is never worth delaying what the user just said
        self._inbox.append(heard)
        self._wake.set()

    def partial(self, text: str) -> None:
        """Live transcript while the user is still talking; shown only when it covers nothing else."""
        if text and not self.busy:
            _native.overlay_text(f"\u201c{text}\u201d", _PARTIAL_MS, kind="user")

    def user_took_over(self) -> None:
        if not self.busy:
            return
        logger.info("user took over")
        self._interrupt()
        self._halt = True
        self._notes.append(TOOK_OVER_NOTE)
        self._wake.set()

    def _interrupt(self) -> None:
        if self._thinking is not None:
            self._thinking.cancel()
        if self._acting is not None:
            self.ctx.named_click_cancelled.set()
            self.ctx.superseded.set()
            _native.cancel_decision()
            _native.overlay_clear()

    async def run(self) -> None:
        pending: list[Outcome] = []
        steps = 0
        while True:
            if not (pending or self._inbox or self._notes):
                self.ctx.report("listening")
                self._wake.clear()
                await self._wake.wait()
                continue
            heard, self._inbox = self._inbox, []
            notes, self._notes = self._notes, []
            fresh_screen = bool(pending)  # tool results carry the screenshot taken after the action
            if pending:
                self.brain.results(pending)
                pending = []
            if heard or notes:
                if heard:
                    steps = 0
                if self._working:
                    heard = [Heard(text=_WHILE_WORKING + h.text) if h.text else h for h in heard]
                jpeg = None
                if not fresh_screen and self.ctx.frame is not None:
                    self._seen = self.ctx.frame
                    jpeg = self._seen.jpeg
                self.brain.hear(heard, notes, jpeg)
            if self._halt:
                self._halt = False
                self._working = False
                continue
            if steps >= self.max_steps:
                self._working = False
                _native.overlay_text(f"Paused after {steps} steps. Speak to continue.", _NOTICE_MS, kind="notice")
                continue
            reply = await self._think()
            if reply is None:
                continue
            self._working = bool(reply.calls)
            if reply.calls:
                steps += 1
                pending = await self._act(reply.calls, narrated=bool(reply.text.strip()))

    async def _think(self) -> Reply | None:
        self.ctx.report("thinking")
        _native.overlay_text("Working..." if self._working else "Thinking...", _STATUS_MS, kind="status")
        self._thinking = asyncio.create_task(self.brain.think(self._caption))
        try:
            return await self._thinking
        except asyncio.CancelledError:
            current = asyncio.current_task()
            if current is not None and current.cancelling():
                raise
            logger.info("step cut short by the user")
            return None
        except Exception as error:
            logger.warning("model request failed", exc_info=True)
            self._working = False
            notice = "Model quota exhausted. Check your plan's rate limits." if _is_rate_limit(error) else (
                "Model request failed. Speak again to continue."
            )
            _native.overlay_text(notice, _NOTICE_MS, kind="notice")
            return None
        finally:
            self._thinking = None

    def _caption(self, text: str) -> None:
        text = text.strip()
        if text:
            _native.overlay_text(text, caption_ms(text), kind="reply")

    def _interrupted_batch(self) -> str | None:
        if self._halt:
            return "stopped by user"
        for item in self._inbox:
            if item.text and _CORRECTION.match(item.text):
                return "redirected by user"
        return None

    async def _act(self, calls: list[Call], *, narrated: bool = False) -> list[Outcome]:
        outcomes: list[Outcome] = []
        stop_reason: str | None = None
        self.ctx.report("acting")
        last_ran: Call | None = None
        total = len(calls)
        for i, call in enumerate(calls):
            if stop_reason is not None:
                outcomes.append(Outcome(call, {"error": "skipped", "reason": stop_reason}))
                continue
            if i > 0:
                reason = self._interrupted_batch()
                if reason is not None:
                    stop_reason = reason
                    outcomes.append(Outcome(call, {"error": "skipped", "reason": stop_reason}))
                    continue
                if _BATCH_STEP_S > 0 and not only_observes(call.name) and not only_observes(calls[i - 1].name):
                    await asyncio.sleep(_BATCH_STEP_S)
            if call.name != "wait" and self._seen is not None:
                current = self.ctx.frame
                if current is not None and any(
                    getattr(current, key, None) != getattr(self._seen, key, None)
                    for key in ("screen_left", "screen_top", "screen_width", "screen_height")
                ):
                    self._seen = None
                    outcomes.append(Outcome(call, {"error": "screen_geometry_changed"}))
                    stop_reason = "screen_geometry_changed"
                    continue
                self.ctx.frame = self._seen  # coordinate actions use the frame the model actually saw
            status = tool_status(call)
            if status and (not narrated or i > 0 or call.name == "wait"):
                label = f"Step {i + 1}/{total}: {status}" if total > 1 else status
                pt = _call_screen_point(call, self.ctx.frame)
                if pt is not None:
                    _native.overlay_text(label, _STATUS_MS, x=pt[0], y=pt[1], kind="status")
                else:
                    _native.overlay_text(label, _STATUS_MS, kind="status")
            self._acting = call.name
            started = time.monotonic()
            try:
                result = await dispatch(call.name, call.args, self.ctx)
            finally:
                self._acting = None
            logger.info("tool call", extra={
                "tool": call.name, "error": result.get("error"), "ran_ms": round((time.monotonic() - started) * 1000),
            })
            outcomes.append(Outcome(call, result))
            last_ran = call
            if result.get("error"):
                stop_reason = f"earlier tool {call.name} failed"
            elif call.name == "request_confirmation" and not result.get("approved"):
                stop_reason = "confirmation declined"
            elif self._interrupted_batch() is not None:
                stop_reason = self._interrupted_batch()

        if last_ran is not None:
            if last_ran.name == "wait" or only_observes(last_ran.name):
                settle_s = 0.0
            elif last_ran.name in _FAST_TOOLS:
                settle_s = _FAST_SETTLE_S
            else:
                settle_s = _SETTLE_S
            frame = await self._capture(settle_s=settle_s)
            if frame is not None:
                self._seen = frame
                # Attach the fresh screenshot to the last executed tool outcome.
                for idx in range(len(outcomes) - 1, -1, -1):
                    if outcomes[idx].call is last_ran:
                        outcomes[idx] = Outcome(outcomes[idx].call, outcomes[idx].result, frame.jpeg)
                        break
        return outcomes

    async def _capture(self, *, settle_s: float) -> FrameLike | None:
        if settle_s > 0:
            await asyncio.sleep(settle_s)
        try:
            frame = await self.ctx.to_thread(_native.capture_frame)
        except RuntimeError:
            logger.warning("frame capture after tool failed", exc_info=True)
            return None
        if self.ctx.update_frame(frame):
            self._seen = None
        return frame
