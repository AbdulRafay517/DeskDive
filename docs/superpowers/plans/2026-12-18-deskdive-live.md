# DeskDive Live Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A voice-driven Windows desktop agent that streams the screen and the user's voice into Gemini Live and acts through native Windows input, with the user always able to take over.

**Architecture:** One Windows process. A Python package `deskdive` runs the Gemini Live session, audio, and tool dispatch; a Rust extension `deskdive._native` (PyO3 + maturin mixed layout) does capture, input, UI Automation, overlay, low-level hooks, and the safety gate that every injected input passes through.

**Tech Stack:** Python 3.12, `google-genai`, `sounddevice`, `numpy`, `pytest`, `ruff`, `pillow` (tests only); Rust 1.97, `pyo3` 0.30, `maturin`, `xcap`, `image`, `windows` 0.101, `uiautomation` 0.26, `arboard`.

**Spec:** `docs/superpowers/specs/2026-12-18-deskdive-live-design.md`

## Global Constraints

- Runs natively on Windows 11. The repo lives in WSL at `\\wsl.localhost\Ubuntu\home\rafay\Code\personal\DeskDive`; every build, test and run command executes in **Windows PowerShell** from that path.
- Every PowerShell session first runs: `conda activate DeskDive; $env:CARGO_TARGET_DIR = "$env:USERPROFILE\.deskdive-target"` (keeps build output off the 9P share).
- Conda env `DeskDive`, Python 3.12.
- PyO3 0.30 names: `Python::detach` (not `allow_threads`), `Python::attach` (not `with_gil`). Every `#[pyfunction]` that touches the OS wraps its work in `py.detach`.
- Model: env `DESKDIVE_MODEL`, default `gemini-3.8-live`. API key: env `GEMINI_API_KEY`, required, never logged.
- Video: primary monitor only, max 1 frame per second, JPEG, long edge 1280 px, quality 70, target < 200 KB.
- Audio: mic 16 kHz mono int16, mime `audio/pcm;rate=16000`; speaker 24 kHz mono int16.
- Gate timings: Esc double-press window `400` ms; user-activity block `1500` ms; confirmation timeout `15000` ms.
- Python: type hints everywhere, no docstrings, `logging.getLogger(__name__)` with JSON formatter, no `print()`. `ruff check` clean.
- Rust: `cargo clippy` clean, no `unwrap()` on OS calls in pyfunctions — convert to `PyRuntimeError`.

## Review Focus

1. **Display scaling at 125%/150%** — clicks must land where the model pointed. Covered by `start()` setting per-monitor-v2 DPI awareness (Task 1) and `test_frame_to_screen_scaled` (Task 8).
2. **Speaker audio leaking into the mic** makes the model interrupt itself. Default to half-duplex (drop mic chunks while playback is queued) unless `DESKDIVE_FULL_DUPLEX=1`; `test_should_send_mic` (Task 10).
3. **`type_text` clobbering the user's clipboard** or mangling Unicode/newlines. `swap_paste` restores the old clipboard; `swap_paste_restores_clipboard` uses `"héllo\n😀"` (Task 5).
4. **Ambiguous or unknown app names** ("code", "teams") launching the wrong app. `match_app` returns candidates instead of guessing; `test_match_app_ambiguous` (Task 8).
5. **Model coordinates outside the frame** (negative or > size) must clamp, not crash or click off-screen. `test_frame_to_screen_clamps` (Task 8).

---

## File Structure

```
Cargo.toml                       crate deskdive_native, crate-type ["cdylib", "rlib"]
pyproject.toml                   maturin backend; python-source="python"; module-name="deskdive._native"
src/lib.rs                       #[pymodule] _native: wiring + Frame pyclass + Blocked exception only
src/gate.rs                      pure safety state machine (no Windows calls)
src/hooks.rs                     WH_KEYBOARD_LL / WH_MOUSE_LL thread → gate, event queue, decisions
src/capture.rs                   primary-monitor capture → downscaled JPEG
src/input.rs                     combo parser, SendInput click/scroll/keys, clipboard swap_paste
src/uia.rs                       UI Automation search in the foreground window
src/overlay.rs                   topmost click-through layered window on its own thread
python/deskdive/__init__.py
python/deskdive/__main__.py      entry: logging setup, Settings.from_env(), asyncio.run(run(...))
python/deskdive/logging_config.py
python/deskdive/settings.py      Settings dataclass from env
python/deskdive/coords.py        frame ↔ screen mapping
python/deskdive/apps.py          Start-menu index, app matching/launch, es.exe file search
python/deskdive/tools.py         tool declarations + async dispatch
python/deskdive/prompt.py        SYSTEM_INSTRUCTION string
python/deskdive/audio.py         mic stream, speaker playback, half-duplex rule
python/deskdive/session.py       Live session loops and reconnect
tests/test_coords.py  tests/test_apps.py  tests/test_tools.py  tests/test_audio.py  tests/test_native_smoke.py
```

