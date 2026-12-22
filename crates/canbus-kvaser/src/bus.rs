//! The Kvaser [`CanBus`] implementation.

use std::cell::Cell;
use std::marker::PhantomData;
use std::os::raw::{c_int, c_long, c_uint, c_ulong, c_void};
use std::sync::Once;
use std::time::Duration;

use canbus_core::{
    BusConfig, BusStatus, CAN_MAX_LEN, CANFD_MAX_LEN, CanBus, CanMessage, CanTx, Capabilities,
    ChannelInfo, Deadline, Error, ErrorCounters, Filter, FilterKind, FilterSupport, MessageFlags,
    Result,
};

use crate::NAME;
use crate::clock::DeviceClock;
use crate::convert::{
    bus_state_from_canlib, c_buf_to_string, check, classic_preset, error_from_status,
    fd_data_preset, flags_from_canlib, flags_to_canlib, lib, range_to_code_mask, split_overrun,
    timeout_ms,
};
use crate::ffi as sys;

/// Timestamp resolution requested from the driver, in microseconds.
const WANTED_TIMER_SCALE_US: u32 = 10;

/// CANlib timestamps are a C `unsigned long`: 32-bit on Windows, so they
/// wrap and must be unwrapped.
const NARROW_TIMER: bool = std::mem::size_of::<c_ulong>() == 4;

/// Read the handle's timer, in timer-scale ticks.
fn read_timer(lib: &sys::CanLib, handle: sys::canHandle) -> u64 {
    if let Some(read64) = lib.kvReadTimer64 {
        let mut ticks: i64 = 0;
        // SAFETY: valid handle; `ticks` is a live local.
        if unsafe { read64(handle, &mut ticks) } >= 0
            && let Ok(ticks) = u64::try_from(ticks)
        {
            return ticks;
        }
    }
    // SAFETY: valid handle.
    #[allow(clippy::useless_conversion)] // c_ulong is u64 on some targets
    u64::from(unsafe { (lib.canReadTimer)(handle) })
}

fn ensure_initialized(lib: &sys::CanLib) {
    static INIT: Once = Once::new();
    // SAFETY: canInitializeLibrary takes no arguments and may be called once
    // before any other CANlib function.
    INIT.call_once(|| unsafe { (lib.canInitializeLibrary)() });
}

/// An open Kvaser channel.
///
/// Opened on-bus; closed when shut down or dropped.
///
/// # Threads
///
/// `KvaserBus` is `Send` but not `Sync`. Kvaser's "Using Threads" guide
/// forbids calling CANlib concurrently on one handle but allows a handle to
/// be used from another thread with external mutual exclusion; owning the
/// bus and calling through `&mut self` provides exactly that.
#[derive(Debug)]
pub struct KvaserBus {
    handle: sys::canHandle,
    /// Channel index and `canOpenChannel` flags, to open a split handle.
    index: c_int,
    open_flags: c_int,
    channel: String,
    fd: bool,
    listen_only: bool,
    /// Transmit acknowledgements are on: sent frames come back as echoes.
    receive_own: bool,
    timer_scale_us: u64,
    /// Maps the handle's timer onto Unix time; anchored once on bus.
    clock: DeviceClock,
    /// The first frame received after an overrun, held back while the
    /// overrun is reported.
    pending: Option<CanMessage>,
    open: bool,
    _not_sync: PhantomData<Cell<()>>,
}

