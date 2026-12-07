# Security Policy

## Reporting A Vulnerability

Please report suspected vulnerabilities privately. Use GitHub private vulnerability reporting or a GitHub Security Advisory for `planetaryescape/spotuify` if available.

Do not paste access tokens, refresh tokens, auth files, daemon logs, or bug-report bundles into public issues. If a public issue is the only available channel, describe the impact and reproduction shape without secrets so the maintainer can move the report to a private channel.

## What To Include

- Affected version, install source, and platform.
- Steps to reproduce, expected behavior, and actual behavior.
- Whether the issue exposes credentials, executes commands, changes playback/library state, or affects release artifacts.
- Redacted logs or `spotuify bug-report` output after manual review.

## Supported Versions

Security fixes target the latest released version. Older versions may receive fixes when the issue is severe and a backport is practical.

## Credential Handling

`spotuify` stores long-lived Spotify credentials in private auth files under the app config directory (`0700` directory and `0600` files on Unix). The daemon mints the live Web API bearer and treats it as a secret. Commands that reveal secrets require `--reveal-secret`. Errors and logs redact Last.fm API keys and session secrets before surfacing.

## Local Trust Boundaries

- **Unix runtime files:** Config, logs, PID files, lock files, rate-limit state, and `bug-report` bundles use mode `0600` on Unix. `spotuify bug-report` refuses to overwrite an existing file.
- **IPC transport:** Unix builds bind a socket in a user-owned runtime directory and check peer credentials. Windows builds create the named pipe with a restricted current-user DACL and verify the daemon owner SID on the client side.
- **Loopback MCP HTTP:** `spotuify mcp --http` binds only to loopback (`127.0.0.1` or `[::1]`), rejects blank `SPOTUIFY_MCP_TOKEN` values, compares bearer tokens in constant time, and rejects non-loopback `Host` or `Origin` headers.
- **macOS in-app updater:** Before replacing `/Applications/Spotuify.app`, `AppUpdater` checks the staged bundle with `SecStaticCodeCheckValidity` across all architectures and nested code, pinned to Apple Developer ID, bundle identifier `com.bhekanik.spotuify`, and team `WAVMJLFY95`.