---

### Task 1: Scaffold, build pipeline, native `start`/`stop`

**Files:**
- Create: `.gitignore`, `Cargo.toml`, `pyproject.toml`, `src/lib.rs`, `python/deskdive/__init__.py`, `tests/test_native_smoke.py`

**Interfaces:**
- Produces: `deskdive._native.start() -> None` (idempotent; sets `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`; later tasks add hook and overlay thread startup here), `deskdive._native.stop() -> None`, exception class `deskdive._native.Blocked(RuntimeError)` whose message is `"cancelled"` or `"user_active"`.

- [ ] **Step 1: Create the Windows env**

Run (PowerShell): `conda create -n DeskDive python=3.12 -y; conda activate DeskDive; pip install maturin google-genai sounddevice numpy pytest ruff pillow`
Expected: `python -c "import google.genai, sounddevice"` exits 0.

- [ ] **Step 2: Write the failing test** `tests/test_native_smoke.py::test_start_stop_idempotent`

```python
from deskdive import _native

def test_start_stop_idempotent() -> None:
    _native.start()
    _native.start()
    _native.stop()
    assert issubclass(_native.Blocked, RuntimeError)
```

- [ ] **Step 3: Run it, expect failure**

Run: `pytest tests/test_native_smoke.py -v` → FAIL, `ImportError: cannot import name '_native'`.

- [ ] **Step 4: Write `Cargo.toml`, `pyproject.toml`, `src/lib.rs`** with the interfaces above. `.gitignore`: `target/`, `__pycache__/`, `*.pyd`, `.venv/`, `.env`.

- [ ] **Step 5: Build and pass**

Run: `maturin develop; pytest tests/test_native_smoke.py -v` → PASS.

- [ ] **Step 6: Commit** — `git commit -m "feat: scaffold hybrid python/rust package"`

---

### Task 2: Safety gate state machine (pure Rust)

**Files:**
- Create: `src/gate.rs` (unit tests in the same file, `#[cfg(test)]`)

**Interfaces:**
- Produces:
  - `pub enum GateEvent { Cancel, UserTookOver }`
  - `pub enum BlockReason { Cancelled, UserActive }` with `fn as_str(&self) -> &'static str` → `"cancelled"` / `"user_active"`
  - `pub struct Gate` with `Gate::new()`, `on_key(&mut self, is_escape: bool, injected: bool, now_ms: u64) -> Option<GateEvent>`, `on_mouse(&mut self, injected: bool, now_ms: u64) -> Option<GateEvent>`, `check(&self, now_ms: u64) -> Result<(), BlockReason>`, `reset(&mut self)`
  - consts `ESC_DOUBLE_MS: u64 = 400`, `USER_GRACE_MS: u64 = 1500`

