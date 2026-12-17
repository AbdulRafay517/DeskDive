from deskdive.audio import should_send_mic


def test_should_send_mic() -> None:
    assert should_send_mic(False, False)
    assert not should_send_mic(True, False)
    assert should_send_mic(True, True)
