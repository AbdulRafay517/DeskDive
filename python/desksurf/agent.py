"""The standard backend's agent: it keeps working while the user talks.

A model without a live API answers one request at a time, so DeskSurf makes the conversation continuous. Listening,
screen capture and acting all run at once. Each clause the user finishes joins the very next model request, whether
the agent is idle or halfway through a task. Speech does not pause the work. The user can add to a task or redirect
it mid-flight. A correction ("no, ...", "wait, ...") cuts the current step short so it is handled at once. A bare
"stop" ends the task.

Actions start as soon as the model has written them, while the rest of its reply is still arriving.

An idle agent also starts on the first words of a request, before the user has finished it, once they mention an app.
Until then it may only open an app, and only once the app's name is complete. Every other action is held, and runs only if the finished request turns
out to be exactly what the model had heard.
"""

import asyncio
import logging
import re
import time

from PIL.Image import Image

from desksurf import _native
from desksurf.apps import StartApp
from desksurf.brains import Brain, Call, Heard, Outcome
from desksurf.coords import FrameLike, frame_to_screen
from desksurf.tools import (
    ToolContext,
    changed_cells,
    dispatch,
    is_change,
    only_observes,
    thumb,
)

logger = logging.getLogger(__name__)

MAX_STEPS = 30  # per instruction; anything the user says resets the count
_SETTLE_S = 0.7  # longest wait for a click, key press or typed text to show its result before the model sees the screen
_SETTLE_POLL_S = 0.05
_STILL_S = 0.2  # the screen must hold still this long after it reacts: a dialog opens or closes after the first flicker
_FAST_SETTLE_S = 0.12  # a shell command answers with its output, not on screen
_BATCH_STEP_S = 0.08  # brief pause between batched UI actions (e.g. click -> type -> enter)
_FAST_TOOLS = frozenset({"run_powershell"})
_NOTICE_MS = 4000
_STATUS_MS = 15000  # long enough to stay visible during slow commands or waits; replaced on the next step
_CAPTION_BASE_MS = 4000
_CAPTION_MS_PER_CHAR = 50
_CAPTION_MAX_MS = 15000
_WHILE_WORKING = "[said while you were working] "
_STILL_SPEAKING = "[still speaking] "
_WHOLE_REQUEST = "[whole request] "
_FINISHED = "[the user has finished: that was the whole request]"
_EARLY_WORDS = 2  # enough to name an app: "open notepad"
_EARLY_MORE_WORDS = 3  # how many more to wait for when the first ones led to nothing
_SPEECH_LOST_S = 3.0  # nothing more heard for this long: the rest of the request is not coming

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
    if name in {"click", "click_all"}:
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


def _settle_s(name: str) -> float:
    if name == "wait" or only_observes(name):
        return 0.0
    return _FAST_SETTLE_S if name in _FAST_TOOLS else _SETTLE_S


def _has_settled(reacted: int, still_s: float) -> bool:
    """Whether the screen has reacted and then held still for long enough."""
    return bool(reacted) and still_s >= _STILL_S


def _words(text: str) -> list[str]:
    return re.findall(r"\w+", text.casefold())


def _mentions_app(said: str, apps: list[StartApp]) -> bool:
    """Whether any word said is part of an app's name. Before a request is finished only an app can be opened."""
    # ponytail: any shared word counts ("help" matches "Get Help"); a false match only costs the request it used to.
    words = set(_words(said))
    return any(not words.isdisjoint(_words(app.name)) for app in apps)


