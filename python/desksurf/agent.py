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

from desksurf import _native, overlay
from desksurf.apps import StartApp
from desksurf.brains import Brain, Call, Heard, Outcome
from desksurf.coords import FrameLike
from desksurf.tools import (
    CHANGED_CELLS,
    STILL_MS,
    ToolContext,
    dispatch,
    label_unchanged,
    only_observes,
    patience_ms,
    shows_on_screen,
)

logger = logging.getLogger(__name__)

MAX_STEPS = 30  # per instruction; anything the user says resets the count
_SETTLE_S = 0.7  # longest wait for a click, key press or typed text to show its result before the model sees the screen
_FAST_SETTLE_S = 0.12  # a shell command answers with its output, not on screen
_BATCH_STEP_S = 0.08  # brief pause between batched UI actions (e.g. click -> type -> enter)
_FAST_TOOLS = frozenset({"run_powershell"})
_NAMES_ITS_TARGET = frozenset({"launch_app", "focus_window"})  # right whatever is on the screen
_STALE_RECHECKS = 1  # in a row; after that the agent acts anyway, or a playing video would keep it from ever acting
_STALE_REASON = "screen changed since you looked"
_NOTICE_MS = 4000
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


def _settle_s(name: str) -> float:
    if name in _FAST_TOOLS:
        return _FAST_SETTLE_S
    return _SETTLE_S if shows_on_screen(name) else 0.0


def _needs_screen_before(name: str) -> bool:
    """Whether the screen just before a call matters: to check it is still current, or to see what the call changed."""
    return not only_observes(name) and name != "wait" and name not in _FAST_TOOLS


