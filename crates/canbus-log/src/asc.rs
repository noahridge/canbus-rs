//! Vector ASC, the text log format of CANalyzer and CANoe, also written by
//! Kvaser kvlclib, python-can and can-utils `log2asc`.
//!
//! ```text
//! date Sat Dec 19 22:05:33.123 2026
//! base hex  timestamps absolute
//! internal events logged
//! // version 13.0.0
//! Begin Triggerblock Sat Dec 19 22:05:33.123 2026
//!    0.000000 Start of measurement
//!    0.001234 1  123             Rx   d 4 DE AD BE EF
//!    0.002345 2  1ABCDEF0x       Tx   d 3 01 02 03
//!    0.003456 1  7FF             Rx   r 4
//!    0.004567 CANFD   1 Rx        456                                   1 0 d 12 00 01 02 03 04 05 06 07 08 09 0A 0B        0    0     3000 0 0 0 0 0
//!    0.005678 1  ErrorFrame
//! End TriggerBlock
//! ```
//!
//! Each event line is a time offset in seconds, a channel number (from 1)
//! and the frame. The header's date plus the offset gives the record's
//! Unix time; dates are local time unless you set another
//! [`TimeZone`].
//!
//! The reader is lenient, because every tool writes a slightly different
//! variant:
//! - header dates with or without a weekday, milliseconds and `am`/`pm`,
//!   in English or German;
//! - `base dec` files and `timestamps relative` files;
//! - CAN FD lines with or without a symbolic name, in either the current
//!   column order or CANoe 7's, and classic frames in the CAN FD layout;
//! - remote frames with or without a DLC;
//! - anything after a frame's data (`Length = …`, `BitCount = …`).
//!
//! Lines that aren't CAN frames (comments, statistics, chip status, LIN,
//! J1939 and other events) are skipped. Transmit requests (`TxRq`) are
//! skipped too: they aren't frames on the bus.
//!
//! Limits:
//! - Offsets are written with microsecond resolution and the header date
//!   with millisecond resolution; offsets are measured from the date as
//!   written, so the Unix times read back are exact to the microsecond.
//! - A classic frame's raw DLC above 8 is read as 8.
//! - Error frames carry no detail: they are written as `ErrorFrame` and
//!   read with only [`MessageFlags::ERROR_FRAME`].
//! - CAN XL lines are rejected with [`Error::Unsupported`].

use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::time::Duration;

use canbus_core::{CAN_MAX_LEN, CANFD_MAX_LEN, CanMessage, MessageFlags, dlc_to_len, len_to_dlc};

use crate::lines::Lines;
use crate::time::{floor_millis, format_header_date, parse_header_date};
use crate::{Direction, Error, LogReader, LogWriter, Record, Result, TimeZone, unix_now};

// Flags of a `CANFD` line.
const ASC_FLAG_RTR: u32 = 0x0010;
const ASC_FLAG_FDF: u32 = 0x1000;
const ASC_FLAG_BRS: u32 = 0x2000;
const ASC_FLAG_ESI: u32 = 0x4000;

/// Writes Vector ASC.
///
/// The header is written with the first record, dated by its timestamp,
/// so a file's offsets start near zero. Wrap files in a
/// [`std::io::BufWriter`]; [`create`](crate::create) does this for you.
#[derive(Debug)]
pub struct AscWriter<W: Write> {
    out: Option<W>,
    zone: TimeZone,
    /// Unix time of offset zero, once the header is written.
    start: Option<Duration>,
    line: String,
}

impl<W: Write> AscWriter<W> {
    /// Write to `out`, with header dates in local time.
    pub fn new(out: W) -> Self {
        Self {
            out: Some(out),
            zone: TimeZone::Local,
            start: None,
            line: String::with_capacity(128),
        }
    }

    /// The time zone for the header's dates (default local time).
    pub fn time_zone(mut self, zone: TimeZone) -> Self {
        self.zone = zone;
        self
    }

    /// Get the underlying writer back, flushed. The file has no
    /// `End TriggerBlock` line unless [`finish`](LogWriter::finish) was
    /// called first, which can't be done here; use `finish` for complete
    /// files.
    pub fn into_inner(mut self) -> Result<W> {
        let mut out = self.out.take().ok_or(Error::Finished)?;
        out.flush()?;
        Ok(out)
    }

