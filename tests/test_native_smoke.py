import ctypes
import ctypes.wintypes
import io
import statistics
import subprocess
import time
import tkinter as tk
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import pytest
from desksurf import _native
from PIL import Image


@pytest.fixture(scope="module")
def tk_app() -> Iterator[tk.Tk]:
    # One interpreter for every test: starting a second one in the same process fails now and then.
    app = tk.Tk()
    app.withdraw()
    yield app
    app.destroy()


@pytest.fixture
def window(tk_app: tk.Tk) -> Iterator[tk.Toplevel]:
    """A borderless window above all others, hidden until the test shows it."""
    top = tk.Toplevel(tk_app)
    top.withdraw()
    top.overrideredirect(True)
    top.attributes("-topmost", True)
    yield top
    top.destroy()
    tk_app.update()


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
def test_find_element_manual() -> None:
    proc = subprocess.Popen("notepad")
    try:
        time.sleep(1)
        result = _native.run_tool("find_element", {"name": "File"}, _native.capture_frame())
    finally:
        proc.kill()
    hits = result["elements"]
    assert isinstance(hits, list) and any("MenuItem" in hit["role"] or "Button" in hit["role"] for hit in hits)
    assert all(0 <= hit["x"] <= 1000 and 0 <= hit["y"] <= 1000 for hit in hits)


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


def test_await_screen_is_bounded_on_a_still_screen() -> None:
    _native.start()
    time.sleep(0.5)
    base = _native.capture_frame()
    started = time.perf_counter()
    frame, changed = _native.await_screen(_native.now_ms(), base, 200, 300)
    assert time.perf_counter() - started < 0.3 + 0.5 + 0.2
    assert frame.seq >= base.seq
    assert changed == (frame.changed_cells(base) > 6)


def test_await_screen_is_bounded_when_capture_has_to_restart() -> None:
    _native.start()
    base = _native.capture_frame()
    _native.stop()
    started = time.perf_counter()
    try:
        frame, _ = _native.await_screen(_native.now_ms(), base, 200, 300)
        assert frame.seq > base.seq and frame.geometry != base.geometry
    except RuntimeError as error:  # a slow restart may not have a frame yet, and must say so in time
        assert "no frame received" in str(error)
    assert time.perf_counter() - started < 0.3 + 0.5 + 1.0  # up to a second to start the capture itself


def _shade_at(frame: _native.Frame, x: int, y: int) -> int:
    scale = frame.width / frame.screen_width
    shade = Image.open(io.BytesIO(frame.jpeg)).convert("L").getpixel((round(x * scale), round(y * scale)))
    assert isinstance(shade, int)  # a greyscale image yields one value
    return shade


