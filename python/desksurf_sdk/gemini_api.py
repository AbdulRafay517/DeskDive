import asyncio
import json
from collections.abc import AsyncGenerator, AsyncIterator, Coroutine, Iterator
from contextlib import AbstractAsyncContextManager, contextmanager, suppress
from typing import Any

from google import genai
from google.genai import errors, types
from google.genai.live import AsyncSession
from pydantic import TypeAdapter
from websockets.exceptions import ConnectionClosed

from desksurf_sdk.errors import SdkError

_CONTENTS: TypeAdapter[list[types.Content]] = TypeAdapter(list[types.Content])


@contextmanager
def _sdk_errors() -> Iterator[None]:
    try:
        yield
    except (ConnectionClosed, OSError) as error:
        raise SdkError("connection", str(error), origin=type(error).__name__) from error
    except errors.APIError as error:
        details = json.dumps(error.details, default=str)
        raise SdkError(
            "api", str(error), code=error.status, status=error.code, details=details, origin=type(error).__name__,
        ) from error


def _reply(chunk: types.GenerateContentResponse) -> str:
    candidate = chunk.candidates[0] if chunk.candidates else None
    reason = candidate.finish_reason.value if candidate and candidate.finish_reason else None
    parts = (candidate.content.parts or []) if candidate and candidate.content else []
    return json.dumps({"finish_reason": reason, "parts": [part.model_dump(mode="json", exclude_none=True) for part in parts]})


async def _next[T](stream: AsyncIterator[T]) -> T | None:
    return await anext(stream, None)


class Generate:
    def __init__(self, api_key: str, model: str, config: str) -> None:
        self._client = genai.Client(api_key=api_key)
        self._model = model
        self._config = types.GenerateContentConfig.model_validate_json(config)
        self._stream: AsyncIterator[types.GenerateContentResponse] | None = None
        self._pending: asyncio.Task[Any] | None = None  # the read in flight, which stop() ends

    async def _read[T](self, work: Coroutine[Any, Any, T]) -> T:
        self._pending = asyncio.create_task(work)
        with _sdk_errors():
            return await self._pending

    async def start(self, contents: str) -> None:
        await self.stop()
        history: Any = _CONTENTS.validate_json(contents)
        self._stream = await self._read(self._client.aio.models.generate_content_stream(
            model=self._model, config=self._config, contents=history,
        ))

    async def next(self) -> str | None:
        if self._stream is None:
            return None
        chunk = await self._read(_next(self._stream))
        return None if chunk is None else _reply(chunk)

    async def stop(self) -> None:
        pending, self._pending = self._pending, None
        if pending is not None and not pending.done():
            pending.cancel()
            with suppress(asyncio.CancelledError, SdkError, errors.APIError, OSError):
                await pending
        stream, self._stream = self._stream, None
        if isinstance(stream, AsyncGenerator):
            await stream.aclose()

    async def close(self) -> None:
        try:
            await self.stop()
            await self._client.aio.aclose()
        finally:
            self._client.close()


class Live:
    def __init__(self, api_key: str) -> None:
        # Live is served only on v1beta/v1alpha; the SDK's default v1 answers every Live connect with HTTP 404.
        self._client = genai.Client(api_key=api_key, http_options=types.HttpOptions(api_version="v1beta"))
        self._opened: AbstractAsyncContextManager[AsyncSession] | None = None
        self._current: AsyncSession | None = None
        self._messages: AsyncIterator[types.LiveServerMessage] | None = None
        self._changing = asyncio.Lock()  # a caller may give up on connect() and close meanwhile

    @property
    def _session(self) -> AsyncSession:
        if self._current is None:
            raise SdkError("connection", "not connected")
        return self._current

    async def connect(self, model: str, config: str) -> None:
        await self.disconnect()
        opened = self._client.aio.live.connect(model=model, config=types.LiveConnectConfig.model_validate_json(config))
        async with self._changing:
            with _sdk_errors():
                self._current = await opened.__aenter__()
            self._opened = opened

    async def send_audio(self, pcm: bytes) -> None:
        with _sdk_errors():
            await self._session.send_realtime_input(audio=types.Blob(data=pcm, mime_type="audio/pcm;rate=16000"))

    async def send_frame(self, jpeg: bytes) -> None:
        with _sdk_errors():
            await self._session.send_realtime_input(video=types.Blob(data=jpeg, mime_type="image/jpeg"))

    async def send_tool_response(self, response: str, jpeg: bytes | None) -> None:
        answer = types.FunctionResponse.model_validate_json(response)
        if jpeg is not None:
            image = types.FunctionResponseBlob(data=jpeg, mime_type="image/jpeg")
            answer.parts = [types.FunctionResponsePart(inline_data=image)]
        with _sdk_errors():
            await self._session.send_tool_response(function_responses=answer)

    async def say(self, text: str) -> None:
        with _sdk_errors():
            await self._session.send_client_content(
                turns=types.Content(role="user", parts=[types.Part(text=text)]), turn_complete=True,
            )

    async def recv(self) -> str:
        while True:  # receive() ends after each model turn
            if self._messages is None:
                self._messages = self._session.receive()
            with _sdk_errors():
                message = await _next(self._messages)
            if message is None:
                self._messages = None
                continue
            if message.server_content is not None:
                message.server_content.model_turn = None  # the model's voice, which is never played
            return message.model_dump_json(exclude_none=True)

    async def disconnect(self) -> None:
        async with self._changing:
            opened, self._opened = self._opened, None
            self._current = self._messages = None
        if opened is not None:
            with _sdk_errors():
                await opened.__aexit__(None, None, None)

    async def close(self) -> None:
        try:
            await self.disconnect()
            await self._client.aio.aclose()
        finally:
            self._client.close()
