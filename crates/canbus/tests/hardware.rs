//! Hardware smoke tests, including [`Bus::split`]. Ignored by default; run on a machine with the
//! relevant driver installed:
//!
//! ```sh
//! # Kvaser virtual channels 0 and 1 (installed with the Kvaser driver):
//! cargo test -p canbus --test hardware kvaser -- --ignored --test-threads=1
//! # Two PCAN-USB channels wired together (defaults PCAN_USBBUS1/2):
//! CANBUS_PCAN_A=PCAN_USBBUS1 CANBUS_PCAN_B=PCAN_USBBUS2 \
//!     cargo test -p canbus --test hardware pcan -- --ignored --test-threads=1
//! ```

mod common;

use std::thread;
use std::time::Duration;

use canbus::{
    Brs, Bus, BusConfig, CanBus, CanMessage, CanTx, Error, Filter, MessageFlags, StandardId,
};

const T: Option<Duration> = Some(Duration::from_secs(2));

fn exchange(a: BusConfig, b: BusConfig) {
    let mut a = Bus::open(&a).expect("open first channel");
    let mut b = Bus::open(&b).expect("open second channel");
    let fd = a.capabilities().fd && b.capabilities().fd;

    let classic = CanMessage::new(StandardId::new(0x123).unwrap(), &[1, 2, 3, 4]).unwrap();
    a.send(&classic, T).unwrap();
    let rx = b.recv(T).unwrap().expect("classic frame arrives");
    assert_eq!((rx.id(), rx.data()), (0x123, &[1u8, 2, 3, 4][..]));
    assert!(rx.timestamp().is_some());

    if fd {
        let payload: Vec<u8> = (0..64).collect();
        let msg = CanMessage::new_fd(StandardId::new(0x456).unwrap(), &payload, Brs::On).unwrap();
        a.send(&msg, T).unwrap();
        let rx = b.recv(T).unwrap().expect("FD frame arrives");
        assert!(rx.is_fd());
        assert_eq!(rx.len(), 64, "FD length must be reported in bytes");
        assert_eq!(rx.data(), &payload[..]);
    }

    // Open on this thread, use on another: the CanBus Send contract.
    let worker = thread::spawn(move || {
        let reply = CanMessage::new(StandardId::new(0x321).unwrap(), &[9]).unwrap();
        b.send(&reply, T).unwrap();
        b
    });
    let rx = a.recv(T).unwrap().expect("reply from worker thread");
    assert_eq!(rx.id(), 0x321);
    let b = worker.join().unwrap();

    split(a, b);
}

/// Split `a`; send from its tx half on one thread while its rx half
/// receives on another, with `b` echoing every frame back.
fn split(a: Bus, mut b: Bus) {
    const N: u32 = 100;
    let (mut tx, mut rx) = a.split().expect("split");

    let echo = thread::spawn(move || {
        for _ in 0..N {
            let msg = b.recv(T).unwrap().expect("b receives from the tx half");
            b.send(&msg, T).unwrap();
        }
    });
    let sender = thread::spawn(move || {
        for i in 0..N {
            let msg = CanMessage::new(StandardId::new(0x200).unwrap(), &i.to_le_bytes()).unwrap();
            tx.send(&msg, T).unwrap();
        }
        tx
    });
    for i in 0..N {
        let msg = rx.recv(T).unwrap().expect("echo arrives at the rx half");
        // Only b's echoes, in order: never the tx half's own frames.
        assert_eq!(msg.data(), &i.to_le_bytes(), "frame {i}");
        assert!(!msg.is_echo());
    }
    echo.join().unwrap();
    let mut tx = sender.join().unwrap();
    assert_eq!(rx.recv(Some(Duration::from_millis(200))).unwrap(), None);

    // Each half keeps working after the other is gone.
    tx.shutdown().unwrap();
    assert!(rx.status().is_ok());
}

