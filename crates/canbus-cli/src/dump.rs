//! `canbus dump`: print frames as they arrive, like candump.

use std::fmt::Write as _;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use canbus::logs::candump::format_frame;
use canbus::logs::{Direction, Record};
use canbus::{CanBus, CanMessage, MessageFlags};
use clap::ValueEnum;

use crate::Result;
use crate::args::{self, BusArg, BusOptions};

/// How often threads look at the stop flag.
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, clap::Args)]
#[command(after_help = DUMP_HELP)]
pub(crate) struct DumpArgs {
    /// Buses to read, each optionally followed by filters
    #[arg(value_name = "BUS[,FILTER]...", value_parser = args::bus_arg)]
    buses: Vec<BusArg>,
    /// Timestamps: absolute (a), absolute with date (A), delta from the
    /// previous frame (d), or since the first frame (z)
    #[arg(short, long = "timestamps", value_enum)]
    timestamp: Option<Stamp>,
    /// Print in the candump log format (`candump -L`), for files
    #[arg(short = 'L', long)]
    log: bool,
    /// Also show the direction (RX/TX) and CAN FD flags (BRS, ESI)
    #[arg(short = 'x', long)]
    extra: bool,
    /// Exit after this many frames
    #[arg(short = 'n', long)]
    count: Option<u64>,
    /// Exit when no frame arrives for this long, such as 5s
    #[arg(short = 'T', long, value_parser = args::duration)]
    timeout: Option<Duration>,
    #[command(flatten)]
    bus: BusOptions,
}

const DUMP_HELP: &str = "\
Filters, as in candump (on the 32-bit SocketCAN can_id: the ID, plus
80000000 for extended and 40000000 for remote frames):
  123:7FF            pass frames where can_id & 7FF == 123 & 7FF
                     (standard and extended frames alike)
  123~7FF            pass the frames that filter would stop
  12345678:DFFFFFFF  an 8-digit ID sets the extended flag: only extended
                     frames with ID 12345678
  j                  pass frames that pass every filter, not just one
  123                exactly standard ID 123 (more than 3 digits: that
                     extended ID); not in candump
Error frames always pass; candump's #ERRMASK isn't supported.

Example: canbus dump socketcan:can0,100:700 kvaser:0 -t z";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Stamp {
    /// Seconds since the Unix epoch
    #[value(name = "a")]
    Absolute,
    /// Local date and time
    #[value(name = "A")]
    Date,
    /// Since the previous frame
    #[value(name = "d")]
    Delta,
    /// Since the first frame
    #[value(name = "z")]
    Zero,
}

