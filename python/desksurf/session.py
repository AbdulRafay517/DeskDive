import asyncio
import logging
import os
import shutil
import time
from contextlib import AsyncExitStack, aclosing
from dataclasses import dataclass, field
from functools import partial
from pathlib import Path

from google import genai
from google.genai import errors, types
from google.genai.live import AsyncSession
from websockets.exceptions import ConnectionClosed

from desksurf import _native, overlay
from desksurf import browser as browser_mod
from desksurf.agent import Agent
from desksurf.audio import MIC_MIME, mic_chunks
from desksurf.brains import make_brain
from desksurf.control import SessionControl
from desksurf.coords import FrameLike
from desksurf.ear import hear_audio, hear_with_openai
from desksurf.prompt import build_instruction
from desksurf.settings import Settings
from desksurf.tools import (
    CHANGED_CELLS,
    STILL_MS,
    TOOL_DECLARATIONS,
    ToolContext,
    dispatch,
    label_unchanged,
    only_observes,
    optional_declarations,
    patience_ms,
    runs_in_background,
    shows_on_screen,
)

logger = logging.getLogger(__name__)

_FRAME_PERIOD_S = 1.0
_POLL_PERIOD_S = 0.05
_MAX_RECONNECTS = 5
_RECONNECT_WINDOW_S = 60.0
_CAPTION_BASE_MS = 4000
_CAPTION_MS_PER_CHAR = 50
_CAPTION_MAX_MS = 15000
_SETTLE_MS = 700  # longest wait for an action to show its result before the model sees the screen
_WATCH_WINDOW_S = 30.0  # cold app launches can take 20 s+
_WATCH_POLL_S = 1.0
_MAX_WAKES = 3  # per user request
# Measured on gemini-4-live: turn_complete arrives with every tool call, not when the model is finished, and the
# next step follows the tool result 3-10 s later. A wake inside that gap interrupts the step and restarts it.
_QUIET_S = 10.0
_WAKE_NOTE = "[screen changed. If the task is unfinished, continue it; otherwise say nothing]"
_CONTINUE_NOTE = (
    "[The latest tool result included a next step. Check the result and the user's latest request. "
    "If that step is still needed and authorized, continue from the result. Otherwise say nothing.]"
)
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
    used_tools: bool = False  # acted since the user last spoke, or was still acting when they spoke
    # Screen watch: a model turn that acted and then ended is woken once the screen settles into something new,
    # because new video frames alone never give the model a turn.
    watch_until: float = 0.0
    watch_baseline: FrameLike | None = None
    watch_geometry_revision: int = 0
    wakes_left: int = _MAX_WAKES
    active_at: float = 0.0  # last message from the server

    def stop_watching(self) -> None:
        self.watch_until = 0.0


@dataclass
class _Lane:
    queue: asyncio.Queue[types.FunctionCall] = field(default_factory=asyncio.Queue)
    running: types.FunctionCall | None = None

    @property
    def busy(self) -> bool:
        return self.running is not None or not self.queue.empty()


@dataclass
class _Tools:
    # Calls that act on the desktop run one at a time, in the order the model sent them. Calls that only observe have
    # a lane of their own. Measured on gemini-4-live: asked about the screen while a 12 s command ran, the model
    # called look to answer; in the acting lane that look, and the answer with it, waited for the command to finish.
    acting: _Lane = field(default_factory=_Lane)
    observing: _Lane = field(default_factory=_Lane)
    cancelled: set[str] = field(default_factory=set)
    replied_at: float = 0.0  # last tool result sent
    continuation_call: types.FunctionCall | None = None
    continuation_ready: bool = False
    continuation_used: bool = False  # one recovery wake per user request

    @property
    def lanes(self) -> tuple[_Lane, _Lane]:
        return self.acting, self.observing

    @property
    def busy(self) -> bool:
        return self.acting.busy or self.observing.busy


def _abort_pending() -> None:
    _native.cancel_decision()
    overlay.clear(_native)


def _declaration(decl: dict, ctx: ToolContext | None) -> types.FunctionDeclaration:
    # Stated for every tool: which behavior an undeclared function gets differs between Live models.
    behavior = types.Behavior.NON_BLOCKING if runs_in_background(decl["name"], ctx) else types.Behavior.BLOCKING
    return types.FunctionDeclaration.model_validate({**decl, "behavior": behavior})


