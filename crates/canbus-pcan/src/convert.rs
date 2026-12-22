//! Translation between `canbus-core` types and PCAN-Basic's native values.

use std::os::raw::c_char;
use std::time::Duration;

use canbus_core::{
    BusConfig, BusState, CANFD_MAX_LEN, CanMessage, Error, MessageFlags, Result, Timing,
};

use crate::NAME;
use crate::ffi as sys;

/// Get the loaded PCAN-Basic, or [`Error::LibraryNotLoaded`].
pub(crate) fn lib() -> Result<&'static sys::PcanLib> {
    sys::get().map_err(|e| Error::LibraryNotLoaded {
        interface: NAME,
        reason: e.to_string(),
    })
}

/// `PCAN_ERROR_OK`, ignoring the informational "caution" bit.
pub(crate) fn is_ok(status: sys::TPCANStatus) -> bool {
    status & !sys::PCAN_ERROR_CAUTION == sys::PCAN_ERROR_OK
}

/// Turn a `TPCANStatus` into a `Result`.
pub(crate) fn check(lib: &sys::PcanLib, status: sys::TPCANStatus) -> Result<()> {
    if is_ok(status) {
        Ok(())
    } else {
        Err(error_from_status(lib, status & !sys::PCAN_ERROR_CAUTION))
    }
}

/// Bits 10-12 of a status hold one of several handle errors as a value,
/// not as independent flags.
const HANDLE_ERROR_FIELD: sys::TPCANStatus = 0x1C00;

/// Map a non-OK `TPCANStatus` onto the vendor-neutral [`Error`].
pub(crate) fn error_from_status(lib: &sys::PcanLib, status: sys::TPCANStatus) -> Error {
    match status & HANDLE_ERROR_FIELD {
        sys::PCAN_ERROR_HWINUSE | sys::PCAN_ERROR_NETINUSE => return Error::ChannelInUse,
        sys::PCAN_ERROR_ILLHW | sys::PCAN_ERROR_ILLNET | sys::PCAN_ERROR_ILLCLIENT => {
            return Error::ChannelNotFound;
        }
        _ => {}
    }
    if status & (sys::PCAN_ERROR_OVERRUN | sys::PCAN_ERROR_QOVERRUN) != 0 {
        Error::Overrun
    } else if status & (sys::PCAN_ERROR_XMTFULL | sys::PCAN_ERROR_QXMTFULL) != 0 {
        Error::TxQueueFull
    } else if status & sys::PCAN_ERROR_BUSOFF != 0 {
        Error::BusOff
    } else if status & (sys::PCAN_ERROR_ILLOPERATION | sys::PCAN_ERROR_ILLMODE) != 0 {
        Error::Unsupported("not supported by this PCAN device or mode")
    } else if status & sys::PCAN_ERROR_REGTEST != 0 {
        Error::Hardware
    } else if status & sys::PCAN_ERROR_NODRIVER != 0 {
        Error::Driver
    } else {
        Error::Backend {
            interface: NAME,
            code: status.into(),
            message: error_text(lib, status),
        }
    }
}

/// PCAN-Basic's (English) description of a status code.
fn error_text(lib: &sys::PcanLib, status: sys::TPCANStatus) -> String {
    const ENGLISH: u16 = 0x09;
    // PCAN-Basic requires a buffer of at least 256 bytes.
    let mut buf = [0u8; 256];
    // SAFETY: the buffer meets the documented minimum size.
    let rc = unsafe { (lib.CAN_GetErrorText)(status, ENGLISH, buf.as_mut_ptr() as *mut c_char) };
    if !is_ok(rc) {
        return format!("PCAN status 0x{status:X}");
    }
    c_buf_to_string(&buf)
}

