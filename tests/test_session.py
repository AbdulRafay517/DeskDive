import asyncio
import time
from collections.abc import Callable
from types import ModuleType, SimpleNamespace
from typing import Any, cast

import mcp
import pytest
from desksurf import session as sess
from desksurf.browser import Browser
from desksurf.coords import FrameLike
from desksurf.settings import Settings
from desksurf.tools import ToolContext
from google.genai import types
from google.genai.live import AsyncSession


class FakeSession:
    def __init__(self) -> None:
        self.notes: list[str] = []
        self.responses: list[str | None] = []
        self.full: list[types.FunctionResponse] = []

    async def send_client_content(self, turns: types.Content, turn_complete: bool) -> None:
        self.notes.extend(p.text or "" for p in turns.parts or [])

    async def send_tool_response(self, function_responses: types.FunctionResponse) -> None:
        self.responses.append(function_responses.id)
        self.full.append(function_responses)


def _ctx(jpeg: bytes | None = None) -> ToolContext:
    frame = None if jpeg is None else SimpleNamespace(jpeg=jpeg)
    return ToolContext(cast(ModuleType, SimpleNamespace()), cast(FrameLike | None, frame), [])


@pytest.mark.parametrize(("model", "backend", "expected"), [
    ("gemini-4-hydrogen", "", "standard"),
    ("models/gemini-4-hydrogen", "", "standard"),
    ("gemini-4-live", "standard", "standard"),
    ("gemini-4-live", "", "live"),
])
def test_backend_selection(monkeypatch: pytest.MonkeyPatch, model: str, backend: str, expected: str) -> None:
    monkeypatch.setenv("GEMINI_API_KEY", "test")
    monkeypatch.delenv("OPENAI_API_KEY", raising=False)
    monkeypatch.setenv("DESKSURF_MODEL", model)
    monkeypatch.setenv("DESKSURF_BACKEND", backend)
    assert Settings.from_env().backend == expected


def test_hydrogen_rejects_explicit_live_backend(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("GEMINI_API_KEY", "test")
    monkeypatch.setenv("DESKSURF_MODEL", "gemini-4-hydrogen")
    monkeypatch.setenv("DESKSURF_BACKEND", "live")
    with pytest.raises(SystemExit, match="requires DESKSURF_BACKEND=standard"):
        Settings.from_env()


def _running(call: types.FunctionCall) -> sess._Tools:
    return sess._Tools(acting=sess._Lane(running=call))


def test_took_over_does_not_stop_the_agent(monkeypatch: pytest.MonkeyPatch) -> None:
    events = iter(["user_took_over", None, "cancel"])
    monkeypatch.setattr(sess, "_native", SimpleNamespace(poll_event=lambda: next(events)))
    monkeypatch.setattr(sess, "_POLL_PERIOD_S", 0)
    with pytest.raises(sess._Cancel):
        asyncio.run(sess._event_loop())
    assert next(events, "drained") == "drained"


def test_cancellation_aborts_running_decision(monkeypatch: pytest.MonkeyPatch) -> None:
    aborted: list[bool] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(cancel_decision=lambda: aborted.append(True)))
    tools = _running(types.FunctionCall(id="a", name="request_confirmation"))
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
        tools.acting.queue.put_nowait(types.FunctionCall(id="a", name="press_keys", args={"combo": "ctrl+v"}))
        tools.acting.queue.put_nowait(types.FunctionCall(id="b", name="press_keys", args={"combo": "enter"}))
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools.acting, tools, ctx))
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
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms, **kw: shown.append(t)))
    turn, tools = sess._Turn(), sess._Tools()
    sess._handle_content(_reply("Opening"), turn, tools, _ctx())
    sess._handle_content(_reply(" Notepad.", done=True), turn, tools, _ctx())
    sess._handle_content(_reply("Done."), turn, tools, _ctx())
    assert shown == ["Opening", "Opening Notepad.", "Done."]


def test_reply_hidden_while_confirming(monkeypatch: pytest.MonkeyPatch) -> None:
    shown: list[str] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms, **kw: shown.append(t)))
    tools = _running(types.FunctionCall(id="1", name="request_confirmation"))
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
    # Measured: frames streamed while a call is pending reach the model, but the newest can predate the action, so the
    # result carries the screen as it is after the action.
    _fake_capture(monkeypatch, b"after-click")
    native = SimpleNamespace(Blocked=RuntimeError, press_keys=lambda combo: None)
    ctx = ToolContext(cast(ModuleType, native), None, [])
    fake = FakeSession()

    async def scenario() -> None:
        tools = sess._Tools()
        tools.acting.queue.put_nowait(types.FunctionCall(id="a", name="press_keys", args={"combo": "enter"}))
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools.acting, tools, ctx))
        while not fake.full:
            await asyncio.sleep(0.01)
        worker.cancel()

    asyncio.run(scenario())
    [part] = fake.full[0].parts or []
    assert part.inline_data is not None and part.inline_data.data == b"after-click"
    assert ctx.frame is not None and ctx.frame.jpeg == b"after-click"


