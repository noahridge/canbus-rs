//! Kvaser kvlclib reading the files we write: each test converts one of
//! our files with kvlclib and reads its output back. Ignored by default;
//! needs Kvaser CANlib and a Python with Kvaser's `canlib` package, named
//! by `CANBUS_PYTHON` (default `python3`):
//!
//! ```sh
//! pip install canlib
//! cargo test -p canbus-log --test kvlclib -- --ignored --test-threads=1
//! ```
//!
//! One test at a time: two kvlclib conversions running at once sometimes
//! lose events.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use canbus_core::MessageFlags;
use canbus_log::{LogWriter, create, open};
use common::{Expected, actual, check, frames, temp_path};

fn python() -> String {
    std::env::var("CANBUS_PYTHON").unwrap_or_else(|_| "python3".into())
}

/// Convert `src` to `dst` with kvlclib; formats are kvlclib's names.
fn kvlc(src: &Path, src_format: &str, dst: &Path, dst_format: &str) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/python/kvlc_convert.py");
    let out = Command::new(python())
        .arg(script)
        .arg(src)
        .arg(src_format)
        .arg(dst)
        .arg(dst_format)
        .output()
        .unwrap_or_else(|e| panic!("run {} (set CANBUS_PYTHON): {e}", python()));
    assert!(
        out.status.success(),
        "kvlclib failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Write `frames` to `name` with our writer, in local time (as kvlclib
/// reads it).
fn write(name: &str, frames: &[Expected]) -> PathBuf {
    let path = temp_path(name);
    let mut w = create(&path, &Default::default()).unwrap();
    for f in frames {
        w.write(&f.record()).unwrap();
    }
    w.finish().unwrap();
    path
}

/// Times relative to the first frame: kvlclib's ASC writer dates its
/// header when it converts, not when the recording started.
fn relative(mut frames: Vec<Expected>) -> Vec<Expected> {
    let t0 = frames.first().map(|f| f.at).unwrap_or_default();
    for f in &mut frames {
        f.at -= t0;
    }
    frames
}

fn read(path: &Path) -> Vec<Expected> {
    open(path).unwrap().map(|r| actual(&r.unwrap())).collect()
}

#[test]
#[ignore = "needs Kvaser kvlclib"]
fn kvlclib_reads_our_asc() {
    // Classic data and remote frames only. kvlclib's ASC reader reads
    // `CANFD` lines (ours, python-can's and can-utils' alike) as classic
    // frames and then drops the lines after them, and it refuses
    // `ErrorFrame` lines, even in files kvlclib wrote.
    let classic: Vec<Expected> = frames()
        .into_iter()
        .filter(|f| {
            !f.flags
                .intersects(MessageFlags::FD | MessageFlags::ERROR_FRAME)
        })
        .collect();
    let ours = write("kvlc-in.asc", &classic);
    let theirs = temp_path("kvlc-out.asc");
    kvlc(&ours, "VECTOR_ASC", &theirs, "VECTOR_ASC");
    check("asc", &relative(read(&theirs)), &relative(classic));
    std::fs::remove_file(ours).unwrap();
    std::fs::remove_file(theirs).unwrap();
}

#[test]
#[ignore = "needs Kvaser kvlclib"]
fn kvlclib_reads_our_blf() {
    let ours = write("kvlc-in.blf", &frames());
    let theirs = temp_path("kvlc-out.blf");
    kvlc(&ours, "VECTOR_BLF_FD", &theirs, "VECTOR_BLF_FD");
    // Relative times: kvlclib reads a BLF header's start time as UTC but
    // writes its own in local time, without milliseconds, so the absolute
    // times move by the UTC offset.
    check("blf", &relative(read(&theirs)), &relative(frames()));
    std::fs::remove_file(ours).unwrap();
    std::fs::remove_file(theirs).unwrap();
}
