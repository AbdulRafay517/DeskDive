import asyncio
import logging
import time
from dataclasses import dataclass

from google import genai
from google.genai import errors, types
from google.genai.live import AsyncSession
from websockets.exceptions import ConnectionClosed

from deskdive import _native
from deskdive.apps import load_start_apps
from deskdive.audio import MIC_MIME, Audio, should_send_mic
from deskdive.prompt import SYSTEM_INSTRUCTION
from deskdive.settings import Settings
from deskdive.tools import TOOL_DECLARATIONS, ToolContext, dispatch

logger = logging.getLogger(__name__)

_FRAME_PERIOD_S = 1.0
_POLL_PERIOD_S = 0.05
_MAX_RECONNECTS = 5
_RECONNECT_WINDOW_S = 60.0
_TOOK_OVER_NOTE = "[user took over the mouse/keyboard — stop and wait]"


class _Reconnect(Exception):
    pass


class _Cancel(Exception):
    pass


@dataclass
class _Resume:
    handle: str | None = None


def _config(handle: str | None) -> types.LiveConnectConfig:
    return types.LiveConnectConfig(
        response_modalities=[types.Modality.AUDIO],
        system_instruction=SYSTEM_INSTRUCTION,
        tools=[types.Tool(function_declarations=[types.FunctionDeclaration.model_validate(d) for d in TOOL_DECLARATIONS])],
        context_window_compression=types.ContextWindowCompressionConfig(sliding_window=types.SlidingWindow()),
        session_resumption=types.SessionResumptionConfig(handle=handle),
        input_audio_transcription=types.AudioTranscriptionConfig(),
        output_audio_transcription=types.AudioTranscriptionConfig(),
    )


async def _mic_loop(session: AsyncSession, audio: Audio, full_duplex: bool) -> None:
    async for chunk in audio.mic_chunks():
        if should_send_mic(audio.playback_queued, full_duplex):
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


def _handle_content(content: types.LiveServerContent, audio: Audio) -> None:
    if content.interrupted:
        audio.flush()
    if content.input_transcription and content.input_transcription.text:
        logger.info("user", extra={"text": content.input_transcription.text})
    if content.output_transcription and content.output_transcription.text:
        logger.info("model", extra={"text": content.output_transcription.text})
    parts = content.model_turn.parts if content.model_turn else None
    for part in parts or []:
        if part.inline_data and part.inline_data.data:
            audio.play(part.inline_data.data)


def _handle_message(
    msg: types.LiveServerMessage, audio: Audio, calls: asyncio.Queue[types.FunctionCall], resume: _Resume
) -> None:
    update = msg.session_resumption_update
    if update and update.resumable and update.new_handle:
        resume.handle = update.new_handle
        logger.debug("resumption handle updated")
    if msg.go_away is not None:
        logger.info("go_away received", extra={"time_left": msg.go_away.time_left})
        raise _Reconnect
    if msg.tool_call:
        for call in msg.tool_call.function_calls or []:
            calls.put_nowait(call)
    if msg.server_content:
        _handle_content(msg.server_content, audio)


async def _receive_loop(
    session: AsyncSession, audio: Audio, calls: asyncio.Queue[types.FunctionCall], resume: _Resume
) -> None:
    while True:  # receive() ends after each model turn
        async for msg in session.receive():
            _handle_message(msg, audio, calls, resume)


async def _tool_worker(session: AsyncSession, calls: asyncio.Queue[types.FunctionCall], ctx: ToolContext) -> None:
    while True:
        call = await calls.get()
        name = call.name or ""
        result = await dispatch(name, dict(call.args or {}), ctx)
        logger.info("tool call", extra={"tool": name, "error": result.get("error")})
        await session.send_tool_response(
            function_responses=types.FunctionResponse(id=call.id, name=name, response=result)
        )


async def _event_loop(session: AsyncSession, audio: Audio) -> None:
    while True:
        event = _native.poll_event()
        if event == "cancel":
            logger.info("cancelled by user (Esc Esc)")
            raise _Cancel
        if event == "user_took_over":
            logger.info("user took over")
            audio.flush()
            await session.send_client_content(
                turns=types.Content(role="user", parts=[types.Part(text=_TOOK_OVER_NOTE)]), turn_complete=True
            )
        await asyncio.sleep(_POLL_PERIOD_S)


async def _session(client: genai.Client, settings: Settings, ctx: ToolContext, audio: Audio, resume: _Resume) -> None:
    async with client.aio.live.connect(model=settings.model, config=_config(resume.handle)) as session:
        logger.info("connected", extra={"model": settings.model, "resumed": resume.handle is not None})
        calls: asyncio.Queue[types.FunctionCall] = asyncio.Queue()
        async with asyncio.TaskGroup() as tg:
            tg.create_task(_mic_loop(session, audio, settings.full_duplex))
            tg.create_task(_frame_loop(session, ctx))
            tg.create_task(_receive_loop(session, audio, calls, resume))
            tg.create_task(_tool_worker(session, calls, ctx))
            tg.create_task(_event_loop(session, audio))


async def run(settings: Settings) -> None:
    await asyncio.to_thread(_native.start)
    audio: Audio | None = None
    try:
        apps = await asyncio.to_thread(load_start_apps)
        ctx = ToolContext(native=_native, frame=None, apps=apps)
        audio = Audio()
        client = genai.Client(api_key=settings.api_key)
        resume = _Resume()
        attempts: list[float] = []
        while True:
            cancelled = False
            try:
                await _session(client, settings, ctx, audio, resume)
            except* _Cancel:
                cancelled = True
            except* (_Reconnect, errors.APIError, ConnectionClosed, OSError) as group:
                logger.warning("session ended, reconnecting", extra={"reason": repr(group.exceptions[0])})
            if cancelled:
                return
            now = time.monotonic()
            attempts = [t for t in attempts if now - t < _RECONNECT_WINDOW_S]
            if len(attempts) >= _MAX_RECONNECTS:
                logger.error("giving up: too many reconnects", extra={"attempts": len(attempts)})
                raise SystemExit(1)
            attempts.append(now)
            await asyncio.sleep(len(attempts) - 1)
    finally:
        if audio is not None:
            audio.close()
        _native.stop()  # sync on purpose: must run even while the task is being cancelled
