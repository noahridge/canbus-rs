//! The error type for log files, recording and replay.

use std::path::PathBuf;

/// An error reading, writing, recording or replaying a log.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Reading or writing the file failed.
    #[error("log file I/O failed: {0}")]
    Io(#[from] std::io::Error),

    /// A line or object in the file isn't valid for its format.
    #[error("line {line}: {message}")]
    Parse {
        /// 1-based line number (or object number, for binary formats).
        line: u64,
        /// What is wrong with it.
        message: String,
    },

    /// The record can't be represented in this format (for example a CAN FD
    /// frame in a classic-only format), or the format feature isn't
    /// supported yet (for example CAN XL).
    #[error("not supported: {0}")]
    Unsupported(String),

    /// A frame given as text, such as to
    /// [`candump::parse_frame`](crate::candump::parse_frame), isn't valid.
    #[error("invalid frame {0}")]
    InvalidFrame(String),

    /// The file extension doesn't name a supported format.
    #[error("unknown log format for `{}`; expected one of: {}", .0.display(), crate::Format::extensions())]
    UnknownFormat(PathBuf),

    /// A bus failed while recording or replaying.
    #[error("bus error: {0}")]
    Bus(#[from] canbus_core::Error),

    /// The writer was used after [`LogWriter::finish`](crate::LogWriter::finish).
    #[error("the log writer is already finished")]
    Finished,
}

/// `Result` with this crate's [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
