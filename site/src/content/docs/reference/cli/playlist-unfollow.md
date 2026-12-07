---
title: "spotuify playlist unfollow"
description: "Unfollow (effectively delete) a playlist you own."
---

<!-- generated: spotuify-cli-reference -->

## When to use it

Unfollow (effectively delete) a playlist you own.

## Examples

```bash
spotuify playlist unfollow "Old Playlist" --yes
```

## Help

```text
Unfollow (effectively delete) a playlist you own.

Some providers model deletion as the owner unfollowing a playlist. This is not reversible - the playlist and its track list are gone from your library.

Usage: spotuify playlist unfollow [OPTIONS] <PLAYLIST>

Arguments:
  <PLAYLIST>
          Playlist ID, URI, or exact name

Options:
      --dry-run
          Show the playlist without unfollowing it

      --log-format <LOG_FORMAT>
          Phase 13 (P13-A) - pick the daemon log format for this run. Also honoured via `SPOTUIFY_LOG_FORMAT`

          [possible values: text, json]

      --no-daemon-start
          Phase 13 (P13-H) - if set, the CLI never auto-starts the daemon. Errors with a clear hint when the daemon socket is missing

      --yes
          Commit the unfollow without an interactive prompt

  -o, --set <key.path=value>
          Phase 13 (P13-H) - one-shot TOML override (e.g. `-o player.bitrate=160`). Repeatable. Applies for this invocation only; the config file on disk is unchanged

      --provider <PROVIDER>
          Provider to target (defaults to the daemon's default provider)

      --format <FORMAT>
          Output format for the mutation receipt

          [default: table]
          [possible values: table, json, jsonl, csv, ids]

  -h, --help
          Print help (see a summary with '-h')
```