impl KvaserBus {
    /// Open a Kvaser channel. See the crate docs for the accepted options.
    pub fn open(config: &BusConfig) -> Result<Self> {
        let lib = lib()?;
        ensure_initialized(lib);

        let index: c_int = config.channel.trim().parse().map_err(|_| {
            Error::InvalidConfig(format!(
                "Kvaser channel must be a channel index such as \"0\", got `{}`",
                config.channel
            ))
        })?;

        let receive_own = config.wants_own_messages()?;
        let mut flags = 0;
        if config.bool_option("accept_virtual", true)? {
            flags |= sys::canOPEN_ACCEPT_VIRTUAL;
        }
        if config.bool_option("exclusive", false)? {
            flags |= sys::canOPEN_EXCLUSIVE;
        }
        if config.fd.is_some() {
            flags |= if config.bool_option("fd_non_iso", false)? {
                sys::canOPEN_CAN_FD_NONISO
            } else {
                sys::canOPEN_CAN_FD
            };
        }

        // SAFETY: plain value arguments.
        let handle = unsafe { (lib.canOpenChannel)(index, flags) };
        if handle < 0 {
            return Err(error_from_status(lib, handle));
        }
        // From here on `Drop` closes the handle if configuration fails.
        let mut bus = Self {
            handle,
            index,
            open_flags: flags,
            channel: config.channel.trim().to_owned(),
            fd: config.fd.is_some(),
            listen_only: config.listen_only,
            receive_own,
            timer_scale_us: 1000,
            clock: DeviceClock::anchor(1000, NARROW_TIMER, || 0),
            pending: None,
            open: true,
            _not_sync: PhantomData,
        };
        bus.configure(lib, config)?;
        // SAFETY: `handle` is a valid open handle.
        check(lib, unsafe { (lib.canBusOn)(handle) })?;
        // The handle's timer starts on bus, so anchor it only now.
        bus.clock =
            DeviceClock::anchor(bus.timer_scale_us, NARROW_TIMER, || read_timer(lib, handle));
        Ok(bus)
    }

    fn configure(&mut self, lib: &sys::CanLib, config: &BusConfig) -> Result<()> {
        let h = self.handle;
        // SAFETY (all calls below): `h` is a valid open handle and every
        // argument is a plain value or a pointer to a live local.
        if let Some(t) = config.timing {
            check(lib, unsafe {
                (lib.canSetBusParams)(h, t.bitrate() as c_long, t.tseg1, t.tseg2, t.sjw, 1, 0)
            })?;
        } else if let Some(bitrate) = config.bitrate {
            match classic_preset(bitrate) {
                Some(preset) => check(lib, unsafe {
                    (lib.canSetBusParams)(h, preset, 0, 0, 0, 0, 0)
                })?,
                None => {
                    // Let CANlib derive the timing for a non-standard rate.
                    let rate = c_int::try_from(bitrate).map_err(|_| {
                        Error::InvalidConfig(format!("bitrate {bitrate} is out of range"))
                    })?;
                    check(lib, unsafe { (lib.canSetBitrate)(h, rate) })?;
                }
            }
        }

        if let Some(fd) = config.fd {
            if let Some(t) = fd.data_timing {
                check(lib, unsafe {
                    (lib.canSetBusParamsFd)(h, t.bitrate() as c_long, t.tseg1, t.tseg2, t.sjw)
                })?;
            } else {
                let preset = fd_data_preset(fd.data_bitrate).ok_or_else(|| {
                    Error::InvalidConfig(format!(
                        "no Kvaser preset for CAN FD data bitrate {}; presets are 500k, 1M, \
                         2M, 4M and 8M, otherwise set explicit data timing",
                        fd.data_bitrate
                    ))
                })?;
                check(lib, unsafe { (lib.canSetBusParamsFd)(h, preset, 0, 0, 0) })?;
            }
        }

        if config.listen_only {
            check(lib, unsafe {
                (lib.canSetBusOutputControl)(h, sys::canDRIVER_SILENT)
            })?;
        }

        if self.receive_own {
            // Echoes are CANlib's transmit acknowledgements, which arrive
            // flagged `canMSG_TXACK` once the frame is on the bus.
            let mut on: u32 = 1;
            check(lib, unsafe {
                (lib.canIoCtl)(
                    h,
                    sys::canIOCTL_SET_TXACK,
                    &mut on as *mut u32 as *mut c_void,
                    4,
                )
            })
            .map_err(|e| match e {
                Error::Unsupported(_) => {
                    Error::Unsupported("receive_own_messages on this Kvaser device or driver")
                }
                e => e,
            })?;
        }

        // Ask for 10 µs timestamps (best effort; not every device supports
        // it), then read back the resolution actually in use.
        let mut wanted = WANTED_TIMER_SCALE_US;
        let mut actual: u32 = 0;
        unsafe {
            (lib.canIoCtl)(
                h,
                sys::canIOCTL_SET_TIMER_SCALE,
                &mut wanted as *mut u32 as *mut c_void,
                4,
            );
            if (lib.canIoCtl)(
                h,
                sys::canIOCTL_GET_TIMER_SCALE,
                &mut actual as *mut u32 as *mut c_void,
                4,
            ) >= 0
                && actual > 0
            {
                self.timer_scale_us = u64::from(actual);
            }
        }
        Ok(())
    }

