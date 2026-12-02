# The tmux probe reports `Visible` from a background window

Status: fixed locally on 2026-12-02, not released. Found with tmux 3.7b at `f6d682a`. The sections below the heading "Without `-t`" describe that commit.

`tmux_window_visibility` runs `tmux display-message -p '#{window_active_clients}'` without `-t` (`crates/spotuify-tui/src/app.rs#L1250-L1255`). Its documentation says that a TUI in a background window must not count as visible (`#L1239-L1245`).

## Without `-t`, tmux answered for the active window

The test used a private tmux server with `-f /dev/null`, one attached client, active window 0 and background window 1. These commands ran inside the pane of window 1, where `TMUX_PANE` was `%1`.

| Command | Window | Pane | `window_active_clients` |
|---|---|---|---|
| `display-message -p` | 0 | `%0` | 1 |
| `display-message -p -t "$TMUX_PANE"` | 1 | `%1` | 0 |

`tmux_window_visibility("tmux")` returned `Visible` from window 1 in two separate runs. The expected result is `NotVisible`.

`Visible` permits the terminal graphics query. The code documentation describes lost keyboard input when nothing answers that query (`#L1180-L1189`). This test did not run the TUI, so it did not observe that effect.

The fake `tmux` in the unit test matches only the format string. It does not check for a target.

## Completion check

- The probe passes `-t` with the value of `TMUX_PANE`.
- A real private tmux server gives `NotVisible` from a background window and `Visible` from the active window.
- A missing `TMUX_PANE` has a defined result.

## The probe now targets the invoking pane

The probe passes `-t` with `TMUX_PANE`. Decision `D-057` in `docs/blueprint/13-decision-log.md` defines the result when that value is missing or is not a pane id.

A temporary test called `terminal_query_is_safe` inside panes of a private tmux 3.7b server. The server used `-f /dev/null`.

| State of the invoking pane | Result |
|---|---|
| No client attached | `NotVisible` |
| Active window | `Visible` |
| Inactive split in the active window | `Visible` |
| Background window | `NotVisible` |
| Other session with no client | `NotVisible` |
| Background window after the client moved to it | `Visible` |
| Active window after the client left it | `NotVisible` |
| `TMUX_PANE` unset, empty or `%999` | `Unknown` |
| `display-popup` | `Unknown` |
| Server stopped with `SIGSTOP` | `Unknown` after 504 ms, no probe process left |
| Same server after `SIGCONT` | `Visible` |

The test did not run the TUI or send a terminal graphics query.
