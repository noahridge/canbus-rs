//! The frames of `tests/data/generate.py`, shared by the tests that
//! compare with other tools.

#![allow(dead_code)]

use std::time::Duration;

use canbus_core::{CanMessage, MessageFlags};
use canbus_log::{Direction, Record};

/// 2025-12-19 22:05:33 UTC.
pub const T0: Duration = Duration::from_secs(1_766_181_933);

/// One frame as a reader should give it back: time, channel, direction,
/// ID, flags, data and length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub at: Duration,
    pub channel: u16,
    pub direction: Direction,
    pub id: u32,
    pub flags: MessageFlags,
    pub data: Vec<u8>,
    pub len: usize,
}

impl Expected {
    pub fn record(&self) -> Record {
        Record {
            message: CanMessage::from_raw(
                self.id,
                &self.data,
                self.len as u8,
                self.flags,
                Some(self.at),
            )
            .unwrap(),
            channel: self.channel,
            direction: self.direction,
        }
    }
}

/// `generate.py`'s `FRAMES`.
pub fn frames() -> Vec<Expected> {
    use Direction::{Rx, Tx};
    use MessageFlags as F;
    let e = |ms: u64, channel, direction, id, flags, data: Vec<u8>| {
        let len = data.len();
        Expected {
            at: T0 + Duration::from_millis(ms),
            channel,
            direction,
            id,
            flags,
            data,
            len,
        }
    };
    let mut remote = e(3, 0, Rx, 0x7FF, F::STD | F::RTR, vec![]);
    remote.len = 4;
    vec![
        e(1, 0, Rx, 0x123, F::STD, vec![0xDE, 0xAD, 0xBE, 0xEF]),
        e(2, 1, Tx, 0x1ABC_DEF0, F::EXT, vec![1, 2, 3]),
        remote,
        e(4, 0, Rx, 0x456, F::STD | F::FD | F::BRS, (0..12).collect()),
        e(
            5,
            0,
            Tx,
            0x123_4567,
            F::EXT | F::FD | F::ESI,
            (0..64u32).map(|i| (i * 3) as u8).collect(),
        ),
        e(6, 0, Rx, 0, F::STD, vec![]),
        e(7, 0, Rx, 0, F::ERROR_FRAME, vec![]),
        e(
            1500,
            1,
            Rx,
            0x7FF,
            F::STD,
            vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
        ),
    ]
}

pub fn actual(r: &Record) -> Expected {
    let m: &CanMessage = &r.message;
    Expected {
        at: r.timestamp().expect("readers always set a timestamp"),
        channel: r.channel,
        direction: r.direction,
        id: m.id(),
        flags: m.flags(),
        data: m.data().to_vec(),
        len: m.len(),
    }
}

pub fn check(name: &str, got: &[Expected], want: &[Expected]) {
    assert_eq!(got.len(), want.len(), "{name}: {got:#?}");
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert_eq!(g, w, "{name}, frame {i}");
    }
}

/// A path in the temporary directory unique to this test run.
pub fn temp_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("canbus-log-{}-{name}", std::process::id()))
}
