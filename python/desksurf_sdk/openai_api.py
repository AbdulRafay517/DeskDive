import asyncio
import base64
import json
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any

from openai import AsyncOpenAI, OpenAIError
from openai.resources.live.live import AsyncLiveConnection
from openai.resources.realtime.realtime import AsyncRealtimeConnection
from openai.resources.responses.responses import AsyncResponsesConnection
from websockets.exceptions import ConnectionClosed

from desksurf_sdk.errors import SdkError


@contextmanager
def _sdk_errors() -> Iterator[None]:
    try:
        yield
    except (ConnectionClosed, OSError) as error:
        raise SdkError("connection", str(error), origin=type(error).__name__) from error
    except OpenAIError as error:
        code, status = getattr(error, "code", None), getattr(error, "status_code", None)
        raise SdkError("api", str(error), code=code, status=status, origin=type(error).__name__) from error


def _opened[T](connection: T | None) -> T:
    if connection is None:
        raise SdkError("connection", "not connected")
    return connection


class Responses:
    def __init__(self, api_key: str) -> None:
        self._client = AsyncOpenAI(api_key=api_key)
        self._connection: AsyncResponsesConnection | AsyncLiveConnection | None = None
        self._changing = asyncio.Lock()  # a caller may give up on connect() and ask for something else meanwhile

    async def _open(self, options: Any) -> AsyncResponsesConnection | AsyncLiveConnection:
        return await self._client.responses.connect(websocket_connection_options=options).enter()

    async def connect(self) -> None:
        # Pings notice a connection that died while the PC slept, instead of waiting on it.
        options: Any = {"ping_interval": 10, "ping_timeout": 20}
        async with self._changing:
            if self._connection is not None:
                return
            with _sdk_errors():
                self._connection = await self._open(options)

    async def send(self, request: str) -> None:
        with _sdk_errors():
            await _opened(self._connection).send(json.loads(request))

    async def recv(self) -> str:
        with _sdk_errors():
            event = await _opened(self._connection).recv()
        return event.model_dump_json(exclude_none=True)

    async def disconnect(self) -> None:
        # Let go of first, so that the next request can connect while this one is still closing.
        async with self._changing:
            connection, self._connection = self._connection, None
        if connection is not None:
            with _sdk_errors():
                await connection.close()

    async def close(self) -> None:
        await self.disconnect()
        await self._client.close()


class GptLive(Responses):
    async def _open(self, options: Any) -> AsyncLiveConnection:
        return await self._client.live.connect(websocket_connection_options=options).enter()


class Transcription:
    def __init__(self, api_key: str) -> None:
        self._client = AsyncOpenAI(api_key=api_key)
        self._connection: AsyncRealtimeConnection | None = None
        self._changing = asyncio.Lock()

    async def connect(self, session: str) -> None:
        await self.disconnect()
        async with self._changing:
            with _sdk_errors():
                self._connection = await self._client.realtime.connect(extra_query={"intent": "transcription"}).enter()
        with _sdk_errors():
            await self._connection.session.update(session=json.loads(session))

    async def append(self, pcm: bytes) -> None:
        with _sdk_errors():
            await _opened(self._connection).input_audio_buffer.append(audio=base64.b64encode(pcm).decode())

    async def commit(self) -> None:
        with _sdk_errors():
            await _opened(self._connection).input_audio_buffer.commit()

    async def clear(self) -> None:
        with _sdk_errors():
            await _opened(self._connection).input_audio_buffer.clear()

    async def recv(self) -> str:
        with _sdk_errors():
            event = await _opened(self._connection).recv()
        return event.model_dump_json(exclude_none=True)

    async def disconnect(self) -> None:
        async with self._changing:
            connection, self._connection = self._connection, None
        if connection is not None:
            with _sdk_errors():
                await connection.close()

    async def close(self) -> None:
        await self.disconnect()
        await self._client.close()
