# DeskDive Live — Design

## Problem

The first DeskDive used a screenshot → model → action → screenshot loop, served as MCP tools to
turn-based agents. OpenAI's Skydive ("Meet Skydive", 2026-12-14) shows the better shape: a
**continuous** video feed of the desktop and the user's voice stream straight into a realtime
model, which acts while it watches, draws on an overlay, and always yields to the user.

## Goal

A voice-driven Windows desktop agent with Skydive's architecture, built on Gemini Live.

## Architecture

One Windows process. Python owns the model; Rust owns the OS.

```
mic 16 kHz PCM ───────────────┐
primary-monitor JPEG, 1 fps ──┼─► Gemini Live (google-genai) ──tool calls──► tools.py ──► Rust native
                              │        └─ 24 kHz audio ──► speaker
Rust LL hooks: Esc Esc / user mouse+keys ──► gate (blocks injected input) + events to Python
```

- **Python package `deskdive`** — Live session (compression + resumption), mic/speaker,
  tool declarations and dispatch, app launch (`Get-StartApps`), file search (Everything `es.exe`).
- **Rust extension `deskdive._native`** (PyO3 + maturin, mixed layout) — screen capture + JPEG,
  SendInput mouse/keys, clipboard paste for text, UI Automation lookup, click-through overlay,
  low-level hooks, and the **gate**: the safety state machine every injected input passes through.
  Every native call releases the GIL (`py.detach`).

## Requirements

1. Voice in, voice out, continuously; the user can talk over the model (barge-in).
2. The model sees the primary monitor at 1 fps (the Live API maximum for video input).
3. Sessions survive past the 2-minute audio+video cap (sliding-window compression) and
   server `go_away` disconnects (session resumption handle).
4. Tools: `launch_app`, `find_files`, `open_target`, `click`, `scroll`, `press_keys`,
   `type_text`, `find_element`, `show_text`, `point_at`, `request_confirmation`.
5. The model works in the coordinate space of the frames it sees; Rust works in physical
   screen pixels. Python converts between them.
6. **User always wins:** pressing Esc twice within 400 ms ends the session; any physical mouse
   or key input blocks injected input for 1500 ms and tells the model the user took over.
7. **Confirm before irreversible actions:** the model must call `request_confirmation` before
   sending messages, purchasing, or deleting; Enter approves, Esc or a 15 s timeout denies.
8. Overlay drawings are excluded from screen capture so the model never sees its own ink.
9. Text is typed by clipboard paste (per-key injection dropped characters in DeskDive v1);
   the user's clipboard is restored afterwards.

## Out of scope (MVP)

Multiple monitors (primary only), echo cancellation (half-duplex by default instead),
start hotkey / tray icon, delegating long tasks to Claude Code, Raycast.
