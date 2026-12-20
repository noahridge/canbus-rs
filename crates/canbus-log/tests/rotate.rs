//! Splitting recordings into files with `RotatingWriter`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use canbus_core::{CanMessage, StandardId};
use canbus_log::{LogReader, LogWriter, Record, RotatingWriter, TimeZone, WriteOptions, open};

const T0: Duration = Duration::from_secs(1_766_181_933); // 2025-12-19 22:05:33 UTC

/// `n` frames, `gap` apart.
fn records(n: u16, gap: Duration) -> Vec<Record> {
    (0..n)
        .map(|i| {
            let msg = CanMessage::new(StandardId::new(i % 0x800).unwrap(), &i.to_le_bytes())
                .unwrap()
                .with_timestamp(Some(T0 + gap * u32::from(i)));
            Record::new(0, msg)
        })
        .collect()
}

/// A fresh directory for one test's files.
fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("canbus-log-rotate-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write(mut w: RotatingWriter, records: &[Record]) -> Vec<PathBuf> {
    for r in records {
        w.write(r).unwrap();
    }
    w.finish().unwrap();
    assert!(matches!(
        w.write(&records[0]),
        Err(canbus_log::Error::Finished)
    ));
    w.files().to_vec()
}

fn read(path: &Path) -> Vec<Record> {
    let reader: Box<dyn LogReader + Send> = open(path).unwrap();
    reader.map(Result::unwrap).collect()
}

fn names(files: &[PathBuf]) -> Vec<String> {
    files
        .iter()
        .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn by_size() {
    let d = dir("size");
    let records = records(200, Duration::from_millis(1));
    let w = RotatingWriter::new(d.join("trace.log"), &WriteOptions::new())
        .unwrap()
        .max_size(1000);
    let files = write(w, &records);
    assert!(files.len() > 5, "{files:?}");
    assert_eq!(
        names(&files[..3]),
        ["trace_000.log", "trace_001.log", "trace_002.log"]
    );
    let mut all = Vec::new();
    for f in &files {
        let size = std::fs::metadata(f).unwrap().len();
        // At most one line past the limit.
        assert!(size < 1000 + 64, "{} is {size} bytes", f.display());
        all.extend(read(f));
    }
    assert_eq!(all, records);
}

#[test]
fn by_time_with_dated_names() {
    let d = dir("time");
    let records = records(30, Duration::from_secs(1));
    let options = WriteOptions::new().time_zone(TimeZone::Utc);
    let w = RotatingWriter::new(d.join("trace-{time}.asc"), &options)
        .unwrap()
        .max_duration(Duration::from_secs(10));
    let files = write(w, &records);
    assert_eq!(
        names(&files),
        [
            "trace-20251219-220533.asc",
            "trace-20251219-220543.asc",
            "trace-20251219-220553.asc"
        ]
    );
    for (i, f) in files.iter().enumerate() {
        let back: Vec<Record> =
            canbus_log::open_with(f, &canbus_log::ReadOptions::new().time_zone(TimeZone::Utc))
                .unwrap()
                .map(Result::unwrap)
                .collect();
        assert_eq!(back, records[i * 10..(i + 1) * 10]);
    }
}

#[test]
fn same_second_names_are_told_apart() {
    let d = dir("clash");
    let records = records(3, Duration::from_millis(1));
    let w = RotatingWriter::new(
        d.join("t-{time}.log"),
        &WriteOptions::new().time_zone(TimeZone::Utc),
    )
    .unwrap()
    .max_size(1);
    let files = write(w, &records);
    assert_eq!(
        names(&files),
        [
            "t-20251219-220533.log",
            "t-20251219-220533-1.log",
            "t-20251219-220533-2.log"
        ]
    );
}

#[test]
fn numbered_pattern_and_no_limits() {
    let d = dir("plain");
    let records = records(50, Duration::from_millis(1));
    let w = RotatingWriter::new(d.join("part{n}.log"), &WriteOptions::new()).unwrap();
    let files = write(w, &records);
    assert_eq!(names(&files), ["part000.log"]);
    assert_eq!(read(&files[0]), records);
    assert!(matches!(
        RotatingWriter::new(d.join("x.txt"), &WriteOptions::new()),
        Err(canbus_log::Error::UnknownFormat(_))
    ));
}

#[test]
fn existing_files_are_never_replaced() {
    // As when a recording is started again with the same pattern.
    let d = dir("existing");
    let first = records(20, Duration::from_millis(1));
    let second = records(30, Duration::from_millis(1));
    let pattern = d.join("run{n}.log");

    let files = write(
        RotatingWriter::new(&pattern, &WriteOptions::new()).unwrap(),
        &first,
    );
    assert_eq!(names(&files), ["run000.log"]);
    // A file squatting on the second run's next fallback name is kept too.
    std::fs::write(d.join("run000-1.log"), "keep me").unwrap();

    let files = write(
        RotatingWriter::new(&pattern, &WriteOptions::new()).unwrap(),
        &second,
    );
    assert_eq!(names(&files), ["run000-2.log"]);
    assert_eq!(read(&d.join("run000.log")), first);
    assert_eq!(
        std::fs::read_to_string(d.join("run000-1.log")).unwrap(),
        "keep me"
    );
    assert_eq!(read(&files[0]), second);
}
