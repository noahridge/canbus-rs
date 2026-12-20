//! Mapping PCAN-Basic timestamps onto Unix time.
//!
//! PCAN-Basic counts timestamps in microseconds from when the system
//! started. When a bus opens, [`BootClock::anchor`] reads the host's own
//! boot-relative clock once and records the Unix time of boot; every later
//! timestamp adds that offset. This is what python-can does. The offset is
//! constant, so differences between timestamps keep the driver's precision.
//! It drifts from the wall clock by the clocks' frequency error, and it
//! isn't resynced if the wall clock is set while the bus is open.
//!
//! The host clock is the one PEAK documents the driver as counting from:
//! `QueryPerformanceCounter` on Windows and `CLOCK_BOOTTIME` on Linux (time
//! since boot, including suspend). A raw value already too large to be time
//! since boot is taken to be Unix time and passed through, so a Linux
//! driver configured to report wall-clock timestamps still comes out right.
//! On other platforms there is no boot clock to read and raw timestamps are
//! passed through unchanged.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Converts raw PCAN-Basic timestamps into time since the Unix epoch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BootClock {
    /// Unix time of boot, in microseconds; `None` where the boot clock
    /// can't be read.
    boot_unix_us: Option<u64>,
}

impl BootClock {
    /// Read the host's time since boot, bracketed by two wall-clock
    /// readings whose midpoint is taken as the moment it was read.
    pub fn anchor() -> Self {
        let before = unix_now();
        let uptime = uptime();
        let after = unix_now();
        let mid = before + after.saturating_sub(before) / 2;
        Self::from_parts(mid, uptime)
    }

    fn from_parts(unix_now: Duration, uptime: Option<Duration>) -> Self {
        let boot_unix_us = uptime.map(|up| micros(unix_now.saturating_sub(up)));
        Self { boot_unix_us }
    }

    /// Convert a raw timestamp, in microseconds, read from PCAN-Basic.
    pub fn timestamp(&self, raw_us: u64) -> Duration {
        match self.boot_unix_us {
            // A boot-relative value is less than the time since boot, so it
            // is far below the Unix time of boot itself (which would need
            // decades of uptime). Anything that large is Unix time already.
            Some(boot) if raw_us < boot / 2 => Duration::from_micros(boot.saturating_add(raw_us)),
            _ => Duration::from_micros(raw_us),
        }
    }
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

fn unix_now() -> Duration {
    // A clock set before 1970 is treated as the epoch itself.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// Time since the system started, on the clock PCAN-Basic counts from.
#[cfg(target_os = "windows")]
fn uptime() -> Option<Duration> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(frequency: *mut i64) -> i32;
    }
    let (mut count, mut freq) = (0i64, 0i64);
    // SAFETY: both write one i64 to a live local.
    let ok = unsafe {
        QueryPerformanceFrequency(&mut freq) != 0 && QueryPerformanceCounter(&mut count) != 0
    };
    if !ok {
        return None;
    }
    let (count, freq) = (u64::try_from(count).ok()?, u64::try_from(freq).ok()?);
    if freq == 0 {
        return None;
    }
    let us = u128::from(count) * 1_000_000 / u128::from(freq);
    Some(Duration::from_micros(u64::try_from(us).ok()?))
}

/// Time since the system started, on the clock PCAN-Basic counts from.
#[cfg(target_os = "linux")]
fn uptime() -> Option<Duration> {
    #[repr(C)]
    struct Timespec {
        // `time_t`, which is `long` on Linux.
        tv_sec: std::os::raw::c_long,
        tv_nsec: std::os::raw::c_long,
    }
    const CLOCK_BOOTTIME: i32 = 7;
    unsafe extern "C" {
        fn clock_gettime(clock: i32, ts: *mut Timespec) -> i32;
    }
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes one timespec to a live local.
    if unsafe { clock_gettime(CLOCK_BOOTTIME, &mut ts) } != 0 {
        return None;
    }
    Some(Duration::new(
        u64::try_from(ts.tv_sec).ok()?,
        u32::try_from(ts.tv_nsec).ok()?,
    ))
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn uptime() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Duration = Duration::from_secs(1_700_000_000);

    #[test]
    fn adds_the_unix_time_of_boot() {
        let c = BootClock::from_parts(NOW, Some(Duration::from_secs(3_600)));
        let boot = NOW - Duration::from_secs(3_600);
        assert_eq!(c.timestamp(0), boot);
        assert_eq!(
            c.timestamp(3_600_000_000 - 250),
            NOW - Duration::from_micros(250)
        );
    }

    #[test]
    fn unix_timestamps_pass_through() {
        let c = BootClock::from_parts(NOW, Some(Duration::from_secs(3_600)));
        let raw = micros(NOW) - 1_000;
        assert_eq!(c.timestamp(raw), Duration::from_micros(raw));
    }

    #[test]
    fn without_a_boot_clock_raw_values_pass_through() {
        let c = BootClock::from_parts(NOW, None);
        assert_eq!(c.timestamp(1_234), Duration::from_micros(1_234));
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn anchor_matches_the_host_clock() {
        let c = BootClock::anchor();
        let up = uptime().expect("boot clock");
        let ts = c.timestamp(micros(up));
        let now = unix_now();
        let diff = ts.abs_diff(now);
        assert!(diff < Duration::from_millis(50), "{ts:?} vs {now:?}");
    }
}
