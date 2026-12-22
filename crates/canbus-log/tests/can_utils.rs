//! Interoperability with Linux can-utils, whose `candump -L` output and
//! parser define the format. Ignored by default; needs `log2long`,
//! `log2asc` and `asc2log` on `PATH` (CI builds them from a pinned
//! release):
//!
//! ```sh
//! git clone --depth 1 --branch v2025.01 https://github.com/linux-can/can-utils
//! make -C can-utils log2long log2asc asc2log
//! PATH="$PWD/can-utils:$PATH" cargo test -p canbus-log --test can_utils -- --ignored
//! ```

#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::Duration;

use canbus_core::{Brs, CanMessage, ExtendedId, Id, MessageFlags, StandardId};
use canbus_log::{
    AscReader, AscWriter, CandumpReader, CandumpWriter, Direction, LogWriter, Record,
};

fn std_id(id: u16) -> Id {
    StandardId::new(id).unwrap().into()
}
fn ext_id(id: u32) -> Id {
    ExtendedId::new(id).unwrap().into()
}

/// Every kind of frame, on two channels, in both directions.
fn records() -> Vec<Record> {
    let base = Duration::new(1_700_000_000, 123_456_000);
    let messages = [
        (
            0,
            Direction::Rx,
            CanMessage::new(std_id(0x123), &[0xDE, 0xAD, 0xBE, 0xEF]).unwrap(),
        ),
        (
            1,
            Direction::Tx,
            CanMessage::new(ext_id(0x1234_5678), &[]).unwrap(),
        ),
        (
            0,
            Direction::Rx,
            CanMessage::new_remote(std_id(0x7FF), 5).unwrap(),
        ),
        (
            1,
            Direction::Rx,
            CanMessage::new_remote(ext_id(0x1AB_CDEF), 0).unwrap(),
        ),
        (
            1,
            Direction::Tx,
            CanMessage::new_fd(std_id(0x100), &[0x11; 12], Brs::On).unwrap(),
        ),
        (
            0,
            Direction::Rx,
            CanMessage::from_raw(
                0x1FFF_FFFF,
                &(0..64).collect::<Vec<u8>>(),
                64,
                MessageFlags::EXT | MessageFlags::FD | MessageFlags::ESI,
                None,
            )
            .unwrap(),
        ),
        (
            0,
            Direction::Tx,
            CanMessage::new(std_id(0x0), &[0xFF; 8]).unwrap(),
        ),
        (
            0,
            Direction::Rx,
            CanMessage::from_raw(
                0,
                &[],
                0,
                MessageFlags::ERROR_FRAME | MessageFlags::ERR_STUFF,
                None,
            )
            .unwrap(),
        ),
    ];
    messages
        .into_iter()
        .enumerate()
        .map(|(i, (channel, direction, msg))| Record {
            message: msg.with_timestamp(Some(base + Duration::from_micros(1_500 * i as u64))),
            channel,
            direction,
        })
        .collect()
}

fn write_log(name: &str, records: &[Record]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("canbus-log-{}-{name}", std::process::id()));
    let mut w =
        CandumpWriter::new(std::fs::File::create(&path).unwrap()).channel_names(["can0", "can1"]);
    for r in records {
        w.write(r).unwrap();
    }
    w.finish().unwrap();
    path
}

