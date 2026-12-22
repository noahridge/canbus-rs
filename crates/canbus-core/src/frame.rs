//! CAN frame type and flags, vendor-neutral.
//!
//! [`MessageFlags`] uses bit positions chosen for this crate; each backend
//! translates to/from its native flag representation at the FFI boundary.

use core::time::Duration;

use embedded_can::{ExtendedId, Id, StandardId};

use crate::error::{Error, Result};

/// CAN FD Bit Rate Switch.
///
/// Controls whether the data phase of a CAN FD frame is transmitted at
/// the faster FD bitrate (`On`) or at the arbitration bitrate (`Off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Brs {
    /// Switch to the FD data-phase bitrate during the data field.
    On,
    /// Stay at the arbitration-phase bitrate.
    Off,
}

bitflags::bitflags! {
    /// Flags associated with a CAN message.
    ///
    /// The bit values are crate-defined and do **not** match any vendor's
    /// representation. Backends translate when crossing the FFI boundary.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct MessageFlags: u32 {
        /// Remote Transmission Request.
        const RTR = 0x0000_0001;
        /// Standard (11-bit) identifier.
        const STD = 0x0000_0002;
        /// Extended (29-bit) identifier.
        const EXT = 0x0000_0004;
        /// Error frame.
        const ERROR_FRAME = 0x0000_0008;
        /// CAN FD frame.
        const FD = 0x0000_0010;
        /// CAN FD Bit Rate Switch.
        const BRS = 0x0000_0020;
        /// CAN FD Error State Indicator.
        const ESI = 0x0000_0040;
        /// Echo of a frame this bus (or its split transmit half)
        /// transmitted, delivered when
        /// [`receive_own_messages`](crate::BusConfig::receive_own_messages)
        /// is on. It arrives once the frame has been transmitted, so it
        /// doubles as transmit confirmation, and its timestamp is the
        /// transmit time. Echoes go through receive filters like any frame.
        const ECHO = 0x0000_0080;
        /// Received frames were lost in the CAN controller or the device
        /// (set on error frames; see [`CanMessage::is_overrun`]).
        const ERR_HW_OVERRUN = 0x0000_0100;
        /// Received frames were lost in a driver or socket queue because
        /// the application read too slowly (set on error frames; see
        /// [`CanMessage::is_overrun`]).
        const ERR_SW_OVERRUN = 0x0000_0200;
        /// Stuff error (set on error frames).
        const ERR_STUFF = 0x0000_0400;
        /// Form error (set on error frames).
        const ERR_FORM = 0x0000_0800;
        /// CRC error (set on error frames).
        const ERR_CRC = 0x0000_1000;
        /// Bit-0 error (dominant transmitted, recessive monitored).
        const ERR_BIT0 = 0x0000_2000;
        /// Bit-1 error (recessive transmitted, dominant monitored).
        const ERR_BIT1 = 0x0000_4000;
    }
}

/// Maximum payload length for classic CAN.
pub const CAN_MAX_LEN: usize = 8;

/// Maximum payload length for CAN FD.
pub const CANFD_MAX_LEN: usize = 64;

/// Maximum standard (11-bit) CAN identifier.
pub const CAN_STD_ID_MAX: u32 = 0x7FF;

/// Maximum extended (29-bit) CAN identifier.
pub const CAN_EXT_ID_MAX: u32 = 0x1FFF_FFFF;

/// Payload lengths for CAN FD DLC codes 9..=15.
const FD_LENGTHS: [usize; 7] = [12, 16, 20, 24, 32, 48, 64];

/// Round a payload length up to the nearest valid CAN FD frame length
/// (0-8, 12, 16, 20, 24, 32, 48 or 64). Lengths above 64 return 64.
pub fn fd_len_round_up(len: usize) -> usize {
    if len <= CAN_MAX_LEN {
        return len;
    }
    FD_LENGTHS
        .iter()
        .copied()
        .find(|&valid| len <= valid)
        .unwrap_or(CANFD_MAX_LEN)
}

