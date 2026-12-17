import asyncio
import threading
from collections.abc import AsyncIterator

import sounddevice as sd

MIC_RATE = 16000
MIC_MIME = f"audio/pcm;rate={MIC_RATE}"
SPEAKER_RATE = 24000
_MIC_BLOCK = MIC_RATE * 40 // 1000


def should_send_mic(playback_queued: bool, full_duplex: bool) -> bool:
    return full_duplex or not playback_queued


class Audio:
    def __init__(self) -> None:
        self._buf = bytearray()
        self._lock = threading.Lock()
        self._out = sd.RawOutputStream(samplerate=SPEAKER_RATE, channels=1, dtype="int16", callback=self._fill)
        self._out.start()

    def _fill(self, outdata: memoryview, frames: int, time: object, status: sd.CallbackFlags) -> None:
        n = len(outdata)
        with self._lock:
            chunk = bytes(self._buf[:n])
            del self._buf[:n]
        outdata[: len(chunk)] = chunk
        if len(chunk) < n:
            outdata[len(chunk) :] = bytes(n - len(chunk))

    def play(self, pcm: bytes) -> None:
        with self._lock:
            self._buf += pcm

    def flush(self) -> None:
        with self._lock:
            self._buf.clear()

    # ponytail: true once the buffer drains, ignoring device output latency; add a short hangover if echo leaks through
    @property
    def playback_queued(self) -> bool:
        return len(self._buf) > 0

    async def mic_chunks(self) -> AsyncIterator[bytes]:
        loop = asyncio.get_running_loop()
        queue: asyncio.Queue[bytes] = asyncio.Queue()

        def on_audio(indata: memoryview, frames: int, time: object, status: sd.CallbackFlags) -> None:
            loop.call_soon_threadsafe(queue.put_nowait, bytes(indata))

        with sd.RawInputStream(samplerate=MIC_RATE, blocksize=_MIC_BLOCK, channels=1, dtype="int16", callback=on_audio):
            while True:
                yield await queue.get()

    def close(self) -> None:
        self._out.stop()
        self._out.close()
