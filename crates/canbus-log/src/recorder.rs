//! Recording live buses to a log.

use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use canbus_core::{CanBus, CanMessage};

use crate::{Error, LogWriter, Record, Result};

/// How often reader threads check for [`Recorder::stop`], and how long the
/// writer waits for a frame before flushing what it has.
const POLL: Duration = Duration::from_millis(50);

/// The default [`RecorderBuilder::reorder_window`] for several buses.
const REORDER_WINDOW: Duration = Duration::from_millis(100);

/// The most records held back for reordering; past this the oldest is
/// written whatever its time.
const MAX_HELD: usize = 1 << 16;

/// Something a [`Recorder`] can read frames from: any [`CanBus`], or the
/// receive half of a split bus (`canbus::BusRx` implements it).
///
/// The method has its own name so it never clashes with [`CanBus::recv`].
pub trait Source: Send {
    /// Receive the next frame, as [`CanBus::recv`] does.
    fn recv_frame(&mut self, timeout: Option<Duration>) -> canbus_core::Result<Option<CanMessage>>;
}

impl<B: CanBus + ?Sized> Source for B {
    fn recv_frame(&mut self, timeout: Option<Duration>) -> canbus_core::Result<Option<CanMessage>> {
        self.recv(timeout)
    }
}

/// Records one or more buses to a [`LogWriter`].
///
/// Each bus is read on its own thread and every frame it delivers,
/// including error frames and echoes, becomes a [`Record`]; one more thread
/// writes them. Frames from one bus stay in order. Frames from different
/// buses can arrive out of order, so with several buses the writer holds
/// records back for a short window (100 ms of bus time by default, see
/// [`RecorderBuilder::reorder_window`]) and writes them in timestamp order.
/// Formats that store offsets from the file's first record (ASC, BLF, TRC)
/// need that order: a record earlier than the first one written can't be
/// stored and is moved up to the start of the file.
///
/// To log the frames your application sends ([`Direction::Tx`](crate::Direction::Tx)),
/// open the bus with
/// [`receive_own_messages`](canbus_core::BusConfig::receive_own_messages),
/// split it, record the receive half and send on the transmit half.
///
/// The writer is flushed whenever no frame arrives for 50 ms, so the file
/// stays current on a quiet bus; records held for reordering are written
/// first. [`frames`](Recorder::frames) counts records written, so it lags
/// behind the bus by up to the reorder window.
pub struct Recorder<S: Source + 'static> {
    stop: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    readers: Vec<JoinHandle<ReaderEnd<S>>>,
    writer: JoinHandle<Result<()>>,
}

type ReaderEnd<S> = (u16, S, Result<()>);

impl<S: Source + 'static> std::fmt::Debug for Recorder<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("buses", &self.readers.len())
            .field("frames", &self.frames())
            .field("running", &self.is_running())
            .finish()
    }
}

/// Configures a [`Recorder`] for several buses of the same type. To mix
/// bus types, box them as `Box<dyn CanBus>`.
pub struct RecorderBuilder<S: Source + 'static> {
    buses: Vec<(u16, S)>,
    window: Option<Duration>,
}

impl<S: Source + 'static> std::fmt::Debug for RecorderBuilder<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let channels: Vec<u16> = self.buses.iter().map(|(c, _)| *c).collect();
        f.debug_struct("RecorderBuilder")
            .field("channels", &channels)
            .field("reorder_window", &self.window)
            .finish()
    }
}

/// What a stopped [`Recorder`] hands back.
#[derive(Debug)]
#[non_exhaustive]
pub struct Recording<S> {
    /// Records written.
    pub frames: u64,
    /// The buses, with their channels, in the order they were added.
    pub buses: Vec<(u16, S)>,
}

