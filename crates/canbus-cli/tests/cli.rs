//! The tool's commands, run in this process against virtual buses.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use canbus::logs::{self, Direction, LogWriter, ReadOptions, Record, TimeZone, WriteOptions};
use canbus::{Brs, Bus, BusConfig, CanBus, CanMessage, ExtendedId, MessageFlags, StandardId};

const T: Option<Duration> = Some(Duration::from_secs(2));

fn run(args: &[&str]) -> (canbus_cli::Result, String) {
    run_until(args, &Arc::new(AtomicBool::new(false)))
}

/// Run with a stop flag, as Ctrl-C sets it in the binary.
fn run_until(args: &[&str], stop: &Arc<AtomicBool>) -> (canbus_cli::Result, String) {
    let mut out = Vec::new();
    let args = std::iter::once("canbus").chain(args.iter().copied());
    let res = canbus_cli::run(args, &mut out, stop);
    (res, String::from_utf8(out).unwrap())
}

/// Run in a thread, for commands that wait for frames.
fn spawn(args: &[&str]) -> thread::JoinHandle<(canbus_cli::Result, String)> {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    thread::spawn(move || run(&args.iter().map(String::as_str).collect::<Vec<_>>()))
}

/// Send `frames` over and over (the command may not be listening yet)
/// until `cmd` finishes.
fn feed<R>(channel: &str, frames: &[CanMessage], cmd: thread::JoinHandle<R>) -> R {
    let mut bus = Bus::open(&BusConfig::new("virtual", channel).fd(2_000_000)).unwrap();
    let start = Instant::now();
    while !cmd.is_finished() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "command didn't finish"
        );
        for f in frames {
            bus.send(f, T).unwrap();
        }
        thread::sleep(Duration::from_millis(20));
    }
    cmd.join().unwrap()
}