/// Convert a payload length in bytes to the 4-bit DLC code (0..=15).
///
/// Lengths that aren't a valid FD length are rounded up first.
pub fn len_to_dlc(len: usize) -> u8 {
    let len = fd_len_round_up(len);
    if len <= CAN_MAX_LEN {
        len as u8
    } else {
        // `fd_len_round_up` only returns values present in FD_LENGTHS.
        9 + FD_LENGTHS.iter().position(|&l| l == len).unwrap_or(6) as u8
    }
}

/// Convert a 4-bit DLC code to the payload length in bytes.
///
/// Only the low nibble is considered. For classic CAN, codes 9..=15 still
/// mean an 8-byte payload; pass `fd = false` to get that interpretation.
pub fn dlc_to_len(dlc: u8, fd: bool) -> usize {
    let dlc = (dlc & 0x0F) as usize;
    match dlc {
        0..=8 => dlc,
        _ if fd => FD_LENGTHS[dlc - 9],
        _ => CAN_MAX_LEN,
    }
}

/// A CAN data frame (classic or FD).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataFrame {
    pub(crate) id: Id,
    pub(crate) data: Vec<u8>,
    pub(crate) flags: MessageFlags,
    pub(crate) timestamp: Option<Duration>,
}

impl DataFrame {
    /// CAN identifier, standard or extended.
    pub fn id(&self) -> Id {
        self.id
    }

    /// Payload.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Message flags.
    pub fn flags(&self) -> MessageFlags {
        self.flags
    }

    /// True for CAN FD frames.
    pub fn is_fd(&self) -> bool {
        self.flags.contains(MessageFlags::FD)
    }

    /// Receive timestamp. See [`CanMessage::timestamp`].
    pub fn timestamp(&self) -> Option<Duration> {
        self.timestamp
    }
}

/// A CAN Remote Transmission Request frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFrame {
    pub(crate) id: Id,
    pub(crate) len: u8,
    pub(crate) flags: MessageFlags,
    pub(crate) timestamp: Option<Duration>,
}

impl RemoteFrame {
    /// CAN identifier, standard or extended.
    pub fn id(&self) -> Id {
        self.id
    }

    /// Number of bytes requested.
    #[allow(clippy::len_without_is_empty)] // a request, not a container
    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    /// Message flags.
    pub fn flags(&self) -> MessageFlags {
        self.flags
    }

    /// Receive timestamp. See [`CanMessage::timestamp`].
    pub fn timestamp(&self) -> Option<Duration> {
        self.timestamp
    }
}

/// An error reported by the controller or driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorFrame {
    pub(crate) id: u32,
    pub(crate) data: Vec<u8>,
    pub(crate) flags: MessageFlags,
    pub(crate) timestamp: Option<Duration>,
}

impl ErrorFrame {
    /// The backend's raw error identifier, such as SocketCAN's error class
    /// bits. It isn't a CAN ID, and its meaning depends on the backend; 0
    /// if there is none.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The backend's raw error details; often empty.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Message flags. The `ERR_*` flags say what went wrong, as far as the
    /// backend knows.
    pub fn flags(&self) -> MessageFlags {
        self.flags
    }

    /// Receive timestamp. See [`CanMessage::timestamp`].
    pub fn timestamp(&self) -> Option<Duration> {
        self.timestamp
    }
}

/// A CAN message (classic or FD).
///
/// Each variant enforces which fields and flag combinations are valid:
/// - `Data` — data frames (classic CAN and FD)
/// - `Remote` — Remote Transmission Request frames (no payload)
/// - `Error` — error frames reported by the controller or driver, which can
///   only be received
///
/// A data or remote frame always has an ID that fits its format, however it
/// was built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanMessage {
    /// A data frame (classic CAN or CAN FD).
    Data(DataFrame),
    /// A Remote Transmission Request frame.
    Remote(RemoteFrame),
    /// An error frame.
    Error(ErrorFrame),
}