    fn write_header(&mut self, at: Duration) -> Result<Duration> {
        let start = floor_millis(at);
        let date = format_header_date(self.zone.civil(start));
        let out = self.out.as_mut().ok_or(Error::Finished)?;
        write!(
            out,
            "date {date}\nbase hex  timestamps absolute\ninternal events logged\n\
             // version 13.0.0\nBegin Triggerblock {date}\n   0.000000 Start of measurement\n"
        )?;
        self.start = Some(start);
        Ok(start)
    }
}

impl<W: Write> LogWriter for AscWriter<W> {
    fn write(&mut self, record: &Record) -> Result<()> {
        if self.out.is_none() {
            return Err(Error::Finished);
        }
        let ts = record.timestamp().unwrap_or_else(unix_now);
        let start = match self.start {
            Some(s) => s,
            None => self.write_header(ts)?,
        };
        let offset = ts.saturating_sub(start);
        let mut line = std::mem::take(&mut self.line);
        line.clear();
        let res = format_event(&mut line, offset, record);
        if res.is_ok() {
            let out = self.out.as_mut().expect("checked above");
            if let Err(e) = out.write_all(line.as_bytes()) {
                self.line = line;
                return Err(e.into());
            }
        }
        self.line = line;
        res
    }

    fn flush(&mut self) -> Result<()> {
        Ok(self.out.as_mut().ok_or(Error::Finished)?.flush()?)
    }

    fn finish(&mut self) -> Result<()> {
        if self.out.is_none() {
            return Ok(());
        }
        if self.start.is_none() {
            self.write_header(unix_now())?;
        }
        let mut out = self.out.take().expect("checked above");
        out.write_all(b"End TriggerBlock\n")?;
        out.flush()?;
        Ok(())
    }
}

fn format_id(msg: &CanMessage) -> String {
    if msg.is_extended() {
        format!("{:X}x", msg.id())
    } else {
        format!("{:X}", msg.id())
    }
}

/// One event line, laid out like can-utils `log2asc` (which follows
/// CANalyzer's columns).
fn format_event(line: &mut String, offset: Duration, record: &Record) -> Result<()> {
    let msg = &record.message;
    let ch = u32::from(record.channel) + 1;
    let dir = match record.direction {
        Direction::Rx => "Rx",
        Direction::Tx => "Tx",
    };
    let _ = write!(
        line,
        "{:>4}.{:06} ",
        offset.as_secs(),
        offset.subsec_micros()
    );
    if msg.is_error_frame() {
        let _ = writeln!(line, "{ch:<2} ErrorFrame");
        return Ok(());
    }
    if msg.is_fd() {
        let mut flags = ASC_FLAG_FDF;
        let flag = |f: MessageFlags| msg.flags().contains(f);
        if flag(MessageFlags::BRS) {
            flags |= ASC_FLAG_BRS;
        }
        if flag(MessageFlags::ESI) {
            flags |= ASC_FLAG_ESI;
        }
        if msg.data().len() > CANFD_MAX_LEN {
            return Err(Error::Unsupported(
                "CAN FD frame with more than 64 data bytes".into(),
            ));
        }
        let _ = write!(
            line,
            "CANFD {ch:>3} {dir:<4} {:>11}{:34}{} {} {:x} {:>2}",
            format_id(msg),
            "",
            u8::from(flag(MessageFlags::BRS)),
            u8::from(flag(MessageFlags::ESI)),
            len_to_dlc(msg.data().len()),
            msg.data().len(),
        );
        for b in msg.data() {
            let _ = write!(line, " {b:02X}");
        }
        let _ = writeln!(line, " {:>8} {:>4} {flags:>8X} 0 0 0 0 0", 0, 0);
        return Ok(());
    }
    let _ = write!(line, "{ch:<2} {:<15} {dir:<4} ", format_id(msg));
    if msg.is_remote() {
        let _ = writeln!(line, "r {:X}", msg.len());
        return Ok(());
    }
    if msg.data().len() > CAN_MAX_LEN {
        return Err(Error::Unsupported(
            "classic frame with more than 8 data bytes".into(),
        ));
    }
    let _ = write!(line, "d {:X}", msg.data().len());
    for b in msg.data() {
        let _ = write!(line, " {b:02X}");
    }
    line.push('\n');
    Ok(())
}

