//! In-process virtual CAN bus for the `canbus` crate family.
//!
//! Every bus opened on the same channel name within a process is connected:
//! a frame sent on one is received by all the others. No hardware or driver
//! is needed, so it works on every platform and is the backend to use in
//! tests and examples.
//!
//! Interface name: `"virtual"`. Channel: any string, e.g. `"vcan0"`.
//!
//! [`BusConfig::receive_own_messages`] delivers a bus's own frames back to
//! it, flagged as echoes, as soon as they are sent. (The
//! `receive_own_messages` option from earlier releases still works.)
//!
//! The bus is classic-CAN only unless the config enables CAN FD
//! ([`BusConfig::fd`]); sending an FD frame on a classic bus fails, as it
//! would on hardware. Bitrates are accepted and ignored.
//!
//! [`VirtualBus::open_tx`] (or `canbus::Bus::split`) gives a transmit-only
//! endpoint whose frames reach every other bus on the channel but not the
//! bus it was split from (unless `receive_own_messages` is set).

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use canbus_core::{
    BusConfig, BusState, BusStatus, CanBus, CanMessage, CanTx, Capabilities, ChannelInfo, Error,
    Filter, FilterSupport, Interface, Result,
};

/// Descriptor for the virtual backend.
pub const INTERFACE: Interface = Interface::new(
    "virtual",
    "In-process virtual bus (no hardware)",
    open_boxed,
    detect,
);

fn open_boxed(config: &BusConfig) -> Result<Box<dyn CanBus>> {
    Ok(Box::new(VirtualBus::open(config)?))
}

/// Subscribers per channel name.
type Hub = HashMap<String, Vec<(u64, Sender<CanMessage>)>>;

fn hub() -> MutexGuard<'static, Hub> {
    static HUB: OnceLock<Mutex<Hub>> = OnceLock::new();
    HUB.get_or_init(Default::default)
        .lock()
        // A panic while holding the lock can't leave the map inconsistent.
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Time since the Unix epoch. The wall clock is read once and then
/// advanced by the monotonic clock, so timestamps never go backwards when
/// the system clock is adjusted.
fn now() -> Duration {
    static ANCHOR: OnceLock<(Instant, Duration)> = OnceLock::new();
    let (at, unix) = *ANCHOR.get_or_init(|| {
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        (Instant::now(), unix)
    });
    unix + at.elapsed()
}

fn next_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// List the channel names that currently have at least one open bus.
pub fn detect() -> Result<Vec<ChannelInfo>> {
    let mut names: Vec<String> = hub()
        .iter()
        .filter(|(_, subs)| !subs.is_empty())
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    Ok(names
        .into_iter()
        .map(|channel| ChannelInfo::new(INTERFACE.name, channel, "virtual bus"))
        .collect())
}

/// One endpoint on a virtual channel.
#[derive(Debug)]
pub struct VirtualBus {
    channel: String,
    id: u64,
    rx: Receiver<CanMessage>,
    fd: bool,
    listen_only: bool,
    receive_own: bool,
    open: bool,
}

impl VirtualBus {
    /// Join the virtual channel named in `config.channel`.
    pub fn open(config: &BusConfig) -> Result<Self> {
        if config.channel.is_empty() {
            return Err(Error::InvalidConfig("virtual channel name is empty".into()));
        }
        let receive_own = config.wants_own_messages()?;
        let (tx, rx) = mpsc::channel();
        let id = next_id();
        hub()
            .entry(config.channel.clone())
            .or_default()
            .push((id, tx));
        Ok(Self {
            channel: config.channel.clone(),
            id,
            rx,
            fd: config.fd.is_some(),
            listen_only: config.listen_only,
            receive_own,
            open: true,
        })
    }

    fn ensure_open(&self) -> Result<()> {
        if self.open {
            Ok(())
        } else {
            Err(Error::Shutdown)
        }
    }

