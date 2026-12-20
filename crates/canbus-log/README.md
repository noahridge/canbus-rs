# canbus-log

CAN log files, recording and timed replay for the
[`canbus`](https://crates.io/crates/canbus) crate family.

- Read and write the candump log format (`candump -L`), compatible with
  Linux can-utils (`candump`, `canplayer`, `log2asc`).
- Read and write Vector ASC, compatible with CANalyzer/CANoe, Kvaser
  kvlclib, python-can and can-utils.
- `RotatingWriter` splits recordings into files by size or time.
- Vector BLF and PEAK TRC are planned.
- `Recorder` records one or more live buses, on any backend, to a log file,
  including the frames your application sends (as echoes).
- `Player` replays a log into any bus with the original timing.

Applications should use it through the facade:
`canbus = { version = "0.2", features = ["logs"] }`, then `canbus::logs`.

License: MIT