/// Convert a typed [`Id`] into the raw `u32` and matching std/ext flag.
pub fn id_to_raw_and_flag(id: Id) -> (u32, MessageFlags) {
    match id {
        Id::Standard(s) => (u32::from(s.as_raw()), MessageFlags::STD),
        Id::Extended(e) => (e.as_raw(), MessageFlags::EXT),
    }
}

/// The typed ID for a raw one, in the format `flags` names.
fn raw_to_id(raw: u32, flags: MessageFlags) -> Result<Id> {
    match (
        flags.contains(MessageFlags::STD),
        flags.contains(MessageFlags::EXT),
    ) {
        (true, false) => u16::try_from(raw)
            .ok()
            .and_then(StandardId::new)
            .map(Id::Standard)
            .ok_or(Error::InvalidFrame("standard ID is larger than 11 bits")),
        (false, true) => ExtendedId::new(raw)
            .map(Id::Extended)
            .ok_or(Error::InvalidFrame("extended ID is larger than 29 bits")),
        _ => Err(Error::InvalidFrame(
            "a frame needs exactly one of the STD and EXT flags",
        )),
    }
}

impl CanMessage {
    /// Create a classic CAN data frame.
    ///
    /// The `id` may be a [`StandardId`], an [`ExtendedId`] or an [`Id`];
    /// the std/ext flag is taken from its variant.
    ///
    /// Returns [`Error::InvalidFrame`] if `data.len() > 8`.
    pub fn new(id: impl Into<Id>, data: &[u8]) -> Result<Self> {
        if data.len() > CAN_MAX_LEN {
            return Err(Error::InvalidFrame("classic CAN payload exceeds 8 bytes"));
        }
        let id = id.into();
        let (_, flag) = id_to_raw_and_flag(id);
        Ok(CanMessage::Data(DataFrame {
            id,
            data: data.to_vec(),
            flags: flag,
            timestamp: None,
        }))
    }

    /// Create a CAN FD data frame.
    ///
    /// The payload is zero-padded up to the next valid CAN FD length
    /// (0-8, 12, 16, 20, 24, 32, 48 or 64). Pass [`Brs::On`] to switch to the
    /// data-phase bitrate during the data field.
    ///
    /// Returns [`Error::InvalidFrame`] if `data.len() > 64`.
    pub fn new_fd(id: impl Into<Id>, data: &[u8], brs: Brs) -> Result<Self> {
        if data.len() > CANFD_MAX_LEN {
            return Err(Error::InvalidFrame("CAN FD payload exceeds 64 bytes"));
        }
        let mut padded = vec![0u8; fd_len_round_up(data.len())];
        padded[..data.len()].copy_from_slice(data);

        let id = id.into();
        let (_, mut flags) = id_to_raw_and_flag(id);
        flags |= MessageFlags::FD;
        if brs == Brs::On {
            flags |= MessageFlags::BRS;
        }
        Ok(CanMessage::Data(DataFrame {
            id,
            data: padded,
            flags,
            timestamp: None,
        }))
    }

    /// Create a Remote Transmission Request frame requesting `len` bytes.
    ///
    /// Returns [`Error::InvalidFrame`] if `len > 8`.
    pub fn new_remote(id: impl Into<Id>, len: u8) -> Result<Self> {
        if len as usize > CAN_MAX_LEN {
            return Err(Error::InvalidFrame("remote frame length exceeds 8 bytes"));
        }
        let id = id.into();
        let (_, flag) = id_to_raw_and_flag(id);
        Ok(CanMessage::Remote(RemoteFrame {
            id,
            len,
            flags: flag | MessageFlags::RTR,
            timestamp: None,
        }))
    }