    fn outlet(&self) -> Outlet<'_> {
        Outlet {
            channel: &self.channel,
            origin: self.id,
            fd: self.fd,
            listen_only: self.listen_only,
            receive_own: self.receive_own,
        }
    }

    /// Open a transmit-only endpoint on this bus's channel.
    ///
    /// Its frames reach every other bus on the channel, but not this one
    /// unless `receive_own_messages` is set (then as echoes). It can be
    /// moved to another thread and used while this bus receives.
    pub fn open_tx(&mut self) -> Result<VirtualTx> {
        self.ensure_open()?;
        Ok(VirtualTx {
            channel: self.channel.clone(),
            origin: self.id,
            fd: self.fd,
            listen_only: self.listen_only,
            receive_own: self.receive_own,
            open: true,
        })
    }

    fn leave(&mut self) {
        if !self.open {
            return;
        }
        self.open = false;
        let mut hub = hub();
        if let Some(subs) = hub.get_mut(&self.channel) {
            subs.retain(|(id, _)| *id != self.id);
            if subs.is_empty() {
                hub.remove(&self.channel);
            }
        }
    }
}

impl CanBus for VirtualBus {
    fn send(&mut self, msg: &CanMessage, _timeout: Option<Duration>) -> Result<()> {
        self.ensure_open()?;
        self.outlet().send(msg)
    }

    fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<CanMessage>> {
        self.ensure_open()?;
        loop {
            let msg = match timeout {
                Some(t) if t.is_zero() => match self.rx.try_recv() {
                    Ok(m) => m,
                    Err(TryRecvError::Empty) => return Ok(None),
                    Err(TryRecvError::Disconnected) => return Err(Error::Shutdown),
                },
                Some(t) => match self.rx.recv_timeout(t) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => return Ok(None),
                    Err(RecvTimeoutError::Disconnected) => return Err(Error::Shutdown),
                },
                None => self.rx.recv().map_err(|_| Error::Shutdown)?,
            };
            // A classic-CAN node can't decode FD frames; real hardware
            // reports them as errors, here they are simply not delivered.
            if msg.is_fd() && !self.fd {
                continue;
            }
            return Ok(Some(msg));
        }
    }

    fn set_filters(&mut self, _filters: &[Filter]) -> Result<FilterSupport> {
        self.ensure_open()?;
        Ok(FilterSupport::Software)
    }

    fn status(&self) -> Result<BusStatus> {
        self.ensure_open()?;
        Ok(BusStatus::new(BusState::Active))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
            .with_fd(self.fd)
            .with_listen_only(true)
            .with_echo(self.receive_own)
    }

    fn channel_info(&self) -> &str {
        &self.channel
    }

    fn flush_tx(&mut self) -> Result<()> {
        // Frames are delivered synchronously, so nothing is ever queued.
        self.ensure_open()
    }

    fn shutdown(&mut self) -> Result<()> {
        self.leave();
        Ok(())
    }

    fn split_tx(&mut self) -> Result<Box<dyn CanTx>> {
        Ok(Box::new(self.open_tx()?))
    }
}

impl Drop for VirtualBus {
    fn drop(&mut self) {
        self.leave();
    }
}

/// The transmit endpoint of a split [`VirtualBus`], from
/// [`VirtualBus::open_tx`].
#[derive(Debug)]
pub struct VirtualTx {
    channel: String,
    /// Id of the bus this was split from, which doesn't hear these frames.
    origin: u64,
    fd: bool,
    listen_only: bool,
    receive_own: bool,
    open: bool,
}

impl CanTx for VirtualTx {
    fn send(&mut self, msg: &CanMessage, _timeout: Option<Duration>) -> Result<()> {
        if !self.open {
            return Err(Error::Shutdown);
        }
        Outlet {
            channel: &self.channel,
            origin: self.origin,
            fd: self.fd,
            listen_only: self.listen_only,
            receive_own: self.receive_own,
        }
        .send(msg)
    }

    fn status(&self) -> Result<BusStatus> {
        if !self.open {
            return Err(Error::Shutdown);
        }
        Ok(BusStatus::new(BusState::Active))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
            .with_fd(self.fd)
            .with_listen_only(true)
            .with_echo(self.receive_own)
    }

    fn channel_info(&self) -> &str {
        &self.channel
    }

