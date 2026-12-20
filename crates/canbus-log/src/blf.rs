//! Vector BLF (binary logging format), the binary log format of CANalyzer
//! and CANoe, also written by Kvaser kvlclib and python-can.
//!
//! A file is a 144-byte `LOGG` header (start and stop times, object count)
//! followed by objects. Objects are `LOBJ` records, almost always packed
//! into zlib-compressed `LOG_CONTAINER`s of 128 KiB; an object may continue
//! from one container into the next. Each object's timestamp counts from
//! the header's start time.
//!
//! No public specification exists. This implementation follows the
//! layouts that python-can, Kvaser kvlclib and Toby Lorenz's `vector_blf`
//! library agree on, and is tested against files from python-can and
//! kvlclib.
//!
//! Objects read:
//! - `CAN_MESSAGE` (1) and `CAN_MESSAGE2` (86): classic frames;
//! - `CAN_FD_MESSAGE` (100) and `CAN_FD_MESSAGE_64` (101): CAN FD frames, and
//!   classic frames in the CAN FD layout;
//! - `CAN_ERROR` (2), `CAN_ERROR_EXT` (73) and `CAN_FD_ERROR_64` (104):
//!   error frames.
//!
//! Other objects (statistics, markers, LIN, Ethernet, …) are skipped.
//! Written: `CAN_MESSAGE2` for classic frames, `CAN_FD_MESSAGE_64` for CAN
//! FD frames and `CAN_ERROR_EXT` for error frames, like CANoe and kvlclib.
//!
//! Limits:
//! - The header's start time has millisecond resolution, in local time
//!   unless you set another [`TimeZone`]; offsets are nanoseconds from the
//!   start time as written, so timestamps read back exactly. python-can
//!   writes and reads the header in UTC: read its files with
//!   [`TimeZone::Utc`].
//! - Error frames keep only the error kind and whether the node was
//!   receiving or transmitting: stuff, form and CRC errors travel in the
//!   SJA1000 error code BLF uses; bit errors (which can't say 0 or 1),
//!   overruns and SocketCAN's error details are lost.
//! - A classic frame's raw DLC above 8 is read as 8.
//! - A frame whose ID doesn't fit its format (a standard ID above 0x7FF,
//!   an extended one above 29 bits) is an error, both ways: the reader
//!   never masks it into a different, valid ID.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::time::Duration;

use canbus_core::{CAN_MAX_LEN, CANFD_MAX_LEN, CanMessage, MessageFlags, dlc_to_len, len_to_dlc};
use chrono::{Datelike, NaiveDate, Timelike};

use crate::time::floor_millis;
use crate::{Direction, Error, LogReader, LogWriter, Record, Result, TimeZone, unix_now};

const FILE_HEADER_SIZE: usize = 144;
const OBJ_HEADER_BASE: usize = 16;
const OBJ_HEADER_V1: usize = 16;
const OBJ_HEADER_V2: usize = 24;
const CONTAINER_HEADER: usize = 16;
/// Uncompressed bytes per container, as Vector's tools write them.
const CONTAINER_SIZE: usize = 128 * 1024;
/// The largest container this reader inflates.
const MAX_CONTAINER: usize = 64 << 20;

const CAN_MESSAGE: u32 = 1;
const CAN_ERROR: u32 = 2;
const LOG_CONTAINER: u32 = 10;
const CAN_ERROR_EXT: u32 = 73;
const CAN_MESSAGE2: u32 = 86;
const CAN_FD_MESSAGE: u32 = 100;
const CAN_FD_MESSAGE_64: u32 = 101;
const CAN_FD_ERROR_64: u32 = 104;

const NO_COMPRESSION: u16 = 0;
const ZLIB_DEFLATE: u16 = 2;

/// Object timestamps in units of 10 µs; otherwise nanoseconds.
const TIME_TEN_MICS: u32 = 1;
const TIME_ONE_NANS: u32 = 2;

const CAN_MSG_EXT: u32 = 0x8000_0000;
// CAN_MESSAGE flags.
const MSG_TX: u8 = 0x01;
const MSG_RTR: u8 = 0x80;
// CAN_FD_MESSAGE FD flags.
const FD_EDL: u8 = 0x01;
const FD_BRS: u8 = 0x02;
const FD_ESI: u8 = 0x04;
// CAN_FD_MESSAGE_64 flags.
const FD64_RTR: u32 = 0x0010;
const FD64_TX_ACK: u32 = 0x0040;
const FD64_EDL: u32 = 0x1000;
const FD64_BRS: u32 = 0x2000;
const FD64_ESI: u32 = 0x4000;
// CAN_ERROR_EXT: flags bit 0 says the SJA1000 error code is valid.
const ERR_ECC_VALID: u32 = 0x01;
const ECC_BIT: u8 = 0x00;
const ECC_FORM: u8 = 0x40;
const ECC_STUFF: u8 = 0x80;
const ECC_OTHER: u8 = 0xC0;
/// The error happened while receiving (clear: while transmitting).
const ECC_DIR_RX: u8 = 0x20;
const ECC_SEG_CRC_SEQ: u8 = 0x08;
const ECC_SEG_CRC_DEL: u8 = 0x18;

/// Writes Vector BLF.
///
/// Records are collected into 128 KiB containers, compressed, and written
/// as each fills. [`flush`](LogWriter::flush) also writes the partial
/// container and brings the header up to date, so a file that is never
/// finished (the program was killed) can still be read up to the last
/// flush. [`finish`](LogWriter::finish) writes the last container and goes
/// back to fill in the header, so the output must be seekable (a file, or
/// a [`std::io::Cursor`]). The file starts where the output is positioned
/// at the first record.
#[derive(Debug)]
pub struct BlfWriter<W: Write + Seek> {
    out: Option<W>,
    zone: TimeZone,
    level: u8,
    /// Where the header goes, once written.
    base: Option<u64>,
    /// Objects not yet in a container.
    pending: Vec<u8>,
    start: Option<Duration>,
    stop: Duration,
    objects: u32,
    uncompressed: u64,
}