pub(crate) fn run(a: &DumpArgs, out: &mut dyn Write, stop: &AtomicBool) -> Result {
    let opened = args::open(&a.buses, &a.bus)?;
    let names: Vec<String> = opened.iter().map(|o| o.name.clone()).collect();
    let mut printer = Printer::new(a, &names);
    let done = AtomicBool::new(false);
    let (tx, rx) = mpsc::sync_channel::<(u16, canbus::Result<CanMessage>)>(1024);

    thread::scope(|s| {
        for (channel, mut o) in opened.into_iter().enumerate() {
            let (tx, done) = (tx.clone(), &done);
            s.spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let res = match o.bus.recv(Some(POLL)) {
                        Ok(None) => continue,
                        Ok(Some(msg)) => Ok(msg),
                        Err(e) => Err(e),
                    };
                    let failed = res.is_err();
                    if tx.send((channel as u16, res)).is_err() || failed {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let res = (|| -> Result {
            let mut frames = 0;
            let mut last = Instant::now();
            while !stop.load(Ordering::Relaxed) && a.count.is_none_or(|n| frames < n) {
                match rx.recv_timeout(POLL) {
                    Ok((channel, Ok(msg))) => {
                        // No bus arguments: the bus from the environment,
                        // without filters.
                        if !a
                            .buses
                            .get(usize::from(channel))
                            .is_none_or(|b| b.passes(&msg))
                        {
                            continue;
                        }
                        printer.print(out, Record::new(channel, msg))?;
                        frames += 1;
                        last = Instant::now();
                    }
                    Ok((channel, Err(e))) => {
                        return Err(format!("{}: {e}", names[usize::from(channel)]).into());
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if a.timeout.is_some_and(|t| last.elapsed() >= t) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            printer.finish(out)
        })();
        done.store(true, Ordering::Relaxed);
        // Unblock readers waiting for room in the channel.
        while rx.try_recv().is_ok() {}
        drop(rx);
        res
    })
}

/// Formats records for the terminal, or as candump log lines.
struct Printer {
    stamp: Option<Stamp>,
    extra: bool,
    names: Vec<String>,
    width: usize,
    first: Option<Duration>,
    previous: Option<Duration>,
    log: bool,
    line: String,
}

impl Printer {
    fn new(a: &DumpArgs, names: &[String]) -> Self {
        Self {
            stamp: a.timestamp,
            extra: a.extra,
            names: names.to_vec(),
            width: names.iter().map(String::len).max().unwrap_or(0),
            first: None,
            previous: None,
            log: a.log,
            line: String::with_capacity(256),
        }
    }

    fn print(&mut self, out: &mut dyn Write, record: Record) -> Result {
        let line = &mut self.line;
        line.clear();
        let msg = &record.message;
        let at = msg.timestamp().unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
        });
        let name = &self.names[usize::from(record.channel)];
        if self.log {
            // `candump -L`, with ` T`/` R` as `candump -L -x` writes them.
            let _ = write!(
                line,
                "({:010}.{:06}) {name} {}",
                at.as_secs(),
                at.subsec_micros(),
                format_frame(msg)?
            );
            if self.extra {
                line.push_str(match record.direction {
                    Direction::Rx => " R",
                    Direction::Tx => " T",
                });
            }
            line.push('\n');
            out.write_all(line.as_bytes())?;
            return Ok(out.flush()?);
        }
        let since = |from: Duration| {
            let d = at.saturating_sub(from);
            format!("({:03}.{:06}) ", d.as_secs(), d.subsec_micros())
        };
        match self.stamp {
            None => {}
            Some(Stamp::Absolute) => {
                let _ = write!(line, "({}.{:06}) ", at.as_secs(), at.subsec_micros());
            }
            Some(Stamp::Date) => {
                let t = chrono::DateTime::from_timestamp(at.as_secs() as i64, at.subsec_nanos())
                    .unwrap_or_default()
                    .with_timezone(&chrono::Local);
                let _ = write!(line, "({}) ", t.format("%Y-%m-%d %H:%M:%S%.6f"));
            }
            Some(Stamp::Delta) => line.push_str(&since(self.previous.unwrap_or(at))),
            Some(Stamp::Zero) => line.push_str(&since(*self.first.get_or_insert(at))),
        }
        self.previous = Some(at);
        let _ = write!(line, "  {name:>w$}  ", w = self.width);
        if self.extra {
            let dir = match record.direction {
                Direction::Rx => "RX",
                Direction::Tx => "TX",
            };
            let flag = |f, c| if msg.flags().contains(f) { c } else { '-' };
            let _ = write!(
                line,
                "{dir} {} {}  ",
                flag(MessageFlags::BRS, 'B'),
                flag(MessageFlags::ESI, 'E')
            );
        }
        if msg.is_error_frame() {
            line.push_str("ERRORFRAME");
            for (name, _) in msg.flags().iter_names() {
                if let Some(kind) = name.strip_prefix("ERR_") {
                    let _ = write!(line, " {}", kind.to_ascii_lowercase());
                }
            }
        } else {
            if msg.is_extended() {
                let _ = write!(line, "{:08X}", msg.id());
            } else {
                let _ = write!(line, "{:03X}", msg.id());
            }
            if msg.is_fd() {
                let _ = write!(line, "  [{:02}]", msg.data().len());
            } else {
                let _ = write!(line, "   [{}]", msg.len());
            }
            if msg.is_remote() {
                line.push_str("  remote request");
            } else {
                line.push(' ');
                for b in msg.data() {
                    let _ = write!(line, " {b:02X}");
                }
            }
        }
        line.push('\n');
        out.write_all(line.as_bytes())?;
        Ok(out.flush()?)
    }

    fn finish(&mut self, out: &mut dyn Write) -> Result {
        Ok(out.flush()?)
    }
}