fn std(id: u16, data: &[u8]) -> CanMessage {
    CanMessage::new(StandardId::new(id).unwrap(), data).unwrap()
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("canbus-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn read(path: &PathBuf) -> Vec<Record> {
    logs::open_with(path, &ReadOptions::new().time_zone(TimeZone::Utc))
        .unwrap()
        .collect::<logs::Result<_>>()
        .unwrap()
}

#[test]
fn list_shows_the_interfaces() {
    let (res, out) = run(&["list"]);
    res.unwrap();
    assert!(out.contains("virtual"), "{out}");
}

#[test]
fn send_sends_frames() {
    let mut rx = Bus::open(&BusConfig::new("virtual", "cli-send").fd(2_000_000)).unwrap();
    let (res, _) = run(&[
        "send",
        "virtual:cli-send",
        "123#DEADBEEF",
        "12345678#R",
        "456##1000102030405060708090A0B",
        "-n",
        "2",
        "-D",
        "2M",
    ]);
    res.unwrap();
    let got: Vec<CanMessage> = (0..6).map(|_| rx.recv(T).unwrap().unwrap()).collect();
    for round in got.chunks(3) {
        assert_eq!(
            (round[0].id(), round[0].data()),
            (0x123, &[0xDE, 0xAD, 0xBE, 0xEF][..])
        );
        assert!(round[1].is_extended() && round[1].is_remote());
        assert_eq!(round[2].data().len(), 12);
        assert!(
            round[2]
                .flags()
                .contains(MessageFlags::FD | MessageFlags::BRS)
        );
    }
    assert!(rx.recv(Some(Duration::from_millis(50))).unwrap().is_none());
}

#[test]
fn send_reports_bad_input() {
    let (res, _) = run(&["send", "virtual:cli-bad", "123#XYZ"]);
    assert!(res.unwrap_err().to_string().contains("123#XYZ"));
    let (res, _) = run(&["send", "can0", "123#00"]);
    assert!(res.unwrap_err().to_string().contains("INTERFACE:CHANNEL"));
    // An FD frame on a classic bus.
    let (res, _) = run(&["send", "virtual:cli-bad", "123##0112233"]);
    assert!(res.is_err());
    let (res, _) = run(&["send", "nosuch:0", "123#00"]);
    assert!(res.unwrap_err().to_string().contains("nosuch"));
    let (res, _) = run(&["frobnicate"]);
    assert!(res.unwrap_err().downcast_ref::<clap::Error>().is_some());
}

#[test]
fn dump_prints_filtered_frames() {
    let cmd = spawn(&[
        "dump",
        "virtual:cli-dump,123:7FF",
        "-n",
        "3",
        "-x",
        "-D",
        "2M",
    ]);
    let fd = CanMessage::new_fd(StandardId::new(0x123).unwrap(), &[0xAA; 12], Brs::On).unwrap();
    let (res, out) = feed(
        "cli-dump",
        &[std(0x100, &[1]), std(0x123, &[1, 2]), fd],
        cmd,
    );
    res.unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    for line in &lines {
        assert!(
            line == &"  cli-dump  RX - -  123   [2]  01 02"
                || line == &"  cli-dump  RX B -  123  [12]  AA AA AA AA AA AA AA AA AA AA AA AA",
            "{line:?}"
        );
    }
}

#[test]
fn dump_writes_the_candump_log_format() {
    let cmd = spawn(&["dump", "virtual:cli-dump-log", "-L", "-n", "2"]);
    let ext = CanMessage::new(ExtendedId::new(0x1ABC_DEF0).unwrap(), &[9]).unwrap();
    let (res, out) = feed("cli-dump-log", &[ext], cmd);
    res.unwrap();
    // The output reads back as a log.
    let records: Vec<Record> = logs::reader(
        logs::Format::Candump,
        std::io::Cursor::new(out.clone().into_bytes()),
        &ReadOptions::new(),
    )
    .collect::<logs::Result<_>>()
    .unwrap();
    assert_eq!(records.len(), 2, "{out}");
    assert!(
        out.lines()
            .all(|l| l.ends_with(" cli-dump-log 1ABCDEF0#09")),
        "{out}"
    );
    assert_eq!(records[0].message.id(), 0x1ABC_DEF0);
}

#[test]
fn dump_stops_after_a_quiet_spell() {
    let start = Instant::now();
    let (res, out) = run(&["dump", "virtual:cli-quiet", "-T", "200ms"]);
    res.unwrap();
    assert!(out.is_empty());
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn record_writes_every_format() {
    for ext in ["log", "asc", "blf", "trc"] {
        let path = temp(&format!("record.{ext}"));
        let channel = format!("cli-record-{ext}");
        let cmd = spawn(&[
            "record",
            &format!("virtual:{channel}"),
            "-o",
            path.to_str().unwrap(),
            "-n",
            "4",
            "--time-zone",
            "utc",
        ]);
        let (res, _) = feed(&channel, &[std(0x321, &[1, 2, 3])], cmd);
        res.unwrap();
        let records = read(&path);
        assert_eq!(records.len(), 4, "{ext}");
        for r in &records {
            assert_eq!((r.message.id(), r.message.data()), (0x321, &[1, 2, 3][..]));
            assert_eq!((r.channel, r.direction), (0, Direction::Rx));
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn record_rotates_files() {
    let dir = temp("rotate");
    std::fs::create_dir_all(&dir).unwrap();
    let pattern = dir.join("trace_{n}.log");
    let cmd = spawn(&[
        "record",
        "virtual:cli-rotate",
        "-o",
        pattern.to_str().unwrap(),
        "--max-size",
        "200",
        "-n",
        "20",
    ]);
    let (res, _) = feed("cli-rotate", &[std(0x10, &[0; 8])], cmd);
    res.unwrap();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    assert!(files.len() > 1, "{files:?}");
    let total: usize = files.iter().map(|f| read(f).len()).sum();
    assert_eq!(total, 20);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn record_stops_after_its_duration() {
    let path = temp("duration.log");
    let start = Instant::now();
    let (res, _) = run(&[
        "record",
        "virtual:cli-duration",
        "-o",
        path.to_str().unwrap(),
        "-d",
        "300ms",
    ]);
    res.unwrap();
    assert!(start.elapsed() >= Duration::from_millis(300));
    assert!(read(&path).is_empty());
    std::fs::remove_file(path).unwrap();
}

/// A log with three frames on channel 0 and one on channel 1, 10 ms apart.
fn write_log(name: &str) -> PathBuf {
    let path = temp(name);
    let mut w = logs::create(&path, &WriteOptions::new().channel_names(["a", "b"])).unwrap();
    let t0 = Duration::from_secs(1_766_181_933);
    for (i, (channel, id)) in [(0, 0x1), (1, 0x2), (0, 0x3), (0, 0x4)]
        .into_iter()
        .enumerate()
    {
        let at = t0 + Duration::from_millis(10 * i as u64);
        w.write(&Record {
            message: std(id, &[i as u8]).with_timestamp(Some(at)),
            channel,
            direction: Direction::Rx,
        })
        .unwrap();
    }
    w.finish().unwrap();
    path
}

#[test]
fn play_replays_a_log() {
    let path = write_log("play.log");
    let mut rx = Bus::open(&BusConfig::new("virtual", "cli-play")).unwrap();
    let file = path.to_str().unwrap();
    // One bus for a log with two channels: refused, and nothing is sent.
    let (res, _) = run(&["play", file, "virtual:cli-play"]);
    let err = res.unwrap_err().to_string();
    assert!(
        err.contains("2 channels") && err.contains("--merge"),
        "{err}"
    );
    assert_eq!(rx.recv(Some(Duration::ZERO)).unwrap(), None);
    let (res, _) = run(&["play", file, "virtual:cli-play", "--merge", "--loop", "2"]);
    res.unwrap();
    // --merge: every channel goes to the one bus.
    let ids: Vec<u32> = (0..8).map(|_| rx.recv(T).unwrap().unwrap().id()).collect();
    assert_eq!(ids, [1, 2, 3, 4, 1, 2, 3, 4]);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn play_routes_channels_to_buses() {
    let path = write_log("route.log");
    let mut a = Bus::open(&BusConfig::new("virtual", "cli-route-a")).unwrap();
    let mut b = Bus::open(&BusConfig::new("virtual", "cli-route-b")).unwrap();
    let (res, _) = run(&[
        "play",
        path.to_str().unwrap(),
        "virtual:cli-route-a",
        "virtual:cli-route-b",
        "-s",
        "max",
    ]);
    res.unwrap();
    let ids: Vec<u32> = (0..3).map(|_| a.recv(T).unwrap().unwrap().id()).collect();
    assert_eq!(ids, [1, 3, 4]);
    assert_eq!(b.recv(T).unwrap().unwrap().id(), 2);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn play_routes_channels_by_name() {
    // Channel 0 is named after the second bus: names win over order.
    let path = temp("by-name.log");
    let mut w = logs::create(
        &path,
        &WriteOptions::new().channel_names(["cli-name-b", "cli-name-a"]),
    )
    .unwrap();
    for (channel, id) in [(0, 0xB), (1, 0xA)] {
        w.write(&Record::new(
            channel,
            std(id, &[]).with_timestamp(Some(Duration::from_secs(1))),
        ))
        .unwrap();
    }
    w.finish().unwrap();
    let mut a = Bus::open(&BusConfig::new("virtual", "cli-name-a")).unwrap();
    let mut b = Bus::open(&BusConfig::new("virtual", "cli-name-b")).unwrap();
    let (res, _) = run(&[
        "play",
        path.to_str().unwrap(),
        "virtual:cli-name-a",
        "virtual:cli-name-b",
    ]);
    res.unwrap();
    assert_eq!(a.recv(T).unwrap().unwrap().id(), 0xA);
    assert_eq!(b.recv(T).unwrap().unwrap().id(), 0xB);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn play_skips_what_it_cant_read() {
    // A CAN XL frame (always skipped) and a bad line (skipped with -k).
    let path = temp("unreadable.log");
    std::fs::write(
        &path,
        "(1.000000) can0 123#00\n\
         (1.001000) can0 00123#11:22:12345678#00\n\
         (1.002000) can0 XYZ#00\n\
         (1.003000) can0 124#01\n",
    )
    .unwrap();
    let mut rx = Bus::open(&BusConfig::new("virtual", "cli-unreadable")).unwrap();
    let file = path.to_str().unwrap();
    let (res, _) = run(&["play", file, "virtual:cli-unreadable"]);
    let err = res.unwrap_err().to_string();
    assert!(err.contains("XYZ"), "{err}");
    assert_eq!(rx.recv(T).unwrap().unwrap().id(), 0x123);
    let (res, _) = run(&["play", file, "virtual:cli-unreadable", "-k"]);
    res.unwrap();
    let ids: Vec<u32> = (0..2).map(|_| rx.recv(T).unwrap().unwrap().id()).collect();
    assert_eq!(ids, [0x123, 0x124]);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn play_stops_during_a_long_pause() {
    // Two frames an hour apart; stopping must not wait for the second.
    let path = temp("pause.log");
    std::fs::write(&path, "(1.000000) can0 123#00\n(3601.000000) can0 124#00\n").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let setter = {
        let stop = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Relaxed);
        })
    };
    let start = Instant::now();
    let (res, _) = run_until(
        &[
            "play",
            path.to_str().unwrap(),
            "virtual:cli-pause",
            "--loop",
            "0",
        ],
        &stop,
    );
    res.unwrap();
    setter.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn convert_between_formats() {
    let log = write_log("convert.log");
    let want = read(&log);
    let mut previous = log.clone();
    for ext in ["blf", "asc", "trc", "log"] {
        let out = temp(&format!("convert-out.{ext}"));
        let (res, _) = run(&[
            "convert",
            previous.to_str().unwrap(),
            out.to_str().unwrap(),
            "--in-zone",
            "utc",
            "--out-zone",
            "utc",
        ]);
        res.unwrap();
        assert_eq!(read(&out), want, "{ext}");
        previous = out;
    }
    // Converting candump to candump keeps the channel names.
    let named = temp("convert-named.log");
    run(&["convert", log.to_str().unwrap(), named.to_str().unwrap()])
        .0
        .unwrap();
    let text = std::fs::read_to_string(&named).unwrap();
    assert!(text.contains(" b 002#01"), "{text}");
    let (res, _) = run(&["convert", log.to_str().unwrap(), log.to_str().unwrap()]);
    assert!(res.unwrap_err().to_string().contains("same file"));
}

#[test]
fn convert_keeps_going_past_bad_lines() {
    let path = temp("bad.log");
    std::fs::write(
        &path,
        "(1766181933.000000) can0 123#01\nnonsense\n(1766181934.000000) can0 124#02\n",
    )
    .unwrap();
    let out = temp("bad-out.asc");
    let (res, _) = run(&["convert", path.to_str().unwrap(), out.to_str().unwrap()]);
    assert!(res.unwrap_err().to_string().contains("line 2"));
    let (res, _) = run(&[
        "convert",
        path.to_str().unwrap(),
        out.to_str().unwrap(),
        "-k",
    ]);
    res.unwrap();
    assert_eq!(read(&out).len(), 2);
}

/// `-k` skips bad records, not the rest of a file that can't be read.
/// (Opening a directory works on Unix, and reading it fails.)
#[cfg(unix)]
#[test]
fn an_unreadable_file_is_an_error_even_with_keep_going() {
    for ext in ["log", "asc", "blf", "trc"] {
        let dir = temp(&format!("directory.{ext}"));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.to_str().unwrap();
        let output = temp(&format!("directory-{ext}-out.asc"));

        let (res, _) = run(&["convert", "-k", input, output.to_str().unwrap()]);
        let err = res.expect_err("convert").to_string();
        assert!(err.contains(input) && err.contains("I/O"), "{err}");

        let (res, _) = run(&["play", "-k", input, "virtual:cli-directory"]);
        let err = res.expect_err("play").to_string();
        assert!(err.contains(input) && err.contains("I/O"), "{err}");
    }
}

/// A multi-byte UTF-8 offset must produce a clap error on every time-zone
/// option, never a panic from slicing in the middle of a character.
#[test]
fn malformed_time_zones_are_reported_not_panics() {
    const BAD: &str = "+a€";
    const WANT: &str = "expected local, utc or an offset such as +02:00";
    for args in [
        &["convert", "in.log", "out.asc", "--in-zone", BAD][..],
        &["convert", "in.log", "out.asc", "--out-zone", BAD][..],
        &[
            "record",
            "virtual:cli-bad-zone",
            "-o",
            "bad-zone.log",
            "--time-zone",
            BAD,
        ][..],
    ] {
        let (res, _) = run(args);
        let err = res.expect_err("malformed time zone").to_string();
        assert!(err.contains(WANT), "{err}");
    }
}