def test_await_screen_returns_the_screen_after_a_change(window: tk.Toplevel) -> None:
    _native.start()
    time.sleep(0.3)
    left, top, size = 200, 200, 600
    centre = (left + size // 2, top + size // 2)
    # Changes are measured in brightness, so the window must contrast with whatever the desktop shows there.
    is_dark = _shade_at(_native.capture_frame(), *centre) < 128
    window.geometry(f"{size}x{size}+{left}+{top}")
    window.configure(bg="#ffffff" if is_dark else "#000000")
    window.update()
    before = _native.capture_frame()
    sent = _native.now_ms()
    with ThreadPoolExecutor(1) as pool:
        waiting = pool.submit(_native.await_screen, sent, before, 200, 3000)
        window.deiconify()
        while not waiting.done():
            window.update()
            time.sleep(0.005)
    after, changed = waiting.result()
    assert changed is True
    assert after.composed_ms > sent
    assert after.screen_width == before.screen_width
    shade = _shade_at(after, *centre)
    assert shade > 235 if is_dark else shade < 20


def test_await_screen_waits_longer_only_while_nothing_has_changed(window: tk.Toplevel) -> None:
    _native.start()
    time.sleep(0.3)
    left, top, size = 200, 200, 600
    is_dark = _shade_at(_native.capture_frame(), left + size // 2, top + size // 2) < 128
    window.geometry(f"{size}x{size}+{left}+{top}")
    window.configure(bg="#ffffff" if is_dark else "#000000")
    window.update()
    before = _native.capture_frame()
    started = time.perf_counter()
    with ThreadPoolExecutor(1) as pool:
        waiting = pool.submit(_native.await_screen, _native.now_ms(), before, 200, 200, 4000)
        time.sleep(0.8)  # well after the time limit
        window.deiconify()
        while not waiting.done():
            window.update()
            time.sleep(0.005)
    assert waiting.result()[1] is True
    assert time.perf_counter() - started < 3.0  # the reaction ends the wait, not the end of the extra time


@pytest.mark.manual
def test_capture_lag_is_under_150_ms(window: tk.Toplevel) -> None:
    # From a window changing colour to await_screen handing over a frame that shows it.
    # Measured 2026-12-24 at 3840x2400, before frames were shrunk on the GPU: about 300 ms.
    # Needs an idle GPU: one that another app keeps busy delays both the compositor and the readback.
    _native.start()
    window.geometry("600x600+200+200")
    window.deiconify()
    lags_ms: list[float] = []
    with ThreadPoolExecutor(1) as pool:
        for flip in range(11):
            window.configure(bg="#ffffff" if flip % 2 else "#000000")
            still = time.perf_counter() + 0.6
            while time.perf_counter() < still:
                window.update()
                time.sleep(0.005)
            before = _native.capture_frame()
            sent, started = _native.now_ms(), time.perf_counter()
            waiting = pool.submit(_native.await_screen, sent, before, 0, 2000)
            window.configure(bg="#000000" if flip % 2 else "#ffffff")
            while not waiting.done():
                window.update()
                time.sleep(0.001)
            assert waiting.result()[1], "the change never showed"
            lags_ms.append((time.perf_counter() - started) * 1000)
    print("capture lag ms:", sorted(round(lag) for lag in lags_ms))
    assert statistics.median(lags_ms) < 150


def test_list_windows_reports_exactly_one_window_in_front() -> None:
    _native.start()
    windows = _native.list_windows()
    assert sum(in_front for *_, in_front in windows) <= 1
    handle, title = _native.window_in_front()
    assert handle == 0 or any(h == handle for h, *_ in windows) or title == ""


def test_waiting_for_a_new_window_ignores_the_old_one_and_gives_up() -> None:
    handle, _ = _native.window_in_front()
    started = time.perf_counter()
    title = _native.wait_for_new_window(handle, 200)
    # The window in front does not count as new; None unless the user happened to switch windows meanwhile.
    assert title is None or _native.window_in_front()[0] != handle
    assert time.perf_counter() - started < 0.5


def test_closing_a_window_leaves_the_other_window_of_the_app_open(tk_app: tk.Tk) -> None:
    _native.start()
    _native.reset_gate()
    names = ("DeskSurf close test 1", "DeskSurf close test 2", "DeskSurf close test 3")
    windows = [tk.Toplevel(tk_app) for _ in names]
    for name, top in zip(names, windows):
        top.title(name)
        top.geometry("300x80+400+300")
    windows[2].protocol("WM_DELETE_WINDOW", lambda: None)  # like an app asking to save

    def close(name: str) -> bool:
        tk_app.update()
        handle = next(handle for handle, _, title, *_ in _native.list_windows() if title == name)
        with ThreadPoolExecutor(1) as pool:
            closing = pool.submit(_native.close_window, handle)
            while not closing.done():
                tk_app.update()
                time.sleep(0.005)
        return closing.result()

    assert close(names[0]) is True
    assert close(names[2]) is False
    tk_app.update()
    assert [title for _, _, title, *_ in _native.list_windows() if title in names[:2]] == [names[1]]
    for top in windows[1:]:
        top.destroy()
    tk_app.update()


@pytest.mark.parametrize("frozen_s", [0.0, 0.9], ids=["quick app", "slow app"])
def test_replacing_text_leaves_only_the_new_text(window: tk.Toplevel, frozen_s: float) -> None:
    _native.start()
    _native.reset_gate()
    window.overrideredirect(False)  # only a normal window can take the keyboard
    window.title("DeskSurf paste test")
    entry = tk.Entry(window)
    entry.insert(0, "old text")
    entry.pack()
    window.geometry("300x80+400+300")
    window.deiconify()
    window.update()
    _native.click(entry.winfo_rootx() + entry.winfo_width() // 2, entry.winfo_rooty() + entry.winfo_height() // 2)
    deadline = time.monotonic() + 1.0
    while time.monotonic() < deadline and window.focus_get() is not entry:
        window.update()
    # Never paste anywhere else: the keys go to whatever is in front.
    assert _native.window_in_front()[1] == "DeskSurf paste test" and window.focus_get() is entry
    _native.paste_text("new text", True)
    time.sleep(frozen_s)  # an app too busy to read the clipboard yet must still find the new text there
    deadline = time.monotonic() + 1.0
    while time.monotonic() < deadline and entry.get() != "new text":
        window.update()
    assert entry.get() == "new text"


def test_bad_arguments_run_nothing() -> None:
    _native.start()
    _native.reset_gate()
    frame = _native.capture_frame()
    assert _native.run_tool("click", {"x": "left", "y": 5}, frame) == {
        "error": "bad_arguments", "detail": "x: expected a number",
    }
    assert _native.run_tool("click", {"y": 5}, frame)["error"] == "bad_arguments"
    assert _native.run_tool("click", {"x": "12", "y": 5.0}, None) == {"error": "no_frame"}
    assert _native.run_tool("nope", {}, frame) == {"error": "unknown_tool"}


def test_wait_is_interrupted_by_cancel() -> None:
    _native.start()
    frame = _native.capture_frame()
    started = time.perf_counter()
    with ThreadPoolExecutor(1) as pool:
        waiting = pool.submit(_native.run_tool, "wait", {"seconds": 5}, frame)
        time.sleep(0.2)
        _native.cancel_tool()
        result = waiting.result()
    # A desktop that happens to move ends the wait before it can be cancelled.
    assert result in ({"screen_changed": False, "interrupted": "replaced by a newer action"}, {"screen_changed": True})
    assert time.perf_counter() - started < 1.0


def test_raycast_is_unavailable_until_configured() -> None:
    _native.configure_tools(True, None)
    assert _native.run_tool("raycast", {"query": "x"}, None) == {"error": "unavailable", "detail": "Raycast is not installed"}


def test_launch_app_reports_an_app_it_cannot_find(tk_app: tk.Tk) -> None:
    with ThreadPoolExecutor(1) as pool:
        loading = pool.submit(_native.load_start_apps)
        while not loading.done():
            tk_app.update()  # Get-StartApps waits for every window on the desktop, so this one has to answer
            time.sleep(0.005)
    names = loading.result()
    assert names and all(names)
    assert _native.run_tool("launch_app", {"name": "zzzz-nope"}, None) == {"error": "not_found"}
    raycast, everything_cli, everything_app = _native.tool_setup()
    assert isinstance(raycast, bool) and isinstance(everything_app, bool)
    assert everything_cli is None or everything_cli.lower().endswith("es.exe")


def test_powershell_runs_and_reports_exit_codes() -> None:
    _native.start()
    _native.configure_tools(True, None)
    assert _native.run_tool("run_powershell", {"command": "Write-Output 'héllo'"}, None) == {
        "exit_code": 0, "output": "héllo", "errors": "",
    }
    bad = _native.run_tool("run_powershell", {"command": "Get-Item C:\\nope-nope"}, None)
    assert bad["exit_code"] == 1 and bad["errors"]
    assert _native.run_tool("run_powershell", {"command": "Start-Process x -Verb RunAs"}, None)["error"] == "refused"


def test_taking_control_back_stops_a_running_command() -> None:
    _native.start()
    _native.set_agent_control(True)
    _native.warm_shell()
    try:
        with ThreadPoolExecutor(1) as pool:
            running = pool.submit(_native.run_tool, "run_powershell", {"command": "Start-Sleep 20"}, None)
            time.sleep(0.5)  # long enough to have been sent; the test holds either way
            started = time.perf_counter()
            _native.set_agent_control(False)
            _native.stop_shell()
            result = running.result()
        assert result == {"error": "blocked", "reason": "user_control"}
        assert time.perf_counter() - started < 2.0
    finally:
        _native.set_agent_control(True)


def test_click_lands_where_the_model_points(window: tk.Toplevel) -> None:
    # Full path on the real display: a 0-1000 point -> screen pixels -> SendInput -> a window of our own.
    _native.start()
    _native.reset_gate()
    frame = _native.capture_frame()
    sx, sy = frame.screen_left + frame.screen_width // 2, frame.screen_top + frame.screen_height // 2
    window.geometry(f"400x300+{sx - 200}+{sy - 150}")
    hits: list[tuple[int, int]] = []
    window.bind("<Button-1>", lambda e: hits.append((e.x_root, e.y_root)))
    window.deiconify()
    deadline = time.monotonic() + 0.5
    while time.monotonic() < deadline:
        window.update()
    assert _native.run_tool("click", {"x": 500, "y": 500}, frame) == {"ok": True}
    deadline = time.monotonic() + 1.0
    while time.monotonic() < deadline and not hits:
        window.update()
    assert hits, f"click at {(sx, sy)} never reached the window"
    hx, hy = hits[0]
    assert abs(hx - sx) <= 2 and abs(hy - sy) <= 2, (hits[0], (sx, sy))
