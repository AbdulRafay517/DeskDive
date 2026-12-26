import asyncio
import json
from types import SimpleNamespace
from typing import Any, cast

import httpx2 as httpx
import pytest
from desksurf_sdk.errors import SdkError
from desksurf_sdk.openai_api import GptLive, Responses, Transcription
from openai import RateLimitError
from openai.types.responses import ResponseTextDeltaEvent
from websockets.exceptions import ConnectionClosedError


class FakeConnection:
    """Hands out events, or raises them. An event of None never arrives."""

    def __init__(self, *events: Any) -> None:
        self.events = list(events)
        self.sent: list[Any] = []
        self.closed = False
        self.session = SimpleNamespace(update=self._record("session"))
        self.input_audio_buffer = SimpleNamespace(
            append=self._record("append"), commit=self._record("commit"), clear=self._record("clear"),
        )

    def _record(self, name: str):
        async def call(**kwargs: Any) -> None:
            self.sent.append((name, *kwargs.values()))

        return call

    async def recv(self) -> Any:
        event = self.events.pop(0)
        if event is None:
            await asyncio.Future()
        if isinstance(event, Exception):
            raise event
        return event

    async def send(self, event: Any) -> None:
        self.sent.append(event)

    async def close(self) -> None:
        self.closed = True


def _with[T: Responses | Transcription](api: T, *connections: FakeConnection) -> T:
    """Lets the api open these connections, one after another."""
    waiting = list(connections)

    async def enter() -> FakeConnection:
        await asyncio.sleep(0)
        return waiting.pop(0)

    resource = SimpleNamespace(connect=lambda **_: SimpleNamespace(enter=enter))
    api._client = cast(Any, SimpleNamespace(responses=resource, realtime=resource, live=resource))
    return api


def _recv_error(event: Exception) -> SdkError:
    async def scenario() -> None:
        api = _with(Responses("key"), FakeConnection(event))
        await api.connect()
        await api.recv()

    with pytest.raises(SdkError) as caught:
        asyncio.run(scenario())
    return caught.value


def test_recv_returns_one_event_as_json() -> None:
    event = ResponseTextDeltaEvent.construct(type="response.output_text.delta", delta="Hi", item_id=None)

    async def scenario() -> str:
        api = _with(Responses("key"), FakeConnection(event))
        await api.connect()
        return await api.recv()

    assert json.loads(asyncio.run(scenario())) == {"type": "response.output_text.delta", "delta": "Hi"}


def test_send_passes_the_request_on_as_it_is() -> None:
    connection = FakeConnection()

    async def scenario() -> None:
        api = _with(Responses("key"), connection)
        await api.connect()
        await api.send('{"type": "response.create", "input": []}')

    asyncio.run(scenario())
    assert connection.sent == [{"type": "response.create", "input": []}]


def test_gpt_live_has_its_own_endpoint() -> None:
    connection = FakeConnection()

    async def scenario() -> None:
        api = _with(GptLive("key"), connection)
        del api._client.responses
        await api.connect()
        await api.send('{"type": "session.start"}')

    asyncio.run(scenario())
    assert connection.sent == [{"type": "session.start"}]


def test_a_dropped_connection_is_a_connection_error() -> None:
    error = _recv_error(ConnectionClosedError(None, None))
    assert (error.kind, error.origin) == ("connection", "ConnectionClosedError")
    assert _recv_error(ConnectionResetError("reset")).kind == "connection"


def test_an_api_error_keeps_its_code_and_status() -> None:
    response = httpx.Response(429, request=httpx.Request("GET", "https://example.invalid"))
    error = _recv_error(RateLimitError("slow down", response=response, body={"code": "slow_down"}))
    assert (error.kind, error.code, error.status, error.message) == ("api", "slow_down", 429, "slow down")


def test_using_an_unopened_connection_is_a_connection_error() -> None:
    with pytest.raises(SdkError) as caught:
        asyncio.run(Responses("key").recv())
    assert caught.value.kind == "connection"


def test_connecting_twice_opens_one_connection_and_disconnecting_allows_a_new_one() -> None:
    first, second = FakeConnection(), FakeConnection()

    async def scenario() -> None:
        api = _with(Responses("key"), first, second)
        await asyncio.gather(api.connect(), api.connect())
        await api.disconnect()
        assert first.closed and not second.closed
        await api.connect()
        await api.send("{}")

    asyncio.run(scenario())
    assert second.sent == [{}]


def test_disconnecting_closes_a_connection_that_was_still_being_opened() -> None:
    connection = FakeConnection()

    async def scenario() -> None:
        api = _with(Responses("key"), connection)
        connecting = asyncio.create_task(api.connect())
        await asyncio.sleep(0)
        await api.disconnect()
        await connecting

    asyncio.run(scenario())
    assert connection.closed


def test_transcription_sends_its_session_then_base64_audio() -> None:
    connection = FakeConnection()

    async def scenario() -> None:
        api = _with(Transcription("key"), connection)
        await api.connect('{"type": "transcription"}')
        await api.append(b"\x01\x02")
        await api.commit()
        await api.clear()

    asyncio.run(scenario())
    assert connection.sent == [("session", {"type": "transcription"}), ("append", "AQI="), ("commit",), ("clear",)]
