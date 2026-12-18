import asyncio
from collections.abc import AsyncIterator

import sounddevice as sd

MIC_RATE = 16000
MIC_MIME = f"audio/pcm;rate={MIC_RATE}"
_MIC_BLOCK = MIC_RATE * 40 // 1000


async def mic_chunks() -> AsyncIterator[bytes]:
    loop = asyncio.get_running_loop()
    queue: asyncio.Queue[bytes] = asyncio.Queue()

    def on_audio(indata: memoryview, frames: int, time: object, status: sd.CallbackFlags) -> None:
        loop.call_soon_threadsafe(queue.put_nowait, bytes(indata))

    with sd.RawInputStream(samplerate=MIC_RATE, blocksize=_MIC_BLOCK, channels=1, dtype="int16", callback=on_audio):
        while True:
            yield await queue.get()
