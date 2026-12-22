//! The PCAN [`CanBus`] implementation.

use std::cell::Cell;
use std::ffi::CString;
use std::marker::PhantomData;
use std::os::raw::{c_char, c_void};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use canbus_core::{
    BusConfig, BusStatus, CAN_MAX_LEN, CANFD_MAX_LEN, CanBus, CanMessage, CanTx, Capabilities,
    ChannelInfo, Deadline, Error, Filter, FilterKind, FilterSupport, Result, dlc_to_len,
    len_to_dlc,
};

use crate::NAME;
use crate::channel_name;
use crate::clock::BootClock;
use crate::convert::{
    RawMessage, ReadOutcome, bus_state_from_pcan, c_buf_to_string, check, classic_btr, condition,
    fd_bitrate_string, flags_to_pcan, is_ok, lib, message, overrun_flags, read_outcome,
};
use crate::event::{self, EventHandle, WaitOutcome, wait_for_event};
use crate::ffi as sys;

/// How many messages PCAN-Basic's receive queue holds.
const RECEIVE_QUEUE: usize = 32_768;

/// An open PCAN channel.
///
/// The channel is initialised (and on-bus) once opened; it is uninitialised
/// when shut down or dropped.
///
/// # Threads
///
/// `PcanBus` is `Send` but not `Sync`, like every `canbus` backend.
/// [`PcanBus::open_tx`] gives a transmit handle that can be used from
/// another thread at the same time.
#[derive(Debug)]
pub struct PcanBus {
    handle: sys::TPCANHandle,
    /// `None` once shut down.
    chan: Option<Arc<Channel>>,
    channel: String,
    fd: bool,
    listen_only: bool,
    /// Echo frames are on: sent frames come back as echoes.
    receive_own: bool,
    event: Option<EventHandle>,
    /// Converts the driver's time since boot into Unix time.
    clock: BootClock,
    /// A frame held back while an overrun before it is reported.
    pending: Option<CanMessage>,
    /// The condition the last read reported without a message, so that one
    /// the driver keeps repeating is reported once.
    condition: sys::TPCANStatus,
    _not_sync: PhantomData<Cell<()>>,
}

/// What one read produced.
enum Read {
    Message(CanMessage),
    Condition(sys::TPCANStatus),
    /// Nothing to deliver, but the queue may hold more.
    Skipped,
    Empty,
}

/// An initialised PCAN channel, shared by a bus and its split transmit
/// handle. PCAN-Basic allows one initialisation per channel per process, so
/// both use the same handle; the channel is uninitialised when the last of
/// them lets go.
#[derive(Debug)]
struct Channel {
    handle: sys::TPCANHandle,
}

impl Channel {
    /// Uninitialise now and report the result.
    fn close(self) -> Result<()> {
        let handle = self.handle;
        std::mem::forget(self);
        let lib = lib()?;
        // SAFETY: valid handle; never used again.
        check(lib, unsafe { (lib.CAN_Uninitialize)(handle) })
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        if let Ok(lib) = lib() {
            // SAFETY: valid handle; never used again.
            unsafe { (lib.CAN_Uninitialize)(self.handle) };
        }
    }
}

// SAFETY: the only non-`Send` field is the Windows receive-event HANDLE (a
// raw pointer), which Win32 allows any thread to wait on or close.
// PCAN-Basic itself is thread-safe. `PhantomData<Cell<()>>` keeps the type
// `!Sync`.
unsafe impl Send for PcanBus {}