/// Reads Vector ASC. Each frame line yields one record or an error, and
/// reading can continue after an error unless it is [`Error::Io`]; other
/// lines are skipped.
#[derive(Debug)]
pub struct AscReader<R: BufRead> {
    lines: Lines<R>,
    zone: TimeZone,
    buf: String,
    hex: bool,
    relative: bool,
    /// Unix time of offset zero: the last `Begin Triggerblock` date, else
    /// the `date` line, else the epoch.
    start: Duration,
    /// For relative timestamps: the time of the previous event.
    last: Duration,
}

impl<R: BufRead> AscReader<R> {
    /// Read from `input`, taking header dates as local time.
    pub fn new(input: R) -> Self {
        Self {
            lines: Lines::new(input),
            zone: TimeZone::Local,
            buf: String::new(),
            hex: true,
            relative: false,
            start: Duration::ZERO,
            last: Duration::ZERO,
        }
    }

    /// The time zone of the header's dates (default local time).
    pub fn time_zone(mut self, zone: TimeZone) -> Self {
        self.zone = zone;
        self
    }

    fn date(&self, s: &str) -> Result<Duration> {
        parse_header_date(s)
            .and_then(|t| self.zone.unix(t))
            .ok_or_else(|| Error::Parse {
                line: self.lines.number(),
                message: format!("can't read the date `{}`", s.trim()),
            })
    }

    /// Handle one line: `Ok(None)` for lines that aren't frames.
    fn line(&mut self, line: &str) -> Result<Option<Record>> {
        let trimmed = line.trim();
        let mut words = trimmed.split_whitespace();
        let Some(first) = words.next() else {
            return Ok(None);
        };
        let lower = first.to_ascii_lowercase();
        match lower.as_str() {
            "date" => {
                // A later `Begin Triggerblock` date wins.
                let rest = trimmed[first.len()..].trim();
                self.start = self.date(rest)?;
                self.last = self.start;
                return Ok(None);
            }
            "base" => {
                let words: Vec<String> = words.map(str::to_ascii_lowercase).collect();
                self.hex = words.first().map(String::as_str) != Some("dec");
                if let Some(i) = words.iter().position(|w| w == "timestamps") {
                    self.relative = words.get(i + 1).map(String::as_str) == Some("relative");
                }
                return Ok(None);
            }
            "begin" => {
                if words
                    .next()
                    .is_some_and(|w| w.eq_ignore_ascii_case("triggerblock"))
                {
                    let rest: Vec<&str> = words.collect();
                    if !rest.is_empty() {
                        self.start = self.date(&rest.join(" "))?;
                    }
                    self.last = self.start;
                }
                return Ok(None);
            }
            _ => {}
        }
        let Some(offset) = parse_offset(first) else {
            return Ok(None); // comments, `End TriggerBlock`, header lines
        };
        // Relative offsets count from the previous event of any kind, so
        // events that aren't frames (and bad lines) still move the clock.
        // A damaged or hostile file can hold any offset: one past what a
        // `Duration` holds is a bad line, not a panic.
        let base = if self.relative { self.last } else { self.start };
        let ts = base.checked_add(offset).ok_or_else(|| Error::Parse {
            line: self.lines.number(),
            message: format!("time offset `{first}` is out of range"),
        })?;
        if self.relative {
            self.last = ts;
        }
        let fields: Vec<&str> = words.collect();
        let at = self.lines.number();
        let parsed = match fields.first() {
            Some(w) if w.eq_ignore_ascii_case("canfd") => self.canfd(&fields[1..]),
            Some(w) if w.eq_ignore_ascii_case("canxl") => {
                return Err(Error::Unsupported(format!("line {at}: CAN XL frames")));
            }
            Some(w) if w.bytes().all(|b| b.is_ascii_digit()) => self.classic(&fields),
            _ => Ok(None),
        };
        let parsed = parsed.map_err(|message| Error::Parse { line: at, message })?;
        let Some((channel, direction, msg)) = parsed else {
            return Ok(None);
        };
        let channel = channel
            .checked_sub(1)
            .and_then(|c| u16::try_from(c).ok())
            .ok_or_else(|| Error::Parse {
                line: at,
                message: format!("bad channel number {channel}"),
            })?;
        Ok(Some(Record {
            message: msg.with_timestamp(Some(ts)),
            channel,
            direction,
        }))
    }

