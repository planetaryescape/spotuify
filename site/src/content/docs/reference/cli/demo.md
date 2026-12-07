---
title: "spotuify demo"
description: "Run spotuify against an isolated fake-provider sandbox without a real account"
---

<!-- generated: spotuify-cli-reference -->

## When to use it

Run spotuify against an isolated fake-provider sandbox without a real account

## Examples

```bash
spotuify demo
```

## Help

```text
Run spotuify against an isolated fake-provider sandbox without a real account

Usage: spotuify demo [OPTIONS] [COMMAND]

Commands:
  status  Show whether demo mode is active and where its isolated profile lives
  exit    Stop the demo daemon and return commands to your normal profile
  reset   Stop the demo daemon and wipe the isolated demo profile
  help    Print this message or the help of the given subcommand(s)

Options:
      --log-format <LOG_FORMAT>  Phase 13 (P13-A) - pick the daemon log format for this run. Also honoured via `SPOTUIFY_LOG_FORMAT` [possible values: text, json]
      --no-daemon-start          Phase 13 (P13-H) - if set, the CLI never auto-starts the daemon. Errors with a clear hint when the daemon socket is missing
  -o, --set <key.path=value>     Phase 13 (P13-H) - one-shot TOML override (e.g. `-o player.bitrate=160`). Repeatable. Applies for this invocation only; the config file on disk is unchanged
      --no-tui                   Start the isolated demo daemon without opening the TUI
  -h, --help                     Print help
```
