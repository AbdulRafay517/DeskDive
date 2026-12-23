import asyncio
import io
import wave
from collections.abc import AsyncGenerator, AsyncIterator, Callable
from contextlib import aclosing, nullcontext

import sounddevice as sd

MIC_RATE = 16000
MIC_MIME = f"audio/pcm;rate={MIC_RATE}"
_MIC_BLOCK = MIC_RATE * 40 // 1000
VAD_FRAME_BYTES = MIC_RATE * 20 // 1000 * 2  # 20 ms of 16-bit mono
_START_FRAMES = 2  # voiced frames in a row that start speech
END_SILENCE_FRAMES = 14  # 280 ms: snappy clause commit so the agent starts acting while you pause between clauses
_MAX_SPEECH_BYTES = MIC_RATE * 2 * 60


async def mic_chunks(on_open: Callable[[], None] | None = None) -> AsyncGenerator[bytes, None]:
    loop = asyncio.get_running_loop()
    queue: asyncio.Queue[bytes] = asyncio.Queue()

    def on_audio(indata: memoryview, frames: int, time: object, status: sd.CallbackFlags) -> None:
        loop.call_soon_threadsafe(queue.put_nowait, bytes(indata))

    with sd.RawInputStream(samplerate=MIC_RATE, blocksize=_MIC_BLOCK, channels=1, dtype="int16", callback=on_audio):
        if on_open is not None:
            on_open()
        while True:
            yield await queue.get()


async def speech_events(
    chunks: AsyncIterator[bytes] | None = None, on_open: Callable[[], None] | None = None,
) -> AsyncGenerator[tuple[str, bytes], None]:
    """("start", audio) when speech begins, ("audio", frame) while it goes on, ("end", b"") at a pause.

    on_open is called once the microphone is on.
    """
    import webrtcvad

    vad = webrtcvad.Vad(2)
    previous = b""
    speaking = False
    length = voiced = silence = 0
    stream = aclosing(mic_chunks(on_open)) if chunks is None else nullcontext(chunks)
    async with stream as source:
        async for chunk in source:
            for offset in range(0, len(chunk) - VAD_FRAME_BYTES + 1, VAD_FRAME_BYTES):
                frame = chunk[offset : offset + VAD_FRAME_BYTES]
                speech = vad.is_speech(frame, MIC_RATE)
                if not speaking:
                    voiced = voiced + 1 if speech else 0
                    if voiced == _START_FRAMES:
                        speaking = True
                        length = len(previous) + len(frame)
                        silence = 0
                        yield "start", previous + frame
                    previous = frame
                    continue
                length += len(frame)
                yield "audio", frame
                silence = 0 if speech else silence + 1
                if silence >= END_SILENCE_FRAMES or length >= _MAX_SPEECH_BYTES:
                    speaking = False
                    previous = b""
                    voiced = 0
                    yield "end", b""


def wav(pcm: bytes) -> bytes:
    output = io.BytesIO()
    with wave.open(output, "wb") as audio:
        audio.setparams((1, 2, MIC_RATE, 0, "NONE", "not compressed"))
        audio.writeframes(pcm)
    return output.getvalue()


async def utterances(on_speech: Callable[[], None], on_open: Callable[[], None] | None = None) -> AsyncGenerator[bytes, None]:
    recording = bytearray()
    async with aclosing(speech_events(on_open=on_open)) as events:
        async for kind, pcm in events:
            if kind == "start":
                on_speech()
            recording.extend(pcm)
            if kind == "end":
                yield wav(bytes(recording))
                recording.clear()