/// Read a NUL-terminated byte buffer as (lossy) UTF-8.
pub(crate) fn c_buf_to_string(buf: &[u8]) -> String {
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// Map a `CAN_GetStatus` result to a [`BusState`].
///
/// `CAN_GetStatus` reports bus-state bits only; any other bit pattern
/// (e.g. `PCAN_ERROR_QRCVEMPTY`) means the bus itself is fine.
pub(crate) fn bus_state_from_pcan(status: sys::TPCANStatus) -> BusState {
    if status & sys::PCAN_ERROR_BUSOFF != 0 {
        BusState::BusOff
    } else if status & sys::PCAN_ERROR_BUSPASSIVE != 0 {
        BusState::Passive
    } else if status & (sys::PCAN_ERROR_BUSWARNING | sys::PCAN_ERROR_BUSLIGHT) != 0 {
        BusState::Warning
    } else {
        BusState::Active
    }
}

/// Translate `MessageFlags` into the PCAN message-type byte.
///
/// `STANDARD` is 0x00 (absence of `EXTENDED`). Flags PCAN has no transmit
/// equivalent for (e.g. `ECHO`) are dropped.
pub(crate) fn flags_to_pcan(flags: MessageFlags) -> sys::TPCANMessageType {
    let mut out = sys::PCAN_MESSAGE_STANDARD;
    if flags.contains(MessageFlags::RTR) {
        out |= sys::PCAN_MESSAGE_RTR;
    }
    if flags.contains(MessageFlags::EXT) {
        out |= sys::PCAN_MESSAGE_EXTENDED;
    }
    if flags.contains(MessageFlags::FD) {
        out |= sys::PCAN_MESSAGE_FD;
    }
    if flags.contains(MessageFlags::BRS) {
        out |= sys::PCAN_MESSAGE_BRS;
    }
    if flags.contains(MessageFlags::ESI) {
        out |= sys::PCAN_MESSAGE_ESI;
    }
    out
}

/// Translate a data or remote frame's PCAN message-type byte into
/// [`MessageFlags`].
fn flags_from_pcan(msg_type: sys::TPCANMessageType) -> MessageFlags {
    let mut out = if msg_type & sys::PCAN_MESSAGE_EXTENDED != 0 {
        MessageFlags::EXT
    } else {
        MessageFlags::STD
    };
    for (bit, flag) in [
        (sys::PCAN_MESSAGE_RTR, MessageFlags::RTR),
        (sys::PCAN_MESSAGE_FD, MessageFlags::FD),
        (sys::PCAN_MESSAGE_BRS, MessageFlags::BRS),
        (sys::PCAN_MESSAGE_ESI, MessageFlags::ESI),
        (sys::PCAN_MESSAGE_ECHO, MessageFlags::ECHO),
    ] {
        if msg_type & bit != 0 {
            out |= flag;
        }
    }
    out
}

/// Status bits that describe the bus or the receive queue rather than a
/// failed call. The bus goes on receiving, so `recv` reports them as error
/// frames.
const CONDITIONS: sys::TPCANStatus = sys::PCAN_ERROR_BUSLIGHT
    | sys::PCAN_ERROR_BUSHEAVY
    | sys::PCAN_ERROR_BUSPASSIVE
    | sys::PCAN_ERROR_BUSOFF
    | sys::PCAN_ERROR_OVERRUN
    | sys::PCAN_ERROR_QOVERRUN;

/// What `CAN_Read` or `CAN_ReadFD` put in its message buffer, which starts
/// out zeroed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RawMessage {
    pub id: u32,
    pub msg_type: sys::TPCANMessageType,
    /// Payload length in bytes.
    pub len: usize,
    pub data: [u8; CANFD_MAX_LEN],
}

impl RawMessage {
    /// A status or error message, as opposed to a frame.
    fn is_report(&self) -> bool {
        self.msg_type & (sys::PCAN_MESSAGE_STATUS | sys::PCAN_MESSAGE_ERRFRAME) != 0
    }

    /// The driver left the buffer alone.
    fn is_blank(&self) -> bool {
        self.msg_type == 0 && self.id == 0 && self.len == 0
    }
}

/// How to treat the result of one read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadOutcome {
    /// The receive queue is empty.
    Empty,
    /// The buffer holds a message; see [`message`].
    Message,
    /// No message, only these [`CONDITIONS`]; see [`condition`].
    Condition(sys::TPCANStatus),
    /// The driver discarded a message this channel isn't set up for. There
    /// may be more behind it.
    Discarded,
    /// The read failed.
    Failed,
}

