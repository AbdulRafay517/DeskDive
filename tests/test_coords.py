from types import SimpleNamespace as F

from desksurf.coords import frame_to_screen, screen_to_frame

FR = F(width=1280, height=800, screen_left=0, screen_top=0, screen_width=2880, screen_height=1800)


def test_frame_to_screen_scaled() -> None:
    assert frame_to_screen(500, 500, FR) == (1440, 900)


def test_frame_to_screen_clamps() -> None:
    assert frame_to_screen(-5, 9999, FR) == (0, 1799)


def test_round_trip() -> None:
    assert screen_to_frame(*frame_to_screen(100, 50, FR), FR) == (100, 50)


def test_offset_monitor() -> None:
    assert frame_to_screen(0, 0, F(**{**vars(FR), "screen_left": -2880})) == (-2880, 0)


def test_gemini_answers_land_on_target() -> None:
    # Measured: gemini-4-live clicked these 0-1000 points for red dots at these 1280x720 frame pixels.
    frame = F(width=1280, height=720, screen_left=0, screen_top=0, screen_width=2560, screen_height=1440)
    for (px, py), (gx, gy) in [((900, 200), (703, 278)), ((150, 600), (118, 833)), ((1200, 80), (938, 111))]:
        sx, sy = frame_to_screen(gx, gy, frame)
        assert abs(sx - px * 2) <= 4 and abs(sy - py * 2) <= 4, ((px, py), (sx, sy))
