//! The candump log format (`candump -L`), as written by Linux can-utils and
//! read by `canplayer`, `log2asc` and many other tools.
//!
//! ```text
//! (1436509052.249713) vcan0 123#DEADBEEF
//! (1436509052.250128) vcan0 12345678#00.11.22
//! (1436509052.250412) vcan0 1F334455#R
//! (1436509052.250731) vcan1 123##5112233445566778899AABB T
//! (1436509052.251052) vcan0 20000080#0000000000000000
//! ```
//!
//! Each line is a timestamp in seconds since the Unix epoch, an interface
//! name, and a frame:
//!
//! | Frame | Meaning |
//! |---|---|
//! | `123#DEADBEEF` | standard ID (3 hex digits), classic data |
//! | `12345678#...` | extended ID (8 hex digits) |
//! | `123#R`, `123#R5` | remote frame, optionally requesting 5 bytes |
//! | `123##5...` | CAN FD; the digit is the flags: 1 BRS, 2 ESI, 4 FDF |
//! | `20000080#...` | error frame: `CAN_ERR_FLAG` plus SocketCAN error classes |
//!
//! A trailing ` T` or ` R` (`candump -x`) marks transmitted and received
//! frames. The reader also accepts `.` between data bytes, lowercase hex,
//! nanosecond timestamps (`candump -N`) and padded interface names.
//!
//! Limits:
//! - Timestamps are written with microsecond resolution, like `candump`.
//! - A classic frame's raw DLC above 8 (`123#1122334455667788_E`) is read as
//!   DLC 8: [`CanMessage`] has no field for it.
//! - Error frames are written in SocketCAN's encoding. Frames received from
//!   SocketCAN keep their exact bytes; frames from other backends are
//!   encoded from their [`MessageFlags`] error bits, so vendor-specific
//!   details beyond those are lost.
//! - CAN XL lines are rejected with [`Error::Unsupported`].

use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::time::Duration;

use canbus_core::{
    CAN_EXT_ID_MAX, CAN_MAX_LEN, CAN_STD_ID_MAX, CANFD_MAX_LEN, CanMessage, MessageFlags,
    fd_len_round_up,
};

use crate::{Direction, Error, LogReader, LogWriter, Record, Result, unix_now};

// <linux/can.h>
const CAN_ERR_FLAG: u32 = 0x2000_0000;
const CAN_ERR_MASK: u32 = 0x1FFF_FFFF;
const CANFD_BRS: u8 = 0x01;
const CANFD_ESI: u8 = 0x02;
const CANFD_FDF: u8 = 0x04;

/// Writes the candump log format.
///
/// Wrap files in a [`std::io::BufWriter`]: every record is one small write.
/// [`create`](crate::create) does this for you.
#[derive(Debug)]
pub struct CandumpWriter<W: Write> {
    out: Option<W>,
    names: Vec<String>,
    directions: bool,
    line: String,
}

impl<W: Write> CandumpWriter<W> {
    /// Write to `out`. Channel `n` is named `can<n>` unless
    /// [`channel_names`](Self::channel_names) says otherwise.
    pub fn new(out: W) -> Self {
        Self {
            out: Some(out),
            names: Vec::new(),
            directions: true,
            line: String::with_capacity(64),
        }
    }

    /// Interface names for channels `0, 1, …`. Channels past the end of the
    /// list are named `can<n>`.
    pub fn channel_names<S: Into<String>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
        self.names = names.into_iter().map(Into::into).collect();
        self
    }

    /// Whether to end each line with ` T` or ` R`, as `candump -x` does
    /// (default `true`). Tools that don't know the marker, such as
    /// `canplayer`, ignore it.
    pub fn directions(mut self, on: bool) -> Self {
        self.directions = on;
        self
    }

    /// Get the underlying writer back, flushed.
    pub fn into_inner(mut self) -> Result<W> {
        let mut out = self.out.take().ok_or(Error::Finished)?;
        out.flush()?;
        Ok(out)
    }
}

