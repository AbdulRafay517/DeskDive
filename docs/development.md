# DeskSurf development guide

- [Architecture](#architecture)
- [Repository layout](#repository-layout)
- [Set up a development environment](#set-up-a-development-environment)
- [Run tests and linters](#run-tests-and-linters)
- [Build the installer](#build-the-installer)
- [Versioning and releases](#versioning-and-releases)

## Architecture

DeskSurf is three programs in one install.

```
DeskSurf.App.exe (C#, WinUI 3)                 python.exe -m desksurf --desktop-worker
  tray icon, setup guide, settings,  ◄─JSON─►   model session, tools, voice
  encrypted key storage, updates     stdin/out        │
                                                      ▼
                                              desksurf._native (Rust, PyO3)
                                                screen capture, input, UI Automation,
                                                overlay ink, low-level hooks, safety gate
```

- **Windows app** (`windows/DeskSurf.App`). A WinUI 3 tray app. It renders all desktop overlays (the activity indicator, freehand replies and notices, screen annotations, and confirmation prompts) in WinUI 3 from worker state and overlay messages while staying click-through and excluded from screen capture, registers the global start-agent shortcut, stores settings and keys (keys are encrypted with `ProtectedData` for the current user), and starts the Python worker from its bundled runtime. It talks to the worker over a line-delimited JSON protocol on stdin and stdout. Velopack handles install, update and uninstall.
- **Python package** (`python/desksurf`). Runs the model session against OpenAI or Gemini (Live or standard), streams microphone audio and screen frames, declares the tools the model can call (the registry in `tools.py`), decides when to look, act or ask the model again, routes overlay presentation to the Windows host when available (falling back to native rendering for CLI sessions), and forwards each tool call to Rust.
- **Native extension** (`src`, crate `desksurf_native`, module `desksurf._native`). Built with PyO3 and Maturin. It executes every tool (`src/tools`), checking the model's arguments before anything is touched, and does all desktop driving: it captures the screen, detects changes in it, injects mouse and keyboard input, lists and focuses windows, starts apps, queries UI Automation, runs low-level hooks (including confirmation `Enter`/`Esc` decisions), and provides the native click-through GDI overlay for CLI sessions and as a fallback when the host overlay is unavailable. Every injected input passes through the **gate**, a state machine that blocks agent input while the user is active and turns a double <kbd>Esc</kbd> into a cancel.

**Fresh screenshots.** A screenshot can be older than the action it is meant to show, so every captured frame carries the time Windows composed it, on the clock `now_ms()` reads, and a 64x36 brightness grid to compare it with other frames (`changed_cells`). After an action the agent calls `await_screen`, which returns once a frame composed after the action differs from the one before it and the screen has held still, or at a time limit. While nothing at all has changed it waits a little longer (`patience_ms`), because a busy app can take over a second to react. Faint changes, common on dark screens, count once they cover more cells than a caret or spinner would. If no part of the screen changed, the tool result says `"screen": "unchanged"`. Before the first action of a step, the agent compares the screen with the frame the model saw, and asks the model again, once in a row, if it has changed. Never tune these waits for one app.

Two rules shape most of the code:

1. **The user always wins.** Physical input blocks injected input, and the agent pauses until the user goes idle.
2. **Confirm before irreversible actions.** The model must call `request_confirmation` before sending, buying or deleting.

## Repository layout

| Path | Contents |
| --- | --- |
| `python/desksurf/` | Python package: session, agent, tools, prompt, settings, desktop worker |
| `src/` | Rust native extension; `src/tools/` executes the tools the model calls |
| `tests/` | Pytest suite; tests marked `manual` need a real desktop, microphone or API key |
| `windows/DeskSurf.App/` | WinUI 3 tray app |
| `windows/deployment/` | `Build-DeskSurf.ps1`, which builds the Velopack installer, and `make_icon.py`, which regenerates the app icon and the README image |
| `.github/workflows/` | CI and release pipelines |
| `docs/` | User and developer documentation |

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
python -m pip install maturin pytest ruff
maturin develop --release
```

`maturin develop` builds the native extension and installs the package into the virtual environment in editable mode. Run it again after changing Rust code.

### Run DeskSurf from source

Run a session in the terminal, with settings from environment variables:

```powershell
$env:OPENAI_API_KEY = '...'
python -m desksurf
```

Logs go to stderr as JSON lines. Press <kbd>Esc</kbd> twice or <kbd>Ctrl</kbd>+<kbd>C</kbd> to stop.

To work on the tray app, build it and run it next to a Python runtime. The app starts `runtime\python.exe -m desksurf --desktop-worker` from its own folder, so the easiest full test is to [build the installer](#build-the-installer) and run the app from the package folder.

```powershell
dotnet build windows\DeskSurf.App\DeskSurf.App.csproj -c Release -p:Platform=x64
```

## Run tests and linters

```powershell
python -m pytest              # skips tests marked manual
python -m pytest -m manual    # needs a desktop, microphone or API key
ruff check python tests
cargo test --locked
cargo clippy --locked
dotnet build windows\DeskSurf.App\DeskSurf.App.csproj -c Release -p:Platform=x64 -warnaserror
```

CI runs all of these except the manual tests on every pull request.

## Build the installer

`Build-DeskSurf.ps1` publishes the WinUI app self-contained, builds the Rust and Python wheel with Maturin, installs it and its dependencies into an embeddable CPython, checks that the bundle imports, and packs the result with [Velopack](https://velopack.io).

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

`-Version` defaults to the version in `pyproject.toml`. A pre-release suffix is allowed, but the core version must match `pyproject.toml`. `-Wheelhouse` points pip at a folder of cached wheels for offline builds.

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

- `pyproject.toml` (`version`), the source of truth the build checks
- `Cargo.toml` (`version`), plus the matching entry in `Cargo.lock`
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