impl<S: Source + 'static> RecorderBuilder<S> {
    /// Record `bus` as `channel`.
    pub fn bus(mut self, channel: u16, bus: S) -> Self {
        self.buses.push((channel, bus));
        self
    }

    /// How long (in bus time) to hold records back so frames from different
    /// buses are written in timestamp order. The default is 100 ms with
    /// several buses and zero (write at once) with one. Records without a
    /// timestamp are ordered by when they arrive.
    pub fn reorder_window(mut self, window: Duration) -> Self {
        self.window = Some(window);
        self
    }

    /// Start recording into `writer`.
    pub fn start(self, mut writer: impl LogWriter + Send + 'static) -> Recorder<S> {
        let window = self.window.unwrap_or(if self.buses.len() > 1 {
            REORDER_WINDOW
        } else {
            Duration::ZERO
        });
        let stop = Arc::new(AtomicBool::new(false));
        let frames = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel::<Record>();

        let readers = self
            .buses
            .into_iter()
            .map(|(channel, mut bus)| {
                let (tx, stop) = (tx.clone(), stop.clone());
                thread::spawn(move || {
                    let res = read_bus(channel, &mut bus, &tx, &stop);
                    if res.is_err() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    (channel, bus, res)
                })
            })
            .collect();
        drop(tx);

        let writer = {
            let (stop, frames) = (stop.clone(), frames.clone());
            thread::spawn(move || {
                let res = write_records(&mut writer, &rx, &frames, window);
                let res = res.and(writer.finish());
                if res.is_err() {
                    stop.store(true, Ordering::Relaxed);
                }
                res
            })
        };

        Recorder {
            stop,
            frames,
            readers,
            writer,
        }
    }
}

