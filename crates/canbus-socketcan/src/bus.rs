//! The SocketCAN [`CanBus`] implementation (Linux only).

use std::cell::Cell;
use std::fs;
use std::io;
use std::marker::PhantomData;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use canbus_core::{
    BusConfig, BusState, BusStatus, CanBus, CanMessage, CanTx, Capabilities, ChannelInfo, Deadline,
    Error, ErrorCounters, Filter, FilterSupport, MessageFlags, Result,
};
use socketcan::nl::CanState;
use socketcan::{CanCtrlMode, CanFilter, CanInterface, CanSocket, Socket, SocketOptions};

use crate::NAME;
use crate::convert::{
    CAN_ERR_MASK, CANFD_MTU, LinkParams, RawFrame, check_link, from_raw, kernel_filters, to_raw,
};

/// `ARPHRD_CAN`, the `type` of a CAN network interface in sysfs.
const ARPHRD_CAN: u32 = 280;
/// `IFF_UP` in an interface's sysfs `flags`.
const IFF_UP: u32 = 0x1;

/// An open SocketCAN interface: a `CAN_RAW` socket bound to it.
///
/// # Threads
///
/// `SocketCanBus` is `Send` but not `Sync`, like every `canbus` backend.
/// [`SocketCanBus::open_tx`] gives a transmit handle that can be used from
/// another thread at the same time.
#[derive(Debug)]
pub struct SocketCanBus {
    /// `None` once shut down.
    sock: Option<Arc<CanSocket>>,
    channel: String,
    fd: bool,
    listen_only: bool,
    receive_own: bool,
    /// Frames the kernel has dropped from this socket's full receive
    /// buffer, as of the last frame received.
    drops: u32,
    /// The first frame received after an overrun, held back while the
    /// overrun is reported.
    pending: Option<CanMessage>,
    _not_sync: PhantomData<Cell<()>>,
}

impl SocketCanBus {
    /// Open the interface named in `config.channel`. See the crate docs for
    /// what is checked and the accepted options.
    pub fn open(config: &BusConfig) -> Result<Self> {
        let ifname = config.channel.trim();
        if ifname.is_empty() {
            return Err(Error::InvalidConfig(
                "SocketCAN channel must be an interface name such as \"can0\"".into(),
            ));
        }
        let receive_own = config.wants_own_messages()?;
        let error_frames = config.bool_option("error_frames", true)?;

        let sys = Path::new("/sys/class/net").join(ifname);
        let Some(kind) = read_u32(&sys.join("type")) else {
            return Err(Error::ChannelNotFound);
        };
        if kind != ARPHRD_CAN {
            return Err(Error::InvalidConfig(format!(
                "{ifname} is not a CAN interface"
            )));
        }
        if read_u32(&sys.join("flags")).is_some_and(|f| f & IFF_UP == 0) {
            return Err(Error::InvalidConfig(format!(
                "{ifname} is down; bring it up with `ip link set {ifname} up`"
            )));
        }
        let mut link = link_params(ifname);
        link.mtu = read_u32(&sys.join("mtu"));
        check_link(ifname, config, &link)?;

        let sock = CanSocket::open(ifname).map_err(io_error)?;
        let fd = config.fd.is_some();
        if fd {
            sock.set_socket_option_int(libc::SOL_CAN_RAW, libc::CAN_RAW_FD_FRAMES, 1)
                .map_err(io_error)?;
        }
        if error_frames {
            sock.set_error_filter(CAN_ERR_MASK).map_err(io_error)?;
        }
        sock.set_recv_own_msgs(receive_own).map_err(io_error)?;
        sock.set_socket_option_int(libc::SOL_SOCKET, libc::SO_TIMESTAMPNS, 1)
            .map_err(io_error)?;
        // Have the kernel say how many frames it dropped for lack of room.
        sock.set_socket_option_int(libc::SOL_SOCKET, libc::SO_RXQ_OVFL, 1)
            .map_err(io_error)?;
        // Timeouts are implemented with poll(); the socket itself never blocks.
        sock.set_nonblocking(true).map_err(io_error)?;

        Ok(Self {
            sock: Some(Arc::new(sock)),
            channel: ifname.to_owned(),
            fd,
            listen_only: config.listen_only,
            receive_own,
            drops: 0,
            pending: None,
            _not_sync: PhantomData,
        })
    }

