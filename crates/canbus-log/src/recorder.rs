//! Recording live buses to a log.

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
/// writes them. Frames from one bus stay in order; frames from different
/// buses are written in the order they arrive.
///
/// To log the frames your application sends ([`Direction::Tx`](crate::Direction::Tx)),
/// open the bus with
/// [`receive_own_messages`](canbus_core::BusConfig::receive_own_messages),
/// split it, record the receive half and send on the transmit half.
///
/// The writer is flushed whenever no frame arrives for 50 ms, so the file
/// stays current on a quiet bus.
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
}

impl<S: Source + 'static> std::fmt::Debug for RecorderBuilder<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let channels: Vec<u16> = self.buses.iter().map(|(c, _)| *c).collect();
        f.debug_struct("RecorderBuilder")
            .field("channels", &channels)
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

    /// Start recording into `writer`.
    pub fn start(self, mut writer: impl LogWriter + Send + 'static) -> Recorder<S> {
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
                let res = write_records(&mut writer, &rx, &frames);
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
) -> Result<()> {
    loop {
        match rx.recv_timeout(POLL) {
            Ok(record) => {
                writer.write(&record)?;
                frames.fetch_add(1, Ordering::Relaxed);
            }
            Err(RecvTimeoutError::Timeout) => writer.flush()?,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

impl<S: Source + 'static> Recorder<S> {
    /// Configure a recorder for several buses.
    pub fn builder() -> RecorderBuilder<S> {
        RecorderBuilder { buses: Vec::new() }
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
