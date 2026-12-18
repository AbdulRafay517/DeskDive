import asyncio
import logging
import shutil
import time
from contextlib import AsyncExitStack
from dataclasses import dataclass, field

from google import genai
from google.genai import errors, types
from google.genai.live import AsyncSession
from websockets.exceptions import ConnectionClosed

from deskdive import _native
from deskdive import browser as browser_mod
from deskdive.apps import find_raycast, load_start_apps
from deskdive.audio import MIC_MIME, mic_chunks
from deskdive.prompt import build_instruction
from deskdive.settings import Settings
from deskdive.shell import is_elevated
from deskdive.tools import (
    TOOL_DECLARATIONS,
    ToolContext,
    dispatch,
    optional_declarations,
    screen_changed,
)

logger = logging.getLogger(__name__)

_FRAME_PERIOD_S = 1.0
_POLL_PERIOD_S = 0.05
_MAX_RECONNECTS = 5
_RECONNECT_WINDOW_S = 60.0
_TOOK_OVER_NOTE = "[user took over the mouse/keyboard — stop and wait]"
_CAPTION_BASE_MS = 4000
_CAPTION_MS_PER_CHAR = 50
_CAPTION_MAX_MS = 15000
_HEARD_MS = 4000
_SETTLE_S = 0.4  # let a click or key press render before showing the model the result
_WATCH_WINDOW_S = 30.0  # cold app launches can take 20 s+
_WATCH_POLL_S = 1.0
_MAX_WAKES = 3  # per user request
# Measured on gemini-4-live: turn_complete arrives with every tool call, not when the model is finished, and the
# next step follows the tool result 3-10 s later. A wake inside that gap interrupts the step and restarts it.
_QUIET_S = 10.0
_WAKE_NOTE = "[screen changed. If the task is unfinished, continue it; otherwise say nothing]"
_NOT_RUN: dict[str, object] = {
    "error": "not_run",
    "detail": "Sent before the previous action's result arrived, so it was not run. Decide the next action from the screenshot.",
}
_INTERRUPTED_NOTE = "[connection dropped mid-action; unfinished actions were abandoned — check the screen before continuing]"


class _Reconnect(Exception):
    pass


class _Cancel(Exception):
    pass


@dataclass
class _Resume:
    handle: str | None = None


@dataclass
class _Turn:
    caption: str = ""
    heard: str = ""  # the user's words so far, shown at once so they know they were heard
    used_tools: bool = False  # acted since the user last spoke
    # Screen watch: a model turn that acted and then ended is woken once the screen settles into something new,
    # because new video frames alone never give the model a turn.
    watch_until: float = 0.0
    watch_baseline: bytes | None = None
    wakes_left: int = _MAX_WAKES
    active_at: float = 0.0  # last message from the server

    def stop_watching(self) -> None:
        self.watch_until = 0.0


@dataclass
class _Tools:
    queue: asyncio.Queue[types.FunctionCall] = field(default_factory=asyncio.Queue)
    cancelled: set[str] = field(default_factory=set)
    running: types.FunctionCall | None = None
    replied_at: float = 0.0  # last tool result sent

    @property
    def busy(self) -> bool:
        return self.running is not None or not self.queue.empty()


def _abort_pending() -> None:
    _native.cancel_decision()
    _native.overlay_clear()


def _config(handle: str | None, ctx: ToolContext | None = None) -> types.LiveConnectConfig:
    browser = ctx.browser.declarations if ctx and ctx.browser else []
    declarations = TOOL_DECLARATIONS + (optional_declarations(ctx) if ctx else []) + browser
    instruction = build_instruction(
        raycast=bool(ctx and ctx.raycast_hotkey),
        powershell=ctx is not None and ctx.powershell,
        everything=ctx is not None and ctx.everything,
    )
    return types.LiveConnectConfig(
        response_modalities=[types.Modality.AUDIO],
        system_instruction=instruction,
        tools=[types.Tool(function_declarations=[types.FunctionDeclaration.model_validate(d) for d in declarations])],
        context_window_compression=types.ContextWindowCompressionConfig(sliding_window=types.SlidingWindow()),
        session_resumption=types.SessionResumptionConfig(handle=handle),
        input_audio_transcription=types.AudioTranscriptionConfig(),
        output_audio_transcription=types.AudioTranscriptionConfig(),
    )