def _named_in_full(name: str, said: str, apps: list[StartApp], *, finished: bool) -> bool:
    """Whether the user has finished naming the app: "Visual Studio" may still become "Visual Studio Code"."""
    words, last = _words(said), _words(name)[-1:]
    if not last or last[0] not in words:
        return False
    following = words[words.index(last[0]) + 1 :]
    if not following:
        return finished
    longer = f" {last[0]} {following[0]} "
    return not any(longer in f" {' '.join(_words(app.name))} " for app in apps)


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
        self._thinking: asyncio.Task[None] | None = None
        self._acting: str | None = None
        self._working = False  # a task is under way: the last reply called a tool
        self._halt = False
        self._narrated = False  # the current reply has put its own text on screen
        self._seen: FrameLike | None = None  # the frame the model last saw; coordinates refer to it
        self._hearing = ""  # the words so far of what the user is saying now
        self._speech = asyncio.Event()  # more words, or the finished request
        self._early: str | None = None  # the words being acted on before the user has finished
        self._early_matched = False  # they turned out to be the whole request
        self._early_words = 0  # how many words the last early start had
        self._early_acted = False  # an early start did something, so the next one waits for a full sentence
        self._heard_early = False  # the model has seen the first words of the coming request

    @property
    def busy(self) -> bool:
        return self._working or self._thinking is not None or self._acting is not None

    def hearing(self, words: str) -> None:
        """The words so far, while the user is still speaking."""
        self._hearing = words
        self._speech.set()
        if not self.busy and self._can_start_early():
            self._wake.set()

    def _can_start_early(self) -> bool:
        count = len(self._hearing.split())
        if self._hearing.endswith((".", "?", "!")):
            return count > self._early_words
        enough = count >= (self._early_words + _EARLY_MORE_WORDS if self._early_words else _EARLY_WORDS)
        return enough and not self._early_acted and _mentions_app(self._hearing, self.ctx.apps)

    def heard(self, heard: Heard) -> None:
        text = heard.text or ""
        self._hearing = ""
        self._early_words = 0
        self._early_acted = False
        self._speech.set()
        if self._early is not None and not self._early_matched and not self._inbox:
            pass  # the rest of the request being acted on, so not an instruction to stop or change it
        elif self.busy and _STOP.match(text):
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
                if self._can_start_early():
                    pending = await self._start_early()
                    continue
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
                elif heard and self._heard_early:
                    heard[0] = Heard(text=_WHOLE_REQUEST + (heard[0].text or ""))
                    self._heard_early = False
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
            pending = await self._step()
            steps += bool(pending)

    async def _start_early(self) -> list[Outcome]:
        """Act on the words so far. Returns results only if they were the whole request, so that the task goes on."""
        self._early = self._hearing
        self._early_words = len(self._early.split())
        self._early_matched = False
        self._heard_early = True
        logger.info("early start", extra={"words": self._early_words})
        self._seen = self.ctx.frame
        self.brain.hear([Heard(text=_STILL_SPEAKING + self._early)], [], self._seen.jpeg if self._seen else None)
        try:
            outcomes = await self._step()
        finally:
            self._early = None
        logger.info("early end", extra={"calls": len(outcomes), "matched": self._early_matched})
        if self._early_matched:
            self._heard_early = False
            self._notes.append(_FINISHED)
            return outcomes
        self._working = False
        self._early_acted = bool(outcomes) and not self._inbox
        if outcomes:
            self.brain.results(outcomes)
        return []

    async def _allowed_now(self, call: Call) -> bool:
        """Hold a call made early until it is safe to run, or until it is clear that it should not."""
        while (allowed := self._judge_early(call)) is None:
            self._speech.clear()
            try:
                await asyncio.wait_for(self._speech.wait(), _SPEECH_LOST_S)
            except TimeoutError:
                return False
        return allowed

    def _judge_early(self, call: Call) -> bool | None:
        """Whether a call may run, or None while that depends on what the user says next."""
        if self._early is None or self._early_matched:
            return True
        finished = bool(self._inbox)
        said = (self._inbox[0].text or "") if finished else self._hearing
        if finished and _words(said) == _words(self._early):
            self._inbox.pop(0)
            self._early_matched = True
            return True
        if call.name == "launch_app" and _named_in_full(str(call.args.get("name") or ""), said, self.ctx.apps, finished=finished):
            return True
        return False if finished else None

    async def _step(self) -> list[Outcome]:
        started = time.monotonic()
        calls: asyncio.Queue[Call | None] = asyncio.Queue()
        async with asyncio.TaskGroup() as tg:
            thinking = tg.create_task(self._think(calls))
            outcomes = await self._act(calls)
        if outcomes:
            logger.info("step", extra={
                "calls": len(outcomes), "skipped": sum(o.result.get("error") == "skipped" for o in outcomes),
                "total_ms": round((time.monotonic() - started) * 1000),
            })
        elif thinking.result():
            self._working = False
        return outcomes

    async def _think(self, calls: asyncio.Queue[Call | None]) -> bool:
        """Queue the model's calls as they arrive, then None. False if the user cut the request short."""
        handed_over = False

        def on_call(call: Call) -> None:
            nonlocal handed_over
            handed_over = True
            calls.put_nowait(call)

        self._narrated = False
        self.ctx.report("thinking")
        _native.overlay_text("Working..." if self._working else "Thinking...", _STATUS_MS, kind="status")
        self._thinking = asyncio.create_task(self.brain.think(self._caption, on_call))
        try:
            await self._thinking
            return True
        except asyncio.CancelledError:
            current = asyncio.current_task()
            if current is not None and current.cancelling():
                raise
            logger.info("step cut short by the user")
            return False
        except Exception as error:
            logger.warning("model request failed", exc_info=True)
            if handed_over:
                return True  # the task goes on from the results of the calls that did arrive
            notice = "Model quota exhausted. Check your plan's rate limits." if _is_rate_limit(error) else (
                "Model request failed. Speak again to continue."
            )
            _native.overlay_text(notice, _NOTICE_MS, kind="notice")
            return True
        finally:
            self._thinking = None
            calls.put_nowait(None)

    def _caption(self, text: str) -> None:
        text = text.strip()
        if text:
            self._narrated = True
            _native.overlay_text(text, caption_ms(text), kind="reply")

    def _interrupted_batch(self) -> str | None:
        if self._halt:
            return "stopped by user"
        for item in self._inbox:
            if item.text and _CORRECTION.match(item.text):
                return "redirected by user"
        return None

    async def _act(self, calls: asyncio.Queue[Call | None]) -> list[Outcome]:
        outcomes: list[Outcome] = []
        stop_reason: str | None = None
        last_ran: Call | None = None
        before: bytes | None = None  # the screen just before the last action
        ready_at = 0.0  # when the last action has had long enough to show on screen
        while (call := await calls.get()) is not None:
            i = len(outcomes)
            if i == 0:
                self._working = True
                self.ctx.report("acting")
            settle_s = _settle_s(call.name)
            if stop_reason is None and not await self._allowed_now(call):
                stop_reason = "the user had not finished the request"
            if stop_reason is None:
                if last_ran is not None and not only_observes(call.name) and not only_observes(last_ran.name):
                    if last_ran.name == "type_text":
                        await self._settle(before, ready_at)  # suggestions and search results follow the text
                    else:
                        await asyncio.sleep(_BATCH_STEP_S)
                before = await self._grab() if settle_s > _FAST_SETTLE_S else None
                # Checked last: nothing below waits before the action starts, so a "stop" cannot slip in between.
                stop_reason = self._interrupted_batch()
            if stop_reason is not None:
                outcomes.append(Outcome(call, {"error": "skipped", "reason": stop_reason}))
                continue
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
            if status and (not self._narrated or i > 0 or call.name == "wait"):
                label = f"Step {i + 1}: {status}" if i > 0 else status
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
            ready_at = time.monotonic() + settle_s
            if result.get("error"):
                stop_reason = f"earlier tool {call.name} failed"
            elif call.name == "request_confirmation" and not result.get("approved"):
                stop_reason = "confirmation declined"
            elif self._interrupted_batch() is not None:
                stop_reason = self._interrupted_batch()

        if last_ran is not None:
            ended = time.monotonic()
            await self._settle(before, ready_at)
            settled = time.monotonic()
            frame = await self._capture()
            logger.info("screen settled", extra={
                "tool": last_ran.name, "settle_ms": round((settled - ended) * 1000),
                "capture_ms": round((time.monotonic() - settled) * 1000),
            })
            if frame is not None:
                self._seen = frame
                # Attach the fresh screenshot to the last executed tool outcome.
                for idx in range(len(outcomes) - 1, -1, -1):
                    if outcomes[idx].call is last_ran:
                        outcomes[idx] = Outcome(outcomes[idx].call, outcomes[idx].result, frame.jpeg)
                        break
        return outcomes

    async def _grab(self) -> bytes | None:
        try:
            return (await self.ctx.to_thread(_native.capture_frame)).jpeg
        except RuntimeError:
            return None

    async def _settle(self, before: bytes | None, ready_at: float) -> None:
        """Wait until ready_at, or less once the screen has changed from before and then stopped changing."""
        if before is None:
            await asyncio.sleep(max(0.0, ready_at - time.monotonic()))
            return
        first = await self.ctx.to_thread(thumb, before)
        previous: Image | None = None
        changed_at = time.monotonic()  # when the screen last differed from the poll before
        while (left := ready_at - time.monotonic()) > 0:
            await asyncio.sleep(min(_SETTLE_POLL_S, left))
            jpeg = await self._grab() if time.monotonic() < ready_at else None  # no capture once the time is up
            if jpeg is None:
                continue
            current = await self.ctx.to_thread(thumb, jpeg)
            if previous is None or is_change(changed_cells(previous, current)):
                changed_at = time.monotonic()
            elif _has_settled(changed_cells(first, current), time.monotonic() - changed_at):
                return
            previous = current

    async def _capture(self) -> FrameLike | None:
        try:
            frame = await self.ctx.to_thread(_native.capture_frame)
        except RuntimeError:
            logger.warning("frame capture after tool failed", exc_info=True)
            return None
        if self.ctx.update_frame(frame):
            self._seen = None
        return frame