    /// Create an error frame carrying `errors`, a set of
    /// [`MessageFlags`]`::ERR_*` flags.
    ///
    /// Intended for backends, to report a condition the driver gives no
    /// frame for, such as lost frames
    /// ([`ERR_SW_OVERRUN`](MessageFlags::ERR_SW_OVERRUN)). Error frames
    /// can't be sent.
    pub fn new_error(errors: MessageFlags) -> Self {
        CanMessage::Error(ErrorFrame {
            id: 0,
            data: Vec::new(),
            flags: errors | MessageFlags::ERROR_FRAME,
            timestamp: None,
        })
    }

    /// Build a received message from raw parts, dispatching on `flags`.
    /// Intended for backend implementations.
    ///
    /// - `ERROR_FRAME` → [`CanMessage::Error`]. `id` and `data` are whatever
    ///   the driver reported and aren't checked.
    /// - `RTR` → [`CanMessage::Remote`] (requesting `len` bytes; `data` ignored)
    /// - otherwise → [`CanMessage::Data`] (payload is `data`; `len` ignored)
    ///
    /// Data and remote frames follow the rules of [`Self::new`],
    /// [`Self::new_fd`] and [`Self::new_remote`]. Returns
    /// [`Error::InvalidFrame`] unless:
    ///
    /// - exactly one of `STD` and `EXT` is set, and `id` fits that format;
    /// - the payload is at most 8 bytes, or 64 with `FD`;
    /// - a remote frame requests at most 8 bytes.
    pub fn from_raw(
        id: u32,
        data: &[u8],
        len: u8,
        flags: MessageFlags,
        timestamp: Option<Duration>,
    ) -> Result<Self> {
        if flags.contains(MessageFlags::ERROR_FRAME) {
            return Ok(CanMessage::Error(ErrorFrame {
                id,
                data: data.to_vec(),
                flags,
                timestamp,
            }));
        }
        let id = raw_to_id(id, flags)?;
        if flags.contains(MessageFlags::RTR) {
            if usize::from(len) > CAN_MAX_LEN {
                return Err(Error::InvalidFrame("remote frame length exceeds 8 bytes"));
            }
            return Ok(CanMessage::Remote(RemoteFrame {
                id,
                len,
                flags,
                timestamp,
            }));
        }
        if flags.contains(MessageFlags::FD) {
            if data.len() > CANFD_MAX_LEN {
                return Err(Error::InvalidFrame("CAN FD payload exceeds 64 bytes"));
            }
        } else if data.len() > CAN_MAX_LEN {
            return Err(Error::InvalidFrame("classic CAN payload exceeds 8 bytes"));
        }
        Ok(CanMessage::Data(DataFrame {
            id,
            data: data.to_vec(),
            flags,
            timestamp,
        }))
    }

    /// Raw CAN identifier (11-bit or 29-bit; see [`Self::is_extended`]).
    /// For error frames, see [`ErrorFrame::id`].
    pub fn id(&self) -> u32 {
        match self {
            CanMessage::Data(f) => id_to_raw_and_flag(f.id).0,
            CanMessage::Remote(f) => id_to_raw_and_flag(f.id).0,
            CanMessage::Error(f) => f.id,
        }
    }

    /// Typed CAN identifier, or `None` for error frames, which don't have
    /// one.
    pub fn typed_id(&self) -> Option<Id> {
        match self {
            CanMessage::Data(f) => Some(f.id),
            CanMessage::Remote(f) => Some(f.id),
            CanMessage::Error(_) => None,
        }
    }

    /// Message payload. Empty for remote frames.
    pub fn data(&self) -> &[u8] {
        match self {
            CanMessage::Data(f) => &f.data,
            CanMessage::Remote(_) => &[],
            CanMessage::Error(f) => &f.data,
        }
    }

    /// Payload length in bytes. For remote frames, the requested length.
    pub fn len(&self) -> usize {
        match self {
            CanMessage::Remote(f) => f.len as usize,
            _ => self.data().len(),
        }
    }

