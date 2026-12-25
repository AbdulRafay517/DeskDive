import asyncio
import itertools
import json
from collections.abc import Iterator
from dataclasses import dataclass
from types import ModuleType, SimpleNamespace
from typing import Any, cast

import pytest
from desksurf import _native
from desksurf import agent as agent_mod
from desksurf import brains as brains_mod
from desksurf.agent import Agent
from desksurf.brains import (
    CHAIN_SCREENSHOTS,
    KEEP_SCREENSHOTS,
    Call,
    GeminiBrain,
    Heard,
    OpenAIBrain,
    Outcome,
    openai_tool,
    retry_delay,
)
from desksurf.ear import (
    _receive_transcripts,
    settled_words,
    to_realtime_rate,
    transcription_session,
)
from desksurf.settings import DEFAULT_OPENAI_MODEL, Settings
from desksurf.tools import FrameLike, ToolContext
from desksurf_sdk.errors import SdkError
from desksurf_sdk.openai_api import Transcription
from fakes import fake_frame


@dataclass(frozen=True)
class Reply:
    text: str
    calls: list[Call]


def _ctx(jpeg: bytes | None = None) -> ToolContext:
    frame = None if jpeg is None else fake_frame(jpeg)
    return ToolContext(cast(ModuleType, SimpleNamespace(handles_tool=_native.handles_tool, run_tool=lambda name, args, seen: {"ok": True})), frame, [])


def _fake_native(monkeypatch: pytest.MonkeyPatch, jpeg: bytes = b"after") -> dict[str, Any]:
    # cells: how far every captured frame differs from any other; changed: what await_screen reports.
    calls: dict[str, Any] = {
        "cancel": 0, "clear": 0, "overlay": 0, "captions": [], "overlay_calls": [], "awaited": [], "cells": 0, "changed": True,
        "cancelled_tools": [],
    }
    seqs = itertools.count(1)

    def overlay_text(text: str, ms: int, **kwargs: Any) -> None:
        calls["overlay"] += 1
        calls["captions"].append(text)
        calls["overlay_calls"].append((text, ms, kwargs))

    def capture_frame() -> FrameLike:
        return fake_frame(jpeg, seq=next(seqs), cells=calls["cells"])

    def await_screen(
        after_ms: float, baseline: FrameLike, still_ms: int, timeout_ms: int, patience_ms: int,
    ) -> tuple[FrameLike, bool]:
        calls["awaited"].append((after_ms, baseline.seq, still_ms, timeout_ms, patience_ms))
        after = fake_frame(jpeg, seq=next(seqs), cells=40 if calls["changed"] else calls["cells"])
        return after, calls["changed"]

    native = SimpleNamespace(
        capture_frame=capture_frame,
        await_screen=await_screen,
        now_ms=lambda: 0.0,
        cancel_tool=lambda named_click=False: calls["cancelled_tools"].append(named_click),
        cancel_decision=lambda: calls.__setitem__("cancel", calls["cancel"] + 1),
        overlay_clear=lambda: calls.__setitem__("clear", calls["clear"] + 1),
        overlay_text=overlay_text,
    )
    monkeypatch.setattr(agent_mod, "_native", native)
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0)
    return calls


class FakeBrain:
    def __init__(self, handler) -> None:
        self.handler = handler
        self.events: list[tuple[str, Any]] = []

    async def warm(self) -> None:
        pass

    def hear(self, heard: list[Heard], notes: list[str], jpeg: bytes | None) -> None:
        self.events.append(("hear", ([h.text for h in heard], notes, jpeg)))

    def results(self, outcomes: list[Outcome]) -> None:
        self.events.append(("results", [(o.call.name, o.result, o.jpeg) for o in outcomes]))

    async def think(self, on_text, on_call) -> None:
        reply = await self.handler(self.events, on_text)
        for call in reply.calls:
            on_call(call)

    async def close(self) -> None:
        pass


