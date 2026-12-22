//! The [`Bus`] facade.

use core::fmt;
use core::time::Duration;

use canbus_core::{
    BusConfig, BusStatus, CanBus, CanMessage, CanTx, Capabilities, Deadline, EmbeddedCanError,
    Error, Filter, FilterSupport, Interface, Result, blocking_receive, blocking_transmit,
    nb_receive, nb_transmit,
};

/// The most unwanted frames one [`Bus::recv`] discards after its timeout has
/// passed. More than any driver's receive queue holds, so a backlog is
/// cleared in one call, but bounded, so that call can't run on for ever if
/// another thread fills a virtual bus faster than this one reads it.
const MAX_LATE_DISCARDS: usize = 1 << 16;

/// An open CAN bus on any backend.
///
/// `Bus` wraps the backend's [`CanBus`] and adds what every application
/// wants regardless of hardware:
///
/// - opening by interface name ([`Bus::open`]) or from the environment
///   ([`Bus::from_env`]);
/// - software filtering when the backend can't enforce filters exactly
///   (see [`FilterSupport::Software`]);
/// - `embedded-can` trait impls.
///
/// `Bus` implements [`CanBus`] itself, so it can be used anywhere a backend
/// can.
pub struct Bus {
    inner: Box<dyn CanBus>,
    interface: &'static str,
    filters: Vec<Filter>,
    software_filter: bool,
}

impl Bus {
    /// Open the interface named in `config.interface`.
    ///
    /// Fails with [`Error::UnknownInterface`] if that interface isn't
    /// compiled in (see [`crate::interfaces`]).
    pub fn open(config: &BusConfig) -> Result<Self> {
        let interface = crate::interface(&config.interface)
            .ok_or_else(|| Error::UnknownInterface(config.interface.clone()))?;
        Self::open_with(interface, config)
    }

    /// Open a bus on a specific interface, e.g. one from a third-party crate.
    pub fn open_with(interface: &Interface, config: &BusConfig) -> Result<Self> {
        Ok(Self::wrap(interface.name, interface.open(config)?))
    }

    /// Open the bus described by the `CAN_*` environment variables.
    ///
    /// See [`crate::config_from_env`].
    pub fn from_env() -> Result<Self> {
        Self::open(&crate::config_from_env()?)
    }

    /// Wrap a backend bus that was opened directly.
    pub fn from_backend(interface: &'static str, bus: impl CanBus + 'static) -> Self {
        Self::wrap(interface, Box::new(bus))
    }

    fn wrap(interface: &'static str, inner: Box<dyn CanBus>) -> Self {
        Self {
            inner,
            interface,
            filters: Vec::new(),
            software_filter: false,
        }
    }

    /// Name of the interface this bus was opened on.
    pub fn interface(&self) -> &'static str {
        self.interface
    }

    /// The filters currently installed with [`CanBus::set_filters`].
    pub fn filters(&self) -> &[Filter] {
        &self.filters
    }

    /// Unwrap the backend bus. Software filtering stops applying.
    pub fn into_inner(self) -> Box<dyn CanBus> {
        self.inner
    }

    /// Split into a transmit half and a receive half that can be used from
    /// two threads at the same time.
    ///
    /// ```
    /// use std::time::Duration;
    /// use canbus::{Bus, BusConfig, CanBus, CanMessage, CanTx, StandardId};
    ///
    /// # fn main() -> canbus::Result<()> {
    /// let config = BusConfig::new("virtual", "doc-split");
    /// let (mut tx, mut rx) = Bus::open(&config)?.split()?;
    /// let mut peer = Bus::open(&config)?;
    ///
    /// let sender = std::thread::spawn(move || {
    ///     let id = StandardId::new(0x100).unwrap();
    ///     tx.send(&CanMessage::new(id, &[1])?, None)
    /// });
    /// let frame = peer.recv(Some(Duration::from_secs(1)))?.expect("frame");
    /// assert_eq!(frame.id(), 0x100);
    /// sender.join().unwrap()?;
    ///
    /// peer.send(&CanMessage::new(StandardId::new(0x200).unwrap(), &[2])?, None)?;
    /// assert_eq!(rx.recv(Some(Duration::from_secs(1)))?.expect("frame").id(), 0x200);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The receive half keeps this bus's filters, and frames sent on the
    /// transmit half are not received by it, unless the bus was opened with
    /// [`receive_own_messages`](BusConfig::receive_own_messages); then they
    /// arrive as echoes. Either half can be shut down or dropped without
    /// affecting the other.
    ///
    /// Each backend does this its own way: Kvaser opens a second CANlib
    /// handle, PCAN shares its one channel handle (PCAN-Basic is
    /// thread-safe), and the virtual bus adds a send-only endpoint. Kvaser
    /// can't split a bus opened with `receive_own_messages`.
    ///
    /// On failure, including [`Error::Unsupported`] from a backend that
    /// can't split, the bus is handed back in the [`SplitError`]. With `?`,
    /// a `SplitError` converts into its [`Error`].
    pub fn split(mut self) -> core::result::Result<(BusTx, BusRx), SplitError> {
        match self.inner.split_tx() {
            Ok(tx) => Ok((
                BusTx {
                    inner: tx,
                    interface: self.interface,
                },
                BusRx { bus: self },
            )),
            Err(error) => Err(SplitError { bus: self, error }),
        }
    }
}

/// The transmit half of a [`Bus`], from [`Bus::split`].
pub struct BusTx {
    inner: Box<dyn CanTx>,
    interface: &'static str,
}