    /// True if [`Self::len`] is zero.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The 4-bit Data Length Code encoding [`Self::len`].
    pub fn dlc(&self) -> u8 {
        len_to_dlc(self.len())
    }

    /// Message flags.
    pub fn flags(&self) -> MessageFlags {
        match self {
            CanMessage::Data(f) => f.flags,
            CanMessage::Remote(f) => f.flags,
            CanMessage::Error(f) => f.flags,
        }
    }

    /// Receive timestamp, set by the backend on received frames.
    ///
    /// Time since the Unix epoch, so timestamps from different buses and
    /// backends can be compared with each other and with
    /// [`SystemTime::now`](std::time::SystemTime::now). Backends that
    /// timestamp in hardware map the device clock onto the host's wall clock
    /// once, when the bus opens. Differences between timestamps keep the
    /// device's precision, but the device clock drifts from the host clock
    /// by tens of ppm.
    pub fn timestamp(&self) -> Option<Duration> {
        match self {
            CanMessage::Data(f) => f.timestamp,
            CanMessage::Remote(f) => f.timestamp,
            CanMessage::Error(f) => f.timestamp,
        }
    }

    /// Return a copy of this message with the given timestamp.
    pub fn with_timestamp(mut self, timestamp: Option<Duration>) -> Self {
        match &mut self {
            CanMessage::Data(f) => f.timestamp = timestamp,
            CanMessage::Remote(f) => f.timestamp = timestamp,
            CanMessage::Error(f) => f.timestamp = timestamp,
        }
        self
    }

    /// Return a copy of this message with [`MessageFlags::ECHO`] set or
    /// cleared.
    pub fn with_echo(mut self, echo: bool) -> Self {
        let flags = match &mut self {
            CanMessage::Data(f) => &mut f.flags,
            CanMessage::Remote(f) => &mut f.flags,
            CanMessage::Error(f) => &mut f.flags,
        };
        flags.set(MessageFlags::ECHO, echo);
        self
    }

    /// True for CAN FD frames.
    pub fn is_fd(&self) -> bool {
        self.flags().contains(MessageFlags::FD)
    }

    /// True for extended (29-bit) frames.
    pub fn is_extended(&self) -> bool {
        self.flags().contains(MessageFlags::EXT)
    }

    /// True for Remote Transmission Request frames.
    pub fn is_remote(&self) -> bool {
        matches!(self, CanMessage::Remote(_))
    }

    /// True for error frames.
    pub fn is_error_frame(&self) -> bool {
        matches!(self, CanMessage::Error(_))
    }

    /// True if this is an error frame saying that received frames were lost
    /// ([`ERR_HW_OVERRUN`](MessageFlags::ERR_HW_OVERRUN) or
    /// [`ERR_SW_OVERRUN`](MessageFlags::ERR_SW_OVERRUN)).
    ///
    /// It comes just before the first frame received after the gap. Until
    /// another frame arrives, backends don't know that any were lost.
    pub fn is_overrun(&self) -> bool {
        self.is_error_frame()
            && self
                .flags()
                .intersects(MessageFlags::ERR_HW_OVERRUN | MessageFlags::ERR_SW_OVERRUN)
    }

