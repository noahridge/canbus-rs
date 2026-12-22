//! Reading text logs line by line.

use std::io::{self, BufRead};

/// The lines of a text log.
///
/// Lines needn't be UTF-8: tools on Windows write dates and comments in the
/// system's code page (`Mär` for March). A line that isn't UTF-8 is read as
/// Latin-1, which agrees with the Western code pages on every letter.
///
/// An I/O error is reported once and ends the input. Reading again would
/// most likely fail the same way, so a caller that skips errors would never
/// finish.
#[derive(Debug)]
pub(crate) struct Lines<R> {
    input: R,
    /// The number of the last line read, from 1.
    number: u64,
    failed: bool,
    bytes: Vec<u8>,
}

impl<R: BufRead> Lines<R> {
    pub(crate) fn new(input: R) -> Self {
        Self {
            input,
            number: 0,
            failed: false,
            bytes: Vec::new(),
        }
    }

    /// The number of the last line read, from 1.
    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    /// Read the next line into `line`, replacing what is there. `false` at
    /// the end of the input.
    pub(crate) fn read(&mut self, line: &mut String) -> io::Result<bool> {
        line.clear();
        if self.failed {
            return Ok(false);
        }
        self.bytes.clear();
        match self.input.read_until(b'\n', &mut self.bytes) {
            Ok(0) => return Ok(false),
            Ok(_) => {}
            Err(e) => {
                self.failed = true;
                return Err(e);
            }
        }
        self.number += 1;
        match std::str::from_utf8(&self.bytes) {
            Ok(text) => line.push_str(text),
            Err(_) => line.extend(self.bytes.iter().map(|&b| char::from(b))),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Read};
    use std::time::Duration;

    use super::*;
    use crate::{Error, Format, ReadOptions, TimeZone, reader};

    /// Gives `data`, then fails every read, like a file on a disk that has
    /// gone or a region another program has locked.
    struct Failing {
        data: io::Cursor<&'static [u8]>,
    }

    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.data.read(buf)? {
                0 => Err(io::Error::other("disk gone")),
                n => Ok(n),
            }
        }
    }

    #[test]
    fn an_io_error_ends_the_log() {
        let options = ReadOptions::new().time_zone(TimeZone::Utc);
        for &format in Format::ALL {
            let data: &'static [u8] = match format {
                Format::Candump => b"(1.0) can0 123#11\n(2.0) can0 1",
                Format::Asc => b"date Fri Dec 19 02:12:13 pm 2025\nbase hex  timestamps absolute\n   0.5 1  123             Rx   d 1 11\n   0.6 1  1",
                Format::Trc => b";$FILEVERSION=1.1\n     1)         1.0  Rx         0123  1  11\n     2)",
                Format::Blf => b"",
            };
            let input = BufReader::new(Failing {
                data: io::Cursor::new(data),
            });
            // Without an end, this would run for ever.
            let mut items: Vec<_> = reader(format, input, &options).take(10).collect();
            let last = items.pop().expect("the error is reported");
            assert!(matches!(last, Err(Error::Io(_))), "{format:?}: {last:?}");
            assert!(items.iter().all(Result::is_ok), "{format:?}: {items:?}");
            let expected = usize::from(format != Format::Blf);
            assert_eq!(items.len(), expected, "{format:?}: records before it");
        }
    }

    #[test]
    fn lines_that_are_not_utf_8_are_read_as_latin_1() {
        let mut lines = Lines::new(&b"M\xE4r\nM\xC3\xA4r\n\xFF"[..]);
        let mut line = String::new();
        for expected in ["Mär\n", "Mär\n", "ÿ"] {
            assert!(lines.read(&mut line).unwrap());
            assert_eq!(line, expected);
        }
        assert_eq!(lines.number(), 3);
        assert!(!lines.read(&mut line).unwrap());
    }

    #[test]
    fn headers_in_a_windows_code_page_are_read() {
        let log = b"date Do M\xE4r 5 12:00:00.000 2026\nbase hex  timestamps absolute\n\
            // Pr\xFCfstand 3\n   0.500000 1  123             Rx   d 1 11\n";
        let options = ReadOptions::new().time_zone(TimeZone::Utc);
        let records: Vec<_> = reader(Format::Asc, &log[..], &options)
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(records.len(), 1);
        // 2026-03-05 12:00:00 UTC
        let start = Duration::from_secs(1_772_712_000);
        assert_eq!(
            records[0].message.timestamp(),
            Some(start + Duration::from_millis(500))
        );
    }
}