def test_user_speech_acknowledged_and_leaves_a_running_wait_alone(monkeypatch: pytest.MonkeyPatch) -> None:
    shown: list[str] = []
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms, **kw: shown.append(t)))
    turn, ctx = sess._Turn(), _ctx()
    for chunk in ("Open ", "YouTube."):
        sess._handle_content(types.LiveServerContent(input_transcription=types.Transcription(text=chunk)), turn, sess._Tools(), ctx)
    sess._handle_content(_reply("Opening YouTube."), turn, sess._Tools(), ctx)
    assert shown == ["Opening YouTube."]  # the user knows what they said; only the reply is shown
    assert not ctx.superseded.is_set()


def _said(text: str) -> types.LiveServerContent:
    return types.LiveServerContent(input_transcription=types.Transcription(text=text))


def test_watch_survives_the_models_spoken_reply_after_a_tool(monkeypatch: pytest.MonkeyPatch) -> None:
    # Measured order from gemini-4-live: tool_call, turn_complete, then the spoken reply, then turn_complete again.
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms, **kw: None))
    turn, tools, ctx = sess._Turn(), sess._Tools(), _ctx(b"desktop")
    sess._handle_message(types.LiveServerMessage(tool_call=types.LiveServerToolCall(function_calls=[])), turn, tools, sess._Resume(), ctx)
    sess._handle_content(_done(), turn, tools, ctx)
    sess._handle_content(_reply("Sure, opening Spotify."), turn, tools, ctx)
    sess._handle_content(_done(), turn, tools, ctx)
    assert turn.watch_until > time.monotonic()


def test_no_watch_after_a_chat_only_reply(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sess, "_native", SimpleNamespace(overlay_text=lambda t, ms, **kw: None))
    turn, tools, ctx = sess._Turn(), sess._Tools(), _ctx(b"desktop")
    sess._handle_content(_said("What time is it?"), turn, tools, ctx)
    sess._handle_content(_reply("It is noon."), turn, tools, ctx)
    sess._handle_content(_done(), turn, tools, ctx)
    assert turn.watch_until == 0.0


def test_tool_log_shows_args_but_not_typed_text() -> None:
    assert sess._loggable({"x": 500, "y": 120}) == {"x": 500, "y": 120}
    assert sess._loggable({"text": "hunter2", "ref": 3}) == {"text": "<7 chars>", "ref": 3}


def _behaviors(ctx: ToolContext) -> dict[str | None, types.Behavior | None]:
    [tool] = sess._config(None, ctx).tools or []
    assert isinstance(tool, types.Tool)
    return {d.name: d.behavior for d in tool.function_declarations or []}


def test_slow_tools_are_declared_non_blocking() -> None:
    ctx = _ctx()
    ctx.raycast_hotkey = "win+alt+space"
    ctx.browser = Browser(cast(mcp.Client, None), [{"name": "read_page", "description": "", "parameters_json_schema": {}}])
    behaviors = _behaviors(ctx)
    slow = {name for name, behavior in behaviors.items() if behavior == types.Behavior.NON_BLOCKING}
    assert slow == {"wait", "run_powershell", "launch_app", "read_page"}
    assert {behaviors[name] for name in ("click", "press_keys", "type_text", "scroll", "raycast", "request_confirmation")} == {
        types.Behavior.BLOCKING
    }


def _call(name: str, call_id: str, /, **args: object) -> types.LiveServerMessage:
    return types.LiveServerMessage(tool_call=types.LiveServerToolCall(function_calls=[types.FunctionCall(id=call_id, name=name, args=args)]))


async def _until(done: Callable[[], bool]) -> None:
    async with asyncio.timeout(5):
        while not done():
            await asyncio.sleep(0.01)


def _waiting_worker(monkeypatch: pytest.MonkeyPatch) -> tuple[FakeSession, ToolContext, sess._Tools, sess._Turn]:
    _fake_capture(monkeypatch, b"after")
    monkeypatch.setattr(sess._native, "overlay_text", lambda t, ms, **kw: None, raising=False)
    monkeypatch.setattr(sess._native, "cancel_decision", lambda: None, raising=False)
    ctx = ToolContext(cast(ModuleType, SimpleNamespace(Blocked=RuntimeError)), cast(FrameLike, SimpleNamespace(jpeg=b"before")), [])
    return FakeSession(), ctx, sess._Tools(), sess._Turn()


