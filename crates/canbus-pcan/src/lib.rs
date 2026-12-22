//! PEAK PCAN-Basic backend for the [`canbus`](https://docs.rs/canbus) crate
//! family.
//!
//! Applications normally use this through `canbus::Bus` with interface name
//! `"pcan"`; depend on this crate directly only to skip the facade.
//!
//! **Not yet tested on PEAK hardware.** Please report results, passing or
//! failing, in [#26](https://github.com/noahridge/canbus-rs/issues/26).
//!
//! PCAN-Basic (`PCANBasic.dll` on Windows, `libpcanbasic.so` on Linux) is
//! loaded at runtime the first time a bus is opened. Set `PCAN_SDK_DIR` to
//! load it from a non-standard location. On platforms PEAK doesn't support,
//! opening fails with
//! [`Error::LibraryNotLoaded`](canbus_core::Error::LibraryNotLoaded).
//!
//! # Configuration
//!
//! - **Channel:** a PCAN-Basic channel name — `PCAN_USBBUS1`..`16`,
//!   `PCAN_PCIBUS1`..`16`, `PCAN_LANBUS1`..`16` (case-insensitive) — or a
//!   raw handle such as `0x51`. Use [`detect`] to list channels.
//! - **Bitrate (required):** classic CAN uses PCAN's presets (1M, 800k, 500k,
//!   250k, 125k, 100k, 95k, 83k, 50k, 47k, 33k, 20k, 10k, 5k). Explicit
//!   [`Timing`](canbus_core::Timing) must use the 8 MHz SJA1000 clock.
//! - **CAN FD:** nominal 125k/250k/500k/1M and data 500k/1M/2M/4M/8M have
//!   80 MHz presets; otherwise give explicit nominal and data timing with the
//!   same clock.
//! - **Listen-only:** sets `PCAN_LISTEN_ONLY` before initialisation.
//! - **Receive own messages:**
//!   [`BusConfig::receive_own_messages`](canbus_core::BusConfig::receive_own_messages)
//!   sets `PCAN_ALLOW_ECHO_FRAMES` after initialisation, so each sent frame
//!   comes back, flagged as an echo, once it has been transmitted. Needs
//!   PCAN-Basic 4.6.0 and driver 4.3.0 or later; otherwise opening fails
//!   with [`Error::Unsupported`](canbus_core::Error::Unsupported).
//!
//! Options ([`BusConfig::option`](canbus_core::BusConfig::option)):
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `error_frames` | `true` | Receive error frames (bit, form, stuff and other errors on the bus), if the device and driver report them |
//!
//! # Error frames
//!
//! Changes in the state of the bus (error counters reaching a limit, error
//! passive, bus-off) and overruns are always received, as error frames whose
//! payload is the `PCAN_ERROR_*` status, big-endian. Receiving goes on after
//! them. For errors on the bus, `id()` is PCAN-Basic's error type (1 bit, 2
//! form, 4 stuff, 8 other) and the payload is the direction, the position in
//! the bit stream, and the receive and transmit error counters.
//!
//! Timestamps are Unix time with microsecond resolution. PCAN-Basic counts
//! them from when the system started, so the Unix time of boot, taken from
//! the host clock when the bus opens, is added to each one (as python-can
//! does). Differences between timestamps keep the driver's precision; the
//! offset isn't resynced if the wall clock changes while the bus is open.
//! `flush_tx` is not supported: PCAN-Basic's only flush also discards
//! received frames.
//!
//! # Splitting
//!
//! [`PcanBus::open_tx`] (used by `canbus::Bus::split`) returns a transmit
//! handle for another thread. PCAN-Basic allows one initialisation of a
//! channel per process, so both share the channel handle, relying on
//! PCAN-Basic being thread-safe; the channel is uninitialised when both
//! have been shut down or dropped. With `receive_own_messages`, frames sent
//! on the transmit handle come back as echoes on the bus.

mod bus;
mod channel_name;
mod clock;
mod convert;
mod event;
mod ffi;

use canbus_core::{BusConfig, CanBus, Interface, Result};

pub use bus::{PcanBus, PcanTx, detect};

pub(crate) const NAME: &str = "pcan";

/// Descriptor for the PCAN backend.
pub const INTERFACE: Interface = Interface::new(NAME, "PEAK PCAN-Basic", open, detect);

fn open(config: &BusConfig) -> Result<Box<dyn CanBus>> {
    Ok(Box::new(PcanBus::open(config)?))
}