def _screen_bound(name: str) -> bool:
    """Whether a call depends on the screen the model saw when it made it."""
    return _needs_screen_before(name) and name not in _NAMES_ITS_TARGET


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
        self._seen: FrameLike | None = None  # the frame the model last saw; coordinates refer to it
        self._stale_left = _STALE_RECHECKS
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
            overlay.text(_native, "Stopped.", _NOTICE_MS, kind="notice")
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
            overlay.clear(_native)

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
            # Tool results carry the screenshot taken after the action; a request needs one of its own.
            jpeg = None if pending else await self._look_again()
            heard, self._inbox = self._inbox, []
            notes, self._notes = self._notes, []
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
                self.brain.hear(heard, notes, jpeg)
            if self._halt:
                self._halt = False
                self._working = False
                continue
            if steps >= self.max_steps:
                self._working = False
                overlay.text(_native, f"Paused after {steps} steps. Speak to continue.", _NOTICE_MS, kind="notice")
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
        self.brain.hear([Heard(text=_STILL_SPEAKING + self._early)], [], await self._look_again())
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

        self.ctx.report("thinking")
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
            overlay.text(_native, notice, _NOTICE_MS, kind="notice")
            return True
        finally:
            self._thinking = None
            calls.put_nowait(None)

    def _caption(self, text: str) -> None:
        text = text.strip()
        if text:
            overlay.text(_native, text, caption_ms(text), kind="reply")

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
        acted = False  # whether a call of this step may already have changed the screen
        # The last action that can show on screen: the screen just before it, when it was sent, and when it has had
        # long enough to show. Calls that show nothing leave these alone, so the action before them is still awaited.
        before: FrameLike | None = None
        sent_ms = ready_at = 0.0
        patience = 0
        while (call := await calls.get()) is not None:
            if not outcomes:
                self._working = True
                self.ctx.report("acting")
            settle_s = _settle_s(call.name)
            current: FrameLike | None = None
            if stop_reason is None and not await self._allowed_now(call):
                stop_reason = "the user had not finished the request"
            if stop_reason is None:
                if last_ran is not None and not only_observes(call.name) and not only_observes(last_ran.name):
                    if last_ran.name == "type_text":
                        await self._await_screen(before, sent_ms, ready_at, patience)  # suggestions and search results follow the text
                    else:
                        await asyncio.sleep(_BATCH_STEP_S)
                if _needs_screen_before(call.name):
                    current = await self._capture()
                # Checked last: nothing below waits before the action starts, so a "stop" cannot slip in between.
                stop_reason = self._interrupted_batch()
            fresh_jpeg = None
            if stop_reason is None and not acted and current is not None and self._is_stale(call.name, current):
                stop_reason = _STALE_REASON
                self._stale_left -= 1
                self._seen = current
                fresh_jpeg = current.jpeg
            if stop_reason is not None:
                outcomes.append(Outcome(call, {"error": "skipped", "reason": stop_reason}, fresh_jpeg))
                continue
            if not only_observes(call.name):
                acted = True
                self._stale_left = _STALE_RECHECKS
            if call.name != "wait" and self._seen is not None:
                if self.ctx.frame is not None and self.ctx.frame.geometry != self._seen.geometry:
                    self._seen = None
                    outcomes.append(Outcome(call, {"error": "screen_geometry_changed"}))
                    stop_reason = "screen_geometry_changed"
                    continue
                self.ctx.frame = self._seen  # coordinate actions use the frame the model actually saw
            self._acting = call.name
            started = time.monotonic()
            if settle_s:
                before = current
                sent_ms = _native.now_ms()
            try:
                result = await dispatch(call.name, call.args, self.ctx)
            finally:
                self._acting = None
            logger.info("tool call", extra={
                "tool": call.name, "error": result.get("error"), "ran_ms": round((time.monotonic() - started) * 1000),
            })
            outcomes.append(Outcome(call, result))
            last_ran = call
            if settle_s:
                ready_at = time.monotonic() + settle_s
                patience = patience_ms(call.name, result)
            if result.get("error"):
                stop_reason = f"earlier tool {call.name} failed"
            elif call.name == "request_confirmation" and not result.get("approved"):
                stop_reason = "confirmation declined"
            elif self._interrupted_batch() is not None:
                stop_reason = self._interrupted_batch()

        if last_ran is not None:
            await self._show_result(outcomes, last_ran, before, sent_ms, ready_at, patience)
        return outcomes

    async def _show_result(
        self, outcomes: list[Outcome], last_ran: Call, before: FrameLike | None, sent_ms: float, ready_at: float, patience: int,
    ) -> None:
        """Attach the screen as the last call to run left it, once it has settled."""
        ended = time.monotonic()
        frame, changed = await self._await_screen(before, sent_ms, ready_at, patience)
        logger.info("screen settled", extra={
            "tool": last_ran.name, "settle_ms": round((time.monotonic() - ended) * 1000), "changed": changed,
        })
        if frame is None:
            return
        self._seen = frame
        idx = next(i for i, outcome in enumerate(outcomes) if outcome.call is last_ran)
        result = label_unchanged(last_ran.name, outcomes[idx].result, before, frame)
        outcomes[idx] = Outcome(last_ran, result, frame.jpeg)

    def _is_stale(self, name: str, current: FrameLike) -> bool:
        """Whether the screen a call depends on has changed since the model decided on it."""
        if not _screen_bound(name) or self._seen is None or self._stale_left <= 0 or current.seq == self._seen.seq:
            return False
        cells = current.changed_cells(self._seen)
        if cells > CHANGED_CELLS:
            logger.info("stale screen", extra={"cells": cells})
        return cells > CHANGED_CELLS

    async def _look_again(self) -> bytes | None:
        """The screen as it is now, for the model to see: coordinates in its reply refer to this frame."""
        self._seen = await self._capture() or self.ctx.frame
        return self._seen.jpeg if self._seen else None

    async def _await_screen(
        self, before: FrameLike | None, sent_ms: float, ready_at: float, patience: int,
    ) -> tuple[FrameLike | None, bool]:
        """The screen once it has reacted to an action and held still, or at ready_at, and whether it changed.

        A screen on which nothing has changed by ready_at gets up to patience milliseconds more.
        """
        left_s = max(0.0, ready_at - time.monotonic())
        if before is None:
            await asyncio.sleep(left_s)
            return await self._capture(), False
        try:
            frame, changed = await self.ctx.to_thread(
                _native.await_screen, sent_ms, before, STILL_MS, round(left_s * 1000), patience,
            )
        except RuntimeError:
            logger.warning("waiting for the screen failed", exc_info=True)
            return None, False
        self.ctx.update_frame(frame)
        return frame, changed

    async def _capture(self) -> FrameLike | None:
        try:
            frame = await self.ctx.to_thread(_native.capture_frame)
        except RuntimeError:
            logger.warning("frame capture failed", exc_info=True)
            return None
        self.ctx.update_frame(frame)
        return frame