def test_openai_settings_auto_select(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("GEMINI_API_KEY", raising=False)
    monkeypatch.setenv("OPENAI_API_KEY", "sk-test")
    monkeypatch.delenv("DESKSURF_MODEL", raising=False)
    monkeypatch.delenv("DESKSURF_BACKEND", raising=False)
    s = Settings.from_env()
    assert s.model == DEFAULT_OPENAI_MODEL
    assert s.backend == "standard"
    assert s.provider == "openai"
    assert s.api_key == "sk-test"


def test_openai_model_rejects_live_backend(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("OPENAI_API_KEY", "sk-test")
    monkeypatch.setenv("DESKSURF_MODEL", "gpt-6.1-terra")
    monkeypatch.setenv("DESKSURF_BACKEND", "live")
    with pytest.raises(SystemExit, match="requires DESKSURF_BACKEND=standard"):
        Settings.from_env()


def test_openai_tool_lowercases_gemini_schema() -> None:
    tool = openai_tool({
        "name": "click",
        "description": "Click",
        "parameters": {"type": "OBJECT", "properties": {"x": {"type": "INTEGER"}}, "required": ["x"]},
    })
    assert tool["type"] == "function"
    assert tool["parameters"] == {"type": "object", "properties": {"x": {"type": "integer"}}, "required": ["x"]}


def test_openai_brain_prunes_old_screenshots() -> None:
    brain = OpenAIBrain(cast(Any, None), "gpt-6.1-terra", "sys", [], "low")
    for i in range(KEEP_SCREENSHOTS + 2):
        brain.hear([Heard(text=f"turn {i}")], [], f"img-{i}".encode())
    brain._prune()
    images = [
        part for item in brain.items
        for part in item.get("content", [])
        if part.get("type") == "input_image"
    ]
    assert len(images) == KEEP_SCREENSHOTS
    assert [img["detail"] for img in images] == ["low", "low", "high"]


def test_retry_delay_respects_per_minute_and_rejects_per_day() -> None:
    per_min = {
        "error": {"code": 429, "details": [
            {"@type": "type.googleapis.com/google.rpc.QuotaFailure",
             "violations": [{"quotaId": "GenerateRequestsPerMinutePerProjectPerModel-FreeTier"}]},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "12s"},
        ]},
    }
    assert retry_delay(429, per_min) == 13.0

    per_day = {
        "error": {"code": 429, "details": [
            {"@type": "type.googleapis.com/google.rpc.QuotaFailure",
             "violations": [{"quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "12s"},
        ]},
    }
    assert retry_delay(429, per_day) is None
    assert retry_delay(503, per_min) is None


def test_agent_continues_working_while_user_adds_speech(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch, b"after")
    ctx = _ctx(b"before")
    dispatched: list[str] = []
    step = 0

    async def scenario() -> None:
        in_tool = asyncio.Event()
        release_tool = asyncio.Event()
        done = asyncio.Event()

        async def fake_dispatch(name: str, args: dict[str, Any], context: ToolContext) -> dict[str, Any]:
            dispatched.append(name)
            in_tool.set()
            await release_tool.wait()
            return {"ok": True}

        monkeypatch.setattr(agent_mod, "dispatch", fake_dispatch)

        async def handle(events, on_text):
            nonlocal step
            step += 1
            if step == 1:
                return Reply("Opening", [Call("c1", "launch_app", {"name": "Notepad"})])
            done.set()
            return Reply("Done", [])

        brain = FakeBrain(handle)
        agent = Agent(brain, ctx)
        worker = asyncio.create_task(agent.run())
        agent.heard(Heard(text="open notepad"))
        await in_tool.wait()
        # User speaks an addition while the tool is running; it must NOT cancel or lose the tool result.
        agent.heard(Heard(text="and type hello"))
        release_tool.set()
        await asyncio.wait_for(done.wait(), timeout=2.0)
        worker.cancel()
        with pytest.raises(asyncio.CancelledError):
            await worker

        assert dispatched == ["launch_app"]
        assert brain.events == [
            ("hear", (["open notepad"], [], b"after")),
            ("results", [("launch_app", {"ok": True}, b"after")]),
            ("hear", (["[said while you were working] and type hello"], [], None)),
        ]

    asyncio.run(scenario())


def test_agent_correction_cancels_inflight_think(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)
    ctx = _ctx(b"frame")
    seen_texts: list[list[str | None]] = []

    async def scenario() -> None:
        started = asyncio.Event()
        done = asyncio.Event()

        async def handle(events, on_text):
            _, (texts, _, _) = events[-1]
            seen_texts.append(texts)
            if texts == ["open chrome"]:
                started.set()
                await asyncio.Future()
            done.set()
            return Reply("Opening Brave", [])

        brain = FakeBrain(handle)
        agent = Agent(brain, ctx)
        worker = asyncio.create_task(agent.run())
        agent.heard(Heard(text="open chrome"))
        await started.wait()
        agent.heard(Heard(text="no, open brave"))
        await asyncio.wait_for(done.wait(), timeout=2.0)
        worker.cancel()
        with pytest.raises(asyncio.CancelledError):
            await worker

    asyncio.run(scenario())
    assert seen_texts == [["open chrome"], ["no, open brave"]]


def test_agent_stop_halts_without_another_think(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch, b"after")
    ctx = _ctx(b"before")
    thinks = 0

    async def scenario() -> None:
        in_tool = asyncio.Event()
        release_tool = asyncio.Event()

        async def fake_dispatch(name: str, args: dict[str, Any], context: ToolContext) -> dict[str, Any]:
            in_tool.set()
            await release_tool.wait()
            return {"ok": True}

        monkeypatch.setattr(agent_mod, "dispatch", fake_dispatch)

        async def handle(events, on_text):
            nonlocal thinks
            thinks += 1
            return Reply("Working", [Call("c1", "click", {"x": 10, "y": 10})])

        brain = FakeBrain(handle)
        agent = Agent(brain, ctx)
        worker = asyncio.create_task(agent.run())
        agent.heard(Heard(text="click there"))
        await in_tool.wait()
        agent.heard(Heard(text="stop"))
        release_tool.set()
        await asyncio.sleep(0.05)
        worker.cancel()
        with pytest.raises(asyncio.CancelledError):
            await worker

        assert thinks == 1
        # Tool result was still recorded so provider history stays valid.
        assert [kind for kind, _ in brain.events] == ["hear", "results", "hear"]
        assert not agent.busy

    asyncio.run(scenario())


def test_agent_pause_when_idle_reaches_model(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)
    ctx = _ctx(b"frame")
    seen: list[list[str | None]] = []

    async def scenario() -> None:
        done = asyncio.Event()

        async def handle(events, on_text):
            _, (texts, _, _) = events[-1]
            seen.append(texts)
            done.set()
            return Reply("Paused", [])

        agent = Agent(FakeBrain(handle), ctx)
        worker = asyncio.create_task(agent.run())
        agent.heard(Heard(text="Pause."))
        await asyncio.wait_for(done.wait(), timeout=2.0)
        worker.cancel()
        with pytest.raises(asyncio.CancelledError):
            await worker

    asyncio.run(scenario())
    assert seen == [["Pause."]]


def test_agent_executes_tool_batch_with_single_screenshot_and_stops_on_error(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch, b"after-batch")
    ctx = _ctx(b"before")
    dispatched: list[str] = []

    async def scenario() -> None:
        step = 0
        done = asyncio.Event()

        async def fake_dispatch(name: str, args: dict[str, Any], context: ToolContext) -> dict[str, Any]:
            dispatched.append(name)
            if name == "type_text":
                return {"error": "blocked"}
            return {"ok": True}

        monkeypatch.setattr(agent_mod, "dispatch", fake_dispatch)

        async def handle(events, on_text):
            nonlocal step
            step += 1
            if step == 1:
                return Reply("", [
                    Call("c1", "click", {"x": 10, "y": 10}),
                    Call("c2", "type_text", {"text": "hi"}),
                    Call("c3", "press_keys", {"combo": "enter"}),
                ])
            done.set()
            return Reply("Done", [])

        brain = FakeBrain(handle)
        agent = Agent(brain, ctx)
        worker = asyncio.create_task(agent.run())
        agent.heard(Heard(text="search hi"))
        await asyncio.wait_for(done.wait(), timeout=2.0)
        worker.cancel()
        with pytest.raises(asyncio.CancelledError):
            await worker

        assert dispatched == ["click", "type_text"]
        _, outcomes = brain.events[1]
        assert outcomes == [
            ("click", {"ok": True}, None),
            ("type_text", {"error": "blocked"}, b"after-batch"),
            ("press_keys", {"error": "skipped", "reason": "earlier tool type_text failed"}, None),
        ]

    asyncio.run(scenario())


def test_agent_emits_live_status_captions_during_steps_and_waits(monkeypatch: pytest.MonkeyPatch) -> None:
    native_calls = _fake_native(monkeypatch, b"after")
    ctx = _ctx(b"before")

    events = []
    ctx.native.overlay_status = lambda phase, detail: events.append((phase, detail))

    async def scenario() -> None:
        step = 0
        done = asyncio.Event()

        async def handle(events, on_text):
            nonlocal step
            step += 1
            if step == 1:
                return Reply("", [
                    Call("c1", "run_powershell", {"command": "echo hi"}),
                    Call("c2", "wait", {}),
                ])
            on_text("All set.")
            done.set()
            return Reply("All set.", [])

        agent = Agent(FakeBrain(handle), ctx)
        worker = asyncio.create_task(agent.run())
        agent.heard(Heard(text="do the thing"))
        await asyncio.wait_for(done.wait(), timeout=2.0)
        worker.cancel()
        with pytest.raises(asyncio.CancelledError):
            await worker

    asyncio.run(scenario())
    assert native_calls["captions"] == ["All set."]
    assert [detail for _, detail in events if detail] == ["Running command", "Waiting for screen"]
    assert ("thinking", None) in events


def test_ear_resample_and_session_config() -> None:
    pcm_16k = b"\x00\x00" * 320  # 20 ms at 16 kHz
    pcm_24k = to_realtime_rate(pcm_16k)
    assert len(pcm_24k) == 480 * 2  # 20 ms at 24 kHz
    cfg = transcription_session("gpt-live-transcribe")
    assert cfg["type"] == "transcription"
    assert cfg["audio"]["input"]["turn_detection"] is None
    assert cfg["audio"]["input"]["transcription"]["model"] == "gpt-live-transcribe"
    assert cfg["audio"]["input"]["transcription"]["language"] == "en"
    assert "Spotify" in cfg["audio"]["input"]["transcription"]["prompt"]


def test_agent_keeps_status_off_click_target(monkeypatch: pytest.MonkeyPatch) -> None:
    native_calls = _fake_native(monkeypatch)
    ctx = ToolContext(cast(ModuleType, SimpleNamespace()), fake_frame(b"before", screen=(2560, 1440)), [])

    async def fake_dispatch(name: str, args: dict[str, Any], _ctx: ToolContext) -> dict[str, Any]:
        return {"ok": True}

    monkeypatch.setattr(agent_mod, "dispatch", fake_dispatch)

    async def scenario() -> None:
        step = 0
        done = asyncio.Event()

        async def handle(_events: list[tuple[str, Any]], on_text) -> Reply:
            nonlocal step
            step += 1
            if step == 1:
                return Reply("", [Call("c1", "click", {"x": 500, "y": 250})])
            on_text("Clicked.")
            done.set()
            return Reply("Clicked.", [])

        agent = Agent(FakeBrain(handle), ctx)
        worker = asyncio.create_task(agent.run())
        agent.heard(Heard(text="click it"))
        await asyncio.wait_for(done.wait(), timeout=2.0)
        worker.cancel()
        with pytest.raises(asyncio.CancelledError):
            await worker

    asyncio.run(scenario())
    click_calls = [c for c in native_calls["overlay_calls"] if c[2].get("kind") == "status"]
    assert not click_calls
    reply_calls = [c for c in native_calls["overlay_calls"] if c[0] == "Clicked."]
    assert len(reply_calls) == 1
    assert reply_calls[0][2] == {"kind": "reply"}


class StreamingBrain(FakeBrain):
    """Hands each call over while the reply is still being written; handler(step, on_call) writes it."""

    async def think(self, on_text, on_call) -> None:
        await self.handler(sum(kind == "results" for kind, _ in self.events), on_call)


def _run_agent(brain: FakeBrain, ctx: ToolContext, script) -> None:
    async def scenario() -> None:
        agent = Agent(brain, ctx)
        worker = asyncio.create_task(agent.run())
        try:
            await asyncio.wait_for(script(agent), timeout=2.0)
        finally:
            worker.cancel()
            await asyncio.gather(worker, return_exceptions=True)

    asyncio.run(scenario())


def _fake_dispatch(monkeypatch: pytest.MonkeyPatch, on_call=None) -> list[str]:
    dispatched: list[str] = []

    async def dispatch(name: str, args: dict[str, Any], _ctx: ToolContext) -> dict[str, Any]:
        dispatched.append(name)
        if on_call is not None:
            on_call(name)
        return {"ok": True}

    monkeypatch.setattr(agent_mod, "dispatch", dispatch)
    return dispatched


def test_agent_acts_while_the_reply_is_still_arriving(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)
    acted, done = asyncio.Event(), asyncio.Event()
    dispatched = _fake_dispatch(monkeypatch, lambda name: acted.set())

    async def handle(step, on_call) -> None:
        if step == 0:
            on_call(Call("c1", "click", {"x": 1, "y": 1}))
            await acted.wait()  # deadlocks unless the click runs before the reply ends
            on_call(Call("c2", "press_keys", {"combo": "enter"}))
        else:
            done.set()

    async def script(agent: Agent) -> None:
        agent.heard(Heard(text="go"))
        await done.wait()

    _run_agent(StreamingBrain(handle), _ctx(b"before"), script)
    assert dispatched == ["click", "press_keys"]


def test_stop_mid_reply_skips_later_calls_and_keeps_the_ones_that_ran(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)
    acted = asyncio.Event()
    dispatched = _fake_dispatch(monkeypatch, lambda name: acted.set())

    async def handle(step, on_call) -> None:
        on_call(Call("c1", "click", {"x": 1, "y": 1}))
        await asyncio.Future()

    brain = StreamingBrain(handle)

    async def script(agent: Agent) -> None:
        agent.heard(Heard(text="go"))
        await acted.wait()
        agent.heard(Heard(text="stop"))
        while agent.busy:
            await asyncio.sleep(0.01)

    _run_agent(brain, _ctx(b"before"), script)
    assert dispatched == ["click"]
    assert brain.events[1] == ("results", [("click", {"ok": True}, b"after")])


def test_stop_during_the_screenshot_before_an_action_prevents_it(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0.35)
    dispatched = _fake_dispatch(monkeypatch)

    async def handle(step, on_call) -> None:
        on_call(Call("c1", "click", {"x": 1, "y": 1}))

    async def script(agent: Agent) -> None:
        capture = agent_mod._native.capture_frame

        def capture_and_stop() -> FrameLike:
            if agent.busy:  # the screenshot just before the click, not the one sent with the request
                agent.heard(Heard(text="stop"))
            return capture()

        monkeypatch.setattr(agent_mod._native, "capture_frame", capture_and_stop)
        agent.heard(Heard(text="go"))
        await asyncio.sleep(0.05)
        assert not agent.busy

    _run_agent(StreamingBrain(handle), _ctx(b"before"), script)
    assert dispatched == []


def test_task_goes_on_when_the_request_fails_after_a_call(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)
    done = asyncio.Event()
    dispatched = _fake_dispatch(monkeypatch)

    async def handle(step, on_call) -> None:
        if step == 0:
            on_call(Call("c1", "click", {"x": 1, "y": 1}))
            raise RuntimeError("dropped")
        done.set()

    async def script(agent: Agent) -> None:
        agent.heard(Heard(text="go"))
        await done.wait()

    _run_agent(StreamingBrain(handle), _ctx(b"before"), script)
    assert dispatched == ["click"]


def _run_steps(monkeypatch: pytest.MonkeyPatch, steps: list[list[Call]], ctx: ToolContext) -> tuple[FakeBrain, list[str]]:
    """Runs one request in which the model makes the calls of each step in turn, with the real settle times."""
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0.7)
    dispatched = _fake_dispatch(monkeypatch)
    done = asyncio.Event()

    async def handle(step, on_call) -> None:
        if step == len(steps):
            done.set()
            return
        for call in steps[step]:
            on_call(call)

    async def script(agent: Agent) -> None:
        agent.heard(Heard(text="go"))
        await done.wait()

    brain = StreamingBrain(handle)
    _run_agent(brain, ctx, script)
    return brain, dispatched


def _results(brain: FakeBrain) -> list[list[tuple[str, dict[str, Any], bytes | None]]]:
    return [value for kind, value in brain.events if kind == "results"]


CLICK = Call("c1", "click", {"x": 1, "y": 1})
ENTER = Call("c2", "press_keys", {"combo": "enter"})


def _act(agent: Agent, *calls: Call) -> list[Outcome]:
    async def scenario() -> list[Outcome]:
        queue: asyncio.Queue[Call | None] = asyncio.Queue()
        for call in (*calls, None):
            queue.put_nowait(call)
        return await agent._act(queue)

    return asyncio.run(scenario())


def test_unchanged_screen_is_reported_to_the_model(monkeypatch: pytest.MonkeyPatch) -> None:
    native = _fake_native(monkeypatch)
    native["changed"] = False
    brain, _ = _run_steps(monkeypatch, [[CLICK]], _ctx())
    assert _results(brain) == [[("click", {"ok": True, "screen": "unchanged"}, b"after")]]
    [(_, baseline, still_ms, timeout_ms, patience_ms)] = native["awaited"]
    assert baseline == 2  # the frame captured just before the click, after the one sent with the request
    assert still_ms == 200 and 600 <= timeout_ms <= 700 and patience_ms == 800


def test_changed_screen_result_is_not_labelled(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)
    brain, _ = _run_steps(monkeypatch, [[CLICK]], _ctx())
    assert _results(brain) == [[("click", {"ok": True}, b"after")]]


@pytest.mark.parametrize("name", ["run_powershell", "look", "wait", "show_text", "annotate", "request_confirmation"])
def test_calls_that_show_nothing_on_the_desktop_are_never_labelled(monkeypatch: pytest.MonkeyPatch, name: str) -> None:
    # DeskSurf's own notes and marks are left out of its captures, so an unchanged screen says nothing about them.
    _fake_native(monkeypatch)["changed"] = False
    brain, _ = _run_steps(monkeypatch, [[Call("c1", name, {})]], _ctx())
    assert _results(brain) == [[(name, {"ok": True}, b"after")]]


def test_shell_result_does_not_wait_for_the_screen(monkeypatch: pytest.MonkeyPatch) -> None:
    native = _fake_native(monkeypatch)
    _run_steps(monkeypatch, [[Call("c1", "run_powershell", {"command": "x"})]], _ctx())
    assert native["awaited"] == []


def test_a_failed_action_is_not_labelled_unchanged_or_waited_for_longer(monkeypatch: pytest.MonkeyPatch) -> None:
    native = _fake_native(monkeypatch)
    native["changed"] = False
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0.7)

    async def dispatch(*_: Any) -> dict[str, Any]:
        return {"error": "blocked"}

    monkeypatch.setattr(agent_mod, "dispatch", dispatch)
    assert _act(Agent(FakeBrain(None), _ctx()), CLICK)[0].result == {"error": "blocked"}
    assert [patience for *_, patience in native["awaited"]] == [0]


def test_a_skipped_call_does_not_move_the_baseline_of_the_action_before_it(monkeypatch: pytest.MonkeyPatch) -> None:
    native = _fake_native(monkeypatch)
    agent = Agent(FakeBrain(None), _ctx())
    capture = agent_mod._native.capture_frame

    def correct_before_the_second_action() -> FrameLike:
        frame = capture()
        if frame.seq == 3:  # 1 is the screen before the click, 2 the one it led to
            agent.heard(Heard(text="no, the other one"))
        return frame

    monkeypatch.setattr(agent_mod._native, "capture_frame", correct_before_the_second_action)
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0.7)
    dispatched = _fake_dispatch(monkeypatch)

    _act(agent, CLICK, ENTER)
    assert dispatched == ["click"]
    assert [baseline for _, baseline, *_ in native["awaited"]] == [1, 1]


def test_a_new_request_is_sent_with_a_fresh_capture(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch, b"fresh")
    ctx = _ctx(b"up to a second old")
    brain, _ = _run_steps(monkeypatch, [], ctx)
    assert brain.events[0] == ("hear", (["go"], [], b"fresh"))
    assert ctx.frame is not None and ctx.frame.jpeg == b"fresh"


def test_a_request_falls_back_to_the_last_frame_when_capture_fails(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)

    def fail() -> FrameLike:
        raise RuntimeError("no frame received from capture session")

    monkeypatch.setattr(agent_mod._native, "capture_frame", fail)
    brain, _ = _run_steps(monkeypatch, [], _ctx(b"last"))
    assert brain.events[0] == ("hear", (["go"], [], b"last"))


def test_grouped_actions_each_wait_for_the_screen(monkeypatch: pytest.MonkeyPatch) -> None:
    native = _fake_native(monkeypatch)
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0.7)
    dispatched = _fake_dispatch(monkeypatch)
    _act(Agent(FakeBrain(None), _ctx()), CLICK, ENTER)
    assert dispatched == ["click", "press_keys"]
    assert len(native["awaited"]) == 2  # Enter goes out once the click has shown, not after a fixed pause


