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
