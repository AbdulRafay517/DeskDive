import asyncio
import logging
import time
from contextlib import AsyncExitStack
from dataclasses import dataclass, field

from google import genai
from google.genai import errors, types
from google.genai.live import AsyncSession
from websockets.exceptions import ConnectionClosed

from deskdive import _native
from deskdive import browser as browser_mod
from deskdive.apps import load_start_apps
from deskdive.audio import MIC_MIME, mic_chunks
from deskdive.prompt import SYSTEM_INSTRUCTION
from deskdive.settings import Settings
from deskdive.tools import TOOL_DECLARATIONS, ToolContext, dispatch

logger = logging.getLogger(__name__)

_FRAME_PERIOD_S = 1.0
_POLL_PERIOD_S = 0.05
_MAX_RECONNECTS = 5
_RECONNECT_WINDOW_S = 60.0
_TOOK_OVER_NOTE = "[user took over the mouse/keyboard — stop and wait]"
_CAPTION_BASE_MS = 4000
_CAPTION_MS_PER_CHAR = 50
_CAPTION_MAX_MS = 15000
_INTERRUPTED_NOTE = "[connection dropped mid-action; unfinished actions were abandoned — check the screen before continuing]"


class _Reconnect(Exception):
    pass


class _Cancel(Exception):
    pass


@dataclass
class _Resume:
    handle: str | None = None


@dataclass
class _Caption:
    text: str = ""


@dataclass
class _Tools:
    queue: asyncio.Queue[types.FunctionCall] = field(default_factory=asyncio.Queue)
    cancelled: set[str] = field(default_factory=set)
    running: types.FunctionCall | None = None

    @property
    def busy(self) -> bool:
        return self.running is not None or not self.queue.empty()


def _abort_pending() -> None:
    _native.cancel_decision()
    _native.overlay_clear()


def _config(handle: str | None, extra_tools: list[dict] | None = None) -> types.LiveConnectConfig:
    declarations = TOOL_DECLARATIONS + (extra_tools or [])
    return types.LiveConnectConfig(
        response_modalities=[types.Modality.AUDIO],
        system_instruction=SYSTEM_INSTRUCTION,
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
def _handle_content(content: types.LiveServerContent, caption: _Caption, tools: _Tools) -> None:
    if content.input_transcription and content.input_transcription.text:
        logger.info("user", extra={"text": content.input_transcription.text})
    chunk = content.output_transcription.text if content.output_transcription else None
    if chunk:
        caption.text += chunk
        logger.info("model", extra={"text": chunk})
        confirming = tools.running is not None and tools.running.name == "request_confirmation"
        if not confirming:  # the confirmation prompt owns the caption until the user decides
            _native.overlay_text(caption.text.strip(), _caption_ms(caption.text))
    if content.interrupted or content.turn_complete:
        caption.text = ""


def _cancel_calls(ids: set[str], tools: _Tools) -> None:
    tools.cancelled |= ids
    if tools.running is not None and tools.running.id in ids:
        _native.cancel_decision()  # the one running action that can still be stopped: a pending confirmation
    logger.info("tool calls cancelled", extra={"ids": sorted(ids)})


def _handle_message(msg: types.LiveServerMessage, caption: _Caption, tools: _Tools, resume: _Resume) -> None:
    update = msg.session_resumption_update
    if update and update.resumable and update.new_handle:
        resume.handle = update.new_handle
        logger.debug("resumption handle updated")
    if msg.go_away is not None:
        logger.info("go_away received", extra={"time_left": msg.go_away.time_left})
        raise _Reconnect
    if msg.tool_call:
        for call in msg.tool_call.function_calls or []:
            tools.queue.put_nowait(call)
    if msg.tool_call_cancellation:
        _cancel_calls(set(msg.tool_call_cancellation.ids or []), tools)
    if msg.server_content:
        _handle_content(msg.server_content, caption, tools)


async def _receive_loop(session: AsyncSession, tools: _Tools, resume: _Resume) -> None:
    caption = _Caption()
    while True:  # receive() ends after each model turn
        async for msg in session.receive():
            _handle_message(msg, caption, tools, resume)


async def _tool_worker(session: AsyncSession, tools: _Tools, ctx: ToolContext) -> None:
    while True:
        call = await tools.queue.get()
        name = call.name or ""
        if call.id in tools.cancelled:
            logger.info("tool call skipped: cancelled", extra={"tool": name})
            continue
        tools.running = call
        result = await dispatch(name, dict(call.args or {}), ctx)
        logger.info("tool call", extra={"tool": name, "error": result.get("error"), "approved": result.get("approved")})
        if call.id not in tools.cancelled:
            await session.send_tool_response(
                function_responses=types.FunctionResponse(id=call.id, name=name, response=result)
            )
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
    extra = ctx.browser.declarations if ctx.browser else None
    async with client.aio.live.connect(model=settings.model, config=_config(resume.handle, extra)) as session:
        logger.info("connected", extra={"model": settings.model, "resumed": resume.handle is not None})
        # The resume handle is never issued mid-function-call, so abandoned call ids are unknown to the
        # resumed session; a FunctionResponse for them would be rejected. Tell the model in a note instead.
        if interrupted:
            await _say(session, _INTERRUPTED_NOTE)
        async with asyncio.TaskGroup() as tg:
            tg.create_task(_mic_loop(session))
            tg.create_task(_frame_loop(session, ctx))
            tg.create_task(_receive_loop(session, tools, resume))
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
            ctx = ToolContext(native=_native, frame=None, apps=apps, browser=browser)
            await _run_sessions(settings, ctx)
    finally:
        # sync on purpose: must run even while the task is being cancelled
        _abort_pending()  # an orphaned await_decision thread would otherwise hold asyncio.run open
        _native.stop()
