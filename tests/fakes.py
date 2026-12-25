import threading
from collections.abc import Callable
from types import SimpleNamespace
from typing import Any, cast

from desksurf import _native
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


class FakeRustTools:
    """Stands in for the Rust executor: a wait lasts until it is cancelled, every other tool succeeds at once."""

    Blocked = _native.Blocked
    handles_tool = staticmethod(_native.handles_tool)

    def __init__(self) -> None:
        self.ran: list[tuple[str, dict[str, Any]]] = []
        self.cancelled: list[bool] = []
        self._cancel = threading.Event()

    def run_tool(self, name: str, args: dict[str, Any], seen: FrameLike | None) -> dict[str, Any]:
        self.ran.append((name, args))
        if name != "wait":
            return {"ok": True}
        self._cancel.clear()
        interrupted = self._cancel.wait(3)
        return {"screen_changed": False, "interrupted": "replaced"} if interrupted else {"screen_changed": False}

    def cancel_tool(self, named_click: bool = False) -> None:
        self.cancelled.append(named_click)
        self._cancel.set()