impl<W: Write + Seek> BlfWriter<W> {
    /// Write to `out`, with header times in local time and zlib's default
    /// compression.
    pub fn new(out: W) -> Self {
        Self {
            out: Some(out),
            zone: TimeZone::Local,
            level: 6,
            base: None,
            pending: Vec::new(),
            start: None,
            stop: Duration::ZERO,
            objects: 0,
            uncompressed: FILE_HEADER_SIZE as u64,
        }
    }

    /// The time zone for the header's start and stop times (default local
    /// time, as Vector's tools write them).
    pub fn time_zone(mut self, zone: TimeZone) -> Self {
        self.zone = zone;
        self
    }

    /// zlib compression level, 0 (store) to 10 (default 6).
    pub fn compression(mut self, level: u8) -> Self {
        self.level = level.min(10);
        self
    }

    fn out(&mut self) -> Result<&mut W> {
        self.out.as_mut().ok_or(Error::Finished)
    }

    /// Write the header the first time, valid but with no objects yet;
    /// `flush` and `finish` bring it up to date.
    fn begin(&mut self) -> Result<()> {
        if self.base.is_none() {
            let header = self.header(FILE_HEADER_SIZE as u64);
            let out = self.out()?;
            let base = out.stream_position()?;
            out.write_all(&header)?;
            self.base = Some(base);
        }
        Ok(())
    }

    /// Rewrite the header for what has been written so far, and return to
    /// the end of the output.
    fn update_header(&mut self) -> Result<()> {
        let base = self.base.expect("begun");
        let out = self.out()?;
        let end = out.stream_position()?;
        let header = self.header(end - base);
        let out = self.out()?;
        out.seek(SeekFrom::Start(base))?;
        out.write_all(&header)?;
        out.seek(SeekFrom::Start(end))?;
        Ok(())
    }

    fn push_object(&mut self, kind: u32, offset: Duration, body: &[u8]) {
        let size = OBJ_HEADER_BASE + OBJ_HEADER_V1 + body.len();
        let p = &mut self.pending;
        p.extend_from_slice(b"LOBJ");
        p.extend_from_slice(&((OBJ_HEADER_BASE + OBJ_HEADER_V1) as u16).to_le_bytes());
        p.extend_from_slice(&1u16.to_le_bytes()); // header version
        p.extend_from_slice(&(size as u32).to_le_bytes());
        p.extend_from_slice(&kind.to_le_bytes());
        p.extend_from_slice(&TIME_ONE_NANS.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes()); // client index
        p.extend_from_slice(&0u16.to_le_bytes()); // object version
        let nanos = u64::try_from(offset.as_nanos()).unwrap_or(u64::MAX);
        p.extend_from_slice(&nanos.to_le_bytes());
        p.extend_from_slice(body);
        p.resize(p.len() + size % 4, 0);
        self.objects += 1;
    }

    /// Write full containers; with `all`, also the last partial one.
    fn write_containers(&mut self, all: bool) -> Result<()> {
        while self.pending.len() >= CONTAINER_SIZE || (all && !self.pending.is_empty()) {
            let n = self.pending.len().min(CONTAINER_SIZE);
            let chunk: Vec<u8> = self.pending.drain(..n).collect();
            let (method, data) = if self.level == 0 {
                (NO_COMPRESSION, chunk.clone())
            } else {
                (
                    ZLIB_DEFLATE,
                    miniz_oxide::deflate::compress_to_vec_zlib(&chunk, self.level),
                )
            };
            let size = OBJ_HEADER_BASE + CONTAINER_HEADER + data.len();
            let mut obj = Vec::with_capacity(size + 3);
            obj.extend_from_slice(b"LOBJ");
            obj.extend_from_slice(&(OBJ_HEADER_BASE as u16).to_le_bytes());
            obj.extend_from_slice(&1u16.to_le_bytes());
            obj.extend_from_slice(&(size as u32).to_le_bytes());
            obj.extend_from_slice(&LOG_CONTAINER.to_le_bytes());
            obj.extend_from_slice(&method.to_le_bytes());
            obj.extend_from_slice(&[0; 6]);
            obj.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            obj.extend_from_slice(&[0; 4]);
            obj.extend_from_slice(&data);
            obj.resize(obj.len() + size % 4, 0);
            self.out()?.write_all(&obj)?;
            self.uncompressed += (OBJ_HEADER_BASE + CONTAINER_HEADER + chunk.len()) as u64;
        }
        Ok(())
    }

    fn header(&self, file_size: u64) -> [u8; FILE_HEADER_SIZE] {
        let mut h = [0u8; FILE_HEADER_SIZE];
        h[0..4].copy_from_slice(b"LOGG");
        h[4..8].copy_from_slice(&(FILE_HEADER_SIZE as u32).to_le_bytes());
        // Application 5 and BLF version 2.6.8.1, as python-can and kvlclib
        // write (kvlclib: version 0); Vector's tools accept them.
        h[8] = 5;
        h[12..16].copy_from_slice(&[2, 6, 8, 1]);
        h[16..24].copy_from_slice(&file_size.to_le_bytes());
        h[24..32].copy_from_slice(&self.uncompressed.to_le_bytes());
        h[32..36].copy_from_slice(&self.objects.to_le_bytes());
        // h[36..40]: objects read, always 0.
        let start = self.start.unwrap_or_default();
        h[40..56].copy_from_slice(&system_time(self.zone, start));
        h[56..72].copy_from_slice(&system_time(self.zone, self.stop.max(start)));
        h
    }
}

