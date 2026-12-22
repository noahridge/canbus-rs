//! CAN log files, recording and timed replay for the
//! [`canbus`](https://docs.rs/canbus) crate family.
//!
//! - [`Record`]: one logged frame, with its channel and [`Direction`].
//!   Timestamps are time since the Unix epoch, whatever the file stores.
//! - [`LogWriter`] / [`LogReader`]: write and read one format.
//!   [`create`] and [`open`] pick the format from the file extension.
//! - [`Recorder`]: records one or more live buses (any [`Source`]: a
//!   `CanBus` or a split bus's receive half) to a writer, each on its own
//!   thread.
//! - [`Player`]: replays records into a bus with their original timing.
//!
//! Formats ([`Format`]):
//! - the candump log format of Linux can-utils (`.log`, [`candump`]);
//! - Vector ASC (`.asc`, [`asc`]);
//! - Vector BLF (`.blf`, [`blf`]);
//! - PEAK TRC (`.trc`, [`trc`]).
//!
//! [`RotatingWriter`] splits a long recording into files by size or time,
//! in any format.
//!
//! In applications, use it through the facade: `canbus = { version = "0.2",
//! features = ["logs"] }` and `canbus::logs`.
//!
//! # Record a bus
//!
//! ```no_run
//! use canbus_log::{Recorder, WriteOptions, create};
//!
//! // Open the bus with `receive_own_messages(true)` to log the frames this
//! // node sends too, marked Tx.
//! fn record(bus: impl canbus_core::CanBus + 'static) -> canbus_log::Result<()> {
//!     let writer = create("trace.log", &WriteOptions::new().channel_names(["can0"]))?;
//!     let recorder = Recorder::start(bus, writer);
//!     std::thread::sleep(std::time::Duration::from_secs(10));
//!     let recording = recorder.stop()?;
//!     println!("{} frames", recording.frames);
//!     Ok(())
//! }
//! ```
//!
//! # Replay a log
//!
//! ```no_run
//! use canbus_log::{Direction, Player, open};
//!
//! fn replay(bus: &mut impl canbus_core::CanBus) -> canbus_log::Result<()> {
//!     let stats = Player::new()
//!         .speed(2.0)            // twice as fast
//!         .only(Direction::Rx)   // only what the logger received
//!         .play(open("trace.log")?, bus)?;
//!     println!("sent {} frames", stats.sent);
//!     Ok(())
//! }
//! ```
//!
//! # Timestamps
//!
//! Recorded timestamps come from the bus, so their meaning follows the
//! backend's, which is Unix time on every backend in the `canbus` family.

#![warn(missing_docs)]

pub mod asc;
pub mod blf;
pub mod candump;
mod error;
mod lines;
mod player;
mod record;
mod recorder;
mod rotate;
mod time;
pub mod trc;

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Seek, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use asc::{AscReader, AscWriter};
pub use blf::{BlfReader, BlfWriter};
pub use candump::{CandumpReader, CandumpWriter};
pub use error::{Error, Result};
pub use player::{PlayStats, Player};
pub use record::{Direction, Record};
pub use recorder::{Recorder, RecorderBuilder, Recording, Source};
pub use rotate::RotatingWriter;
pub use time::TimeZone;
pub use trc::{TrcReader, TrcWriter};

/// Writes records in one format.
///
/// Writers buffer; call [`finish`](Self::finish) when done so everything
/// reaches the file and formats with a trailer can write it. Dropping a
/// writer without finishing may lose buffered records.
pub trait LogWriter {
    /// Append one record.
    fn write(&mut self, record: &Record) -> Result<()>;

    /// Push buffered records to the underlying file.
    fn flush(&mut self) -> Result<()>;

    /// Flush and finalize the file. Later writes fail with
    /// [`Error::Finished`]; finishing twice is harmless.
    fn finish(&mut self) -> Result<()>;
}

impl<W: LogWriter + ?Sized> LogWriter for Box<W> {
    fn write(&mut self, record: &Record) -> Result<()> {
        (**self).write(record)
    }
    fn flush(&mut self) -> Result<()> {
        (**self).flush()
    }
    fn finish(&mut self) -> Result<()> {
        (**self).finish()
    }
}

/// Reads records in one format, in file order.
///
/// Each item is a record or the error for one bad line or object; reading
/// can continue after an error. To skip bad lines, filter them out:
/// `reader.filter_map(Result::ok)`.
///
/// The exception is [`Error::Io`]: the file itself can't be read any
/// further, so the reader ends after reporting it.
///
/// Text formats needn't be UTF-8. Lines that aren't are read as Latin-1, so
/// logs written in a Windows code page work.
pub trait LogReader: Iterator<Item = Result<Record>> {
    /// Names of the channels seen so far, indexed by [`Record::channel`],
    /// for formats that name channels (empty otherwise).
    fn channel_names(&self) -> &[String];
}

impl<R: LogReader + ?Sized> LogReader for Box<R> {
    fn channel_names(&self) -> &[String] {
        (**self).channel_names()
    }
}

/// A log file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Format {
    /// The candump log format (`candump -L`), extension `.log`.
    Candump,
    /// Vector ASC, extension `.asc`.
    Asc,
    /// Vector BLF, extension `.blf`.
    Blf,
    /// PEAK TRC, extension `.trc`.
    Trc,
}