/// Interpret the status of a read.
///
/// A status other than `PCAN_ERROR_OK` doesn't mean the read failed: when
/// the message read is a status message, PCAN-Basic also returns the status
/// it carries ("If a status message is read, the return value of the Read
/// method is also the error code"), and the buffer is valid.
pub(crate) fn read_outcome(status: sys::TPCANStatus, msg: &RawMessage) -> ReadOutcome {
    let status = status & !sys::PCAN_ERROR_CAUTION;
    if status == sys::PCAN_ERROR_OK {
        ReadOutcome::Message
    } else if status & sys::PCAN_ERROR_QRCVEMPTY != 0 {
        ReadOutcome::Empty
    } else if status & !(CONDITIONS | sys::PCAN_ERROR_ILLDATA) != 0 {
        ReadOutcome::Failed
    } else if !msg.is_blank() {
        ReadOutcome::Message
    } else if status & CONDITIONS != 0 {
        ReadOutcome::Condition(status & CONDITIONS)
    } else {
        ReadOutcome::Discarded
    }
}

/// The overrun flags for a status.
pub(crate) fn overrun_flags(status: sys::TPCANStatus) -> MessageFlags {
    let mut flags = MessageFlags::empty();
    if status & sys::PCAN_ERROR_OVERRUN != 0 {
        flags |= MessageFlags::ERR_HW_OVERRUN;
    }
    if status & sys::PCAN_ERROR_QOVERRUN != 0 {
        flags |= MessageFlags::ERR_SW_OVERRUN;
    }
    flags
}

/// The error frame for a status, laid out like the driver's own status
/// messages: the status is the payload, big-endian.
pub(crate) fn condition(status: sys::TPCANStatus, timestamp: Option<Duration>) -> CanMessage {
    let flags = MessageFlags::ERROR_FRAME | overrun_flags(status);
    CanMessage::from_raw(0, &status.to_be_bytes(), 4, flags, timestamp)
        .expect("error frames aren't validated")
}

/// Decode a message read with [`ReadOutcome::Message`]. `None` for reports
/// that nothing is wrong.
pub(crate) fn message(
    status: sys::TPCANStatus,
    msg: &RawMessage,
    timestamp: Option<Duration>,
) -> Result<Option<CanMessage>> {
    if !msg.is_report() {
        let data = &msg.data[..msg.len.min(CANFD_MAX_LEN)];
        let flags = flags_from_pcan(msg.msg_type);
        return CanMessage::from_raw(msg.id, data, msg.len as u8, flags, timestamp).map(Some);
    }
    let [a, b, c, d, ..] = msg.data;
    if msg.msg_type & sys::PCAN_MESSAGE_STATUS != 0 {
        // The ID and length of a status message mean nothing.
        let status = u32::from_be_bytes([a, b, c, d]) | (status & CONDITIONS);
        // "The CAN controller has been successfully activated" isn't an error.
        return Ok((status != sys::PCAN_ERROR_OK).then(|| condition(status, timestamp)));
    }
    // Error frames: the ID is the kind of error, and the data is the
    // direction, the position in the bit stream (both as in the SJA1000's
    // error code), and the receive and transmit error counters.
    const FORM: u32 = 2;
    const STUFF: u32 = 4;
    const CRC_SEQUENCE: u8 = 8;
    const CRC_DELIMITER: u8 = 24;
    if msg.id == 0 {
        return Ok(None); // only new counter values, e.g. as the bus recovers
    }
    let mut flags = MessageFlags::ERROR_FRAME;
    if msg.id & FORM != 0 {
        flags |= MessageFlags::ERR_FORM;
    }
    if msg.id & STUFF != 0 {
        flags |= MessageFlags::ERR_STUFF;
    }
    if matches!(b, CRC_SEQUENCE | CRC_DELIMITER) {
        flags |= MessageFlags::ERR_CRC;
    }
    CanMessage::from_raw(msg.id, &[a, b, c, d], 4, flags, timestamp).map(Some)
}