/// A Windows SYSTEMTIME: year, month, weekday (0 Sunday), day, hour,
/// minute, second, millisecond.
fn system_time(zone: TimeZone, unix: Duration) -> [u8; 16] {
    let t = zone.civil(unix);
    let fields = [
        t.year() as u16,
        t.month() as u16,
        t.weekday().num_days_from_sunday() as u16,
        t.day() as u16,
        t.hour() as u16,
        t.minute() as u16,
        t.second() as u16,
        (t.nanosecond() / 1_000_000).min(999) as u16,
    ];
    let mut out = [0u8; 16];
    for (i, f) in fields.iter().enumerate() {
        out[2 * i..2 * i + 2].copy_from_slice(&f.to_le_bytes());
    }
    out
}

fn read_system_time(zone: TimeZone, b: &[u8]) -> Option<Duration> {
    let f = |i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]) as u32;
    let date = NaiveDate::from_ymd_opt(f(0) as i32, f(1), f(3))?;
    let t = date.and_hms_milli_opt(f(4), f(5), f(6), f(7))?;
    zone.unix(t)
}

impl<W: Write + Seek> LogWriter for BlfWriter<W> {
    fn write(&mut self, record: &Record) -> Result<()> {
        if self.out.is_none() {
            return Err(Error::Finished);
        }
        let ts = record.timestamp().unwrap_or_else(unix_now);
        let start = *self.start.get_or_insert(floor_millis(ts));
        let (kind, body) = encode(record)?;
        self.begin()?;
        self.stop = self.stop.max(ts);
        self.push_object(kind, ts.saturating_sub(start), &body);
        self.write_containers(false)
    }

    fn flush(&mut self) -> Result<()> {
        self.out()?;
        if self.base.is_some() && !self.pending.is_empty() {
            // A short container: the file stays readable if it is never
            // finished.
            self.write_containers(true)?;
            self.update_header()?;
        }
        Ok(self.out()?.flush()?)
    }

    fn finish(&mut self) -> Result<()> {
        if self.out.is_none() {
            return Ok(());
        }
        if self.start.is_none() {
            let now = floor_millis(unix_now());
            self.start = Some(now);
            self.stop = now;
        }
        self.begin()?;
        self.write_containers(true)?;
        self.update_header()?;
        self.out()?.flush()?;
        self.out = None;
        Ok(())
    }
}

/// The object type and body for a record.
fn encode(record: &Record) -> Result<(u32, Vec<u8>)> {
    let msg = &record.message;
    let channel = record
        .channel
        .checked_add(1)
        .ok_or_else(|| Error::Unsupported("BLF numbers channels from 1 to 65535".into()))?;
    let mut id = msg.id();
    // Error frames don't store an ID (theirs holds error class bits).
    if !msg.is_error_frame() {
        if msg.is_extended() {
            if id > canbus_core::CAN_EXT_ID_MAX {
                return Err(Error::Unsupported(format!(
                    "extended ID {id:#X} is larger than 29 bits"
                )));
            }
            id |= CAN_MSG_EXT;
        } else if id > canbus_core::CAN_STD_ID_MAX {
            return Err(Error::Unsupported(format!(
                "standard ID {id:#X} is larger than 0x7FF"
            )));
        }
    }
    let tx = record.direction == Direction::Tx;
    let mut b = Vec::with_capacity(104);
    if msg.is_error_frame() {
        let (flags, ecc) = error_code(msg.flags(), record.direction);
        b.extend_from_slice(&channel.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes()); // length
        b.extend_from_slice(&flags.to_le_bytes());
        b.push(ecc);
        b.push(0); // position
        b.push(0); // dlc
        b.push(0);
        b.extend_from_slice(&0u32.to_le_bytes()); // frame length (ns)
        b.extend_from_slice(&0u32.to_le_bytes()); // id
        b.extend_from_slice(&0u16.to_le_bytes()); // flags ext
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&[0; 8]);
        return Ok((CAN_ERROR_EXT, b));
    }
    if msg.is_fd() {
        let channel = u8::try_from(channel)
            .map_err(|_| Error::Unsupported("BLF numbers CAN FD channels from 1 to 255".into()))?;
        let data = msg.data();
        if data.len() > CANFD_MAX_LEN {
            return Err(Error::Unsupported(
                "CAN FD frame with more than 64 data bytes".into(),
            ));
        }
        let mut flags = FD64_EDL;
        if msg.flags().contains(MessageFlags::BRS) {
            flags |= FD64_BRS;
        }
        if msg.flags().contains(MessageFlags::ESI) {
            flags |= FD64_ESI;
        }
        if tx {
            flags |= FD64_TX_ACK;
        }
        b.push(channel);
        b.push(len_to_dlc(data.len()));
        b.push(data.len() as u8);
        b.push(0); // tx count
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // frame length
        b.extend_from_slice(&flags.to_le_bytes());
        b.extend_from_slice(&[0; 16]); // bit timings, BRS and CRC offsets
        b.extend_from_slice(&0u16.to_le_bytes()); // bit count
        b.push(u8::from(tx));
        b.push(0); // ext data offset
        b.extend_from_slice(&0u32.to_le_bytes()); // crc
        b.extend_from_slice(data);
        return Ok((CAN_FD_MESSAGE_64, b));
    }
    let (dlc, data): (u8, &[u8]) = if msg.is_remote() {
        (msg.len().min(CAN_MAX_LEN) as u8, &[])
    } else if msg.data().len() > CAN_MAX_LEN {
        return Err(Error::Unsupported(
            "classic frame with more than 8 data bytes".into(),
        ));
    } else {
        (msg.data().len() as u8, msg.data())
    };
    let mut flags = 0;
    if tx {
        flags |= MSG_TX;
    }
    if msg.is_remote() {
        flags |= MSG_RTR;
    }
    b.extend_from_slice(&channel.to_le_bytes());
    b.push(flags);
    b.push(dlc);
    b.extend_from_slice(&id.to_le_bytes());
    let mut bytes = [0u8; CAN_MAX_LEN];
    bytes[..data.len()].copy_from_slice(data);
    b.extend_from_slice(&bytes);
    b.extend_from_slice(&[0; 8]); // frame length, bit count, reserved
    Ok((CAN_MESSAGE2, b))
}

