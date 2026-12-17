import asyncio
from types import ModuleType, SimpleNamespace
from typing import cast

import pytest
from deskdive import session as sess
from deskdive.audio import Audio
from deskdive.tools import ToolContext
from google.genai import types
from google.genai.live import AsyncSession


class FakeSession:
    def __init__(self) -> None:
        self.notes: list[str] = []
        self.responses: list[str | None] = []

    async def send_client_content(self, turns: types.Content, turn_complete: bool) -> None:
        self.notes.extend(p.text or "" for p in turns.parts or [])

    async def send_tool_response(self, function_responses: types.FunctionResponse) -> None:
        self.responses.append(function_responses.id)


class FakeAudio:
    def __init__(self) -> None:
        self.flushes = 0

    def flush(self) -> None:
        self.flushes += 1


def _run_event(event: str, tools: sess._Tools) -> tuple[FakeSession, FakeAudio]:
    fake, audio = FakeSession(), FakeAudio()
    asyncio.run(sess._on_event(event, cast(AsyncSession, fake), cast(Audio, audio), tools))
    return fake, audio


def test_took_over_ignored_while_idle() -> None:
    fake, audio = _run_event("user_took_over", sess._Tools())
    assert fake.notes == [] and audio.flushes == 0


def test_took_over_notifies_while_acting() -> None:
    tools = sess._Tools(running=types.FunctionCall(id="1", name="click"))
    fake, audio = _run_event("user_took_over", tools)
    assert fake.notes == [sess._TOOK_OVER_NOTE] and audio.flushes == 1


def test_took_over_notifies_while_queued() -> None:
    tools = sess._Tools()
    tools.queue.put_nowait(types.FunctionCall(id="1", name="click"))
    fake, _ = _run_event("user_took_over", tools)
    assert fake.notes == [sess._TOOK_OVER_NOTE]


def test_cancellation_aborts_running_decision(monkeypatch: pytest.MonkeyPatch) -> None:
    aborted: list[bool] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(cancel_decision=lambda: aborted.append(True)))
    tools = sess._Tools(running=types.FunctionCall(id="a", name="request_confirmation"))
    msg = types.LiveServerMessage(tool_call_cancellation=types.LiveServerToolCallCancellation(ids=["a", "b"]))
    sess._handle_message(msg, cast(Audio, FakeAudio()), tools, sess._Resume())
    assert tools.cancelled == {"a", "b"} and aborted == [True]


def test_worker_skips_cancelled_calls() -> None:
    pressed: list[str] = []
    native = SimpleNamespace(Blocked=RuntimeError, press_keys=pressed.append)
    ctx = ToolContext(cast(ModuleType, native), None, [])
    fake = FakeSession()

    async def scenario() -> None:
        tools = sess._Tools(cancelled={"a"})
        tools.queue.put_nowait(types.FunctionCall(id="a", name="press_keys", args={"combo": "ctrl+v"}))
        tools.queue.put_nowait(types.FunctionCall(id="b", name="press_keys", args={"combo": "enter"}))
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools, ctx))
        while not fake.responses:
            await asyncio.sleep(0.01)
        worker.cancel()
        assert not tools.busy

    asyncio.run(scenario())
    assert pressed == ["enter"] and fake.responses == ["b"]
