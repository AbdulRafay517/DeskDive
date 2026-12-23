# Changelog

All notable changes to DeskSurf are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and DeskSurf uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.1.0] - 2026-12-23

### Added

- Speed setting for OpenAI models. Fast mode replies sooner at a higher price per token; standard stays the default.
- OpenAI models start on a request while you are still talking. Only opening an app happens that early; every other action waits until you finish.
- The agent can click several visible buttons in one step instead of asking the model before each click.
- A timing log at `%LOCALAPPDATA%\DeskSurf\logs\timing.log`. It records how long each step took, never what you said or typed.

### Changed

- OpenAI and standard Gemini models act on each step as soon as it is written, instead of waiting for the whole reply.
- OpenAI models keep one connection open and send only what is new. Long conversations are compacted at 200,000 tokens, before long-context pricing starts.
- After a click, launch or typed text, DeskSurf moves on once the screen has changed and settled, instead of always waiting the full time. Typing no longer holds up the next step for half a second.

### Fixed

- Text you copy just after DeskSurf types is no longer replaced by your older clipboard.

## [1.0.0] - 2026-12-20

The first stable release.

### Added

- Voice-driven desktop agent: speak a request, and DeskSurf watches the primary monitor and uses the mouse and keyboard to do it.
- OpenAI (GPT-6.1 Terra by default) and Google Gemini models, including Gemini Live for real-time voice and screen streaming.
- Replies and annotations written as ink on the desktop, hidden from the agent's own screen capture.
- Tools for launching apps, PowerShell, Everything file search, Raycast, UI Automation lookups, clicking, typing, scrolling and an optional browser MCP bridge.
- Shared control: physical mouse or keyboard input pauses the agent, which resumes when the user goes idle. Pressing Esc twice stops the session.
- On-screen confirmation before sending, buying or deleting: Enter approves, Esc or a 15-second timeout refuses.
- Tray app with a coloured status dot (blue: user control, red: agent control, yellow: switching) and a Start with Windows option.
- Settings window that loads models from the provider and stores API keys encrypted for the current Windows user.
- First-run setup guide covering provider and key, microphone access, optional extras, startup and controls. Settings can run it again.
- Velopack installer (`DeskSurf.App-win-Setup.exe`) with per-user install, Start menu shortcut, clean uninstall and automatic background updates from GitHub releases.
- Stable and test (pre-release) release channels built by GitHub Actions from version tags.

[Unreleased]: https://github.com/AbdulRafay517/DeskSurf/compare/v1.1.0...HEAD
[1.1.0]: https://github.com/AbdulRafay517/DeskSurf/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/AbdulRafay517/DeskSurf/releases/tag/v1.0.0