def _declarations(ctx: ToolContext | None) -> list[dict]:
    browser = ctx.browser.declarations if ctx and ctx.browser else []
    return TOOL_DECLARATIONS + (optional_declarations(ctx) if ctx else []) + browser


def _instruction(ctx: ToolContext | None, *, standard: bool = False) -> str:
    return build_instruction(
        raycast=bool(ctx and ctx.raycast_hotkey),
        powershell=ctx is not None and ctx.powershell,
        everything=ctx is not None and ctx.everything,
        standard=standard,
    )


def _config(handle: str | None, ctx: ToolContext | None = None) -> types.LiveConnectConfig:
    return types.LiveConnectConfig(
        response_modalities=[types.Modality.AUDIO],
        system_instruction=_instruction(ctx),
        tools=[types.Tool(function_declarations=[_declaration(d, ctx) for d in _declarations(ctx)])],
        context_window_compression=types.ContextWindowCompressionConfig(sliding_window=types.SlidingWindow()),
        session_resumption=types.SessionResumptionConfig(handle=handle),
        input_audio_transcription=types.AudioTranscriptionConfig(),
        output_audio_transcription=types.AudioTranscriptionConfig(),
    )


async def _mic_loop(session: AsyncSession) -> None:
    async with aclosing(mic_chunks()) as chunks:
        async for chunk in chunks:
            await session.send_realtime_input(audio=types.Blob(data=chunk, mime_type=MIC_MIME))


async def _frame_loop(session: AsyncSession | None, ctx: ToolContext) -> None:
    while True:
        try:
            frame = await ctx.to_thread(_native.capture_frame)
        except RuntimeError:
            logger.warning("frame capture failed", exc_info=True)
        else:
            ctx.update_frame(frame)
            if session is not None:
                await session.send_realtime_input(video=types.Blob(data=frame.jpeg, mime_type="image/jpeg"))
        await asyncio.sleep(_FRAME_PERIOD_S)


def _caption_ms(text: str) -> int:
    return min(_CAPTION_BASE_MS + _CAPTION_MS_PER_CHAR * len(text), _CAPTION_MAX_MS)


# Live models only answer in audio; the audio is dropped and its transcript is shown as a caption instead.
def _handle_content(content: types.LiveServerContent, turn: _Turn, tools: _Tools, ctx: ToolContext) -> None:
    confirming = tools.acting.running is not None and tools.acting.running.name == "request_confirmation"
    heard = content.input_transcription.text if content.input_transcription else None
    if heard:
        ctx.report("thinking")
        logger.info("user", extra={"text": heard})
        turn.stop_watching()
        turn.wakes_left = _MAX_WAKES
        tools.continuation_call = None
        tools.continuation_used = False
        # Measured on gemini-4-live: speech cancels a pending blocking call (tool_call_cancellation), but a non-blocking
        # one keeps running and the model answers beside it. That call's result still belongs to the task, so the
        # task counts as acted on and the screen watch can arm after the spoken reply.
        turn.used_tools = tools.busy
    chunk = content.output_transcription.text if content.output_transcription else None
    if chunk:  # speaking does not stop the watch: a model that says "opening Spotify" and stops still needs waking
        turn.caption += chunk
        logger.info("model", extra={"text": chunk})
        if not confirming:  # the confirmation prompt owns the caption until the user decides
            overlay.text(_native, turn.caption.strip(), _caption_ms(turn.caption), kind="reply")
    if content.turn_complete and turn.used_tools and turn.wakes_left > 0 and ctx.frame is not None:
        turn.watch_until = time.monotonic() + _WATCH_WINDOW_S
        turn.watch_baseline = ctx.frame
        turn.watch_geometry_revision = ctx.geometry_revision
    if content.interrupted:
        logger.info("model interrupted")
        tools.continuation_call = None
    if content.interrupted or content.turn_complete:
        ctx.report("listening")
        turn.caption = ""


def _cancel_calls(ids: set[str], tools: _Tools, ctx: ToolContext) -> None:
    tools.cancelled |= ids
    if tools.continuation_call is not None and tools.continuation_call.id in ids:
        tools.continuation_call = None
    acting = tools.acting.running
    if acting is not None and acting.name == "click_named" and acting.id in ids:
        _native.cancel_tool(named_click=True)
    if any(lane.running is not None and lane.running.id in ids for lane in tools.lanes):
        # The running actions that can still be stopped: a pending confirmation and a wait.
        _native.cancel_decision()
        _native.cancel_tool()
    logger.info("tool calls cancelled", extra={"ids": sorted(ids)})