    fn number(&self, s: &str) -> Result<u32, String> {
        let radix = if self.hex { 16 } else { 10 };
        u32::from_str_radix(s, radix).map_err(|_| format!("bad number `{s}`"))
    }

    fn id(&self, s: &str) -> Result<(u32, MessageFlags), String> {
        let (digits, ext) = match s.strip_suffix(['x', 'X']) {
            Some(d) => (d, true),
            None => (s, false),
        };
        let id = self.number(digits).map_err(|_| format!("bad ID `{s}`"))?;
        if ext {
            if id > canbus_core::CAN_EXT_ID_MAX {
                return Err(format!("extended ID `{s}` is out of range"));
            }
            Ok((id, MessageFlags::EXT))
        } else if id > canbus_core::CAN_STD_ID_MAX {
            // Some tools mark extended IDs only by their size.
            if id > canbus_core::CAN_EXT_ID_MAX {
                return Err(format!("ID `{s}` is out of range"));
            }
            Ok((id, MessageFlags::EXT))
        } else {
            Ok((id, MessageFlags::STD))
        }
    }

    fn data(&self, fields: &[&str], len: usize) -> Result<Vec<u8>, String> {
        if fields.len() < len {
            return Err(format!("expected {len} data bytes, found {}", fields.len()));
        }
        fields[..len]
            .iter()
            .map(|b| {
                self.number(b)
                    .ok()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or_else(|| format!("bad data byte `{b}`"))
            })
            .collect()
    }

    /// `<ch> <id> <dir> d <dlc> <data…>`, `<ch> <id> <dir> r [<dlc>]` or
    /// `<ch> ErrorFrame …`.
    fn classic(&self, f: &[&str]) -> Result<Option<(u32, Direction, CanMessage)>, String> {
        let ch: u32 = f[0]
            .parse()
            .map_err(|_| format!("bad channel `{}`", f[0]))?;
        match f.get(1) {
            Some(w) if w.eq_ignore_ascii_case("errorframe") => {
                return Ok(Some((ch, Direction::Rx, error_frame())));
            }
            None => return Ok(None),
            _ => {}
        }
        let (Some(dir), Some(kind)) = (f.get(2), f.get(3)) else {
            return Ok(None);
        };
        let Some(direction) = direction(dir) else {
            return Ok(None); // `TxRq` or not a frame at all (statistics, status)
        };
        let (id, idf) = match self.id(f[1]) {
            Ok(id) => id,
            Err(_) if !matches!(*kind, "d" | "D" | "r" | "R") => return Ok(None),
            Err(e) => return Err(e),
        };
        let msg = match *kind {
            "r" | "R" => {
                let len = match f.get(4) {
                    Some(d) if d.bytes().all(|b| b.is_ascii_hexdigit()) => self.number(d)?,
                    _ => 0,
                };
                CanMessage::from_raw(
                    id,
                    &[],
                    len.min(CAN_MAX_LEN as u32) as u8,
                    idf | MessageFlags::RTR,
                    None,
                )
                .map_err(|e| e.to_string())?
            }
            "d" | "D" => {
                let dlc = f.get(4).ok_or("missing DLC")?;
                let len = (self.number(dlc)? as usize).min(CAN_MAX_LEN);
                let data = self.data(&f[5..], len)?;
                CanMessage::from_raw(id, &data, len as u8, idf, None).map_err(|e| e.to_string())?
            }
            _ => return Ok(None),
        };
        Ok(Some((ch, direction, msg)))
    }