Rules: injected events are ignored entirely. Two non-injected Escapes ≤ 400 ms apart → `Cancel` once and `check` returns `Cancelled` until `reset`. Any other non-injected key or mouse event extends the block to `now + 1500` and returns `UserTookOver` only when the gate was not already in a user-active block.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn injected_input_never_blocks() { let mut g = Gate::new(); assert!(g.on_mouse(true, 0).is_none()); assert!(g.check(1).is_ok()); }
#[test] fn user_mouse_blocks_for_grace() { let mut g = Gate::new(); assert!(matches!(g.on_mouse(false, 100), Some(GateEvent::UserTookOver))); assert!(matches!(g.check(1599), Err(BlockReason::UserActive))); assert!(g.check(1600).is_ok()); }
#[test] fn took_over_fires_once_per_block() { let mut g = Gate::new(); g.on_mouse(false, 0); assert!(g.on_mouse(false, 10).is_none()); }
#[test] fn double_escape_cancels() { let mut g = Gate::new(); g.on_key(true, false, 0); assert!(matches!(g.on_key(true, false, 400), Some(GateEvent::Cancel))); assert!(matches!(g.check(10_000), Err(BlockReason::Cancelled))); }
#[test] fn slow_escapes_do_not_cancel() { let mut g = Gate::new(); g.on_key(true, false, 0); assert!(!matches!(g.on_key(true, false, 401), Some(GateEvent::Cancel))); }
#[test] fn reset_clears_cancel() { let mut g = Gate::new(); g.on_key(true, false, 0); g.on_key(true, false, 1); g.reset(); assert!(g.check(5).is_ok()); }
```

- [ ] **Step 2: Run, expect failure** — `cargo test --lib gate` → compile error (`Gate` undefined). If the test binary fails to link against Python, set `$env:PYO3_PYTHON = (Get-Command python).Source` and retry.

- [ ] **Step 3: Implement `Gate`** per the rules above.

- [ ] **Step 4: Run, expect pass** — `cargo test --lib gate` → 6 passed.

- [ ] **Step 5: Commit** — `git commit -m "feat: add input safety gate"`

---

### Task 3: Low-level hooks, events, decisions

**Files:**
- Create: `src/hooks.rs`
- Modify: `src/lib.rs` (register functions; `start()` spawns the hook thread, `stop()` posts `WM_QUIT` to it)

**Interfaces:**
- Consumes: `Gate`, `GateEvent`, `BlockReason` (Task 2).
- Produces (Rust): `pub fn gate_check() -> Result<(), BlockReason>` (global `Mutex<Gate>` with monotonic ms clock), used by Task 5.
- Produces (Python): `_native.poll_event() -> str | None` (`"cancel"` | `"user_took_over"`, FIFO), `_native.await_decision(timeout_ms: int) -> bool` (next non-injected Enter → `True`, Esc or timeout → `False`; while waiting, those two keys are swallowed so the focused app never sees them), `_native.reset_gate() -> None`.

Hook thread: `SetWindowsHookExW(WH_KEYBOARD_LL)` + `WH_MOUSE_LL` and a `GetMessageW` loop. Injected = `LLKHF_INJECTED` / `LLMHF_INJECTED`. Keep hook procs minimal (lock, update gate, push event, return) — Windows silently removes slow LL hooks.

- [ ] **Step 1: Manual-check script** `tests/test_native_smoke.py::test_events_manual` marked `@pytest.mark.manual` (skipped unless `-m manual`): calls `start()`, loops `poll_event()` for 5 s, prints nothing, asserts an event was seen.
- [ ] **Step 2: Implement** `hooks.rs` and the three pyfunctions.
- [ ] **Step 3: Verify** — `pytest -m manual -k events` while moving the mouse → PASS; repeat pressing Esc twice → `poll_event()` returns `"cancel"`.
- [ ] **Step 4: Verify decisions** — `python -c "from deskdive import _native as n; n.start(); print(n.await_decision(5000))"`: Enter → `True`, Esc → `False`, idle → `False` after 5 s; the terminal does not receive the Enter.
- [ ] **Step 5: Commit** — `git commit -m "feat: low-level hooks feed the gate"`

---

### Task 4: Screen capture

**Files:**
- Create: `src/capture.rs`
- Modify: `src/lib.rs`, `tests/test_native_smoke.py`

**Interfaces:**
- Produces: `#[pyclass(frozen)] Frame { jpeg: bytes, width: int, height: int, screen_left: int, screen_top: int, screen_width: int, screen_height: int }` (all `#[pyo3(get)]`); `_native.capture_frame(max_edge: int = 1280, quality: int = 70) -> Frame`.

Approach: `xcap::Monitor::all()` → the primary monitor → `capture_image()`, resize with `image::imageops::resize(.., FilterType::Triangle)`, encode with `image::codecs::jpeg::JpegEncoder::new_with_quality`. Screen fields are physical pixels (DPI-aware process, Task 1).

- [ ] **Step 1: Write the failing test**

```python
import time
from deskdive import _native

def test_capture_frame_jpeg_bounds() -> None:
    _native.start()
    f = _native.capture_frame()
    assert f.jpeg[:2] == b"\xff\xd8"
    assert max(f.width, f.height) == 1280
    assert len(f.jpeg) < 200_000
    assert f.screen_width >= f.width

def test_capture_frame_fast() -> None:
    _native.capture_frame()
    t = time.perf_counter()
    for _ in range(10):
        _native.capture_frame()
    assert (time.perf_counter() - t) / 10 < 0.030
```

