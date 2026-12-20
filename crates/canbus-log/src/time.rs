//! Calendar dates in log headers.
//!
//! Text formats (ASC, TRC) store the start of a recording as a calendar
//! date and time, without a time zone; the tools that write them use local
//! time. Readers and writers convert between those and Unix time through a
//! [`TimeZone`].

use std::time::Duration;

use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone as _};

/// The time zone of the calendar dates in a log file's header.
///
/// ASC and TRC headers hold a date and time without a zone. CANalyzer,
/// CANoe, PCAN-View, python-can and can-utils all write local time, so
/// [`Local`](Self::Local) is the default: a file written and read on the
/// same machine (or in the same zone) gives back the original Unix
/// timestamps. Read a file from elsewhere with the zone it was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TimeZone {
    /// This machine's local time zone, including daylight saving time.
    #[default]
    Local,
    /// UTC.
    Utc,
    /// A fixed offset from UTC in seconds, positive east of Greenwich
    /// (`3600` is UTC+1). Must be less than a day either way.
    Offset(i32),
}

impl TimeZone {
    /// The calendar date and time of `unix` (time since the Unix epoch).
    pub(crate) fn civil(self, unix: Duration) -> NaiveDateTime {
        let utc = DateTime::from_timestamp(
            i64::try_from(unix.as_secs()).unwrap_or(i64::MAX / 2),
            unix.subsec_nanos(),
        )
        .unwrap_or_default();
        match self {
            Self::Local => utc.with_timezone(&Local).naive_local(),
            Self::Utc => utc.naive_utc(),
            Self::Offset(secs) => utc.with_timezone(&fixed(secs)).naive_local(),
        }
    }

    /// Unix time of a calendar date and time in this zone, or `None` before
    /// 1970. A local time that happens twice (when clocks go back) is the
    /// earlier one; one that doesn't exist (when they go forward) is taken
    /// with the offset from before the change.
    pub(crate) fn unix(self, civil: NaiveDateTime) -> Option<Duration> {
        let utc = match self {
            Self::Local => match Local.from_local_datetime(&civil).earliest() {
                Some(t) => t.to_utc(),
                // In a gap: use the offset in effect just before it.
                None => {
                    let before = Local
                        .from_local_datetime(&civil.checked_sub_signed(chrono::Duration::hours(3))?)
                        .earliest()?;
                    civil
                        .and_utc()
                        .checked_sub_signed(chrono::Duration::seconds(i64::from(
                            before.offset().local_minus_utc(),
                        )))?
                }
            },
            Self::Utc => civil.and_utc(),
            Self::Offset(secs) => civil
                .and_utc()
                .checked_sub_signed(chrono::Duration::seconds(i64::from(
                    fixed(secs).local_minus_utc(),
                )))?,
        };
        let secs = u64::try_from(utc.timestamp()).ok()?;
        Some(Duration::new(secs, utc.timestamp_subsec_nanos()))
    }
}

fn fixed(secs: i32) -> FixedOffset {
    FixedOffset::east_opt(secs).unwrap_or_else(|| FixedOffset::east_opt(0).expect("zero offset"))
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// A month from its English or German name or abbreviation, any case:
/// `Dec`, `December`, `Dez`, `März`, `Mrz`.
fn month(name: &str) -> Option<u32> {
    let lower = name.to_lowercase();
    let prefix: String = lower.chars().take(3).collect();
    let m = match prefix.as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" | "mär" | "mrz" => 3,
        "apr" => 4,
        "may" | "mai" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" | "okt" => 10,
        "nov" => 11,
        "dec" | "dez" => 12,
        _ => return None,
    };
    Some(m)
}

