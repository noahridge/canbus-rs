//! The `canbus` binary against Linux SocketCAN and can-utils, on the
//! classic `vcan1` interface CI sets up:
//!
//! ```sh
//! sudo ip link add dev vcan1 type vcan && sudo ip link set vcan1 up
//! cargo test -p canbus-cli --test socketcan -- --ignored --test-threads=1
//! ```
//!
//! `candump` and `cansend` must be on `PATH`.

#![cfg(target_os = "linux")]

use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_canbus");

fn start(program: &str, args: &[&str]) -> Child {
    let child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("{program}: {e}"));
    // Let it open the interface before anything is sent.
    thread::sleep(Duration::from_millis(500));
    child
}

fn finish(child: Child) -> String {
    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(status.success(), "{status}: {stderr}");
    String::from_utf8(stdout).unwrap()
}

fn run(program: &str, args: &[&str]) {
    finish(start(program, args));
}

/// The interfaces and frames of candump log lines, without timestamps or
/// the ` R`/` T` direction markers.
fn frames(log: &str) -> Vec<String> {
    log.lines()
        .map(|l| {
            l.split_whitespace()
                .skip(1)
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

#[test]
#[ignore = "needs vcan1 and can-utils"]
fn candump_sees_what_we_send() {
    let dump = start("candump", &["-L", "-n", "3", "-T", "5000", "vcan1"]);
    run(
        BIN,
        &[
            "send",
            "socketcan:vcan1",
            "123#DEADBEEF",
            "12345678#R",
            "7FF#",
        ],
    );
    assert_eq!(
        frames(&finish(dump)),
        ["vcan1 123#DEADBEEF", "vcan1 12345678#R", "vcan1 7FF#"]
    );
}

#[test]
#[ignore = "needs vcan1 and can-utils"]
fn we_dump_what_cansend_sends() {
    let dump = start(
        BIN,
        &["dump", "socketcan:vcan1", "-L", "-n", "2", "-T", "5s"],
    );
    run("cansend", &["vcan1", "123#11.22.33"]);
    run("cansend", &["vcan1", "1ABCDEF0#R2"]);
    assert_eq!(
        frames(&finish(dump)),
        ["vcan1 123#112233", "vcan1 1ABCDEF0#R2"]
    );
}

#[test]
#[ignore = "needs vcan1 and can-utils"]
fn candump_sees_our_replay_and_we_record_it() {
    let dir = std::env::temp_dir().join(format!("canbus-cli-vcan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("in.log");
    std::fs::write(
        &log,
        "(1766181933.000000) can0 100#01\n(1766181933.010000) can0 200#0202\n(1766181933.020000) can0 300#R\n",
    )
    .unwrap();
    let recorded = dir.join("out.blf");
    let dump = start("candump", &["-L", "-n", "3", "-T", "5000", "vcan1"]);
    let record = start(
        BIN,
        &[
            "record",
            "socketcan:vcan1",
            "-o",
            recorded.to_str().unwrap(),
            "-n",
            "3",
        ],
    );
    run(BIN, &["play", log.to_str().unwrap(), "socketcan:vcan1"]);
    let want = ["vcan1 100#01", "vcan1 200#0202", "vcan1 300#R"];
    assert_eq!(frames(&finish(dump)), want);
    finish(record);
    // Our recording, converted back to candump, matches too (BLF numbers
    // channels, so the name is the default `can0`).
    let back = dir.join("back.log");
    run(
        BIN,
        &[
            "convert",
            recorded.to_str().unwrap(),
            back.to_str().unwrap(),
        ],
    );
    let text = std::fs::read_to_string(&back).unwrap();
    assert_eq!(frames(&text), want.map(|f| f.replace("vcan1", "can0")));
    std::fs::remove_dir_all(dir).unwrap();
}
