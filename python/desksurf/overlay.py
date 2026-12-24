"""Routing for desktop overlay presentation: host WinUI 3 when available, native GDI otherwise."""

from __future__ import annotations

import os
import threading
from collections.abc import Callable
from typing import Any

_lock = threading.Lock()
_sink: Callable[[dict[str, object]], None] | None = None

_MAX_TEXT = 2000
_MAX_POINTS = 512
_LUMA_COLS = 16
_LUMA_ROWS = 9
_TEXT_KINDS = frozenset({None, "", "reply", "notice", "system"})


def host_overlay_enabled() -> bool:
    return os.environ.get("DESKSURF_HOST_OVERLAY") == "1"


def set_sink(sink: Callable[[dict[str, object]], None] | None) -> None:
    global _sink
    with _lock:
        _sink = sink


def _current_sink() -> Callable[[dict[str, object]], None] | None:
    if not host_overlay_enabled():
        return None
    with _lock:
        return _sink


def _clip_text(value: str) -> str:
    return value if len(value) <= _MAX_TEXT else value[: _MAX_TEXT - 1] + "\u2026"


def _clip_points(points: list[tuple[int, int]]) -> list[list[int]]:
    if len(points) <= _MAX_POINTS:
        return [[int(x), int(y)] for x, y in points]
    step = (len(points) - 1) / (_MAX_POINTS - 1)
    return [[int(points[round(i * step)][0]), int(points[round(i * step)][1])] for i in range(_MAX_POINTS)]


def _backdrop_luma(native: Any) -> list[int] | None:
    sample = getattr(native, "backdrop_luma", None)
    if not callable(sample):
        return None
    try:
        grid = sample(_LUMA_COLS, _LUMA_ROWS)
    except RuntimeError:
        return None
    return list(grid) if grid else None


def text(
    native: Any,
    value: str,
    ms: int,
    *,
    x: int | None = None,
    y: int | None = None,
    anchor: str | None = None,
    kind: str | None = None,
    color: str | None = None,
) -> None:
    if not value:
        return
    sink = _current_sink()
    if sink is not None:
        payload: dict[str, object] = {"action": "text", "text": _clip_text(value), "ms": int(ms)}
        if x is not None and y is not None:
            payload["x"] = int(x)
            payload["y"] = int(y)
        if anchor is not None:
            payload["anchor"] = anchor
        if kind is not None:
            payload["kind"] = kind
        if color is not None:
            payload["color"] = color
        elif (kind or "").strip().lower() in _TEXT_KINDS:
            luma = _backdrop_luma(native)
            if luma is not None:
                payload["luma"] = luma
        sink(payload)
        return

    kwargs: dict[str, object] = {}
    if x is not None:
        kwargs["x"] = x
    if y is not None:
        kwargs["y"] = y
    if anchor is not None:
        kwargs["anchor"] = anchor
    if kind is not None:
        kwargs["kind"] = kind
    if color is not None:
        kwargs["color"] = color
    native.overlay_text(value, ms, **kwargs)


def mark(
    native: Any,
    shape: str,
    points: list[tuple[int, int]],
    ms: int,
    *,
    color: str | None = None,
    label: str | None = None,
    anchor: str | None = None,
    _pass_color: bool = False,
    _pass_label: bool = False,
    _pass_anchor: bool = False,
) -> None:
    sink = _current_sink()
    if sink is not None:
        payload: dict[str, object] = {
            "action": "mark",
            "shape": shape,
            "points": _clip_points(points),
            "ms": int(ms),
        }
        if color is not None:
            payload["color"] = color
        if label is not None and label.strip():
            payload["label"] = _clip_text(label)
            if color is None:
                luma = _backdrop_luma(native)
                if luma is not None:
                    payload["luma"] = luma
        if anchor is not None:
            payload["anchor"] = anchor
        sink(payload)
        return

    kwargs: dict[str, object] = {}
    if color is not None or _pass_color:
        kwargs["color"] = color
    if label is not None or _pass_label:
        kwargs["label"] = label
    if anchor is not None or _pass_anchor:
        kwargs["anchor"] = anchor
    native.overlay_mark(shape, points, ms, **kwargs)


def clear_marks(native: Any) -> None:
    sink = _current_sink()
    if sink is not None:
        sink({"action": "clear_marks"})
        return
    fn = getattr(native, "overlay_clear_marks", None)
    if callable(fn):
        fn()


def clear(native: Any) -> None:
    sink = _current_sink()
    if sink is not None:
        sink({"action": "clear"})
        return
    fn = getattr(native, "overlay_clear", None)
    if callable(fn):
        fn()