def test_user_turn_during_a_pending_wait_leaves_it_running(monkeypatch: pytest.MonkeyPatch) -> None:
    # Measured on gemini-4-live: the server does not cancel a non-blocking call when the user speaks.
    fake, ctx, tools, turn = _waiting_worker(monkeypatch)

    async def scenario() -> None:
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools.acting, tools, ctx))
        sess._handle_message(_call("wait", "w"), turn, tools, sess._Resume(), ctx)
        await _until(lambda: tools.acting.running is not None)
        sess._handle_content(_said("How long will this take?"), turn, tools, ctx)
        sess._handle_content(_reply("A few seconds.", done=True), turn, tools, ctx)
        await asyncio.sleep(0.4)  # longer than one poll of the wait
        assert tools.acting.running is not None and fake.responses == []
        assert turn.watch_until > 0.0  # the task is still in progress, so the screen watch stays armed
        worker.cancel()

    asyncio.run(scenario())


def test_next_action_ends_a_pending_wait_without_a_second_turn(monkeypatch: pytest.MonkeyPatch) -> None:
    fake, ctx, tools, turn = _waiting_worker(monkeypatch)
    cast(SimpleNamespace, ctx.native).press_keys = lambda combo: None

    async def scenario() -> None:
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools.acting, tools, ctx))
        sess._handle_message(_call("wait", "w"), turn, tools, sess._Resume(), ctx)
        await _until(lambda: tools.acting.running is not None)
        sess._handle_content(_said("Never mind, press escape."), turn, tools, ctx)
        sess._handle_message(_call("press_keys", "k", combo="esc"), turn, tools, sess._Resume(), ctx)
        await _until(lambda: len(fake.full) == 2)
        worker.cancel()

    asyncio.run(scenario())
    replaced, pressed = fake.full
    assert (replaced.id, replaced.scheduling) == ("w", types.FunctionResponseScheduling.SILENT)
    assert "interrupted" in (replaced.response or {})
    assert (pressed.id, pressed.scheduling) == ("k", None)


def test_look_is_answered_while_a_slow_call_is_still_running(monkeypatch: pytest.MonkeyPatch) -> None:
    # Measured on gemini-4-live: asked about the screen mid-command, the model calls look to answer.
    fake, ctx, tools, turn = _waiting_worker(monkeypatch)

    async def scenario() -> None:
        workers = [asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), lane, tools, ctx)) for lane in tools.lanes]
        sess._handle_message(_call("wait", "w"), turn, tools, sess._Resume(), ctx)
        await _until(lambda: tools.acting.running is not None)
        sess._handle_content(_said("What is on the screen?"), turn, tools, ctx)
        sess._handle_message(_call("look", "l"), turn, tools, sess._Resume(), ctx)
        await _until(lambda: bool(fake.responses))
        assert fake.responses == ["l"] and tools.acting.running is not None  # the wait goes on
        for worker in workers:
            worker.cancel()

    asyncio.run(scenario())


def test_cancelling_a_pending_wait_ends_it_unanswered(monkeypatch: pytest.MonkeyPatch) -> None:
    fake, ctx, tools, turn = _waiting_worker(monkeypatch)

    async def scenario() -> None:
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools.acting, tools, ctx))
        sess._handle_message(_call("wait", "w"), turn, tools, sess._Resume(), ctx)
        await _until(lambda: tools.acting.running is not None)
        cancel = types.LiveServerMessage(tool_call_cancellation=types.LiveServerToolCallCancellation(ids=["w"]))
        sess._handle_message(cancel, turn, tools, sess._Resume(), ctx)
        await _until(lambda: not tools.busy)
        worker.cancel()

    asyncio.run(scenario())
    assert fake.responses == []


def test_cancelling_a_named_click_during_lookup_prevents_input(monkeypatch: pytest.MonkeyPatch) -> None:
    fake, ctx, tools, turn = _waiting_worker(monkeypatch)
    frame = SimpleNamespace(jpeg=b"before", screen_left=0, screen_top=0, screen_width=1280, screen_height=800)
    ctx.frame = cast(FrameLike, frame)
    native = cast(SimpleNamespace, ctx.native)
    clicks: list[tuple] = []
    native.click = lambda *args: clicks.append(args)

    async def scenario() -> None:
        loop = asyncio.get_running_loop()

        def find_elements(name: str, limit: int) -> list[tuple[str, str, int, int]]:
            loop.call_soon_threadsafe(sess._cancel_calls, {"named"}, tools, ctx)
            return [("Target", "Button", 100, 200)]

        native.find_elements = find_elements
        sess._handle_message(_call("click_named", "named", name="Target"), turn, tools, sess._Resume(), ctx)
        worker = asyncio.create_task(sess._tool_worker(cast(AsyncSession, fake), tools.acting, tools, ctx))
        await _until(lambda: not tools.busy)
        worker.cancel()

    asyncio.run(scenario())
    assert clicks == [] and fake.responses == []