def test_nothing_is_waited_for_after_a_failed_action(monkeypatch: pytest.MonkeyPatch) -> None:
    native = _fake_native(monkeypatch)
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0.7)

    async def dispatch(*_: Any) -> dict[str, Any]:
        return {"error": "not_found"}

    monkeypatch.setattr(agent_mod, "dispatch", dispatch)
    _act(Agent(FakeBrain(None), _ctx()), Call("c1", "launch_app", {"name": "x"}))
    [(*_, timeout_ms, patience_ms)] = native["awaited"]
    assert (timeout_ms, patience_ms) == (0, 0)


SKIPPED_AS_STALE = {"error": "skipped", "reason": "screen changed since you looked"}
RAN = {"ok": True}


def test_action_is_skipped_when_the_screen_changed_since_the_model_looked(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch, b"fresh")["cells"] = 40
    ctx = _ctx()
    dispatched = _fake_dispatch(monkeypatch)
    agent = Agent(FakeBrain(None), ctx)
    agent._seen = fake_frame(b"old", seq=0)

    first, second = _act(agent, CLICK, ENTER)
    assert dispatched == []
    assert (first.result, first.jpeg) == (SKIPPED_AS_STALE, b"fresh")
    assert (second.result, second.jpeg) == (SKIPPED_AS_STALE, None)
    assert agent._seen is ctx.frame and agent._seen.jpeg == b"fresh"