    fn sock(&self) -> Result<&CanSocket> {
        self.sock.as_deref().ok_or(Error::Shutdown)
    }

    /// A transmit handle on this interface for use from another thread.
    ///
    /// It shares this bus's socket, so this bus doesn't receive the frames
    /// it sends (unless `receive_own_messages` is set, then as echoes),
    /// while other sockets on the interface, such as `candump`, do. The
    /// socket closes once both are shut down or dropped.
    pub fn open_tx(&mut self) -> Result<SocketCanTx> {
        let sock = self.sock.clone().ok_or(Error::Shutdown)?;
        Ok(SocketCanTx {
            sock: Some(sock),
            channel: self.channel.clone(),
            fd: self.fd,
            listen_only: self.listen_only,
            receive_own: self.receive_own,
            _not_sync: PhantomData,
        })
    }
}

impl CanBus for SocketCanBus {
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()> {
        write(self.sock()?, self.fd, self.listen_only, msg, timeout)
    }

    fn recv(&mut self, timeout: Option<Duration>) -> Result<Option<CanMessage>> {
        let fd = self.sock()?.as_raw_fd();
        if let Some(msg) = self.pending.take() {
            return Ok(Some(msg));
        }
        let deadline = Deadline::after(timeout);
        loop {
            if let Some((msg, drops)) = recv_once(fd)? {
                // The count only comes with frames queued after a loss, and
                // wraps.
                if drops == 0 || drops == self.drops {
                    return Ok(Some(msg));
                }
                self.drops = drops;
                let lost = CanMessage::new_error(MessageFlags::ERR_SW_OVERRUN)
                    .with_timestamp(msg.timestamp());
                self.pending = Some(msg);
                return Ok(Some(lost));
            }
            let remaining = deadline.remaining();
            if remaining.is_some_and(|r| r.is_zero()) {
                return Ok(None);
            }
            wait(fd, libc::POLLIN, remaining)?;
        }
    }

    /// The kernel applies up to 512 code/mask filters exactly, so the result
    /// is [`FilterSupport::Hardware`]. A range that isn't an aligned
    /// power-of-two block can't be expressed; then every frame is let
    /// through and the result is [`FilterSupport::Software`].
    fn set_filters(&mut self, filters: &[Filter]) -> Result<FilterSupport> {
        let sock = self.sock()?;
        match kernel_filters(filters) {
            Some(pairs) if !pairs.is_empty() => {
                let pairs: Vec<CanFilter> = pairs
                    .into_iter()
                    .map(|(id, mask)| CanFilter::new(id, mask))
                    .collect();
                sock.set_filters(&pairs).map_err(io_error)?;
                Ok(FilterSupport::Hardware)
            }
            Some(_) => {
                sock.set_filter_accept_all().map_err(io_error)?;
                Ok(FilterSupport::Hardware)
            }
            None => {
                sock.set_filter_accept_all().map_err(io_error)?;
                Ok(FilterSupport::Software)
            }
        }
    }

    fn status(&self) -> Result<BusStatus> {
        self.sock()?;
        read_status(&self.channel)
    }

    fn capabilities(&self) -> Capabilities {
        capabilities(self.fd, self.receive_own)
    }

    fn channel_info(&self) -> &str {
        &self.channel
    }

    fn shutdown(&mut self) -> Result<()> {
        self.sock = None;
        Ok(())
    }

    fn split_tx(&mut self) -> Result<Box<dyn CanTx>> {
        Ok(Box::new(self.open_tx()?))
    }
}

/// The transmit handle of a split [`SocketCanBus`], from
/// [`SocketCanBus::open_tx`].
#[derive(Debug)]
pub struct SocketCanTx {
    /// `None` once shut down.
    sock: Option<Arc<CanSocket>>,
    channel: String,
    fd: bool,
    listen_only: bool,
    receive_own: bool,
    _not_sync: PhantomData<Cell<()>>,
}

impl CanTx for SocketCanTx {
    fn send(&mut self, msg: &CanMessage, timeout: Option<Duration>) -> Result<()> {
        let sock = self.sock.as_deref().ok_or(Error::Shutdown)?;
        write(sock, self.fd, self.listen_only, msg, timeout)
    }

