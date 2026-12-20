//! The text readers (candump, ASC, TRC) must never panic, whatever the
//! bytes.

#![no_main]

use canbus_log::{AscReader, CandumpReader, TimeZone, TrcReader};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    for item in CandumpReader::new(data) {
        let _ = item;
    }
    for item in AscReader::new(data).time_zone(TimeZone::Utc) {
        let _ = item;
    }
    for item in AscReader::new(data).time_zone(TimeZone::Local) {
        let _ = item;
    }
    for item in TrcReader::new(data).time_zone(TimeZone::Utc) {
        let _ = item;
    }
    for item in TrcReader::new(data).time_zone(TimeZone::Local) {
        let _ = item;
    }
});
