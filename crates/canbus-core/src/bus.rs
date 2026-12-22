//! The [`CanBus`] trait every backend implements.

use core::time::Duration;

use crate::error::{Error, Result};
use crate::filter::{Filter, FilterSupport};
use crate::frame::CanMessage;

/// Controller error state, per ISO 11898-1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BusState {
    /// Normal operation.
    Active,
    /// An error counter has reached the warning level (96).
    Warning,
    /// An error counter has exceeded 127; the controller sends passive
    /// error flags.
    Passive,
    /// The transmit error counter exceeded 255; the controller is off the bus.
    BusOff,
    /// The backend could not determine the state.
    Unknown,
}

/// Transmit/receive error counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ErrorCounters {
    /// Transmit error counter (TEC).
    pub tx: u32,
    /// Receive error counter (REC).
    pub rx: u32,
}

/// A snapshot of a bus's health.
///
/// Construct with [`BusStatus::new`] and the `with_*` methods, so new fields
/// can be added without breaking backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BusStatus {
    /// Controller error state.
    pub state: BusState,
    /// Error counters, if the backend exposes them.
    pub error_counters: Option<ErrorCounters>,
}

impl BusStatus {
    /// A status with only the controller state known.
    pub fn new(state: BusState) -> Self {
        Self {
            state,
            error_counters: None,
        }
    }

    /// Set [`BusStatus::error_counters`].
    pub fn with_error_counters(mut self, counters: ErrorCounters) -> Self {
        self.error_counters = Some(counters);
        self
    }
}

/// What a bus supports, as reported by its backend.
///
/// Construct with [`Capabilities::default`] and the `with_*` methods, so
/// new capabilities can be added without breaking backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Capabilities {
    /// The bus is open in CAN FD mode and can send/receive FD frames.
    pub fd: bool,
    /// The backend can apply at least some filters in hardware.
    pub hardware_filters: bool,
    /// The backend supports listen-only mode.
    pub listen_only: bool,
    /// Frames sent on this bus come back as echoes
    /// ([`MessageFlags::ECHO`](crate::MessageFlags::ECHO)): it was opened
    /// with [`receive_own_messages`](crate::BusConfig::receive_own_messages).
    pub echo: bool,
}

impl Capabilities {
    /// Set [`Capabilities::fd`].
    pub fn with_fd(mut self, fd: bool) -> Self {
        self.fd = fd;
        self
    }

    /// Set [`Capabilities::hardware_filters`].
    pub fn with_hardware_filters(mut self, hardware_filters: bool) -> Self {
        self.hardware_filters = hardware_filters;
        self
    }

    /// Set [`Capabilities::listen_only`].
    pub fn with_listen_only(mut self, listen_only: bool) -> Self {
        self.listen_only = listen_only;
        self
    }

    /// Set [`Capabilities::echo`].
    pub fn with_echo(mut self, echo: bool) -> Self {
        self.echo = echo;
        self
    }
}

/// An open CAN bus.
///
/// This is the contract between applications and backends. Backends return
/// it boxed from [`Interface::open`](crate::Interface); applications usually
/// use it through the `canbus::Bus` facade.
///
/// # Threads
///
/// A bus is [`Send`] (it can be moved to another thread) but not required to
/// be [`Sync`]: methods that touch the device take `&mut self`, so a bus is
/// never entered from two threads at once. This matches vendor rules such as
/// Kvaser's "a handle must not be used concurrently by several threads".
///
/// # Timeouts
///
/// - `None` waits indefinitely.
/// - `Some(Duration::ZERO)` never blocks.
/// - `Some(d)` waits up to `d`.
///
/// # Echoes
///
/// A bus opened with
/// [`receive_own_messages`](crate::BusConfig::receive_own_messages)
/// receives a copy of each frame it sends, flagged
/// [`MessageFlags::ECHO`](crate::MessageFlags::ECHO), once the frame has
/// been transmitted. Backends that can't do this fail to open with
/// [`Error::Unsupported`] rather than silently delivering no echoes.
///
/// # Splitting
///
/// To send and receive from different threads at the same time, call
/// [`CanBus::split_tx`] for an independent transmit handle (or use
/// `canbus::Bus::split`). Each handle is still used by one thread at a time.
pub trait CanBus: Send {
    /// Queue `msg` for transmission.
    ///
    /// Returns [`Error::TxQueueFull`] if the queue is full and
    /// `timeout` is zero, or [`Error::Timeout`] if it stays full for the
    /// whole timeout.
    ///
    /// Error frames describe what happened on one bus and can't be sent:
    /// they return [`Error::InvalidFrame`]. A gateway that forwards what it
    /// receives must skip them
    /// ([`is_error_frame`](CanMessage::is_error_frame)).
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()>;

    /// Receive the next frame, or `Ok(None)` if none arrives within `timeout`.
    ///
    /// With a zero timeout, `Ok(None)` means that no frame was waiting, so
    /// calling it until then empties the queue.
    ///
    /// Bus errors are returned as [`CanMessage::Error`] rather than as
    /// `Err`, and don't stop the bus from receiving. That includes lost
    /// frames: when frames arrived faster than they were read and a buffer
    /// filled up, an error frame for which
    /// [`is_overrun`](CanMessage::is_overrun) is true comes just before the
    /// first frame received after the gap.
    fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<CanMessage>>;

    /// Replace the receive filters. An empty slice accepts every frame.
    ///
    /// See [`FilterSupport`] for what the caller must do with the result.
    fn set_filters(&mut self, filters: &[Filter]) -> Result<FilterSupport>;

    /// Current controller state and error counters.
    fn status(&self) -> Result<BusStatus>;

    /// What this bus supports.
    fn capabilities(&self) -> Capabilities;

