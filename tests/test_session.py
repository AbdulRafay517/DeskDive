import asyncio
import time
from types import ModuleType, SimpleNamespace
from typing import cast

import pytest
from deskdive import session as sess
from deskdive.coords import FrameLike
from deskdive.tools import ToolContext
from google.genai import types
from google.genai.live import AsyncSession


class FakeSession:
    def __init__(self) -> None:
        self.notes: list[str] = []
        self.responses: list[str | None] = []
        self.full: list[types.FunctionResponse] = []

    async def send_client_content(self, turns: types.Content, turn_complete: bool) -> None:
        self.notes.extend(p.text or "" for p in turns.parts or [])

    async def send_tool_response(self, function_responses: list[types.FunctionResponse]) -> None:
        self.responses.extend(r.id for r in function_responses)
        self.full.extend(function_responses)


def _ctx(jpeg: bytes | None = None) -> ToolContext:
    frame = None if jpeg is None else SimpleNamespace(jpeg=jpeg)
    return ToolContext(cast(ModuleType, SimpleNamespace()), cast(FrameLike | None, frame), [])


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
    sess._handle_message(msg, sess._Turn(), tools, sess._Resume(), _ctx())
    assert tools.cancelled == {"a", "b"} and aborted == [True]


def _fake_capture(monkeypatch: pytest.MonkeyPatch, jpeg: bytes) -> None:
    monkeypatch.setattr(sess, "_SETTLE_S", 0)
    monkeypatch.setattr(sess, "_native", SimpleNamespace(capture_frame=lambda: SimpleNamespace(jpeg=jpeg)))


def test_worker_skips_cancelled_calls(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_capture(monkeypatch, b"after")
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
    turn, tools = sess._Turn(), sess._Tools()
    sess._handle_content(_reply("Opening"), turn, tools, _ctx())
    sess._handle_content(_reply(" Notepad.", done=True), turn, tools, _ctx())
    sess._handle_content(_reply("Done."), turn, tools, _ctx())
    assert shown == ["Opening", "Opening Notepad.", "Done."]


def test_reply_hidden_while_confirming(monkeypatch: pytest.MonkeyPatch) -> None:
    shown: list[str] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms: shown.append(t)))
    tools = sess._Tools(running=types.FunctionCall(id="1", name="request_confirmation"))
    sess._handle_content(_reply("Waiting for you."), sess._Turn(), tools, _ctx())
    assert shown == []


def _done() -> types.LiveServerContent:
    return types.LiveServerContent(turn_complete=True)


def test_watch_arms_only_after_a_turn_that_acted() -> None:
    turn, tools, ctx = sess._Turn(), sess._Tools(), _ctx(b"before")
    sess._handle_content(_done(), turn, tools, ctx)
    assert turn.watch_until == 0.0
    sess._handle_message(types.LiveServerMessage(tool_call=types.LiveServerToolCall(function_calls=[])), turn, tools, sess._Resume(), ctx)
    sess._handle_content(_done(), turn, tools, ctx)
    assert turn.watch_until > 0.0 and turn.watch_baseline == b"before"


def test_user_speech_stops_watch_and_refills_wakes() -> None:
    turn = sess._Turn(watch_until=1e12, wakes_left=0)
    said = types.LiveServerContent(input_transcription=types.Transcription(text="stop"))
    sess._handle_content(said, turn, sess._Tools(), _ctx())
    assert turn.watch_until == 0.0 and turn.wakes_left == sess._MAX_WAKES


def test_watch_wakes_once_when_screen_settles(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sess, "_WATCH_POLL_S", 0.01)
    monkeypatch.setattr(sess, "screen_changed", lambda a, b: a != b)
    fake, ctx = FakeSession(), _ctx(b"loaded")
    turn = sess._Turn(watch_until=time.monotonic() + 60, watch_baseline=b"loading")

    async def scenario() -> None:
        watcher = asyncio.create_task(sess._watch_loop(cast(AsyncSession, fake), sess._Tools(), ctx, turn))
        await asyncio.sleep(0.2)
        watcher.cancel()

    asyncio.run(scenario())
    assert fake.notes == [sess._WAKE_NOTE] and turn.wakes_left == sess._MAX_WAKES - 1


def test_watch_does_not_wake_a_model_that_is_still_working(monkeypatch: pytest.MonkeyPatch) -> None:
    # Measured: turn_complete comes with every tool call and the next step 3-10 s after the tool result.
    monkeypatch.setattr(sess, "_WATCH_POLL_S", 0.01)
    monkeypatch.setattr(sess, "screen_changed", lambda a, b: a != b)

    def wakes(turn: sess._Turn, tools: sess._Tools) -> list[str]:
        fake = FakeSession()
        turn.watch_until, turn.watch_baseline = time.monotonic() + 60, b"loading"

        async def scenario() -> None:
            watcher = asyncio.create_task(sess._watch_loop(cast(AsyncSession, fake), tools, _ctx(b"loaded"), turn))
            await asyncio.sleep(0.2)
            watcher.cancel()

        asyncio.run(scenario())
        return fake.notes

    assert wakes(sess._Turn(), sess._Tools(replied_at=time.monotonic())) == []
    turn, tools = sess._Turn(), sess._Tools()
    sess._handle_message(types.LiveServerMessage(server_content=_done()), turn, tools, sess._Resume(), _ctx())
    assert wakes(turn, tools) == []
    assert wakes(sess._Turn(), sess._Tools(replied_at=time.monotonic() - sess._QUIET_S)) == [sess._WAKE_NOTE]


