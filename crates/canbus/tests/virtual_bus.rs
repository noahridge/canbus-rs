//! End-to-end tests through the `Bus` facade on the virtual backend.

#![cfg(feature = "virtual")]

mod common;

use std::thread;
use std::time::{Duration, Instant};

use canbus::{
    Brs, Bus, BusConfig, BusStatus, CanBus, CanMessage, CanTx, Capabilities, Error, ExtendedId,
    Filter, FilterSupport, StandardId,
};

const T: Option<Duration> = Some(Duration::from_millis(500));

fn pair(channel: &str) -> (Bus, Bus) {
    let cfg = BusConfig::new("virtual", channel).bitrate(500_000);
    (Bus::open(&cfg).unwrap(), Bus::open(&cfg).unwrap())
}

fn sid(id: u16) -> StandardId {
    StandardId::new(id).unwrap()
}

fn std_frame(id: u16) -> CanMessage {
    CanMessage::new(StandardId::new(id).unwrap(), &[id as u8]).unwrap()
}

#[test]
fn open_by_name_and_exchange_frames() {
    let (mut a, mut b) = pair("it-exchange");
    assert_eq!(a.interface(), "virtual");
    assert_eq!(a.channel_info(), "it-exchange");

    a.send(&std_frame(0x42), None).unwrap();
    let rx = b.recv(T).unwrap().expect("frame arrives");
    assert_eq!(rx.id(), 0x42);
    assert_eq!(rx.data(), &[0x42]);
}

#[test]
fn unknown_interface_is_reported() {
    let err = Bus::open(&BusConfig::new("no-such-adapter", "0")).unwrap_err();
    assert_eq!(err, Error::UnknownInterface("no-such-adapter".into()));
}

#[test]
fn recv_timeout_returns_none() {
    let (mut a, _b) = pair("it-timeout");
    let start = Instant::now();
    assert_eq!(a.recv(Some(Duration::from_millis(50))).unwrap(), None);
    assert!(start.elapsed() >= Duration::from_millis(50));
    assert_eq!(a.recv(Some(Duration::ZERO)).unwrap(), None);
}

/// An application that polls with a zero timeout until `None` must empty the
/// queue, however many frames its filters reject.
#[test]
fn polling_with_filters_empties_the_queue() {
    let (mut tx, mut rx) = pair("it-poll-filters");
    rx.set_filters(&[Filter::standard(sid(0x100))]).unwrap();
    for _ in 0..3 {
        for i in 0..100 {
            tx.send(&std_frame(if i % 10 == 9 { 0x100 } else { 0x200 }), None)
                .unwrap();
        }
        let mut got = 0;
        while let Some(msg) = rx.recv(Some(Duration::ZERO)).unwrap() {
            assert_eq!(msg.id(), 0x100);
            got += 1;
        }
        assert_eq!(got, 10);
    }
}

/// The same with a timeout that runs out while unwanted frames are read.
#[test]
fn unwanted_frames_do_not_hide_a_wanted_one_behind_them() {
    let (mut tx, mut rx) = pair("it-late-filters");
    rx.set_filters(&[Filter::standard(sid(0x100))]).unwrap();
    for _ in 0..10_000 {
        tx.send(&std_frame(0x200), None).unwrap();
    }
    tx.send(&std_frame(0x100), None).unwrap();
    let got = rx.recv(Some(Duration::from_nanos(1))).unwrap();
    assert_eq!(got.expect("the wanted frame").id(), 0x100);
}

#[test]
fn a_flood_of_unwanted_frames_does_not_block_for_ever() {
    let (mut tx, mut rx) = pair("it-flood");
    rx.set_filters(&[Filter::standard(sid(0x100))]).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    thread::scope(|s| {
        for _ in 0..3 {
            let mut tx = Bus::open(&BusConfig::new("virtual", "it-flood")).unwrap();
            let stop = &stop;
            s.spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    tx.send(&std_frame(0x200), None).unwrap();
                }
            });
        }
        thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        assert_eq!(rx.recv(Some(Duration::ZERO)).unwrap(), None);
        let took = start.elapsed();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(took < Duration::from_secs(5), "{took:?}");
    });
    tx.send(&std_frame(0x100), None).unwrap();
}

#[test]
fn software_filters_drop_non_matching_frames() {
    let (mut tx, mut rx) = pair("it-filters");
    let support = rx
        .set_filters(&[
            Filter::standard(sid(0x100)),
            Filter::standard_range(sid(0x200)..=sid(0x20F)),
        ])
        .unwrap();
    // The facade guarantees matching frames whatever the backend does.
    assert_eq!(support, FilterSupport::Hardware);

    for id in [0x099, 0x100, 0x150, 0x205, 0x210] {
        tx.send(&std_frame(id), None).unwrap();
    }
    let ext = CanMessage::new(ExtendedId::new(0x100).unwrap(), &[]).unwrap();
    tx.send(&ext, None).unwrap();

    let mut got = Vec::new();
    while let Some(msg) = rx.recv(Some(Duration::from_millis(100))).unwrap() {
        got.push(msg.id());
    }
    assert_eq!(got, vec![0x100, 0x205]);

    // Clearing the filters lets everything through again.
    rx.set_filters(&[]).unwrap();
    tx.send(&std_frame(0x099), None).unwrap();
    assert_eq!(rx.recv(T).unwrap().unwrap().id(), 0x099);
}