def test_background_result_waits_for_the_model_to_finish_speaking() -> None:
    ctx = _ctx()
    assert sess._scheduling("run_powershell", {"exit_code": 0}, ctx) == types.FunctionResponseScheduling.WHEN_IDLE
    assert sess._scheduling("wait", {"screen_changed": True}, ctx) == types.FunctionResponseScheduling.WHEN_IDLE
    assert sess._scheduling("click", {"ok": True}, ctx) is None


@pytest.mark.parametrize("new_input", [None, "user", "action", "cancel"])
def test_stalled_background_result_continues_only_the_current_request(
    monkeypatch: pytest.MonkeyPatch, new_input: str | None
) -> None:
    fake, ctx, tools, turn = _waiting_worker(monkeypatch)
    session = cast(AsyncSession, fake)
    resume = sess._Resume()
    monkeypatch.setattr(sess, "_WATCH_POLL_S", 0.01)
    monkeypatch.setattr(sess, "_QUIET_S", 0.03)

    async def dispatch(name: str, args: dict[str, object], ctx: ToolContext) -> dict[str, object]:
        return {"exit_code": 0}

    monkeypatch.setattr(sess, "dispatch", dispatch)

    async def scenario() -> None:
        worker = asyncio.create_task(sess._tool_worker(session, tools.acting, tools, ctx))
        sess._handle_message(
            _call("run_powershell", "close", command="close", next_step="Reopen the app."), turn, tools, resume, ctx
        )
        await _until(lambda: bool(fake.full))
        assert fake.full[0].response == {"exit_code": 0, "next_step": "Reopen the app."}
        assert fake.full[0].scheduling == types.FunctionResponseScheduling.WHEN_IDLE
        sess._handle_content(_reply("Closing the app.", done=True), turn, tools, ctx)
        if new_input == "user":
            sess._handle_content(_said("Never mind."), turn, tools, ctx)
        elif new_input == "action":
            sess._handle_message(_call("launch_app", "open", name="App"), turn, tools, resume, ctx)
            await _until(lambda: len(fake.full) == 2)
        elif new_input == "cancel":
            sess._cancel_calls({"close"}, tools, ctx)

        watcher = asyncio.create_task(sess._watch_loop(session, tools, ctx, turn))
        await asyncio.sleep(0.15)
        assert fake.notes == ([] if new_input else [sess._CONTINUE_NOTE])
        worker.cancel()
        watcher.cancel()

    monkeypatch.setattr(sess, "screen_changed", lambda a, b: False)
    asyncio.run(scenario())


def test_watch_is_disarmed_when_capture_geometry_changes(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sess, "_WATCH_POLL_S", 0.01)
    monkeypatch.setattr(sess, "screen_changed", lambda a, b: a != b)
    fake, ctx = FakeSession(), _ctx(b"before")
    turn = sess._Turn(used_tools=True)
    sess._handle_content(_done(), turn, sess._Tools(), ctx)
    ctx.geometry_revision += 1
    ctx.frame = SimpleNamespace(jpeg=b"after")

    async def scenario() -> None:
        watcher = asyncio.create_task(sess._watch_loop(cast(AsyncSession, fake), sess._Tools(), ctx, turn))
        await asyncio.sleep(0.1)
        watcher.cancel()

    asyncio.run(scenario())
    assert turn.watch_until == 0.0
    assert turn.watch_baseline is None
    assert fake.notes == []


def test_standard_session_says_listening_only_once_the_microphone_is_on(monkeypatch: pytest.MonkeyPatch) -> None:
    reports: list[str] = []
    seen_before_mic: list[str] = []

    class Brain:
        async def warm(self) -> None:
            pass

        async def close(self) -> None:
            pass

    async def hear(api_key, model, sink, on_words, on_ready) -> None:
        await asyncio.sleep(0.05)  # the transcription connection is still being set up
        seen_before_mic.extend(reports)
        on_ready()
        await asyncio.sleep(0.05)
        raise sess._Cancel

    async def forever(*_: object) -> None:
        await asyncio.Future()

    monkeypatch.setattr(sess, "make_brain", lambda *_: Brain())
    monkeypatch.setattr(sess, "hear_with_openai", hear)
    monkeypatch.setattr(sess, "_frame_loop", forever)
    monkeypatch.setattr(sess, "_native", SimpleNamespace(poll_event=lambda: None))
    ctx = SimpleNamespace(
        report=reports.append, apps=[], powershell=False, raycast_hotkey=None, everything=False, browser=None,
    )
    settings = SimpleNamespace(openai_api_key="k", transcribe_model="t", provider="openai")
    asyncio.run(sess._run_standard(cast(Any, settings), cast(Any, ctx)))
    assert seen_before_mic == [] and reports == ["listening"]
