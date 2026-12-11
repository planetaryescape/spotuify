# spotuify - Project Context for AI Agents

> A daemon-backed, CLI-first, keyboard-native Spotify controller and music library runtime for terminal users, built around a local cache, pipeable commands, and an impeccable player experience.

## Use spotuify to build spotuify (read this before debugging anything)

**When investigating a runtime bug, drive the binary yourself. Do not ask the user to rebuild, reproduce, and screenshot — that loop is slow and leaves blind spots between your guesses.**

Spotuify holds a hard contract: **every feature must be exposed via the CLI.** Anything the TUI / MCP / daemon can do, `spotuify <subcommand>` can do too. That contract exists in part so you (as an agent) can drive every feature end-to-end without a human in the loop. If you find a feature that only lives in the TUI or MCP, that's a CLI gap to file, not a "needs the user" situation.

The user maintains the live state of their machine and account; you have everything you need to verify your own changes:

- **Build:** `cargo build --release --bin spotuify`
- **Runtime identity:** binaries run from `target/{debug,release}` default to `SPOTUIFY_INSTANCE=spotuify-dev`. Installed binaries default to `spotuify`. Override only when you intentionally want to target the other instance.
- **Restart dev daemon:** `./target/release/spotuify daemon stop && ./target/release/spotuify daemon start`
- **Run the failing case:** `./target/release/spotuify <subcommand>` (`search`, `play`, `queue add`, `playlists`, etc.)
- **Read the daemon log:** `./target/release/spotuify logs path` then tail that file; filter out tantivy noise with `grep -v tantivy`
- **Auth token for raw Spotify probes:** use `spotuify auth bearer --reveal-secret` to print the live Web API bearer, then `curl -H "Authorization: Bearer $(spotuify auth bearer --reveal-secret)" https://api.spotify.com/v1/...` to probe upstream directly. Default auth is the user dev-app PKCE path; `<config_dir>/auth/spotify/token.json` holds the OAuth token with mode 0600 on Unix. First-party/keymaster auth stores only refresh token + scopes in `<config_dir>/auth/spotify/first-party.json`. Mode selection: `SPOTUIFY_USE_FIRST_PARTY` is an explicit override when set (either direction); when unset, the mode follows the stored credentials — dev-app if `token.json` exists, first-party when `first-party.json` is the only credential. A mode with zero credentials is never chosen, so daemon restarts from any shell keep working auth.
- **Tantivy lockfile stuck:** restart the daemon — its startup preflight clears stale `.tantivy-*.lock` files automatically. Manual removal (under the current instance `search_index`, after stopping that instance's daemon) is only needed if the daemon itself won't start.
- **Stray daemons:** do not broad-`pkill` `spotuify daemon`; stop the current instance with its own binary/env so dev and prod do not kill each other. A stop is complete only when both the socket is unreachable and the exact daemon PID has exited. The CLI enforces this; when diagnosing, verify the old PID is gone before starting another daemon.
- **macOS audio stalls:** if `doctor` reports a flat PCM sample counter across both portaudio and rodio, stop `spotuify`, confirm no daemon PID remains, then run `afplay -t 1 /System/Library/Sounds/Glass.aiff`. If `afplay` also hangs, reset `coreaudiod` before changing application code.
- **Native audio teardown safety:** if player cleanup exceeds its deadline, never create another audio sink in that daemon. Keep the backend blocked until a clean daemon restart after system audio recovers. Treat a stuck native destructor as an unsafe process state.
- **Live playback gate:** a successful `play` response is not enough. Confirm the same track is still playing and PCM samples still advance after the watchdog window.

**Only ask the user when the case genuinely needs human judgment:** visual TUI verification, a Spotify-account-state question (e.g. "are you on Premium?"), or a product decision. If you find yourself guessing limit values, parameter shapes, or what an error means — stop, drive the case, and read the actual response. One direct empirical test usually replaces five rounds of guesses.

The lesson came from the 2026-05-17 search-limit debug: I spent five iterations guessing `limit` values when one `curl` bisect across 1..50 would have given the truth. Don't repeat that.

### Operating rules

- **`cargo test` passing is necessary but not sufficient.** Unit tests can be all-green while a real workflow stays broken because no test exercised the daemon → store → Spotify → render path end-to-end. The CLI loop above is the integration gate.
- **JSON output is for you.** Most CLI surfaces accept `--format json` / `--format ids` and emit stable structured output. Read it, parse it (`jq`, `python3 -c`), act on it. Don't scrape human-formatted tables.
- **When something breaks, use spotuify to debug spotuify.** `spotuify doctor`, `spotuify daemon status`, `spotuify logs tail`, `spotuify ops log` all expose internal state. Reach for them before adding `eprintln!` or extra logging — the diagnostics that exist already cost time when you don't use them.
- **Adding a feature means adding both the CLI subcommand and the TUI / MCP surface.** The CLI is verified by you; the TUI is verified by humans. Wire both or wire neither — a feature that only lives in the TUI is incomplete.
- **The CLI is your API.** If you find yourself wanting to reach for an internal Rust function from a test, the right answer is usually "add the CLI subcommand and call that." That keeps the contract honest: every feature must serve a non-TUI user, and every test you write via the CLI is also a test that the contract still holds.

## Name

- Write: `spotuify` lowercase, in code font when inline.
- Package / binary: `spotuify`.
- Preferred local playback device name on this machine: `spotuify-hume`.

## Language and stack

- Language: Rust edition 2021.
- Async runtime: Tokio.
- TUI: Ratatui + crossterm.
- HTTP: reqwest.
- Config: TOML + serde.
- Credentials: private auth files under the app config directory.
- Playback device: Spotify Connect via embedded librespot (in-daemon) or another visible Spotify device.
- Database: SQLite.
- Search: Tantivy.
- IPC: length-delimited JSON over a Unix socket on Unix and a Tokio named pipe on Windows, copied/adapted from mxr.

## Current architecture

The codebase has 18 workspace packages: the root `spotuify` binary plus 17 focused crates (`spotuify-core`, `spotuify-protocol`, `spotuify-store`, `spotuify-search`, `spotuify-spotify`, `spotuify-player`, `spotuify-sync`, `spotuify-mcp`, `spotuify-cli`, `spotuify-tui`, `spotuify-daemon`, `spotuify-system`, `spotuify-audio`, `spotuify-lyrics`, `spotuify-config`, `spotuify-launcher`, `spotuify-provider-fake`). The daemon owns runtime state; everything else is a client.

## Target architecture

Daemon-backed. The daemon is the system. TUI, CLI, MCP, scripts, agents, and the macOS app are clients connected by local JSON IPC.

```text
TUI / CLI / MCP / macOS / Scripts / Agents  <--- local JSON IPC --->  Daemon
                                                                      |
                                                        Store SQLite + Search Tantivy
                                                                      |
                                                 Spotify Web API + Spotify Connect device
```

Single unified binary: `spotuify` with subcommands. `spotuify` opens TUI, `spotuify daemon` manages daemon lifecycle, and one-shot commands like `spotuify next` talk to the daemon.

## IPC contract boundary

Classify future IPC into four buckets:

1. `core-music`: playback, devices, queue, playlists, library, search, Spotify mutations.
2. `spotuify-platform`: cache/index state, agent playlist plans, saved recipes, local workflow features.
3. `admin-maintenance`: status, events, logs, doctor, bug reports, reset, repair, reindex.
4. `client-specific`: pane state, selected row, modal state, view-only grouping; keep this out of daemon IPC.

Rules:

- The daemon serves reusable truth/workflows, not screen payloads.
- Product/platform capabilities are first-class surfaces, not leftovers.
- Admin surfaces stay in IPC but stay conceptually separate from core music.
- Spotify weirdness is handled below this layer in provider/player code.

## Daemon owns state. Clients are views.

The daemon is the canonical state holder for everything user-visible: current playback, queue, devices, search results, library, recent. Clients — TUI, CLI, MCP, future ones — render that state. They never own it.

**Optimistic UI updates live on the daemon, not in any client.** When a transport mutation lands, the daemon updates its `playback_clock` and emits a `DaemonEvent::PlaybackChanged { action: "optimistic-<verb>", playback: Some(snapshot) }` immediately, before the Spotify API call returns. Every subscriber — the TUI's event listener, a CLI `--watch` window, MCP — sees the same instant feedback. The authoritative `PlaybackChanged` from the command result follows and reconciles via the clock's source-priority ranking.

When you're tempted to write `app.<field> = <new_value>` in the TUI to "make it feel snappier", stop. That mutation is invisible to every other client. Push it to the daemon as an `optimistic-*` event emit and let the existing subscriber path render it. The TUI's `merge_playback` / `handle_art_url_change` / queue-rail / devices-rail already react to those events — nothing to invent on the client side.

The rule covers more than playback: queue reorders, library saves, playlist edits, search results — all of them. If a state field is read by the user, the daemon owns it; the client subscribes.

## Release Shorthand

- User phrase `ship it` means the full release flow, not just a local commit. It drives release-please end to end so the manifest, `Cargo.toml`, tags, and GitHub Releases cannot drift apart.
- Release-please owns the version number, the `v{version}` tag, and the GitHub Release. Never bump the version in `Cargo.toml` or `.release-please-manifest.json` as part of feature work. If `.release-please-manifest.json` and the latest `v*` tag disagree, fix the manifest first: commit it to `main` at the latest tag's version, close the stale release PR, and let release-please open a fresh one. To force a version, add a `Release-As: x.y.z` footer to a commit on `main`.
- `CHANGELOG.md` is the release-note source of truth. The website generates `/changelog/` from it. Every release needs an entry for its exact version with concrete user-visible changes. A commit subject alone is not enough. Release-please writes the version heading and a draft entry from conventional commits; `ship it` rewrites that draft on the release PR branch. Do not add a versioned entry to `CHANGELOG.md` on `main`.
- For every human-authored public prose change in the changelog, website, README, recipes, or agent skill, apply `$writing-docs`, then `$edit-bk-essays`, then `$humanizer`. The user explicitly requires the essay pass for operational docs too. Apply the passes to prose touched by the release, not generated references or code blocks. Run the `remove-ai-marks` Layer A cleaner on the changed text files afterwards.
- Required sequence:
  1. Commit the work to `main` with conventional commit subjects and push. User-visible changes need `feat:` or `fix:`. `chore`, `ci`, `test`, and `style` are hidden in `release-please-config.json`, so a push made only of those opens no release PR.
  2. Wait for the release PR. Watch the `Release Please` run for the pushed SHA (`gh run list --workflow release-please.yml --commit <sha>`, then `gh run watch <id>`). Then find the PR with `gh pr list --head release-please--branches--main--components--spotuify --state open`. Its version must be greater than the latest `v*` tag; if not, fix the manifest (see above) before going further. If the `release-please` job was skipped, the `plan` job found no artifact changes since the last tag and there is nothing to ship: say so and stop. This is deliberate for `docs/` and `site/` changes, which reach users through the Cloudflare Pages deploy (`wrangler pages deploy site/dist --project-name spotuify --branch main`), not a release. Release-please updates `Cargo.lock` directly through `release-please-config.json`.
  3. Check out the release PR branch (`gh pr checkout <n>`). Rewrite the new `CHANGELOG.md` entry: keep release-please's `## [{version}](compare-url) (date)` heading, and replace the commit-subject bullets with what a user can now do or what stopped breaking. Put the same notes in the PR body between its two `---` lines, keeping the `## [{version}]` heading. Release-please builds the GitHub Release notes from the PR body at merge time.
  4. Run the public prose passes above. Build the site with `npm --prefix site run build` and confirm `site/dist/changelog/index.html` contains the release version.
  5. If `skills/spotuify/**` changed since the last release, run `python3 scripts/package_spotuify_skill.py --sync-local`. Commit the rebuilt `site/public/spotuify.skill`. Confirm the repository and local `SKILL.md` files match. Preserve local-only files such as `LOCAL.md` and `.env.example`.
  6. Commit the release-ready changes to the release branch and push it (`git pull --rebase` first). Do not push to `main` between this step and the merge: release-please regenerates the release branch and PR body on every releasable push to `main` and drops these edits. If that happens, redo steps 3-6.
  7. Merge with `gh pr merge <n> --squash --admin`. Squash keeps `chore(main): release {version} (#n)` as the head commit subject, which the `Release Please` workflow uses to detect a release merge; a rebase merge leaves the last branch commit on top and the release is skipped. `--admin` bypasses the `main` ruleset's review and rebase-only rules.
  8. Wait for the `Release Please` run on the merge commit to create tag `v{version}` and its draft GitHub Release (`gh release view v{version}`). It pushes the tag with `RELEASE_PLEASE_TOKEN`, a PAT; a tag created with `GITHUB_TOKEN` would not start `release.yml`. Then wait for the tag-driven `Release` workflow to finish: binaries, checksum verification, atomic publish via `scripts/publish_github_release.sh`, Homebrew tap push on Linux, and macOS `homebrew-verify`. It rejects the release if the tag mismatches `Cargo.toml`, `CHANGELOG.md` has no `## [{version}]` entry, or the downloadable skill is stale. If the tag or draft does not appear, fix the cause and rerun the `Release Please` run; do not tag by hand. If the tag exists but `Release` never started (the `RELEASE_PLEASE_TOKEN` secret was missing or expired, so the `GITHUB_TOKEN` fallback pushed the tag), run `gh workflow run release.yml --ref v{version}` and renew the PAT.
  9. If shipping the macOS app, build the DMG locally with `clients/macos/scripts/build-dmg.sh` and attach `Spotuify.dmg`, `Spotuify.dmg.sha256`, `Spotuify-{version}.dmg`, and `Spotuify-{version}.dmg.sha256` to the GitHub Release. CI does not build the DMG because the app currently needs the macOS 26 SDK. Run the build inside the Mac's desktop Aqua session (for example a T3 Code thread on Hume) with `SPOTUIFY_NOTARY_PROFILE=spotuify-notary` rather than a plain SSH shell, where `login.keychain-db` rejects signing and notarization with `User interaction is not allowed`. Pass `SPOTUIFY_BUNDLED_BIN` built by combining the verified `macos-aarch64` and `macos-x86_64` release binaries with `lipo -create` when reusing CI release binaries.
  10. Verify install surfaces against the released version:
     - `brew install planetaryescape/spotuify/spotuify` / `brew upgrade planetaryescape/spotuify/spotuify`
     - `cargo install --git https://github.com/planetaryescape/spotuify --tag v{version} --locked spotuify --root "$(mktemp -d)"` — install into a THROWAWAY root, assert `--version`, then delete it. Never `cargo install` into the default `~/.cargo/bin` during a release check; that leaves a second binary that shadows Homebrew on `PATH` (the exact problem step 11 fixes).
     - `install.sh` (the Linux installer) is verified in CI's `Release CLI Smoke`; do not run it on the user's macOS machine — it drops a binary in `~/.local/bin`.
  11. **Dedupe the user's machine — leave exactly one install (Homebrew).** Standing preference (chosen 2026-06, "Homebrew only"): the canonical install on this machine is `/opt/homebrew/bin/spotuify` via the tap. After install verification succeeds:
     - `which -a spotuify` — there must be exactly one hit, `/opt/homebrew/bin/spotuify`.
     - Remove any other copies that crept in: `~/.cargo/bin/spotuify` (stray `cargo install`), `~/.local/bin/spotuify` (install.sh / manual tarball). Do NOT touch the Homebrew one.
     - If a removed copy was the one on the live daemon (`spotuify daemon status` binary path) or was shadowing brew on `PATH`, stop that daemon and `spotuify daemon start` so the running daemon is the Homebrew binary.
     - Confirm: `spotuify --version` == released version AND `command -v spotuify` == `/opt/homebrew/bin/spotuify`.
  12. Report the final released version, public changelog URL, local skill sync status, single confirmed install path, and any install lag or failures.
- Release artifacts generated locally (`spotuify-v*.tar.gz`, `spotuify-v*.zip`, `Spotuify*.dmg`, checksums, generated Formula files) are not source files. Do not commit them. Delete or ignore them after verification.

## Core principles

1. **Player first**: If play/pause/seek/queue/device activation is flaky, the app is broken.
2. **CLI first**: The CLI is the canonical user, script, test, and agent surface. If a capability only exists in the TUI, it is incomplete.
3. **Daemon-backed**: TUI is a client, not the system. Music keeps playing after TUI exits. State changes — even optimistic ones — originate from the daemon.
4. **Local cache**: SQLite is the local source of truth for cached metadata. Spotify remains remote authority.
5. **Search is navigation**: Tantivy/local search is a first-class feature, not a UI filter bolted on later.
6. **Pipeable output**: JSON/JSONL/CSV/IDs output is a product feature.
7. **Safe mutations**: Broad/destructive mutations need dry-run or explicit documented reason why impossible.
8. **Agents use normal commands**: No hidden agent-only backdoor.
9. **Copy mxr first**: Reuse mxr architecture/plumbing before inventing new infrastructure.
10. **Correctness beats cleverness**: Plain Rust, explicit errors, bounded timeouts, boring persistence.

## Development principles

### CLI first, TUI supported

New capabilities should land in CLI first or at the same time as TUI. The CLI is the fastest path to verification, scripting, and agent use.

### Test with real command surfaces

Green unit tests are not enough. For user-facing work, verify with CLI commands that exercise the real flow.

Current checks:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
scripts/smoke.sh
```

`scripts/smoke.sh` uses the fake Spotify provider by default. Do not add tests or default agent smoke checks that repeatedly call Spotify's live API.

Live read-only Spotify API checks are opt-in only:

```bash
SPOTUIFY_LIVE_API=1 scripts/smoke.sh
```

Playback mutation smoke checks should be opt-in because they affect real playback.

### Wire both clients or wire neither

The target system has TUI and CLI as clients of the same daemon request. Every new protocol capability should have:

- daemon handler
- CLI subcommand
- TUI action if useful interactively
- output or event shape
- tests or smoke path

If a capability deliberately lacks a surface, document why in `docs/blueprint/13-decision-log.md`.

### Mutations must be previewable

Playlist creation, playlist edits, bulk likes, bulk follows, and batch queue operations need `--dry-run` where feasible. Dry-run should use the same selection path as the real mutation.

### Pipeable JSON is mandatory

Read/list/status/search surfaces must keep machine-readable output stable. Human table output is additive.

### Complete user journeys

A flow is not done until it reaches the user-visible outcome and reports success/failure. For example, "search works" means query parsing, result rendering, selection, play/queue/add actions, and errors are all handled through CLI and TUI.

### Bounded external dependencies

Auth file IO, Spotify Web API, embedded librespot, daemon IPC, and image loading must have bounded failure behavior. Never let TUI input, `doctor`, or CLI commands hang indefinitely.

## Crate dependency rules

1. `core` depends on nothing internal.
2. `protocol` depends only on `core`.
3. `store` and `search` depend only on `core`.
4. `spotify` maps Spotify Web API into core types. It does not depend on daemon, TUI, CLI, store, or search.
5. `player` owns device activation and embedded librespot (Spirc) orchestration.
6. `sync` depends on core/store/search/provider/player and orchestrates data flow.
7. `daemon` is the integration point.
8. `cli` and `tui` are clients. They must not depend on daemon/store/search/sync/provider internals.
9. Architectural seams are Cargo seams. Do not fake crate boundaries with `#[path]` includes.

## Copy-from-mxr implementation policy

Before implementing daemon, IPC, SQLite, Tantivy, output formats, mutation helpers, or TUI action plumbing, inspect mxr and copy/adapt the proven code path.

Reference docs:

- `docs/blueprint/14-reuse-strategy.md`
- `docs/implementation/08-mxr-reuse-map.md`

## Non-negotiables for contributors and agents

- Player reliability is not optional.
- CLI-first product surface.
- TUI is a client, not the system.
- Music keeps playing after TUI exits.
- SQLite cache is local truth; search index is rebuildable.
- JSON/JSONL output must stay pipeable.
- Mutations are dry-runnable where feasible.
- Provider-specific Spotify behavior stays below provider/player boundaries.
- Every external operation has a timeout.
- Copy mxr-proven infrastructure before inventing.

### Running tests

- **Inner dev loop: `scripts/cargo-nextest -p <crate>`.** Same reaping/target-dir isolation as `scripts/cargo-test`, but runs tests in parallel per-test processes and terminates hung tests via `.config/nextest.toml` slow-timeouts (a keychain prompt or stuck daemon fails one test instead of wedging the run). Filter while iterating: `scripts/cargo-nextest -p <crate> -E 'test(<substring>)'`. For type errors alone, `cargo check -p <crate>` (with `CARGO_TARGET_DIR=target-cli`) is faster than any test run.
- **Pre-merge gate: `scripts/cargo-test --workspace` + `scripts/smoke.sh`.** Nextest skips doctests, so the canonical `cargo test` runner remains the final word. Batch this once per wave/PR, not per edit.
- `scripts/cargo-test` reaps stale `cargo` processes and points `CARGO_TARGET_DIR` at `target-cli/`, isolating CLI cargo from rust-analyzer's locks on `target/`.
- Prefer `-p <crate>` over `--workspace` in either runner. The workspace has 18 packages; a full test/build commonly runs minutes and overruns agent Bash timeouts, leaving orphaned `cargo` holding the target-dir lock.
- Never pipe `cargo test` through `tail`/`head`/`grep` inside an agent Bash invocation. The pipeline can outlive the parent shell when the Bash tool times out; the orphaned `cargo` then blocks the next run. Capture full output, or use `--quiet`, or run via `scripts/cargo-test` which handles cleanup.
- If a run unexpectedly hangs, `pgrep -f 'cargo test'` first; zombies from prior turns are the most common cause.

## Settled design decisions

See `docs/blueprint/13-decision-log.md` for full context. Highlights:

- Daemon-backed, not TUI-owned.
- CLI is canonical.
- Spotify Connect device handles playback; Web API controls it.
- Local search is cache/Tantivy first, remote Spotify search as provider.
- Output formats are stable product contract.
- Lyrics are an optional provider, not a core Spotify Web API capability.
- TUI UX follows contextual action registry.
- Copy mxr before inventing shared infrastructure.

## Documentation map

- `ARCHITECTURE.md` - short architecture summary.
- `docs/blueprint/` - target architecture, product rules, decisions.
- `docs/implementation/` - phased execution plan.
- `CONTRIBUTING.md` - contributor workflow and checks.