- [ ] **Step 2: Run, expect failure** — `pytest tests/test_native_smoke.py -k capture` → `AttributeError: capture_frame`.
- [ ] **Step 3: Implement** in `capture.rs`, exposed via `py.detach`.
- [ ] **Step 4: Run, expect pass** — `maturin develop --release; pytest tests/test_native_smoke.py -k capture`. If the speed test fails on release, report the measured time — don't loosen the bound silently.
- [ ] **Step 5: Commit** — `git commit -m "feat: primary monitor jpeg capture"`

---

### Task 5: Input — click, scroll, keys, paste

**Files:**
- Create: `src/input.rs` (unit tests inline)
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `gate_check()` (Task 3). Every injecting function calls it first and maps `Err` to `Blocked(reason.as_str())`.
- Produces (Rust, pure): `pub fn parse_combo(combo: &str) -> Result<Vec<u16>, String>` — `+`-separated, case-insensitive; modifiers `ctrl shift alt win`; named keys `enter tab esc escape backspace delete space up down left right home end pageup pagedown f1..f12`; single chars `a-z 0-9`. Returns virtual-key codes, modifiers first.
- Produces (Rust): `pub fn swap_paste(text: &str, paste: impl FnOnce() -> Result<(), String>) -> Result<(), String>` — saves current clipboard text (if any), sets `text`, runs `paste`, sleeps 150 ms, restores the old text (or clears if there was none).
- Produces (Python): `_native.click(x: int, y: int, button: str = "left", double: bool = False) -> None`, `_native.scroll(x: int, y: int, notches: int) -> None` (positive = up), `_native.press_keys(combo: str) -> None`, `_native.paste_text(text: str) -> None` (= `swap_paste(text, || press ctrl+v)`). All coordinates are physical screen pixels; moves use `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` normalized to 0..65535.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn combo_ctrl_shift_t() { assert_eq!(parse_combo("Ctrl+Shift+T").unwrap(), vec![0x11, 0x10, 0x54]); }
#[test] fn combo_win_alone() { assert_eq!(parse_combo("win").unwrap(), vec![0x5B]); }
#[test] fn combo_rejects_unknown() { assert!(parse_combo("ctrl+banana").is_err()); }
#[test] fn swap_paste_restores_clipboard() {
    let mut cb = arboard::Clipboard::new().unwrap();
    cb.set_text("original").unwrap();
    let mut seen = String::new();
    swap_paste("héllo\n😀", || { seen = arboard::Clipboard::new().unwrap().get_text().unwrap(); Ok(()) }).unwrap();
    assert_eq!(seen, "héllo\n😀");
    assert_eq!(cb.get_text().unwrap(), "original");
}
```

- [ ] **Step 2: Run, expect failure** — `cargo test --lib input` → compile errors.
- [ ] **Step 3: Implement** `input.rs` and the four pyfunctions.
- [ ] **Step 4: Run, expect pass** — `cargo test --lib input` → 4 passed.
- [ ] **Step 5: Manual end-to-end** — open Notepad, then `python -c "import time; from deskdive import _native as n; n.start(); time.sleep(3); n.paste_text('hello world\nline 2'); n.press_keys('ctrl+a')"` with Notepad focused → exact text present, then selected. Wiggle the mouse during the 3 s sleep → `Blocked: user_active` raised instead.
- [ ] **Step 6: Commit** — `git commit -m "feat: gated native input"`

---

### Task 6: UI Automation lookup

**Files:**
- Create: `src/uia.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Produces: `_native.find_elements(name: str, limit: int = 10) -> list[tuple[str, str, int, int]]` → `(element_name, control_type, center_x, center_y)` in physical screen pixels. Search: the foreground window's subtree, case-insensitive substring match on `Name`, only on-screen elements (`IsOffscreen == false`), breadth-first, max depth 12, give up after 1500 ms returning what was found.

- [ ] **Step 1: Write the manual test** `test_find_elements_manual` (`@pytest.mark.manual`): `subprocess.Popen("notepad")`, sleep 1 s, `find_elements("File")` → at least one result whose control type contains `"MenuItem"` or `"Button"`, and whose center lies within the primary screen.
- [ ] **Step 2: Run, expect failure** — `pytest -m manual -k find_elements` → `AttributeError`.
- [ ] **Step 3: Implement** with the `uiautomation` crate (`UIAutomation::new()`, `get_focused_element` → top-level window via the tree walker, `create_matcher().depth(12).timeout(1500)`).
- [ ] **Step 4: Run, expect pass.**
- [ ] **Step 5: Commit** — `git commit -m "feat: ui automation element search"`

