from deskdive import _native


def test_start_stop_idempotent() -> None:
    _native.start()
    _native.start()
    _native.stop()
    assert issubclass(_native.Blocked, RuntimeError)