    fn status(&self) -> Result<BusStatus> {
        self.sock.as_ref().ok_or(Error::Shutdown)?;
        read_status(&self.channel)
    }

    fn capabilities(&self) -> Capabilities {
        capabilities(self.fd, self.receive_own)
    }

    fn channel_info(&self) -> &str {
        &self.channel
    }

    fn shutdown(&mut self) -> Result<()> {
        self.sock = None;
        Ok(())
    }
}

fn capabilities(fd: bool, receive_own: bool) -> Capabilities {
    Capabilities::default()
        .with_fd(fd)
        .with_hardware_filters(true)
        .with_listen_only(true)
        .with_echo(receive_own)
}

/// Send `msg`, retrying while the interface's transmit queue is full.
fn write(
    sock: &CanSocket,
    fd: bool,
    listen_only: bool,
    msg: &CanMessage,
    timeout: Option<Duration>,
) -> Result<()> {
    if listen_only {
        return Err(Error::Unsupported("send on a listen-only bus"));
    }
    if msg.is_fd() && !fd {
        return Err(Error::InvalidFrame(
            "CAN FD frame on a bus opened without CAN FD",
        ));
    }
    let (raw, size) = to_raw(msg)?;
    let deadline = Deadline::after(timeout);
    loop {
        // SAFETY: `raw` is a live, initialised `canfd_frame` of at least
        // `size` bytes.
        let n = unsafe {
            libc::write(
                sock.as_raw_fd(),
                (&raw as *const RawFrame).cast::<libc::c_void>(),
                size,
            )
        };
        if n >= 0 {
            return if n as usize == size {
                Ok(())
            } else {
                Err(backend(n as i64, format!("short write of {n} bytes")))
            };
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            // ENOBUFS: the interface's queue is full; EAGAIN: the socket's.
            Some(libc::ENOBUFS | libc::EAGAIN) => {
                if timeout == Some(Duration::ZERO) {
                    return Err(Error::TxQueueFull);
                }
                if deadline.expired() {
                    return Err(Error::Timeout);
                }
                // ENOBUFS doesn't wake poll(), so back off briefly instead.
                std::thread::sleep(Duration::from_millis(1));
            }
            _ => return Err(io_error(err)),
        }
    }
}

/// Read one queued frame without waiting, with its receive timestamp. Also
/// returns how many frames the socket had dropped when this one was queued.
fn recv_once(fd: RawFd) -> Result<Option<(CanMessage, u32)>> {
    let mut raw = RawFrame::default();
    let mut iov = libc::iovec {
        iov_base: (&mut raw as *mut RawFrame).cast(),
        iov_len: size_of::<RawFrame>(),
    };
    // Room for an SO_TIMESTAMPNS and an SO_RXQ_OVFL control message,
    // suitably aligned.
    #[repr(C, align(8))]
    struct Control([u8; 128]);
    let mut control = Control([0; 128]);
    // SAFETY: a zeroed msghdr is valid; the pointers set below outlive the
    // recvmsg call.
    let mut hdr: libc::msghdr = unsafe { zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = control.0.as_mut_ptr().cast();
    hdr.msg_controllen = control.0.len() as _;

    let n = loop {
        // SAFETY: `hdr` describes live buffers of the stated sizes.
        let n = unsafe { libc::recvmsg(fd, &mut hdr, libc::MSG_DONTWAIT) };
        if n >= 0 {
            break n as usize;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(None),
            _ => return Err(io_error(err)),
        }
    };

    let mut timestamp = None;
    let mut drops = 0;
    // SAFETY: CMSG_* walk the control buffer the kernel just filled.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&hdr);
        while !cmsg.is_null() {
            match ((*cmsg).cmsg_level, (*cmsg).cmsg_type) {
                (libc::SOL_SOCKET, libc::SO_TIMESTAMPNS) => {
                    let ts: libc::timespec = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast());
                    timestamp = Some(Duration::new(
                        ts.tv_sec.max(0) as u64,
                        ts.tv_nsec.clamp(0, 999_999_999) as u32,
                    ));
                }
                (libc::SOL_SOCKET, libc::SO_RXQ_OVFL) => {
                    drops = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast());
                }
                _ => {}
            }
            cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
        }
    }
    // The kernel flags frames this socket sent itself (receive_own_messages).
    let echo = hdr.msg_flags & libc::MSG_CONFIRM != 0;
    let msg = from_raw(&raw, n.min(CANFD_MTU), timestamp, echo)?;
    Ok(Some((msg, drops)))
}