async def _mic_loop(session: AsyncSession) -> None:
    async for chunk in mic_chunks():
        await session.send_realtime_input(audio=types.Blob(data=chunk, mime_type=MIC_MIME))


async def _frame_loop(session: AsyncSession, ctx: ToolContext) -> None:
    while True:
        try:
            frame = await asyncio.to_thread(_native.capture_frame)
        except RuntimeError:
            logger.warning("frame capture failed", exc_info=True)
        else:
            ctx.frame = frame
            await session.send_realtime_input(video=types.Blob(data=frame.jpeg, mime_type="image/jpeg"))
        await asyncio.sleep(_FRAME_PERIOD_S)


def _caption_ms(text: str) -> int:
    return min(_CAPTION_BASE_MS + _CAPTION_MS_PER_CHAR * len(text), _CAPTION_MAX_MS)


# Live models only answer in audio; the audio is dropped and its transcript is shown as a caption instead.
def _handle_content(content: types.LiveServerContent, turn: _Turn, tools: _Tools, ctx: ToolContext) -> None:
    confirming = tools.running is not None and tools.running.name == "request_confirmation"
    heard = content.input_transcription.text if content.input_transcription else None
    if heard:
        logger.info("user", extra={"text": heard})
        turn.stop_watching()
        turn.wakes_left = _MAX_WAKES
        turn.used_tools = False
        ctx.user_spoke.set()
        turn.heard += heard
        if not confirming:
            _native.overlay_text(f"You: {turn.heard.strip()}", _HEARD_MS)
    chunk = content.output_transcription.text if content.output_transcription else None
    if chunk:  # speaking does not stop the watch: a model that says "opening Spotify" and stops still needs waking
        turn.heard = ""
        turn.caption += chunk
        logger.info("model", extra={"text": chunk})
        if not confirming:  # the confirmation prompt owns the caption until the user decides
            _native.overlay_text(turn.caption.strip(), _caption_ms(turn.caption))
    if content.turn_complete and turn.used_tools and turn.wakes_left > 0 and ctx.frame is not None:
        turn.watch_until = time.monotonic() + _WATCH_WINDOW_S
        turn.watch_baseline = ctx.frame.jpeg
    if content.interrupted:
        logger.info("model interrupted")
    if content.interrupted or content.turn_complete:
        turn.caption = ""
        turn.heard = ""


def _cancel_calls(ids: set[str], tools: _Tools) -> None:
    tools.cancelled |= ids
    if tools.running is not None and tools.running.id in ids:
        _native.cancel_decision()  # the one running action that can still be stopped: a pending confirmation
    logger.info("tool calls cancelled", extra={"ids": sorted(ids)})


def _handle_message(msg: types.LiveServerMessage, turn: _Turn, tools: _Tools, resume: _Resume, ctx: ToolContext) -> None:
    update = msg.session_resumption_update
    if update and update.resumable and update.new_handle:
        resume.handle = update.new_handle
        logger.debug("resumption handle updated")
    if msg.go_away is not None:
        logger.info("go_away received", extra={"time_left": msg.go_away.time_left})
        raise _Reconnect
    if msg.tool_call or msg.server_content:
        turn.active_at = time.monotonic()
    if msg.tool_call:
        turn.heard = ""
        turn.used_tools = True
        turn.stop_watching()
        calls = msg.tool_call.function_calls or []
        if len(calls) > 1:
            logger.info("model sent several tool calls at once", extra={"tools": [c.name for c in calls]})
        for call in calls:
            tools.queue.put_nowait(call)
    if msg.tool_call_cancellation:
        _cancel_calls(set(msg.tool_call_cancellation.ids or []), tools)
    if msg.server_content:
        _handle_content(msg.server_content, turn, tools, ctx)


