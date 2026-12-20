//! Replaying a log into a bus with its original timing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    stop: Option<Arc<AtomicBool>>,
}

/// How often a waiting replay looks at its stop flag.
const STOP_POLL: Duration = Duration::from_millis(50);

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
    /// The replay ended early because the [`Player::stop_on`] flag was set.
    pub stopped: bool,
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
            stop: None,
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

    /// End the replay early once `flag` is set, for example from a Ctrl-C
    /// handler. It is checked before each record and every 50 ms while
    /// waiting for one, so long pauses in the log don't delay stopping.
    /// [`PlayStats::stopped`] then says so.
    pub fn stop_on(mut self, flag: Arc<AtomicBool>) -> Self {
        self.stop = Some(flag);
        self
    }

    fn stopping(&self) -> bool {
        self.stop
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
    }

    /// Wait until `due`, or forever for `None`; false if stopped first.
    fn wait_until(&self, due: Option<Instant>) -> bool {
        loop {
            if self.stopping() {
                return false;
            }
            let left = match due {
                Some(due) => match due.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => left,
                    _ => return true,
                },
                None => Duration::MAX,
            };
            // Without a stop flag there is nothing to look at while waiting.
            let nap = if self.stop.is_some() {
                left.min(STOP_POLL)
            } else {
                left
            };
            thread::sleep(nap);
        }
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
            if self.stopping() {
                stats.stopped = true;
                break;
            }
            let record = record?;
            if record.message.is_error_frame() || self.only.is_some_and(|d| d != record.direction) {
                stats.skipped += 1;
                continue;
            }
            let start = *start.get_or_insert_with(Instant::now);
            if let Some(at) = schedule.next(record.timestamp()) {
                // A due time past what `Instant` can hold (a tiny speed
                // factor) waits until stopped.
                if !self.wait_until(start.checked_add(at)) {
                    stats.stopped = true;
                    break;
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
        // `div_f64` panics when the result overflows (a tiny speed factor).
        Some(
            Duration::try_from_secs_f64(self.position.as_secs_f64() / self.speed)
                .unwrap_or(Duration::MAX),
        )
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
    fn tiny_speeds_saturate() {
        assert_eq!(
            plan(1e-300, None, &[Some(0), Some(1000)]),
            [Some(ms(0)), Some(Duration::MAX)]
        );
    }

    #[test]
    fn a_stop_flag_ends_a_long_wait() {
        use canbus_core::StandardId;
        let flag = Arc::new(AtomicBool::new(false));
        let player = Player::new().stop_on(flag.clone());
        let msg = CanMessage::new(StandardId::new(1).unwrap(), &[]).unwrap();
        let records = [0u64, 3600].map(|s| {
            Ok(Record::new(
                0,
                msg.clone().with_timestamp(Some(Duration::from_secs(s))),
            ))
        });
        let setter = {
            let flag = flag.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                flag.store(true, Ordering::Relaxed);
            })
        };
        let started = Instant::now();
        let stats = player.play_with(records, |_, _| Ok(())).unwrap();
        setter.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!((stats.sent, stats.stopped), (1, true));
    }

    #[test]
    #[should_panic(expected = "greater than zero")]
    fn zero_speed_panics() {
        let _ = Player::new().speed(0.0);
    }
}