def test_second_stale_step_in_a_row_acts_anyway(monkeypatch: pytest.MonkeyPatch) -> None:
    # A playing video never holds still, and must not keep the agent from acting.
    _fake_native(monkeypatch)["cells"] = 40
    brain, dispatched = _run_steps(monkeypatch, [[CLICK], [CLICK], [CLICK]], _ctx())
    assert dispatched == ["click"]
    assert [step[0][1] for step in _results(brain)] == [SKIPPED_AS_STALE, RAN, SKIPPED_AS_STALE]


def test_small_change_does_not_count_as_stale(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)["cells"] = 6
    _, dispatched = _run_steps(monkeypatch, [[CLICK]], _ctx())
    assert dispatched == ["click"]


def test_observing_and_shell_calls_skip_the_stale_check(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)["cells"] = 40
    _, dispatched = _run_steps(monkeypatch, [[Call("c1", "look", {})], [Call("c2", "run_powershell", {"command": "x"})]], _ctx())
    assert dispatched == ["look", "run_powershell"]


def test_only_the_first_call_of_a_step_is_checked(monkeypatch: pytest.MonkeyPatch) -> None:
    # The first action is meant to change the screen; the rest of the batch was planned with that in mind.
    native = _fake_native(monkeypatch)
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0.7)
    dispatched = _fake_dispatch(monkeypatch, lambda name: native.__setitem__("cells", 40))
    agent = Agent(FakeBrain(None), _ctx())
    agent._seen = fake_frame(b"old", seq=0)

    _act(agent, CLICK, ENTER)
    assert dispatched == ["click", "press_keys"]


