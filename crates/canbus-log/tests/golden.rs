//! Reading files written by other tools: python-can, Kvaser kvlclib. The
//! files and the script that writes them are in `tests/data`; every file
//! holds the frames in `common::frames`.

mod common;

use std::path::PathBuf;

use canbus_core::MessageFlags;
use canbus_log::{ReadOptions, TimeZone, open_with};
use common::{Expected, actual, check, frames};

fn read(name: &str, zone: TimeZone) -> Vec<Expected> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name);
    open_with(&path, &ReadOptions::new().time_zone(zone))
        .unwrap()
        .map(|r| actual(&r.unwrap_or_else(|e| panic!("{name}: {e}"))))
        .collect()
}

#[test]
fn python_can_asc() {
    check(
        "python-can.asc",
        &read("python-can.asc", TimeZone::Utc),
        &frames(),
    );
}

#[test]
fn kvlclib_asc() {
    // kvlclib's ASC writer is classic CAN only: it cuts FD frames to 8
    // bytes. The file was written at UTC-7.
    let mut want = frames();
    for f in &mut want {
        if f.flags.contains(MessageFlags::FD) {
            f.flags -= MessageFlags::FD | MessageFlags::BRS | MessageFlags::ESI;
            f.data.truncate(8);
            f.len = 8;
        }
    }
    check(
        "kvlclib.asc",
        &read("kvlclib.asc", TimeZone::Offset(-7 * 3600)),
        &want,
    );
}

#[test]
fn python_can_blf() {
    // python-can computes offsets with floats: they are off by up to a few
    // hundred nanoseconds, so compare to the microsecond.
    let got = micros(read("python-can.blf", TimeZone::Utc));
    check("python-can.blf", &got, &frames());
}

#[test]
fn kvlclib_blf() {
    // Written at UTC-7, like kvlclib.asc. kvlclib's BLF keeps CAN FD.
    check(
        "kvlclib.blf",
        &read("kvlclib.blf", TimeZone::Offset(-7 * 3600)),
        &frames(),
    );
}

/// Microsecond-rounded timestamps, for files python-can wrote with floats.
fn micros(mut v: Vec<Expected>) -> Vec<Expected> {
    for f in &mut v {
        f.at = std::time::Duration::from_micros(((f.at.as_nanos() + 500) / 1000) as u64);
    }
    v
}

#[test]
fn python_can_trc() {
    // python-can's TRC writer leaves out error frames.
    let mut want = frames();
    want.retain(|f| !f.flags.contains(MessageFlags::ERROR_FRAME));
    let got = micros(read("python-can.trc", TimeZone::Utc));
    check("python-can.trc", &got, &want);
}