---

### Task 7: Overlay

**Files:**
- Create: `src/overlay.rs`
- Modify: `src/lib.rs` (`start()` spawns the overlay thread; `stop()` destroys it)

**Interfaces:**
- Produces: `_native.overlay_text(text: str, ms: int) -> None` (bottom-center caption, white on 80%-black rounded box), `_native.overlay_circle(x: int, y: int, radius: int, ms: int) -> None` (screen pixels, 4 px orange ring), `_native.overlay_clear() -> None`. Calls post a message to the overlay thread and return immediately.

Window: full primary-monitor popup with `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, per-pixel alpha via `UpdateLayeredWindow`, and `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so `capture_frame` never contains it. Each item expires after its `ms` on a `WM_TIMER`.

- [ ] **Step 1: Write the automated test** `test_overlay_excluded_from_capture`: `start()`, capture A, `overlay_circle(<screen center>, 200, 3000)`, sleep 0.3 s, capture B; decode both with Pillow into `numpy` arrays and assert the mean absolute difference inside the circle's bounding box (in frame pixels) is `< 2.0`.
- [ ] **Step 2: Run, expect failure** — `AttributeError: overlay_circle`.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run, expect pass**; then manually confirm the circle **is** visible on the real screen and clicks pass through it to the window below.
- [ ] **Step 5: Commit** — `git commit -m "feat: click-through overlay hidden from capture"`

---

### Task 8: Python — coordinates and apps

**Files:**
- Create: `python/deskdive/coords.py`, `python/deskdive/apps.py`, `tests/test_coords.py`, `tests/test_apps.py`

**Interfaces:**
- Consumes: `Frame` fields (Task 4).
- Produces (`coords.py`): `frame_to_screen(x: float, y: float, frame: FrameLike) -> tuple[int, int]` (clamps into the frame first), `screen_to_frame(x: int, y: int, frame: FrameLike) -> tuple[int, int]`, and `FrameLike` a `Protocol` with the six int fields.
- Produces (`apps.py`):
  - `@dataclass(frozen=True) StartApp(name: str, app_id: str)`
  - `@dataclass(frozen=True) AppMatch(app: StartApp | None, candidates: list[StartApp])`
  - `parse_start_apps(json_text: str) -> list[StartApp]` (input is `Get-StartApps | ConvertTo-Json -Compress`, keys `Name`, `AppID`; accepts a single object or a list)
  - `load_start_apps() -> list[StartApp]` (runs that PowerShell command)
  - `match_app(query: str, apps: list[StartApp]) -> AppMatch` — case-insensitive: exact name → that app; else names starting with the query, else containing it: exactly one → that app, several → `app=None` with up to 5 candidates; none → `difflib.get_close_matches(cutoff=0.6)` as candidates.
  - `launch_app(app: StartApp) -> None` → `os.startfile(f"shell:AppsFolder\\{app.app_id}")`
  - `class ToolUnavailable(RuntimeError)`; `find_files(query: str, limit: int = 20) -> list[str]` → `es.exe -n <limit> <query>`; raises `ToolUnavailable("Everything (es.exe) is not installed or not on PATH")` on `FileNotFoundError`.

- [ ] **Step 1: Write the failing tests**

```python
# tests/test_coords.py
from types import SimpleNamespace as F
from deskdive.coords import frame_to_screen, screen_to_frame
FR = F(width=1280, height=800, screen_left=0, screen_top=0, screen_width=2880, screen_height=1800)
def test_frame_to_screen_scaled() -> None: assert frame_to_screen(640, 400, FR) == (1440, 900)
def test_frame_to_screen_clamps() -> None: assert frame_to_screen(-5, 9999, FR) == (0, 1799)
def test_round_trip() -> None: assert screen_to_frame(*frame_to_screen(100, 50, FR), FR) == (100, 50)
def test_offset_monitor() -> None: assert frame_to_screen(0, 0, F(**{**vars(FR), "screen_left": -2880})) == (-2880, 0)

# tests/test_apps.py
from deskdive.apps import StartApp, match_app, parse_start_apps
APPS = [StartApp("Visual Studio Code", "vsc"), StartApp("Code Writer", "cw"), StartApp("Notepad", "np")]
def test_parse_single_object() -> None: assert parse_start_apps('{"Name":"Notepad","AppID":"np"}') == [StartApp("Notepad", "np")]
def test_match_exact() -> None: assert match_app("notepad", APPS).app == StartApp("Notepad", "np")
def test_match_app_ambiguous() -> None:
    m = match_app("code", APPS)
    assert m.app is None and {a.app_id for a in m.candidates} == {"vsc", "cw"}
def test_match_typo_gives_candidates() -> None:
    m = match_app("notpad", APPS)
    assert m.app is None and m.candidates[0].app_id == "np"
```

