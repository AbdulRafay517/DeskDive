from collections.abc import Callable
from types import SimpleNamespace
from typing import cast

from desksurf.coords import FrameLike


def fake_frame(
    jpeg: bytes = b"frame",
    *,
    seq: int = 1,
    geometry: int = 1,
    cells: int | Callable[[FrameLike], int] = 0,
    screen: tuple[int, int] = (1280, 720),
    left: int = 0,
) -> FrameLike:
    # cells is how many grid cells differ from whatever frame this one is compared with.
    return cast(FrameLike, SimpleNamespace(
        jpeg=jpeg, seq=seq, composed_ms=float(seq), geometry=geometry, width=1280, height=720,
        screen_left=left, screen_top=0, screen_width=screen[0], screen_height=screen[1],
        changed_cells=cells if callable(cells) else lambda other: cells,
    ))
