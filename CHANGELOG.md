# Changelog

All notable changes to DeskSurf are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and DeskSurf uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.0] - 2026-12-26

### Added

- GPT-Live models (`gpt-live-1`, `gpt-live-1.1`, `gpt-live-1.2`). GPT-Live listens and talks; GPT-6.1 Terra does the work on the desktop. Its replies are shown as captions, like everywhere in DeskSurf. OpenAI bills GPT-Live by the minute for as long as a session is on.

### Changed

- The model list in Settings has only models DeskSurf can use, for both providers. It compares your provider's list with LiteLLM's public catalog of what each model can do, both read when Settings opens. You can still type any other name.
- OpenAI models that always reason, such as GPT-6.1 Sol and GPT-6.3 Astra, get low reasoning when they refuse to work without it, instead of failing.
- A quota error names the limit that was reached, where the provider says which. The debug log also has warnings and errors.
- The background worker is now one Rust program, `desksurf-core.exe`. Python only wraps the OpenAI and Gemini SDKs. What DeskSurf does, says and logs stays the same, except as listed here.
- A tool call with a missing or wrong argument is answered with `bad_arguments`, naming the argument, and nothing is clicked or typed.

### Fixed

- A session ends with an error when the microphone is unplugged or stops working, instead of going on without hearing anything.
- Text and drawings no longer stay on the screen after they should have faded, for example when you take control back.

## [1.2.1] - 2026-12-25

### Fixed

- DeskSurf no longer repeats an action, and so undoes it, because an app was slow to show the result. It waits for the screen to react and settle, up to 1.5 seconds when nothing happens at first, notices faint changes on dark screens, tells the model when nothing has changed yet, and looks again before acting if the screen changed after the model last saw it.
- A request now goes out with a screenshot taken at that moment instead of one up to a second old.
- Asked to close a window, DeskSurf closes only that window. It used to close by app name, which could close the wrong window or every window of the app.
- Asking DeskSurf to close its own window no longer destroys the overlay, which left the status and confirmation prompts invisible until a restart.
- No step relies on a fixed pause for the app to react any more, including grouped actions and looks at the screen with Gemini Live. After typing, your clipboard comes back two seconds later instead of half a second, in the background, so a slow app no longer pastes your old text instead.
- Replacing the text in a field selects and pastes in one step, so nothing you type can land in between.

### Changed

- On large screens, screenshots are shrunk on the graphics card before they are read back, so they lag less behind the screen.
- The Gemini Live backend and Raycast continue as soon as the screen has reacted instead of after a fixed pause.

## [1.2.0] - 2026-12-24

### Added

- A configurable global shortcut (`Ctrl+Alt+Space` by default) in **Settings → Voice and shortcuts** to start agent control from anywhere. It only starts agent control (pressing <kbd>Esc</kbd> twice continues to stop it), checks for conflicts with Windows, other apps, and the Raycast hotkey, and can be customized or disabled.
- DeskSurf can list every open window, including minimized ones and several windows of one app, bring a chosen one to the front, and hover the mouse without clicking.

### Fixed

- PowerShell commands that ended in `Format-Table` or `Format-List` failed with "Object reference not set to an instance of an object", and text from `Write-Host` and warnings never reached the model.

### Changed

- All desktop overlay presentation in the Windows app — activity indicator, freehand replies and notices, screen annotations, and enlarged confirmation prompts — now renders in WinUI 3 while remaining click-through and excluded from screen capture. CLI sessions and environments without a protected WinUI overlay keep the native renderer as a fallback.
- DeskSurf now shows a small color-coded icon and a single activity label at the top of the screen in Segoe UI Variable, naming the current action and disappearing when you take back control. The screen border is gone.
- When a step fails, DeskSurf tries other approaches before reporting back, with at most three attempts at the same error.

## [1.1.1] - 2026-12-24

### Added

- An optional debug log, off by default. With `DESKSURF_DEBUG_LOG=1` DeskSurf writes what the OpenAI model was sent, what it answered and a summary of its reasoning to `%LOCALAPPDATA%\DeskSurf\logs\debug.log`, and keeps the screenshots it was sent in `debug-shots` beside it.

### Fixed

- Screenshots taken right after an action could still show the screen from before it, for up to about a second. The model then checked, clicked or typed again. The screen capture no longer holds frames back, and the status caption no longer repaints the whole screen 60 times a second while it only pulses.
- With an OpenAI model, or Gemini on the standard backend, DeskSurf showed that it was listening before the microphone was on, so the first words could be lost.

### Changed

- After a click, key press, scroll or typed text the agent waits until the screen has reacted and then held still for 0.2 seconds, up to 0.7 seconds. A dialog that opens or closes a moment after the action is now in the screenshot the model gets. Key presses used to wait a fixed 0.12 seconds.
- OpenAI models start early only when the first words mention an installed app, so other requests no longer wait for a wasted early reply.
- Opening an app now waits up to five seconds for its window to come to the front and reports the title, so the model does not spend a step checking that it opened.
- OpenAI models are warmed up when a session begins, so the first request no longer takes a second or two longer than the rest.
- PowerShell is started and warmed up when a session begins, also in the installed app, so the first command no longer waits several seconds.
- The OpenAI prompt asks for a sequence of keys and text aimed at the window in front to be sent in one step.
- The OpenAI prompt no longer asks for one action per step where it also asks for batching, and it no longer invites a look straight after an action.
- The timing log also records how long the screen took to settle and capture, skipped calls, how early starts ended and why history was resent.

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

[Unreleased]: https://github.com/AbdulRafay517/DeskSurf/compare/v1.3.0...HEAD
[1.3.0]: https://github.com/AbdulRafay517/DeskSurf/compare/v1.2.1...v1.3.0
[1.2.1]: https://github.com/AbdulRafay517/DeskSurf/compare/v1.2.0...v1.2.1
[1.2.0]: https://github.com/AbdulRafay517/DeskSurf/compare/v1.1.1...v1.2.0
[1.1.1]: https://github.com/AbdulRafay517/DeskSurf/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/AbdulRafay517/DeskSurf/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/AbdulRafay517/DeskSurf/releases/tag/v1.0.0