impl PcanBus {
    /// Open and initialise a PCAN channel. See the crate docs for the
    /// accepted configuration.
    pub fn open(config: &BusConfig) -> Result<Self> {
        let handle = channel_name::parse(&config.channel).ok_or_else(|| {
            Error::InvalidConfig(format!(
                "PCAN channel must be a name such as \"PCAN_USBBUS1\", got `{}`",
                config.channel
            ))
        })?;
        // Validate the bitrate before touching the driver.
        let init = match config.fd {
            Some(_) => Init::Fd(
                CString::new(fd_bitrate_string(config)?)
                    .map_err(|_| Error::InvalidConfig("NUL in bitrate string".into()))?,
            ),
            None => Init::Classic(classic_btr(config)?),
        };
        let receive_own = config.wants_own_messages()?;
        let error_frames = config.bool_option("error_frames", true)?;
        let lib = lib()?;

        if config.listen_only {
            let mut on = sys::PCAN_PARAMETER_ON;
            // SAFETY: valid buffer of the size passed.
            check(lib, unsafe {
                (lib.CAN_SetValue)(
                    handle,
                    sys::PCAN_LISTEN_ONLY,
                    &mut on as *mut u32 as *mut c_void,
                    4,
                )
            })?;
        }

        // SAFETY: plain values / a NUL-terminated string that outlives the call.
        let status = unsafe {
            match &init {
                Init::Classic(btr) => (lib.CAN_Initialize)(handle, *btr, 0, 0, 0),
                Init::Fd(s) => (lib.CAN_InitializeFD)(handle, s.as_ptr() as *mut c_char),
            }
        };
        check(lib, status)?;
        // From here on dropping `chan` uninitialises the channel if setup fails.
        let chan = Arc::new(Channel { handle });

        if receive_own {
            enable_echo_frames(lib, handle)?;
        }
        if error_frames {
            enable_error_frames(lib, handle);
        }

        Ok(Self {
            handle,
            chan: Some(chan),
            channel: channel_name::name(handle),
            fd: config.fd.is_some(),
            listen_only: config.listen_only,
            receive_own,
            event: event::acquire(lib, handle),
            clock: BootClock::anchor(),
            pending: None,
            condition: sys::PCAN_ERROR_OK,
            _not_sync: PhantomData,
        })
    }

    fn ensure_open(&self) -> Result<()> {
        if self.chan.is_some() {
            Ok(())
        } else {
            Err(Error::Shutdown)
        }
    }

    /// A transmit handle on this channel for use from another thread.
    ///
    /// PCAN-Basic allows only one initialisation of a channel per process,
    /// so it shares this bus's channel handle and relies on PCAN-Basic
    /// being thread-safe. The channel stays initialised until both this bus
    /// and the transmit handle are shut down or dropped.
    pub fn open_tx(&mut self) -> Result<PcanTx> {
        let chan = self.chan.clone().ok_or(Error::Shutdown)?;
        Ok(PcanTx {
            handle: self.handle,
            chan: Some(chan),
            channel: self.channel.clone(),
            fd: self.fd,
            listen_only: self.listen_only,
            receive_own: self.receive_own,
            _not_sync: PhantomData,
        })
    }

    /// Read one queued message without waiting.
    fn read_once(&mut self, lib: &sys::PcanLib) -> Result<Read> {
        // SAFETY (both branches): valid handle; out-pointers refer to live locals.
        let (status, raw, micros) = if self.fd {
            let mut m = sys::TPCANMsgFD::default();
            let mut ts: sys::TPCANTimestampFD = 0;
            let status = unsafe { (lib.CAN_ReadFD)(self.handle, &mut m, &mut ts) };
            let raw = RawMessage {
                id: m.ID,
                msg_type: m.MSGTYPE,
                // PCAN reports the 4-bit DLC code; convert it to a byte length.
                len: dlc_to_len(m.DLC, m.MSGTYPE & sys::PCAN_MESSAGE_FD != 0),
                data: m.DATA,
            };
            (status, raw, ts)
        } else {
            let mut m = sys::TPCANMsg::default();
            let mut ts = sys::TPCANTimestamp::default();
            let status = unsafe { (lib.CAN_Read)(self.handle, &mut m, &mut ts) };
            let mut data = [0; CANFD_MAX_LEN];
            data[..CAN_MAX_LEN].copy_from_slice(&m.DATA);
            let raw = RawMessage {
                id: m.ID,
                msg_type: m.MSGTYPE,
                len: usize::from(m.LEN).min(CAN_MAX_LEN),
                data,
            };
            (status, raw, ts.total_micros())
        };
        match read_outcome(status, &raw) {
            ReadOutcome::Empty => Ok(Read::Empty),
            ReadOutcome::Discarded => Ok(Read::Skipped),
            ReadOutcome::Condition(c) => Ok(Read::Condition(c)),
            ReadOutcome::Failed => check(lib, status).map(|()| Read::Skipped),
            ReadOutcome::Message => {
                let timestamp = Some(self.clock.timestamp(micros));
                let Some(msg) = message(status, &raw, timestamp)? else {
                    return Ok(Read::Skipped);
                };
                // An overrun reported along with an ordinary frame.
                let lost = overrun_flags(status);
                if !lost.is_empty() && !msg.is_error_frame() {
                    self.pending = Some(msg);
                    let lost = CanMessage::new_error(lost).with_timestamp(timestamp);
                    return Ok(Read::Message(lost));
                }
                Ok(Read::Message(msg))
            }
        }
    }