fn read_bus(
    channel: u16,
    bus: &mut impl Source,
    tx: &mpsc::Sender<Record>,
    stop: &AtomicBool,
) -> Result<()> {
    while !stop.load(Ordering::Relaxed) {
        match bus.recv_frame(Some(POLL)) {
            Ok(Some(msg)) => {
                if tx.send(Record::new(channel, msg)).is_err() {
                    break; // the writer failed; its error is reported
                }
            }
            Ok(None) => {}
            Err(canbus_core::Error::Shutdown) => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn write_records(
    writer: &mut impl LogWriter,
    rx: &mpsc::Receiver<Record>,
    frames: &AtomicU64,
    window: Duration,
) -> Result<()> {
    let mut held = Reorder::new(window);
    loop {
        match rx.recv_timeout(POLL) {
            Ok(record) => {
                held.push(record);
                drain(writer, frames, &mut held, false)?;
            }
            Err(RecvTimeoutError::Timeout) => {
                drain(writer, frames, &mut held, true)?;
                writer.flush()?;
            }
            Err(RecvTimeoutError::Disconnected) => return drain(writer, frames, &mut held, true),
        }
    }
}

/// Write the held records that are due, or with `all`, every one.
fn drain(
    writer: &mut impl LogWriter,
    frames: &AtomicU64,
    held: &mut Reorder,
    all: bool,
) -> Result<()> {
    while let Some(record) = if all { held.pop() } else { held.pop_due() } {
        writer.write(&record)?;
        frames.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

/// Records held back so they can be written in timestamp order.
struct Reorder {
    window: Duration,
    held: BinaryHeap<Reverse<Held>>,
    seq: u64,
    newest: Duration,
}

/// A held record, ordered by time and then by arrival.
struct Held {
    at: Duration,
    seq: u64,
    record: Record,
}

impl PartialEq for Held {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}
impl Eq for Held {}
impl PartialOrd for Held {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}
impl Ord for Held {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (self.at, self.seq).cmp(&(other.at, other.seq))
    }
}

impl Reorder {
    fn new(window: Duration) -> Self {
        Self {
            window,
            held: BinaryHeap::new(),
            seq: 0,
            newest: Duration::ZERO,
        }
    }

    fn push(&mut self, record: Record) {
        let at = record.timestamp().unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
        });
        self.newest = self.newest.max(at);
        self.seq += 1;
        self.held.push(Reverse(Held {
            at,
            seq: self.seq,
            record,
        }));
    }

    /// The oldest record, if it is older than the newest by the window (or
    /// too many are held).
    fn pop_due(&mut self) -> Option<Record> {
        let Reverse(oldest) = self.held.peek()?;
        let due =
            oldest.at.saturating_add(self.window) <= self.newest || self.held.len() > MAX_HELD;
        if due { self.pop() } else { None }
    }

    /// The oldest record.
    fn pop(&mut self) -> Option<Record> {
        self.held.pop().map(|Reverse(h)| h.record)
    }
}

impl<S: Source + 'static> Recorder<S> {
    /// Configure a recorder for several buses.
    pub fn builder() -> RecorderBuilder<S> {
        RecorderBuilder {
            buses: Vec::new(),
            window: None,
        }
    }

    /// Record `bus` as channel 0 into `writer`.
    pub fn start(bus: S, writer: impl LogWriter + Send + 'static) -> Self {
        Self::builder().bus(0, bus).start(writer)
    }

    /// Records written so far.
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// False once recording has ended on its own: a bus or the writer
    /// failed, or every bus was shut down. [`stop`](Self::stop) reports why.
    pub fn is_running(&self) -> bool {
        !self.writer.is_finished()
    }

    /// Stop recording, finish the writer and hand the buses back.
    ///
    /// Returns the first error a bus or the writer hit. Frames read before
    /// the error are in the file; the buses are dropped.
    pub fn stop(self) -> Result<Recording<S>> {
        self.stop.store(true, Ordering::Relaxed);
        let mut first_err: Option<Error> = None;
        let mut buses = Vec::with_capacity(self.readers.len());
        for reader in self.readers {
            let (channel, bus, res) = reader
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            if let Err(e) = res {
                first_err.get_or_insert(e);
            }
            buses.push((channel, bus));
        }
        let res = self
            .writer
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        if let Err(e) = res {
            first_err.get_or_insert(e);
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(Recording {
                frames: self.frames.load(Ordering::Relaxed),
                buses,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canbus_core::StandardId;

    fn rec(channel: u16, ms: u64) -> Record {
        let msg = CanMessage::new(StandardId::new(0x10).unwrap(), &[]).unwrap();
        Record::new(channel, msg.with_timestamp(Some(Duration::from_millis(ms))))
    }

    fn order(window: Duration, arrivals: &[(u16, u64)]) -> (Vec<u64>, Vec<u64>) {
        let mut r = Reorder::new(window);
        let mut early = Vec::new();
        for &(c, ms) in arrivals {
            r.push(rec(c, ms));
            while let Some(x) = r.pop_due() {
                early.push(x.timestamp().unwrap().as_millis() as u64);
            }
        }
        let mut all = early.clone();
        while let Some(x) = r.pop() {
            all.push(x.timestamp().unwrap().as_millis() as u64);
        }
        (early, all)
    }

    #[test]
    fn records_from_several_buses_come_out_in_time_order() {
        // Bus 1's frames arrive late, but happened first.
        let arrivals = [(0, 105), (1, 103), (0, 110), (1, 108), (0, 400)];
        let (early, all) = order(Duration::from_millis(100), &arrivals);
        // 400 makes everything up to 300 due; 400 waits for the window.
        assert_eq!(early, [103, 105, 108, 110]);
        assert_eq!(all, [103, 105, 108, 110, 400]);
        // Without a window, arrival order is kept.
        let (early, _) = order(Duration::ZERO, &arrivals);
        assert_eq!(early, [105, 103, 110, 108, 400]);
    }

    #[test]
    fn equal_times_keep_arrival_order() {
        let mut r = Reorder::new(Duration::from_millis(10));
        r.push(rec(1, 5));
        r.push(rec(0, 5));
        assert_eq!(r.pop().unwrap().channel, 1);
        assert_eq!(r.pop().unwrap().channel, 0);
    }
}
