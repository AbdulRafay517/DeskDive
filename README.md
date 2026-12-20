<p align="center">
  <img src="docs/assets/deskdive-icon.png" width="96" height="96" alt="DeskDive icon">
</p>

<h1 align="center">DeskDive</h1>

<p align="center">
  A voice assistant that sees your Windows desktop and works it for you.
</p>

<p align="center">
  <a href="https://github.com/AbdulRafay517/DeskDive/actions/workflows/ci.yml"><img src="https://github.com/AbdulRafay517/DeskDive/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/AbdulRafay517/DeskDive/releases/latest"><img src="https://img.shields.io/github/v/release/AbdulRafay517/DeskDive" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/AbdulRafay517/DeskDive" alt="MIT license"></a>
  <img src="https://img.shields.io/badge/platform-Windows%2011%20x64-0078D4" alt="Windows 11 x64">
</p>

---

Tell DeskDive what you want done: "open my downloads and find last week's invoice", "turn the volume down and pause Spotify", "reply to the last email from Sara saying I'll be late". DeskDive watches your screen, moves the mouse, types, and writes its answers on the screen in ink while you watch.

You stay in charge. Touch the mouse or keyboard and DeskDive pauses. Press <kbd>Esc</kbd> twice and it stops. It asks before it sends, buys or deletes anything.

## Features

- **Voice in, ink out.** Speak naturally and interrupt at any time. DeskDive answers and annotates by writing on the desktop.
- **Sees what you see.** A live view of your primary monitor feeds the model, so it can work with any app, not only ones with an API.
- **Fast paths first.** DeskDive opens apps and files through PowerShell, [Everything](https://www.voidtools.com/) and Raycast when they are faster than clicking.
- **User always wins.** Real mouse and keyboard input blocks the agent's input. DeskDive resumes when you stop.
- **Your choice of model.** OpenAI (GPT-6.1 Terra by default) or Google Gemini, including Gemini Live for real-time voice.
- **Private by default.** API keys are encrypted with your Windows account and never leave your PC except to call the provider you chose.
- **Automatic updates.** DeskDive downloads new versions in the background and installs them when you restart it.

## Install

1. Download **`DeskDive.App-win-Setup.exe`** from the [latest release](https://github.com/AbdulRafay517/DeskDive/releases/latest).
2. Run it. DeskDive installs for your account only and needs no administrator rights.
   The installer is not code-signed yet, so Windows SmartScreen may warn you. Choose **More info → Run anyway**.
3. The setup guide opens. Choose OpenAI or Gemini, paste your API key, and learn the controls. It takes about two minutes.

**Requirements:** Windows 11 x64, a microphone, and an [OpenAI](https://platform.openai.com/api-keys) or [Gemini](https://aistudio.google.com/apikey) API key. The provider bills your usage to your account.

## Use it

| Do this | To |
| --- | --- |
| Left-click the tray icon | Hand control to DeskDive, or take it back |
| Speak | Ask for anything; interrupt to change course |
| Move the mouse or type | Pause DeskDive; it resumes when you stop |
| <kbd>Esc</kbd> <kbd>Esc</kbd> | Stop the session |
| <kbd>Enter</kbd> / <kbd>Esc</kbd> | Approve or refuse a send, purchase or delete |
| Right-click the tray icon | Settings, Start with Windows, Quit |

The tray dot shows who is in control: **blue** for you, **red** for DeskDive, **yellow** while switching.

To run the setup guide again, open **Settings → Help and updates → Run setup again**.

## Documentation

- [User guide](docs/user-guide.md): setup, everyday use, settings, updates, troubleshooting and privacy
- [Development guide](docs/development.md): architecture, building from source, tests and releases
- [Changelog](CHANGELOG.md)

## Contributing

Bug reports, ideas and pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) to get started, and follow the [Code of Conduct](CODE_OF_CONDUCT.md). Report security issues privately as described in [SECURITY.md](SECURITY.md).

## License

DeskDive is released under the [MIT License](LICENSE).
