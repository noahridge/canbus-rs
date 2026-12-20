//! The `canbus` command-line tool, built on the
//! [`canbus`](https://docs.rs/canbus) crate: dump, send, record, replay and
//! convert CAN traffic on any backend.
//!
//! This library holds the tool's implementation so its tests can run it in
//! one process (where virtual buses are shared); it isn't a stable API.
//! Install the tool with `cargo install canbus-cli`.

#![warn(missing_docs)]

mod args;
mod dump;
mod logs;

use std::ffi::OsString;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use canbus::CanBus;
use canbus::logs::candump::parse_frame;
use clap::{Parser, Subcommand};

use args::{BusArg, BusOptions, bus_arg};

/// Any error, with a message for the user.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// `Result` with [`Error`].
pub type Result<T = (), E = Error> = std::result::Result<T, E>;

const AFTER_HELP: &str = "\
A BUS is INTERFACE:CHANNEL, such as kvaser:0, pcan:PCAN_USBBUS1,
socketcan:can0 or virtual:test. Without one, the bus comes from the
CAN_INTERFACE, CAN_CHANNEL, CAN_BITRATE, CAN_DATA_BITRATE, CAN_FD and
CAN_LISTEN_ONLY environment variables (python-can reads the first three
too).

Log formats follow the file extension: .log (candump), .asc (Vector
ASC), .blf (Vector BLF), .trc (PEAK TRC).";

#[derive(Debug, Parser)]
#[command(name = "canbus", bin_name = "canbus", version, about = "Dump, send, record, replay and convert CAN traffic", after_help = AFTER_HELP)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List the interfaces built in and the channels they can see
    List,
    /// Print frames as they arrive, like candump
    Dump(dump::DumpArgs),
    /// Send frames given in candump syntax, like cansend
    #[command(after_help = SEND_HELP)]
    Send(SendArgs),
    /// Record buses to a log file
    Record(logs::RecordArgs),
    /// Replay a log file into buses with its original timing
    Play(logs::PlayArgs),
    /// Convert a log file to another format
    Convert(logs::ConvertArgs),
}

const SEND_HELP: &str = "\
Frames:
  123#DEADBEEF       standard ID (3 hex digits), classic data
  12345678#00.11.22  extended ID (8 hex digits); dots are optional
  123#R  123#R4      remote frame, optionally with a length
  123##1DEADBEEF     CAN FD; the digit is the flags: 1 BRS, 2 ESI

CAN FD frames need a bus opened with --data-bitrate.";

#[derive(Debug, clap::Args)]
struct SendArgs {
    /// The bus to send on (optional), then the frames to send
    #[arg(value_name = "[BUS] FRAME", required = true, num_args = 1..)]
    args: Vec<String>,
    /// Send the frames this many times (0: until interrupted)
    #[arg(short = 'n', long, default_value_t = 1)]
    count: u64,
    /// Wait this long after each frame, such as 10ms
    #[arg(short, long, value_parser = args::duration)]
    interval: Option<Duration>,
    #[command(flatten)]
    bus: BusOptions,
}

/// Run the tool with command-line `args` (the first is the program name),
/// writing output to `out`. Long-running commands stop when `stop` is set,
/// as Ctrl-C does in the binary.
///
/// Command-line mistakes are [`clap::Error`]s, which know how to print
/// themselves (`clap::Error::exit`).
pub fn run<I, T>(args: I, out: &mut dyn Write, stop: &Arc<AtomicBool>) -> Result
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::try_parse_from(args)?;
    match cli.command {
        Command::List => list(out),
        Command::Dump(a) => dump::run(&a, out, stop),
        Command::Send(a) => send(&a, stop),
        Command::Record(a) => logs::record(&a, stop),
        Command::Play(a) => logs::play(&a, stop),
        Command::Convert(a) => logs::convert(&a),
    }
}

fn list(out: &mut dyn Write) -> Result {
    let interfaces = canbus::interfaces();
    writeln!(out, "Interfaces:")?;
    let width = interfaces.iter().map(|i| i.name.len()).max().unwrap_or(0);
    for i in interfaces {
        writeln!(out, "  {:width$}  {}", i.name, i.description)?;
    }
    writeln!(out, "\nChannels:")?;
    let mut found = Vec::new();
    for i in interfaces {
        match i.detect() {
            Ok(channels) => found.extend(channels),
            Err(e) => writeln!(out, "  {}: not available ({e})", i.name)?,
        }
    }
    let width = found
        .iter()
        .map(|c| c.interface.len() + 1 + c.channel.len())
        .max()
        .unwrap_or(0);
    for c in &found {
        let bus = format!("{}:{}", c.interface, c.channel);
        let serial = c
            .serial
            .as_ref()
            .map(|s| format!(" (serial {s})"))
            .unwrap_or_default();
        writeln!(out, "  {bus:width$}  {}{serial}", c.description)?;
    }
    if found.is_empty() {
        writeln!(out, "  none found")?;
    }
    Ok(())
}

fn send(a: &SendArgs, stop: &AtomicBool) -> Result {
    // The bus, if given, is the first argument that isn't a frame.
    let (bus, frames): (Vec<BusArg>, &[String]) = match a.args.split_first() {
        Some((first, rest)) if !first.contains('#') => (vec![bus_arg(first)?], rest),
        _ => (Vec::new(), &a.args[..]),
    };
    if frames.is_empty() {
        return Err("no frames to send".into());
    }
    if bus.first().is_some_and(|b| !b.filters.is_empty() || b.join) {
        return Err("filters only apply to `dump`".into());
    }
    let frames = frames
        .iter()
        .map(|f| parse_frame(f))
        .collect::<Result<Vec<_>, _>>()?;
    let mut opened = args::open(&bus, &a.bus)?;
    let bus = &mut opened[0].bus;
    let mut round = 0;
    while a.count == 0 || round < a.count {
        for msg in &frames {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            bus.send(msg, Some(Duration::from_secs(1)))?;
            if let Some(gap) = a.interval {
                thread::sleep(gap);
            }
        }
        round += 1;
    }
    // Give the last frames time to leave: some adapters drop their transmit
    // queue when the bus closes.
    thread::sleep(Duration::from_millis(50));
    Ok(())
}