impl<W: Write> LogWriter for CandumpWriter<W> {
    fn write(&mut self, record: &Record) -> Result<()> {
        if self.out.is_none() {
            return Err(Error::Finished);
        }
        let ts = record.timestamp().unwrap_or_else(unix_now);
        let mut line = std::mem::take(&mut self.line);
        line.clear();
        let _ = write!(line, "({:010}.{:06}) ", ts.as_secs(), ts.subsec_micros());
        let start = line.len();
        match self.names.get(usize::from(record.channel)) {
            Some(name) => line.push_str(name),
            None => {
                let _ = write!(line, "can{}", record.channel);
            }
        }
        let name = &line[start..];
        if name.is_empty() || name.contains(char::is_whitespace) {
            let err = Error::Unsupported(format!(
                "candump interface names can't be empty or contain spaces: `{name}`"
            ));
            self.line = line;
            return Err(err);
        }
        line.push(' ');
        if let Err(e) = push_frame(&record.message, &mut line) {
            self.line = line;
            return Err(e);
        }
        if self.directions {
            line.push_str(match record.direction {
                Direction::Tx => " T",
                Direction::Rx => " R",
            });
        }
        line.push('\n');
        let res = self
            .out
            .as_mut()
            .expect("checked above")
            .write_all(line.as_bytes());
        self.line = line;
        Ok(res?)
    }

    fn flush(&mut self) -> Result<()> {
        Ok(self.out.as_mut().ok_or(Error::Finished)?.flush()?)
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(mut out) = self.out.take() {
            out.flush()?;
        }
        Ok(())
    }
}

/// Reads the candump log format. Blank lines are skipped; each other line
/// yields one record or an error, and reading can continue after an error.
#[derive(Debug)]
pub struct CandumpReader<R: BufRead> {
    input: R,
    line_no: u64,
    names: Vec<String>,
    buf: String,
}

impl<R: BufRead> CandumpReader<R> {
    /// Read from `input`.
    pub fn new(input: R) -> Self {
        Self {
            input,
            line_no: 0,
            names: Vec::new(),
            buf: String::new(),
        }
    }

    fn channel(&mut self, name: &str) -> Result<u16> {
        if let Some(i) = self.names.iter().position(|n| n == name) {
            return Ok(i as u16);
        }
        let i = u16::try_from(self.names.len())
            .map_err(|_| Error::Unsupported("more than 65536 interfaces".into()))?;
        self.names.push(name.to_owned());
        Ok(i)
    }
}

impl<R: BufRead> Iterator for CandumpReader<R> {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            self.buf.clear();
            match self.input.read_line(&mut self.buf) {
                Ok(0) => return None,
                Ok(_) => {}
                Err(e) => return Some(Err(e.into())),
            }
            self.line_no += 1;
            let line = std::mem::take(&mut self.buf);
            let res = if line.trim().is_empty() {
                None
            } else {
                Some(self.parse_line(&line))
            };
            self.buf = line;
            if let Some(res) = res {
                return Some(res);
            }
        }
    }
}

impl<R: BufRead> CandumpReader<R> {
    fn parse_line(&mut self, line: &str) -> Result<Record> {
        let at = self.line_no;
        let err = |message: String| Error::Parse { line: at, message };
        let mut fields = line.split_whitespace();
        let (Some(ts), Some(name), Some(frame)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(err("expected `(timestamp) interface frame`".to_owned()));
        };
        let ts = parse_timestamp(ts).map_err(err)?;
        let message = frame_from_str(frame).map_err(|e| match e {
            FrameError::Invalid(m) => err(format!("`{frame}`: {m}")),
            FrameError::Unsupported(m) => Error::Unsupported(format!("line {at}: {m}")),
        })?;
        let direction = match fields.next() {
            Some(x) if x.starts_with('T') => Direction::Tx,
            _ => Direction::Rx,
        };
        Ok(Record {
            message: message.with_timestamp(Some(ts)),
            channel: self.channel(name)?,
            direction,
        })
    }
}

impl<R: BufRead + Send> LogReader for CandumpReader<R> {
    fn channel_names(&self) -> &[String] {
        &self.names
    }
}

/// `(1436509052.249713)`, with 1 to 9 fractional digits.
fn parse_timestamp(s: &str) -> Result<Duration, String> {
    let bad = || format!("bad timestamp `{s}`, expected `(seconds.fraction)`");
    let inner = s
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(bad)?;
    let (secs, frac) = inner.split_once('.').ok_or_else(bad)?;
    if secs.is_empty()
        || frac.is_empty()
        || frac.len() > 9
        || !secs.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    let secs: u64 = secs.parse().map_err(|_| bad())?;
    let nanos = frac.parse::<u32>().map_err(|_| bad())? * 10u32.pow(9 - frac.len() as u32);
    Ok(Duration::new(secs, nanos))
}

