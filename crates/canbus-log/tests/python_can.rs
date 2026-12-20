//! python-can reading the files we write. Ignored by default; needs a
//! Python with python-can (`pip install python-can`), named by
//! `CANBUS_PYTHON` (default `python3`):
//!
//! ```sh
//! python3 -m venv venv && venv/bin/pip install python-can
//! CANBUS_PYTHON=venv/bin/python cargo test -p canbus-log --test python_can -- --ignored
//! ```
//!
//! (Reading files python-can writes is covered by `tests/golden.rs`.)

mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use canbus_core::MessageFlags;
use canbus_log::{Direction, LogWriter, TimeZone, WriteOptions, writer};
use common::{Expected, check, frames, temp_path};

fn python() -> String {
    std::env::var("CANBUS_PYTHON").unwrap_or_else(|_| "python3".into())
}

/// What python-can reads from `path`, via `tests/python/dump.py`.
fn dump(path: &Path) -> Vec<Expected> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/python/dump.py");
    let out = Command::new(python())
        .arg(&script)
        .arg(path)
        .output()
        .unwrap_or_else(|e| panic!("run {} (set CANBUS_PYTHON): {e}", python()));
    assert!(
        out.status.success(),
        "python-can failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(parse_line)
        .collect()
}

fn parse_line(line: &str) -> Expected {
    let f: Vec<&str> = line.split_whitespace().collect();
    let (secs, micros) = f[0].split_once('.').unwrap();
    let at = Duration::new(secs.parse().unwrap(), micros.parse::<u32>().unwrap() * 1000);
    let bit = |i: usize| f[i] == "1";
    let mut flags = if bit(4) {
        MessageFlags::EXT
    } else {
        MessageFlags::STD
    };
    for (i, flag) in [
        (5, MessageFlags::RTR),
        (7, MessageFlags::FD),
        (8, MessageFlags::BRS),
        (9, MessageFlags::ESI),
    ] {
        if bit(i) {
            flags |= flag;
        }
    }
    if bit(6) {
        flags = MessageFlags::ERROR_FRAME;
    }
    let data = f.get(11).map_or_else(Vec::new, |hex| {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    });
    Expected {
        at,
        channel: f[1].parse().unwrap(),
        direction: if f[2] == "tx" {
            Direction::Tx
        } else {
            Direction::Rx
        },
        id: u32::from_str_radix(f[3], 16).unwrap(),
        flags,
        len: if flags.contains(MessageFlags::RTR) {
            f[10].parse().unwrap()
        } else {
            data.len()
        },
        data,
    }
}

/// Write [`frames`] with our writer for `ext`, in UTC.
fn write(ext: &str) -> std::path::PathBuf {
    let path = temp_path(&format!("python.{ext}"));
    let format = canbus_log::Format::from_path(&path).unwrap();
    let file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let mut w = writer(format, file, &WriteOptions::new().time_zone(TimeZone::Utc));
    for f in frames() {
        w.write(&f.record()).unwrap();
    }
    w.finish().unwrap();
    path
}

#[test]
#[ignore = "needs python-can"]
fn python_can_reads_our_candump_log() {
    // With the ` R`/` T` direction markers our writer adds by default.
    let path = write("log");
    assert!(std::fs::read_to_string(&path).unwrap().contains(" T\n"));
    // candump keeps error frames in SocketCAN's encoding: 8 data bytes.
    let mut want = frames();
    for f in &mut want {
        if f.flags.contains(MessageFlags::ERROR_FRAME) {
            f.data = vec![0; 8];
            f.len = 8;
        }
    }
    check("log", &dump(&path), &want);
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "needs python-can"]
fn python_can_reads_our_asc() {
    let path = write("asc");
    check("asc", &dump(&path), &frames());
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "needs python-can"]
fn python_can_reads_our_blf() {
    // python-can reads BLF header times as UTC; `write` uses UTC.
    let path = write("blf");
    check("blf", &dump(&path), &frames());
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "needs python-can"]
fn python_can_reads_our_trc() {
    // python-can reads TRC start times as UTC, and skips error frames.
    let path = write("trc");
    let mut want = frames();
    want.retain(|f| !f.flags.contains(MessageFlags::ERROR_FRAME));
    check("trc", &dump(&path), &want);
    std::fs::remove_file(path).unwrap();
}