    /// The fields after `CANFD`:
    /// `<ch> <dir> <id> [<name>] <brs> <esi> <dlc> <len> <data…> <duration>
    /// <bits> <flags> …`, or CANoe 7's `<ch> <id> <dir> …`, or
    /// `<ch> <dir> ErrorFrame …`.
    fn canfd(&self, f: &[&str]) -> Result<Option<(u32, Direction, CanMessage)>, String> {
        let Some(ch) = f.first() else {
            return Ok(None);
        };
        let ch: u32 = ch.parse().map_err(|_| format!("bad channel `{ch}`"))?;
        let (dir, id, rest) = match f {
            [_, a, b, rest @ ..] if direction(a).is_some() || a.eq_ignore_ascii_case("txrq") => {
                if b.eq_ignore_ascii_case("errorframe") {
                    return Ok(Some((ch, direction(a).unwrap_or_default(), error_frame())));
                }
                (*a, *b, rest)
            }
            [_, a, b, rest @ ..] if direction(b).is_some() || b.eq_ignore_ascii_case("txrq") => {
                (*b, *a, rest)
            }
            _ => return Ok(None),
        };
        let Some(direction) = direction(dir) else {
            return Ok(None); // TxRq
        };
        let (id, idf) = self.id(id)?;
        // An optional symbolic name sits between the ID and BRS.
        let rest = match rest {
            [name, brs, ..] if !is_bit(name) && is_bit(brs) => &rest[1..],
            _ => rest,
        };
        let [brs, esi, dlc, len, data @ ..] = rest else {
            return Err("CAN FD line is too short".into());
        };
        if !is_bit(brs) || !is_bit(esi) {
            return Err(format!("bad BRS/ESI `{brs} {esi}`"));
        }
        let dlc = u8::from_str_radix(dlc, 16)
            .ok()
            .filter(|d| *d <= 15)
            .ok_or_else(|| format!("bad DLC `{dlc}`"))?;
        let len: usize = len
            .parse()
            .map_err(|_| format!("bad data length `{len}`"))?;
        if len > CANFD_MAX_LEN || dlc_to_len(len_to_dlc(len), true) != len {
            return Err(format!("bad data length {len}"));
        }
        let bytes = self.data(data, len)?;
        // Message duration and bit count come before the flags.
        let flags = data
            .get(len + 2)
            .and_then(|f| u32::from_str_radix(f, 16).ok());
        let fd = flags.is_none_or(|f| f & ASC_FLAG_FDF != 0) || len > CAN_MAX_LEN;
        let mut mf = idf;
        if fd {
            mf |= MessageFlags::FD;
            if *brs == "1" || flags.is_some_and(|f| f & ASC_FLAG_BRS != 0) {
                mf |= MessageFlags::BRS;
            }
            if *esi == "1" || flags.is_some_and(|f| f & ASC_FLAG_ESI != 0) {
                mf |= MessageFlags::ESI;
            }
            return Ok(Some((
                ch,
                direction,
                CanMessage::from_raw(id, &bytes, len as u8, mf, None).map_err(|e| e.to_string())?,
            )));
        }
        // Classic frames in the CAN FD layout.
        if flags.is_some_and(|f| f & ASC_FLAG_RTR != 0) {
            let len = dlc_to_len(dlc, false).min(CAN_MAX_LEN);
            let msg = CanMessage::from_raw(id, &[], len as u8, mf | MessageFlags::RTR, None)
                .map_err(|e| e.to_string())?;
            return Ok(Some((ch, direction, msg)));
        }
        Ok(Some((
            ch,
            direction,
            CanMessage::from_raw(id, &bytes, len as u8, mf, None).map_err(|e| e.to_string())?,
        )))
    }
}

fn is_bit(s: &str) -> bool {
    s == "0" || s == "1"
}

fn direction(s: &str) -> Option<Direction> {
    if s.eq_ignore_ascii_case("rx") {
        Some(Direction::Rx)
    } else if s.eq_ignore_ascii_case("tx") {
        Some(Direction::Tx)
    } else {
        None
    }
}

fn error_frame() -> CanMessage {
    CanMessage::new_error(MessageFlags::empty())
}

/// An event's time offset: `12.345678`, 1 to 9 fractional digits.
fn parse_offset(s: &str) -> Option<Duration> {
    let (secs, frac) = s.split_once('.')?;
    if secs.is_empty()
        || frac.is_empty()
        || frac.len() > 9
        || !secs.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let secs: u64 = secs.parse().ok()?;
    let nanos = frac.parse::<u32>().ok()? * 10u32.pow(9 - frac.len() as u32);
    Some(Duration::new(secs, nanos))
}