enum FrameError {
    Invalid(String),
    Unsupported(String),
}

fn invalid(m: impl Into<String>) -> FrameError {
    FrameError::Invalid(m.into())
}

fn hex_value(s: &str) -> Option<u32> {
    if s.bytes().all(|b| b.is_ascii_hexdigit()) {
        u32::from_str_radix(s, 16).ok()
    } else {
        None
    }
}

/// Parse one frame in candump syntax, as `cansend` takes it: `123#DEADBEEF`,
/// `12345678#00.11.22`, `123#R`, `123##1112233` (see the
/// [module docs](self)). Surrounding whitespace is ignored.
///
/// ```
/// let msg = canbus_log::candump::parse_frame("123#DEADBEEF").unwrap();
/// assert_eq!((msg.id(), msg.data()), (0x123, &[0xDE, 0xAD, 0xBE, 0xEF][..]));
/// ```
pub fn parse_frame(s: &str) -> Result<CanMessage> {
    frame_from_str(s.trim()).map_err(|e| match e {
        FrameError::Invalid(m) => Error::InvalidFrame(format!("`{}`: {m}", s.trim())),
        FrameError::Unsupported(m) => Error::Unsupported(m),
    })
}

/// Format a frame in candump syntax, the inverse of [`parse_frame`].
/// Frames longer than their kind allows are [`Error::Unsupported`].
pub fn format_frame(msg: &CanMessage) -> Result<String> {
    let mut out = String::with_capacity(32);
    push_frame(msg, &mut out)?;
    Ok(out)
}

/// Parse a frame such as `123#DEADBEEF`, without its timestamp.
fn frame_from_str(s: &str) -> Result<CanMessage, FrameError> {
    let b = s.as_bytes();
    let (raw_id, rest, eight_digits) = if b.len() >= 4 && b[3] == b'#' {
        (hex_value(&s[..3]), &s[4..], false)
    } else if b.len() >= 21 && b[5] == b'#' && b[20] == b'#' {
        return Err(FrameError::Unsupported("CAN XL frames".into()));
    } else if b.len() >= 9 && b[8] == b'#' {
        (hex_value(&s[..8]), &s[9..], true)
    } else {
        return Err(invalid("expected a 3- or 8-digit hex ID followed by `#`"));
    };
    let raw_id = raw_id.ok_or_else(|| invalid("the ID isn't hexadecimal"))?;

    if eight_digits && raw_id & CAN_ERR_FLAG != 0 {
        let class = raw_id & CAN_ERR_MASK;
        let mut data = parse_data(rest, CAN_MAX_LEN)?;
        data.resize(CAN_MAX_LEN, 0);
        let flags = MessageFlags::ERROR_FRAME | socketcan_error::decode(class, &data);
        return Ok(CanMessage::from_raw(
            class,
            &data,
            CAN_MAX_LEN as u8,
            flags,
            None,
        ));
    }
    let id_flag = if eight_digits {
        if raw_id > CAN_EXT_ID_MAX {
            return Err(invalid("extended ID is larger than 29 bits"));
        }
        MessageFlags::EXT
    } else {
        if raw_id > CAN_STD_ID_MAX {
            return Err(invalid("standard ID is larger than 0x7FF"));
        }
        MessageFlags::STD
    };

    if let Some(r) = rest.strip_prefix(['R', 'r']) {
        // Optional requested length, then an optional raw DLC (`_E`), which
        // has no place in a CanMessage.
        let len = match r.as_bytes().first() {
            None => 0,
            Some(&c) => match (c as char).to_digit(16) {
                Some(n) if n as usize <= CAN_MAX_LEN => n as u8,
                _ => return Err(invalid("remote frame length must be 0 to 8")),
            },
        };
        let tail = r.get(1..).unwrap_or("");
        if !tail.is_empty() && !is_raw_dlc(tail, len as usize) {
            return Err(invalid(
                "unexpected characters after the remote frame length",
            ));
        }
        return Ok(CanMessage::from_raw(
            raw_id,
            &[],
            len,
            id_flag | MessageFlags::RTR,
            None,
        ));
    }

    if let Some(fd) = rest.strip_prefix('#') {
        let mut chars = fd.chars();
        let fd_flags = chars
            .next()
            .and_then(|c| c.to_digit(16))
            .ok_or_else(|| invalid("CAN FD frames need a flags digit after `##`"))?
            as u8;
        let mut data = parse_data(chars.as_str(), CANFD_MAX_LEN)?;
        data.resize(fd_len_round_up(data.len()), 0);
        let mut flags = id_flag | MessageFlags::FD;
        if fd_flags & CANFD_BRS != 0 {
            flags |= MessageFlags::BRS;
        }
        if fd_flags & CANFD_ESI != 0 {
            flags |= MessageFlags::ESI;
        }
        return Ok(CanMessage::from_raw(
            raw_id,
            &data,
            data.len() as u8,
            flags,
            None,
        ));
    }

    // A raw DLC (`_E`) may follow 8 data bytes.
    let (body, dlc) = match rest.rsplit_once('_') {
        Some((body, dlc)) => (body, Some(dlc)),
        None => (rest, None),
    };
    let data = parse_data(body, CAN_MAX_LEN)?;
    if let Some(dlc) = dlc
        && !is_raw_dlc(&format!("_{dlc}"), data.len())
    {
        return Err(invalid(
            "a raw DLC (`_9` to `_F`) may only follow 8 data bytes",
        ));
    }
    Ok(CanMessage::from_raw(
        raw_id,
        &data,
        data.len() as u8,
        id_flag,
        None,
    ))
}

