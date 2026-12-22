# canbus-cli

`canbus`, a command-line tool for CAN buses, built on the
[`canbus`](https://crates.io/crates/canbus) crate. It does what can-utils
does on Linux (`candump`, `cansend`, `canplayer`, `log2asc`), but on
Windows, Linux and macOS, with Kvaser, PEAK PCAN, SocketCAN or the virtual
bus.

```sh
cargo install canbus-cli
```

## Commands

```sh
canbus list                                     # interfaces and the channels they see
canbus dump kvaser:0                            # print frames, like candump
canbus dump socketcan:can0,100:700 -t z -x      # with a filter, relative times, Rx/Tx
canbus send pcan:PCAN_USBBUS1 123#DEADBEEF      # send a frame, like cansend
canbus send kvaser:0 123##1DEADBEEF -D 2M       # a CAN FD frame with BRS
canbus record kvaser:0 kvaser:1 -o trace.blf    # record two channels until Ctrl-C
canbus record socketcan:can0 -o trace_{n}.asc --max-size 100M
canbus play trace.asc kvaser:0 -s 2             # replay twice as fast
canbus convert trace.blf trace.trc              # convert between formats
```

- A bus is `INTERFACE:CHANNEL`. Without one, the bus comes from the
  `CAN_INTERFACE`, `CAN_CHANNEL`, `CAN_BITRATE`, `CAN_DATA_BITRATE`, `CAN_FD`
  and `CAN_LISTEN_ONLY` environment variables. python-can reads the first
  three too.
- Every bus command takes `-b/--bitrate`, `-D/--data-bitrate` (which
  enables CAN FD), `--listen-only` and `-O key=value` interface options.
- Log formats follow the file extension: `.log` (candump), `.asc` (Vector
  ASC), `.blf` (Vector BLF) and `.trc` (PEAK TRC).
- `dump` filters follow candump: `id:mask`, `id~mask` (inverted) and `j`
  (every filter must pass), on SocketCAN's 32-bit `can_id`, so
  `12345678:DFFFFFFF` matches only that extended ID. A bare ID is an
  exact match. `-t a|A|d|z` adds timestamps, `-L` prints candump log lines,
  `-n` and `-T` stop after a number of frames or a quiet spell.
- `record` stops on Ctrl-C, after `-d/--duration` or after `-n` frames, and
  always finishes the file. `--max-size` and `--max-duration` start new
  files.
- `play` sends each channel of a candump log to the bus with the same
  channel name when every name matches one; otherwise channel 0 goes to the
  first bus, channel 1 to the second, and so on. With one bus, a log with
  frames on several channels is refused unless `--merge` sends them all
  to it. `-g/--max-gap` shortens pauses, `--loop` repeats,
  `--only rx|tx` picks a direction, `-k` skips unreadable records.
- `convert --in-zone/--out-zone` set the time zone of header dates (local
  by default; python-can uses UTC). `-k` skips bad records.

`canbus <command> --help` has the details. The `virtual` interface only
connects buses in one process, so between two `canbus` commands it carries
nothing; use it from tests.

License: MIT
