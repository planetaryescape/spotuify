---
title: "Quick Start"
description: "Run the TUI, play a search result, and use pipeable commands."
---

This page is the shortest path from a working install to music.

## Try without a Spotify account

Start an isolated `spotuify-demo` profile backed by local sample data:

```bash
spotuify demo
```

For CLI-only exploration without opening the TUI:

```bash
spotuify demo --no-tui
spotuify search "luther" --limit 3 --format json
spotuify demo status --format json
spotuify demo exit
spotuify demo reset
```

What you get: a separate `spotuify-demo` daemon and sample library that leave your real profile untouched.

## Open the TUI

```bash
spotuify
```

What you get: the player-first terminal UI. Press `/`, type a query, press `Enter`, then press `Enter` on a result to play it.
Home also has playable saved music and podcasts as soon as the cache is warm; if nothing is playing or the current item has ended, Space starts the selected item on Home, Search, Library, or Playlists.

## Play without the TUI

```bash
spotuify play "imagine dragons"
```

What you get: a mutation receipt. Use `--format json` when a script or agent needs to read it.

```bash
spotuify play "imagine dragons" --format json
```

## Pick with fzf

```bash
spotuify search "luther vandross" --type track --format ids \
  | fzf \
  | xargs spotuify play-uri
```

What you get: one Spotify URI selected from search and sent back into playback.

## Queue the first match

```bash
spotuify queue add --search "never too much"
spotuify queue --format json
```

## Add the current track to a playlist

```bash
spotuify playlist add-current "Coding"
```

## Use a dry-run before playlist writes

```bash
spotuify playlist add "Coding" spotify:track:4uLU6hMCjMI75M1A2tKUQC --dry-run
```

Commit after the preview looks right:

```bash
spotuify playlist add "Coding" spotify:track:4uLU6hMCjMI75M1A2tKUQC --yes
```

## Ask an agent for music

Prompt:

```text
Make me an upbeat but focused playlist. Use spotuify playlist plan,
resolve-tracks, then show playlist create --dry-run before changing Spotify.
```

Commands the agent should run:

```bash
spotuify playlist plan "upbeat but focused" --format json > plan.json
spotuify resolve-tracks --from plan.json --format jsonl > candidates.jsonl
spotuify playlist create "Upbeat Focus" --from candidates.jsonl --dry-run
```

## Import existing Last.fm history

Preview the import before writing analytics rows:

```bash
export SPOTUIFY_LASTFM_API_KEY="lastfm-api-key"
spotuify analytics import lastfm --user your-lastfm-user --from 2024-01-01 --format json
```

Commit after the fetched, resolved, and unresolved counts look right:

```bash
spotuify analytics import lastfm --user your-lastfm-user --from 2024-01-01 --apply --format json
```

## See Also

- [Search and Play](/guides/search-and-play/)
- [Queue and Playlists](/guides/queue-and-playlists/)
- [Import Last.fm History](/guides/import-lastfm-history/)
- [CLI Reference](/reference/cli/)
