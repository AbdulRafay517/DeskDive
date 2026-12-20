import asyncio
from types import ModuleType, SimpleNamespace
from typing import Any, cast

import pytest
from desksurf import agent as agent_mod
from desksurf.agent import Agent
from desksurf.brains import (
    KEEP_SCREENSHOTS,
    Call,
    Heard,
    OpenAIBrain,
    Outcome,
    Reply,
    openai_tool,
    retry_delay,
)
from desksurf.coords import FrameLike
from desksurf.ear import to_realtime_rate, transcription_session
from desksurf.settings import DEFAULT_OPENAI_MODEL, Settings
from desksurf.tools import ToolContext
from google.genai import errors


def _ctx(jpeg: bytes | None = None) -> ToolContext:
    frame = None if jpeg is None else SimpleNamespace(
        jpeg=jpeg,
        width=1280,
        height=720,
        screen_left=0,
        screen_top=0,
        screen_width=1280,
        screen_height=720,
    )
    return ToolContext(cast(ModuleType, SimpleNamespace()), cast(FrameLike | None, frame), [])


def _fake_native(monkeypatch: pytest.MonkeyPatch, jpeg: bytes = b"after") -> dict[str, Any]:
    calls: dict[str, Any] = {"cancel": 0, "clear": 0, "overlay": 0, "captions": [], "overlay_calls": []}

    def overlay_text(text: str, ms: int, **kwargs: Any) -> None:
        calls["overlay"] += 1
        calls["captions"].append(text)
        calls["overlay_calls"].append((text, ms, kwargs))

    native = SimpleNamespace(
        capture_frame=lambda: SimpleNamespace(jpeg=jpeg),
        cancel_decision=lambda: calls.__setitem__("cancel", calls["cancel"] + 1),
        overlay_clear=lambda: calls.__setitem__("clear", calls["clear"] + 1),
        overlay_text=overlay_text,
    )
    monkeypatch.setattr(agent_mod, "_native", native)
    monkeypatch.setattr(agent_mod, "_SETTLE_S", 0)
    monkeypatch.setattr(agent_mod, "_FAST_SETTLE_S", 0)
    monkeypatch.setattr(agent_mod, "_BATCH_STEP_S", 0)
    return calls


class FakeBrain:
    def __init__(self, handler) -> None:
        self.handler = handler
        self.events: list[tuple[str, Any]] = []

    def hear(self, heard: list[Heard], notes: list[str], jpeg: bytes | None) -> None:
        self.events.append(("hear", ([h.text for h in heard], notes, jpeg)))

    def results(self, outcomes: list[Outcome]) -> None:
        self.events.append(("results", [(o.call.name, o.result, o.jpeg) for o in outcomes]))

    async def think(self, on_text) -> Reply:
        return await self.handler(self.events, on_text)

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
    per_min = errors.APIError(429, {
        "error": {"code": 429, "details": [
            {"@type": "type.googleapis.com/google.rpc.QuotaFailure",
             "violations": [{"quotaId": "GenerateRequestsPerMinutePerProjectPerModel-FreeTier"}]},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "12s"},
        ]},
    })
    assert retry_delay(per_min) == 13.0

    per_day = errors.APIError(429, {
        "error": {"code": 429, "details": [
            {"@type": "type.googleapis.com/google.rpc.QuotaFailure",
             "violations": [{"quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "12s"},
        ]},
    })
    assert retry_delay(per_day) is None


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
            ("hear", (["open notepad"], [], b"before")),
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

    async def scenario() -> None:
        step = 0
        done = asyncio.Event()

        async def fake_dispatch(name: str, args: dict[str, Any], context: ToolContext) -> dict[str, Any]:
            return {"ok": True}

        monkeypatch.setattr(agent_mod, "dispatch", fake_dispatch)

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
    assert native_calls["captions"] == [
        "Thinking...",
        "Step 1/2: Running command...",
        "Step 2/2: Waiting for screen...",
        "Working...",
        "All set.",
    ]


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


def test_agent_anchors_status_caption_near_click_target(monkeypatch: pytest.MonkeyPatch) -> None:
    native_calls = _fake_native(monkeypatch)
    frame = SimpleNamespace(jpeg=b"before", width=1280, height=720, screen_left=0, screen_top=0, screen_width=2560, screen_height=1440)
    ctx = ToolContext(cast(ModuleType, SimpleNamespace()), cast(FrameLike, frame), [])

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
    click_calls = [c for c in native_calls["overlay_calls"] if c[0] == "Clicking..."]
    assert len(click_calls) == 1
    assert click_calls[0][2] == {"x": 1280, "y": 360, "kind": "status"}
    reply_calls = [c for c in native_calls["overlay_calls"] if c[0] == "Clicked."]
    assert len(reply_calls) == 1
    assert reply_calls[0][2] == {"kind": "reply"}
