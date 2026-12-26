## What and why

<!-- What this changes and the problem it solves. Link the issue: Fixes #123 -->

## How I tested it

<!-- Commands you ran and what you checked by hand on Windows. -->

## Checklist

- [ ] `python -m pytest python`, `ruff check python`, and in `worker` `cargo test` and `cargo clippy` pass
- [ ] The Windows app builds without warnings
- [ ] User-visible changes have a line under `[Unreleased]` in `CHANGELOG.md`
- [ ] The safety gate, double-Esc stop and confirmations still work
- [ ] No secrets are logged