    fn set_filter_mode(&self, lib: &sys::PcanLib, mode: u32) -> Result<()> {
        let mut mode = mode;
        // SAFETY: valid buffer of the size passed.
        check(lib, unsafe {
            (lib.CAN_SetValue)(
                self.handle,
                sys::PCAN_MESSAGE_FILTER,
                &mut mode as *mut u32 as *mut c_void,
                4,
            )
        })
    }
}

enum Init {
    Classic(sys::TPCANBaudrate),
    Fd(CString),
}

impl CanBus for PcanBus {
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
        let deadline = Deadline::after(timeout);
        let mut skipped = 0;
        loop {
            // The driver has nothing more to say for now, but there is no
            // event to wait for.
            let mut poll = self.event.is_none();
            match self.read_once(lib)? {
                Read::Message(msg) => {
                    self.condition = sys::PCAN_ERROR_OK;
                    return Ok(Some(msg));
                }
                // Read on at once, since more may be queued, even past the
                // deadline: a caller that polls until `None` must be able to
                // empty the queue. At most one queue's worth, though.
                Read::Skipped => {
                    skipped += 1;
                    if skipped < RECEIVE_QUEUE || !deadline.expired() {
                        continue;
                    }
                }
                Read::Condition(status) if status != self.condition => {
                    self.condition = status;
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok();
                    return Ok(Some(condition(status, now)));
                }
                Read::Condition(_) => poll = true,
                Read::Empty => self.condition = sys::PCAN_ERROR_OK,
            }
            let remaining = deadline.remaining();
            if remaining.is_some_and(|r| r.is_zero()) {
                return Ok(None);
            }
            // Block on the receive event when there is one, otherwise poll.
            // A spurious wake-up just loops back to the read.
            let wait = remaining.unwrap_or(Duration::from_secs(3600));
            match self.event {
                Some(ev) if !poll => match wait_for_event(ev, wait) {
                    WaitOutcome::Signalled | WaitOutcome::Timeout => {}
                    WaitOutcome::Failed => return Err(Error::Driver),
                },
                _ => std::thread::sleep(Duration::from_millis(1).min(wait)),
            }
        }
    }

    /// PCAN filters on one ID range. An empty list is enforced in hardware.
    /// A single range (or a code/mask that forms one) is applied in
    /// hardware, but frames of the other ID format may still pass, so the
    /// result is [`FilterSupport::Software`]; more filters fall back to
    /// software.
    fn set_filters(&mut self, filters: &[Filter]) -> Result<FilterSupport> {
        self.ensure_open()?;
        let lib = lib()?;
        let range = match filters {
            [] => {
                self.set_filter_mode(lib, sys::PCAN_FILTER_OPEN)?;
                return Ok(FilterSupport::Hardware);
            }
            [f] => {
                let extended = f.is_extended();
                match f.kind() {
                    FilterKind::Range { from, to } => Some((from, to)),
                    FilterKind::CodeMask { code, mask } => codemask_to_range(code, mask, extended),
                    _ => None,
                }
                .map(|(from, to)| (from, to, extended))
            }
            _ => None,
        };
        match range {
            Some((from, to, extended)) if from <= to => {
                // Closing first makes the next call set exactly this range
                // instead of widening the previous one.
                self.set_filter_mode(lib, sys::PCAN_FILTER_CLOSE)?;
                let mode = if extended {
                    sys::PCAN_MODE_EXTENDED
                } else {
                    sys::PCAN_MODE_STANDARD
                };
                // SAFETY: valid handle, plain values.
                check(lib, unsafe {
                    (lib.CAN_FilterMessages)(self.handle, from, to, mode)
                })?;
            }
            _ => self.set_filter_mode(lib, sys::PCAN_FILTER_OPEN)?,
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

    // flush_tx: PCAN's only flush (`CAN_Reset`) also discards received
    // frames, so the default `Unsupported` is kept.

    fn shutdown(&mut self) -> Result<()> {
        let Some(chan) = self.chan.take() else {
            return Ok(());
        };
        let lib = lib()?;
        if let Some(ev) = self.event.take() {
            event::release(lib, self.handle, ev);
        }
        close_shared(chan)
    }

    fn split_tx(&mut self) -> Result<Box<dyn CanTx>> {
        Ok(Box::new(self.open_tx()?))
    }
}

impl Drop for PcanBus {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// The transmit handle of a split [`PcanBus`], from [`PcanBus::open_tx`].
#[derive(Debug)]
pub struct PcanTx {
    handle: sys::TPCANHandle,
    /// `None` once shut down.
    chan: Option<Arc<Channel>>,
    channel: String,
    fd: bool,
    listen_only: bool,
    receive_own: bool,
    _not_sync: PhantomData<Cell<()>>,
}

impl PcanTx {
    fn ensure_open(&self) -> Result<()> {
        if self.chan.is_some() {
            Ok(())
        } else {
            Err(Error::Shutdown)
        }
    }
}

impl CanTx for PcanTx {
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
            .with_echo(self.receive_own)
    }

    fn channel_info(&self) -> &str {
        &self.channel
    }

    // flush_tx: unsupported, as for `PcanBus`.

    fn shutdown(&mut self) -> Result<()> {
        match self.chan.take() {
            Some(chan) => close_shared(chan),
            None => Ok(()),
        }
    }
}

/// Turn on echo frames: the channel then receives each frame it sent,
/// flagged `PCAN_MESSAGE_ECHO`, once the frame has been transmitted. Only
/// possible on an initialised channel; needs PCAN-Basic 4.6.0 and device
/// driver 4.3.0 or later.
fn enable_echo_frames(lib: &sys::PcanLib, handle: sys::TPCANHandle) -> Result<()> {
    let mut on = sys::PCAN_PARAMETER_ON;
    // SAFETY: valid handle; valid buffer of the size passed.
    let status = unsafe {
        (lib.CAN_SetValue)(
            handle,
            sys::PCAN_ALLOW_ECHO_FRAMES,
            &mut on as *mut u32 as *mut c_void,
            4,
        )
    };
    // Older libraries don't know the parameter; older drivers or devices
    // reject it.
    const UNSUPPORTED: sys::TPCANStatus =
        sys::PCAN_ERROR_ILLPARAMTYPE | sys::PCAN_ERROR_ILLPARAMVAL | sys::PCAN_ERROR_ILLOPERATION;
    if !is_ok(status) && status & UNSUPPORTED != 0 {
        return Err(Error::Unsupported(
            "receive_own_messages: needs PCAN-Basic 4.6.0 and PCAN driver 4.3.0 or later",
        ));
    }
    check(lib, status)
}

/// Turn on error frames, which PCAN-Basic leaves off. Only possible on an
/// initialised channel. Best effort: without them (an old library, or a
/// device that can't report them) the bus still works.
fn enable_error_frames(lib: &sys::PcanLib, handle: sys::TPCANHandle) {
    let mut on = sys::PCAN_PARAMETER_ON;
    // SAFETY: valid handle; valid buffer of the size passed.
    unsafe {
        (lib.CAN_SetValue)(
            handle,
            sys::PCAN_ALLOW_ERROR_FRAMES,
            &mut on as *mut u32 as *mut c_void,
            4,
        );
    }
}

/// Let go of a shared channel, uninitialising it if this was the last user.
fn close_shared(chan: Arc<Channel>) -> Result<()> {
    match Arc::into_inner(chan) {
        Some(chan) => chan.close(),
        None => Ok(()),
    }
}

/// Send `msg`, polling while the transmit queue is full (PCAN has no
/// blocking write).
fn write(
    handle: sys::TPCANHandle,
    fd: bool,
    listen_only: bool,
    msg: &CanMessage,
    timeout: Option<Duration>,
) -> Result<()> {
    if listen_only {
        return Err(Error::Unsupported("send on a listen-only bus"));
    }
    // PCAN-Basic has no such message type to send: it would go out as a
    // data frame.
    if msg.is_error_frame() {
        return Err(Error::InvalidFrame("error frames can't be sent"));
    }
    if msg.is_fd() && !fd {
        return Err(Error::InvalidFrame(
            "CAN FD frame on a bus opened without CAN FD",
        ));
    }
    let lib = lib()?;
    let deadline = Deadline::after(timeout);
    loop {
        match check(lib, write_once(lib, handle, fd, msg)) {
            Err(Error::TxQueueFull) if timeout == Some(Duration::ZERO) => {
                return Err(Error::TxQueueFull);
            }
            Err(Error::TxQueueFull) if deadline.expired() => return Err(Error::Timeout),
            Err(Error::TxQueueFull) => std::thread::sleep(Duration::from_millis(1)),
            other => return other,
        }
    }
}

fn write_once(
    lib: &sys::PcanLib,
    handle: sys::TPCANHandle,
    fd: bool,
    msg: &CanMessage,
) -> sys::TPCANStatus {
    let src = msg.data();
    // SAFETY (both branches): valid handle; the message is a live local.
    if fd {
        let len = src.len().min(CANFD_MAX_LEN);
        let mut m = sys::TPCANMsgFD {
            ID: msg.id(),
            MSGTYPE: flags_to_pcan(msg.flags()),
            DLC: len_to_dlc(msg.len()),
            ..Default::default()
        };
        m.DATA[..len].copy_from_slice(&src[..len]);
        unsafe { (lib.CAN_WriteFD)(handle, &mut m) }
    } else {
        let len = src.len().min(CAN_MAX_LEN);
        let mut m = sys::TPCANMsg {
            ID: msg.id(),
            MSGTYPE: flags_to_pcan(msg.flags()),
            LEN: msg.len().min(CAN_MAX_LEN) as u8,
            ..Default::default()
        };
        m.DATA[..len].copy_from_slice(&src[..len]);
        unsafe { (lib.CAN_Write)(handle, &mut m) }
    }
}

fn read_status(handle: sys::TPCANHandle) -> Result<BusStatus> {
    let lib = lib()?;
    // SAFETY: valid handle.
    let raw = unsafe { (lib.CAN_GetStatus)(handle) };
    Ok(BusStatus::new(bus_state_from_pcan(raw)))
}

/// Translate a code/mask filter into an inclusive range, when the
/// don't-care bits within the ID width form one contiguous low-order block.
pub(crate) fn codemask_to_range(code: u32, mask: u32, extended: bool) -> Option<(u32, u32)> {
    let id_bits: u32 = if extended { 0x1FFF_FFFF } else { 0x7FF };
    let inv = !mask & id_bits;
    // `inv` must be of the form (1 << n) - 1, i.e. only the low n bits.
    if inv & inv.wrapping_add(1) != 0 {
        return None;
    }
    Some((code & mask & id_bits, (code | inv) & id_bits))
}

/// List the PCAN channels attached to this machine (available or occupied).
pub fn detect() -> Result<Vec<ChannelInfo>> {
    let lib = lib()?;
    let mut count: u32 = 0;
    // SAFETY: valid buffer of the size passed.
    check(lib, unsafe {
        (lib.CAN_GetValue)(
            sys::PCAN_NONEBUS,
            sys::PCAN_ATTACHED_CHANNELS_COUNT,
            &mut count as *mut u32 as *mut c_void,
            4,
        )
    })?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut raw = vec![sys::TPCANChannelInformation::default(); count as usize];
    let bytes = raw.len() * std::mem::size_of::<sys::TPCANChannelInformation>();
    // SAFETY: `raw` holds `count` entries, `bytes` long.
    let status = unsafe {
        (lib.CAN_GetValue)(
            sys::PCAN_NONEBUS,
            sys::PCAN_ATTACHED_CHANNELS,
            raw.as_mut_ptr() as *mut c_void,
            bytes as u32,
        )
    };
    if !is_ok(status) {
        check(lib, status)?;
    }
    Ok(raw
        .into_iter()
        .map(|info| {
            ChannelInfo::new(
                NAME,
                channel_name::name(info.channel_handle),
                format!(
                    "{} (controller {})",
                    c_buf_to_string(&info.device_name),
                    info.controller_number
                ),
            )
            .with_serial(info.device_id.to_string())
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn bus_is_send() {
        assert_send::<PcanBus>();
        assert_send::<PcanTx>();
    }

    #[test]
    fn codemask_exact_match_is_single_id_range() {
        assert_eq!(codemask_to_range(0x100, 0x7FF, false), Some((0x100, 0x100)));
        assert_eq!(
            codemask_to_range(0x1AB_CDEF, 0x1FFF_FFFF, true),
            Some((0x1AB_CDEF, 0x1AB_CDEF))
        );
    }

    #[test]
    fn codemask_contiguous_low_bits_form_a_range() {
        assert_eq!(codemask_to_range(0x100, 0x7FC, false), Some((0x100, 0x103)));
        assert_eq!(codemask_to_range(0x000, 0x000, false), Some((0x000, 0x7FF)));
    }

    #[test]
    fn codemask_non_contiguous_dontcare_is_rejected() {
        assert_eq!(codemask_to_range(0x000, 0x7FA, false), None);
    }

    #[test]
    fn invalid_channel_is_rejected_before_loading() {
        let err = PcanBus::open(&BusConfig::new(NAME, "usb1").bitrate(500_000)).unwrap_err();
        assert!(matches!(err, Error::InvalidConfig(_)));
        let err = PcanBus::open(&BusConfig::new(NAME, "PCAN_USBBUS1")).unwrap_err();
        assert!(matches!(err, Error::InvalidConfig(_)), "missing bitrate");
    }
}