/// `CAN_ERROR_EXT` flags and SJA1000 error code for an error frame's kind.
/// The code's direction bit says whether the node was receiving
/// ([`Direction::Rx`]) or transmitting.
fn error_code(flags: MessageFlags, direction: Direction) -> (u32, u8) {
    let crc = flags.contains(MessageFlags::ERR_CRC);
    let ecc = if flags.contains(MessageFlags::ERR_STUFF) {
        ECC_STUFF
    } else if flags.contains(MessageFlags::ERR_FORM) {
        ECC_FORM
    } else if flags.intersects(MessageFlags::ERR_BIT0 | MessageFlags::ERR_BIT1) {
        ECC_BIT
    } else if crc {
        ECC_OTHER
    } else {
        return (0, 0);
    };
    let dir = if direction == Direction::Rx {
        ECC_DIR_RX
    } else {
        0
    };
    (
        ERR_ECC_VALID,
        ecc | dir | if crc { ECC_SEG_CRC_SEQ } else { 0 },
    )
}

/// The direction an SJA1000 error code gives: Tx for an error while
/// transmitting.
fn error_direction(ecc: u8) -> Direction {
    if ecc & ECC_DIR_RX != 0 {
        Direction::Rx
    } else {
        Direction::Tx
    }
}

/// The error kinds an SJA1000 error code describes.
fn error_flags(ecc: u8) -> MessageFlags {
    let mut flags = match ecc & 0xC0 {
        ECC_FORM => MessageFlags::ERR_FORM,
        ECC_STUFF => MessageFlags::ERR_STUFF,
        _ => MessageFlags::empty(),
    };
    if matches!(ecc & 0x1F, ECC_SEG_CRC_SEQ | ECC_SEG_CRC_DEL) {
        flags |= MessageFlags::ERR_CRC;
    }
    flags
}

/// Reads Vector BLF. Each CAN object yields one record or an error; after
/// an error inside a container the reader moves on to the next container,
/// and after a damaged file structure it stops.
#[derive(Debug)]
pub struct BlfReader<R: Read> {
    input: R,
    zone: TimeZone,
    header: bool,
    start: Duration,
    /// Inflated container data not yet parsed.
    buf: Vec<u8>,
    pos: usize,
    objects: u64,
    done: bool,
}

impl<R: Read> BlfReader<R> {
    /// Read from `input`, taking the header's start time as local time.
    pub fn new(input: R) -> Self {
        Self {
            input,
            zone: TimeZone::Local,
            header: false,
            start: Duration::ZERO,
            buf: Vec::new(),
            pos: 0,
            objects: 0,
            done: false,
        }
    }

    /// The time zone of the header's start time (default local time).
    pub fn time_zone(mut self, zone: TimeZone) -> Self {
        self.zone = zone;
        self
    }

    fn error(&self, message: impl Into<String>) -> Error {
        Error::Parse {
            line: self.objects,
            message: message.into(),
        }
    }

    fn read_header(&mut self) -> Result<()> {
        let mut h = [0u8; FILE_HEADER_SIZE];
        let n = read_full(&mut self.input, &mut h[..8])?;
        if n < 8 || &h[..4] != b"LOGG" {
            return Err(self.error("not a BLF file (no LOGG header)"));
        }
        let size = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
        if size < 72 {
            return Err(self.error(format!("BLF header of {size} bytes is too short")));
        }
        let have = size.min(FILE_HEADER_SIZE);
        if read_full(&mut self.input, &mut h[8..have])? < have - 8 {
            return Err(self.error("file ends inside the BLF header"));
        }
        if size > FILE_HEADER_SIZE {
            let skip = (size - FILE_HEADER_SIZE) as u64;
            if io::copy(&mut (&mut self.input).take(skip), &mut io::sink())? < skip {
                return Err(self.error("file ends inside the BLF header"));
            }
        }
        // An unset start time (zeros) leaves offsets from the epoch.
        self.start = read_system_time(self.zone, &h[40..56]).unwrap_or_default();
        Ok(())
    }