/// Parse a header date such as `Thu Dec 19 10:22:33.123 2026`, the form
/// CANalyzer and python-can write. Also accepted: no weekday, no
/// fraction, `am`/`pm` after the time, ctime's padding (`Dec  9`), and
/// German names (`Do Dez 19 ...`).
pub(crate) fn parse_header_date(s: &str) -> Option<NaiveDateTime> {
    let mut tokens: Vec<&str> = s.split_whitespace().collect();
    // Drop a leading weekday: a word followed by the month's word.
    if tokens.len() >= 2
        && tokens[0].chars().all(char::is_alphabetic)
        && tokens[1].chars().all(char::is_alphabetic)
    {
        tokens.remove(0);
    }
    let [mon, day, time, rest @ ..] = tokens.as_slice() else {
        return None;
    };
    let month = month(mon)?;
    let day: u32 = day.trim_end_matches('.').parse().ok()?;
    let (pm, year) = match rest {
        [ampm, year] => {
            let pm = match ampm.to_ascii_lowercase().as_str() {
                "am" => false,
                "pm" => true,
                _ => return None,
            };
            (Some(pm), *year)
        }
        [year] => (None, *year),
        _ => return None,
    };
    let year: i32 = year.parse().ok()?;
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (*time, None),
    };
    let mut parts = hms.split(':');
    let (Some(h), Some(m), Some(sec), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let mut h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    let sec: u32 = sec.parse().ok()?;
    if let Some(pm) = pm {
        if !(1..=12).contains(&h) {
            return None;
        }
        h = match (h, pm) {
            (12, false) => 0,
            (12, true) => 12,
            (h, true) => h + 12,
            (h, false) => h,
        };
    }
    let nanos = match frac {
        Some(f) if !f.is_empty() && f.len() <= 9 && f.bytes().all(|b| b.is_ascii_digit()) => {
            f.parse::<u32>().ok()? * 10u32.pow(9 - f.len() as u32)
        }
        Some(_) => return None,
        None => 0,
    };
    NaiveDate::from_ymd_opt(year, month, day)?.and_hms_nano_opt(h, m, sec, nanos)
}

/// Format a header date as `Thu Dec 19 10:22:33.123 2026`: English names,
/// 24-hour time, milliseconds. CANoe requires exactly three fractional
/// digits.
pub(crate) fn format_header_date(t: NaiveDateTime) -> String {
    use chrono::Timelike;
    format!(
        "{} {} {:02} {:02}:{:02}:{:02}.{:03} {}",
        WEEKDAYS[t.weekday().num_days_from_monday() as usize],
        MONTHS[t.month0() as usize],
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.nanosecond() / 1_000_000 % 1000,
        t.year()
    )
}

/// `unix` rounded down to whole milliseconds.
pub(crate) fn floor_millis(unix: Duration) -> Duration {
    Duration::new(unix.as_secs(), unix.subsec_millis() * 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn civil(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32, ms: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_milli_opt(h, mi, s, ms)
            .unwrap()
    }

    #[test]
    fn header_dates_in_the_wild() {
        let want = civil(2026, 12, 19, 22, 5, 33, 123);
        for s in [
            "Sat Dec 19 22:05:33.123 2026",
            "Dec 19 22:05:33.123 2026",
            "Sat Dec 19 10:05:33.123 pm 2026",
            "Sa Dez 19 22:05:33.123 2026",
            "sat december 19 22:05:33.123 2026",
        ] {
            assert_eq!(parse_header_date(s), Some(want), "{s}");
        }
        // ctime, as can-utils log2asc writes it.
        assert_eq!(
            parse_header_date("Wed Dec  9 08:00:01 2026"),
            Some(civil(2026, 12, 9, 8, 0, 1, 0))
        );
        assert_eq!(
            parse_header_date("Mon Mar 2 12:30:00 am 2026"),
            Some(civil(2026, 3, 2, 0, 30, 0, 0))
        );
        assert_eq!(
            parse_header_date("Do Mär 5 12:00:00.5 2026"),
            Some(civil(2026, 3, 5, 12, 0, 0, 500))
        );
        for bad in [
            "",
            "Dec 19 2026",
            "Foo 19 22:05:33 2026",
            "Dec 32 22:05:33 2026",
            "Dec 19 13:00:00 pm 2026",
        ] {
            assert_eq!(parse_header_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn header_dates_format_like_canalyzer() {
        let t = civil(2026, 12, 19, 9, 5, 3, 7);
        let s = format_header_date(t);
        assert_eq!(s, "Sat Dec 19 09:05:03.007 2026");
        assert_eq!(parse_header_date(&s), Some(t));
    }

    #[test]
    fn zones_round_trip() {
        let unix = Duration::new(1_766_181_933, 123_000_000);
        for tz in [
            TimeZone::Utc,
            TimeZone::Offset(3600),
            TimeZone::Offset(-5 * 3600),
            TimeZone::Local,
        ] {
            assert_eq!(tz.unix(tz.civil(unix)), Some(unix), "{tz:?}");
        }
        assert_eq!(
            TimeZone::Utc.civil(unix),
            civil(2025, 12, 19, 22, 5, 33, 123)
        );
        assert_eq!(
            TimeZone::Offset(3600).civil(unix),
            civil(2025, 12, 19, 23, 5, 33, 123)
        );
        assert_eq!(TimeZone::Utc.unix(civil(1969, 12, 31, 0, 0, 0, 0)), None);
    }
}
