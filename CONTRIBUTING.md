# Contributing to DeskSurf

Thanks for helping improve DeskSurf. This guide covers how to report problems, propose changes and get a pull request merged.

By taking part you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Report a bug or request a feature

Search the [existing issues](https://github.com/AbdulRafay517/DeskSurf/issues) first. If nothing matches, [open a new issue](https://github.com/AbdulRafay517/DeskSurf/issues/new/choose) and fill in the template.

Report security problems privately, as described in [SECURITY.md](SECURITY.md).

## Make a change

1. For anything larger than a small fix, open an issue first so we can agree on the approach.
2. Fork the repository and create a branch from `main`.
3. Set up your environment as described in the [development guide](docs/development.md).
4. Make the change, with tests where it makes sense.
5. Run the checks:

   ```powershell
   cd worker
   cargo test --locked
   cargo clippy --locked
   cd ..
   python -m pytest python
   ruff check python
   dotnet build windows\DeskSurf.App\DeskSurf.App.csproj -c Release -p:Platform=x64 -warnaserror
   ```

6. Add a line under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md) for any user-visible change.
7. Open a pull request and fill in the template. CI must pass before review.

## Guidelines

- **Keep the user in control.** Changes must not weaken the safety gate, the double-Esc stop or the confirmation before irreversible actions.
- **Keep prompts generic.** Improve the system prompt and tool descriptions so the agent handles whole classes of tasks. Don't add rules for one app or one scenario.
- **Never log secrets.** API keys and the browser MCP URL must not reach logs, errors or the worker protocol's diagnostics.
- **Small, focused pull requests** are reviewed faster than large ones.
- **Rust:** everything that is not the Windows app or an SDK call. Log through `support::log`, keep blocking calls off the session thread (`run_blocking`), keep `unsafe` in the modules that call Windows, and keep `cargo clippy` free of new warnings.
- **Python:** only `desksurf_sdk`, only SDK calls, with type hints everywhere. Decisions belong in Rust.
- **C#:** nullable reference types stay enabled, and the build must stay warning-free.
- **Commit messages:** an imperative summary line under about 70 characters, such as "Pause the agent while the user types", with detail in the body if needed.

## License

By contributing, you agree that your contributions are licensed under the [MIT License](LICENSE).