/// `_9` to `_F` after an 8-byte payload or length.
fn is_raw_dlc(s: &str, len: usize) -> bool {
    let b = s.as_bytes();
    len == CAN_MAX_LEN
        && b.len() == 2
        && b[0] == b'_'
        && matches!(b[1], b'9' | b'A'..=b'F' | b'a'..=b'f')
}

/// Hex byte pairs, optionally separated by `.`.
fn parse_data(s: &str, max: usize) -> Result<Vec<u8>, FrameError> {
    let digits: Vec<u8> = s.bytes().filter(|&b| b != b'.').collect();
    if !digits.len().is_multiple_of(2) {
        return Err(invalid("data must be whole bytes (pairs of hex digits)"));
    }
    if digits.len() / 2 > max {
        return Err(invalid(format!("more than {max} data bytes")));
    }
    digits
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|p| u8::from_str_radix(p, 16).ok())
                .filter(|_| pair.iter().all(u8::is_ascii_hexdigit))
                .ok_or_else(|| invalid("data isn't hexadecimal"))
        })
        .collect()
}

/// Append `msg` as a candump frame, such as `123#DEADBEEF`.
fn push_frame(msg: &CanMessage, out: &mut String) -> Result<()> {
    let push_hex = |out: &mut String, data: &[u8]| {
        for b in data {
            let _ = write!(out, "{b:02X}");
        }
    };
    if msg.is_error_frame() {
        let (class, data) = socketcan_error::encode(msg);
        let _ = write!(out, "{:08X}#", CAN_ERR_FLAG | class);
        push_hex(out, &data);
        return Ok(());
    }
    let id = msg.id();
    if msg.is_extended() {
        if id > CAN_EXT_ID_MAX {
            return Err(Error::Unsupported(format!(
                "extended ID {id:#X} is larger than 29 bits"
            )));
        }
        let _ = write!(out, "{id:08X}#");
    } else {
        if id > CAN_STD_ID_MAX {
            return Err(Error::Unsupported(format!(
                "standard ID {id:#X} is larger than 0x7FF"
            )));
        }
        let _ = write!(out, "{id:03X}#");
    }
    if msg.is_remote() {
        out.push('R');
        let len = msg.len().min(CAN_MAX_LEN);
        if len > 0 {
            let _ = write!(out, "{len:X}");
        }
    } else if msg.is_fd() {
        let flags = msg.flags();
        let mut fd = CANFD_FDF;
        if flags.contains(MessageFlags::BRS) {
            fd |= CANFD_BRS;
        }
        if flags.contains(MessageFlags::ESI) {
            fd |= CANFD_ESI;
        }
        let _ = write!(out, "#{fd:X}");
        push_hex(out, &msg.data()[..msg.data().len().min(CANFD_MAX_LEN)]);
    } else {
        if msg.data().len() > CAN_MAX_LEN {
            return Err(Error::Unsupported(
                "classic frame with more than 8 data bytes".into(),
            ));
        }
        push_hex(out, msg.data());
    }
    Ok(())
}

/// SocketCAN's error frame encoding (`<linux/can/error.h>`): class bits in
/// the ID, details in 8 data bytes. Mirrors the `canbus-socketcan` backend.
mod socketcan_error {
    use canbus_core::{CAN_MAX_LEN, CanMessage, MessageFlags};

