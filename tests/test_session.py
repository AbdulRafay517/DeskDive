import asyncio
from types import ModuleType, SimpleNamespace
from typing import cast

import pytest
from deskdive import session as sess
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


def _run_event(event: str, tools: sess._Tools) -> FakeSession:
    fake = FakeSession()
    asyncio.run(sess._on_event(event, cast(AsyncSession, fake), tools))
    return fake


def test_took_over_ignored_while_idle() -> None:
    assert _run_event("user_took_over", sess._Tools()).notes == []


def test_took_over_notifies_while_acting() -> None:
    tools = sess._Tools(running=types.FunctionCall(id="1", name="click"))
    assert _run_event("user_took_over", tools).notes == [sess._TOOK_OVER_NOTE]


def test_took_over_notifies_while_queued() -> None:
    tools = sess._Tools()
    tools.queue.put_nowait(types.FunctionCall(id="1", name="click"))
    assert _run_event("user_took_over", tools).notes == [sess._TOOK_OVER_NOTE]


def test_cancellation_aborts_running_decision(monkeypatch: pytest.MonkeyPatch) -> None:
    aborted: list[bool] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(cancel_decision=lambda: aborted.append(True)))
    tools = sess._Tools(running=types.FunctionCall(id="a", name="request_confirmation"))
    msg = types.LiveServerMessage(tool_call_cancellation=types.LiveServerToolCallCancellation(ids=["a", "b"]))
    sess._handle_message(msg, sess._Caption(), tools, sess._Resume())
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


def _reply(text: str, done: bool = False) -> types.LiveServerContent:
    return types.LiveServerContent(output_transcription=types.Transcription(text=text), turn_complete=done)


def test_reply_shown_as_growing_caption(monkeypatch: pytest.MonkeyPatch) -> None:
    shown: list[str] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms: shown.append(t)))
    caption, tools = sess._Caption(), sess._Tools()
    sess._handle_content(_reply("Opening"), caption, tools)
    sess._handle_content(_reply(" Notepad.", done=True), caption, tools)
    sess._handle_content(_reply("Done."), caption, tools)
    assert shown == ["Opening", "Opening Notepad.", "Done."]


def test_reply_hidden_while_confirming(monkeypatch: pytest.MonkeyPatch) -> None:
    shown: list[str] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms: shown.append(t)))
    tools = sess._Tools(running=types.FunctionCall(id="1", name="request_confirmation"))
    sess._handle_content(_reply("Waiting for you."), sess._Caption(), tools)
    assert shown == []