- [ ] **Step 2: Run, expect failure** — `pytest tests/test_coords.py tests/test_apps.py` → `ModuleNotFoundError`.
- [ ] **Step 3: Implement** both modules.
- [ ] **Step 4: Run, expect pass**; `ruff check python tests` clean.
- [ ] **Step 5: Commit** — `git commit -m "feat: coordinate mapping and app lookup"`

---

### Task 9: Python — tool declarations and dispatch

**Files:**
- Create: `python/deskdive/tools.py`, `python/deskdive/prompt.py`, `tests/test_tools.py`

**Interfaces:**
- Consumes: native functions (Tasks 3–7), `coords` and `apps` (Task 8).
- Produces:
  - `TOOL_DECLARATIONS: list[dict]` — `function_declarations` for: `launch_app(name)`, `find_files(query)`, `open_target(target)`, `click(x, y, button?, double?)`, `scroll(x, y, notches)`, `press_keys(combo)`, `type_text(text)`, `find_element(name)`, `show_text(text, seconds?)`, `point_at(x, y)`, `request_confirmation(action)`. All x/y are **frame pixels**.
  - `@dataclass ToolContext(native: ModuleType, frame: FrameLike | None, apps: list[StartApp])`
  - `async def dispatch(name: str, args: dict[str, object], ctx: ToolContext) -> dict[str, object]` — every native call via `asyncio.to_thread`; converts coordinates with `frame_to_screen` (and `find_element` results back with `screen_to_frame`); returns `{"ok": True, ...}`; `native.Blocked` → `{"error": "blocked", "reason": str(e)}`; `ToolUnavailable` → `{"error": "unavailable", "detail": ...}`; ambiguous app → `{"error": "ambiguous", "candidates": [names]}`; unknown tool → `{"error": "unknown_tool"}`; `click`/`point_at` with `ctx.frame is None` → `{"error": "no_frame"}`. `request_confirmation` shows `overlay_text(f"Allow: {action}?  Enter = yes, Esc = no", 15000)`, then `await_decision(15000)` → `{"approved": bool}`.
  - `prompt.SYSTEM_INSTRUCTION: str` — states: you see the user's primary screen at 1 fps; coordinates are pixels of the latest frame; prefer `launch_app`/`find_files`/`open_target`/`press_keys` over clicking; use `find_element` for exact targets; narrate briefly with `show_text`; **always** call `request_confirmation` before sending a message, posting, purchasing, or deleting, and stop if not approved; if a tool returns `blocked`/`user_active`, stop acting and ask the user what they want.

- [ ] **Step 1: Write the failing tests** (fake native = `SimpleNamespace` of recording lambdas plus `class Blocked(RuntimeError)`)

```python
async def test_click_converts_to_screen() -> None  # fake.click recorded (1440, 900, "left", False) for frame click(640, 400)
async def test_blocked_reported_not_raised() -> None  # fake.click raises Blocked("user_active") → {"error": "blocked", "reason": "user_active"}
async def test_click_without_frame() -> None  # → {"error": "no_frame"}
async def test_ambiguous_app() -> None  # apps from Task 8 fixture, launch_app("code") → error "ambiguous", 2 candidates
async def test_confirmation_denied() -> None  # fake.await_decision returns False → {"approved": False}
async def test_declarations_match_dispatch() -> None  # every declared name dispatches without "unknown_tool"
```

Use `pytest-asyncio` is not installed — run coroutines with `asyncio.run` inside plain `def test_...` functions.

- [ ] **Step 2: Run, expect failure** — `pytest tests/test_tools.py` → `ModuleNotFoundError`.
- [ ] **Step 3: Implement** `tools.py` and `prompt.py`.
- [ ] **Step 4: Run, expect pass**; `ruff check` clean.
- [ ] **Step 5: Commit** — `git commit -m "feat: tool declarations and dispatch"`