    fn ensure_open(&self) -> Result<()> {
        if self.open {
            Ok(())
        } else {
            Err(Error::Shutdown)
        }
    }

    /// Open a second handle on this channel for transmitting.
    ///
    /// The new handle shares the channel's bus parameters. Local transmit
    /// echo is turned off on this bus's own handle, so it doesn't receive
    /// the frames sent on the new handle. A side effect is that this bus
    /// also stops receiving frames sent by other applications with the same
    /// channel open on this computer (for example Kvaser CanKing); frames
    /// from the bus itself are unaffected, and those applications still see
    /// frames sent on the new handle. If the bus was opened with
    /// `exclusive`, the second handle overrides the exclusive lock.
    ///
    /// Returns [`Error::Unsupported`] if the bus was opened with
    /// `receive_own_messages`: transmit acknowledgements go to the handle
    /// that sent the frame, so this bus couldn't receive echoes of frames
    /// sent on the new handle.
    pub fn open_tx(&mut self) -> Result<KvaserTx> {
        self.ensure_open()?;
        if self.receive_own {
            return Err(Error::Unsupported(
                "split on a Kvaser bus opened with receive_own_messages",
            ));
        }
        let lib = lib()?;
        let mut flags = self.open_flags;
        if flags & sys::canOPEN_EXCLUSIVE != 0 {
            flags |= sys::canOPEN_OVERRIDE_EXCLUSIVE;
        }
        // SAFETY: plain value arguments.
        let handle = unsafe { (lib.canOpenChannel)(self.index, flags) };
        if handle < 0 {
            return Err(error_from_status(lib, handle));
        }
        // From here on `Drop` closes the handle if setup fails.
        let tx = KvaserTx {
            handle,
            channel: self.channel.clone(),
            fd: self.fd,
            listen_only: self.listen_only,
            open: true,
            _not_sync: PhantomData,
        };
        // SAFETY: valid handle.
        check(lib, unsafe { (lib.canBusOn)(handle) })?;
        // Local TX echo is a receive-side setting: turning it off on a handle
        // stops that handle from receiving frames sent by other handles on
        // the same channel. Setting it on the tx handle has no effect. Done
        // last, so a failed split leaves this bus as it was.
        let mut echo: u8 = 0;
        // SAFETY: valid handle; `echo` is the BYTE this ioctl reads.
        check(lib, unsafe {
            (lib.canIoCtl)(
                self.handle,
                sys::canIOCTL_SET_LOCAL_TXECHO,
                &mut echo as *mut u8 as *mut c_void,
                1,
            )
        })?;
        Ok(tx)
    }

    fn set_accept_all(&self, lib: &sys::CanLib) -> Result<()> {
        for extended in [0, 1] {
            // SAFETY: valid handle, plain values.
            check(lib, unsafe {
                (lib.canSetAcceptanceFilter)(self.handle, 0, 0, extended)
            })?;
        }
        Ok(())
    }
}

impl CanBus for KvaserBus {
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()> {
        self.ensure_open()?;
        write(self.handle, self.fd, self.listen_only, msg, timeout)
    }

    fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<CanMessage>> {
        self.ensure_open()?;
        if let Some(msg) = self.pending.take() {
            return Ok(Some(msg));
        }
        let lib = lib()?;
        let mut id: c_long = 0;
        let mut data = [0u8; CANFD_MAX_LEN];
        let mut dlc: c_uint = 0;
        let mut raw_flags: c_uint = 0;
        let mut time: c_ulong = 0;

        // SAFETY: valid handle; every out-pointer refers to a live local and
        // `data` holds the 64 bytes CANlib may write for an FD frame.
        let status = unsafe {
            if timeout == Some(Duration::ZERO) {
                (lib.canRead)(
                    self.handle,
                    &mut id,
                    data.as_mut_ptr() as *mut c_void,
                    &mut dlc,
                    &mut raw_flags,
                    &mut time,
                )
            } else {
                (lib.canReadWait)(
                    self.handle,
                    &mut id,
                    data.as_mut_ptr() as *mut c_void,
                    &mut dlc,
                    &mut raw_flags,
                    &mut time,
                    timeout_ms(timeout),
                )
            }
        };
        match status {
            sys::canERR_NOMSG | sys::canERR_TIMEOUT => return Ok(None),
            s => check(lib, s)?,
        }

        let mut flags = flags_from_canlib(raw_flags);
        let lost = split_overrun(&mut flags);
        // CANlib reports the FD payload length in bytes. Classic frames can
        // carry a DLC above 8 (canOPEN_ACCEPT_LARGE_DLC) but never more data.
        let max = if flags.contains(MessageFlags::FD) {
            CANFD_MAX_LEN
        } else {
            CAN_MAX_LEN
        };
        let len = (dlc as usize).min(max);
        #[allow(clippy::useless_conversion)] // c_ulong is u64 on some targets
        let timestamp = Some(self.clock.timestamp(u64::from(time)));
        let msg = CanMessage::from_raw(id as u32, &data[..len], len as u8, flags, timestamp)?;
        Ok(Some(match lost {
            Some(lost) => {
                self.pending = Some(msg);
                lost.with_timestamp(timestamp)
            }
            None => msg,
        }))
    }