def _enqueue(call: types.FunctionCall, tools: _Tools, ctx: ToolContext) -> None:
    if only_observes(call.name or ""):
        tools.observing.queue.put_nowait(call)
        return
    tools.acting.queue.put_nowait(call)
    if call.name not in {"show_text", "point_at"}:
        tools.continuation_call = call if _next_step(call) else None
        tools.continuation_ready = False
    # A wait still running when the model sends its next action would hold that action back for up to 10 s; the model
    # has moved on, so the wait ends now.
    _native.cancel_tool()


def _next_step(call: types.FunctionCall) -> str:
    if call.name in {"run_powershell", "launch_app"}:
        step = (call.args or {}).get("next_step")
        if isinstance(step, str):
            return step.strip()
    return ""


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
        turn.used_tools = True
        turn.stop_watching()
        for call in msg.tool_call.function_calls or []:
            _enqueue(call, tools, ctx)
    if msg.tool_call_cancellation:
        _cancel_calls(set(msg.tool_call_cancellation.ids or []), tools, ctx)
    if msg.server_content:
        _handle_content(msg.server_content, turn, tools, ctx)


async def _receive_loop(session: AsyncSession, tools: _Tools, resume: _Resume, ctx: ToolContext, turn: _Turn) -> None:
    while True:  # receive() ends after each model turn
        async for msg in session.receive():
            _handle_message(msg, turn, tools, resume, ctx)


async def _watch_loop(session: AsyncSession, tools: _Tools, ctx: ToolContext, turn: _Turn) -> None:
    previous: FrameLike | None = None
    while True:
        await asyncio.sleep(_WATCH_POLL_S)
        baseline = turn.watch_baseline
        if turn.watch_geometry_revision != ctx.geometry_revision:
            turn.stop_watching()
            turn.watch_baseline = None
            previous = None
        now = time.monotonic()
        working = tools.busy or now - max(turn.active_at, tools.replied_at) < _QUIET_S
        if (
            not working
            and tools.continuation_call is not None
            and tools.continuation_ready
            and not tools.continuation_used
        ):
            # The model can narrate a partial result, or stay silent, and leave the declared next step pending.
            tools.continuation_used = True
            turn.stop_watching()
            logger.info("tool continuation stalled; waking the model")
            await _say(session, _CONTINUE_NOTE)
            continue
        if ctx.frame is None or baseline is None or working or now > turn.watch_until:
            previous = None
            continue
        current = ctx.frame
        changed = current.changed_cells(baseline) > CHANGED_CELLS
        # Wake only once the change has settled, not mid splash screen; steady motion (video) never settles.
        settled = previous is not None and current.changed_cells(previous) <= CHANGED_CELLS
        previous = current
        if changed and settled:
            turn.stop_watching()
            turn.wakes_left -= 1
            logger.info("screen settled after the model stopped; waking it", extra={"wakes_left": turn.wakes_left})
            await _say(session, _WAKE_NOTE)


def _loggable(args: dict[str, object]) -> dict[str, object]:
    # Typed text can be a password; log only its length.
    return {k: f"<{len(str(v))} chars>" if k == "text" else v for k, v in args.items()}


async def _screen_before(name: str, ctx: ToolContext) -> FrameLike | None:
    """The screen just before a call that may change it. None for a call that cannot: its result has nothing to wait for."""
    if not shows_on_screen(name) and name != "run_powershell":
        return None
    try:
        return await ctx.to_thread(_native.capture_frame)
    except RuntimeError:
        logger.warning("frame capture before tool failed", exc_info=True)
        return None


async def _screen_after(ctx: ToolContext, before: FrameLike | None, sent_ms: float, patience: int) -> FrameLike | None:
    """The screen once it has reacted to a call and held still."""
    # Measured on gemini-4-live: frames streamed while a call is pending do reach the model, but at one frame a second
    # the newest can predate the action. This one is taken after the action has settled, so the model judges the step
    # from its result and not from the screen as it was before.
    try:
        if before is None:
            frame = await ctx.to_thread(_native.capture_frame)
        else:
            frame, _ = await ctx.to_thread(
                _native.await_screen, sent_ms, before, STILL_MS, _SETTLE_MS, patience,
            )
    except RuntimeError:
        logger.warning("frame capture after tool failed", exc_info=True)
        return None
    ctx.update_frame(frame)
    return frame