async def _receive_loop(session: AsyncSession, tools: _Tools, resume: _Resume, ctx: ToolContext, turn: _Turn) -> None:
    while True:  # receive() ends after each model turn
        async for msg in session.receive():
            _handle_message(msg, turn, tools, resume, ctx)


async def _watch_loop(session: AsyncSession, tools: _Tools, ctx: ToolContext, turn: _Turn) -> None:
    previous: bytes | None = None
    while True:
        await asyncio.sleep(_WATCH_POLL_S)
        baseline = turn.watch_baseline
        now = time.monotonic()
        working = tools.busy or now - max(turn.active_at, tools.replied_at) < _QUIET_S
        if ctx.frame is None or baseline is None or working or now > turn.watch_until:
            previous = None
            continue
        current = ctx.frame.jpeg
        changed = await asyncio.to_thread(screen_changed, baseline, current)
        # Wake only once the change has settled, not mid splash screen; steady motion (video) never settles.
        settled = previous is not None and not await asyncio.to_thread(screen_changed, previous, current)
        previous = current
        if changed and settled:
            turn.stop_watching()
            turn.wakes_left -= 1
            logger.info("screen settled after the model stopped; waking it", extra={"wakes_left": turn.wakes_left})
            await _say(session, _WAKE_NOTE)


def _loggable(args: dict[str, object]) -> dict[str, object]:
    # Typed text can be a password; log only its length.
    return {k: f"<{len(str(v))} chars>" if k == "text" else v for k, v in args.items()}


async def _screen_after(ctx: ToolContext) -> list[types.FunctionResponsePart] | None:
    # Measured: frames streamed while a call is pending never reach the model; without this it judges every step
    # from the screen as it was before its own action.
    await asyncio.sleep(_SETTLE_S)
    try:
        frame = await asyncio.to_thread(_native.capture_frame)
    except RuntimeError:
        logger.warning("frame capture after tool failed", exc_info=True)
        return None
    ctx.frame = frame
    return [types.FunctionResponsePart(inline_data=types.FunctionResponseBlob(data=frame.jpeg, mime_type="image/jpeg"))]


def _take_unseen(tools: _Tools) -> list[types.FunctionCall]:
    # Measured: the model sends click, type, enter in one go, all decided from the screen before the first of them.
    # Whatever is queued when a result goes out was chosen without seeing that result, so it is answered, not run.
    # ponytail: a call still in flight at that moment slips through; drop it by arrival time if that shows up in logs.
    unseen: list[types.FunctionCall] = []
    while not tools.queue.empty():
        call = tools.queue.get_nowait()
        if call.id not in tools.cancelled:
            logger.info("tool call not run: sent before the previous result", extra={"tool": call.name})
            unseen.append(call)
    return unseen


async def _tool_worker(session: AsyncSession, tools: _Tools, ctx: ToolContext) -> None:
    while True:
        call = await tools.queue.get()
        name = call.name or ""
        if call.id in tools.cancelled:
            logger.info("tool call skipped: cancelled", extra={"tool": name})
            continue
        tools.running = call
        args = dict(call.args or {})
        started = time.monotonic()
        result = await dispatch(name, args, ctx)
        ran_ms = round((time.monotonic() - started) * 1000)
        logger.info(
            "tool call",
            extra={
                "tool": name,
                "tool_args": _loggable(args),
                "error": result.get("error"),
                "approved": result.get("approved"),
                "ran_ms": ran_ms,
            },
        )
        if call.id not in tools.cancelled:
            parts = await _screen_after(ctx)
            ran = types.FunctionResponse(id=call.id, name=name, response=result, parts=parts)
            skipped = [types.FunctionResponse(id=c.id, name=c.name, response=_NOT_RUN) for c in _take_unseen(tools)]
            await session.send_tool_response(function_responses=[ran, *skipped])
            tools.replied_at = time.monotonic()
        tools.running = None


async def _say(session: AsyncSession, note: str) -> None:
    await session.send_client_content(turns=types.Content(role="user", parts=[types.Part(text=note)]), turn_complete=True)


