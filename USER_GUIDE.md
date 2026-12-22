# canbus User Guide

## Contents

1. [Opening a bus](#opening-a-bus)
2. [Configuration](#configuration)
3. [Frames](#frames)
4. [Sending and receiving](#sending-and-receiving)
5. [Filters](#filters)
6. [Echoes (transmit confirmation)](#echoes-transmit-confirmation)
7. [Status and capabilities](#status-and-capabilities)
8. [Errors](#errors)
9. [Threads](#threads)
10. [Logs: recording and replay](#logs-recording-and-replay)
11. [The `canbus` command-line tool](#the-canbus-command-line-tool)
12. [Backend reference](#backend-reference)
13. [embedded-can](#embedded-can)
14. [Writing a backend](#writing-a-backend)
15. [Migrating from the `canlib` / `pcan` crates](#migrating-from-the-canlib--pcan-crates)

## Opening a bus

Every bus is described by a `BusConfig`: an **interface** (backend) name, a
**channel** in that backend's format, and settings.

```rust
use canbus::{Bus, BusConfig};

let bus = Bus::open(&BusConfig::new("kvaser", "0").bitrate(500_000))?;
let bus = Bus::open(&BusConfig::new("pcan", "PCAN_USBBUS1").bitrate(500_000))?;
let bus = Bus::open(&BusConfig::new("virtual", "vcan0"))?;
# Ok::<(), canbus::Error>(())
```

Other ways to open:

- `Bus::from_env()` — reads `CAN_INTERFACE`, `CAN_CHANNEL` and `CAN_BITRATE`,
  as python-can does, and `CAN_DATA_BITRATE`, `CAN_FD` and
  `CAN_LISTEN_ONLY`, which python-can doesn't read.
  `canbus::config_from_lookup` does the same from any key/value source.
- `Bus::open_with(&some_crate::INTERFACE, &config)` — a backend that isn't
  compiled into `canbus`.
- `Bus::from_backend("name", backend_bus)` — wrap a backend bus you opened
  directly.

Discover what's available:

```rust
for interface in canbus::interfaces() {
    println!("{}: {}", interface.name, interface.description);
}
for ch in canbus::detect_available() {
    let bus = canbus::Bus::open(&ch.config().bitrate(500_000))?;
    # let _ = bus;
}
# Ok::<(), canbus::Error>(())
```

A bus is on-bus as soon as it's open. It goes off-bus on `shutdown()` or
when dropped.

## Configuration

```rust
use canbus::{BusConfig, Timing};

let cfg = BusConfig::new("pcan", "PCAN_USBBUS1")
    .bitrate(500_000)          // nominal bitrate, bit/s
    .fd(2_000_000)             // enable CAN FD with this data bitrate
    .listen_only(false)        // silent mode: no TX, no ACKs
    .receive_own_messages(false) // echo sent frames back (see below)
    .option("key", "value");   // backend-specific options (see below)

// Explicit timing instead of a preset (tseg1 includes the propagation segment):
let cfg = BusConfig::new("kvaser", "0").timing(Timing {
    clock_hz: 80_000_000, brp: 10, tseg1: 12, tseg2: 3, sjw: 1,
});
```

Standard bitrates map to each vendor's presets. Rates without a preset either
let the driver derive timing (Kvaser) or return `Error::InvalidConfig`
explaining what to set instead.

## Frames

`CanMessage` is an enum of `Data`, `Remote` and `Error` frames.

```rust
use canbus::{Brs, CanMessage, ExtendedId, StandardId};

let classic = CanMessage::new(StandardId::new(0x123).unwrap(), &[1, 2, 3])?;
let fd = CanMessage::new_fd(ExtendedId::new(0x18DA_F110).unwrap(), &[0; 21], Brs::On)?;
let rtr = CanMessage::new_remote(StandardId::new(0x7DF).unwrap(), 8)?;

assert_eq!(fd.len(), 24);   // payload bytes (padded up to a valid FD length)
assert_eq!(fd.dlc(), 12);   // the 4-bit DLC code
# Ok::<(), canbus::Error>(())
```

- `id()` is the raw identifier; `typed_id()` returns an `embedded_can::Id`.
- `len()` is always bytes and `dlc()` always the DLC code, on every backend.
- `timestamp()` is set on received frames: time since the Unix epoch, as a
  `Duration`, so frames from different buses and backends line up with each
  other and with `SystemTime::now()`. Hardware timestamps are mapped onto
  the host clock when the bus opens; they keep the device's precision but
  drift from the host clock by tens of ppm.
- `is_echo()` marks a frame this bus transmitted, when echoes are enabled.

## Sending and receiving

Timeouts follow one rule everywhere: `None` waits forever,
`Some(Duration::ZERO)` never blocks, `Some(d)` waits up to `d`.

```rust
use std::time::Duration;
use canbus::CanBus;
# fn demo(bus: &mut canbus::Bus, msg: &canbus::CanMessage) -> canbus::Result<()> {
bus.send(msg, Some(Duration::from_millis(100)))?;   // waits for TX-queue space

match bus.recv(Some(Duration::from_secs(1)))? {
    Some(frame) if frame.is_error_frame() => eprintln!("bus error: {:?}", frame.flags()),
    Some(frame) => println!("{:X}: {:02X?}", frame.id(), frame.data()),
    None => println!("timeout"),
}
# Ok(()) }
```

`send` returns `Error::TxQueueFull` (zero timeout) or `Error::Timeout` when
the transmit queue stays full. With a zero timeout, calling `recv` until it
returns `None` empties the receive queue.

### Bus errors and lost frames

Bus errors arrive from `recv` as **error frames**, not as `Err`, and the bus
goes on receiving after them. `flags()` says what happened, as far as the
backend knows (`ERR_STUFF`, `ERR_CRC`, …).

Lost frames are reported the same way. Drivers queue the frames a program
hasn't read yet, and drop new ones when the queue is full. The first frame
received after such a gap is preceded by an error frame for which
`is_overrun()` is true:

```rust
use canbus::{CanBus, CanTx};
# fn demo(rx: &mut canbus::BusRx, other: &mut canbus::BusTx) -> canbus::Result<()> {
while let Some(frame) = rx.recv(None)? {
    if frame.is_overrun() {
        eprintln!("frames were lost here");
    }
    if frame.is_error_frame() {
        continue; // describes this bus; it can't be sent on another
    }
    other.send(&frame, None)?;
}
# Ok(()) }
```

- `ERR_SW_OVERRUN` means the program read too slowly, and `ERR_HW_OVERRUN`
  that the CAN controller or device lost frames. Many devices can't tell, and
  Kvaser usually sets both.
- Nothing is reported until a frame arrives after the gap, and no backend
  says how many frames were lost.
- To avoid losses, read in a thread of its own (see [Threads](#threads)).
- The `virtual` backend's queues are unbounded, so it never loses frames.

Error frames can't be sent: `send` returns `Error::InvalidFrame`. A program
that forwards frames from one bus to another must skip them, as above.

## Filters

```rust
use canbus::{CanBus, ExtendedId, Filter, StandardId};
# fn demo(bus: &mut canbus::Bus) -> canbus::Result<()> {
let id = |raw| StandardId::new(raw).expect("11-bit ID");
bus.set_filters(&[
    Filter::standard(id(0x7E8)),
    Filter::standard_range(id(0x100)..=id(0x1FF)),
    Filter::extended_mask(ExtendedId::new(0x18DA_F100).unwrap(), 0x1FFF_FF00),
])?;
bus.set_filters(&[])?; // accept everything again
# Ok(()) }
```

Filters take typed IDs, so they can only name IDs that exist; checking a
raw number is `StandardId::new`'s job, which returns `None` for anything over
`0x7FF`. A frame passes if **any** filter matches; error frames always pass. Backends
apply what their hardware can and report `FilterSupport::Software` when it
isn't exact; `Bus` then filters the rest in software, so results are
identical on every backend.

## Echoes (transmit confirmation)

`send` returning `Ok` means the frame was queued, not that it reached the
bus: it can still lose arbitration repeatedly, go unacknowledged, or be
dropped at bus-off. Open with `receive_own_messages(true)` and every frame
the bus sends comes back from `recv` as an **echo** once it has actually
been transmitted:

```rust
use std::time::Duration;
use canbus::{Bus, BusConfig, CanBus, CanMessage, StandardId};

let mut bus = Bus::open(&BusConfig::new("virtual", "vcan0").receive_own_messages(true))?;
assert!(bus.capabilities().echo);

bus.send(&CanMessage::new(StandardId::new(0x7E0).unwrap(), &[0x02, 0x10, 0x01])?, None)?;
let echo = bus.recv(Some(Duration::from_secs(1)))?.expect("echo");
assert!(echo.is_echo());
println!("on the bus at {:?}", echo.timestamp());
# Ok::<(), canbus::Error>(())
```

- An echo has the frame's ID and data, `MessageFlags::ECHO`, and the
  transmit time as its timestamp, so traces can interleave sent and
  received frames in bus order. Protocol stacks such as ISO-TP use it as
  transmit confirmation.
- Echoes go through receive filters like any other frame.
- Every backend supports it: SocketCAN (`CAN_RAW_RECV_OWN_MSGS`), Kvaser
  (CANlib transmit acknowledgements), PCAN (`PCAN_ALLOW_ECHO_FRAMES`, needs
  PCAN-Basic 4.6.0 and driver 4.3.0 or later) and the virtual bus. If the
  driver or device can't deliver echoes, opening fails with
  `Error::Unsupported` instead of silently delivering none.
- It is off by default: a busy sender receives twice the traffic.
- The `receive_own_messages` *option* (`.option("receive_own_messages",
  "true")`) accepted by `socketcan` and `virtual` in 0.2 still works.

## Status and capabilities

```rust
use canbus::{BusState, CanBus};
# fn demo(bus: &canbus::Bus) -> canbus::Result<()> {
let status = bus.status()?;
if status.state == BusState::BusOff { /* … */ }
if let Some(c) = status.error_counters { println!("TEC {} REC {}", c.tx, c.rx); }

let caps = bus.capabilities();
println!("FD: {}, hardware filters: {}, echo: {}", caps.fd, caps.hardware_filters, caps.echo);
# Ok(()) }
```

## Errors

All calls return `canbus::Result<T>` with a vendor-neutral `canbus::Error`.
Common variants: `LibraryNotLoaded`, `UnknownInterface`, `ChannelNotFound`,
`ChannelInUse`, `InvalidConfig`, `InvalidFrame`, `Unsupported`, `Timeout`,
`TxQueueFull`, `BusOff`, `Shutdown`. Anything else is
`Error::Backend { interface, code, message }` with the vendor's own code and
message text.

## Threads

Every bus is `Send` but not `Sync`: you can move a bus to another thread,
but not use one bus from two threads at once. This matches vendor rules
(Kvaser forbids concurrent calls on one handle).

To send and receive at the same time, `split()` the bus into a transmit half
(`BusTx`) and a receive half (`BusRx`) and give each its own thread:

```rust
use std::time::Duration;
use canbus::{Bus, BusConfig, CanMessage, CanTx, StandardId};

let (mut tx, mut rx) = Bus::open(&BusConfig::new("virtual", "vcan0"))?.split()?;

let heartbeat = std::thread::spawn(move || -> canbus::Result<()> {
    let id = StandardId::new(0x700).unwrap();
    for n in 0u8..3 {
        tx.send(&CanMessage::new(id, &[n])?, None)?;
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
});

while let Some(msg) = rx.recv(Some(Duration::from_millis(500)))? {
    println!("{:X}: {:02X?}", msg.id(), msg.data());
}
heartbeat.join().unwrap()?;
# Ok::<(), canbus::Error>(())
```

- The receive half keeps the bus's filters (`rx.set_filters` changes them).
- Frames sent on `tx` are not received by `rx`, unless the bus was opened
  with `receive_own_messages`; then `rx` receives them as echoes (except on
  Kvaser, which can't split such a bus; see below).
- Shutting down or dropping one half leaves the other working.
- `split` fails with `Error::Unsupported` on a backend that can't split; the
  `SplitError` hands the bus back (`?` converts it to the plain `Error`).

How each backend splits:

| Backend | How |
|---|---|
| `kvaser` | Opens a second CANlib handle on the channel for `tx` and turns local transmit echo off on the `rx` handle. As a result, `rx` also doesn't receive frames sent by other applications on the same computer with that channel open (e.g. CanKing); frames from the bus itself are unaffected, and those applications still see frames sent on `tx`. A bus opened with `receive_own_messages` can't be split (`Error::Unsupported`): CANlib sends transmit acknowledgements to the handle that sent the frame. |
| `socketcan` | Shares the bus's socket (reads and writes on one socket can run on different threads). Other programs, such as `candump`, still see frames sent on `tx`. With `receive_own_messages`, `rx` gets them as echoes. |
| `pcan` | Shares the one channel handle (PCAN-Basic allows one per channel per process and is thread-safe). The channel closes when both halves are gone. With `receive_own_messages`, `rx` gets `tx`'s frames as echoes. |
| `virtual` | Adds a send-only endpoint. With `receive_own_messages`, `rx` gets `tx`'s frames as echoes. |

## Logs: recording and replay

With the `logs` feature (`canbus = { version = "0.3", features = ["logs"] }`),
`canbus::logs` reads and writes log files, records live buses and replays
logs with their original timing. The format is chosen from the file
extension:

| Extension | Format | Written and read by |
|---|---|---|
| `.log` | candump log format | can-utils `candump -L`, `canplayer`, `log2asc` |
| `.asc` | Vector ASC | CANalyzer, CANoe, Kvaser kvlclib, python-can, can-utils `log2asc`/`asc2log` |
| `.blf` | Vector BLF | CANalyzer, CANoe, Kvaser kvlclib, python-can |
| `.trc` | PEAK TRC | PCAN-View, PCAN-Explorer, python-can |

```rust
use std::time::Duration;
use canbus::{Bus, BusConfig, CanMessage, CanTx, StandardId};
use canbus::logs::{Direction, Player, Recorder, WriteOptions, create, open};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
// Record: echoes put the frames this node sends in the log too, marked Tx.
// Split the bus to send on `tx` while the recorder reads `rx`.
let bus = Bus::open(&BusConfig::new("virtual", "vcan0").receive_own_messages(true))?;
let (mut tx, rx) = bus.split()?;
let writer = create("trace.log", &WriteOptions::new().channel_names(["vcan0"]))?;
let recorder = Recorder::start(rx, writer);
tx.send(&CanMessage::new(StandardId::new(0x123).unwrap(), &[1, 2])?, None)?;
std::thread::sleep(Duration::from_millis(100));
let recording = recorder.stop()?;
println!("{} frames", recording.frames);

// Read.
for record in open("trace.log")? {
    let record = record?;
    println!("{:?} {:?} {:X}", record.timestamp(), record.direction, record.message.id());
}

// Replay into another bus, twice as fast, without the frames we sent.
let mut out = Bus::open(&BusConfig::new("virtual", "replay"))?;
Player::new().speed(2.0).only(Direction::Rx).play(open("trace.log")?, &mut out)?;
# Ok(()) }
```

- A `Record` is a `CanMessage` plus its `channel` (0-based) and `direction`
  (`Rx`, or `Tx` for echoes). Timestamps are Unix time whatever the file
  stores.
- `Recorder` records any `CanBus` or a split bus's `BusRx`, and `stop()`
  hands it back. `Recorder::builder().bus(0, a).bus(1, b).start(writer)`
  records several buses as channels; each is read on its own thread. The
  file is flushed whenever the bus is quiet for 50 ms.
- `Player` plans send times from the start of the replay, so delays don't
  add up. `max_gap` shortens long pauses; `play_with` routes channels to
  different buses through a closure. Error frames are skipped.
- candump details: microsecond timestamps; ` T`/` R` markers as with
  `candump -x` (`CandumpWriter::directions(false)` drops them); channel
  names come from `WriteOptions::channel_names` (default `can0`, `can1`, …).
  Error frames are written in SocketCAN's encoding: SocketCAN's own error
  frames keep their bytes, other backends' are encoded from their
  `MessageFlags`.
- ASC details: header dates are local time, as every tool that writes ASC
  uses; read files from another zone with
  `open_with(path, &ReadOptions::new().time_zone(TimeZone::Offset(secs)))`
  or `TimeZone::Utc` (and set `WriteOptions::time_zone` to write them).
  The header is dated at the first record's millisecond and offsets keep
  microseconds, so timestamps read back exactly to the microsecond. The
  reader accepts the variants CANalyzer, CANoe 7, kvlclib, python-can and
  can-utils write and skips non-CAN events; error frames carry no detail.
- BLF details: compressed (zlib) like Vector's tools; `BlfWriter::compression`
  sets the level. The header's start time is local time like ASC's, but
  python-can writes and reads it as UTC, so use `TimeZone::Utc` for files
  that go to or come from python-can. Error frames keep their kind (stuff,
  form, CRC) and nothing else.
- TRC details: every version from 1.0 to 3.0 is read (CAN XL lines are
  rejected); version 2.1 is written, as PCAN-Explorer 6 and python-can
  do. Start times are local time, and python-can's are UTC, as with BLF.
  Offsets keep microseconds and the start time milliseconds, so
  timestamps read back exactly to the microsecond. Status, error counter
  and event lines are skipped; error frames keep their kind.
- `RotatingWriter` starts a new file by size (`max_size`) or by time
  (`max_duration`, measured with record timestamps), in any format:

  ```rust
  use std::time::Duration;
  use canbus::logs::{Recorder, RotatingWriter, WriteOptions};
  # fn demo(rx: canbus::BusRx) -> canbus::logs::Result<()> {

  // trace-20261219-140501.asc, trace-20261219-150501.asc, …
  let writer = RotatingWriter::new("trace-{time}.asc", &WriteOptions::new())?
      .max_size(100 << 20)
      .max_duration(Duration::from_secs(3600));
  let recorder = Recorder::start(rx, writer);
  # Ok(()) }
  ```

  `{n}` in the name numbers the files instead; a name with neither gets
  `_000`, `_001`, … before the extension.

## The `canbus` command-line tool

The `canbus-cli` crate builds a `canbus` binary (`cargo install
canbus-cli`) that does what can-utils does, on any backend and OS:

```sh
canbus list                                     # interfaces and the channels they see
canbus dump kvaser:0,123:7FF -t z               # print frames with a filter, like candump
canbus send pcan:PCAN_USBBUS1 123#DEADBEEF      # send frames in candump syntax, like cansend
canbus record kvaser:0 kvaser:1 -o trace.blf    # record until Ctrl-C (or -d 10m, -n 1000)
canbus play trace.asc socketcan:can0 -s 2       # replay twice as fast
canbus convert trace.blf trace.trc              # convert between log formats
```

A bus is `INTERFACE:CHANNEL`; without one, the tool reads the `CAN_*`
variables of [`config_from_env`](#configuration). `-b`, `-D` (CAN FD data
bitrate), `--listen-only` and `-O key=value` configure every bus a command
opens. `record` accepts `--max-size` and `--max-duration` for
`RotatingWriter`. `play` sends a candump log's channels to the buses with
the same channel names, or else channel *n* to the *n*th bus. With a single
bus, a log with frames on several channels needs `--merge`, which sends them
all to it. `dump` filters follow candump (`id:mask`, `id~mask`, `j`).
`canbus <command> --help` lists the rest.

The candump frame syntax the tool takes and prints is available to
programs as `canbus::logs::candump::parse_frame` and `format_frame`.

## Backend reference

### `kvaser`

- **Channel:** CANlib channel index (`"0"`, `"1"`, …).
- **Bitrates:** presets for 1M, 500k, 250k, 125k, 100k, 83.3k, 62.5k, 50k,
  10k; other rates are derived by CANlib. FD data presets: 500k, 1M, 2M, 4M,
  8M (80 % sample point).
- **Options:** `accept_virtual` (default `true`), `exclusive` (`false`),
  `fd_non_iso` (`false`).
- **Echoes:** `receive_own_messages` turns on CANlib transmit
  acknowledgements; a bus opened with it can't be split.
- **Timestamps:** Unix time from the device clock, 10 µs resolution where
  supported, else 1 ms. Each handle's timer starts when it goes on bus; the
  crate anchors it to the host clock then.
- **Library:** `canlib32.dll` / `libcanlib.so`; override with `CANLIB_SDK_DIR`
  (`bin_x64` / `Bin` on Windows, `lib` on Linux).

### `pcan`

> **Not yet tested on PEAK hardware.** The pure logic is unit-tested, but the
> calls into PCAN-Basic haven't been run against a real adapter. Please report
> results, passing or failing, in
> [#26](https://github.com/noahridge/canbus-rs/issues/26).

- **Channel:** `PCAN_USBBUS1`–`16`, `PCAN_PCIBUS1`–`16`, `PCAN_LANBUS1`–`16`,
  or a raw handle (`0x51`).
- **Bitrate is required.** Classic presets: 1M, 800k, 500k, 250k, 125k, 100k,
  95k, 83k, 50k, 47k, 33k, 20k, 10k, 5k; explicit classic timing must use the
  8 MHz SJA1000 clock. FD presets (80 MHz clock): nominal 125k/250k/500k/1M,
  data 500k/1M/2M/4M/8M.
- **Options:** `error_frames` (default `true`): receive errors on the bus
  (bit, form, stuff, …) as error frames, if the device reports them. Changes
  of the bus state, such as bus-off, are always received.
- **Echoes:** `receive_own_messages` sets `PCAN_ALLOW_ECHO_FRAMES`
  (PCAN-Basic 4.6.0 and driver 4.3.0 or later).
- **Timestamps:** Unix time, 1 µs resolution. PCAN-Basic counts from when
  the system started; the Unix time of boot, taken from the host clock when
  the bus opens, is added to each timestamp.
- **Not supported:** `flush_tx` (PCAN's only flush also drops received frames).
- **Library:** `PCANBasic.dll` / `libpcanbasic.so`; override with
  `PCAN_SDK_DIR` (`x64` / `x86` on Windows).

### `socketcan`

- **Channel:** a Linux network interface name: `can0`, `vcan0`, `slcan0`, ….
  Linux only; elsewhere opening fails with `Error::LibraryNotLoaded`.
- **Bitrate, CAN FD and listen-only are set with `ip link`**, not by
  `canbus` (changing them needs `CAP_NET_ADMIN`):

  ```sh
  sudo ip link set can0 down
  sudo ip link set can0 type can bitrate 500000 dbitrate 2000000 fd on
  sudo ip link set can0 up
  ```

  A bitrate in the config is optional. If you give one (or a data bitrate,
  `fd`, or `listen_only`), opening checks the interface and fails with
  `Error::InvalidConfig` naming the `ip link` command to run when it doesn't
  match. Settings an interface doesn't report, such as a `vcan`'s bitrate,
  aren't checked. Opening also fails if the interface is down.
- **Virtual interfaces:** `sudo modprobe vcan && sudo ip link add dev vcan0
  type vcan && sudo ip link set vcan0 mtu 72 up` (MTU 72 enables CAN FD).
- **Options:** `error_frames` (default `true`).
- **Echoes:** `receive_own_messages` sets `CAN_RAW_RECV_OWN_MSGS`.
- **Filters:** applied by the kernel exactly (up to 512); ID ranges that
  aren't an aligned power-of-two block fall back to software.
- **Timestamps:** kernel receive time, since the Unix epoch.
- **Receive queue:** the socket's buffer, which a program that stops reading
  on a busy bus can fill in a fraction of a second.
  `sysctl net.core.rmem_default` sets its size.
- **Status:** controller state and error counters over netlink;
  `BusState::Unknown` for interfaces without a controller (`vcan`).
- **Not supported:** `flush_tx`.

### `virtual`

- **Channel:** any string. Every bus on the same name in the process is
  connected.
- Classic CAN unless the config enables FD; sending FD frames on a classic
  bus fails as it would on hardware.
- **Echoes:** `receive_own_messages` delivers echoes as soon as a frame is
  sent.
- **Timestamps:** host clock, as Unix time, when the frame is sent.

## embedded-can

`Bus` implements `embedded_can::blocking::Can` and `embedded_can::nb::Can`.
For any other `CanBus`, wrap it: `canbus::EmbeddedCan(my_bus)`. Error frames
surface as `EmbeddedCanError::Bus` with the decoded `embedded_can::ErrorKind`.

## Writing a backend

Depend on `canbus-core`, implement `CanBus` for your bus type, and export a
descriptor:

```rust
use canbus_core::{BusConfig, CanBus, ChannelInfo, Interface, Result};

fn open(config: &BusConfig) -> Result<Box<dyn CanBus>> {
    # let _ = config; unimplemented!()
    // Ok(Box::new(MyBus::open(config)?))
}

fn detect() -> Result<Vec<ChannelInfo>> {
    Ok(Vec::new())
}

pub const INTERFACE: Interface = Interface::new("mybackend", "My CAN adapter", open, detect);
```

Users open it with `canbus::Bus::open_with(&mybackend::INTERFACE, &config)`.
Follow the trait's timeout, filter and threading rules; `canbus_core::Deadline`
helps with polling loops. Build received frames with `CanMessage::from_raw`,
which rejects IDs and payloads that don't fit the frame format, and report
lost frames with `CanMessage::new_error(MessageFlags::ERR_SW_OVERRUN)`. The `canbus-virtual` crate is a compact reference
implementation.

## Migrating from the `canlib` / `pcan` crates

| Before | After |
|---|---|
| `canlib::Channel::open(0, OpenFlags::ACCEPT_VIRTUAL)` + `set_bitrate` + `bus_on` | `Bus::open(&BusConfig::new("kvaser", "0").bitrate(500_000))` |
| `pcan::PcanChannel::open(PcanBus::Usb(1))` + `set_bitrate` + `bus_on` | `Bus::open(&BusConfig::new("pcan", "PCAN_USBBUS1").bitrate(500_000))` |
| `Bitrate::Rate500K` / `FdBitrate::Rate2M80P` | `.bitrate(500_000)` / `.fd(2_000_000)` |
| `ch.write(&msg)` / `ch.write_wait(&msg, t)` | `bus.send(&msg, Some(Duration::ZERO))` / `bus.send(&msg, Some(t))` |
| `ch.read()` → `Err(CanError::NoMsg)` | `bus.recv(Some(Duration::ZERO))` → `Ok(None)` |
| `ch.read_wait(t)` → `Err(CanError::Timeout)` | `bus.recv(Some(t))` → `Ok(None)` |
| `ch.set_acceptance_filter(&f)` | `bus.set_filters(&[f])` |
| `ch.read_status()` / `read_error_counters()` | `bus.status()` |
| `set_output_control(DriverType::Silent)` | `.listen_only(true)` |
| `msg.dlc()` (bytes) | `msg.len()` (bytes); `msg.dlc()` is now the DLC code |
| `msg.timestamp()` → `Option<u64>` | `Option<Duration>` |
| `CanError` | `Error` |
| `can_core::mock::MockChannel` | the `virtual` interface |

Removed with no direct replacement: `read_specific`, `write_sync`, bus
statistics, raw handles and vendor status-code helpers. These were
Kvaser-only; open an issue if you need one back in a vendor-neutral form.
