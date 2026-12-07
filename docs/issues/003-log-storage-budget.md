# Daily retention does not bound log storage

Status: resolved in `crates/spotuify-daemon/src/logging.rs`.

`BoundedLogWriter` replaces unbounded daily rotation with a cross-process file lock (`.spotuify-log.lock`), byte-capped active file (`spotuify.log`, default 10 MiB via `SPOTUIFY_LOG_MAX_SIZE_MB`), bounded rotated archive count (`spotuify.<seq>.log`, default 7 files via `SPOTUIFY_LOG_MAX_FILES`), `O_NOFOLLOW` and mode `0600` on Unix, and pruning of legacy `spotuify.log.YYYY-MM-DD` files within the same file budget.

Verified by unit tests in `crates/spotuify-daemon/src/logging.rs` and `src/main.rs` covering rollover below the configured byte cap, pruning of excess and legacy daily archives, invalid cap rejection, `read_tail` edge cases, and inode-aware `LogFollower` rotation continuity.
