# Changelog

All notable changes to the `canbus` crates are documented here. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the
crates follow [Semantic Versioning](https://semver.org/). All crates in the
workspace share one version.

## [Unreleased]

### Fixed

- `canbus` command-line tool: a malformed time zone with a multi-byte
  character, such as `+a€`, panicked instead of being reported as an error
  ([#65](https://github.com/noahridge/canbus-rs/issues/65)).

## [0.3.0] - 2026-12-21

These changes need attention when upgrading from 0.2:

- **Timestamps are Unix time.** `CanMessage::timestamp()` is now time since
  the Unix epoch on every backend. Differences between timestamps are
  unchanged; absolute values are not.
- **`Filter` is built from typed IDs.** Its variants are replaced by
  constructors that take `StandardId` / `ExtendedId`; see the migration
  table under *Changed*.
- **Error frames can't be sent.** `send` returns `Error::InvalidFrame` for
  them on every backend, so a program that forwards frames from one bus to
  another must skip them.
- **Lost frames are reported as error frames.** Programs that ignore error
  frames need no change; the others can check `CanMessage::is_overrun()`.
- **PCAN bus states and overruns are error frames too.** `recv` no longer
  returns `Error::BusOff` or `Error::Overrun` for them, so code that reacted
  to those errors should check `Bus::status()` or `is_overrun()`.
- **For backends:** `CanMessage::from_raw` returns a `Result`, and
  `BusStatus` and `ChannelInfo` are built with `new`.

### Added

- `BusConfig::receive_own_messages`: every backend can now deliver echoes
  of the frames a bus sends (flagged `MessageFlags::ECHO`, timestamped when
  transmitted), as transmit confirmation. Opening fails with
  `Error::Unsupported` when the driver or device can't deliver them.
  - `canbus-kvaser`: CANlib transmit acknowledgements (`canIOCTL_SET_TXACK`).
    A Kvaser bus opened with it can't be split (`Error::Unsupported`).
  - `canbus-pcan`: `PCAN_ALLOW_ECHO_FRAMES` (PCAN-Basic 4.6.0 and driver
    4.3.0 or later). The receive half of a split bus gets the transmit
    half's frames as echoes.
  - `canbus-socketcan` and `canbus-virtual` read the new setting; the
    `receive_own_messages` option they accepted in 0.2.0 still works.
- `Capabilities::echo` reports whether a bus delivers echoes.
- `BusConfig::wants_own_messages` for backends: the setting or the option.
- New crate `canbus-log`, re-exported as `canbus::logs` behind the `logs`
  feature ([#37](https://github.com/noahridge/canbus-rs/issues/37)):
  - the candump log format (`candump -L`), reader and writer, tested against
    can-utils (`candump`, `canplayer`, `log2long`, `log2asc`, `asc2log`);
  - `Record` (message, channel, Rx/Tx direction), `LogWriter`, `LogReader`,
    and `create` / `open`, which pick the format from the file extension;
  - `Recorder`, which records one or more buses to a log, echoes as Tx.
    With several buses it writes frames in timestamp order, holding them
    back for a short window (`RecorderBuilder::reorder_window`, 100 ms by
    default). Frames lost to a bus overrun, or dropped because the writer
    fell behind, are marked in the log with an overrun error frame, and
    recording goes on; memory use is bounded;
  - `Player`, which replays a log into a bus with the original timing,
    with speed, maximum gap, direction filter and channel routing.
    `Player::stop_on` ends a replay early, even in the middle of a pause.
- `canbus-log`: Vector ASC reader and writer (`.asc`)
  ([#38](https://github.com/noahridge/canbus-rs/issues/38)), checked
  against files from python-can and Kvaser kvlclib and round trips through
  python-can, kvlclib and can-utils `log2asc`/`asc2log`:
  - `TimeZone` for header dates (local time by default), set through
    `WriteOptions::time_zone` and the new `ReadOptions` / `open_with`;
  - `RotatingWriter`, which starts a new file by size or time, in any
    format, and never replaces an existing file (a taken name gets `-1`,
    `-2`, …);
  - `writer` and `reader`, which create a writer or reader for a `Format`
    on any output or input; `Format::ALL`.
- `canbus-log`: Vector BLF reader and writer (`.blf`), our own
  implementation with zlib from `miniz_oxide`
  ([#39](https://github.com/noahridge/canbus-rs/issues/39)). Reads
  `CAN_MESSAGE`, `CAN_MESSAGE2`, `CAN_FD_MESSAGE`, `CAN_FD_MESSAGE_64`,
  `CAN_ERROR_EXT` and `CAN_FD_ERROR_64`, skipping other objects; checked
  against files from python-can and Kvaser kvlclib and round trips through
  both. A cargo-fuzz target covers the reader.
- `canbus-log`: PEAK TRC reader and writer (`.trc`)
  ([#40](https://github.com/noahridge/canbus-rs/issues/40)). Reads every
  version from 1.0 to 3.0 (CAN and CAN FD; CAN XL is rejected) and writes
  2.1; checked against PEAK's examples and python-can's files, and round
  trips through python-can. Error frames keep their kind. The fuzz
  targets now cover the text readers too.
- New crate `canbus-cli`, the `canbus` command-line tool
  ([#41](https://github.com/noahridge/canbus-rs/issues/41)): `list`,
  `dump` (candump-style output, candump's filters including `j`,
  timestamps, `-L` log lines), `send` (cansend syntax), `record` (any
  format, several buses, rotation, Ctrl-C finishes the file), `play`
  (speed, maximum gap, loops, direction, channel routing by name or order,
  `--merge` to send several channels to one bus,
  `-k` to skip unreadable records) and `convert`. Buses are `INTERFACE:CHANNEL` or come
  from the `CAN_*` variables.
- `canbus-log`: `candump::parse_frame` and `candump::format_frame` for the
  candump frame syntax (`123#DEADBEEF`), and `Error::InvalidFrame`.
- `CanMessage::is_overrun`: true for an error frame that reports lost
  frames. Every backend that can lose frames (all but `virtual`) now
  delivers one just before the first frame received after a gap (see
  *Fixed*).
- `CanMessage::new_error` (for backends) and `CanMessage::with_echo`.
- `DataFrame`, `RemoteFrame` and `ErrorFrame` have accessors (`id`, `data`,
  `len`, `flags`, `timestamp`), so a `match` on `CanMessage` can use what it
  matched. The IDs of data and remote frames are typed.
- `canbus-pcan`: errors on the bus are received as error frames
  (`PCAN_ALLOW_ERROR_FRAMES`), as on the other backends. Set the
  `error_frames` option to `false` to turn them off.

### Changed

- **Breaking:** `CanMessage::from_raw` returns a `Result`. It rejects IDs and
  payloads that don't fit the frame format, and flags without exactly one of
  `STD` and `EXT`, with `Error::InvalidFrame`; before, it could build a
  standard frame with the ID `0x900`. Error frames aren't checked. The other
  constructors already took typed IDs.
- **Breaking:** error frames can't be sent: `send` returns
  `Error::InvalidFrame` on every backend, as it already did on SocketCAN.
  Before, Kvaser put a real error frame on the bus, disturbing its traffic,
  and PCAN sent a data frame. A program that forwards frames between buses
  must skip them (`CanMessage::is_error_frame`).
- **Breaking:** `canbus-pcan`: `recv` reports bus states (error counters at a
  limit, error passive, bus-off) and overruns as error frames, as the other
  backends do, instead of failing with `Error::BusOff`, `Error::Overrun` or
  `Error::Backend`.
- **Breaking:** `BusStatus` and `ChannelInfo` are `#[non_exhaustive]`.
  Backends build them with `BusStatus::new` and `ChannelInfo::new`.
- `CanMessage::typed_id` returns `None` for error frames, which have no CAN
  ID.
- `CanMessage::timestamp()` is now time since the Unix epoch, so frames
  from different buses and backends can be compared
  ([#34](https://github.com/noahridge/canbus-rs/issues/34)). Differences
  between timestamps are unchanged; printed values are not.
  - `canbus-kvaser`: the device clock is anchored to the host clock when the
    bus opens. Previously each handle counted from its own bus-on, so two
    Kvaser buses' timestamps didn't line up.
  - `canbus-virtual`: host clock, as Unix time, instead of time since the
    first bus opened.
  - `canbus-pcan`: PCAN-Basic counts from when the system started; the
    Unix time of boot, read from the host clock when the bus opens, is now
    added to every timestamp, as python-can does. A value that is already
    Unix time (a Linux driver set to wall-clock timestamps) is passed
    through. Not yet checked on PEAK hardware
    ([#26](https://github.com/noahridge/canbus-rs/issues/26)).
  - `canbus-socketcan` already reported Unix time.
- **Breaking:** `Filter` is built from typed IDs and its fields are private,
  so a filter can only name IDs that exist. `Filter::standard(0x900)` used
  to be accepted and match `0x100`. Backends read a filter with
  `Filter::kind()` (the new `FilterKind`, `#[non_exhaustive]`) and
  `Filter::is_extended()`. To migrate:

  | Before | After |
  |---|---|
  | `Filter::standard(0x100)` | `Filter::standard(StandardId::new(0x100).unwrap())`, or `Filter::exact(id)` for an `id` that is already typed |
  | `Filter::extended(0x1234_5678)` | `Filter::extended(ExtendedId::new(0x1234_5678).unwrap())` |
  | `Filter::CodeMask { code, mask, extended: false }` | `Filter::standard_mask(code, mask)`: `code` a `StandardId`, `mask` a `u16` |
  | `Filter::CodeMask { code, mask, extended: true }` | `Filter::extended_mask(code, mask)`: `code` an `ExtendedId` |
  | `Filter::Range { from, to, extended: false }` | `Filter::standard_range(from..=to)` |
  | `Filter::Range { from, to, extended: true }` | `Filter::extended_range(from..=to)` |
  | `match f { Filter::CodeMask { code, mask, extended } => … }` | `match f.kind() { FilterKind::CodeMask { code, mask } => …, _ => … }`, with `f.is_extended()` |

  `StandardId::new` and `ExtendedId::new` return `None` for an ID that
  doesn't fit, so a bad ID is caught where the number comes in. They are
  `const fn`, so a constant ID can be checked when the program is compiled.
  Mask bits above the ID width are cleared, which can't change what a
  filter matches.

### Fixed

- `Bus::recv` with software filters and a short or zero timeout returned
  `None` as soon as it had discarded one unwanted frame, although wanted ones
  were queued behind it. A program that polled until `None` read at most one
  unwanted frame per poll, fell behind the bus and finally lost frames.
- Lost frames weren't reported, or were easy to miss:
  - `canbus-socketcan` said nothing when the kernel dropped frames because
    the socket's buffer was full.
  - `canbus-kvaser` left CANlib's overrun flags on the next ordinary frame,
    where a filter could drop them with the frame.
  - `canbus-pcan` failed with `Error::Overrun`, and lost the frame that came
    with it.
- `canbus-pcan`: `recv` failed when the bus reached a warning limit or went
  error passive, and reported the return to normal as an error too. It also
  failed on messages the channel isn't set up for, such as CAN FD frames on a
  classic channel; these are now skipped. Not yet checked on PEAK hardware
  ([#26](https://github.com/noahridge/canbus-rs/issues/26)).
- `canbus-pcan`: on Linux, `recv` failed with `Error::Driver` when a signal
  the program handles interrupted it.
- `canbus-kvaser`: on Windows, timestamps jumped back by a whole period of
  the 32-bit timer (about 11.9 hours at 10 µs) when no frame arrived for
  longer than that. The wrap count is now recovered from the host clock.

### Known limitations

- `pcan` still hasn't been tested on PEAK hardware
  ([#26](https://github.com/noahridge/canbus-rs/issues/26)), including
  its new Unix timestamps, which assume the driver counts from boot on the
  host clock read here, and its new handling of bus errors and lost frames,
  which follows PEAK's documentation.
- The Kvaser changes were tested on Kvaser's virtual channels, not on a
  physical device.
- On macOS only the `virtual` backend can open a bus.

## [0.2.0] - 2026-12-19

### Added

- `Bus::split` divides a bus into `BusTx` and `BusRx` halves so one thread
  can send while another receives. On failure the bus is returned in a
  `SplitError`.
- `canbus-core`: the `CanTx` trait and `CanBus::split_tx`, which defaults to
  `Error::Unsupported`, so existing third-party backends keep compiling.
- `canbus-kvaser`: `KvaserBus::open_tx` / `KvaserTx` (a second CANlib handle
  for sending; local transmit echo is turned off on the receiving handle).
- `canbus-pcan`: `PcanBus::open_tx` / `PcanTx` (shares the channel handle).
- `canbus-virtual`: `VirtualBus::open_tx` / `VirtualTx`.
- `split` example.
- `canbus-socketcan`: Linux SocketCAN backend (interface `"socketcan"`),
  enabled by default in `canbus` through the `socketcan` feature. Classic and
  FD frames, exact kernel filters, error frames, kernel timestamps,
  `receive_own_messages`, netlink bus status, `detect` and `split`.
  Interface settings stay with `ip link`; a requested bitrate, data bitrate,
  FD or listen-only mode is checked against the interface when opening.
  ([#25](https://github.com/noahridge/canbus-rs/issues/25))

### Changed

- Minimum supported Rust version raised from 1.85 to 1.89, required by the
  `socketcan` crate (4.0) the SocketCAN backend is built on.
- On Linux, `canbus`'s default features now include `socketcan`, which adds
  the `socketcan` crate and its netlink dependencies to the build (nothing
  is added on other platforms). Use `default-features = false` to leave it
  out. `interfaces()` lists it, and `detect_available()` reports SocketCAN
  interfaces.

### Known limitations

- `pcan`, including its `split`, still hasn't been tested on PEAK hardware
  ([#26](https://github.com/noahridge/canbus-rs/issues/26)). Kvaser `split`
  was validated on Windows with Kvaser's virtual channels; `socketcan` is
  tested in CI on the kernel's `vcan` interfaces.
- On macOS only the `virtual` backend can open a bus.

## [0.1.0] - 2026-11-26

First release of the `canbus` crate family.

### Added

- `canbus`: facade with runtime backend selection (`Bus::open`,
  `Bus::open_with`, `Bus::from_env` with python-can's `CAN_*` variables),
  `interfaces()`, `detect_available()`, software filtering fallback and
  `embedded-can` impls. Cargo features `kvaser`, `pcan`, `virtual`
  (all default).
- `canbus-core`: the backend contract — `CanBus` (`Send`, not `Sync`),
  `CanMessage`, `BusConfig`, `Timing`, `Filter`, `Interface`, `Error` and the
  `EmbeddedCan` adapter.
- `canbus-kvaser`: Kvaser CANlib backend (Windows, Linux), loaded at runtime.
- `canbus-pcan`: PEAK PCAN-Basic backend (Windows, Linux), loaded at runtime.
- `canbus-virtual`: in-process virtual bus for tests and CI on any OS.
- Rust 2024 edition; minimum supported Rust version 1.85.

### Changed (relative to the unpublished `canlib` / `pcan` crates)

- Replaced the vendor-specific `Channel` / `PcanChannel` APIs with
  `BusConfig` + `CanBus`; see the migration table in `USER_GUIDE.md`.
- `CanMessage::len()` is the payload length in bytes and `dlc()` the DLC
  code on every backend; timestamps are `Duration`s.

### Fixed

- Kvaser range filters that weren't power-of-two aligned were translated to
  a code/mask accepting IDs outside the range.
- Function pointers now use the `__stdcall` ABI on 32-bit Windows.
- PCAN CAN FD frames reported the DLC code as their length.
- Kvaser timestamps were milliseconds but documented as microseconds.
- PCAN "channel in use" was reported as "invalid handle".
- The crates no longer fail to compile on platforms without vendor
  libraries (e.g. macOS); opening a bus reports `LibraryNotLoaded` instead.

### Known limitations

- The `pcan` backend has not been tested on PEAK hardware yet; its pure
  logic is unit-tested. Tracked in
  [#26](https://github.com/noahridge/canbus-rs/issues/26). The `kvaser`
  backend was validated on Windows with Kvaser's virtual channels (classic
  CAN, CAN FD, and a bus used from another thread).

[Unreleased]: https://github.com/noahridge/canbus-rs/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/noahridge/canbus-rs/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/noahridge/canbus-rs/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/noahridge/canbus-rs/releases/tag/v0.1.0