    /// True if this is an echo of a frame this bus transmitted.
    pub fn is_echo(&self) -> bool {
        self.flags().contains(MessageFlags::ECHO)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn std(id: u16) -> StandardId {
        StandardId::new(id).expect("test id in range")
    }
    fn ext(id: u32) -> ExtendedId {
        ExtendedId::new(id).expect("test id in range")
    }

    #[test]
    fn new_sets_std_flag_and_len() {
        let msg = CanMessage::new(std(0x123), &[1, 2, 3, 4]).unwrap();
        assert_eq!(msg.id(), 0x123);
        assert_eq!(msg.data(), &[1, 2, 3, 4]);
        assert_eq!(msg.len(), 4);
        assert_eq!(msg.dlc(), 4);
        assert!(msg.flags().contains(MessageFlags::STD));
        assert!(!msg.is_extended());
        assert!(!msg.is_fd());
        assert!(msg.timestamp().is_none());
    }

    #[test]
    fn new_with_extended_id_sets_ext_flag() {
        let msg = CanMessage::new(ext(0x1FFF_FFFF), &[0xAA, 0xBB]).unwrap();
        assert_eq!(msg.id(), 0x1FFF_FFFF);
        assert!(msg.is_extended());
        assert!(!msg.flags().contains(MessageFlags::STD));
        assert_eq!(msg.typed_id(), Some(Id::Extended(ext(0x1FFF_FFFF))));
    }

    #[test]
    fn new_fd_sets_fd_and_brs_flags() {
        let off = CanMessage::new_fd(std(0x100), &[1; 64], Brs::Off).unwrap();
        assert!(off.is_fd());
        assert!(!off.flags().contains(MessageFlags::BRS));
        let on = CanMessage::new_fd(std(0x100), &[2; 32], Brs::On).unwrap();
        assert!(on.flags().contains(MessageFlags::BRS));
    }

    #[test]
    fn fd_payload_is_padded_to_valid_length() {
        let cases: &[(usize, usize, u8)] = &[
            (9, 12, 9),
            (13, 16, 10),
            (17, 20, 11),
            (21, 24, 12),
            (25, 32, 13),
            (33, 48, 14),
            (49, 64, 15),
        ];
        for &(input, padded, dlc) in cases {
            let data: Vec<u8> = (0..input as u8).collect();
            let msg = CanMessage::new_fd(std(0x100), &data, Brs::Off).unwrap();
            assert_eq!(msg.len(), padded);
            assert_eq!(msg.dlc(), dlc);
            assert_eq!(&msg.data()[..input], &data[..]);
            assert!(msg.data()[input..].iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn dlc_and_len_round_trip() {
        for dlc in 0..=15u8 {
            assert_eq!(len_to_dlc(dlc_to_len(dlc, true)), dlc);
        }
        assert_eq!(dlc_to_len(15, false), 8);
        assert_eq!(dlc_to_len(0x1F, true), 64);
    }

    #[test]
    fn remote_frame_reports_requested_len() {
        let rtr = CanMessage::new_remote(std(0x10), 6).unwrap();
        assert!(rtr.is_remote());
        assert!(rtr.data().is_empty());
        assert_eq!(rtr.len(), 6);
        assert_eq!(rtr.dlc(), 6);
    }

    #[test]
    fn from_raw_dispatches_by_flag() {
        let raw = |id, data: &[u8], len, flags| CanMessage::from_raw(id, data, len, flags, None);
        let err = raw(0, &[], 0, MessageFlags::ERROR_FRAME).unwrap();
        assert!(err.is_error_frame());
        let rtr = raw(1, &[], 3, MessageFlags::STD | MessageFlags::RTR).unwrap();
        assert!(rtr.is_remote());
        assert_eq!(rtr.len(), 3);
        let ts = Some(Duration::from_micros(42));
        let data = CanMessage::from_raw(2, &[1], 0, MessageFlags::STD, ts).unwrap();
        assert!(matches!(data, CanMessage::Data(_)));
        assert_eq!(data.timestamp(), ts);
    }

    #[test]
    fn from_raw_error_takes_priority_over_rtr() {
        let flags = MessageFlags::ERROR_FRAME | MessageFlags::RTR;
        let m = CanMessage::from_raw(0, &[], 0, flags, None).unwrap();
        assert!(m.is_error_frame());
        assert!(!m.is_remote());
    }

    #[test]
    fn from_raw_rejects_what_the_constructors_do() {
        use MessageFlags as F;
        let ok = |id, len: usize, flags| CanMessage::from_raw(id, &vec![0; len], 0, flags, None);
        // The largest valid ID and payload of each kind, then one more.
        for (flags, max_id, max_len) in [
            (F::STD, CAN_STD_ID_MAX, CAN_MAX_LEN),
            (F::EXT, CAN_EXT_ID_MAX, CAN_MAX_LEN),
            (F::STD | F::FD, CAN_STD_ID_MAX, CANFD_MAX_LEN),
            (F::EXT | F::FD, CAN_EXT_ID_MAX, CANFD_MAX_LEN),
        ] {
            assert_eq!(ok(max_id, max_len, flags).unwrap().id(), max_id);
            assert!(ok(max_id + 1, 0, flags).is_err(), "{flags:?}");
            assert!(ok(u32::MAX, 0, flags).is_err(), "{flags:?}");
            assert!(ok(0, max_len + 1, flags).is_err(), "{flags:?}");
        }
        // The format must be given, once.
        assert!(ok(1, 0, F::empty()).is_err());
        assert!(ok(1, 0, F::STD | F::EXT).is_err());
        let rtr = |len| CanMessage::from_raw(1, &[], len, F::STD | F::RTR, None);
        assert!(rtr(8).is_ok() && rtr(9).is_err());
    }

    #[test]
    fn error_frames_keep_raw_ids_that_are_not_can_ids() {
        let m =
            CanMessage::from_raw(u32::MAX, &[1; 8], 8, MessageFlags::ERROR_FRAME, None).unwrap();
        assert_eq!((m.id(), m.data().len()), (u32::MAX, 8));
        assert_eq!(m.typed_id(), None);
    }

    #[test]
    fn overruns_are_error_frames() {
        for flag in [MessageFlags::ERR_HW_OVERRUN, MessageFlags::ERR_SW_OVERRUN] {
            let m = CanMessage::new_error(flag);
            assert!(m.is_error_frame() && m.is_overrun());
            assert!(m.flags().contains(flag));
        }
        assert!(!CanMessage::new_error(MessageFlags::ERR_STUFF).is_overrun());
        assert!(!CanMessage::new(std(1), &[]).unwrap().is_overrun());
    }

    #[test]
    fn with_echo_changes_only_the_echo_flag() {
        let msg = CanMessage::new(std(1), &[1]).unwrap();
        let echo = msg.clone().with_echo(true);
        assert!(echo.is_echo());
        assert_eq!(echo.with_echo(false), msg);
    }

    #[test]
    fn frames_can_be_read_from_their_variant() {
        let ts = Some(Duration::from_secs(1));
        let msg = CanMessage::new_fd(ext(0x1234_5678), &[1, 2], Brs::On)
            .unwrap()
            .with_timestamp(ts);
        let CanMessage::Data(f) = &msg else {
            panic!("a data frame")
        };
        assert_eq!(f.id(), Id::Extended(ext(0x1234_5678)));
        assert_eq!((f.data(), f.timestamp()), (&[1, 2][..], ts));
        assert!(f.is_fd() && f.flags().contains(MessageFlags::BRS));

        let msg = CanMessage::new_remote(std(0x10), 6).unwrap();
        let CanMessage::Remote(f) = &msg else {
            panic!("a remote frame")
        };
        assert_eq!((f.id(), f.len()), (Id::Standard(std(0x10)), 6));

        let CanMessage::Error(f) = CanMessage::new_error(MessageFlags::ERR_CRC) else {
            panic!("an error frame")
        };
        assert_eq!((f.id(), f.data()), (0, &[][..]));
        assert!(f.flags().contains(MessageFlags::ERR_CRC));
    }

    #[test]
    fn oversized_payloads_are_rejected() {
        assert!(CanMessage::new(std(0x100), &[0; 9]).is_err());
        assert!(CanMessage::new_fd(std(0x100), &[0; 65], Brs::Off).is_err());
        assert!(CanMessage::new_remote(std(0x100), 9).is_err());
    }
}