/// PCAN's predefined BTR0/BTR1 code for a classic bitrate, if any.
fn classic_preset(bitrate: u32) -> Option<sys::TPCANBaudrate> {
    Some(match bitrate {
        1_000_000 => sys::PCAN_BAUD_1M,
        800_000 => sys::PCAN_BAUD_800K,
        500_000 => sys::PCAN_BAUD_500K,
        250_000 => sys::PCAN_BAUD_250K,
        125_000 => sys::PCAN_BAUD_125K,
        100_000 => sys::PCAN_BAUD_100K,
        95_000 | 95_238 => sys::PCAN_BAUD_95K,
        83_000 | 83_333 => sys::PCAN_BAUD_83K,
        50_000 => sys::PCAN_BAUD_50K,
        47_000 | 47_619 => sys::PCAN_BAUD_47K,
        33_000 | 33_333 => sys::PCAN_BAUD_33K,
        20_000 => sys::PCAN_BAUD_20K,
        10_000 => sys::PCAN_BAUD_10K,
        5_000 => sys::PCAN_BAUD_5K,
        _ => return None,
    })
}

/// Encode classic timing as SJA1000 BTR0/BTR1 registers (8 MHz clock).
fn timing_to_btr(t: &Timing) -> Option<sys::TPCANBaudrate> {
    let valid = t.clock_hz == 8_000_000
        && (1..=64).contains(&t.brp)
        && (1..=16).contains(&t.tseg1)
        && (1..=8).contains(&t.tseg2)
        && (1..=4).contains(&t.sjw);
    if !valid {
        return None;
    }
    let btr0 = ((t.sjw - 1) << 6) | (t.brp - 1);
    let btr1 = ((t.tseg2 - 1) << 4) | (t.tseg1 - 1);
    Some(((btr0 << 8) | btr1) as sys::TPCANBaudrate)
}

/// The BTR0/BTR1 code for a classic-CAN `CAN_Initialize`.
pub(crate) fn classic_btr(config: &BusConfig) -> Result<sys::TPCANBaudrate> {
    if let Some(t) = &config.timing {
        return timing_to_btr(t).ok_or_else(|| {
            Error::InvalidConfig(
                "PCAN classic timing must use an 8 MHz clock with brp 1-64, tseg1 1-16, \
                 tseg2 1-8 and sjw 1-4"
                    .into(),
            )
        });
    }
    let bitrate = config
        .bitrate
        .ok_or_else(|| Error::InvalidConfig("PCAN requires a bitrate".into()))?;
    classic_preset(bitrate).ok_or_else(|| {
        Error::InvalidConfig(format!(
            "no PCAN preset for bitrate {bitrate}; set explicit timing instead"
        ))
    })
}

/// 80 MHz FD clock timings: (bitrate, brp, tseg1, tseg2, sjw).
const FD_NOMINAL: [(u32, u32, u32, u32, u32); 4] = [
    (125_000, 40, 12, 3, 1),
    (250_000, 20, 12, 3, 1),
    (500_000, 10, 12, 3, 1),
    (1_000_000, 5, 12, 3, 1),
];
const FD_DATA: [(u32, u32, u32, u32, u32); 5] = [
    (500_000, 10, 12, 3, 1),
    (1_000_000, 5, 12, 3, 1),
    (2_000_000, 2, 15, 4, 4),
    (4_000_000, 2, 7, 2, 2),
    (8_000_000, 1, 7, 2, 2),
];
const FD_CLOCK_HZ: u32 = 80_000_000;

fn fd_preset(table: &[(u32, u32, u32, u32, u32)], bitrate: u32) -> Option<Timing> {
    table
        .iter()
        .find(|row| row.0 == bitrate)
        .map(|&(_, brp, tseg1, tseg2, sjw)| Timing {
            clock_hz: FD_CLOCK_HZ,
            brp,
            tseg1,
            tseg2,
            sjw,
        })
}

