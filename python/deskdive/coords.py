from typing import Protocol


class FrameLike(Protocol):
    width: int
    height: int
    screen_left: int
    screen_top: int
    screen_width: int
    screen_height: int
    jpeg: bytes


# Gemini points at images on a 0-1000 grid per axis, whatever the image size (measured: it never answers in pixels).
SCALE = 1000


def _clamp(value: float, low: float, high: float) -> float:
    return max(low, min(high, value))


def frame_to_screen(x: float, y: float, frame: FrameLike) -> tuple[int, int]:
    fx = _clamp(x, 0, SCALE)
    fy = _clamp(y, 0, SCALE)
    sx = round(frame.screen_left + fx * frame.screen_width / SCALE)
    sy = round(frame.screen_top + fy * frame.screen_height / SCALE)
    return (
        int(_clamp(sx, frame.screen_left, frame.screen_left + frame.screen_width - 1)),
        int(_clamp(sy, frame.screen_top, frame.screen_top + frame.screen_height - 1)),
    )


def screen_to_frame(x: int, y: int, frame: FrameLike) -> tuple[int, int]:
    fx = round((x - frame.screen_left) * SCALE / frame.screen_width)
    fy = round((y - frame.screen_top) * SCALE / frame.screen_height)
    return (
        int(_clamp(fx, 0, SCALE)),
        int(_clamp(fy, 0, SCALE)),
    )