impl Format {
    /// Every supported format.
    pub const ALL: &'static [Format] = &[Format::Candump, Format::Asc, Format::Blf, Format::Trc];

    /// The format a file extension names, case-insensitively.
    pub fn from_path(path: impl AsRef<Path>) -> Option<Self> {
        let ext = path.as_ref().extension()?.to_str()?;
        Self::ALL
            .iter()
            .copied()
            .find(|f| f.extension().eq_ignore_ascii_case(ext))
    }

    /// The usual file extension, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Candump => "log",
            Self::Asc => "asc",
            Self::Blf => "blf",
            Self::Trc => "trc",
        }
    }

    /// The supported extensions, for messages: `.log, .asc`.
    pub(crate) fn extensions() -> String {
        Self::ALL
            .iter()
            .map(|f| format!(".{}", f.extension()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Options for [`create`], [`writer`] and [`RotatingWriter`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct WriteOptions {
    /// Names for channels `0, 1, …`, for formats that name channels
    /// (candump). Unnamed channels are called `can<n>`.
    pub channel_names: Vec<String>,
    /// The time zone of header dates, for formats that have them (ASC,
    /// BLF, TRC).
    pub time_zone: TimeZone,
}

impl WriteOptions {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set [`channel_names`](Self::channel_names).
    pub fn channel_names<S: Into<String>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
        self.channel_names = names.into_iter().map(Into::into).collect();
        self
    }

    /// Set [`time_zone`](Self::time_zone).
    pub fn time_zone(mut self, zone: TimeZone) -> Self {
        self.time_zone = zone;
        self
    }
}

/// Options for [`open_with`] and [`reader`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ReadOptions {
    /// The time zone of header dates, for formats that have them (ASC,
    /// BLF, TRC).
    pub time_zone: TimeZone,
}

impl ReadOptions {
    /// Default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set [`time_zone`](Self::time_zone).
    pub fn time_zone(mut self, zone: TimeZone) -> Self {
        self.time_zone = zone;
        self
    }
}

/// A writer for `format` on any output. Formats that rewrite their header
/// when finished (BLF) need to seek; for output that can't, write to a
/// [`std::io::Cursor`] and copy it out. Buffer files yourself
/// ([`BufWriter`]).
pub fn writer<W>(format: Format, out: W, options: &WriteOptions) -> Box<dyn LogWriter + Send>
where
    W: Write + Seek + Send + 'static,
{
    match format {
        Format::Candump => {
            Box::new(CandumpWriter::new(out).channel_names(options.channel_names.clone()))
        }
        Format::Asc => Box::new(AscWriter::new(out).time_zone(options.time_zone)),
        Format::Blf => Box::new(BlfWriter::new(out).time_zone(options.time_zone)),
        Format::Trc => Box::new(TrcWriter::new(out).time_zone(options.time_zone)),
    }
}

/// A reader for `format` on any input.
pub fn reader<R>(format: Format, input: R, options: &ReadOptions) -> Box<dyn LogReader + Send>
where
    R: BufRead + Send + 'static,
{
    match format {
        Format::Candump => Box::new(CandumpReader::new(input)),
        Format::Asc => Box::new(AscReader::new(input).time_zone(options.time_zone)),
        Format::Blf => Box::new(BlfReader::new(input).time_zone(options.time_zone)),
        Format::Trc => Box::new(TrcReader::new(input).time_zone(options.time_zone)),
    }
}

/// Create (or truncate) a log file, choosing the format from its extension.
pub fn create(path: impl AsRef<Path>, options: &WriteOptions) -> Result<Box<dyn LogWriter + Send>> {
    let path = path.as_ref();
    let format = Format::from_path(path).ok_or_else(|| Error::UnknownFormat(path.into()))?;
    Ok(writer(format, BufWriter::new(File::create(path)?), options))
}

/// Open a log file for reading, choosing the format from its extension.
/// Header dates are taken as local time; see [`open_with`].
pub fn open(path: impl AsRef<Path>) -> Result<Box<dyn LogReader + Send>> {
    open_with(path, &ReadOptions::default())
}

/// Open a log file for reading with options, choosing the format from its
/// extension.
pub fn open_with(
    path: impl AsRef<Path>,
    options: &ReadOptions,
) -> Result<Box<dyn LogReader + Send>> {
    let path = path.as_ref();
    let format = Format::from_path(path).ok_or_else(|| Error::UnknownFormat(path.into()))?;
    Ok(reader(format, BufReader::new(File::open(path)?), options))
}

pub(crate) fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_from_extensions() {
        assert_eq!(Format::from_path("a/trace.log"), Some(Format::Candump));
        assert_eq!(Format::from_path("TRACE.LOG"), Some(Format::Candump));
        assert_eq!(Format::from_path("x.Asc"), Some(Format::Asc));
        assert_eq!(Format::from_path("x.trc"), Some(Format::Trc));
        assert_eq!(Format::from_path("trace.txt"), None);
        assert_eq!(Format::from_path("trace"), None);
        assert!(matches!(
            create("trace.unknown", &WriteOptions::new()),
            Err(Error::UnknownFormat(_))
        ));
    }
}