    /// Read the next top-level object and add its contents to `buf`.
    /// `Ok(false)` at the end of the file.
    fn fill(&mut self) -> Result<bool> {
        // Find the signature, skipping padding.
        let mut sig = [0u8; 4];
        let mut got = read_full(&mut self.input, &mut sig)?;
        let mut skipped = 0;
        while got == 4 && &sig != b"LOBJ" && skipped < 8 {
            sig.copy_within(1.., 0);
            got = 3 + read_full(&mut self.input, &mut sig[3..])?;
            skipped += 1;
        }
        if got == 0 || (got < 4 && sig[..got].iter().all(|b| *b == 0)) {
            return Ok(false);
        }
        if &sig != b"LOBJ" {
            return Err(self.error("damaged file: expected an object (LOBJ)"));
        }
        let mut rest = [0u8; OBJ_HEADER_BASE - 4];
        if read_full(&mut self.input, &mut rest)? < rest.len() {
            return Err(self.error("file ends inside an object header"));
        }
        let size = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
        let kind = u32::from_le_bytes([rest[8], rest[9], rest[10], rest[11]]);
        if !(OBJ_HEADER_BASE..=MAX_CONTAINER).contains(&size) {
            return Err(self.error(format!("damaged file: object of {size} bytes")));
        }
        let mut body = vec![0u8; size - OBJ_HEADER_BASE];
        if read_full(&mut self.input, &mut body)? < body.len() {
            return Err(self.error("file ends inside an object"));
        }
        // Drop what has been parsed before adding more.
        self.buf.drain(..self.pos);
        self.pos = 0;
        if kind != LOG_CONTAINER {
            // An object outside a container.
            let mut header = [0u8; OBJ_HEADER_BASE];
            header[..4].copy_from_slice(b"LOBJ");
            header[4..].copy_from_slice(&rest);
            self.buf.extend_from_slice(&header);
            self.buf.extend_from_slice(&body);
            return Ok(true);
        }
        if body.len() < CONTAINER_HEADER {
            return Err(self.error("container too short"));
        }
        let method = u16::from_le_bytes([body[0], body[1]]);
        let inflated = u32::from_le_bytes([body[8], body[9], body[10], body[11]]) as usize;
        let data = &body[CONTAINER_HEADER..];
        match method {
            NO_COMPRESSION => self.buf.extend_from_slice(data),
            ZLIB_DEFLATE => {
                let limit = inflated.clamp(1, MAX_CONTAINER);
                match miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, limit) {
                    Ok(v) => self.buf.extend_from_slice(&v),
                    Err(_) => {
                        // Objects split across this container are lost.
                        self.buf.clear();
                        return Err(self.error("container doesn't inflate"));
                    }
                }
            }
            m => {
                self.buf.clear();
                return Err(self.error(format!("container compressed with unknown method {m}")));
            }
        }
        Ok(true)
    }

    /// The next whole object in `buf`, or `None` if it continues past the
    /// end. `Err` for damaged container data (the rest is dropped).
    fn object(&mut self) -> Result<Option<(usize, usize)>> {
        let data = &self.buf[self.pos..];
        if data.len() < OBJ_HEADER_BASE {
            return Ok(None);
        }
        let Some(skip) = data[..8].windows(4).position(|w| w == b"LOBJ") else {
            self.buf.clear();
            self.pos = 0;
            return Err(self.error("damaged container: expected an object (LOBJ)"));
        };
        let at = self.pos + skip;
        let data = &self.buf[at..];
        if data.len() < OBJ_HEADER_BASE {
            return Ok(None);
        }
        let size = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
        if !(OBJ_HEADER_BASE..=MAX_CONTAINER).contains(&size) {
            self.buf.clear();
            self.pos = 0;
            return Err(self.error(format!("damaged container: object of {size} bytes")));
        }
        if data.len() < size {
            self.pos = at;
            return Ok(None);
        }
        self.pos = at + size;
        Ok(Some((at, size)))
    }

    /// Decode one object: `Ok(None)` for objects that aren't CAN frames.
    fn decode(&self, obj: &[u8]) -> Result<Option<Record>> {
        let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let header_size = usize::from(u16_at(obj, 4));
        let version = u16_at(obj, 6);
        let kind = u32_at(obj, 12);
        let needed = match version {
            1 => OBJ_HEADER_BASE + OBJ_HEADER_V1,
            2 => OBJ_HEADER_BASE + OBJ_HEADER_V2,
            _ => return Ok(None),
        };
        if header_size < needed || header_size > obj.len() {
            return Err(self.error(format!("object header of {header_size} bytes")));
        }
        let flags = u32_at(obj, 16);
        // Both header versions keep the timestamp at byte 24.
        let raw = u64::from_le_bytes(obj[24..32].try_into().expect("8 bytes"));
        let offset = if flags == TIME_TEN_MICS {
            Duration::from_micros(raw.saturating_mul(10))
        } else {
            Duration::from_nanos(raw)
        };
        let ts = self.start.saturating_add(offset);
        let body = &obj[header_size..];
        let short = |need: usize| {
            if body.len() < need {
                Err(self.error(format!(
                    "object type {kind} of {} bytes is too short",
                    obj.len()
                )))
            } else {
                Ok(())
            }
        };
        // An ID out of range for its format is a damaged object. Masking
        // it would turn it into a different, valid ID, which a replay
        // would then transmit.
        let id_flags = |raw: u32| {
            if raw & CAN_MSG_EXT != 0 {
                let id = raw & !CAN_MSG_EXT;
                if id > canbus_core::CAN_EXT_ID_MAX {
                    return Err(self.error(format!("extended ID {id:#X} is larger than 29 bits")));
                }
                Ok((id, MessageFlags::EXT))
            } else if raw > canbus_core::CAN_STD_ID_MAX {
                Err(self.error(format!("standard ID {raw:#X} is larger than 0x7FF")))
            } else {
                Ok((raw, MessageFlags::STD))
            }
        };
        let (channel, direction, msg) = match kind {
            CAN_MESSAGE | CAN_MESSAGE2 => {
                short(16)?;
                let (id, mut mf) = id_flags(u32_at(body, 4))?;
                let fl = body[2];
                let len = usize::from(body[3]).min(CAN_MAX_LEN);
                let msg = if fl & MSG_RTR != 0 {
                    mf |= MessageFlags::RTR;
                    CanMessage::from_raw(id, &[], len as u8, mf, Some(ts))
                } else {
                    CanMessage::from_raw(id, &body[8..8 + len], len as u8, mf, Some(ts))
                };
                (u16_at(body, 0), tx(fl & MSG_TX != 0), msg)
            }
            CAN_FD_MESSAGE => {
                short(20)?;
                let (id, mut mf) = id_flags(u32_at(body, 4))?;
                let fl = body[2];
                let dlc = body[3] & 0x0F;
                let fd_flags = body[13];
                let valid = usize::from(body[14]);
                let data = body.get(20..).unwrap_or_default();
                let fd = fd_flags & FD_EDL != 0;
                let msg = if fd {
                    mf |= MessageFlags::FD;
                    if fd_flags & FD_BRS != 0 {
                        mf |= MessageFlags::BRS;
                    }
                    if fd_flags & FD_ESI != 0 {
                        mf |= MessageFlags::ESI;
                    }
                    let len = fd_len(valid, dlc);
                    CanMessage::from_raw(id, &padded(data, len), len as u8, mf, Some(ts))
                } else if fl & MSG_RTR != 0 {
                    let len = dlc_to_len(dlc, false).min(CAN_MAX_LEN);
                    CanMessage::from_raw(id, &[], len as u8, mf | MessageFlags::RTR, Some(ts))
                } else {
                    let len = valid.min(CAN_MAX_LEN);
                    CanMessage::from_raw(id, &padded(data, len), len as u8, mf, Some(ts))
                };
                (u16_at(body, 0), tx(fl & MSG_TX != 0), msg)
            }
            CAN_FD_MESSAGE_64 => {
                short(40)?;
                let (id, mut mf) = id_flags(u32_at(body, 4))?;
                let dlc = body[1] & 0x0F;
                let valid = usize::from(body[2]);
                let fl = u32_at(body, 12);
                let ext = usize::from(body[35]);
                // The data runs to the extended data, if any.
                let end = if ext > 0 {
                    ext.saturating_sub(header_size).min(body.len())
                } else {
                    body.len()
                };
                let data = body.get(40..end).unwrap_or_default();
                let msg = if fl & FD64_EDL != 0 {
                    mf |= MessageFlags::FD;
                    if fl & FD64_BRS != 0 {
                        mf |= MessageFlags::BRS;
                    }
                    if fl & FD64_ESI != 0 {
                        mf |= MessageFlags::ESI;
                    }
                    let len = fd_len(valid, dlc);
                    CanMessage::from_raw(id, &padded(data, len), len as u8, mf, Some(ts))
                } else if fl & FD64_RTR != 0 {
                    let len = dlc_to_len(dlc, false).min(CAN_MAX_LEN);
                    CanMessage::from_raw(id, &[], len as u8, mf | MessageFlags::RTR, Some(ts))
                } else {
                    let len = valid.min(CAN_MAX_LEN);
                    CanMessage::from_raw(id, &padded(data, len), len as u8, mf, Some(ts))
                };
                // Direction 1 is Tx; kvlclib leaves it 0 and sets Tx-ack.
                let sent = body[34] == 1 || fl & FD64_TX_ACK != 0;
                (u16::from(body[0]), tx(sent), msg)
            }
            CAN_ERROR => {
                // Only the channel and the error's length: no detail.
                short(2)?;
                (
                    u16_at(body, 0),
                    Direction::Rx,
                    CanMessage::from_raw(0, &[], 0, MessageFlags::ERROR_FRAME, Some(ts)),
                )
            }
            CAN_ERROR_EXT => {
                short(10)?;
                let ecc_valid = u32_at(body, 4) & ERR_ECC_VALID != 0;
                error_record(u16_at(body, 0), ecc_valid.then_some(body[8]), ts)
            }
            CAN_FD_ERROR_64 => {
                short(6)?;
                let ecc_valid = u32::from(u16_at(body, 4)) & ERR_ECC_VALID != 0;
                error_record(u16::from(body[0]), ecc_valid.then_some(body[3]), ts)
            }
            _ => return Ok(None),
        };
        Ok(Some(Record {
            message: msg,
            channel: channel.saturating_sub(1),
            direction,
        }))
    }
}