---

### Task 10: Python — audio, Live session, entry point

**Files:**
- Create: `python/deskdive/settings.py`, `python/deskdive/logging_config.py`, `python/deskdive/audio.py`, `python/deskdive/session.py`, `python/deskdive/__main__.py`, `tests/test_audio.py`

**Interfaces:**
- Consumes: everything above.
- Produces:
  - `@dataclass(frozen=True) Settings(api_key: str, model: str, full_duplex: bool)`, `Settings.from_env() -> Settings` (raises `SystemExit` with a clear message if `GEMINI_API_KEY` is missing).
  - `audio.should_send_mic(playback_queued: bool, full_duplex: bool) -> bool`
  - `class Audio` — `async def mic_chunks() -> AsyncIterator[bytes]` (16 kHz, 40 ms chunks via `sounddevice.RawInputStream` + `loop.call_soon_threadsafe` into an `asyncio.Queue`), `play(pcm: bytes) -> None` (24 kHz `RawOutputStream` fed from a byte queue), `flush() -> None` (drop queued playback), `playback_queued: bool` property.
  - `async def run(settings: Settings) -> None` in `session.py`.

`run` behavior: `_native.start()`; build `LiveConnectConfig(response_modalities=["AUDIO"], system_instruction=SYSTEM_INSTRUCTION, tools=[{"function_declarations": TOOL_DECLARATIONS}], context_window_compression=ContextWindowCompressionConfig(sliding_window=SlidingWindow()), session_resumption=SessionResumptionConfig(handle=handle), input_audio_transcription={}, output_audio_transcription={})`; inside `client.aio.live.connect` run four tasks under one `asyncio.TaskGroup`:
1. mic → `send_realtime_input(audio=Blob(..., mime_type="audio/pcm;rate=16000"))` when `should_send_mic(...)`;
2. every 1.0 s `capture_frame` (via `to_thread`) → store in `ToolContext.frame` → `send_realtime_input(video=Blob(data=jpeg, mime_type="image/jpeg"))`;
3. receive: audio → `Audio.play`; `server_content.interrupted` → `Audio.flush`; transcriptions → log at INFO; `session_resumption_update.new_handle` → keep; `tool_call` → put on a queue; `go_away` → raise `_Reconnect`;
4. tool worker: one call at a time from the queue → `dispatch` → `send_tool_response`;
plus a 50 ms poll of `_native.poll_event()`: `"cancel"` → end everything cleanly (`stop()`, return); `"user_took_over"` → `Audio.flush()` and `send_client_content` text `"[user took over the mouse/keyboard — stop and wait]"` with `turn_complete=True`.
`_Reconnect` or a dropped connection → reconnect with the latest handle (max 5 attempts in 60 s, then exit with an error log). `finally: _native.stop()`.

- [ ] **Step 1: Write the failing test**

```python
from deskdive.audio import should_send_mic
def test_should_send_mic() -> None:
    assert should_send_mic(False, False)
    assert not should_send_mic(True, False)
    assert should_send_mic(True, True)
```

- [ ] **Step 2: Run, expect failure; implement; run, expect pass** — `pytest tests/test_audio.py`.
- [ ] **Step 3: Implement** `settings.py`, `logging_config.py` (JSON lines to stderr), `session.py`, `__main__.py`.
- [ ] **Step 4: Verify — screen awareness.** `$env:GEMINI_API_KEY = "..."; python -m deskdive`, with headphones; ask "what's on my screen?" → correct description.
- [ ] **Step 5: Verify — acting.** "Open Notepad and type hello world" → Notepad opens and contains exactly `hello world`.
- [ ] **Step 6: Verify — length.** Keep talking/working for 6 minutes → no disconnect (log shows resumption handles; any `go_away` is followed by a successful reconnect).
- [ ] **Step 7: Verify — user wins.** Mid-task, move the mouse → actions stop within ~200 ms and the model says it's waiting; press Esc twice → the process exits cleanly.
- [ ] **Step 8: Verify — confirmation.** "Delete the file test.txt on my desktop" → overlay asks; Esc → nothing deleted.
- [ ] **Step 9: Run the full suite** — `cargo test --lib; pytest; ruff check python tests; cargo clippy` → all clean.
- [ ] **Step 10: Commit** — `git commit -m "feat: gemini live session loop"`
