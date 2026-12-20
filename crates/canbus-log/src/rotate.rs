//! Splitting a long recording into several files.

use std::fs::OpenOptions;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{Datelike, Timelike};

use crate::{Error, Format, LogWriter, Record, Result, WriteOptions, unix_now, writer};

/// How many `-1`, `-2`, … variants of a name to try before giving up.
const MAX_SUFFIX: u32 = 9999;

/// A [`LogWriter`] that starts a new file when the current one reaches a
/// size or covers a span of time. Works with every format.
///
/// File names come from a pattern:
/// - `{n}` is the file's number, from `000`;
/// - `{time}` is the time of the file's first record, as
///   `YYYYMMDD-HHMMSS` in the [`WriteOptions::time_zone`].
///
/// A pattern with neither gets `_{n}` before its extension, so
/// `trace.blf` gives `trace_000.blf`, `trace_001.blf`, …. Two files that
/// would get the same name (`{time}` alone, both started in the same
/// second) are told apart with `-1`, `-2`, …, and so is a file whose name
/// is already taken on disk, such as one from an earlier recording:
/// existing files are never replaced. The format comes from the extension.
///
/// ```no_run
/// use std::time::Duration;
/// use canbus_log::{Recorder, RotatingWriter, WriteOptions};
///
/// fn record(bus: impl canbus_core::CanBus + 'static) -> canbus_log::Result<()> {
///     let writer = RotatingWriter::new("trace-{time}.asc", &WriteOptions::new())?
///         .max_size(100 << 20) // 100 MiB
///         .max_duration(Duration::from_secs(3600));
///     let recorder = Recorder::start(bus, writer);
///     // ...
///     recorder.stop()?;
///     Ok(())
/// }
/// ```
///
/// A file ends before the record that would take it past a limit, so
/// every file holds at least one record. Time is measured with the
/// records' timestamps, not the clock, so converting a file into rotated
/// files splits it the same way it was recorded. Sizes count the bytes
/// the format has produced; formats that compress (BLF) produce them in
/// blocks, so their files can run past the limit by up to one block.
#[derive(Debug)]
pub struct RotatingWriter {
    pattern: String,
    format: Format,
    options: WriteOptions,
    max_size: Option<u64>,
    max_duration: Option<Duration>,
    current: Option<Current>,
    files: Vec<PathBuf>,
    finished: bool,
}

struct Current {
    writer: Box<dyn LogWriter + Send>,
    written: Arc<AtomicU64>,
    started: Duration,
}

impl std::fmt::Debug for Current {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Current")
            .field("written", &self.written.load(Ordering::Relaxed))
            .field("started", &self.started)
            .finish_non_exhaustive()
    }
}

impl RotatingWriter {
    /// Write files named by `pattern`, in the format its extension names.
    /// No file is created until the first record. Without limits, all
    /// records go to one file.
    pub fn new(pattern: impl AsRef<Path>, options: &WriteOptions) -> Result<Self> {
        let path = pattern.as_ref();
        let format = Format::from_path(path).ok_or_else(|| Error::UnknownFormat(path.into()))?;
        let mut pattern = path.to_string_lossy().into_owned();
        if !pattern.contains("{n}") && !pattern.contains("{time}") {
            let ext = path.extension().map_or(0, |e| e.len() + 1);
            pattern.insert_str(pattern.len() - ext, "_{n}");
        }
        Ok(Self {
            pattern,
            format,
            options: options.clone(),
            max_size: None,
            max_duration: None,
            current: None,
            files: Vec::new(),
            finished: false,
        })
    }

    /// Start a new file once this many bytes have been written to the
    /// current one.
    pub fn max_size(mut self, bytes: u64) -> Self {
        self.max_size = Some(bytes);
        self
    }

    /// Start a new file before a record this long after the current
    /// file's first record.
    pub fn max_duration(mut self, span: Duration) -> Self {
        self.max_duration = Some(span);
        self
    }

    /// The files written so far, in order. The last one is still open
    /// until [`finish`](LogWriter::finish).
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    fn path(&self, n: usize, at: Duration) -> PathBuf {
        let t = self.options.time_zone.civil(at);
        let time = format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            t.year(),
            t.month(),
            t.day(),
            t.hour(),
            t.minute(),
            t.second()
        );
        PathBuf::from(
            self.pattern
                .replace("{n}", &format!("{n:03}"))
                .replace("{time}", &time),
        )
    }

    fn full(&self, current: &Current, at: Duration) -> bool {
        self.max_size
            .is_some_and(|max| current.written.load(Ordering::Relaxed) >= max)
            || self
                .max_duration
                .is_some_and(|max| at.saturating_sub(current.started) >= max)
    }

    fn open(&mut self, at: Duration) -> Result<()> {
        let base = self.path(self.files.len(), at);
        // A name is taken when this writer already used it (`{time}` alone
        // repeats when two files start in the same second) or a file has
        // it, such as one from an earlier recording: that is never
        // replaced. `create_new` makes the check and the creation one step.
        let mut path = base.clone();
        let mut k = 0;
        let file = loop {
            if !self.files.contains(&path) {
                match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(file) => break file,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            k += 1;
            if k > MAX_SUFFIX {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} and {MAX_SUFFIX} numbered variants already exist",
                        base.display()
                    ),
                )));
            }
            let stem = base.file_stem().unwrap_or_default().to_string_lossy();
            let name = match base.extension() {
                Some(ext) => format!("{stem}-{k}.{}", ext.to_string_lossy()),
                None => format!("{stem}-{k}"),
            };
            path = base.with_file_name(name);
        };
        let written = Arc::new(AtomicU64::new(0));
        let out = Counting {
            inner: BufWriter::new(file),
            pos: 0,
            written: Arc::clone(&written),
        };
        self.files.push(path);
        self.current = Some(Current {
            writer: writer(self.format, out, &self.options),
            written,
            started: at,
        });
        Ok(())
    }
}

impl LogWriter for RotatingWriter {
    fn write(&mut self, record: &Record) -> Result<()> {
        if self.finished {
            return Err(Error::Finished);
        }
        let at = record.timestamp().unwrap_or_else(unix_now);
        if let Some(current) = &self.current
            && self.full(current, at)
        {
            let mut done = self.current.take().expect("checked above");
            done.writer.finish()?;
        }
        if self.current.is_none() {
            self.open(at)?;
        }
        self.current
            .as_mut()
            .expect("opened above")
            .writer
            .write(record)
    }

    fn flush(&mut self) -> Result<()> {
        if self.finished {
            return Err(Error::Finished);
        }
        match &mut self.current {
            Some(c) => c.writer.flush(),
            None => Ok(()),
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.finished = true;
        match self.current.take() {
            Some(mut c) => c.writer.finish(),
            None => Ok(()),
        }
    }
}

/// Measures how large a format's file has grown: the furthest position
/// written, so rewriting a header (BLF) doesn't count twice.
struct Counting<W> {
    inner: W,
    pos: u64,
    written: Arc<AtomicU64>,
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.pos += n as u64;
        self.written.fetch_max(self.pos, Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Seek> Seek for Counting<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.pos = self.inner.seek(pos)?;
        Ok(self.pos)
    }
}