def test_an_action_after_a_lookup_is_still_checked(monkeypatch: pytest.MonkeyPatch) -> None:
    # Looking something up changes nothing, so the click after it is still the first action on that screen.
    _fake_native(monkeypatch)["cells"] = 40
    dispatched = _fake_dispatch(monkeypatch)
    agent = Agent(FakeBrain(None), _ctx())
    agent._seen = fake_frame(b"old", seq=0)
    outcomes = _act(agent, Call("c1", "find_element", {"name": "OK"}), CLICK)
    assert dispatched == ["find_element"]
    assert outcomes[1].result == SKIPPED_AS_STALE


@pytest.mark.parametrize("name", ["launch_app", "focus_window", "close_window"])
def test_calls_that_name_their_target_run_on_a_changed_screen(monkeypatch: pytest.MonkeyPatch, name: str) -> None:
    _fake_native(monkeypatch)["cells"] = 40
    _, dispatched = _run_steps(monkeypatch, [[Call("c1", name, {})]], _ctx())
    assert dispatched == [name]


@pytest.mark.parametrize(("call", "cells"), [("click", 1), ("read_page", 0)], ids=["small change", "browser tool"])
def test_unchanged_is_only_said_when_it_is_true(monkeypatch: pytest.MonkeyPatch, call: str, cells: int) -> None:
    # A ticked box is below what counts as a new screen, but it is an effect. A page that was read answers for itself.
    native = _fake_native(monkeypatch)
    native["changed"], native["cells"] = False, cells
    brain, _ = _run_steps(monkeypatch, [[Call("c1", call, {"x": 1, "y": 1})]], _ctx())
    assert _results(brain) == [[(call, {"ok": True}, b"after")]]


def test_stop_wins_over_a_stale_skip(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)["cells"] = 40
    dispatched = _fake_dispatch(monkeypatch)
    agent = Agent(FakeBrain(None), _ctx())
    agent._seen = fake_frame(b"old", seq=0)
    agent._halt = True

    assert _act(agent, CLICK)[0].result["reason"] == "stopped by user"
    assert dispatched == []


def _call_item(call_id: str) -> dict[str, Any]:
    item = {"type": "function_call", "call_id": call_id, "name": "look", "arguments": "{}", "status": "completed"}
    return {"type": "response.output_item.done", "item": item}


def _other_item(kind: str) -> dict[str, Any]:
    return {"type": "response.output_item.done", "item": {"type": kind}}


def _completed(response_id: str) -> dict[str, Any]:
    return {"type": "response.completed", "response": {"id": response_id}}


DROPPED = SdkError("connection", "gone", origin="ConnectionClosedError")


class _FakeOpenAI:
    """Plays one script of events per connection. An exception is raised; None waits forever."""

    def __init__(self, *connections: list[Any]) -> None:
        self.scripts = list(connections)
        self.sent: list[dict[str, Any]] = []
        self.closed = 0
        self._script: Iterator[Any] | None = None

    async def connect(self) -> None:
        if self._script is None:
            self._script = iter(self.scripts.pop(0))

    async def send(self, request: str) -> None:
        self.sent.append(json.loads(request))

    async def recv(self) -> str:
        assert self._script is not None
        event = next(self._script)
        if event is None:
            await asyncio.Future()
        if isinstance(event, Exception):
            raise event
        return json.dumps(event)

    async def disconnect(self) -> None:
        self.closed += self._script is not None
        self._script = None


def _openai(client: _FakeOpenAI, **kwargs: Any) -> OpenAIBrain:
    return OpenAIBrain(cast(Any, client), "gpt-6.1-terra", "sys", [], "none", **kwargs)


def _ignore(_: Any) -> None:
    pass


