# Security policy

DeskSurf controls your mouse and keyboard and handles API keys, so we take security reports seriously.

## Supported versions

Only the latest stable release receives security fixes. Installed copies update automatically.

## Report a vulnerability

Do not open a public issue. Report it privately through
[GitHub private vulnerability reporting](https://github.com/AbdulRafay517/DeskSurf/security/advisories/new).

Include:

- the DeskSurf version (Settings → Help and updates)
- what an attacker can do, and the steps to reproduce it
- any proof-of-concept code or screenshots

You can expect an acknowledgement within 7 days. We will keep you updated while we work on a fix and credit you in the release notes unless you prefer otherwise.

## Scope

In scope:

- Bypasses of the safety gate: agent input that gets through while the user is active, or after a double Esc
- Irreversible actions taken without the on-screen confirmation
- Disclosure of API keys or the browser MCP URL, including through logs
- Prompt injection from on-screen content that makes DeskSurf act against the user's request
- Flaws in the installer or update process

Out of scope: issues in OpenAI, Google Gemini, Everything or Raycast themselves. Report those to their vendors.
