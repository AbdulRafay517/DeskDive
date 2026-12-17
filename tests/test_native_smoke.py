import subprocess
import time

import pytest
from deskdive import _native


def test_start_stop_idempotent() -> None:
    _native.start()
    _native.start()
    _native.stop()
    assert issubclass(_native.Blocked, RuntimeError)


def test_restart_after_stop() -> None:
    _native.start()
    _native.stop()
    _native.start()
    _native.reset_gate()
    assert _native.await_decision(10) is False
    _native.stop()


@pytest.mark.manual
def test_events_manual() -> None:
    _native.start()
    _native.reset_gate()
    seen: list[str] = []
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        event = _native.poll_event()
        if event is not None:
            seen.append(event)
        time.sleep(0.05)
    _native.stop()
    assert seen


def test_capture_frame_jpeg_bounds() -> None:
    _native.start()
    f = _native.capture_frame()
    assert f.jpeg[:2] == b"\xff\xd8"
    assert max(f.width, f.height) == 1280
    assert len(f.jpeg) < 200_000
    assert f.screen_width >= f.width


def test_capture_frame_fast() -> None:
    _native.capture_frame()
    t = time.perf_counter()
    for _ in range(10):
        _native.capture_frame()
    assert (time.perf_counter() - t) / 10 < 0.030


@pytest.mark.manual
def test_find_elements_manual() -> None:
    proc = subprocess.Popen("notepad")
    try:
        time.sleep(1)
        hits = _native.find_elements("File")
    finally:
        proc.kill()
    assert any("MenuItem" in kind or "Button" in kind for _, kind, _, _ in hits)
    for _, _, x, y in hits:
        assert 0 <= x < 20000 and 0 <= y < 20000