def test_openai_sends_only_new_items_on_an_open_connection() -> None:
    client = _FakeOpenAI([_call_item("c1"), _completed("r1"), _completed("r2")])
    brain = _openai(client)
    calls: list[Call] = []

    async def scenario() -> None:
        brain.hear([Heard(text="hi")], [], b"img")
        await brain.think(_ignore, calls.append)
        brain.results([Outcome(calls[0], {"ok": True})])
        await brain.think(_ignore, calls.append)

    asyncio.run(scenario())
    assert calls == [Call("c1", "look", {})]
    first, second = client.sent
    assert "previous_response_id" not in first and "service_tier" not in first
    assert second["previous_response_id"] == "r1"
    assert [item["type"] for item in second["input"]] == ["function_call_output"]


def test_openai_fast_mode_and_compaction_are_requested() -> None:
    client = _FakeOpenAI([_completed("r1")])
    brain = _openai(client, fast=True)
    brain.hear([Heard(text="hi")], [], None)
    asyncio.run(brain.think(_ignore, _ignore))
    assert client.sent[0]["service_tier"] == "priority"
    assert client.sent[0]["context_management"][0]["compact_threshold"] < 250_000


def test_openai_resends_the_history_after_a_dropped_connection() -> None:
    client = _FakeOpenAI([_completed("r1"), DROPPED], [_completed("r2")])
    brain = _openai(client)

    async def scenario() -> None:
        for text in ("one", "two"):
            brain.hear([Heard(text=text)], [], None)
            await brain.think(_ignore, _ignore)

    asyncio.run(scenario())
    assert client.sent[1]["previous_response_id"] == "r1"
    assert "previous_response_id" not in client.sent[2]
    assert len(client.sent[2]["input"]) == 2


def test_openai_does_not_retry_once_a_call_was_handed_over() -> None:
    client = _FakeOpenAI([_other_item("reasoning"), _call_item("c1"), _other_item("reasoning"), DROPPED])
    brain = _openai(client)
    brain.hear([Heard(text="hi")], [], None)
    calls: list[Call] = []
    with pytest.raises(SdkError):
        asyncio.run(brain.think(_ignore, calls.append))
    assert len(calls) == len(client.sent) == 1
    # The trailing reasoning item is dropped: the API rejects reasoning without the item it led to.
    assert [item.get("type") for item in brain.items] == [None, "reasoning", "function_call"]


def test_openai_cancel_keeps_history_valid_and_drops_the_connection() -> None:
    client = _FakeOpenAI([_call_item("c1"), None])
    brain = _openai(client)
    brain.hear([Heard(text="hi")], [], None)

    async def scenario() -> None:
        handed = asyncio.Event()
        task = asyncio.create_task(brain.think(_ignore, lambda call: handed.set()))
        await handed.wait()
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
        await asyncio.sleep(0)

    asyncio.run(scenario())
    assert client.closed == 1
    assert [item.get("type") for item in brain.items] == [None, "function_call"]


def test_openai_compaction_replaces_older_history() -> None:
    client = _FakeOpenAI([_other_item("compaction"), _call_item("c1"), _completed("r1")])
    brain = _openai(client)
    brain.hear([Heard(text="long story")], [], b"img")
    asyncio.run(brain.think(_ignore, _ignore))
    assert [item["type"] for item in brain.items] == ["compaction", "function_call"]


def test_openai_starts_over_before_screenshots_pile_up() -> None:
    client = _FakeOpenAI([_completed(f"r{i}") for i in range(CHAIN_SCREENSHOTS + 1)])
    brain = _openai(client)

    async def scenario() -> None:
        for i in range(CHAIN_SCREENSHOTS + 1):
            brain.hear([Heard(text=str(i))], [], b"img")
            await brain.think(_ignore, _ignore)

    asyncio.run(scenario())
    assert all("previous_response_id" in request for request in client.sent[1:-1])
    last = client.sent[-1]
    assert "previous_response_id" not in last
    images = [part for item in last["input"] for part in item["content"] if part["type"] == "input_image"]
    assert len(images) == KEEP_SCREENSHOTS


def test_openai_cuts_oversized_tool_results() -> None:
    brain = _openai(_FakeOpenAI())
    brain.results([Outcome(Call("c1", "read_page", {}), {"result": "x" * 1_000_000})])
    assert len(brain.items[0]["output"][0]["text"]) < 61_000


