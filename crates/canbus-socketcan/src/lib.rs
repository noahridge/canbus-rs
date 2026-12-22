//! Linux SocketCAN backend for the [`canbus`](https://docs.rs/canbus) crate
//! family.
//!
//! Applications normally use this through `canbus::Bus` with interface name
//! `"socketcan"` (the same name python-can uses); depend on this crate
//! directly only to skip the facade.
//!
//! SocketCAN is the kernel's CAN interface: most adapters (PEAK via
//! `peak_usb`, Kvaser via `kvaser_usb`, CANable/gs_usb, MCP2515, …) appear
//! as network interfaces such as `can0`, and `vcan` provides virtual ones.
//! The crate builds on every platform; outside Linux, `detect` and
//! opening a bus fail with
//! [`Error::LibraryNotLoaded`](canbus_core::Error::LibraryNotLoaded).
//!
//! # Configuration
//!
//! - **Channel:** a network interface name, e.g. `can0`, `vcan0`, `slcan0`.
//!   Use `detect` to list them.
//! - **Bitrate, CAN FD, listen-only:** set on the interface with `ip link`,
//!   which needs `CAP_NET_ADMIN`:
//!
//!   ```sh
//!   sudo ip link set can0 down
//!   sudo ip link set can0 type can bitrate 500000 dbitrate 2000000 fd on
//!   sudo ip link set can0 up
//!   ```
//!
//!   The backend doesn't change interface settings. When the config asks for
//!   a bitrate, data bitrate, CAN FD or listen-only mode, opening checks the
//!   interface and fails with
//!   [`Error::InvalidConfig`](canbus_core::Error::InvalidConfig), naming the
//!   `ip link` command to run, if it is set up differently. Settings the
//!   interface doesn't report (a `vcan` has no bitrate) aren't checked. A
//!   bitrate is optional: leave it out to use whatever is configured.
//! - **Listen-only** is also enforced in software: sends fail with
//!   [`Error::Unsupported`](canbus_core::Error::Unsupported).
//!
//! Options ([`BusConfig::option`](canbus_core::BusConfig::option)):
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `error_frames` | `true` | Receive error frames (bus errors, controller problems) |
//!
//! [`BusConfig::receive_own_messages`](canbus_core::BusConfig::receive_own_messages)
//! sets `CAN_RAW_RECV_OWN_MSGS`: each sent frame comes back, flagged as an
//! echo, once the driver reports it transmitted. (The
//! `receive_own_messages` option from earlier releases still works.)
//!
//! Filters are applied by the kernel and are exact, except ID ranges that
//! aren't a power-of-two sized, aligned block, which fall back to software.
//! Timestamps are the kernel's receive time, as time since the Unix epoch.
//! `status` reads the controller state and error counters over netlink;
//! interfaces that don't report them (such as `vcan`) give
//! [`BusState::Unknown`](canbus_core::BusState::Unknown).
//!
//! # Lost frames
//!
//! The kernel queues received frames in the socket's receive buffer and
//! drops new ones when it is full, which an application that stops reading
//! on a busy bus can reach within a fraction of a second. The next frame
//! received is then preceded by an error frame for which
//! [`is_overrun`](canbus_core::CanMessage::is_overrun) is true
//! (`ERR_SW_OVERRUN`). `sysctl net.core.rmem_default` sets the size of the
//! buffer. Frames lost in the CAN controller are reported by its driver, as
//! an error frame flagged `ERR_HW_OVERRUN`.
//!
//! # Splitting
//!
//! `SocketCanBus::open_tx` (used by `canbus::Bus::split`) returns a
//! transmit handle that shares the bus's socket. Sockets can be read and
//! written from different threads at once, and sharing one keeps the usual
//! rules: the bus doesn't receive frames sent on the transmit handle (unless
//! `receive_own_messages` is set), and other programs on the computer, such
//! as `candump`, still see them. The socket closes when both are gone.

mod convert;

#[cfg(target_os = "linux")]
mod bus;

#[cfg(target_os = "linux")]
pub use bus::{SocketCanBus, SocketCanTx, detect};

use canbus_core::{BusConfig, CanBus, Interface, Result};

pub(crate) const NAME: &str = "socketcan";

/// Descriptor for the SocketCAN backend.
pub const INTERFACE: Interface = Interface::new(NAME, "Linux SocketCAN", open, detect);

#[cfg(target_os = "linux")]
fn open(config: &BusConfig) -> Result<Box<dyn CanBus>> {
    Ok(Box::new(SocketCanBus::open(config)?))
}

#[cfg(not(target_os = "linux"))]
fn open(_config: &BusConfig) -> Result<Box<dyn CanBus>> {
    Err(not_linux())
}

/// List the CAN network interfaces on this computer. Outside Linux this
/// always fails.
#[cfg(not(target_os = "linux"))]
pub fn detect() -> Result<Vec<canbus_core::ChannelInfo>> {
    Err(not_linux())
}

#[cfg(not(target_os = "linux"))]
fn not_linux() -> canbus_core::Error {
    canbus_core::Error::LibraryNotLoaded {
        interface: NAME,
        reason: "SocketCAN is only available on Linux".into(),
    }
}