    fn flush_tx(&mut self) -> Result<()> {
        if self.open {
            Ok(())
        } else {
            Err(Error::Shutdown)
        }
    }

    fn shutdown(&mut self) -> Result<()> {
        self.open = false;
        Ok(())
    }
}

/// Delivers a frame to the subscribers of a channel. Shared by
/// [`VirtualBus`] and [`VirtualTx`].
struct Outlet<'a> {
    channel: &'a str,
    /// Subscriber that sent the frame (or that a `VirtualTx` was split from).
    origin: u64,
    fd: bool,
    listen_only: bool,
    receive_own: bool,
}

impl Outlet<'_> {
    fn send(&self, msg: &CanMessage) -> Result<()> {
        if self.listen_only {
            return Err(Error::Unsupported("send on a listen-only bus"));
        }
        if msg.is_error_frame() {
            return Err(Error::InvalidFrame("error frames can't be sent"));
        }
        if msg.is_fd() && !self.fd {
            return Err(Error::InvalidFrame("CAN FD frame on a classic CAN bus"));
        }
        let stamped = msg.clone().with_timestamp(Some(now()));
        let mut hub = hub();
        if let Some(subs) = hub.get_mut(self.channel) {
            // Drop subscribers whose bus has gone away without unregistering.
            subs.retain(|(id, tx)| {
                let frame = if *id == self.origin {
                    if !self.receive_own {
                        return true;
                    }
                    stamped.clone().with_echo(true)
                } else {
                    stamped.clone()
                };
                tx.send(frame).is_ok()
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canbus_core::{Brs, MessageFlags, StandardId};

    const T: Option<Duration> = Some(Duration::from_millis(200));

    fn frame(id: u16, data: &[u8]) -> CanMessage {
        CanMessage::new(StandardId::new(id).unwrap(), data).unwrap()
    }

    #[test]
    fn frames_reach_other_buses_on_the_same_channel_only() {
        let cfg = BusConfig::new("virtual", "unit-a");
        let mut a = VirtualBus::open(&cfg).unwrap();
        let mut b = VirtualBus::open(&cfg).unwrap();
        let mut other = VirtualBus::open(&BusConfig::new("virtual", "unit-b")).unwrap();

        a.send(&frame(0x10, &[1, 2]), None).unwrap();
        let rx = b.recv(T).unwrap().expect("b receives");
        assert_eq!(rx.id(), 0x10);
        assert_eq!(rx.data(), &[1, 2]);
        assert!(rx.timestamp().is_some());
        assert_eq!(a.recv(Some(Duration::ZERO)).unwrap(), None, "no self-echo");
        assert_eq!(other.recv(Some(Duration::ZERO)).unwrap(), None);
    }

    #[test]
    fn receive_own_messages_delivers_echo() {
        let cfg = BusConfig::new("virtual", "unit-echo").option("receive_own_messages", "true");
        let mut a = VirtualBus::open(&cfg).unwrap();
        a.send(&frame(0x1, &[]), None).unwrap();
        let rx = a.recv(T).unwrap().unwrap();
        assert!(rx.is_echo());
    }

    #[test]
    fn fd_requires_fd_config() {
        let fd_frame = CanMessage::new_fd(StandardId::new(1).unwrap(), &[0; 12], Brs::On).unwrap();
        let mut classic = VirtualBus::open(&BusConfig::new("virtual", "unit-fd")).unwrap();
        assert!(matches!(
            classic.send(&fd_frame, None),
            Err(Error::InvalidFrame(_))
        ));

        let fd_cfg = BusConfig::new("virtual", "unit-fd").fd(2_000_000);
        let mut fd_a = VirtualBus::open(&fd_cfg).unwrap();
        let mut fd_b = VirtualBus::open(&fd_cfg).unwrap();
        fd_a.send(&fd_frame, None).unwrap();
        assert_eq!(fd_b.recv(T).unwrap().unwrap().len(), 12);
        assert_eq!(
            classic.recv(Some(Duration::ZERO)).unwrap(),
            None,
            "classic node doesn't see FD frames"
        );
    }

    #[test]
    fn shutdown_unregisters_and_rejects_io() {
        let mut a = VirtualBus::open(&BusConfig::new("virtual", "unit-shutdown")).unwrap();
        assert!(
            detect()
                .unwrap()
                .iter()
                .any(|c| c.channel == "unit-shutdown")
        );
        a.shutdown().unwrap();
        assert!(
            !detect()
                .unwrap()
                .iter()
                .any(|c| c.channel == "unit-shutdown")
        );
        assert_eq!(a.send(&frame(1, &[]), None), Err(Error::Shutdown));
        assert_eq!(a.recv(Some(Duration::ZERO)), Err(Error::Shutdown));
    }

    #[test]
    fn listen_only_cannot_send() {
        let mut a =
            VirtualBus::open(&BusConfig::new("virtual", "unit-lo").listen_only(true)).unwrap();
        assert!(matches!(
            a.send(&frame(1, &[]), None),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn error_frames_cannot_be_sent() {
        let cfg = BusConfig::new("virtual", "unit-error-frame");
        let mut a = VirtualBus::open(&cfg).unwrap();
        let mut b = VirtualBus::open(&cfg).unwrap();
        let error = CanMessage::new_error(MessageFlags::ERR_STUFF);
        assert!(matches!(a.send(&error, None), Err(Error::InvalidFrame(_))));
        let mut tx = a.open_tx().unwrap();
        assert!(matches!(tx.send(&error, None), Err(Error::InvalidFrame(_))));
        assert_eq!(b.recv(Some(Duration::ZERO)).unwrap(), None);
    }

    #[test]
    fn split_tx_reaches_others_but_not_its_origin() {
        let cfg = BusConfig::new("virtual", "unit-split");
        let mut rx = VirtualBus::open(&cfg).unwrap();
        let mut other = VirtualBus::open(&cfg).unwrap();
        let mut tx = rx.open_tx().unwrap();

        tx.send(&frame(0x20, &[7]), None).unwrap();
        assert_eq!(other.recv(T).unwrap().unwrap().id(), 0x20);
        assert_eq!(rx.recv(Some(Duration::ZERO)).unwrap(), None, "no self-echo");

        other.send(&frame(0x21, &[]), None).unwrap();
        assert_eq!(rx.recv(T).unwrap().unwrap().id(), 0x21);
    }

    #[test]
    fn split_tx_echoes_with_receive_own_messages() {
        let cfg =
            BusConfig::new("virtual", "unit-split-echo").option("receive_own_messages", "true");
        let mut rx = VirtualBus::open(&cfg).unwrap();
        let mut tx = rx.open_tx().unwrap();
        tx.send(&frame(0x22, &[]), None).unwrap();
        assert!(rx.recv(T).unwrap().unwrap().is_echo());
    }

    #[test]
    fn split_halves_shut_down_independently() {
        let cfg = BusConfig::new("virtual", "unit-split-shutdown");
        let mut rx = VirtualBus::open(&cfg).unwrap();
        let mut other = VirtualBus::open(&cfg).unwrap();
        let mut tx = rx.open_tx().unwrap();

        tx.shutdown().unwrap();
        assert_eq!(tx.send(&frame(1, &[]), None), Err(Error::Shutdown));
        other.send(&frame(0x23, &[]), None).unwrap();
        assert_eq!(rx.recv(T).unwrap().unwrap().id(), 0x23);

        let mut tx = rx.open_tx().unwrap();
        rx.shutdown().unwrap();
        tx.send(&frame(0x24, &[]), None).unwrap();
        assert_eq!(other.recv(T).unwrap().unwrap().id(), 0x24);
        assert!(rx.open_tx().is_err(), "can't split a shut-down bus");
    }

    #[test]
    fn timeout_returns_none() {
        let mut a = VirtualBus::open(&BusConfig::new("virtual", "unit-timeout")).unwrap();
        let start = Instant::now();
        assert_eq!(a.recv(Some(Duration::from_millis(30))).unwrap(), None);
        assert!(start.elapsed() >= Duration::from_millis(30));
    }
}