/// An error frame's channel, direction and message, from its SJA1000 error
/// code when that is valid.
fn error_record(channel: u16, ecc: Option<u8>, ts: Duration) -> (u16, Direction, CanMessage) {
    let mut mf = MessageFlags::ERROR_FRAME;
    let mut direction = Direction::Rx;
    if let Some(ecc) = ecc {
        mf |= error_flags(ecc);
        direction = error_direction(ecc);
    }
    (
        channel,
        direction,
        CanMessage::from_raw(0, &[], 0, mf, Some(ts)),
    )
}

fn tx(tx: bool) -> Direction {
    if tx { Direction::Tx } else { Direction::Rx }
}

/// A CAN FD frame's length: its valid byte count when that is a CAN FD
/// length, else its DLC's.
fn fd_len(valid: usize, dlc: u8) -> usize {
    if valid <= CANFD_MAX_LEN && dlc_to_len(len_to_dlc(valid), true) == valid {
        valid
    } else {
        dlc_to_len(dlc, true)
    }
}

/// The first `len` bytes of `data`, zero-padded if it is shorter (as
/// CANoe does for objects that hold fewer bytes than they claim).
fn padded(data: &[u8], len: usize) -> Vec<u8> {
    let mut v = data[..len.min(data.len())].to_vec();
    v.resize(len, 0);
    v
}

/// Read until `buf` is full or the input ends; the number of bytes read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

impl<R: Read> Iterator for BlfReader<R> {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if !self.header {
            self.header = true;
            if let Err(e) = self.read_header() {
                self.done = true;
                return Some(Err(e));
            }
        }
        loop {
            match self.object() {
                Ok(Some((at, size))) => {
                    self.objects += 1;
                    let obj = &self.buf[at..at + size];
                    match self.decode(obj) {
                        Ok(Some(r)) => return Some(Ok(r)),
                        Ok(None) => continue,
                        Err(e) => return Some(Err(e)),
                    }
                }
                Ok(None) => {}
                Err(e) => return Some(Err(e)),
            }
            match self.fill() {
                Ok(true) => {}
                Ok(false) => {
                    self.done = true;
                    let left = &self.buf[self.pos..];
                    if left.iter().any(|b| *b != 0) {
                        return Some(Err(self.error("file ends inside an object")));
                    }
                    return None;
                }
                Err(e) => {
                    self.done = matches!(e, Error::Io(_))
                        || matches!(&e, Error::Parse { message, .. }
                            if message.starts_with("damaged file") || message.starts_with("file ends"));
                    return Some(Err(e));
                }
            }
        }
    }
}