async def _on_event(event: str | None, session: AsyncSession, tools: _Tools) -> None:
    if event == "cancel":
        logger.info("cancelled by user (Esc Esc)")
        raise _Cancel
    if event != "user_took_over":
        return
    if not tools.busy:
        logger.debug("user input while idle; ignored")
        return
    logger.info("user took over")
    await _say(session, _TOOK_OVER_NOTE)


async def _event_loop(session: AsyncSession, tools: _Tools) -> None:
    while True:
        await _on_event(_native.poll_event(), session, tools)
        await asyncio.sleep(_POLL_PERIOD_S)


async def _session(
    client: genai.Client,
    settings: Settings,
    ctx: ToolContext,
    resume: _Resume,
    tools: _Tools,
    interrupted: bool,
) -> None:
    async with client.aio.live.connect(model=settings.model, config=_config(resume.handle, ctx)) as session:
        logger.info("connected", extra={"model": settings.model, "resumed": resume.handle is not None})
        # The resume handle is never issued mid-function-call, so abandoned call ids are unknown to the
        # resumed session; a FunctionResponse for them would be rejected. Tell the model in a note instead.
        if interrupted:
            await _say(session, _INTERRUPTED_NOTE)
        async with asyncio.TaskGroup() as tg:
            tg.create_task(_mic_loop(session))
            tg.create_task(_frame_loop(session, ctx))
            turn = _Turn()
            tg.create_task(_receive_loop(session, tools, resume, ctx, turn))
            tg.create_task(_watch_loop(session, tools, ctx, turn))
            tg.create_task(_tool_worker(session, tools, ctx))
            tg.create_task(_event_loop(session, tools))


async def _run_sessions(settings: Settings, ctx: ToolContext) -> None:
    # Live is served only on v1beta/v1alpha; the SDK's default v1 answers every Live connect with HTTP 404.
    client = genai.Client(api_key=settings.api_key, http_options=types.HttpOptions(api_version="v1beta"))
    resume = _Resume()
    attempts: list[float] = []
    interrupted = False
    while True:
        cancelled = False
        tools = _Tools()
        try:
            await _session(client, settings, ctx, resume, tools, interrupted)
        except* _Cancel:
            cancelled = True
        except* (_Reconnect, errors.APIError, ConnectionClosed, OSError) as group:
            logger.warning("session ended, reconnecting", extra={"reason": repr(group.exceptions[0])})
        interrupted = tools.busy
        _abort_pending()
        if cancelled:
            return
        now = time.monotonic()
        attempts = [t for t in attempts if now - t < _RECONNECT_WINDOW_S]
        if len(attempts) >= _MAX_RECONNECTS:
            logger.error("giving up: too many reconnects", extra={"attempts": len(attempts)})
            raise SystemExit(1)
        attempts.append(now)
        await asyncio.sleep(len(attempts) - 1)


async def run(settings: Settings) -> None:
    try:
        await asyncio.to_thread(_native.start)
        apps = await asyncio.to_thread(load_start_apps)
        async with AsyncExitStack() as stack:
            browser = await browser_mod.connect(stack, settings.browser_mcp_url)
            raycast = find_raycast(apps)
            elevated = is_elevated()
            powershell = shutil.which("powershell") is not None and not elevated
            everything = shutil.which("es") is not None
            checks = {"raycast": raycast is not None, "powershell": powershell, "everything": everything, "browser": browser is not None}
            logger.info("startup checks", extra=checks)
            if elevated:
                logger.warning("PowerShell tool off: DeskDive is running as administrator")
            elif not powershell:
                logger.warning("PowerShell tool off: powershell.exe not found")
            ctx = ToolContext(
                native=_native,
                frame=None,
                apps=apps,
                browser=browser,
                powershell=powershell,
                raycast_hotkey=settings.raycast_hotkey if raycast else None,
                everything=everything,
            )
            await _run_sessions(settings, ctx)
    finally:
        # sync on purpose: must run even while the task is being cancelled
        _abort_pending()  # an orphaned await_decision thread would otherwise hold asyncio.run open
        _native.stop()
