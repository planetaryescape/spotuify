# The tmux probe test returns `Unknown` when macOS scans a new fake `tmux`

Status: worked around in the test fixture on 2026-12-02. Production code and the 500 ms `TMUX_PROBE_TIMEOUT` did not change.

`the_tmux_probe_is_bounded_and_leaves_no_child_behind` failed twice at `f6d682a`. The full workspace run got `Unknown` from the fake that answers `0`. An isolated run got `Unknown` from the fake that answers `1`. Those two runs did not record a reason.

## The first run of a new fake can take more than 500 ms

The test writes each fake `tmux` as a new executable file. The test Mac ran macOS 27.0.1. While a script created and ran new executable files, `syspolicyd` logged `GK performScan` and `GK evaluateScanResult`.

A temporary test sent 100 fakes with unique content through `tmux_window_visibility`. It also sent 100 warmed fakes in the same loop. The load average was about 100 to 210.

| Fake | `Visible` | `Unknown` | Median | p90 | Maximum |
|---|---|---|---|---|---|
| First run | 98 | 2 | 341 ms | 422 ms | 507 ms |
| Warmed | 100 | 0 | 8 ms | 53 ms | 146 ms |

Temporary logging gave the same reason for both `Unknown` results: `Err(Elapsed(()))`, after 504 ms and 506 ms.

A separate Python comparison ran 40 new files of each kind at nice 10.

| How the new file ran | Median | Maximum |
|---|---|---|
| Directly, first run | 305 ms | 643 ms |
| As `/bin/sh <file>` | 6 ms | 8 ms |

## The fixture runs each fake once before the probe

`FakeTmux::new` runs the new file with the argument `warm-up` and waits for it to exit. This run has no 500 ms limit. The probe then runs the same file under the production limit.

A warmed fake can still fail if the machine delays it for more than 500 ms.

Remove the warm-up when the test no longer runs newly written executables.
