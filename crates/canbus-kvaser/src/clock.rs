//! Mapping CANlib's device timer onto Unix time.
//!
//! Each CANlib handle has its own timer, which starts when the handle goes
//! on bus, so raw timestamps from two handles aren't comparable. When a bus
//! opens, [`DeviceClock::anchor`] reads the timer once and records which
//! Unix time its zero corresponds to; every later timestamp adds that
//! offset. The offset is constant, so differences between timestamps keep
//! the device clock's precision. It drifts from the host clock by the two
//! clocks' frequency error (tens of ppm).
//!
//! On Windows CANlib reports timestamps as a 32-bit `unsigned long`, which
//! wraps every 2³² ticks (about 11.9 hours at 10 µs). The missing high bits
//! are recovered from the host clock: since the anchor, the device timer
//! has advanced by about as much as the host's monotonic clock, so a raw
//! value is unwrapped to the candidate nearest that estimate. This is right
//! as long as a frame is read within half a wrap period (about 6 hours at
//! 10 µs) of being received, however long the bus has been idle.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Converts raw CANlib timestamps into time since the Unix epoch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DeviceClock {
    /// Microseconds per tick.
    scale_us: u64,
    /// Unix time of device tick zero, in microseconds.
    epoch_us: u64,
    /// Device ticks at `anchor_at`.
    anchor_ticks: u64,
    anchor_at: Instant,
    /// Raw timestamps are 32-bit and must be unwrapped.
    narrow: bool,
}

const WRAP: u64 = 1 << 32;

impl DeviceClock {
    /// Anchor the device timer to the host clock. `read_ticks` reads the
    /// timer's current value; it's bracketed by two host clock readings, and
    /// their midpoint is taken as the moment it was read.
    ///
    /// `narrow` says whether raw timestamps passed to
    /// [`timestamp`](Self::timestamp) are 32-bit.
    pub fn anchor(scale_us: u64, narrow: bool, read_ticks: impl FnOnce() -> u64) -> Self {
        let before = unix_now();
        let at = Instant::now();
        let ticks = read_ticks();
        let after = unix_now();
        let mid = before + after.saturating_sub(before) / 2;
        Self::from_parts(scale_us, narrow, ticks, at, mid)
    }

    fn from_parts(
        scale_us: u64,
        narrow: bool,
        ticks: u64,
        at: Instant,
        unix_at_ticks: Duration,
    ) -> Self {
        let scale_us = scale_us.max(1);
        let unix_us = u64::try_from(unix_at_ticks.as_micros()).unwrap_or(u64::MAX);
        Self {
            scale_us,
            epoch_us: unix_us.saturating_sub(ticks.saturating_mul(scale_us)),
            anchor_ticks: ticks,
            anchor_at: at,
            narrow,
        }
    }

    /// Convert a raw timestamp read from the device.
    pub fn timestamp(&self, raw: u64) -> Duration {
        self.timestamp_at(raw, Instant::now())
    }

    fn timestamp_at(&self, raw: u64, now: Instant) -> Duration {
        let ticks = if self.narrow {
            let elapsed_us = now.saturating_duration_since(self.anchor_at).as_micros();
            let elapsed = u64::try_from(elapsed_us / u128::from(self.scale_us)).unwrap_or(u64::MAX);
            unwrap_nearest(raw, self.anchor_ticks.saturating_add(elapsed))
        } else {
            raw
        };
        Duration::from_micros(
            self.epoch_us
                .saturating_add(ticks.saturating_mul(self.scale_us)),
        )
    }
}

/// The value with the low 32 bits of `raw` that is nearest `expected`.
fn unwrap_nearest(raw: u64, expected: u64) -> u64 {
    let candidate = (expected & !(WRAP - 1)) | (raw & (WRAP - 1));
    if candidate > expected && candidate - expected > WRAP / 2 && candidate >= WRAP {
        candidate - WRAP
    } else if candidate < expected && expected - candidate > WRAP / 2 {
        candidate + WRAP
    } else {
        candidate
    }
}

fn unix_now() -> Duration {
    // A clock set before 1970 is treated as the epoch itself.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNIX: Duration = Duration::from_secs(1_700_000_000);

    fn clock(narrow: bool, ticks: u64, at: Instant) -> DeviceClock {
        DeviceClock::from_parts(10, narrow, ticks, at, UNIX)
    }

    #[test]
    fn maps_ticks_to_unix_time() {
        let at = Instant::now();
        let c = clock(false, 5_000, at);
        assert_eq!(c.timestamp_at(5_000, at), UNIX);
        assert_eq!(
            c.timestamp_at(5_123, at),
            UNIX + Duration::from_micros(1_230)
        );
        // A frame received just before the anchor was read.
        assert_eq!(c.timestamp_at(4_000, at), UNIX - Duration::from_millis(10));
    }

    #[test]
    fn nearest_candidate() {
        assert_eq!(unwrap_nearest(10, 20), 10);
        assert_eq!(unwrap_nearest(30, 20), 30);
        // Just past a wrap: the raw value restarted near zero.
        assert_eq!(unwrap_nearest(5, WRAP - 3), WRAP + 5);
        // Just before a wrap, while the estimate is already past it.
        assert_eq!(unwrap_nearest(WRAP - 3, WRAP + 5), WRAP - 3);
        assert_eq!(unwrap_nearest(WRAP - 3, 2), WRAP - 3);
        assert_eq!(unwrap_nearest(7, 3 * WRAP + 1), 3 * WRAP + 7);
    }

    #[test]
    fn narrow_timestamps_unwrap_after_an_idle_gap() {
        let at = Instant::now();
        let c = clock(true, 100, at);
        // Five full wrap periods (2^32 ticks of 10 µs each) with no traffic.
        let later = at + Duration::from_micros(5 * WRAP * 10 + 1_000);
        let ticks = 5 * WRAP + 100 + 100;
        assert_eq!(
            c.timestamp_at(ticks & (WRAP - 1), later),
            UNIX + Duration::from_micros((ticks - 100) * 10)
        );
    }

    #[test]
    fn narrow_frames_read_late_keep_their_period() {
        let at = Instant::now();
        let c = clock(true, 0, at);
        // Received just before the first wrap, read an hour after it.
        let raw = WRAP - 1_000;
        let later = at + Duration::from_micros(WRAP * 10) + Duration::from_secs(3_600);
        assert_eq!(
            c.timestamp_at(raw, later),
            UNIX + Duration::from_micros(raw * 10)
        );
    }

    #[test]
    fn anchor_reads_the_timer_once() {
        let mut reads = 0;
        let c = DeviceClock::anchor(10, false, || {
            reads += 1;
            0
        });
        assert_eq!(reads, 1);
        let now = unix_now();
        let ts = c.timestamp(0);
        assert!(
            now.saturating_sub(ts) < Duration::from_secs(1),
            "{ts:?} vs {now:?}"
        );
    }
}
