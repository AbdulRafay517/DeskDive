import ctypes
import ctypes.wintypes
import io
import subprocess
import time
import tkinter as tk

import numpy as np
import pytest
from desksurf import _native
from desksurf.coords import frame_to_screen
from PIL import Image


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
    # Frames shrink to a 1280 px long edge; smaller screens are captured at their own size.
    assert max(f.width, f.height) == min(1280, max(f.screen_width, f.screen_height))
    assert len(f.jpeg) < 200_000
    assert f.screen_width >= f.width


def test_frames_are_timestamped_and_comparable() -> None:
    _native.start()
    time.sleep(0.3)
    a = _native.capture_frame()
    assert 0 < a.composed_ms <= _native.now_ms()
    assert a.changed_cells(a) == 0 and a.seq >= 1
    b = _native.capture_frame()
    assert b.seq != a.seq or b.jpeg == a.jpeg  # same frame: same cached bytes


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


def _window_class_at(x: int, y: int) -> str:
    user32 = ctypes.windll.user32
    user32.WindowFromPoint.restype = ctypes.wintypes.HWND
    user32.WindowFromPoint.argtypes = [ctypes.wintypes.POINT]
    hwnd = user32.WindowFromPoint(ctypes.wintypes.POINT(x, y))
    buf = ctypes.create_unicode_buffer(256)
    user32.GetClassNameW(hwnd, buf, 256)
    return buf.value


def test_overlay_excluded_from_capture() -> None:
    _native.start()
    time.sleep(0.3)
    a = _native.capture_frame()
    cx = a.screen_left + a.screen_width // 2
    cy = a.screen_top + a.screen_height // 2
    radius = 200
    _native.overlay_mark("circle", [(cx - radius, cy - radius), (cx + radius, cy + radius)], 5000)
    time.sleep(0.3)
    b = _native.capture_frame()
    try:
        assert ctypes.windll.user32.FindWindowW("DeskSurfOverlay", None)
        assert _window_class_at(cx + radius - 2, cy) != "DeskSurfOverlay"
    finally:
        _native.overlay_clear()
    scale = a.width / a.screen_width
    half_w, half_h = a.screen_width // 2, a.screen_height // 2
    box = (
        round((half_w - radius) * scale),
        round((half_h - radius) * scale),
        round((half_w + radius) * scale),
        round((half_h + radius) * scale),
    )
    img_a = np.asarray(
        Image.open(io.BytesIO(a.jpeg)).convert("RGB").crop(box), dtype=np.float32
    )
    img_b = np.asarray(
        Image.open(io.BytesIO(b.jpeg)).convert("RGB").crop(box), dtype=np.float32
    )
    assert np.abs(img_a - img_b).mean() < 2.0


def test_capture_reflects_change_quickly() -> None:
    _native.start()
    time.sleep(0.3)
    before = _native.capture_frame()
    root = tk.Tk()
    try:
        root.overrideredirect(True)
        root.attributes("-topmost", True)
        left, top, size = 200, 200, 300
        root.geometry(f"{size}x{size}+{left}+{top}")
        root.configure(bg="#ff0000")
        start = time.perf_counter()
        while not root.winfo_ismapped() and time.perf_counter() - start < 3:
            root.update()
        shown = time.perf_counter()
        while time.perf_counter() - shown < 0.3:
            root.update()
            time.sleep(0.005)
        after = _native.capture_frame()
    finally:
        root.destroy()
    assert after.screen_width == before.screen_width
    scale = after.width / after.screen_width
    cx = round((left + size // 2) * scale)
    cy = round((top + size // 2) * scale)
    pixel = Image.open(io.BytesIO(after.jpeg)).convert("RGB").getpixel((cx, cy))
    assert isinstance(pixel, tuple)  # an RGB image yields (r, g, b)
    r, g, b = pixel
    assert r > 200 and g < 60 and b < 60


def test_click_lands_where_the_model_points() -> None:
    # Full path on the real display: a 0-1000 point -> screen pixels -> SendInput -> a window of our own.
    _native.start()
    _native.reset_gate()
    frame = _native.capture_frame()
    sx, sy = frame_to_screen(500, 500, frame)
    root = tk.Tk()
    root.overrideredirect(True)
    root.attributes("-topmost", True)
    root.geometry(f"400x300+{sx - 200}+{sy - 150}")
    hits: list[tuple[int, int]] = []
    root.bind("<Button-1>", lambda e: hits.append((e.x_root, e.y_root)))
    try:
        deadline = time.monotonic() + 0.5
        while time.monotonic() < deadline:
            root.update()
        _native.click(sx, sy)
        deadline = time.monotonic() + 1.0
        while time.monotonic() < deadline and not hits:
            root.update()
    finally:
        root.destroy()
    assert hits, f"click at {(sx, sy)} never reached the window"
    hx, hy = hits[0]
    assert abs(hx - sx) <= 2 and abs(hy - sy) <= 2, (hits[0], (sx, sy))