#[test]
fn fd_frames_need_an_fd_bus() {
    let fd_frame = CanMessage::new_fd(StandardId::new(0x1).unwrap(), &[7; 48], Brs::On).unwrap();

    let (mut classic, _) = pair("it-fd-classic");
    assert!(matches!(
        classic.send(&fd_frame, None),
        Err(Error::InvalidFrame(_))
    ));

    let cfg = BusConfig::new("virtual", "it-fd")
        .bitrate(500_000)
        .fd(2_000_000);
    let mut a = Bus::open(&cfg).unwrap();
    let mut b = Bus::open(&cfg).unwrap();
    assert!(a.capabilities().fd);
    a.send(&fd_frame, None).unwrap();
    let rx = b.recv(T).unwrap().unwrap();
    assert!(rx.is_fd());
    assert_eq!(rx.len(), 48);
    assert_eq!(rx.dlc(), 14);
}

#[test]
fn bus_can_move_to_another_thread() {
    let (mut a, b) = pair("it-thread");
    let handle = thread::spawn(move || {
        let mut b = b;
        b.recv(Some(Duration::from_secs(2)))
            .unwrap()
            .map(|m| m.id())
    });
    // Give the receiver a moment to start waiting; the frame is queued
    // either way.
    thread::sleep(Duration::from_millis(20));
    a.send(&std_frame(0x7), None).unwrap();
    assert_eq!(handle.join().unwrap(), Some(0x7));
}

#[test]
fn boxed_backend_and_third_party_open_paths() {
    let cfg = BusConfig::new("ignored-by-open-with", "it-open-with");
    let mut a = Bus::open_with(&canbus::virtual_bus::INTERFACE, &cfg).unwrap();
    let raw = canbus::virtual_bus::VirtualBus::open(&cfg).unwrap();
    let mut b = Bus::from_backend("virtual", raw);
    a.send(&std_frame(0x3), None).unwrap();
    assert_eq!(b.recv(T).unwrap().unwrap().id(), 0x3);
}

#[test]
fn detect_lists_open_virtual_channels() {
    let (_a, _b) = pair("it-detect");
    assert!(
        canbus::detect_available()
            .iter()
            .any(|c| c.interface == "virtual" && c.channel == "it-detect")
    );
}

#[test]
fn embedded_can_traits() {
    let (mut a, mut b) = pair("it-embedded");
    embedded_can::blocking::Can::transmit(&mut a, &std_frame(0x55)).unwrap();
    let rx = embedded_can::blocking::Can::receive(&mut b).unwrap();
    assert_eq!(rx.id(), 0x55);
    assert!(matches!(
        embedded_can::nb::Can::receive(&mut b),
        Err(nb::Error::WouldBlock)
    ));
}

#[test]
fn shutdown_stops_io() {
    let (mut a, _b) = pair("it-shutdown");
    a.shutdown().unwrap();
    assert_eq!(a.send(&std_frame(1), None), Err(Error::Shutdown));
}

#[test]
fn receive_own_messages_echoes_sent_frames() {
    let cfg = BusConfig::new("virtual", "it-echo");
    let mut peer = Bus::open(&cfg).unwrap();
    let mut bus = Bus::open(&cfg.clone().receive_own_messages(true)).unwrap();
    common::check_echoes(&mut bus, &mut peer);
    common::check_unix_timestamps(&mut bus, &mut peer);
    common::check_split_echoes(bus, &mut peer);
}

#[test]
fn receive_own_messages_option_still_works() {
    let cfg = BusConfig::new("virtual", "it-echo-option");
    let mut peer = Bus::open(&cfg).unwrap();
    let mut bus = Bus::open(&cfg.clone().option("receive_own_messages", "true")).unwrap();
    common::check_echoes(&mut bus, &mut peer);
}

#[test]
fn no_echoes_by_default() {
    let (mut bus, mut peer) = pair("it-no-echo");
    common::check_no_echoes(&mut bus, &mut peer);
}

#[test]
fn split_halves_work_concurrently() {
    let (bus, mut peer) = pair("it-split");
    let (mut tx, mut rx) = bus.split().unwrap();
    assert_eq!((tx.interface(), rx.interface()), ("virtual", "virtual"));
    assert_eq!(tx.channel_info(), "it-split");

    const N: u16 = 200;
    // The sender and receiver run at the same time on their own threads.
    let sender = thread::spawn(move || {
        for id in 0..N {
            tx.send(&std_frame(id), None).unwrap();
        }
        tx
    });
    let echo = thread::spawn(move || {
        for _ in 0..N {
            let msg = peer.recv(T).unwrap().expect("peer receives");
            peer.send(&msg, None).unwrap();
        }
        peer
    });
    for id in 0..N {
        let msg = rx.recv(T).unwrap().expect("echo from peer");
        assert_eq!(msg.id(), u32::from(id));
    }
    let _tx = sender.join().unwrap();
    let _peer = echo.join().unwrap();
    assert_eq!(
        rx.recv(Some(Duration::ZERO)).unwrap(),
        None,
        "rx never sees frames from its own tx half"
    );
}