    /// Kvaser has one code/mask filter per frame format. An empty list is
    /// enforced in hardware; a single filter is applied in hardware but
    /// frames of the other format still pass, so the result is
    /// [`FilterSupport::Software`]; more filters fall back to software.
    fn set_filters(&mut self, filters: &[Filter]) -> Result<FilterSupport> {
        self.ensure_open()?;
        let lib = lib()?;
        self.set_accept_all(lib)?;
        let hw = match filters {
            [] => return Ok(FilterSupport::Hardware),
            [f] => {
                let extended = f.is_extended();
                match f.kind() {
                    FilterKind::CodeMask { code, mask } => Some((code, mask)),
                    FilterKind::Range { from, to } => range_to_code_mask(from, to, extended),
                    _ => None,
                }
                .map(|(code, mask)| (code, mask, extended))
            }
            _ => None,
        };
        if let Some((code, mask, extended)) = hw {
            // SAFETY: valid handle, plain values.
            check(lib, unsafe {
                (lib.canSetAcceptanceFilter)(self.handle, code, mask, c_int::from(extended))
            })?;
        }
        Ok(FilterSupport::Software)
    }

    fn status(&self) -> Result<BusStatus> {
        self.ensure_open()?;
        read_status(self.handle)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
            .with_fd(self.fd)
            .with_hardware_filters(true)
            .with_listen_only(true)
            .with_echo(self.receive_own)
    }

    fn channel_info(&self) -> &str {
        &self.channel
    }

    fn flush_tx(&mut self) -> Result<()> {
        self.ensure_open()?;
        let lib = lib()?;
        // SAFETY: valid handle.
        check(lib, unsafe { (lib.canFlushTransmitQueue)(self.handle) })
    }

    fn shutdown(&mut self) -> Result<()> {
        if !self.open {
            return Ok(());
        }
        self.open = false;
        let lib = lib()?;
        // SAFETY: the handle is valid until canClose; it's never used again.
        let (off, close) = unsafe { ((lib.canBusOff)(self.handle), (lib.canClose)(self.handle)) };
        check(lib, off)?;
        check(lib, close)
    }

    fn split_tx(&mut self) -> Result<Box<dyn CanTx>> {
        Ok(Box::new(self.open_tx()?))
    }
}

impl Drop for KvaserBus {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// The transmit handle of a split [`KvaserBus`], from
/// [`KvaserBus::open_tx`]. Its own CANlib handle on the same channel, so it
/// can be used on one thread while the bus receives on another.
#[derive(Debug)]
pub struct KvaserTx {
    handle: sys::canHandle,
    channel: String,
    fd: bool,
    listen_only: bool,
    open: bool,
    _not_sync: PhantomData<Cell<()>>,
}

impl KvaserTx {
    fn ensure_open(&self) -> Result<()> {
        if self.open {
            Ok(())
        } else {
            Err(Error::Shutdown)
        }
    }
}

impl CanTx for KvaserTx {
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()> {
        self.ensure_open()?;
        write(self.handle, self.fd, self.listen_only, msg, timeout)
    }

    fn status(&self) -> Result<BusStatus> {
        self.ensure_open()?;
        read_status(self.handle)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
            .with_fd(self.fd)
            .with_hardware_filters(true)
            .with_listen_only(true)
    }

    fn channel_info(&self) -> &str {
        &self.channel
    }

    fn flush_tx(&mut self) -> Result<()> {
        self.ensure_open()?;
        let lib = lib()?;
        // SAFETY: valid handle.
        check(lib, unsafe { (lib.canFlushTransmitQueue)(self.handle) })
    }

