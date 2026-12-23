"""Turns the microphone into Heard items for the standard backend while everything else keeps running.

With an OpenAI key, speech streams to a live transcription session as it is spoken and each clause is committed at
the pause that ends it, so its transcript is ready moments after the user stops. Without one, each clause is handed
over as audio for a model that can hear (Gemini).
"""

import asyncio
import base64
import logging
from collections.abc import Callable
from contextlib import aclosing

import numpy as np
from openai import AsyncOpenAI, OpenAIError
from websockets.exceptions import ConnectionClosed

from desksurf.audio import speech_events, utterances
from desksurf.brains import Heard

logger = logging.getLogger(__name__)

_REALTIME_RATE = 24000
_MIN_COMMIT_BYTES = _REALTIME_RATE * 2 // 10  # the server rejects a commit of under 100 ms
_RECONNECT_S = 1.0
_TRANSCRIBE_PROMPT = (
    "Windows desktop voice commands. Common apps and sites: "
    "Spotify, Brave, Chrome, Edge, YouTube, Discord, VS Code, PowerShell, Raycast, Terminal, Explorer, Notepad, Slack, GitHub."
)
_T = np.arange(-7, 8, dtype=np.float32)
_RESAMPLE_KERNEL = (np.sinc(_T / 3.0) * np.hanning(len(_T))).astype(np.float32)
_RESAMPLE_KERNEL *= 3.0 / float(np.sum(_RESAMPLE_KERNEL))

Sink = Callable[[Heard], None]
OnWords = Callable[[str], None]  # the words so far, while the user is still speaking
OnReady = Callable[[], None]  # the microphone is on and what it hears is being listened to


def to_realtime_rate(pcm: bytes) -> bytes:
    samples = np.frombuffer(pcm, dtype=np.int16).astype(np.float32)
    if samples.size == 0:
        return b""
    count = samples.size * 3 // 2  # 16 kHz -> 24 kHz
    up = np.zeros(samples.size * 3, dtype=np.float32)
    up[::3] = samples
    filtered = np.convolve(up, _RESAMPLE_KERNEL, mode="same")[::2][:count]
    return np.clip(np.rint(filtered), -32768, 32767).astype(np.int16).tobytes()


def transcription_session(model: str, *, language: str | None = "en", prompt: str = _TRANSCRIBE_PROMPT) -> dict:
    transcription: dict[str, str] = {"model": model}
    if language:
        transcription["language"] = language
    if prompt:
        transcription["prompt"] = prompt
    return {
        "type": "transcription",
        "audio": {
            "input": {
                "format": {"type": "audio/pcm", "rate": _REALTIME_RATE},
                "transcription": transcription,
                "turn_detection": None,  # live transcription models have no VAD; we commit at each pause
            },
        },
    }


def settled_words(text: str) -> str:
    """What was heard so far without the last word, which may still grow ("Not" -> "Notepad")."""
    text = text.strip()
    return text if text.endswith((".", "?", "!")) else text.rpartition(" ")[0]


async def hear_with_openai(
    api_key: str, model: str, sink: Sink, on_words: OnWords | None = None, on_ready: OnReady | None = None,
) -> None:
    async with AsyncOpenAI(api_key=api_key) as client:
        while True:
            try:
                async with client.realtime.connect(extra_query={"intent": "transcription"}) as conn:
                    await conn.session.update(session=transcription_session(model))  # type: ignore[arg-type]
                    logger.info("live transcription on", extra={"model": model})
                    async with asyncio.TaskGroup() as tg:
                        tg.create_task(_send_speech(conn, on_ready))
                        tg.create_task(_receive_transcripts(conn, sink, on_words))
            except* (OpenAIError, OSError, ConnectionClosed) as group:
                logger.warning("live transcription dropped, reconnecting", extra={"error_type": type(group.exceptions[0]).__name__})
            await asyncio.sleep(_RECONNECT_S)


async def _send_speech(conn, on_ready: OnReady | None = None) -> None:
    sent = 0
    async with aclosing(speech_events(on_open=on_ready)) as events:
        async for kind, pcm in events:
            if kind != "audio":
                logger.info("speech started" if kind == "start" else "speech ended")
            audio = to_realtime_rate(pcm)
            if audio:
                await conn.input_audio_buffer.append(audio=base64.b64encode(audio).decode())
                sent += len(audio)
            if kind == "end":
                if sent >= _MIN_COMMIT_BYTES:
                    await conn.input_audio_buffer.commit()
                else:
                    await conn.input_audio_buffer.clear()
                sent = 0


async def _receive_transcripts(conn, sink: Sink, on_words: OnWords | None = None) -> None:
    so_far: dict[str, str] = {}
    async for event in conn:
        if event.type == "conversation.item.input_audio_transcription.delta":
            so_far[event.item_id] = so_far.get(event.item_id, "") + event.delta
            if on_words is not None:
                on_words(settled_words(so_far[event.item_id]))
        elif event.type == "conversation.item.input_audio_transcription.completed":
            so_far.pop(event.item_id, None)
            text = event.transcript.strip()
            if text:
                logger.info("heard", extra={"text": text, "words": len(text.split())})
                sink(Heard(text=text))
            elif on_words is not None:
                on_words("")
        elif event.type == "error":
            logger.warning("live transcription error", extra={"error": event.error.message})


async def hear_audio(sink: Sink, on_ready: OnReady | None = None) -> None:
    async with aclosing(utterances(lambda: None, on_ready)) as recordings:
        async for audio in recordings:
            sink(Heard(audio=audio))