impl<R: Read + Send> LogReader for BlfReader<R> {
    fn channel_names(&self) -> &[String] {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canbus_core::{Brs, ExtendedId, StandardId};
    use std::io::Cursor;

    const START: Duration = Duration::new(1_766_181_933, 123_000_000);

    fn rec(channel: u16, direction: Direction, msg: CanMessage, after_ns: u64) -> Record {
        Record {
            message: msg.with_timestamp(Some(START + Duration::from_nanos(after_ns))),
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
                1_234_567,
            ),
            rec(
                1,
                Direction::Tx,
                CanMessage::new(ExtendedId::new(0x1ABC_DEF0).unwrap(), &[1, 2, 3]).unwrap(),
                2_000_001,
            ),
            rec(
                0,
                Direction::Rx,
                CanMessage::new_remote(StandardId::new(0x7FF).unwrap(), 4).unwrap(),
                3_000_000,
            ),
            rec(
                0,
                Direction::Tx,
                CanMessage::new_fd(
                    StandardId::new(0x456).unwrap(),
                    &(0..12).collect::<Vec<u8>>(),
                    Brs::On,
                )
                .unwrap(),
                4_000_000,
            ),
            rec(
                254,
                Direction::Rx,
                CanMessage::from_raw(
                    0x1F,
                    &[7; 3],
                    3,
                    MessageFlags::EXT | MessageFlags::FD | MessageFlags::ESI,
                    None,
                ),
                4_500_000,
            ),
            rec(
                0,
                Direction::Rx,
                CanMessage::from_raw(
                    0,
                    &[],
                    0,
                    MessageFlags::ERROR_FRAME | MessageFlags::ERR_STUFF | MessageFlags::ERR_CRC,
                    None,
                ),
                5_000_000,
            ),
            rec(2, Direction::Rx, std(0x10, &[]), 3_600_000_000_000),
        ]
    }

