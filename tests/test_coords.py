from types import SimpleNamespace as F

from deskdive.coords import frame_to_screen, screen_to_frame

FR = F(width=1280, height=800, screen_left=0, screen_top=0, screen_width=2880, screen_height=1800)


def test_frame_to_screen_scaled() -> None:
    assert frame_to_screen(640, 400, FR) == (1440, 900)


def test_frame_to_screen_clamps() -> None:
    assert frame_to_screen(-5, 9999, FR) == (0, 1799)


def test_round_trip() -> None:
    assert screen_to_frame(*frame_to_screen(100, 50, FR), FR) == (100, 50)


def test_offset_monitor() -> None:
    assert frame_to_screen(0, 0, F(**{**vars(FR), "screen_left": -2880})) == (-2880, 0)
