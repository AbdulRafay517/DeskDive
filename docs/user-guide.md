# DeskDive user guide

- [Install](#install)
- [The setup guide](#the-setup-guide)
- [Everyday use](#everyday-use)
- [Settings](#settings)
- [Updates](#updates)
- [Uninstall](#uninstall)
- [Troubleshooting](#troubleshooting)
- [Privacy](#privacy)

## Install

DeskDive runs on Windows 11 x64. You need a microphone and an API key from [OpenAI](https://platform.openai.com/api-keys) or [Google Gemini](https://aistudio.google.com/apikey).

1. Download `DeskDive.App-win-Setup.exe` from the [latest release](https://github.com/AbdulRafay517/DeskDive/releases/latest).
2. Run it. DeskDive installs to `%LOCALAPPDATA%\DeskDive.App` for your account only, adds a Start menu shortcut, and starts.

The installer is not code-signed yet. If Windows SmartScreen shows "Windows protected your PC", choose **More info**, check that the app is `DeskDive.App-win-Setup.exe`, and choose **Run anyway**.

### Stable and test builds

Releases marked **Latest** are stable. Releases marked **Pre-release** (versions like `1.1.0-rc.1`) are test builds for trying new features early. A stable install only updates to stable releases. A test build updates to newer test builds and to the next stable release.

## The setup guide

The setup guide opens the first time you start DeskDive. It has four steps.

1. **Welcome.** What DeskDive does and what you need.
2. **Connect a model.** Choose a provider and paste your API key. DeskDive checks the key with the provider before it saves it.
   - **OpenAI** is recommended. DeskDive uses GPT-6.1 Terra, and the same key powers voice transcription.
   - **Google Gemini** uses Gemini Live, which hears your voice and sees your screen in real time.
3. **Before you start.** Allow microphone access, install the optional extras, and choose whether DeskDive starts with Windows.
4. **How to use DeskDive.** The tray icon, the controls, and how to stay in charge.

**Skip setup** closes the guide without changing anything. Closing the window instead shows the guide again the next time DeskDive starts.

To run the guide again, right-click the tray icon, choose **Settings**, and select **Run setup again** under **Help and updates**. When you run it again, leave the key box empty to keep your saved key.

### Optional extras

DeskDive works without these. They make it faster.

- **Everything** finds files by name instantly. Install it and its command-line tool:

  ```powershell
  winget install voidtools.Everything voidtools.Everything.Cli
  ```

- **Raycast for Windows** opens apps and commands with one query. If it is installed, DeskDive uses it. Set the hotkey DeskDive presses in Settings if you changed Raycast's default.

## Everyday use

DeskDive lives in the notification area next to the clock. Its dot shows who has control.

| Dot | Meaning |
| --- | --- |
| Blue | You have control. DeskDive is idle and not listening. |
| Red | DeskDive has control. It listens and can use the mouse and keyboard. |
| Yellow | DeskDive is starting or handing control back. |

**Start a session.** Left-click the tray icon. The dot turns red and DeskDive starts listening.

**Ask for something.** Speak naturally. DeskDive answers by writing on the screen and points at what it is doing. You can interrupt it at any time.

**Take over.** Move the mouse or press a key. DeskDive blocks its own input the moment you touch anything, and carries on once you stop.

**Stop.** Press <kbd>Esc</kbd> twice quickly, or left-click the tray icon. The dot turns blue.

**Approve risky steps.** Before DeskDive sends a message, buys something or deletes anything, it asks on screen. Press <kbd>Enter</kbd> to approve or <kbd>Esc</kbd> to refuse. If you do nothing for 15 seconds, DeskDive takes that as no.

**Lock your PC.** DeskDive gives control back to you when you lock Windows or switch users.

## Settings

Right-click the tray icon and choose **Settings**. Changes apply to the next session.

| Setting | What it does |
| --- | --- |
| Provider | **Automatic** uses GPT-6.1 Terra with your OpenAI key. Choose OpenAI or Gemini to pick a model. |
| Model | The model DeskDive uses. The list comes from your provider. You can type a model name. |
| Connection | Gemini only. **Live** streams voice and screen. **Standard** works with every model. |
| Reasoning | How long the model thinks before acting. Higher levels are slower and cost more. |
| Transcription model | The OpenAI model that turns your speech into text. Leave it on Automatic. |
| Raycast hotkey | The shortcut DeskDive presses to open Raycast. The default is `Win+Alt+Space`. |
| Gemini API key, OpenAI API key | Saved encrypted for your Windows account. Use the **⋯** menu to remove a key or use an environment variable instead. |
| Browser MCP URL | Optional. Connects DeskDive to a browser automation bridge so it can drive web pages directly. |

DeskDive only lets you enter keys while you have control, so the agent can never type into these fields.

### Environment variables

Each setting can come from an environment variable instead. A value saved in Settings takes priority.

| Variable | Setting |
| --- | --- |
| `OPENAI_API_KEY` | OpenAI API key |
| `GEMINI_API_KEY` | Gemini API key |
| `DESKDIVE_MODEL` | Model, for example `gpt-6.1-terra` or `gemini-4-live` |
| `DESKDIVE_BACKEND` | `live` or `standard` |
| `DESKDIVE_REASONING` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max` |
| `DESKDIVE_TRANSCRIBE_MODEL` | Transcription model |
| `DESKDIVE_RAYCAST_HOTKEY` | Raycast hotkey, for example `win+alt+space` |
| `DESKDIVE_BROWSER_MCP_URL` | Browser MCP URL |

## Updates

DeskDive checks GitHub for a new version each time it starts and downloads it in the background. When a download finishes, **Settings → Help and updates** shows **Restart to update**. Select it to install now, or let it install the next time DeskDive starts.

Settings shows the installed version in the same section.

## Uninstall

1. Right-click the tray icon and choose **Quit**.
2. Open **Settings → Apps → Installed apps**, find **DeskDive**, and choose **Uninstall**.

Uninstalling removes the app and its Start with Windows entry. Your settings and saved keys stay in `%LOCALAPPDATA%\DeskDive`, so a reinstall picks them up. Delete that folder to remove them too.

## Troubleshooting

**The tray dot stays yellow or Settings shows "Worker error".** The background worker failed to start. Quit DeskDive from the tray and start it again from the Start menu. If it keeps failing, reinstall from the latest release.

**DeskDive doesn't hear me.** Open **Windows Settings → Privacy & security → Microphone** and turn on **Let desktop apps access your microphone**. Check that the microphone you want is the Windows default input device.

**"The API key was rejected."** Copy the key again from your provider's site, including every character, and paste it in Settings. Check that your provider account has billing set up.

**DeskDive clicks in the wrong place.** DeskDive watches the primary monitor only. Move the window it should use to the primary monitor.

**File search is slow.** Install Everything and its command-line tool (see [Optional extras](#optional-extras)).

**SmartScreen blocks the installer.** See [Install](#install).

Still stuck? [Open an issue](https://github.com/AbdulRafay517/DeskDive/issues/new/choose) with your Windows version, DeskDive version and the steps that lead to the problem.

## Privacy

- DeskDive sends your voice and screenshots of your primary monitor to the provider you chose, only while the tray dot is red. That provider's terms and privacy policy apply.
- API keys are encrypted with Windows Data Protection for your account and stored in `%LOCALAPPDATA%\DeskDive\settings.json`.
- DeskDive collects no telemetry. Its only other network request is the update check against this project's GitHub releases.
- The agent cannot see its own on-screen ink. Overlays are excluded from screen capture.