/// Wait until `fd` is ready for `events` or `timeout` passes. Spurious
/// returns are fine: callers loop.
fn wait(fd: RawFd, events: libc::c_short, timeout: Option<Duration>) -> Result<()> {
    let ms = match timeout {
        None => -1,
        // Round up so a short remaining time doesn't become a busy loop.
        Some(t) => i32::try_from(t.as_micros().div_ceil(1000)).unwrap_or(i32::MAX),
    };
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    if unsafe { libc::poll(&mut pfd, 1, ms) } < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINTR) {
            return Err(io_error(err));
        }
    }
    Ok(())
}

/// What netlink reports about the interface's configuration. Errors (no
/// netlink access) leave everything unreported, so nothing is checked.
fn link_params(ifname: &str) -> LinkParams {
    let Ok(params) = CanInterface::open(ifname).and_then(|i| i.can_params()) else {
        return LinkParams::default();
    };
    LinkParams {
        bitrate: params.bit_timing.map(|t| t.bitrate),
        data_bitrate: params.data_bit_timing.map(|t| t.bitrate),
        listen_only: params
            .ctrl_mode
            .map(|m| m.has_mode(CanCtrlMode::ListenOnly)),
        mtu: None,
    }
}

fn read_status(ifname: &str) -> Result<BusStatus> {
    let params = CanInterface::open(ifname)
        .and_then(|i| i.can_params())
        .map_err(|e| backend(0, format!("netlink: {e}")))?;
    let state = match params.state {
        Some(CanState::ErrorActive) => BusState::Active,
        Some(CanState::ErrorWarning) => BusState::Warning,
        Some(CanState::ErrorPassive) => BusState::Passive,
        Some(CanState::BusOff) => BusState::BusOff,
        _ => BusState::Unknown,
    };
    let status = BusStatus::new(state);
    Ok(match params.berr_counter {
        Some(c) => status.with_error_counters(ErrorCounters {
            tx: c.txerr.into(),
            rx: c.rxerr.into(),
        }),
        None => status,
    })
}

/// List the CAN network interfaces (sysfs `type` 280), up or down.
pub fn detect() -> Result<Vec<ChannelInfo>> {
    let entries = match fs::read_dir("/sys/class/net") {
        Ok(entries) => entries,
        Err(e) => return Err(io_error(e)),
    };
    let mut found: Vec<ChannelInfo> = entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if read_u32(&path.join("type"))? != ARPHRD_CAN {
                return None;
            }
            let name = path.file_name()?.to_string_lossy().into_owned();
            let driver = fs::read_link(path.join("device/driver"))
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
            let up = read_u32(&path.join("flags")).is_some_and(|f| f & IFF_UP != 0);
            let description = format!(
                "SocketCAN {}{}",
                driver.map_or("virtual interface".into(), |d| format!("({d})")),
                if up { "" } else { ", down" }
            );
            Some(ChannelInfo::new(NAME, name, description))
        })
        .collect();
    found.sort_by(|a, b| a.channel.cmp(&b.channel));
    Ok(found)
}

/// Read a sysfs number, decimal or `0x` hex.
fn read_u32(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn io_error(e: io::Error) -> Error {
    match e.raw_os_error() {
        Some(libc::ENODEV | libc::ENXIO) => Error::ChannelNotFound,
        Some(code) => backend(code.into(), e.to_string()),
        None => backend(0, e.to_string()),
    }
}

fn backend(code: i64, message: String) -> Error {
    Error::Backend {
        interface: NAME,
        code,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn handles_are_send() {
        assert_send::<SocketCanBus>();
        assert_send::<SocketCanTx>();
    }

    #[test]
    fn missing_interface_is_not_found() {
        let err = SocketCanBus::open(&BusConfig::new(NAME, "nosuchcan9")).unwrap_err();
        assert_eq!(err, Error::ChannelNotFound);
    }

    #[test]
    fn non_can_interface_is_rejected() {
        let err = SocketCanBus::open(&BusConfig::new(NAME, "lo")).unwrap_err();
        assert!(matches!(err, Error::InvalidConfig(_)), "{err:?}");
    }
}
