//! The BLF reader must never panic, whatever the bytes.

#![no_main]

use canbus_log::{BlfReader, TimeZone};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Bounded: each item consumes input, but don't trust that here.
    for item in BlfReader::new(data).time_zone(TimeZone::Utc).take(100_000) {
        let _ = item;
    }
});