    const CAN_ERR_CRTL: u32 = 0x0000_0004;
    const CAN_ERR_PROT: u32 = 0x0000_0008;
    const CAN_ERR_CRTL_RX_OVERFLOW: u8 = 0x01;
    const CAN_ERR_PROT_FORM: u8 = 0x02;
    const CAN_ERR_PROT_STUFF: u8 = 0x04;
    const CAN_ERR_PROT_BIT0: u8 = 0x08;
    const CAN_ERR_PROT_BIT1: u8 = 0x10;
    const CAN_ERR_PROT_LOC_CRC_SEQ: u8 = 0x08;
    const CAN_ERR_PROT_LOC_CRC_DEL: u8 = 0x18;

    const PROT_KINDS: [(u8, MessageFlags); 4] = [
        (CAN_ERR_PROT_FORM, MessageFlags::ERR_FORM),
        (CAN_ERR_PROT_STUFF, MessageFlags::ERR_STUFF),
        (CAN_ERR_PROT_BIT0, MessageFlags::ERR_BIT0),
        (CAN_ERR_PROT_BIT1, MessageFlags::ERR_BIT1),
    ];

    /// The `ERR_*` flags this module can encode.
    fn error_bits() -> MessageFlags {
        MessageFlags::ERR_HW_OVERRUN
            | MessageFlags::ERR_SW_OVERRUN
            | MessageFlags::ERR_FORM
            | MessageFlags::ERR_STUFF
            | MessageFlags::ERR_BIT0
            | MessageFlags::ERR_BIT1
            | MessageFlags::ERR_CRC
    }

    /// The `ERR_*` flags described by a SocketCAN error frame.
    pub fn decode(class: u32, data: &[u8]) -> MessageFlags {
        let byte = |i: usize| data.get(i).copied().unwrap_or(0);
        let mut flags = MessageFlags::empty();
        if class & CAN_ERR_CRTL != 0 && byte(1) & CAN_ERR_CRTL_RX_OVERFLOW != 0 {
            flags |= MessageFlags::ERR_HW_OVERRUN;
        }
        if class & CAN_ERR_PROT != 0 {
            for (bit, flag) in PROT_KINDS {
                if byte(2) & bit != 0 {
                    flags |= flag;
                }
            }
            if matches!(byte(3), CAN_ERR_PROT_LOC_CRC_SEQ | CAN_ERR_PROT_LOC_CRC_DEL) {
                flags |= MessageFlags::ERR_CRC;
            }
        }
        flags
    }

