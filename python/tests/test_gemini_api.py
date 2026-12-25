import asyncio
import base64
import json
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from types import SimpleNamespace
from typing import Any, cast

import pytest
from desksurf_sdk.errors import SdkError
from desksurf_sdk.gemini_api import _CONTENTS, Generate, Live, _reply
from google.genai import errors, types
from websockets.exceptions import ConnectionClosedError

QUOTA = {"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "details": [{"retryDelay": "12s"}]}}


def _chunk(part: types.Part | None = None, finish: types.FinishReason | None = None) -> types.GenerateContentResponse:
    content = types.Content(role="model", parts=[part]) if part else None
    return types.GenerateContentResponse(candidates=[types.Candidate(content=content, finish_reason=finish)])


def _generate(chunks: list[Any]) -> tuple[Generate, dict[str, Any]]:
    """An api whose stream hands out these chunks. An exception is raised; None never arrives."""
    seen: dict[str, Any] = {"closed": False}

    async def stream() -> AsyncIterator[types.GenerateContentResponse]:
        try:
            for chunk in chunks:
                if chunk is None:
                    await asyncio.Future()
                if isinstance(chunk, Exception):
                    raise chunk
                yield chunk
        finally:
            seen["closed"] = True

    async def generate_content_stream(**kwargs: Any) -> AsyncIterator[types.GenerateContentResponse]:
        seen.update(kwargs)
        return stream()

    api = Generate("key", "gemini-4-hydrogen", '{"system_instruction": "sys"}')
    models = SimpleNamespace(generate_content_stream=generate_content_stream)
    api._client = cast(Any, SimpleNamespace(aio=SimpleNamespace(models=models)))
    return api, seen


@pytest.mark.parametrize("part", [
    types.Part(function_call=types.FunctionCall(id="c", name="click", args={"x": 1}), thought_signature=b"\x00\xff\x10\xfb\xff"),
    types.Part.from_bytes(data=b"\xff\xd8\xff\xe0jpeg\xfb\xef\xbe", mime_type="image/jpeg"),
    types.Part(text="hm", thought=True),
])
def test_a_part_survives_the_json_round_trip(part: types.Part) -> None:
    content = types.Content(role="model", parts=[part])
    dumped = json.loads(_reply(types.GenerateContentResponse(candidates=[types.Candidate(content=content)])))["parts"]
    [back] = _CONTENTS.validate_json(json.dumps([{"role": "model", "parts": dumped}]))
    assert back == content


def test_standard_base64_is_read_as_bytes() -> None:
    # Rust writes the images of the history itself, with + and / where the SDK writes - and _.
    data = b"\xfb\xef\xbe\xff\xff\xfe" * 3
    part = {"inline_data": {"mime_type": "image/jpeg", "data": base64.b64encode(data).decode()}}
    [content] = _CONTENTS.validate_json(json.dumps([{"role": "user", "parts": [part]}]))
    assert content.parts is not None and content.parts[0].inline_data is not None
    assert content.parts[0].inline_data.data == data


def test_next_returns_parts_and_the_finish_reason() -> None:
    api, seen = _generate([types.GenerateContentResponse(), _chunk(types.Part(text="Hi")), _chunk(finish=types.FinishReason.STOP)])

    async def scenario() -> list[dict[str, Any]]:
        await api.start('[{"role": "user", "parts": [{"text": "hello"}]}]')
        replies = [json.loads(await api.next() or "") for _ in range(3)]
        assert await api.next() is None
        return replies

    assert asyncio.run(scenario()) == [
        {"finish_reason": None, "parts": []},
        {"finish_reason": None, "parts": [{"text": "Hi"}]},
        {"finish_reason": "STOP", "parts": []},
    ]
    assert seen["contents"] == [types.Content(role="user", parts=[types.Part(text="hello")])]
    assert seen["config"].system_instruction == "sys"


def test_a_quota_error_carries_its_details() -> None:
    api, _ = _generate([errors.APIError(429, QUOTA)])

    async def scenario() -> None:
        await api.start("[]")
        await api.next()

    with pytest.raises(SdkError) as caught:
        asyncio.run(scenario())
    error = caught.value
    assert (error.kind, error.status, error.code) == ("api", 429, "RESOURCE_EXHAUSTED")
    assert json.loads(error.details) == QUOTA


def test_stop_ends_a_reply_that_is_still_being_read() -> None:
    api, seen = _generate([_chunk(types.Part(text="Hi")), None])

    async def scenario() -> None:
        await api.start("[]")
        await api.next()
        reading = asyncio.create_task(api.next())
        await asyncio.sleep(0)
        await asyncio.wait_for(api.stop(), 1)
        await asyncio.gather(reading, return_exceptions=True)

    asyncio.run(scenario())
    assert seen["closed"]


def test_declarations_reach_the_sdk_typed() -> None:
    declaration = {
        "name": "click", "description": "Click", "behavior": "NON_BLOCKING",
        "parameters": {"type": "OBJECT", "properties": {"x": {"type": "INTEGER"}}, "required": ["x"]},
    }
    config = {"tools": [{"function_declarations": [declaration]}], "thinking_config": {"thinking_level": "LOW"}}
    api = Generate("key", "gemini-4-hydrogen", json.dumps(config))
    assert api._config == types.GenerateContentConfig(
        tools=[types.Tool(function_declarations=[types.FunctionDeclaration.model_validate(declaration)])],
        thinking_config=types.ThinkingConfig(thinking_level=types.ThinkingLevel.LOW),
    )


class FakeSession:
    """Plays one list of messages per model turn, then waits forever."""

    def __init__(self, *turns: list[Any]) -> None:
        self.turns = list(turns)
        self.sent: list[Any] = []

    async def receive(self) -> AsyncIterator[types.LiveServerMessage]:
        if not self.turns:
            await asyncio.Future()
        for message in self.turns.pop(0):
            if isinstance(message, Exception):
                raise message
            yield message

    async def send_realtime_input(self, **kwargs: Any) -> None:
        self.sent.append(kwargs)

    async def send_tool_response(self, function_responses: types.FunctionResponse) -> None:
        self.sent.append(function_responses)

    async def send_client_content(self, **kwargs: Any) -> None:
        self.sent.append(kwargs)


def _live(session: FakeSession) -> tuple[Live, list[str]]:
    events: list[str] = []

    @asynccontextmanager
    async def connect(model: str, config: types.LiveConnectConfig) -> AsyncIterator[FakeSession]:
        assert model == "gemini-4-live" and config.response_modalities == [types.Modality.AUDIO]
        events.append("open")
        yield session
        events.append("closed")

    async def aclose() -> None:
        events.append("async client closed")

    api = Live("key")
    aio = SimpleNamespace(live=SimpleNamespace(connect=connect), aclose=aclose)
    api._client = cast(Any, SimpleNamespace(aio=aio, close=lambda: events.append("client closed")))
    return api, events


CONFIG = '{"response_modalities": ["AUDIO"]}'


def test_recv_drops_model_audio_and_spans_turns() -> None:
    audio = types.Content(role="model", parts=[types.Part.from_bytes(data=b"pcm", mime_type="audio/pcm")])
    said = types.LiveServerContent(output_transcription=types.Transcription(text="Hello"))
    call = types.LiveServerToolCall(function_calls=[types.FunctionCall(id="a", name="look", args={})])
    api, events = _live(FakeSession(
        [types.LiveServerMessage(server_content=types.LiveServerContent(model_turn=audio)), types.LiveServerMessage(server_content=said)],
        [types.LiveServerMessage(tool_call=call)],
    ))

    async def scenario() -> list[str]:
        await api.connect("gemini-4-live", CONFIG)
        messages = [await api.recv() for _ in range(3)]
        await api.close()
        return messages

    first, second, third = asyncio.run(scenario())
    assert "inline_data" not in first and "model_turn" not in first
    assert json.loads(second)["server_content"]["output_transcription"]["text"] == "Hello"
    assert json.loads(third)["tool_call"]["function_calls"][0]["name"] == "look"
    assert events == ["open", "closed", "async client closed", "client closed"]


def test_what_is_sent_to_a_live_session() -> None:
    session = FakeSession()
    api, _ = _live(session)

    async def scenario() -> None:
        await api.connect("gemini-4-live", CONFIG)
        await api.send_audio(b"pcm")
        await api.send_frame(b"jpeg")
        await api.send_tool_response('{"id": "a", "name": "wait", "response": {"ok": true}, "scheduling": "WHEN_IDLE"}', b"after")
        await api.send_tool_response('{"id": "b", "name": "click", "response": {"ok": true}}', None)
        await api.say("[note]")

    asyncio.run(scenario())
    audio, frame, answered, plain, said = session.sent
    assert audio == {"audio": types.Blob(data=b"pcm", mime_type="audio/pcm;rate=16000")}
    assert frame == {"video": types.Blob(data=b"jpeg", mime_type="image/jpeg")}
    assert answered == types.FunctionResponse(
        id="a", name="wait", response={"ok": True}, scheduling=types.FunctionResponseScheduling.WHEN_IDLE,
        parts=[types.FunctionResponsePart(inline_data=types.FunctionResponseBlob(data=b"after", mime_type="image/jpeg"))],
    )
    assert plain == types.FunctionResponse(id="b", name="click", response={"ok": True})
    assert said == {"turns": types.Content(role="user", parts=[types.Part(text="[note]")]), "turn_complete": True}


@pytest.mark.parametrize(("raised", "kind"), [
    (ConnectionClosedError(None, None), "connection"), (errors.APIError(1008, {"message": "policy"}), "api"),
])
def test_a_live_session_that_ends_says_how(raised: Exception, kind: str) -> None:
    api, _ = _live(FakeSession([raised]))

    async def scenario() -> None:
        await api.connect("gemini-4-live", CONFIG)
        await api.recv()

    with pytest.raises(SdkError) as caught:
        asyncio.run(scenario())
    assert (caught.value.kind, caught.value.origin) == (kind, type(raised).__name__)