async def _let_action_show(lane: _Lane, tools: _Tools, ctx: ToolContext) -> None:
    """Holds a look back until the action it was sent along with has shown. A long-running call does not hold it."""
    while lane is tools.observing and tools.acting.busy:
        running = tools.acting.running
        if running is not None and runs_in_background(running.name or "", ctx):
            return
        await asyncio.sleep(_POLL_PERIOD_S)


async def _with_screen(
    name: str, result: dict[str, object], ctx: ToolContext, before: FrameLike | None, sent_ms: float,
) -> tuple[dict[str, object], list[types.FunctionResponsePart] | None]:
    """A call's result and the screenshot to send with it."""
    frame = await _screen_after(ctx, before, sent_ms, patience_ms(name, result))
    if frame is None:
        return result, None
    image = types.FunctionResponseBlob(data=frame.jpeg, mime_type="image/jpeg")
    return label_unchanged(name, result, before, frame), [types.FunctionResponsePart(inline_data=image)]


def _scheduling(name: str, result: dict[str, object], ctx: ToolContext) -> types.FunctionResponseScheduling | None:
    if not runs_in_background(name, ctx):
        return None  # a blocking call: the model is waiting for this result and nothing else
    if "interrupted" in result:
        # A wait the model replaced with a newer action. That action's result gives the model its turn; this is only
        # recorded, so it cannot start a second, competing turn.
        return types.FunctionResponseScheduling.SILENT
    # The result must give the model a turn, or the task stops here. WHEN_IDLE and not INTERRUPT: the only thing the
    # model can be doing while a background call runs is answering the user, and a tool result must not cut that off.
    return types.FunctionResponseScheduling.WHEN_IDLE


async def _tool_worker(session: AsyncSession, lane: _Lane, tools: _Tools, ctx: ToolContext) -> None:
    while True:
        call = await lane.queue.get()
        name = call.name or ""
        lane.running = call
        before = await _screen_before(name, ctx)
        if call.id in tools.cancelled:
            logger.info("tool call skipped: cancelled", extra={"tool": name})
            lane.running = None
            continue
        args = dict(call.args or {})
        started = time.monotonic()
        sent_ms = _native.now_ms()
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
            await _let_action_show(lane, tools, ctx)
            result, parts = await _with_screen(name, result, ctx, before, sent_ms)
            if call.id in tools.cancelled:
                lane.running = None
                continue
            if tools.continuation_call is call:
                result["next_step"] = _next_step(call)
            scheduling = _scheduling(name, result, ctx)
            await session.send_tool_response(
                function_responses=types.FunctionResponse(
                    id=call.id, name=name, response=result, parts=parts, scheduling=scheduling
                )
            )
            tools.replied_at = time.monotonic()
            if tools.continuation_call is call:
                tools.continuation_ready = (
                    scheduling == types.FunctionResponseScheduling.WHEN_IDLE and result.get("error") != "blocked"
                )
        lane.running = None


async def _say(session: AsyncSession, note: str) -> None:
    await session.send_client_content(turns=types.Content(role="user", parts=[types.Part(text=note)]), turn_complete=True)


async def _event_loop() -> None:
    while True:
        # user_took_over needs nothing here: native input waits for the user to go idle, then the agent carries on.
        if _native.poll_event() == "cancel":
            logger.info("cancelled by user (Esc Esc)")
            raise _Cancel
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
        ctx.report("listening")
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
            for lane in tools.lanes:
                tg.create_task(_tool_worker(session, lane, tools, ctx))
            tg.create_task(_event_loop())


async def _run_sessions(settings: Settings, ctx: ToolContext) -> None:
    # Live is served only on v1beta/v1alpha; the SDK's default v1 answers every Live connect with HTTP 404.
    # The public SDK has distinct sync and async client lifetimes.
    # https://googleapis.github.io/python-genai/#client-context-managers
    with genai.Client(api_key=settings.api_key, http_options=types.HttpOptions(api_version="v1beta")) as client:
        async with client.aio:
            await _live_session_loop(client, settings, ctx)


async def _live_session_loop(client: genai.Client, settings: Settings, ctx: ToolContext) -> None:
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
            logger.warning("session ended, reconnecting", extra={"error_type": type(group.exceptions[0]).__name__})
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
        ctx.report("reconnecting")
        await asyncio.sleep(len(attempts) - 1)