/// The `CAN_InitializeFD` bitrate string for an FD configuration.
pub(crate) fn fd_bitrate_string(config: &BusConfig) -> Result<String> {
    let fd = config
        .fd
        .ok_or_else(|| Error::InvalidConfig("CAN FD is not enabled".into()))?;
    let nominal = match config.timing {
        Some(t) => t,
        None => {
            let bitrate = config
                .bitrate
                .ok_or_else(|| Error::InvalidConfig("PCAN requires a bitrate".into()))?;
            fd_preset(&FD_NOMINAL, bitrate).ok_or_else(|| {
                Error::InvalidConfig(format!(
                    "no PCAN FD preset for nominal bitrate {bitrate}; presets are 125k, 250k, \
                     500k and 1M, otherwise set explicit timing"
                ))
            })?
        }
    };
    let data = match fd.data_timing {
        Some(t) => t,
        None => fd_preset(&FD_DATA, fd.data_bitrate).ok_or_else(|| {
            Error::InvalidConfig(format!(
                "no PCAN FD preset for data bitrate {}; presets are 500k, 1M, 2M, 4M and 8M, \
                 otherwise set explicit data timing",
                fd.data_bitrate
            ))
        })?,
    };
    if nominal.clock_hz != data.clock_hz {
        return Err(Error::InvalidConfig(
            "PCAN FD nominal and data timing must use the same clock".into(),
        ));
    }
    Ok(format!(
        "f_clock={},nom_brp={},nom_tseg1={},nom_tseg2={},nom_sjw={},\
         data_brp={},data_tseg1={},data_tseg2={},data_sjw={}",
        nominal.clock_hz,
        nominal.brp,
        nominal.tseg1,
        nominal.tseg2,
        nominal.sjw,
        data.brp,
        data.tseg1,
        data.tseg2,
        data.sjw
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_round_trip() {
        for f in [
            MessageFlags::STD,
            MessageFlags::EXT,
            MessageFlags::EXT | MessageFlags::FD | MessageFlags::BRS,
            MessageFlags::STD | MessageFlags::RTR,
        ] {
            assert_eq!(flags_from_pcan(flags_to_pcan(f)), f);
        }
    }

    const TS: Option<Duration> = Some(Duration::from_secs(7));

    fn raw(id: u32, msg_type: sys::TPCANMessageType, payload: &[u8]) -> RawMessage {
        let mut data = [0; CANFD_MAX_LEN];
        data[..payload.len()].copy_from_slice(payload);
        RawMessage {
            id,
            msg_type,
            len: payload.len(),
            data,
        }
    }

    fn status_message(status: sys::TPCANStatus) -> RawMessage {
        raw(0, sys::PCAN_MESSAGE_STATUS, &status.to_be_bytes())
    }

    const BLANK: RawMessage = RawMessage {
        id: 0,
        msg_type: 0,
        len: 0,
        data: [0; CANFD_MAX_LEN],
    };

    #[test]
    fn frames_are_messages_whatever_the_bus_state() {
        let frame = raw(0x123, sys::PCAN_MESSAGE_STANDARD, &[1, 2]);
        for status in [
            sys::PCAN_ERROR_OK,
            sys::PCAN_ERROR_CAUTION,
            sys::PCAN_ERROR_BUSHEAVY,
        ] {
            assert_eq!(read_outcome(status, &frame), ReadOutcome::Message);
            let msg = message(status, &frame, TS).unwrap().unwrap();
            assert_eq!((msg.id(), msg.data()), (0x123, &[1u8, 2][..]));
            assert!(!msg.is_error_frame());
            assert_eq!(msg.timestamp(), TS);
        }
        // An all-zero frame is a frame when the read succeeds.
        assert_eq!(
            read_outcome(sys::PCAN_ERROR_OK, &BLANK),
            ReadOutcome::Message
        );
    }

    #[test]
    fn reading_a_status_message_is_not_a_failed_read() {
        // PCAN-Basic returns the status the message carries.
        for status in [
            sys::PCAN_ERROR_BUSLIGHT,
            sys::PCAN_ERROR_BUSHEAVY,
            sys::PCAN_ERROR_BUSPASSIVE,
            sys::PCAN_ERROR_BUSOFF,
            sys::PCAN_ERROR_OVERRUN,
        ] {
            let m = status_message(status);
            assert_eq!(read_outcome(status, &m), ReadOutcome::Message);
            let msg = message(status, &m, TS).unwrap().unwrap();
            assert!(msg.is_error_frame());
            assert_eq!(msg.data(), status.to_be_bytes());
            assert_eq!(msg.timestamp(), TS);
            assert_eq!(msg.is_overrun(), status == sys::PCAN_ERROR_OVERRUN);
        }
    }

    #[test]
    fn overruns_say_where_frames_were_lost() {
        let flags = |status| {
            let msg = message(status, &status_message(status), None);
            msg.unwrap().unwrap().flags()
        };
        let overruns = MessageFlags::ERR_HW_OVERRUN | MessageFlags::ERR_SW_OVERRUN;
        assert_eq!(
            flags(sys::PCAN_ERROR_OVERRUN) & overruns,
            MessageFlags::ERR_HW_OVERRUN
        );
        assert_eq!(
            flags(sys::PCAN_ERROR_QOVERRUN) & overruns,
            MessageFlags::ERR_SW_OVERRUN
        );
        assert_eq!(
            flags(sys::PCAN_ERROR_BUSOFF) & overruns,
            MessageFlags::empty()
        );
    }

    #[test]
    fn reads_without_a_message() {
        let outcome = |status| read_outcome(status, &BLANK);
        assert_eq!(outcome(sys::PCAN_ERROR_QRCVEMPTY), ReadOutcome::Empty);
        assert_eq!(
            outcome(sys::PCAN_ERROR_QRCVEMPTY | sys::PCAN_ERROR_BUSHEAVY),
            ReadOutcome::Empty
        );
        let lost = sys::PCAN_ERROR_QOVERRUN;
        assert_eq!(outcome(lost), ReadOutcome::Condition(lost));
        assert!(condition(lost, TS).is_overrun());
        assert_eq!(outcome(sys::PCAN_ERROR_ILLDATA), ReadOutcome::Discarded);
        for status in [
            sys::PCAN_ERROR_INITIALIZE,
            sys::PCAN_ERROR_ILLHW,
            sys::PCAN_ERROR_ILLHW | sys::PCAN_ERROR_BUSOFF,
            sys::PCAN_ERROR_ILLOPERATION,
        ] {
            assert_eq!(outcome(status), ReadOutcome::Failed, "0x{status:X}");
        }
    }

    #[test]
    fn error_frames_are_decoded() {
        let decode = |id, data: &[u8]| {
            let m = raw(id, sys::PCAN_MESSAGE_ERRFRAME, data);
            message(sys::PCAN_ERROR_OK, &m, TS).unwrap()
        };
        let stuff = decode(4, &[1, 10, 97, 0]).unwrap();
        assert!(stuff.is_error_frame() && !stuff.is_overrun());
        assert!(stuff.flags().contains(MessageFlags::ERR_STUFF));
        assert_eq!((stuff.id(), stuff.data()), (4, &[1u8, 10, 97, 0][..]));
        let form = decode(2, &[1, 24, 1, 0]).unwrap();
        assert!(
            form.flags()
                .contains(MessageFlags::ERR_FORM | MessageFlags::ERR_CRC)
        );
        assert!(decode(1, &[0, 25, 0, 8]).unwrap().is_error_frame());
    }

    #[test]
    fn reports_that_nothing_is_wrong_are_skipped() {
        let ok = status_message(sys::PCAN_ERROR_OK);
        assert_eq!(message(sys::PCAN_ERROR_OK, &ok, TS), Ok(None));
        let counters = raw(0, sys::PCAN_MESSAGE_ERRFRAME, &[0, 0, 95, 0]);
        assert_eq!(message(sys::PCAN_ERROR_OK, &counters, TS), Ok(None));
    }

    #[test]
    fn bus_state_mapping() {
        assert_eq!(bus_state_from_pcan(sys::PCAN_ERROR_OK), BusState::Active);
        assert_eq!(
            bus_state_from_pcan(sys::PCAN_ERROR_QRCVEMPTY),
            BusState::Active
        );
        assert_eq!(
            bus_state_from_pcan(sys::PCAN_ERROR_BUSOFF),
            BusState::BusOff
        );
        assert_eq!(
            bus_state_from_pcan(sys::PCAN_ERROR_BUSPASSIVE),
            BusState::Passive
        );
        assert_eq!(
            bus_state_from_pcan(sys::PCAN_ERROR_BUSWARNING),
            BusState::Warning
        );
    }

    #[test]
    fn handle_error_field_is_compared_as_a_value() {
        // HWINUSE (0x400) shares bits with ILLHW (0x1400); a bitwise test
        // would misclassify it.
        for (status, in_use) in [
            (sys::PCAN_ERROR_HWINUSE, true),
            (sys::PCAN_ERROR_NETINUSE, true),
            (sys::PCAN_ERROR_ILLHW, false),
            (sys::PCAN_ERROR_ILLNET, false),
            (sys::PCAN_ERROR_ILLCLIENT, false),
        ] {
            let field = status & HANDLE_ERROR_FIELD;
            let is_in_use = field == sys::PCAN_ERROR_HWINUSE || field == sys::PCAN_ERROR_NETINUSE;
            assert_eq!(is_in_use, in_use, "0x{status:X}");
        }
        assert!(is_ok(sys::PCAN_ERROR_CAUTION));
    }

    #[test]
    fn classic_presets_and_timing() {
        let cfg = BusConfig::new(NAME, "PCAN_USBBUS1").bitrate(500_000);
        assert_eq!(classic_btr(&cfg), Ok(sys::PCAN_BAUD_500K));
        assert!(classic_btr(&BusConfig::new(NAME, "x").bitrate(123_456)).is_err());
        assert!(classic_btr(&BusConfig::new(NAME, "x")).is_err());

        // PCAN_BAUD_500K is 0x001C: sjw 1, brp 1, tseg1 13, tseg2 2 at 8 MHz.
        let t = Timing {
            clock_hz: 8_000_000,
            brp: 1,
            tseg1: 13,
            tseg2: 2,
            sjw: 1,
        };
        assert_eq!(t.bitrate(), 500_000);
        let cfg = BusConfig::new(NAME, "x").timing(t);
        assert_eq!(classic_btr(&cfg), Ok(sys::PCAN_BAUD_500K));
        let wrong_clock = BusConfig::new(NAME, "x").timing(Timing {
            clock_hz: 16_000_000,
            ..t
        });
        assert!(classic_btr(&wrong_clock).is_err());
    }

    #[test]
    fn fd_strings() {
        let cfg = BusConfig::new(NAME, "x").bitrate(500_000).fd(2_000_000);
        assert_eq!(
            fd_bitrate_string(&cfg).unwrap(),
            "f_clock=80000000,nom_brp=10,nom_tseg1=12,nom_tseg2=3,nom_sjw=1,\
             data_brp=2,data_tseg1=15,data_tseg2=4,data_sjw=4"
        );
        for (_, brp, tseg1, tseg2, sjw) in FD_NOMINAL.iter().chain(FD_DATA.iter()) {
            let t = Timing {
                clock_hz: FD_CLOCK_HZ,
                brp: *brp,
                tseg1: *tseg1,
                tseg2: *tseg2,
                sjw: *sjw,
            };
            assert!(
                FD_NOMINAL
                    .iter()
                    .chain(FD_DATA.iter())
                    .any(|r| r.0 == t.bitrate())
            );
        }
        assert!(
            fd_bitrate_string(&BusConfig::new(NAME, "x").bitrate(500_000).fd(3_000_000)).is_err()
        );
        assert!(
            fd_bitrate_string(&BusConfig::new(NAME, "x").bitrate(800_000).fd(2_000_000)).is_err()
        );
    }
}
