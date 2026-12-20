//! `canbus record`, `play` and `convert`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use canbus::logs::{
    self, Direction, Format, LogReader, LogWriter, Player, ReadOptions, Record, Recorder,
    RotatingWriter, TimeZone, WriteOptions,
};
use canbus::{Bus, CanBus};

use crate::Result;
use crate::args::{self, BusArg, BusOptions};

#[derive(Debug, clap::Args)]
#[command(after_help = RECORD_HELP)]
pub(crate) struct RecordArgs {
    /// Buses to record, as channels 0, 1, … in the file
    #[arg(value_name = "BUS", value_parser = args::bus_arg)]
    buses: Vec<BusArg>,
    /// The log file; its extension picks the format
    #[arg(short, long)]
    output: PathBuf,
    /// Start a new file when this one reaches this size, such as 100M
    #[arg(long, value_parser = args::size)]
    max_size: Option<u64>,
    /// Start a new file after this much bus time, such as 1h
    #[arg(long, value_parser = args::duration)]
    max_duration: Option<Duration>,
    /// Stop after this long, such as 10m (default: until interrupted)
    #[arg(short, long, value_parser = args::duration)]
    duration: Option<Duration>,
    /// Stop after this many frames
    #[arg(short = 'n', long)]
    count: Option<u64>,
    /// The time zone of header dates (ASC, BLF, TRC): local, utc or +HH:MM
    #[arg(long, value_parser = args::zone, default_value = "local")]
    time_zone: TimeZone,
    #[command(flatten)]
    bus: BusOptions,
}

const RECORD_HELP: &str = "\
With --max-size or --max-duration, {n} in the file name is replaced by
the file's number (001, 002, …) and {time} by its start time
(YYYYMMDD-HHMMSS); with neither, _{n} goes before the extension.

Example: canbus record kvaser:0 kvaser:1 -o trace_{time}.blf --max-size 100M";

pub(crate) fn record(a: &RecordArgs, stop: &AtomicBool) -> Result {
    if a.buses.iter().any(|b| !b.filters.is_empty()) {
        return Err("filters only apply to `dump`".into());
    }
    // Check the name before opening buses.
    Format::from_path(&a.output).ok_or_else(|| logs::Error::UnknownFormat(a.output.clone()))?;
    let opened = args::open(&a.buses, &a.bus)?;
    let options = WriteOptions::new()
        .channel_names(opened.iter().map(|o| o.name.clone()))
        .time_zone(a.time_zone);
    let writer: Box<dyn LogWriter + Send> = if a.max_size.is_some() || a.max_duration.is_some() {
        let mut w = RotatingWriter::new(&a.output, &options)?;
        if let Some(n) = a.max_size {
            w = w.max_size(n);
        }
        if let Some(d) = a.max_duration {
            w = w.max_duration(d);
        }
        Box::new(w)
    } else {
        logs::create(&a.output, &options)?
    };
    let full = Arc::new(AtomicBool::new(false));
    let writer = Limit {
        inner: writer,
        left: a.count,
        full: full.clone(),
    };
    let mut builder = Recorder::<Bus>::builder();
    for (channel, o) in opened.into_iter().enumerate() {
        builder = builder.bus(channel as u16, o.bus);
    }
    let recorder = builder.start(writer);
    let started = Instant::now();
    while !stop.load(Ordering::Relaxed)
        && !full.load(Ordering::Relaxed)
        && recorder.is_running()
        && a.duration.is_none_or(|d| started.elapsed() < d)
    {
        thread::sleep(Duration::from_millis(20));
    }
    let recording = recorder.stop()?;
    eprintln!("recorded {} frames", recording.frames);
    Ok(())
}

/// Passes on the first `left` records and drops the rest, raising `full`
/// when it has them all.
struct Limit {
    inner: Box<dyn LogWriter + Send>,
    left: Option<u64>,
    full: Arc<AtomicBool>,
}

impl LogWriter for Limit {
    fn write(&mut self, record: &Record) -> logs::Result<()> {
        match self.left {
            Some(0) => Ok(()),
            Some(n) => {
                self.inner.write(record)?;
                self.left = Some(n - 1);
                if n == 1 {
                    self.full.store(true, Ordering::Relaxed);
                }
                Ok(())
            }
            None => self.inner.write(record),
        }
    }
    fn flush(&mut self) -> logs::Result<()> {
        self.inner.flush()
    }
    fn finish(&mut self) -> logs::Result<()> {
        self.inner.finish()
    }
}