impl BusTx {
    /// Name of the interface the bus was opened on.
    pub fn interface(&self) -> &'static str {
        self.interface
    }

    /// Unwrap the backend's transmit handle.
    pub fn into_inner(self) -> Box<dyn CanTx> {
        self.inner
    }
}

impl fmt::Debug for BusTx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BusTx")
            .field("interface", &self.interface)
            .field("channel", &self.inner.channel_info())
            .finish()
    }
}

impl CanTx for BusTx {
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()> {
        self.inner.send(msg, timeout)
    }

    fn status(&self) -> Result<BusStatus> {
        self.inner.status()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn channel_info(&self) -> &str {
        self.inner.channel_info()
    }

    fn flush_tx(&mut self) -> Result<()> {
        self.inner.flush_tx()
    }

    fn shutdown(&mut self) -> Result<()> {
        self.inner.shutdown()
    }
}

/// The receive half of a [`Bus`], from [`Bus::split`].
///
/// It has the receiving side of [`CanBus`] as inherent methods, including
/// software filtering.
#[derive(Debug)]
pub struct BusRx {
    bus: Bus,
}

impl BusRx {
    /// Receive the next frame. See [`CanBus::recv`].
    pub fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<CanMessage>> {
        self.bus.recv(timeout)
    }

    /// Replace the receive filters. See [`CanBus::set_filters`] and
    /// [`Bus`]'s software filtering.
    pub fn set_filters(&mut self, filters: &[Filter]) -> Result<FilterSupport> {
        self.bus.set_filters(filters)
    }

    /// The filters currently installed.
    pub fn filters(&self) -> &[Filter] {
        self.bus.filters()
    }

    /// Current controller state and error counters.
    pub fn status(&self) -> Result<BusStatus> {
        self.bus.status()
    }

    /// What the bus supports.
    pub fn capabilities(&self) -> Capabilities {
        self.bus.capabilities()
    }

    /// The channel name the bus was opened on.
    pub fn channel_info(&self) -> &str {
        self.bus.channel_info()
    }

    /// Name of the interface the bus was opened on.
    pub fn interface(&self) -> &'static str {
        self.bus.interface()
    }

    /// Release the receive side. The transmit half is unaffected.
    pub fn shutdown(&mut self) -> Result<()> {
        self.bus.shutdown()
    }
}

/// Lets a `canbus::logs::Recorder` record the receive half while the
/// application sends on the transmit half.
#[cfg(feature = "logs")]
impl canbus_log::Source for BusRx {
    fn recv_frame(&mut self, timeout: Option<Duration>) -> Result<Option<CanMessage>> {
        self.recv(timeout)
    }
}

/// [`Bus::split`] failed; the bus is returned unchanged.
#[derive(Debug)]
pub struct SplitError {
    /// The bus that could not be split.
    pub bus: Bus,
    /// Why.
    pub error: Error,
}

impl fmt::Display for SplitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot split bus: {}", self.error)
    }
}

impl std::error::Error for SplitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<SplitError> for Error {
    fn from(e: SplitError) -> Self {
        e.error
    }
}

impl fmt::Debug for Bus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bus")
            .field("interface", &self.interface)
            .field("channel", &self.inner.channel_info())
            .field("filters", &self.filters)
            .field("software_filter", &self.software_filter)
            .finish()
    }
}

impl CanBus for Bus {
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()> {
        self.inner.send(msg, timeout)
    }

    fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<CanMessage>> {
        if !self.software_filter {
            return self.inner.recv(timeout);
        }
        let deadline = Deadline::after(timeout);
        let mut late = 0;
        loop {
            match self.inner.recv(deadline.remaining())? {
                Some(msg) if Filter::any_matches(&self.filters, &msg) => return Ok(Some(msg)),
                // Frames that were already waiting don't use up the timeout.
                // Returning `None` for the first unwanted one would leave
                // the rest queued, and an application that polls until
                // `None` would fall ever further behind the bus.
                Some(_) if deadline.expired() => {
                    late += 1;
                    if late >= MAX_LATE_DISCARDS {
                        return Ok(None);
                    }
                }
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    fn set_filters(&mut self, filters: &[Filter]) -> Result<FilterSupport> {
        let support = match self.inner.set_filters(filters) {
            Ok(support) => support,
            // A backend without filter support still gets correct results.
            Err(Error::Unsupported(_)) => FilterSupport::Software,
            Err(e) => return Err(e),
        };
        self.filters = filters.to_vec();
        self.software_filter = support == FilterSupport::Software && !filters.is_empty();
        // Every frame `recv` returns now matches, either way.
        Ok(FilterSupport::Hardware)
    }

    fn status(&self) -> Result<BusStatus> {
        self.inner.status()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn channel_info(&self) -> &str {
        self.inner.channel_info()
    }

    fn flush_tx(&mut self) -> Result<()> {
        self.inner.flush_tx()
    }

    fn shutdown(&mut self) -> Result<()> {
        self.inner.shutdown()
    }
}

impl embedded_can::nb::Can for Bus {
    type Frame = CanMessage;
    type Error = EmbeddedCanError;

    fn transmit(&mut self, frame: &CanMessage) -> nb::Result<Option<CanMessage>, Self::Error> {
        nb_transmit(self, frame)
    }

    fn receive(&mut self) -> nb::Result<CanMessage, Self::Error> {
        nb_receive(self)
    }
}

impl embedded_can::blocking::Can for Bus {
    type Frame = CanMessage;
    type Error = EmbeddedCanError;

    fn transmit(&mut self, frame: &CanMessage) -> core::result::Result<(), Self::Error> {
        blocking_transmit(self, frame)
    }

    fn receive(&mut self) -> core::result::Result<CanMessage, Self::Error> {
        blocking_receive(self)
    }
}