/// `receive_own_messages` on `a`, with `b` on the bus to acknowledge the
/// frames. `split` says whether the backend can split a bus opened with it.
fn echoes(a: BusConfig, b: BusConfig, split: bool) {
    let mut b = Bus::open(&b).expect("open second channel");
    let mut plain = Bus::open(&a).expect("open first channel");
    common::check_no_echoes(&mut plain, &mut b);
    drop(plain);

    let mut bus = Bus::open(&a.receive_own_messages(true)).expect("open with echoes");
    common::check_echoes(&mut bus, &mut b);
    if split {
        common::check_split_echoes(bus, &mut b);
    } else {
        common::check_split_unsupported(bus, &mut b);
    }
}

#[test]
#[ignore = "needs the Kvaser driver with virtual channels"]
fn kvaser_virtual_channels() {
    let cfg = |ch| BusConfig::new("kvaser", ch).bitrate(500_000).fd(2_000_000);
    exchange(cfg("0"), cfg("1"));
}

#[test]
#[ignore = "needs the Kvaser driver with virtual channels"]
fn kvaser_echoes() {
    let cfg = |ch| BusConfig::new("kvaser", ch).bitrate(500_000);
    echoes(cfg("0"), cfg("1"), false);
}

#[test]
#[ignore = "needs the Kvaser driver with virtual channels"]
fn kvaser_unix_timestamps() {
    let cfg = |ch| BusConfig::new("kvaser", ch).bitrate(500_000);
    let mut peer = Bus::open(&cfg("1")).expect("open second channel");
    // Each CANlib handle's timer starts when it goes on bus; open the two
    // handles apart so unmapped timers would visibly disagree.
    thread::sleep(Duration::from_millis(300));
    let mut bus = Bus::open(&cfg("0").receive_own_messages(true)).expect("open with echoes");
    common::check_unix_timestamps(&mut bus, &mut peer);
}

#[test]
#[ignore = "needs the Kvaser driver with virtual channels"]
fn kvaser_overruns_are_reported() {
    let cfg = |ch| BusConfig::new("kvaser", ch).bitrate(1_000_000);
    let mut tx = Bus::open(&cfg("0")).expect("open first channel");
    let mut rx = Bus::open(&cfg("1")).expect("open second channel");
    // CANlib flags the first frame after the gap, whichever that is, so
    // filters must not hide the report.
    rx.set_filters(&[
        Filter::standard(StandardId::new(0x100).unwrap()),
        Filter::standard(StandardId::new(0x101).unwrap()),
    ])
    .unwrap();
    common::check_overrun(&mut tx, &mut rx, 30_000);
}

#[test]
#[ignore = "needs the Kvaser driver with virtual channels"]
fn kvaser_error_frames_cannot_be_sent() {
    let cfg = |ch| BusConfig::new("kvaser", ch).bitrate(500_000);
    let mut bus = Bus::open(&cfg("0")).expect("open first channel");
    let mut peer = Bus::open(&cfg("1")).expect("open second channel");
    let error = CanMessage::new_error(MessageFlags::ERR_STUFF);
    assert!(matches!(bus.send(&error, T), Err(Error::InvalidFrame(_))));
    assert_eq!(peer.recv(Some(Duration::from_millis(200))).unwrap(), None);
}

#[test]
#[ignore = "needs two connected PCAN channels"]
fn pcan_channels() {
    let a = std::env::var("CANBUS_PCAN_A").unwrap_or_else(|_| "PCAN_USBBUS1".into());
    let b = std::env::var("CANBUS_PCAN_B").unwrap_or_else(|_| "PCAN_USBBUS2".into());
    let cfg = |ch: String| BusConfig::new("pcan", ch).bitrate(500_000);
    exchange(cfg(a), cfg(b));
}

#[test]
#[ignore = "needs two connected PCAN channels"]
fn pcan_echoes() {
    let a = std::env::var("CANBUS_PCAN_A").unwrap_or_else(|_| "PCAN_USBBUS1".into());
    let b = std::env::var("CANBUS_PCAN_B").unwrap_or_else(|_| "PCAN_USBBUS2".into());
    let cfg = |ch: String| BusConfig::new("pcan", ch).bitrate(500_000);
    echoes(cfg(a), cfg(b), true);
}