def test_openai_retries_an_overloaded_server(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(brains_mod, "_RETRY_AFTER_S", (0.0, 0.0))
    overloaded = {"type": "error", "error": {"message": "overloaded", "code": "server_is_overloaded"}, "status": 503}
    client = _FakeOpenAI([overloaded], [overloaded], [_completed("r1")])
    brain = _openai(client)
    brain.hear([Heard(text="hi")], [], None)
    asyncio.run(brain.think(_ignore, _ignore))
    assert len(client.sent) == 3


def test_openai_does_not_retry_a_rejected_request() -> None:
    rejected = {"type": "error", "error": {"message": "bad request", "code": "invalid_value"}, "status": 400}
    client = _FakeOpenAI([rejected])
    brain = _openai(client)
    brain.hear([Heard(text="hi")], [], None)
    with pytest.raises(brains_mod.ModelError):
        asyncio.run(brain.think(_ignore, _ignore))
    assert len(client.sent) == 1


def test_openai_does_not_retry_an_error_the_sdk_reports() -> None:
    client = _FakeOpenAI([SdkError("api", "slow down", status=429)])
    brain = _openai(client)
    brain.hear([Heard(text="hi")], [], None)
    with pytest.raises(SdkError):
        asyncio.run(brain.think(_ignore, _ignore))
    assert len(client.sent) == 1


def test_openai_warm_up_request_stays_out_of_the_history_and_the_chain() -> None:
    client = _FakeOpenAI([_completed("warm"), _completed("r1")])
    brain = _openai(client)

    async def scenario() -> None:
        await brain.warm()
        assert client.scripts == [] and brain.items == []
        brain.hear([Heard(text="hi")], [], None)
        await brain.think(_ignore, _ignore)

    asyncio.run(scenario())
    warm, first = client.sent
    assert warm["tool_choice"] == "none" and warm["instructions"] == first["instructions"]
    assert "previous_response_id" not in first and [item["role"] for item in first["input"]] == ["user"]


def test_openai_skips_the_warm_up_when_the_user_was_quicker() -> None:
    client = _FakeOpenAI([_completed("r1")])
    brain = _openai(client)
    brain.hear([Heard(text="hi")], [], None)
    asyncio.run(brain.warm())
    assert client.sent == []


def test_openai_warm_failure_is_not_fatal() -> None:
    brain = _openai(_FakeOpenAI())  # no connection to give out
    asyncio.run(brain.warm())


@pytest.mark.parametrize(("heard_so_far", "settled"), [
    ("", ""),
    ("Open", ""),
    ("Open Not", "Open"),  # "Not" may still become "Notepad"
    ("Open Notepad and", "Open Notepad"),
    ("Open Notepad.", "Open Notepad."),
])
def test_only_finished_words_are_used_early(heard_so_far: str, settled: str) -> None:
    assert settled_words(heard_so_far) == settled


def test_words_are_passed_on_while_the_user_speaks() -> None:
    kind = "conversation.item.input_audio_transcription."
    seen: list[str] = []

    events: list[dict[str, Any] | Exception] = [
        *({"type": kind + "delta", "item_id": "a", "delta": word} for word in ("Open", " Notepad", " and", " type")),
        {"type": kind + "completed", "item_id": "a", "transcript": "Open Notepad and type hi."},
        {"type": kind + "delta", "item_id": "b", "delta": "Hm"},
        {"type": kind + "completed", "item_id": "b", "transcript": " "},
        DROPPED,
    ]

    async def recv() -> str:
        event = events.pop(0)
        if isinstance(event, Exception):
            raise event
        return json.dumps(event)

    api = cast(Transcription, SimpleNamespace(recv=recv))
    with pytest.raises(SdkError):
        asyncio.run(_receive_transcripts(api, lambda h: seen.append(f"final: {h.text}"), seen.append))
    # A transcript that turns out empty clears what was heard, so nothing keeps waiting for it.
    assert seen == ["", "Open", "Open Notepad", "Open Notepad and", "final: Open Notepad and type hi.", "", ""]


EARLY_APPS = ["Notepad", "Visual Studio", "Visual Studio Code"]


def _early(monkeypatch: pytest.MonkeyPatch, first: list[Call], script) -> tuple[list[str], FakeBrain]:
    """Runs a script against an agent whose first reply makes the given calls and whose later replies make none."""
    _fake_native(monkeypatch)
    dispatched = _fake_dispatch(monkeypatch)

    async def handle(events, on_text):
        thinks = sum(kind == "think" for kind, _ in events)
        events.append(("think", None))
        return Reply("", [] if thinks else first)

    brain = FakeBrain(handle)
    ctx = _ctx(b"screen")
    ctx.app_names = EARLY_APPS
    _run_agent(brain, ctx, script)
    return dispatched, brain


def _said_to(brain: FakeBrain) -> list[str]:
    return [text for kind, value in brain.events if kind == "hear" for text in (*value[1], *value[0])]


LAUNCH = Call("c1", "launch_app", {"name": "Notepad"})
TYPE = Call("c2", "type_text", {"text": "hello"})


def test_an_app_opens_while_the_user_is_still_talking(monkeypatch: pytest.MonkeyPatch) -> None:
    async def script(agent: Agent) -> None:
        agent.hearing("Open Notepad and")
        await asyncio.sleep(0.05)
        assert not agent.busy  # one early action, then it waits for the rest instead of thinking again
        agent.heard(Heard(text="Open Notepad and type hello."))
        await asyncio.sleep(0.05)

    dispatched, brain = _early(monkeypatch, [LAUNCH], script)
    assert dispatched == ["launch_app"]
    assert _said_to(brain) == ["[still speaking] Open Notepad and", "[whole request] Open Notepad and type hello."]


def test_words_that_mention_no_app_start_nothing_early(monkeypatch: pytest.MonkeyPatch) -> None:
    async def script(agent: Agent) -> None:
        agent.hearing("Could you please scroll")
        await asyncio.sleep(0.05)
        agent.heard(Heard(text="Could you please scroll down."))
        await asyncio.sleep(0.05)

    _, brain = _early(monkeypatch, [], script)
    assert _said_to(brain) == ["Could you please scroll down."]


def test_any_other_action_waits_until_the_user_has_finished(monkeypatch: pytest.MonkeyPatch) -> None:
    async def script(agent: Agent) -> None:
        agent.hearing("Type hello.")
        await asyncio.sleep(0.05)
        assert agent.busy
        agent.heard(Heard(text="Type hello."))
        await asyncio.sleep(0.05)

    dispatched: list[str]
    dispatched, brain = _early(monkeypatch, [TYPE], script)
    assert dispatched == ["type_text"]
    assert _said_to(brain) == ["[still speaking] Type hello.", "[the user has finished: that was the whole request]"]
    assert [e[1][0][1] for e in brain.events if e[0] == "results"] == [{"ok": True}]


def test_a_held_action_does_not_run_before_the_user_finishes(monkeypatch: pytest.MonkeyPatch) -> None:
    ran_early: list[bool] = []

    async def script(agent: Agent) -> None:
        agent.hearing("Type hello.")
        await asyncio.sleep(0.05)
        ran_early.append(any(kind == "results" for kind, _ in cast(FakeBrain, agent.brain).events))

    dispatched, _ = _early(monkeypatch, [TYPE], script)
    assert (dispatched, ran_early) == ([], [False])


def test_a_held_action_is_dropped_when_more_was_said(monkeypatch: pytest.MonkeyPatch) -> None:
    async def script(agent: Agent) -> None:
        agent.hearing("Type hello.")
        await asyncio.sleep(0.05)
        agent.heard(Heard(text="Type hello. Actually don't."))
        await asyncio.sleep(0.05)

    dispatched, brain = _early(monkeypatch, [TYPE], script)
    assert dispatched == []
    assert _said_to(brain)[-1] == "[whole request] Type hello. Actually don't."


def test_a_held_action_is_dropped_when_the_speech_is_lost(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(agent_mod, "_SPEECH_LOST_S", 0.02)

    async def script(agent: Agent) -> None:
        agent.hearing("Type hello.")
        await asyncio.sleep(0.1)
        assert not agent.busy

    dispatched, _ = _early(monkeypatch, [TYPE], script)
    assert dispatched == []


def test_a_whole_request_that_begins_like_a_correction_still_runs(monkeypatch: pytest.MonkeyPatch) -> None:
    async def script(agent: Agent) -> None:
        agent.hearing("Stop the music.")
        await asyncio.sleep(0.05)
        agent.heard(Heard(text="Stop the music."))
        await asyncio.sleep(0.05)

    dispatched, _ = _early(monkeypatch, [Call("c1", "run_powershell", {"command": "x"})], script)
    assert dispatched == ["run_powershell"]


@pytest.mark.parametrize(("so_far", "whole", "opened_early"), [
    ("Open Visual Studio", "Open Visual Studio Code.", False),  # the name was not finished
    ("Open Visual Studio and", "Open Visual Studio and wait.", True),
])
def test_an_app_opens_early_only_once_its_name_is_complete(
    monkeypatch: pytest.MonkeyPatch, so_far: str, whole: str, opened_early: bool,
) -> None:
    async def script(agent: Agent) -> None:
        agent.hearing(so_far)
        await asyncio.sleep(0.05)
        agent.heard(Heard(text=whole))
        await asyncio.sleep(0.05)

    dispatched, _ = _early(monkeypatch, [Call("c1", "launch_app", {"name": "Visual Studio"})], script)
    assert dispatched == (["launch_app"] if opened_early else [])


def test_words_heard_while_a_task_is_running_start_nothing_early(monkeypatch: pytest.MonkeyPatch) -> None:
    _fake_native(monkeypatch)
    release = asyncio.Event()

    async def handle(step, on_call) -> None:
        await release.wait()

    brain = StreamingBrain(handle)

    async def script(agent: Agent) -> None:
        agent.heard(Heard(text="go"))
        await asyncio.sleep(0.02)
        agent.hearing("Open Notepad and")
        await asyncio.sleep(0.02)

    _run_agent(brain, _ctx(b"screen"), script)
    assert _said_to(brain) == ["go"]


def test_stop_works_while_an_early_action_is_running(monkeypatch: pytest.MonkeyPatch) -> None:
    calls = _fake_native(monkeypatch)
    running = asyncio.Event()

    async def handle(step, on_call) -> None:
        on_call(Call("c1", "wait", {}))
        on_call(TYPE)

    async def dispatch(name: str, args: dict[str, Any], ctx: ToolContext) -> dict[str, Any]:
        dispatched.append(name)
        running.set()
        while not calls["cancelled_tools"]:
            await asyncio.sleep(0.01)
        return {"ok": True}

    dispatched: list[str] = []
    monkeypatch.setattr(agent_mod, "dispatch", dispatch)

    async def script(agent: Agent) -> None:
        agent.hearing("Wait, then type hello.")
        await asyncio.sleep(0.02)
        agent.heard(Heard(text="Wait, then type hello."))
        await running.wait()
        agent.heard(Heard(text="Stop."))
        while agent.busy:
            await asyncio.sleep(0.01)

    _run_agent(StreamingBrain(handle), _ctx(b"screen"), script)
    assert dispatched == ["wait"] and calls["cancelled_tools"] == [True]
    assert "Stopped." in calls["captions"]


class _FakeGemini:
    """Plays one script of chunks per request. An exception is raised."""

    def __init__(self, *requests: list[Any]) -> None:
        self.scripts = list(requests)
        self.sent: list[list[dict[str, Any]]] = []
        self.stopped = 0

    async def start(self, contents: str) -> None:
        self.sent.append(json.loads(contents))
        self._script = iter(self.scripts.pop(0))

    async def next(self) -> str | None:
        chunk = next(self._script, None)
        if isinstance(chunk, Exception):
            raise chunk
        return None if chunk is None else json.dumps(chunk)

    async def stop(self) -> None:
        self.stopped += 1


def _chunk(*parts: dict[str, Any], finish: str | None = None) -> dict[str, Any]:
    return {"finish_reason": finish, "parts": list(parts)}


LOOK = {"function_call": {"id": "c1", "name": "look", "args": {}}, "thought_signature": "AP8Q"}


@pytest.mark.parametrize(("finish", "kept"), [
    ("STOP", [LOOK, {"text": "after"}]),
    ("MAX_TOKENS", [LOOK]),  # cut short: keep the call that ran, drop what followed it
])
def test_gemini_hands_over_calls_and_keeps_only_a_usable_reply(finish: str, kept: list[dict[str, Any]]) -> None:
    client = _FakeGemini([_chunk(), _chunk(LOOK), _chunk({"text": "hm", "thought": True}, {"text": "after"}, finish=finish)])
    if finish == "STOP":
        kept = [LOOK, {"text": "hm", "thought": True}, {"text": "after"}]
    brain = GeminiBrain(cast(Any, client), "gemini-4-hydrogen")
    texts: list[str] = []
    calls: list[Call] = []
    asyncio.run(brain.think(texts.append, calls.append))
    assert (texts, calls) == (["after"], [Call("c1", "look", {})])
    assert brain.history[-1] == {"role": "model", "parts": kept}
    assert client.stopped == 1


def test_gemini_waits_out_a_per_minute_quota(monkeypatch: pytest.MonkeyPatch) -> None:
    notices: list[tuple[str, int]] = []
    slept: list[float] = []

    async def sleep(seconds: float) -> None:
        slept.append(seconds)

    monkeypatch.setattr(brains_mod.asyncio, "sleep", sleep)
    monkeypatch.setattr(brains_mod, "_native", SimpleNamespace(overlay_text=lambda t, ms, **kw: notices.append((t, ms))))
    details = {"error": {"details": [{"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "12s"}]}}
    limited = SdkError("api", "quota", status=429, details=json.dumps(details))
    brain = GeminiBrain(cast(Any, _FakeGemini([limited], [_chunk({"text": "ok"}, finish="STOP")])), "gemini-4-hydrogen")
    asyncio.run(brain.think(_ignore, _ignore))
    assert slept == [13.0] and notices == [("Gemini rate limit reached. Continuing in 13 s.", 13000)]

    brain = GeminiBrain(cast(Any, _FakeGemini(*[[limited]] * 4)), "gemini-4-hydrogen")
    with pytest.raises(SdkError):
        asyncio.run(brain.think(_ignore, _ignore))
    assert len(slept) == 1 + 3


def test_gemini_prunes_old_screenshots() -> None:
    brain = GeminiBrain(cast(Any, None), "gemini-4-hydrogen")
    brain.hear([Heard(text="go")], [], b"first")
    for i in range(KEEP_SCREENSHOTS):
        brain.results([Outcome(Call(str(i), "look", {}), {"ok": True}, b"shot")])
    brain.results([Outcome(Call("", "look", {}), {"ok": True}, b"last")])
    brain._prune()
    assert brain.history[0]["parts"] == [{"text": "go"}, {"text": "[older screenshot removed]"}]
    assert brain.history[1]["parts"][0]["function_response"] == {
        "id": "0", "name": "look", "response": {"ok": True, "screenshot": "[older screenshot removed]"},
    }
    assert "id" not in brain.history[-1]["parts"][0]["function_response"]
    assert all("parts" in content["parts"][0]["function_response"] for content in brain.history[2:])
