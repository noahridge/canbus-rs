//! Replaying a log into a bus with its original timing.

use std::thread;
use std::time::{Duration, Instant};

use canbus_core::{CanBus, CanMessage};

use crate::{Direction, Record, Result};

/// Replays records with the time between them preserved.
///
/// Send times are planned from the start of the replay, not from the
/// previous frame, so delays (a slow send, a coarse sleep) don't add up
/// over a long log. Records without a timestamp are sent at once; a
/// timestamp earlier than the one before it counts as no gap.
///
/// Error frames can't be transmitted and are skipped. Each frame is sent
/// without its timestamp or echo flag ([`Record::to_send`]).
#[derive(Debug, Clone)]
pub struct Player {
    speed: f64,
    max_gap: Option<Duration>,
    only: Option<Direction>,
    send_timeout: Option<Duration>,
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

/// What a replay did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlayStats {
    /// Frames sent.
    pub sent: u64,
    /// Records skipped: error frames and records filtered out by
    /// [`Player::only`].
    pub skipped: u64,
}

impl Player {
    /// Real-time replay of every record, waiting up to one second for room
    /// in the transmit queue.
    pub fn new() -> Self {
        Self {
            speed: 1.0,
            max_gap: None,
            only: None,
            send_timeout: Some(Duration::from_secs(1)),
        }
    }

    /// Play `factor` times faster than recorded: 2.0 is double speed, 0.5
    /// half speed, and [`f64::INFINITY`] sends back to back.
    ///
    /// # Panics
    ///
    /// If `factor` isn't greater than zero.
    pub fn speed(mut self, factor: f64) -> Self {
        assert!(factor > 0.0, "replay speed must be greater than zero");
        self.speed = factor;
        self
    }

    /// Shorten every pause in the log to at most `gap` (in log time,
    /// before [`speed`](Self::speed) applies).
    pub fn max_gap(mut self, gap: Duration) -> Self {
        self.max_gap = Some(gap);
        self
    }

    /// Only replay records with this direction, for example
    /// [`Direction::Rx`] to play back what a logger heard without the
    /// frames it sent itself.
    pub fn only(mut self, direction: Direction) -> Self {
        self.only = Some(direction);
        self
    }

    /// How long each send may wait for room in the transmit queue (default
    /// one second; `None` waits forever).
    pub fn send_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.send_timeout = timeout;
        self
    }

    /// Replay every channel onto `bus`.
    ///
    /// Stops at the first error: a bad record from the reader or a failed
    /// send.
    pub fn play<I, B>(&self, records: I, bus: &mut B) -> Result<PlayStats>
    where
        I: IntoIterator<Item = Result<Record>>,
        B: CanBus + ?Sized,
    {
        let timeout = self.send_timeout;
        self.play_with(records, |_, msg| bus.send(msg, timeout))
    }

    /// Replay through `send`, which gets each record's channel and the
    /// message to transmit. Route channels to different buses here, or
    /// return `Ok(())` to drop a channel.
    ///
    /// Stops at the first error: a bad record from the reader or a failed
    /// send.
    pub fn play_with<I, F>(&self, records: I, mut send: F) -> Result<PlayStats>
    where
        I: IntoIterator<Item = Result<Record>>,
        F: FnMut(u16, &CanMessage) -> canbus_core::Result<()>,
    {
        let mut stats = PlayStats::default();
        let mut schedule = Schedule::new(self.speed, self.max_gap);
        let mut start = None;
        for record in records {
            let record = record?;
            if record.message.is_error_frame() || self.only.is_some_and(|d| d != record.direction) {
                stats.skipped += 1;
                continue;
            }
            let start = *start.get_or_insert_with(Instant::now);
            if let Some(at) = schedule.next(record.timestamp()) {
                let due = start + at;
                let now = Instant::now();
                if due > now {
                    thread::sleep(due - now);
                }
            }
            send(record.channel, &record.to_send())?;
            stats.sent += 1;
        }
        Ok(stats)
    }
}

/// When each record is due, as an offset from the start of the replay.
#[derive(Debug)]
struct Schedule {
    speed: f64,
    max_gap: Option<Duration>,
    /// Latest log timestamp seen.
    last: Option<Duration>,
    /// Log time elapsed since the first record, after shortening gaps.
    position: Duration,
}

impl Schedule {
    fn new(speed: f64, max_gap: Option<Duration>) -> Self {
        Self {
            speed,
            max_gap,
            last: None,
            position: Duration::ZERO,
        }
    }

    /// `None` means send now.
    fn next(&mut self, timestamp: Option<Duration>) -> Option<Duration> {
        let ts = timestamp?;
        if let Some(last) = self.last {
            let mut gap = ts.saturating_sub(last);
            if let Some(max) = self.max_gap {
                gap = gap.min(max);
            }
            self.position += gap;
        }
        self.last = Some(self.last.map_or(ts, |l| l.max(ts)));
        Some(self.position.div_f64(self.speed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn plan(speed: f64, max_gap: Option<Duration>, ts: &[Option<u64>]) -> Vec<Option<Duration>> {
        let mut s = Schedule::new(speed, max_gap);
        ts.iter().map(|t| s.next(t.map(ms))).collect()
    }

    #[test]
    fn offsets_from_the_first_record() {
        let at = plan(1.0, None, &[Some(1000), Some(1010), Some(1500)]);
        assert_eq!(at, [Some(ms(0)), Some(ms(10)), Some(ms(500))]);
    }

    #[test]
    fn speed_and_max_gap() {
        assert_eq!(
            plan(2.0, None, &[Some(0), Some(100)]),
            [Some(ms(0)), Some(ms(50))]
        );
        assert_eq!(
            plan(
                1.0,
                Some(ms(20)),
                &[Some(0), Some(10), Some(5000), Some(5005)]
            ),
            [Some(ms(0)), Some(ms(10)), Some(ms(30)), Some(ms(35))]
        );
        assert_eq!(
            plan(f64::INFINITY, None, &[Some(0), Some(100)]),
            [Some(ms(0)), Some(ms(0))]
        );
    }

    #[test]
    fn backwards_and_missing_timestamps() {
        // 900 is earlier than 1000: no gap, and the next gap is measured
        // from 1000, not 900.
        assert_eq!(
            plan(1.0, None, &[Some(1000), Some(900), None, Some(1100)]),
            [Some(ms(0)), Some(ms(0)), None, Some(ms(100))]
        );
    }

    #[test]
    #[should_panic(expected = "greater than zero")]
    fn zero_speed_panics() {
        let _ = Player::new().speed(0.0);
    }
}