def test_tool_result_carries_screen_after_the_action(monkeypatch: pytest.MonkeyPatch) -> None:
    # Measured: frames streamed while a call is pending never reach the model, so the result must carry the screen.
    _fake_capture(monkeypatch, b"after-click")
    native = SimpleNamespace(Blocked=RuntimeError, press_keys=lambda combo: None)
    ctx = ToolContext(cast(ModuleType, native), None, [])
    fake = FakeSession()

    async def scenario() -> None:
        tools = sess._Tools()
        tools.queue.put_nowait(types.FunctionCall(id="a", name="press_keys", args={"combo": "enter"}))
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools, ctx))
        while not fake.full:
            await asyncio.sleep(0.01)
        worker.cancel()

    asyncio.run(scenario())
    [part] = fake.full[0].parts or []
    assert part.inline_data is not None and part.inline_data.data == b"after-click"
    assert ctx.frame is not None and ctx.frame.jpeg == b"after-click"


def test_user_speech_acknowledged_and_ends_wait(monkeypatch: pytest.MonkeyPatch) -> None:
    shown: list[str] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms: shown.append(t)))
    turn, ctx = sess._Turn(), _ctx()
    for chunk in ("Open ", "YouTube."):
        sess._handle_content(types.LiveServerContent(input_transcription=types.Transcription(text=chunk)), turn, sess._Tools(), ctx)
    sess._handle_content(_reply("Opening YouTube."), turn, sess._Tools(), ctx)
    assert shown == ["You: Open", "You: Open YouTube.", "Opening YouTube."]
    assert ctx.user_spoke.is_set()


def _said(text: str) -> types.LiveServerContent:
    return types.LiveServerContent(input_transcription=types.Transcription(text=text))


def test_heard_caption_starts_fresh_after_model_acts(monkeypatch: pytest.MonkeyPatch) -> None:
    shown: list[str] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms: shown.append(t)))
    turn, ctx, tools = sess._Turn(), _ctx(), sess._Tools()
    sess._handle_content(_said("Open YouTube."), turn, tools, ctx)
    sess._handle_message(types.LiveServerMessage(tool_call=types.LiveServerToolCall(function_calls=[])), turn, tools, sess._Resume(), ctx)
    sess._handle_content(_said("Play a trailer."), turn, tools, ctx)
    assert shown[-1] == "You: Play a trailer."


def test_watch_survives_the_models_spoken_reply_after_a_tool(monkeypatch: pytest.MonkeyPatch) -> None:
    # Measured order from gemini-4-live: tool_call, turn_complete, then the spoken reply, then turn_complete again.
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms: None))
    turn, tools, ctx = sess._Turn(), sess._Tools(), _ctx(b"desktop")
    sess._handle_message(types.LiveServerMessage(tool_call=types.LiveServerToolCall(function_calls=[])), turn, tools, sess._Resume(), ctx)
    sess._handle_content(_done(), turn, tools, ctx)
    sess._handle_content(_reply("Sure, opening Spotify."), turn, tools, ctx)
    sess._handle_content(_done(), turn, tools, ctx)
    assert turn.watch_until > time.monotonic()


def test_no_watch_after_a_chat_only_reply(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms: None))
    turn, tools, ctx = sess._Turn(), sess._Tools(), _ctx(b"desktop")
    sess._handle_content(_said("What time is it?"), turn, tools, ctx)
    sess._handle_content(_reply("It is noon."), turn, tools, ctx)
    sess._handle_content(_done(), turn, tools, ctx)
    assert turn.watch_until == 0.0


def test_tool_log_shows_args_but_not_typed_text() -> None:
    assert sess._loggable({"x": 500, "y": 120}) == {"x": 500, "y": 120}
    assert sess._loggable({"text": "hunter2", "ref": 3}) == {"text": "<7 chars>", "ref": 3}


def test_calls_sent_before_a_result_are_answered_not_run(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_capture(monkeypatch, b"after")
    pressed: list[str] = []
    native = SimpleNamespace(Blocked=RuntimeError, press_keys=pressed.append)
    ctx = ToolContext(cast(ModuleType, native), None, [])
    fake = FakeSession()

    async def scenario() -> None:
        tools = sess._Tools(cancelled={"c"})
        for call_id, combo in (("a", "ctrl+a"), ("b", "enter"), ("c", "tab")):
            tools.queue.put_nowait(types.FunctionCall(id=call_id, name="press_keys", args={"combo": combo}))
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools, ctx))
        while not fake.responses:
            await asyncio.sleep(0.01)
        tools.queue.put_nowait(types.FunctionCall(id="d", name="press_keys", args={"combo": "esc"}))
        while len(fake.responses) < 3:
            await asyncio.sleep(0.01)
        worker.cancel()

    asyncio.run(scenario())
    assert pressed == ["ctrl+a", "esc"] and fake.responses == ["a", "b", "d"]
    ran, skipped, later = fake.full
    assert ran.parts and skipped.response == sess._NOT_RUN and not skipped.parts and later.response == {"ok": True}