fn run(cmd: &mut Command) -> Output {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("run {cmd:?} (is can-utils on PATH?): {e}"));
    assert!(
        out.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
#[ignore = "needs can-utils on PATH"]
fn can_utils_parses_every_frame_we_write() {
    let records = records();
    let path = write_log("long.log", &records);
    let out = run(Command::new("log2long").stdin(std::fs::File::open(&path).unwrap()));
    assert!(
        out.stderr.is_empty(),
        "log2long rejected a line: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), records.len(), "{text}");

    let expect = [
        vec!["can0", " 123 ", "[4]", "DE AD BE EF"],
        vec!["can1", "12345678", "[0]"],
        vec!["can0", " 7FF ", "[5]", "remote request"],
        vec!["can1", "01ABCDEF", "[0]", "remote request"],
        vec!["can1", " 100 ", "[12]", "11 11 11"],
        vec!["can0", "1FFFFFFF", "[64]", "00 01 02", "3D 3E 3F"],
        vec!["can0", " 000 ", "[8]", "FF FF FF FF FF FF FF FF"],
        vec!["can0", "2000000", "ERRORFRAME"],
    ];
    for (line, parts) in lines.iter().zip(expect) {
        for part in parts {
            assert!(line.contains(part), "`{line}` lacks `{part}`");
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "needs can-utils on PATH"]
fn round_trip_through_can_utils_asc_tools() {
    let records = records();
    let path = write_log("asc.log", &records);
    let asc = path.with_extension("asc");
    run(Command::new("log2asc")
        .arg("-I")
        .arg(&path)
        .arg("-O")
        .arg(&asc)
        .args(["can0", "can1"]));
    let out = run(Command::new("asc2log").arg("-I").arg(&asc));
    let back: Vec<Record> = CandumpReader::new(out.stdout.as_slice())
        .collect::<canbus_log::Result<_>>()
        .unwrap_or_else(|e| panic!("{e}\n{}", String::from_utf8_lossy(&out.stdout)));
    assert_eq!(back.len(), records.len());

    let t0 = (
        records[0].timestamp().unwrap(),
        back[0].timestamp().unwrap(),
    );
    for (want, got) in records.iter().zip(&back) {
        // ASC keeps microseconds relative to its start time.
        let rel = |r: &Record, t: Duration| r.timestamp().unwrap() - t;
        assert_eq!(rel(got, t0.1), rel(want, t0.0), "timing of {want:?}");
        if want.message.is_error_frame() {
            // ASC only says "ErrorFrame"; details are lost.
            assert!(got.message.is_error_frame());
            continue;
        }
        let strip = |m: &CanMessage| m.clone().with_timestamp(None);
        assert_eq!(strip(&got.message), strip(&want.message));
        assert_eq!((got.channel, got.direction), (want.channel, want.direction));
    }
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(asc).unwrap();
}

/// `got` holds `want`'s frames with the same channels, directions and
/// relative timing. Error frames only need to be error frames: ASC says
/// nothing more about them.
fn same_frames(got: &[Record], want: &[Record]) {
    assert_eq!(got.len(), want.len(), "{got:#?}");
    let t0 = (want[0].timestamp().unwrap(), got[0].timestamp().unwrap());
    for (want, got) in want.iter().zip(got) {
        let rel = |r: &Record, t: Duration| r.timestamp().unwrap() - t;
        assert_eq!(rel(got, t0.1), rel(want, t0.0), "timing of {want:?}");
        assert_eq!(
            (got.channel, got.direction),
            (want.channel, want.direction),
            "{want:?}"
        );
        if want.message.is_error_frame() {
            assert!(got.message.is_error_frame(), "{got:?}");
            continue;
        }
        let strip = |m: &CanMessage| m.clone().with_timestamp(None);
        assert_eq!(strip(&got.message), strip(&want.message));
    }
}

#[test]
#[ignore = "needs can-utils on PATH"]
fn we_read_log2asc_output() {
    let records = records();
    let path = write_log("log2asc.log", &records);
    let out = run(Command::new("log2asc")
        .arg("-I")
        .arg(&path)
        .args(["can0", "can1"]));
    let back: Vec<Record> = AscReader::new(out.stdout.as_slice())
        .collect::<canbus_log::Result<_>>()
        .unwrap_or_else(|e| panic!("{e}\n{}", String::from_utf8_lossy(&out.stdout)));
    same_frames(&back, &records);
    // log2asc dates the file with ctime(), to the second, in local time.
    let start = records[0].timestamp().unwrap();
    let read = back[0].timestamp().unwrap();
    assert!(
        read <= start && start - read < Duration::from_secs(1),
        "{read:?} vs {start:?}"
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "needs can-utils on PATH"]
fn asc2log_reads_our_asc() {
    let records = records();
    let path = std::env::temp_dir().join(format!("canbus-log-{}-ours.asc", std::process::id()));
    let mut w = AscWriter::new(std::fs::File::create(&path).unwrap());
    for r in &records {
        w.write(r).unwrap();
    }
    w.finish().unwrap();
    let out = run(Command::new("asc2log").arg("-I").arg(&path));
    let back: Vec<Record> = CandumpReader::new(out.stdout.as_slice())
        .collect::<canbus_log::Result<_>>()
        .unwrap_or_else(|e| panic!("{e}\n{}", String::from_utf8_lossy(&out.stdout)));
    same_frames(&back, &records);
    std::fs::remove_file(path).unwrap();
}