async def _run_standard(settings: Settings, ctx: ToolContext) -> None:
    brain = make_brain(settings, _instruction(ctx, standard=True), _declarations(ctx))
    agent = Agent(brain, ctx)
    mic_on = asyncio.Event()

    async def listen() -> None:
        if settings.openai_api_key:
            await hear_with_openai(
                settings.openai_api_key,
                settings.transcribe_model,
                agent.heard,
                # Starting early costs an extra request per command, which Gemini's per-minute quotas cannot spare.
                agent.hearing if settings.provider == "openai" else None,
                mic_on.set,
            )
        else:
            await hear_audio(agent.heard, mic_on.set)

    async def act() -> None:
        await mic_on.wait()  # the agent reports "listening", which must not show before it can hear
        await agent.run()

    async def events() -> None:
        while True:
            event = _native.poll_event()
            if event == "cancel":
                raise _Cancel
            await asyncio.sleep(_POLL_PERIOD_S)

    try:
        try:
            async with asyncio.TaskGroup() as tg:
                tg.create_task(_frame_loop(None, ctx))
                tg.create_task(listen())
                tg.create_task(events())
                tg.create_task(brain.warm())
                tg.create_task(act())
        except* _Cancel:
            logger.info("cancelled by user (Esc Esc)")
    finally:
        await brain.close()


class _Presenter:
    # Where the overlay tools draw: overlay.py knows whether the Windows app or the native overlay shows it.
    text = staticmethod(partial(overlay.text, _native))
    mark = staticmethod(partial(overlay.mark, _native))
    clear_marks = staticmethod(partial(overlay.clear_marks, _native))
    clear = staticmethod(partial(overlay.clear, _native))


def _load_start_apps() -> list[str]:
    try:
        return _native.load_start_apps()
    except RuntimeError:
        logger.exception("failed to load start apps")
        return []


async def run(settings: Settings, *, control: SessionControl | None = None) -> None:
    logger.info("model selected", extra={
        "backend": settings.backend,
        "provider": settings.provider,
        "model": settings.model,
        **({
            "reasoning": settings.reasoning,
            "fast": settings.fast,
            "transcription": settings.transcribe_model if settings.openai_api_key else "native",
        } if settings.backend == "standard" else {}),
    })
    to_thread = asyncio.to_thread if control is None else control.to_thread
    try:
        await to_thread(_native.start)
        app_names = await to_thread(_load_start_apps)
        async with AsyncExitStack() as stack:
            browser = await browser_mod.connect(stack, settings.browser_mcp_url)
            elevated = _native.is_elevated()
            powershell = shutil.which("powershell") is not None and not elevated
            raycast, es_path, everything_app = _native.tool_setup()
            if es_path and shutil.which("es") is None:
                es_dir = str(Path(es_path).parent)
                os.environ["PATH"] = es_dir + os.pathsep + os.environ.get("PATH", "")
            everything = es_path is not None
            checks = {"raycast": raycast, "powershell": powershell, "everything": everything, "browser": browser is not None}
            logger.info("startup checks", extra=checks)
            if not everything and everything_app:
                logger.info("Everything app is installed, but es.exe (CLI) was not found; install with: winget install voidtools.Everything.Cli")
            if elevated:
                logger.warning("PowerShell tool off: DeskSurf is running as administrator")
            elif not powershell:
                logger.warning("PowerShell tool off: powershell.exe not found")
            else:
                asyncio.create_task(asyncio.to_thread(_native.warm_shell))
            raycast_hotkey = settings.raycast_hotkey if raycast else None
            _native.configure_tools(powershell, raycast_hotkey)
            _native.set_presenter(_Presenter())
            ctx = ToolContext(
                native=_native,
                frame=None,
                app_names=app_names,
                browser=browser,
                powershell=powershell,
                raycast_hotkey=raycast_hotkey,
                everything=everything,
                control=control,
            )
            if settings.backend == "standard":
                await _run_standard(settings, ctx)
            else:
                await _run_sessions(settings, ctx)
    finally:
        if control is None:
            _native.close_shell()
            _abort_pending()
            _native.stop()
        else:
            control.revoke()
            try:
                # An executor call can outlive its cancelled awaiter. Drain it
                # before restarting the native stack for another generation.
                await control.drain()
            finally:
                try:
                    try:
                        await asyncio.to_thread(_native.close_shell)
                    finally:
                        _abort_pending()
                finally:
                    await asyncio.to_thread(_native.stop)