    /// The channel name this bus was opened on.
    fn channel_info(&self) -> &str;

    /// Discard frames waiting in the transmit queue.
    fn flush_tx(&mut self) -> Result<()> {
        Err(Error::Unsupported("flush_tx"))
    }

    /// Go off-bus and release the channel. Further sends and receives fail
    /// with [`Error::Shutdown`]. Dropping a bus shuts it down implicitly.
    fn shutdown(&mut self) -> Result<()>;

    /// Open a transmit handle on the same channel that can be used from
    /// another thread while this bus keeps receiving.
    ///
    /// Contract for backends that support it:
    ///
    /// - The returned [`CanTx`] and `self` can be used concurrently, one
    ///   thread each.
    /// - Frames sent through the returned handle are not received by `self`,
    ///   just as frames `self` sends aren't (unless the backend has an
    ///   option to deliver its own frames, which then covers both).
    /// - Filters on `self` are unchanged.
    /// - Shutting down or dropping either one leaves the other working.
    ///
    /// Backends that can't do this keep the default, which returns
    /// [`Error::Unsupported`] and leaves `self` untouched.
    fn split_tx(&mut self) -> Result<Box<dyn CanTx>> {
        Err(Error::Unsupported("split"))
    }
}

/// The transmit side of a split bus, from [`CanBus::split_tx`].
///
/// Like [`CanBus`], it is [`Send`] but not required to be [`Sync`], and the
/// timeout rules are the same.
pub trait CanTx: Send {
    /// Queue `msg` for transmission. See [`CanBus::send`].
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()>;

    /// Current controller state and error counters. See [`CanBus::status`].
    fn status(&self) -> Result<BusStatus>;

    /// What the bus supports. See [`CanBus::capabilities`].
    fn capabilities(&self) -> Capabilities;

    /// The channel name the bus was opened on.
    fn channel_info(&self) -> &str;

    /// Discard frames waiting in the transmit queue.
    fn flush_tx(&mut self) -> Result<()> {
        Err(Error::Unsupported("flush_tx"))
    }

    /// Release this transmit handle. Further sends fail with
    /// [`Error::Shutdown`]; the receiving bus is unaffected. Dropping the
    /// handle shuts it down implicitly.
    fn shutdown(&mut self) -> Result<()>;
}

impl<B: CanBus + ?Sized> CanBus for Box<B> {
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()> {
        (**self).send(msg, timeout)
    }
    fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<CanMessage>> {
        (**self).recv(timeout)
    }
    fn set_filters(&mut self, filters: &[Filter]) -> Result<FilterSupport> {
        (**self).set_filters(filters)
    }
    fn status(&self) -> Result<BusStatus> {
        (**self).status()
    }
    fn capabilities(&self) -> Capabilities {
        (**self).capabilities()
    }
    fn channel_info(&self) -> &str {
        (**self).channel_info()
    }
    fn flush_tx(&mut self) -> Result<()> {
        (**self).flush_tx()
    }
    fn shutdown(&mut self) -> Result<()> {
        (**self).shutdown()
    }
    fn split_tx(&mut self) -> Result<Box<dyn CanTx>> {
        (**self).split_tx()
    }
}

impl<T: CanTx + ?Sized> CanTx for Box<T> {
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()> {
        (**self).send(msg, timeout)
    }
    fn status(&self) -> Result<BusStatus> {
        (**self).status()
    }
    fn capabilities(&self) -> Capabilities {
        (**self).capabilities()
    }
    fn channel_info(&self) -> &str {
        (**self).channel_info()
    }
    fn flush_tx(&mut self) -> Result<()> {
        (**self).flush_tx()
    }
    fn shutdown(&mut self) -> Result<()> {
        (**self).shutdown()
    }
}

/// A deadline for loops that poll until a [`CanBus`]-style timeout expires.
///
/// Helper for backends whose native API has no blocking call.
#[derive(Debug, Clone, Copy)]
pub struct Deadline(Option<std::time::Instant>);

impl Deadline {
    /// Start a deadline for `timeout` (see the trait-level timeout rules).
    pub fn after(timeout: Option<Duration>) -> Self {
        Deadline(timeout.map(|t| {
            let now = std::time::Instant::now();
            now.checked_add(t)
                .unwrap_or(now + Duration::from_secs(u32::MAX.into()))
        }))
    }

    /// Time left, or `None` for an infinite deadline.
    pub fn remaining(&self) -> Option<Duration> {
        self.0
            .map(|d| d.saturating_duration_since(std::time::Instant::now()))
    }

    /// True once a finite deadline has passed.
    pub fn expired(&self) -> bool {
        self.remaining().is_some_and(|r| r.is_zero())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_semantics() {
        assert!(!Deadline::after(None).expired());
        assert!(Deadline::after(None).remaining().is_none());
        assert!(Deadline::after(Some(Duration::ZERO)).expired());
        let d = Deadline::after(Some(Duration::from_secs(60)));
        assert!(!d.expired());
        assert!(d.remaining().unwrap() <= Duration::from_secs(60));
        // Must not panic on overflow.
        assert!(!Deadline::after(Some(Duration::MAX)).expired());
    }

    #[test]
    fn status_builder() {
        let s = BusStatus::new(BusState::Warning);
        assert_eq!((s.state, s.error_counters), (BusState::Warning, None));
        let counters = ErrorCounters { tx: 1, rx: 97 };
        assert_eq!(
            s.with_error_counters(counters).error_counters,
            Some(counters)
        );
    }

    #[test]
    fn capabilities_builder() {
        let c = Capabilities::default().with_fd(true).with_listen_only(true);
        assert!(c.fd && c.listen_only && !c.hardware_filters && !c.echo);
        assert!(c.with_echo(true).echo);
    }
}