    /// Class bits and data for an error frame. A frame that is already in
    /// SocketCAN's encoding (8 data bytes describing exactly its flags, as
    /// the SocketCAN backend delivers) keeps its bytes, including details
    /// such as controller state and error counters that have no flag.
    /// Otherwise the encoding is built from the flags. A software overrun
    /// has no SocketCAN equivalent and is written as a receive overflow.
    pub fn encode(msg: &CanMessage) -> (u32, [u8; CAN_MAX_LEN]) {
        let flags = msg.flags() & error_bits();
        let mut data = [0u8; CAN_MAX_LEN];
        if msg.data().len() == CAN_MAX_LEN
            && msg.id() <= 0x3FF
            && !flags.contains(MessageFlags::ERR_SW_OVERRUN)
            && decode(msg.id(), msg.data()) == flags
        {
            data.copy_from_slice(msg.data());
            return (msg.id(), data);
        }
        let mut class = 0;
        if flags.intersects(MessageFlags::ERR_HW_OVERRUN | MessageFlags::ERR_SW_OVERRUN) {
            class |= CAN_ERR_CRTL;
            data[1] |= CAN_ERR_CRTL_RX_OVERFLOW;
        }
        for (bit, flag) in PROT_KINDS {
            if flags.contains(flag) {
                class |= CAN_ERR_PROT;
                data[2] |= bit;
            }
        }
        if flags.contains(MessageFlags::ERR_CRC) {
            class |= CAN_ERR_PROT;
            data[3] = CAN_ERR_PROT_LOC_CRC_SEQ;
        }
        (class, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canbus_core::{Brs, ExtendedId, StandardId};

    fn std(id: u16, data: &[u8]) -> CanMessage {
        CanMessage::new(StandardId::new(id).unwrap(), data).unwrap()
    }
    fn ext(id: u32, data: &[u8]) -> CanMessage {
        CanMessage::new(ExtendedId::new(id).unwrap(), data).unwrap()
    }

    fn frame(msg: &CanMessage) -> String {
        let mut s = String::new();
        push_frame(msg, &mut s).unwrap();
        s
    }

    fn parse(s: &str) -> CanMessage {
        match frame_from_str(s) {
            Ok(m) => m,
            Err(FrameError::Invalid(e) | FrameError::Unsupported(e)) => panic!("{s}: {e}"),
        }
    }

    fn parse_err(s: &str) -> String {
        match frame_from_str(s) {
            Ok(m) => panic!("{s} parsed as {m:?}"),
            Err(FrameError::Invalid(e) | FrameError::Unsupported(e)) => e,
        }
    }

    #[test]
    fn frames_format_like_can_utils() {
        let id = StandardId::new(0x123).unwrap();
        let cases = [
            (std(0x123, &[0xDE, 0xAD, 0xBE, 0xEF]), "123#DEADBEEF"),
            (std(0x7FF, &[]), "7FF#"),
            (ext(0x1234_5678, &[0, 0x11]), "12345678#0011"),
            (ext(0x10, &[]), "00000010#"),
            (CanMessage::new_remote(id, 0).unwrap(), "123#R"),
            (CanMessage::new_remote(id, 5).unwrap(), "123#R5"),
            (
                CanMessage::new_fd(id, &[1, 2, 3], Brs::On).unwrap(),
                "123##5010203",
            ),
            (CanMessage::new_fd(id, &[], Brs::Off).unwrap(), "123##4"),
            (
                CanMessage::new_fd(id, &[0xAA; 9], Brs::Off).unwrap(),
                "123##4AAAAAAAAAAAAAAAAAA000000",
            ),
        ];
        for (msg, text) in cases {
            assert_eq!(frame(&msg), text);
            assert_eq!(parse(text), msg, "{text}");
        }
        let esi = CanMessage::from_raw(
            0x10,
            &[0; 8],
            8,
            MessageFlags::STD | MessageFlags::FD | MessageFlags::ESI | MessageFlags::BRS,
            None,
        );
        assert_eq!(frame(&esi), "010##70000000000000000");
        assert_eq!(parse("010##70000000000000000"), esi);
    }

    #[test]
    fn lenient_input() {
        assert_eq!(
            parse("123#de.ad.be.ef"),
            std(0x123, &[0xDE, 0xAD, 0xBE, 0xEF])
        );
        assert_eq!(
            parse("123#r"),
            CanMessage::new_remote(StandardId::new(0x123).unwrap(), 0).unwrap()
        );
        // FD flags without FDF, as older can-utils wrote them.
        let fd = parse("123##1AA");
        assert!(fd.is_fd() && fd.flags().contains(MessageFlags::BRS));
        // A raw DLC is accepted, but a CanMessage can't keep it.
        assert_eq!(
            parse("123#1122334455667788_E"),
            std(0x123, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])
        );
        assert_eq!(parse("123#R8_A").len(), 8);
    }

    #[test]
    fn invalid_frames() {
        for bad in [
            "",
            "12#00",
            "1234#00",
            "800#00",
            "XYZ#00",
            "123#0",
            "123#GG",
            "123#000000000000000000",
            "123#R9",
            "123#R1x",
            "123##",
            "123##G00",
            "123#11_E",
            "40000000#00",
        ] {
            assert!(!parse_err(bad).is_empty(), "{bad}");
        }
        assert!(matches!(
            frame_from_str("00123#11:22:12345678#00"),
            Err(FrameError::Unsupported(_))
        ));
    }

    #[test]
    fn error_frames() {
        // A SocketCAN error frame keeps its bytes, including the controller
        // state (data[1] bit 0x04, receive warning) that has no flag.
        let raw = "2000000C#0005040800000000";
        let msg = parse(raw);
        assert!(msg.is_error_frame());
        assert_eq!(msg.id(), 0x0C);
        let f = msg.flags();
        assert!(f.contains(
            MessageFlags::ERR_HW_OVERRUN | MessageFlags::ERR_STUFF | MessageFlags::ERR_CRC
        ));
        assert_eq!(frame(&msg), raw);

        // Vendor error frames are encoded from their flags.
        let vendor = CanMessage::from_raw(
            0x123,
            &[],
            0,
            MessageFlags::ERROR_FRAME | MessageFlags::ERR_BIT0 | MessageFlags::ERR_SW_OVERRUN,
            None,
        );
        let text = frame(&vendor);
        assert_eq!(text, "2000000C#0001080000000000");
        let back = parse(&text);
        assert!(
            back.flags()
                .contains(MessageFlags::ERR_BIT0 | MessageFlags::ERR_HW_OVERRUN)
        );

        let generic = CanMessage::from_raw(0, &[], 0, MessageFlags::ERROR_FRAME, None);
        assert_eq!(frame(&generic), "20000000#0000000000000000");
    }

    #[test]
    fn timestamps() {
        assert_eq!(
            parse_timestamp("(1436509052.249713)").unwrap(),
            Duration::new(1_436_509_052, 249_713_000)
        );
        assert_eq!(
            parse_timestamp("(0000000001.123456789)").unwrap(),
            Duration::new(1, 123_456_789)
        );
        assert_eq!(
            parse_timestamp("(5.1)").unwrap(),
            Duration::new(5, 100_000_000)
        );
        for bad in [
            "1.0",
            "(1)",
            "(.5)",
            "(1.)",
            "(1.1234567890)",
            "(-1.0)",
            "(1.0",
        ] {
            assert!(parse_timestamp(bad).is_err(), "{bad}");
        }
    }

    fn write_all(records: &[Record], names: &[&str]) -> String {
        let mut w = CandumpWriter::new(Vec::new()).channel_names(names.iter().copied());
        for r in records {
            w.write(r).unwrap();
        }
        String::from_utf8(w.into_inner().unwrap()).unwrap()
    }

    #[test]
    fn lines_round_trip() {
        let ts = Duration::new(1_436_509_052, 249_713_000);
        let records = vec![
            Record {
                message: std(0x123, &[1, 2]).with_timestamp(Some(ts)),
                channel: 0,
                direction: Direction::Rx,
            },
            Record {
                message: ext(0x1ABC, &[]).with_timestamp(Some(ts + Duration::from_micros(5))),
                channel: 1,
                direction: Direction::Tx,
            },
        ];
        let text = write_all(&records, &["vcan0"]);
        assert_eq!(
            text,
            "(1436509052.249713) vcan0 123#0102 R\n(1436509052.249718) can1 00001ABC# T\n"
        );
        let mut reader = CandumpReader::new(text.as_bytes());
        let back: Vec<Record> = reader.by_ref().collect::<Result<_>>().unwrap();
        assert_eq!(back, records);
        assert_eq!(reader.channel_names(), ["vcan0", "can1"]);
    }

    #[test]
    fn reader_accepts_can_utils_output() {
        // Padded names, no direction, nanoseconds, CRLF and blank lines.
        let text = "(1700000000.000001)  can0 123#11\r\n\n(1700000000.000000002) vcan10 456#R T\n";
        let recs: Vec<Record> = CandumpReader::new(text.as_bytes())
            .collect::<Result<_>>()
            .unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!((recs[0].channel, recs[0].direction), (0, Direction::Rx));
        assert_eq!(recs[1].timestamp(), Some(Duration::new(1_700_000_000, 2)));
        assert_eq!((recs[1].channel, recs[1].direction), (1, Direction::Tx));
    }

    #[test]
    fn reader_reports_bad_lines_and_continues() {
        let text =
            "(1.000000) can0 123#00\ngarbage\n(2.000000) can0 123#XY\n(3.000000) can0 456#\n";
        let res: Vec<Result<Record>> = CandumpReader::new(text.as_bytes()).collect();
        assert_eq!(res.len(), 4);
        assert!(res[0].is_ok() && res[3].is_ok());
        assert!(matches!(res[1], Err(Error::Parse { line: 2, .. })));
        assert!(
            matches!(&res[2], Err(Error::Parse { line: 3, message }) if message.contains("123#XY"))
        );
    }

    #[test]
    fn writer_rejects_names_with_spaces_and_writes_after_finish() {
        let rec = Record::new(0, std(1, &[]).with_timestamp(Some(Duration::ZERO)));
        let mut w = CandumpWriter::new(Vec::new()).channel_names(["my can"]);
        assert!(matches!(w.write(&rec), Err(Error::Unsupported(_))));
        let mut w = CandumpWriter::new(Vec::new()).directions(false);
        w.write(&rec).unwrap();
        w.finish().unwrap();
        assert!(matches!(w.write(&rec), Err(Error::Finished)));
    }
}