#[derive(Debug, clap::Args)]
pub(crate) struct PlayArgs {
    /// The log file; its extension picks the format
    input: PathBuf,
    /// Buses to play into: channel 0 goes to the first, 1 to the second, and
    /// so on. With one bus, every channel goes to it.
    #[arg(value_name = "BUS", value_parser = args::bus_arg)]
    buses: Vec<BusArg>,
    /// Play this many times faster, such as 2 or 0.5; `max` sends back to back
    #[arg(short, long, value_parser = args::speed, default_value = "1")]
    speed: f64,
    /// Shorten every pause to at most this, such as 1s
    #[arg(short = 'g', long, value_parser = args::duration)]
    max_gap: Option<Duration>,
    /// Play the log this many times (0: until interrupted)
    #[arg(short = 'l', long = "loop", default_value_t = 1)]
    loops: u64,
    /// Only replay frames the logger received (rx) or sent (tx)
    #[arg(long, value_parser = ["rx", "tx"])]
    only: Option<String>,
    #[command(flatten)]
    bus: BusOptions,
}

pub(crate) fn play(a: &PlayArgs, stop: &AtomicBool) -> Result {
    if a.buses.iter().any(|b| !b.filters.is_empty()) {
        return Err("filters only apply to `dump`".into());
    }
    // Check the file before opening buses.
    drop(open_reader(&a.input, TimeZone::Local)?);
    let mut opened = args::open(&a.buses, &a.bus)?;
    let mut player = Player::new().speed(a.speed);
    if let Some(g) = a.max_gap {
        player = player.max_gap(g);
    }
    match a.only.as_deref() {
        Some("rx") => player = player.only(Direction::Rx),
        Some("tx") => player = player.only(Direction::Tx),
        _ => {}
    }
    let timeout = Some(Duration::from_secs(1));
    let (mut sent, mut skipped, mut unrouted) = (0, 0, 0);
    let mut round = 0;
    while (a.loops == 0 || round < a.loops) && !stop.load(Ordering::Relaxed) {
        let records =
            open_reader(&a.input, TimeZone::Local)?.take_while(|_| !stop.load(Ordering::Relaxed));
        let one = opened.len() == 1;
        let stats = player.play_with(records, |channel, msg| {
            let target = if one {
                opened.first_mut()
            } else {
                opened.get_mut(usize::from(channel))
            };
            match target {
                Some(o) => o.bus.send(msg, timeout),
                None => {
                    unrouted += 1;
                    Ok(())
                }
            }
        })?;
        sent += stats.sent;
        skipped += stats.skipped;
        round += 1;
    }
    thread::sleep(Duration::from_millis(50));
    let sent = sent - unrouted;
    let mut summary = format!("sent {sent} frames");
    if skipped > 0 {
        summary += &format!(", skipped {skipped} (error frames or --only)");
    }
    if unrouted > 0 {
        summary += &format!(", dropped {unrouted} on channels without a bus");
    }
    eprintln!("{summary}");
    Ok(())
}

#[derive(Debug, clap::Args)]
pub(crate) struct ConvertArgs {
    /// The log file to read; its extension picks the format
    input: PathBuf,
    /// The log file to write; its extension picks the format
    output: PathBuf,
    /// The time zone of the input's header date: local, utc or +HH:MM
    #[arg(long, value_parser = args::zone, default_value = "local")]
    in_zone: TimeZone,
    /// The time zone of the output's header date
    #[arg(long, value_parser = args::zone, default_value = "local")]
    out_zone: TimeZone,
    /// Skip records that can't be read or written instead of stopping
    #[arg(short, long)]
    keep_going: bool,
}

pub(crate) fn convert(a: &ConvertArgs) -> Result {
    if same_file(&a.input, &a.output) {
        return Err("the input and output are the same file".into());
    }
    let mut reader = open_reader(&a.input, a.in_zone)?;
    // Formats that name channels learn the names as they read: read the
    // whole file once to know them all before writing.
    let mut names = reader.channel_names().to_vec();
    if Format::from_path(&a.input) == Some(Format::Candump) {
        for _ in reader.by_ref() {}
        names = reader.channel_names().to_vec();
        reader = open_reader(&a.input, a.in_zone)?;
    }
    let options = WriteOptions::new()
        .channel_names(names)
        .time_zone(a.out_zone);
    let mut writer = logs::create(&a.output, &options)?;
    let (mut written, mut skipped) = (0u64, 0u64);
    for record in reader {
        let res = record.and_then(|r| writer.write(&r));
        match res {
            Ok(()) => written += 1,
            Err(e) if a.keep_going => {
                eprintln!("skipped: {e}");
                skipped += 1;
            }
            Err(e) => {
                let _ = writer.finish();
                return Err(format!("{}: {e}", a.input.display()).into());
            }
        }
    }
    writer.finish()?;
    if skipped > 0 {
        eprintln!("wrote {written} records, skipped {skipped}");
    } else {
        eprintln!("wrote {written} records");
    }
    Ok(())
}

fn open_reader(path: &Path, zone: TimeZone) -> Result<Box<dyn LogReader + Send>> {
    logs::open_with(path, &ReadOptions::new().time_zone(zone))
        .map_err(|e| format!("{}: {e}", path.display()).into())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