    fn write(records: &[Record], level: u8) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        let mut w = BlfWriter::new(&mut out)
            .time_zone(TimeZone::Utc)
            .compression(level);
        for r in records {
            w.write(r).unwrap();
        }
        w.finish().unwrap();
        w.finish().unwrap();
        assert!(matches!(w.write(&records[0]), Err(Error::Finished)));
        out.into_inner()
    }

    fn read(bytes: &[u8]) -> Vec<Record> {
        BlfReader::new(bytes)
            .time_zone(TimeZone::Utc)
            .collect::<Result<_>>()
            .unwrap()
    }

    #[test]
    fn round_trips() {
        let records = records();
        for level in [0, 1, 6, 10] {
            assert_eq!(read(&write(&records, level)), records, "level {level}");
        }
    }

    #[test]
    fn ids_out_of_range_are_not_written() {
        let raw = |id, flags| {
            rec(
                0,
                Direction::Rx,
                CanMessage::from_raw(id, &[1], 1, flags, None),
                0,
            )
        };
        let mut w = BlfWriter::new(Cursor::new(Vec::new()));
        for bad in [
            raw(0x800, MessageFlags::STD),
            raw(0x2000_0000, MessageFlags::EXT),
        ] {
            assert!(
                matches!(w.write(&bad), Err(Error::Unsupported(_))),
                "{bad:?}"
            );
        }
        // An error frame's ID holds error class bits, not a CAN ID.
        let error = raw(0x1FFF_FFFF, MessageFlags::ERROR_FRAME);
        assert!(w.write(&error).is_ok());
    }

    #[test]
    fn ids_out_of_range_are_damaged_objects() {
        // Write valid frames uncompressed, then corrupt their IDs in place.
        let records = vec![
            rec(0, Direction::Rx, std(0x5A3, &[1]), 0),
            rec(
                0,
                Direction::Rx,
                CanMessage::new(ExtendedId::new(0x1ABC_DEF5).unwrap(), &[2]).unwrap(),
                1,
            ),
            rec(0, Direction::Rx, std(0x10, &[3]), 2),
        ];
        let mut bytes = write(&records, 0);
        let mut patch = |from: u32, to: u32| {
            let at = bytes
                .windows(4)
                .position(|w| w == from.to_le_bytes())
                .expect("ID in the file");
            bytes[at..at + 4].copy_from_slice(&to.to_le_bytes());
        };
        // A standard ID above 0x7FF, which masking would have read as 0x100.
        patch(0x5A3, 0x900);
        // An extended ID with bits set above the 29 an ID has.
        patch(CAN_MSG_EXT | 0x1ABC_DEF5, 0xFFFF_FFFF);

        let got: Vec<_> = BlfReader::new(&bytes[..])
            .time_zone(TimeZone::Utc)
            .collect();
        assert_eq!(got.len(), 3, "{got:?}");
        for (r, want) in got[..2].iter().zip(["0x900", "0x7FFFFFFF"]) {
            match r {
                Err(Error::Parse { message, .. }) => assert!(message.contains(want), "{message}"),
                other => panic!("{other:?}"),
            }
        }
        // Reading goes on after a damaged object.
        assert_eq!(got[2].as_ref().unwrap(), &records[2]);
    }

    #[test]
    fn unfinished_files_read_up_to_the_last_flush() {
        // As when the program is killed: records written and flushed, then
        // more records, and never finished.
        let records: Vec<Record> = (0..5000u32)
            .map(|i| {
                rec(
                    0,
                    Direction::Rx,
                    std((i % 0x800) as u16, &i.to_le_bytes()),
                    u64::from(i) * 100,
                )
            })
            .collect();
        let mut out = Cursor::new(Vec::new());
        let mut w = BlfWriter::new(&mut out).time_zone(TimeZone::Utc);
        for r in &records[..4000] {
            w.write(r).unwrap();
        }
        w.flush().unwrap();
        for r in &records[4000..] {
            w.write(r).unwrap();
        }
        drop(w);
        let bytes = out.into_inner();
        assert_eq!(&bytes[..4], b"LOGG");
        assert_eq!(read(&bytes), records[..4000]);
        // The header counts what had been flushed.
        assert_eq!(u32::from_le_bytes(bytes[32..36].try_into().unwrap()), 4000);

        // Killed before the first flush: a valid, empty file.
        let mut out = Cursor::new(Vec::new());
        let mut w = BlfWriter::new(&mut out);
        w.write(&records[0]).unwrap();
        drop(w);
        assert!(read(&out.into_inner()).is_empty());
    }

    #[test]
    fn error_frames_keep_their_direction() {
        let err = |d| {
            rec(
                3,
                d,
                CanMessage::from_raw(
                    0,
                    &[],
                    0,
                    MessageFlags::ERROR_FRAME | MessageFlags::ERR_FORM,
                    None,
                ),
                0,
            )
        };
        let records = vec![err(Direction::Rx), err(Direction::Tx)];
        assert_eq!(read(&write(&records, 6)), records);
        // ECC: form error (0x40), receiving (0x20).
        let (flags, ecc) = error_code(MessageFlags::ERR_FORM, Direction::Rx);
        assert_eq!((flags, ecc), (ERR_ECC_VALID, 0x60));
    }

    #[test]
    fn header_describes_the_file() {
        let records = records();
        let bytes = write(&records, 6);
        assert_eq!(&bytes[..4], b"LOGG");
        let u64_at = |i: usize| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        assert_eq!(u64_at(16), bytes.len() as u64);
        assert_eq!(
            u32::from_le_bytes(bytes[32..36].try_into().unwrap()),
            records.len() as u32
        );
        // Start at the first record's millisecond, 2025-12-19 22:05:33.124
        // UTC (a Friday); stop at the last record, an hour after START.
        let st = |i: usize| -> Vec<u16> {
            (0..8)
                .map(|k| u16::from_le_bytes([bytes[i + 2 * k], bytes[i + 2 * k + 1]]))
                .collect()
        };
        assert_eq!(st(40), [2025, 12, 5, 19, 22, 5, 33, 124]);
        assert_eq!(st(56), [2025, 12, 5, 19, 23, 5, 33, 123]);
        // An empty file is a valid file.
        let mut out = Cursor::new(Vec::new());
        BlfWriter::new(&mut out).finish().unwrap();
        let empty = out.into_inner();
        assert_eq!(empty.len(), FILE_HEADER_SIZE);
        assert!(read(&empty).is_empty());
    }

    #[test]
    fn objects_continue_across_containers() {
        // 10 000 objects of 56 bytes: several 128 KiB containers, with
        // objects split between them.
        let records: Vec<Record> = (0..10_000u32)
            .map(|i| {
                rec(
                    0,
                    Direction::Rx,
                    std((i % 0x800) as u16, &i.to_le_bytes()),
                    u64::from(i) * 1000,
                )
            })
            .collect();
        for level in [0, 6] {
            let bytes = write(&records, level);
            let containers = bytes.windows(4).filter(|w| *w == b"LOBJ").count();
            if level == 0 {
                assert!(containers > 4, "{containers}");
            }
            assert_eq!(read(&bytes), records, "level {level}");
        }
    }

    /// A file without containers, with a version 2 object header and
    /// timestamps in 10 µs units, as some loggers write.
    #[test]
    fn bare_objects_with_v2_headers() {
        let mut f = vec![0u8; FILE_HEADER_SIZE];
        f[..4].copy_from_slice(b"LOGG");
        f[4..8].copy_from_slice(&(FILE_HEADER_SIZE as u32).to_le_bytes());
        for (i, v) in [2025u16, 12, 5, 19, 22, 5, 33, 0].iter().enumerate() {
            f[40 + 2 * i..42 + 2 * i].copy_from_slice(&v.to_le_bytes());
        }
        let mut obj = Vec::new();
        obj.extend_from_slice(b"LOBJ");
        obj.extend_from_slice(&40u16.to_le_bytes());
        obj.extend_from_slice(&2u16.to_le_bytes());
        obj.extend_from_slice(&56u32.to_le_bytes());
        obj.extend_from_slice(&CAN_MESSAGE.to_le_bytes());
        obj.extend_from_slice(&TIME_TEN_MICS.to_le_bytes());
        obj.extend_from_slice(&[0, 0, 0, 0]);
        obj.extend_from_slice(&150u64.to_le_bytes()); // 1.5 ms
        obj.extend_from_slice(&[0; 8]); // original timestamp
        obj.extend_from_slice(&3u16.to_le_bytes());
        obj.extend_from_slice(&[MSG_TX, 2]);
        obj.extend_from_slice(&0x55u32.to_le_bytes());
        obj.extend_from_slice(&[9, 8, 0, 0, 0, 0, 0, 0]);
        f.extend_from_slice(&obj);
        // An unknown object type is skipped.
        let mut other = obj.clone();
        other[12..16].copy_from_slice(&999u32.to_le_bytes());
        f.extend_from_slice(&other);
        let got = read(&f);
        assert_eq!(got.len(), 1);
        let r = &got[0];
        assert_eq!(r.timestamp(), Some(Duration::new(1_766_181_933, 1_500_000)));
        assert_eq!(
            (r.channel, r.direction, r.message.id(), r.message.data()),
            (2, Direction::Tx, 0x55, &[9u8, 8][..])
        );
    }

    #[test]
    fn damaged_files_are_reported() {
        assert!(matches!(
            BlfReader::new(&b"LOGX"[..]).next(),
            Some(Err(Error::Parse { .. }))
        ));
        assert!(BlfReader::new(&b""[..]).next().unwrap().is_err());
        let bytes = write(&records(), 0);
        // Cut inside the container: the records before the cut, then one
        // error, then the end.
        let cut = &bytes[..bytes.len() - 30];
        let got: Vec<_> = BlfReader::new(cut).collect();
        assert!(got.last().unwrap().is_err(), "{got:?}");
        assert!(got.len() < 3, "{got:?}");
    }

    /// The parser never panics, whatever the bytes. (Also a cargo-fuzz
    /// target: `fuzz/fuzz_targets/blf.rs`.)
    #[test]
    fn mangled_files_never_panic() {
        let good = write(&records(), 6);
        let plain = write(&records(), 0);
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for i in 0..3000 {
            let mut f = if i % 2 == 0 {
                good.clone()
            } else {
                plain.clone()
            };
            for _ in 0..(1 + rand() % 8) {
                let at = (rand() as usize) % f.len();
                match rand() % 3 {
                    0 => f[at] = rand() as u8,
                    1 => f.truncate(at.max(1)),
                    _ => f.insert(at, rand() as u8),
                }
            }
            for item in BlfReader::new(f.as_slice()).take(10_000) {
                let _ = item;
            }
        }
    }
}
