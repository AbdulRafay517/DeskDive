import asyncio
import io
import json
import subprocess
import sys
from typing import ClassVar

import pytest
from desksurf import desktop_worker as worker
from desksurf.control import Status


def frame(identifier, command, **fields):
    return json.dumps({"version": 1, "id": identifier, "command": command, **fields}).encode() + b"\n"


@pytest.mark.parametrize("data", [
    b"\xff\n",
    b"{}",
    b" " * 65536 + b"\n",
    b'{"version":1,"id":1,"id":2,"command":"get_state"}\n',
    frame(0, "get_state"),
    frame(True, "get_state"),
    frame(1, "future_command"),
    frame(1, "set_mode", mode="user", settings={}),
    frame(1, "set_mode", mode="agent", settings={"unknown": "private"}),
    frame(1, "validate_settings", settings={"GEMINI_API_KEY": ["private"]}),
])
def test_invalid_request(data):
    with pytest.raises(worker.ProtocolError, match="invalid|duplicate|unexpected"):
        worker._read_request(io.BytesIO(data))


class FakeController:
    instances: ClassVar[list["FakeController"]] = []

    def __init__(self, on_status):
        self.status = Status()
        self.on_status = on_status
        self.closed = False
        self.instances.append(self)

    async def enable(self, settings):
        assert settings.api_key == "private"
        self.status = Status(1, "agent", "starting", "starting")
        self.on_status(self.status)

    async def disable(self):
        if self.status.mode == "agent":
            self.status = Status(1)
            self.on_status(self.status)

    async def shutdown(self):
        await self.disable()
        self.closed = True


@pytest.fixture
def fake_controller(monkeypatch):
    for name in worker._SETTINGS:
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(worker, "Controller", FakeController)
    FakeController.instances.clear()
    return FakeController.instances


def test_protocol_status_validation_and_eof_disarm(fake_controller):
    output = io.BytesIO()
    data = (
        frame(1, "get_state")
        + frame(2, "validate_settings", settings={"DESKSURF_BACKEND": "private"})
        + frame(3, "validate_settings", settings={"GEMINI_API_KEY": None})
        + frame(4, "set_mode", mode="agent", settings={"DESKSURF_MODEL": "gemini-4-live", "GEMINI_API_KEY": "private"})
    )

    assert asyncio.run(worker.serve(io.BytesIO(data), output)) == 0
    assert b"private" not in output.getvalue()
    messages = [json.loads(line) for line in output.getvalue().splitlines()]
    assert [message["type"] for message in messages] == ["hello", "reply", "reply", "reply", "state", "reply", "state"]
    assert messages[0]["state"]["phase"] == "stopped"
    assert messages[2]["issue"]["field"] == "DESKSURF_BACKEND"
    assert "issue" not in messages[3]
    assert messages[4]["state"]["phase"] == "starting"
    assert messages[6]["state"]["mode"] == "user"
    assert fake_controller[-1].closed


def test_malformed_channel_disarms_active_session(fake_controller):
    output = io.BytesIO()
    data = frame(1, "set_mode", mode="agent", settings={"GEMINI_API_KEY": "private"}) + b"private\n"

    assert asyncio.run(worker.serve(io.BytesIO(data), output)) == 1
    assert b"private" not in output.getvalue()
    assert fake_controller[-1].status.mode == "user"
    assert fake_controller[-1].closed


def test_console_entry_point_reserves_stdout_for_protocol():
    proc = subprocess.run(
        [sys.executable, "-u", "-m", "desksurf", "--desktop-worker"],
        input=frame(1, "get_state") + frame(2, "shutdown"),
        capture_output=True,
        timeout=10,
        check=True,
    )

    messages = [json.loads(line) for line in proc.stdout.splitlines()]
    assert [message["type"] for message in messages] == ["hello", "reply", "reply"]
    assert messages[1]["id"] == 1
    assert messages[2]["id"] == 2
    assert all(message["state"]["mode"] == "user" for message in messages)


def test_child_process_cannot_read_control_input():
    program = """
import subprocess
import sys
from desksurf import desktop_worker

serve = desktop_worker.serve

async def check_child(input_pipe, output_pipe):
    subprocess.run(
        [sys.executable, "-c", "import sys; sys.exit(bool(sys.stdin.buffer.read(1)))"],
        capture_output=True,
        check=True,
        timeout=5,
    )
    return await serve(input_pipe, output_pipe)

desktop_worker.serve = check_child
sys.exit(desktop_worker.main())
"""
    proc = subprocess.run(
        [sys.executable, "-u", "-c", program],
        input=frame(1, "get_state") + frame(2, "shutdown"),
        capture_output=True,
        timeout=10,
        check=True,
    )
    messages = [json.loads(line) for line in proc.stdout.splitlines()]
    assert [message.get("id") for message in messages] == [None, 1, 2]


def test_start_hotkey_setting_is_accepted(fake_controller):
    output = io.BytesIO()
    data = frame(1, "validate_settings", settings={"DESKSURF_START_HOTKEY": "Ctrl+Alt+Space"})
    assert asyncio.run(worker.serve(io.BytesIO(data), output)) == 0
    messages = [json.loads(line) for line in output.getvalue().splitlines()]
    assert messages[1]["type"] == "reply"
    assert "issue" not in messages[1]


def test_host_overlay_emits_overlay_frames_and_clears_sink_on_exit(fake_controller, monkeypatch):
    from types import SimpleNamespace

    from desksurf import overlay

    monkeypatch.setenv("DESKSURF_HOST_OVERLAY", "1")

    class OverlayController(FakeController):
        async def enable(self, settings):
            await super().enable(settings)
            overlay.text(SimpleNamespace(), "Allow: send?  Enter = yes, Esc = no", 15000, kind="confirm")
            overlay.mark(SimpleNamespace(), "circle", [(100, 100)], 2000)
            overlay.clear(SimpleNamespace())

    monkeypatch.setattr(worker, "Controller", OverlayController)
    output = io.BytesIO()
    data = frame(1, "set_mode", mode="agent", settings={"DESKSURF_MODEL": "gemini-4-live", "GEMINI_API_KEY": "private"})
    assert asyncio.run(worker.serve(io.BytesIO(data), output)) == 0

    messages = [json.loads(line) for line in output.getvalue().splitlines()]
    overlay_events = [m["overlay"] for m in messages if m["type"] == "overlay"]
    assert [e["action"] for e in overlay_events] == ["text", "mark", "clear"]
    assert overlay_events[0]["kind"] == "confirm"
    assert overlay_events[1]["shape"] == "circle"

    # Sink is detached once serve() exits, restoring fallback.
    fallback: list[str] = []
    overlay.clear(SimpleNamespace(overlay_clear=lambda: fallback.append("native")))
    assert fallback == ["native"]