    fn shutdown(&mut self) -> Result<()> {
        if !self.open {
            return Ok(());
        }
        self.open = false;
        let lib = lib()?;
        // SAFETY: the handle is valid until canClose; it's never used again.
        // Going off-bus on one handle leaves the channel on-bus for the others.
        let (off, close) = unsafe { ((lib.canBusOff)(self.handle), (lib.canClose)(self.handle)) };
        check(lib, off)?;
        check(lib, close)
    }
}

impl Drop for KvaserTx {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Send `msg` on an open handle, retrying while the transmit queue is full.
fn write(
    handle: sys::canHandle,
    fd: bool,
    listen_only: bool,
    msg: &CanMessage,
    timeout: Option<Duration>,
) -> Result<()> {
    if listen_only {
        return Err(Error::Unsupported("send on a listen-only bus"));
    }
    // CANlib would transmit one, disturbing the bus.
    if msg.is_error_frame() {
        return Err(Error::InvalidFrame("error frames can't be sent"));
    }
    if msg.is_fd() && !fd {
        return Err(Error::InvalidFrame(
            "CAN FD frame on a bus opened without CAN FD",
        ));
    }
    let lib = lib()?;
    let mut data = [0u8; CANFD_MAX_LEN];
    let src = msg.data();
    let n = src.len().min(CANFD_MAX_LEN);
    data[..n].copy_from_slice(&src[..n]);
    // For CAN FD, CANlib takes the payload length in bytes, not the DLC code.
    let len = msg.len().min(CANFD_MAX_LEN) as c_uint;
    let flags = flags_to_canlib(msg.flags());

    let deadline = Deadline::after(timeout);
    loop {
        // SAFETY: valid handle; `data` outlives the call and holds 64 bytes.
        let status = unsafe {
            (lib.canWrite)(
                handle,
                msg.id() as c_long,
                data.as_mut_ptr() as *mut c_void,
                len,
                flags,
            )
        };
        match status {
            sys::canERR_TXBUFOFL if timeout == Some(Duration::ZERO) => {
                return Err(Error::TxQueueFull);
            }
            sys::canERR_TXBUFOFL if deadline.expired() => return Err(Error::Timeout),
            sys::canERR_TXBUFOFL => std::thread::sleep(Duration::from_millis(1)),
            s => return check(lib, s),
        }
    }
}

/// Controller state and error counters of an open handle.
fn read_status(handle: sys::canHandle) -> Result<BusStatus> {
    let lib = lib()?;
    let mut bits: c_ulong = 0;
    let (mut tx, mut rx, mut overrun): (c_uint, c_uint, c_uint) = (0, 0, 0);
    // SAFETY: valid handle; out-pointers refer to live locals.
    unsafe {
        check(lib, (lib.canReadStatus)(handle, &mut bits))?;
        check(
            lib,
            (lib.canReadErrorCounters)(handle, &mut tx, &mut rx, &mut overrun),
        )?;
    }
    Ok(BusStatus::new(bus_state_from_canlib(bits)).with_error_counters(ErrorCounters { tx, rx }))
}

/// List Kvaser channels, including virtual ones.
pub fn detect() -> Result<Vec<ChannelInfo>> {
    let lib = lib()?;
    ensure_initialized(lib);
    let mut count: c_int = 0;
    // SAFETY: out-pointer refers to a live local.
    check(lib, unsafe { (lib.canGetNumberOfChannels)(&mut count) })?;

    (0..count)
        .map(|index| {
            let mut name = [0u8; 256];
            let mut serial: u64 = 0;
            // SAFETY: buffers are live locals of the sizes passed.
            unsafe {
                check(
                    lib,
                    (lib.canGetChannelData)(
                        index,
                        sys::canCHANNELDATA_CHANNEL_NAME,
                        name.as_mut_ptr() as *mut c_void,
                        name.len(),
                    ),
                )?;
                check(
                    lib,
                    (lib.canGetChannelData)(
                        index,
                        sys::canCHANNELDATA_CARD_SERIAL_NO,
                        &mut serial as *mut u64 as *mut c_void,
                        std::mem::size_of::<u64>(),
                    ),
                )?;
            }
            Ok(
                ChannelInfo::new(NAME, index.to_string(), c_buf_to_string(&name))
                    .with_serial(serial.to_string()),
            )
        })
        .collect()
}
