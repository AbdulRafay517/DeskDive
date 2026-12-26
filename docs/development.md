# DeskSurf development guide

- [Architecture](#architecture)
- [Repository layout](#repository-layout)
- [Set up a development environment](#set-up-a-development-environment)
- [Run tests and linters](#run-tests-and-linters)
- [Build the installer](#build-the-installer)
- [Versioning and releases](#versioning-and-releases)

## Architecture

DeskSurf is two programs in one install.

```
DeskSurf.App.exe (C#, WinUI 3)                 desksurf-core.exe --desktop-worker (Rust)
  tray icon, setup guide, settings,  ◄─JSON─►   model session, tools, voice, browser bridge,
  encrypted key storage, updates,    stdin/out  screen capture, input, UI Automation,
  overlays                                      low-level hooks, safety gate
                                                      │ JSON text and bytes, in the same process
                                                      ▼
                                              desksurf_sdk (Python)
                                                OpenAI and Gemini SDK calls
```

- **Windows app** (`windows/DeskSurf.App`). A WinUI 3 tray app. It renders all desktop overlays (the activity indicator, freehand replies and notices, screen annotations, and confirmation prompts) in WinUI 3 from worker state and overlay messages while staying click-through and excluded from screen capture, registers the global start-agent shortcut, stores settings and keys (keys are encrypted with `ProtectedData` for the current user), and starts the worker from its bundled runtime. It talks to the worker over a line-delimited JSON protocol on stdin and stdout. Velopack handles install, update and uninstall.
- **Worker** (`worker`, crate `desksurf_native`, program `desksurf-core`). Everything else: the model session, tools, voice, the browser bridge and driving the desktop. Every injected input passes through the **gate**, a state machine that blocks agent input while the user is active and turns a double <kbd>Esc</kbd> into a cancel.
- **SDK wrappers** (`python/desksurf_sdk`). Thin classes around the OpenAI and Gemini Python SDKs: open a connection, send, receive, close. The worker loads the bundled Python into its own process and awaits their methods. No history, retries or decisions belong here, and no SDK type leaves it.

A session runs on one thread as asynchronous tasks. Blocking desktop calls run on other threads through `SessionControl::run_blocking`, which refuses new ones once the user has taken control back. However a session ends, also by a panic, `control::supervise` hands the desktop back.

**Fresh screenshots.** A screenshot can be older than the action it is meant to show, so every captured frame carries the time Windows composed it, on the clock `now_ms()` reads, and a 64x36 brightness grid to compare it with other frames (`changed_cells`). After an action the agent calls `await_screen`, which returns once a frame composed after the action differs from the one before it and the screen has held still, or at a time limit. While nothing at all has changed it waits a little longer (`patience_ms`), because a busy app can take over a second to react. Faint changes, common on dark screens, count once they cover more cells than a caret or spinner would. If no part of the screen changed, the tool result says `"screen": "unchanged"`. Before the first action of a step, the agent compares the screen with the frame the model saw, and asks the model again, once in a row, if it has changed. Never tune these waits for one app.

Two rules shape most of the code:

1. **The user always wins.** Physical input blocks injected input, and the agent pauses until the user goes idle.
2. **Confirm before irreversible actions.** The model must call `request_confirmation` before sending, buying or deleting.

## Repository layout

Each language has a folder of its own, with its manifest, sources and tests.

| Path | Contents |
| --- | --- |
| `worker/` | The worker (Rust): `src/`, and `tests/` with tests of the built program, of the embedded Python and, marked `ignored`, of a real desktop |
| `worker/tests/golden/` | Tool declarations, instructions and other outputs that must not change by accident |
| `python/` | The SDK wrappers: `desksurf_sdk/`, one module per provider, and `tests/` |
| `windows/DeskSurf.App/` | The WinUI 3 tray app (C#) |
| `windows/deployment/` | `Build-DeskSurf.ps1`, which builds the Velopack installer, and `make_icon.py`, which regenerates the app icon and the README image |
| `.github/workflows/` | CI and release pipelines |
| `docs/` | User and developer documentation |

### Worker

A module of `worker/src` uses only the ones below it in this table. `settings.rs` is plain data that any of them may read.

| Module | Contents | Add here |
| --- | --- | --- |
| `protocol.rs` | The JSON protocol with the Windows app | A new command or event |
| `session/` | One session: start, `control` (who may act), `dispatch` (runs a tool call), `agent/` (standard backend), `live/` (Gemini Live) | A new kind of session |
| `voice/` | Microphone, speech detection, transcription | Another way to hear the user |
| `model/` | Model history and requests, one file per provider; `sdk` calls Python; `prompt` | A new model provider |
| `tools/` | The tools: declarations (`tools.json`, `registry`), argument checks (`args`), what they do (`mod`), `shell`, `apps`, `browser`, and `desk`, the desktop as a trait that tests can replace | A new tool |
| `support/` | Logging, JSON, base64 | Small helpers without any knowledge of DeskSurf |
| `desktop/` | Seeing and driving the desktop: `capture`, `input`, `hooks`, `gate`, `uia`, `window`, `system`, `overlay/` | A new Windows API |

A change to a tool declaration or to the prompt also changes a file in `worker/tests/golden/`: update it in the same commit, so that the review shows what the model will read.

### Windows app

| Folder | Contents |
| --- | --- |
| `Overlay/` | Status indicator, captions, marks and confirmation prompts |
| `Settings/` | Settings and setup windows, the settings store, the model list |
| `Shell/` | Tray icon and global shortcut |
| top level | Program start, the connection to the worker, updates |

## Set up a development environment

Develop on Windows 11 x64 with:

- Python 3.12 x64
- Rust (stable, MSVC toolchain)
- Visual Studio Build Tools with the C++ workload and the Windows 11 SDK
- .NET 10 SDK

Keep the checkout on a local Windows drive; the native toolchain does not work reliably from network or WSL paths.

```powershell
git clone https://github.com/AbdulRafay517/DeskSurf.git
cd DeskSurf
python -m venv .venv
.\.venv\Scripts\Activate.ps1
python -m pip install -e ./python[dev]
```

The worker loads Python into its own process. Tell it where that Python and its packages are; the installed app needs none of this, because there Python sits beside the worker.

```powershell
$env:PYO3_PYTHON = (Get-Command python).Source
$env:PYTHONHOME = python -c "import sys; print(sys.base_prefix)"
$env:PYTHONPATH = "$PWD\python;$PWD\.venv\Lib\site-packages"
$env:PATH = "$env:PYTHONHOME;$env:PATH"   # for python312.dll
```

### Run DeskSurf from source

Run a session in the terminal, with settings from environment variables:

```powershell
$env:OPENAI_API_KEY = '...'
cargo run --release --manifest-path worker\Cargo.toml
```

Logs go to stderr as JSON lines. Press <kbd>Esc</kbd> twice or <kbd>Ctrl</kbd>+<kbd>C</kbd> to stop.

To work on the tray app, build it and run it next to a worker. The app starts `runtime\desksurf-core.exe --desktop-worker` from its own folder, so the easiest full test is to [build the installer](#build-the-installer) and run the app from the package folder.

```powershell
dotnet build windows\DeskSurf.App\DeskSurf.App.csproj -c Release -p:Platform=x64
```

## Run tests and linters

```powershell
cd worker
cargo test --locked
cargo clippy --locked
cd ..
python -m pytest python       # the SDK wrappers
ruff check python
dotnet build windows\DeskSurf.App\DeskSurf.App.csproj -c Release -p:Platform=x64 -warnaserror
```

CI runs all of these on every pull request. The tests below need a real desktop. They move the mouse, type and open small windows, so leave the PC alone while they run:

```powershell
cd worker
cargo test --release --locked --test desktop_smoke -- --ignored --test-threads=1
```

## Build the installer

`Build-DeskSurf.ps1` publishes the WinUI app self-contained, builds the Rust worker, installs the SDK wrappers and their dependencies into an embeddable CPython beside it, checks that the packaged worker starts and that the SDKs load, and packs the result with [Velopack](https://velopack.io).

You also need:

- The Velopack CLI: `dotnet tool install -g vpk`
- The **Windows embeddable package (64-bit)** for the same Python minor version as your build interpreter, from [python.org](https://www.python.org/downloads/windows/). The release pipeline uses 3.12.10.

```powershell
.\windows\deployment\Build-DeskSurf.ps1 `
    -BuildPython (Get-Command python).Source `
    -EmbeddedPythonZip C:\Downloads\python-3.12.10-embed-amd64.zip `
    -OutputDirectory .\Releases `
    -Version 1.0.0-rc.1
```

`-Version` defaults to the version in `python/pyproject.toml`. A pre-release suffix is allowed, but the core version must match it. `-Wheelhouse` points pip at a folder of cached wheels for offline builds; it must also hold `setuptools`, which packs the SDK wrappers.

The output folder holds:

| File | Purpose |
| --- | --- |
| `DeskSurf.App-win-Setup.exe` | Installer for users |
| `DeskSurf.App-win-Portable.zip` | Portable copy, no install needed |
| `DeskSurf.App-<version>-full.nupkg` | Update package |
| `releases.win.json` | Update feed the app reads |

If the output folder already holds an earlier release, Velopack also builds a delta update package from it.

The package ID `DeskSurf.App` installs the app to `%LOCALAPPDATA%\DeskSurf.App`. Settings live in `%LOCALAPPDATA%\DeskSurf`, a different folder, so they survive uninstall. Keep it that way.

## Versioning and releases

DeskSurf follows [Semantic Versioning](https://semver.org).

- **Major** for changes that break saved settings or remove features.
- **Minor** for new features.
- **Patch** for fixes.

The version lives in three files, which must agree:

- `python/pyproject.toml` (`version`), the source of truth the build checks
- `worker/Cargo.toml` (`version`), plus the matching entry in `worker/Cargo.lock`
- `windows/DeskSurf.App/DeskSurf.App.csproj` (`<Version>`), used for local builds; release builds take the version from the tag

### Changelog

Every user-visible change gets a line under `## [Unreleased]` in [CHANGELOG.md](../CHANGELOG.md), in the same pull request. The format follows [Keep a Changelog](https://keepachangelog.com).

### Publish a test build

Test builds let people try a release before it is stable.

```bash
git tag v1.1.0-rc.1
git push origin v1.1.0-rc.1
```

The release workflow builds the installer and publishes it as a GitHub **pre-release**, with notes from the `[Unreleased]` section of the changelog. Only installs of test builds update to it.

### Publish a stable release

1. Set the new version in the three files above.
2. In `CHANGELOG.md`, rename `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD`, add a fresh empty `## [Unreleased]` above it, and update the links at the bottom.
3. Merge those changes to `main`.
4. Tag the merge commit and push the tag:

   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

The release workflow publishes a GitHub release marked **Latest**, with notes from that version's changelog section. Installed copies pick it up on their next start.

Users only receive updates if the repository is public: the app checks GitHub releases without a token.