impl<R: BufRead> Iterator for AscReader<R> {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let mut line = std::mem::take(&mut self.buf);
            match self.lines.read(&mut line) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(e) => return Some(Err(e.into())),
            }
            let res = self.line(&line);
            self.buf = line;
            match res {
                Ok(None) => {}
                Ok(Some(r)) => return Some(Ok(r)),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

impl<R: BufRead + Send> LogReader for AscReader<R> {
    fn channel_names(&self) -> &[String] {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canbus_core::{Brs, ExtendedId, StandardId};

    const START: Duration = Duration::new(1_766_181_933, 123_000_000);

    fn rec(channel: u16, direction: Direction, msg: CanMessage, after_us: u64) -> Record {
        Record {
            message: msg.with_timestamp(Some(START + Duration::from_micros(after_us))),
            channel,
            direction,
        }
    }

    fn std(id: u16, data: &[u8]) -> CanMessage {
        CanMessage::new(StandardId::new(id).unwrap(), data).unwrap()
    }

    fn records() -> Vec<Record> {
        vec![
            rec(
                0,
                Direction::Rx,
                std(0x123, &[0xDE, 0xAD, 0xBE, 0xEF]),
                1234,
            ),
            rec(
                1,
                Direction::Tx,
                CanMessage::new(ExtendedId::new(0x1ABC_DEF0).unwrap(), &[1, 2, 3]).unwrap(),
                2345,
            ),
            rec(
                0,
                Direction::Rx,
                CanMessage::new_remote(StandardId::new(0x7FF).unwrap(), 4).unwrap(),
                3456,
            ),
            rec(
                0,
                Direction::Rx,
                CanMessage::new_fd(
                    StandardId::new(0x456).unwrap(),
                    &(0..12).collect::<Vec<u8>>(),
                    Brs::On,
                )
                .unwrap(),
                4567,
            ),
            rec(0, Direction::Rx, error_frame(), 5678),
            rec(2, Direction::Tx, std(0x10, &[]), 1_000_000_007),
        ]
    }

    fn write(records: &[Record]) -> String {
        let mut buf = Vec::new();
        let mut w = AscWriter::new(&mut buf).time_zone(TimeZone::Utc);
        for r in records {
            w.write(r).unwrap();
        }
        w.finish().unwrap();
        String::from_utf8(buf).unwrap()
    }

    fn read(text: &str) -> Vec<Record> {
        AscReader::new(text.as_bytes())
            .time_zone(TimeZone::Utc)
            .collect::<Result<_>>()
            .unwrap()
    }

    #[test]
    fn writes_like_canalyzer() {
        let mut w = AscWriter::new(Vec::new()).time_zone(TimeZone::Utc);
        for r in records() {
            w.write(&r).unwrap();
        }
        let text = String::from_utf8(w.into_inner().unwrap()).unwrap();
        // The header is dated at the first record's millisecond.
        let want = "\
date Fri Dec 19 22:05:33.124 2025
base hex  timestamps absolute
internal events logged
// version 13.0.0
Begin Triggerblock Fri Dec 19 22:05:33.124 2025
   0.000000 Start of measurement
   0.000234 1  123             Rx   d 4 DE AD BE EF
   0.001345 2  1ABCDEF0x       Tx   d 3 01 02 03
   0.002456 1  7FF             Rx   r 4
   0.003567 CANFD   1 Rx           456                                  1 0 9 12 00 01 02 03 04 05 06 07 08 09 0A 0B        0    0     3000 0 0 0 0 0
   0.004678 1  ErrorFrame
 999.999007 3  10              Tx   d 0
";
        assert_eq!(text, want);
    }

    #[test]
    fn round_trips() {
        let records = records();
        let text = write(&records);
        assert!(text.ends_with("End TriggerBlock\n"), "{text}");
        assert_eq!(read(&text), records);
    }

    #[test]
    fn offsets_count_from_the_header_millisecond() {
        let r = Record {
            message: std(1, &[]).with_timestamp(Some(Duration::new(100, 123_456_789))),
            channel: 0,
            direction: Direction::Rx,
        };
        let text = write(std::slice::from_ref(&r));
        assert!(text.contains("Thu Jan 01 00:01:40.123 1970"), "{text}");
        assert!(text.contains("   0.000456 1  1 "), "{text}");
        assert_eq!(
            read(&text)[0].timestamp(),
            Some(Duration::new(100, 123_456_000))
        );
    }

    #[test]
    fn reads_other_tools_variants() {
        // python-can, kvlclib-like padding, CANoe 7 FD order, a symbolic
        // name, decimal base, extras after the data, and event lines that
        // aren't frames.
        let text = "\
date Fri Dec 19 10:05:33.123 pm 2025
base hex  timestamps absolute
no internal events logged
// version 9.0.0
Begin Triggerblock Fri Dec 19 10:05:33.123 pm 2025
   0.000000 Start of measurement
   0.015991 CAN 1 Status:chip status error active
   0.100000 1  123             Rx   d 2 01 02  Length = 0 BitCount = 0 ID = 291
   0.200000 1  1ABx            Tx   r
   0.250000 1  1AC             TxRq d 1 00
   0.300000 CANFD   2 Rx        1F3  msgName                          1 1 d 32 00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f   130000  130     7000 0 0 0 0 0
   0.400000 CANFD   1 1A3 Tx 0 0 8 8 01 02 03 04 05 06 07 08 0 0 1000
   0.500000 CANFD   1 Rx 22 0 0 4 0 0 0 10
   0.600000 CANFD   1 Rx 33 0 0 3 3 0A 0B 0C 0 0 0
   0.700000 1  ErrorFrame ECC: 10100010
   0.800000 Statistic: D 0 R 0 XD 0 XR 0 E 0 O 0 B 0.00%
   0.900000 1  J1939TP FEECp 3 0 0 FE 8 Rx d 2 00 01
   0.950000 CANFD   1 Rx ErrorFrame 0 0 0 0
End TriggerBlock
";
        let got = read(text);
        let start = Duration::new(1_766_181_933, 123_000_000);
        let at = |ms: u64| Some(start + Duration::from_millis(ms));
        let summary: Vec<_> = got
            .iter()
            .map(|r| {
                (
                    r.timestamp(),
                    r.channel,
                    r.direction,
                    r.message.id(),
                    r.message.flags(),
                    r.message.data().to_vec(),
                )
            })
            .collect();
        let fd_data: Vec<u8> = (0..32).collect();
        use MessageFlags as F;
        assert_eq!(
            summary,
            vec![
                (at(100), 0, Direction::Rx, 0x123, F::STD, vec![1, 2]),
                (at(200), 0, Direction::Tx, 0x1AB, F::EXT | F::RTR, vec![]),
                (
                    at(300),
                    1,
                    Direction::Rx,
                    0x1F3,
                    F::STD | F::FD | F::BRS | F::ESI,
                    fd_data
                ),
                (
                    at(400),
                    0,
                    Direction::Tx,
                    0x1A3,
                    F::STD | F::FD,
                    vec![1, 2, 3, 4, 5, 6, 7, 8]
                ),
                (at(500), 0, Direction::Rx, 0x22, F::STD | F::RTR, vec![]),
                (at(600), 0, Direction::Rx, 0x33, F::STD, vec![0xA, 0xB, 0xC]),
                (at(700), 0, Direction::Rx, 0, F::ERROR_FRAME, vec![]),
                (at(950), 0, Direction::Rx, 0, F::ERROR_FRAME, vec![]),
            ]
        );
        assert_eq!(got[1].message.len(), 0);
        assert_eq!(got[4].message.len(), 4);
    }

    #[test]
    fn decimal_relative_and_undated_files() {
        let text = "\
base dec  timestamps relative
   1.000000 1  291             Rx   d 2 10 255
   0.500000 1  2000x           Rx   d 1 1
";
        let got = read(text);
        assert_eq!(got[0].timestamp(), Some(Duration::from_secs(1)));
        assert_eq!(got[1].timestamp(), Some(Duration::from_millis(1500)));
        assert_eq!(
            (got[0].message.id(), got[0].message.data()),
            (291, &[10u8, 255][..])
        );
        assert!(got[1].message.is_extended());
    }

    #[test]
    fn relative_offsets_count_from_every_event() {
        // A statistics line, a transmit request and a bad line between the
        // frames still take time.
        let text = "\
base hex  timestamps relative
   1.000000 1  123             Rx   d 1 01
   1.000000 1  Statistic: D 0 R 0 XD 0 XR 0 E 0 O 0 B 0.00%
   1.000000 1  124             TxRq d 1 02
   1.000000 1  125             Rx   d 1 GG
   1.000000 1  126             Rx   d 1 03
";
        let got: Vec<Option<Duration>> = AscReader::new(text.as_bytes())
            .time_zone(TimeZone::Utc)
            .filter_map(Result::ok)
            .map(|r| r.timestamp())
            .collect();
        assert_eq!(
            got,
            [Some(Duration::from_secs(1)), Some(Duration::from_secs(5))]
        );
    }

    #[test]
    fn bad_lines_are_reported_and_reading_continues() {
        let text = "\
   0.1 1  123 Rx d 4 01 02
   0.2 1  999999999x Rx d 0
   0.3 CANXL 1 Rx XLFF 0 0
   0.4 CANFD 1 Rx 12 0 0 9 13 00
   0.5 1  124 Rx d 1 05
";
        let got: Vec<_> = AscReader::new(text.as_bytes()).collect();
        assert_eq!(got.len(), 5);
        for (i, r) in got[..4].iter().enumerate() {
            match r {
                Err(Error::Parse { line, .. }) => assert_eq!(*line, i as u64 + 1),
                Err(Error::Unsupported(m)) => assert!(m.contains("XL"), "{m}"),
                other => panic!("line {}: {other:?}", i + 1),
            }
        }
        assert_eq!(got[4].as_ref().unwrap().message.data(), &[5]);
    }

    #[test]
    fn out_of_range_offsets_are_bad_lines() {
        let parse_error_at = |r: &Result<Record>, want: u64| match r {
            Err(Error::Parse { line, message }) => {
                assert_eq!(*line, want);
                assert!(message.contains("out of range"), "{message}");
            }
            other => panic!("line {want}: {other:?}"),
        };

        // Absolute: the header date plus the offset overflows.
        let text = "\
date Sat Dec 19 22:05:33.123 2026
base hex  timestamps absolute
18446744073709551615.000000 1  123             Rx   d 1 01
   1.000000 1  124             Rx   d 1 02
";
        let got: Vec<_> = AscReader::new(text.as_bytes())
            .time_zone(TimeZone::Utc)
            .collect();
        assert_eq!(got.len(), 2);
        parse_error_at(&got[0], 3);
        assert_eq!(got[1].as_ref().unwrap().message.id(), 0x124);

        // Relative: offsets add up past the limit. The bad line doesn't
        // move the clock, so the next one counts from the last good event.
        let text = "\
base hex  timestamps relative
9223372036854775807.000000 1  123             Rx   d 1 01
9223372036854775807.000000 1  124             Rx   d 1 02
9223372036854775807.000000 1  125             Rx   d 1 03
   1.000000 1  126             Rx   d 1 04
";
        let got: Vec<_> = AscReader::new(text.as_bytes())
            .time_zone(TimeZone::Utc)
            .collect();
        assert_eq!(got.len(), 4);
        let half = Duration::from_secs(i64::MAX as u64);
        assert_eq!(got[0].as_ref().unwrap().timestamp(), Some(half));
        assert_eq!(got[1].as_ref().unwrap().timestamp(), Some(half + half));
        parse_error_at(&got[2], 4);
        assert_eq!(
            got[3].as_ref().unwrap().timestamp(),
            Some(half + half + Duration::from_secs(1))
        );
    }

    #[test]
    fn empty_files_still_have_a_header() {
        let mut buf = Vec::new();
        let mut w = AscWriter::new(&mut buf);
        w.finish().unwrap();
        w.finish().unwrap();
        assert!(matches!(w.write(&records()[0]), Err(Error::Finished)));
        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.starts_with("date ") && text.ends_with("End TriggerBlock\n"),
            "{text}"
        );
        assert!(read(&text).is_empty());
    }
}