#[test]
fn split_keeps_filters_on_the_receive_half() {
    let (mut bus, mut peer) = pair("it-split-filters");
    bus.set_filters(&[Filter::standard(sid(0x100))]).unwrap();
    let (_tx, mut rx) = bus.split().unwrap();
    assert_eq!(rx.filters(), &[Filter::standard(sid(0x100))]);

    peer.send(&std_frame(0x101), None).unwrap();
    peer.send(&std_frame(0x100), None).unwrap();
    assert_eq!(rx.recv(T).unwrap().unwrap().id(), 0x100);

    rx.set_filters(&[]).unwrap();
    peer.send(&std_frame(0x101), None).unwrap();
    assert_eq!(rx.recv(T).unwrap().unwrap().id(), 0x101);
}

#[test]
fn split_halves_shut_down_independently() {
    let (bus, mut peer) = pair("it-split-shutdown");
    let (mut tx, mut rx) = bus.split().unwrap();
    rx.shutdown().unwrap();
    assert_eq!(rx.recv(Some(Duration::ZERO)), Err(Error::Shutdown));
    tx.send(&std_frame(0x55), None).unwrap();
    assert_eq!(peer.recv(T).unwrap().unwrap().id(), 0x55);
    tx.shutdown().unwrap();
    assert_eq!(tx.send(&std_frame(0x55), None), Err(Error::Shutdown));
}

/// A backend that keeps the default `split_tx`.
struct NoSplit;

impl CanBus for NoSplit {
    fn send(&mut self, _: &CanMessage, _: Option<Duration>) -> canbus::Result<()> {
        Ok(())
    }
    fn recv(&mut self, _: Option<Duration>) -> canbus::Result<Option<CanMessage>> {
        Ok(None)
    }
    fn set_filters(&mut self, _: &[Filter]) -> canbus::Result<FilterSupport> {
        Ok(FilterSupport::Software)
    }
    fn status(&self) -> canbus::Result<BusStatus> {
        Err(Error::Unsupported("status"))
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    fn channel_info(&self) -> &str {
        "none"
    }
    fn shutdown(&mut self) -> canbus::Result<()> {
        Ok(())
    }
}

#[test]
fn unsupported_split_returns_the_bus() {
    let mut bus = Bus::from_backend("nosplit", NoSplit);
    bus.set_filters(&[Filter::standard(sid(1))]).unwrap();
    let err = bus.split().unwrap_err();
    assert_eq!(err.error, Error::Unsupported("split"));
    let bus = err.bus;
    assert_eq!(bus.interface(), "nosplit");
    assert_eq!(bus.filters(), &[Filter::standard(sid(1))], "state survives");

    // `?` turns a SplitError into the plain Error.
    fn split_with_question_mark(bus: Bus) -> canbus::Result<()> {
        let _halves = bus.split()?;
        Ok(())
    }
    assert_eq!(
        split_with_question_mark(bus),
        Err(Error::Unsupported("split"))
    );
}

/// Record the receive half of a split bus while sending on the transmit
/// half: sent frames are logged as Tx, and `stop` hands the half back.
#[cfg(feature = "logs")]
#[test]
fn record_a_split_bus_while_sending() {
    use canbus::logs::{CandumpReader, CandumpWriter, Direction, Recorder};
    use std::sync::{Arc, Mutex};

    /// A writer whose output the test can read after the recorder is done.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let cfg = BusConfig::new("virtual", "it-log-split");
    let mut peer = Bus::open(&cfg).unwrap();
    let (mut tx, rx) = Bus::open(&cfg.clone().receive_own_messages(true))
        .unwrap()
        .split()
        .unwrap();
    let out = Shared::default();
    let recorder = Recorder::start(rx, CandumpWriter::new(out.clone()));
    tx.send(&std_frame(0x10), None).unwrap();
    peer.send(&std_frame(0x20), None).unwrap();
    while recorder.frames() < 2 {
        std::thread::sleep(Duration::from_millis(5));
    }
    let recording = recorder.stop().unwrap();
    let (_, mut rx) = recording.buses.into_iter().next().unwrap();
    assert!(
        rx.recv(Some(Duration::ZERO)).unwrap().is_none(),
        "the half still works"
    );

    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    let records: Vec<_> = CandumpReader::new(text.as_bytes())
        .collect::<canbus::logs::Result<_>>()
        .unwrap();
    let seen: Vec<(u32, Direction)> = records
        .iter()
        .map(|r| (r.message.id(), r.direction))
        .collect();
    assert_eq!(
        seen,
        [(0x10, Direction::Tx), (0x20, Direction::Rx)],
        "{text}"
    );
}
