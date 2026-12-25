import asyncio
from types import SimpleNamespace

import pytest
from desksurf import control, session
from desksurf.settings import Settings
from desksurf.tools import ToolContext, dispatch
from fakes import FakeRustTools, fake_frame


class Blocked(RuntimeError):
    pass


def _native(monkeypatch: pytest.MonkeyPatch):
    switches = []
    native = SimpleNamespace(
        Blocked=Blocked, set_agent_control=switches.append, stop_shell=lambda: None,
    )
    monkeypatch.setattr(control, "_native", native)
    return native, switches


def _settings(backend: str = "live") -> Settings:
    return Settings("test-key", "test-model", None, "win+alt+space", backend)


def test_disable_before_start_never_enters_the_session(monkeypatch: pytest.MonkeyPatch) -> None:
    _, switches = _native(monkeypatch)
    entered = []

    async def run(settings, *, control):
        entered.append(settings)

    monkeypatch.setattr(session, "run", run)

    async def scenario():
        controller = control.Controller(lambda status: None)
        assert (await controller.enable(_settings())).phase == "starting"
        assert (await controller.disable()).phase == "stopping"
        assert (await controller.enable(_settings())).phase == "stopping"
        assert (await controller.shutdown()).phase == "stopped"

    asyncio.run(scenario())
    assert not entered
    assert switches == [False, True, False]


@pytest.mark.parametrize("backend", ["live", "standard"])
def test_takeover_drains_old_session_before_an_explicit_restart(monkeypatch: pytest.MonkeyPatch, backend: str) -> None:
    _, switches = _native(monkeypatch)
    statuses = []

    async def scenario():
        entered = asyncio.Event()
        draining = asyncio.Event()
        stopped = asyncio.Event()
        may_stop = asyncio.Event()

        async def run(settings, *, control):
            assert settings.backend == backend
            control.report("listening")
            entered.set()
            try:
                await asyncio.Future()
            finally:
                draining.set()
                await may_stop.wait()

        def on_status(status):
            statuses.append(status)
            if status.phase == "stopped":
                stopped.set()

        monkeypatch.setattr(session, "run", run)
        controller = control.Controller(on_status)
        assert (await controller.enable(_settings(backend))).generation == 1
        await entered.wait()
        assert controller.status.activity == "listening"
        assert (await controller.disable()).mode == "user"
        await draining.wait()
        assert (await controller.enable(_settings(backend))).generation == 1
        assert controller.status.phase == "stopping"
        may_stop.set()
        await stopped.wait()

        assert (await controller.enable(_settings(backend))).generation == 2
        await controller.shutdown()
        assert switches == [False, True, False, True, False]

    asyncio.run(scenario())
    assert [status.phase for status in statuses] == ["starting", "active", "stopping", "stopped", "starting", "stopping", "stopped"]


def test_no_tool_starts_once_control_is_revoked(monkeypatch: pytest.MonkeyPatch) -> None:
    _native(monkeypatch)
    rust = FakeRustTools()

    async def scenario():
        ownership = control.SessionControl(lambda activity: None)
        ctx = ToolContext(rust, fake_frame(screen=(10, 10)), [], control=ownership)
        ownership.revoke()
        assert await dispatch("click_named", {"name": "Open"}, ctx) == {"error": "blocked", "reason": "user_control"}

    monkeypatch.setattr(control._native, "Blocked", rust.Blocked)
    asyncio.run(scenario())
    assert rust.ran == []


def test_unexpected_session_exit_returns_redacted_error(monkeypatch: pytest.MonkeyPatch) -> None:
    _native(monkeypatch)

    async def run(settings, *, control):
        raise SystemExit("sensitive provider error")

    monkeypatch.setattr(session, "run", run)

    async def scenario():
        failed = asyncio.Event()

        def on_status(status):
            if status.phase == "error":
                failed.set()

        controller = control.Controller(on_status)
        await controller.enable(_settings())
        await asyncio.wait_for(failed.wait(), timeout=2)
        assert controller.status.mode == "user"
        assert "provider error" not in controller.status.error

    asyncio.run(scenario())


def test_live_mic_loop_closes_generator_when_send_is_cancelled(monkeypatch: pytest.MonkeyPatch) -> None:
    async def scenario():
        sending = asyncio.Event()
        closed = asyncio.Event()

        async def chunks():
            try:
                yield b"test audio"
            finally:
                closed.set()

        async def send(**kwargs):
            sending.set()
            await asyncio.Future()

        monkeypatch.setattr(session, "mic_chunks", chunks)
        task = asyncio.create_task(session._mic_loop(SimpleNamespace(send_realtime_input=send)))
        await asyncio.wait_for(sending.wait(), timeout=2)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert closed.is_set()

    asyncio.run(scenario())


def test_live_client_scopes_close_on_session_cancellation(monkeypatch: pytest.MonkeyPatch) -> None:
    events = []

    class Client:
        def __enter__(self):
            events.append("sync enter")
            return self

        def __exit__(self, *exc):
            events.append("sync exit")

        async def __aenter__(self):
            events.append("async enter")
            return self

        async def __aexit__(self, *exc):
            events.append("async exit")

        @property
        def aio(self):
            return self

    async def scenario():
        running = asyncio.Event()

        async def live(*args):
            running.set()
            await asyncio.Future()

        monkeypatch.setattr(session.genai, "Client", lambda **kwargs: Client())
        monkeypatch.setattr(session, "_live_session_loop", live)
        task = asyncio.create_task(session._run_sessions(_settings(), None))
        await asyncio.wait_for(running.wait(), timeout=2)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task

    asyncio.run(scenario())
    assert events == ["sync enter", "async enter", "async exit", "sync exit"]


def test_overlapping_activity_restores_current_label_and_respects_takeover(monkeypatch):
    _native(monkeypatch)
    events = []
    owner = control.SessionControl(lambda phase: events.append((phase, owner.detail)))
    owner.report("listening")
    with owner.operation("acting", detail="Opening Notepad"):
        with owner.operation("confirmation"), owner.operation("acting", detail="Checking screen"):
            assert events[-1] == ("confirmation", None)
        assert events[-1] == ("acting", "Opening Notepad")
    assert events[-1] == ("listening", None)
    with owner.operation("acting", detail="Typing"):
        owner.revoke()
        count = len(events)
    assert len(events) == count


def test_host_overlay_receives_detail_changes_without_duplicate_native_labels(monkeypatch):
    native, _ = _native(monkeypatch)
    calls = []
    native.overlay_status = lambda *args: calls.append(args)
    monkeypatch.setenv("DESKSURF_HOST_OVERLAY", "1")
    states = []
    controller = control.Controller(states.append)
    controller._publish(control.Status(1, "agent", "active", "acting", detail="Opening Notepad"))
    controller._publish(control.Status(1, "agent", "active", "acting", detail="Typing"))
    controller._publish(control.Status(1))
    assert [state.detail for state in states] == ["Opening Notepad", "Typing", None]
    assert not calls
