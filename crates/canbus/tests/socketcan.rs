//! SocketCAN tests on the kernel's `vcan` interfaces. Ignored by default;
//! CI sets the interfaces up and runs them. Locally (as root):
//!
//! ```sh
//! modprobe vcan
//! ip link add dev vcan0 type vcan && ip link set vcan0 mtu 72 up   # CAN FD
//! ip link add dev vcan1 type vcan && ip link set vcan1 mtu 16 up   # classic only
//! cargo test -p canbus --test socketcan -- --ignored --test-threads=1
//! ```
//!
//! The tests share `vcan0`, so run them on one thread.

#![cfg(all(target_os = "linux", feature = "socketcan"))]

mod common;

use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use canbus::{
    Brs, Bus, BusConfig, BusState, CanBus, CanMessage, CanTx, Error, ExtendedId, Filter,
    FilterSupport, StandardId,
};

const T: Option<Duration> = Some(Duration::from_secs(1));
const QUIET: Option<Duration> = Some(Duration::from_millis(100));

fn config() -> BusConfig {
    BusConfig::new("socketcan", "vcan0")
}

fn open(config: &BusConfig) -> Bus {
    let mut bus = Bus::open(config).expect("open vcan0 (see the file header)");
    // Drop anything left over from a previous test.
    while bus.recv(Some(Duration::ZERO)).unwrap().is_some() {}
    bus
}

fn frame(id: u16, data: &[u8]) -> CanMessage {
    CanMessage::new(StandardId::new(id).unwrap(), data).unwrap()
}

#[test]
#[ignore = "needs vcan0"]
fn classic_frames_are_exchanged_with_timestamps() {
    let (mut a, mut b) = (open(&config()), open(&config()));
    let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();

    a.send(&frame(0x123, &[1, 2, 3]), T).unwrap();
    let ext = CanMessage::new(ExtendedId::new(0x1ABC_DEF0).unwrap(), &[4; 8]).unwrap();
    a.send(&ext, T).unwrap();
    let rtr = CanMessage::new_remote(StandardId::new(0x7).unwrap(), 2).unwrap();
    a.send(&rtr, T).unwrap();

    let rx = b.recv(T).unwrap().expect("standard frame");
    assert_eq!((rx.id(), rx.data()), (0x123, &[1u8, 2, 3][..]));
    let ts = rx.timestamp().expect("kernel timestamp");
    assert!(ts >= before - Duration::from_secs(1), "Unix-epoch based");
    let rx = b.recv(T).unwrap().expect("extended frame");
    assert!(rx.is_extended());
    assert_eq!(rx.id(), 0x1ABC_DEF0);
    let rx = b.recv(T).unwrap().expect("remote frame");
    assert!(rx.is_remote());
    assert_eq!(rx.len(), 2);

    assert_eq!(a.recv(QUIET).unwrap(), None, "a doesn't hear itself");
}

#[test]
#[ignore = "needs vcan0"]
fn fd_frames_need_an_fd_bus() {
    let fd = config().fd(2_000_000);
    let (mut a, mut b) = (open(&fd), open(&fd));
    let mut classic = open(&config());
    assert!(a.capabilities().fd);

    let payload: Vec<u8> = (0..64).collect();
    let msg = CanMessage::new_fd(StandardId::new(0x456).unwrap(), &payload, Brs::On).unwrap();
    a.send(&msg, T).unwrap();
    let rx = b.recv(T).unwrap().expect("FD frame");
    assert!(rx.is_fd());
    assert_eq!(rx.data(), &payload[..]);
    assert_eq!(
        classic.recv(QUIET).unwrap(),
        None,
        "classic socket skips FD"
    );

    assert!(matches!(classic.send(&msg, T), Err(Error::InvalidFrame(_))));
}

#[test]
#[ignore = "needs vcan1 with MTU 16"]
fn fd_on_a_classic_interface_is_reported() {
    let err = Bus::open(&BusConfig::new("socketcan", "vcan1").fd(2_000_000)).unwrap_err();
    assert!(
        matches!(&err, Error::InvalidConfig(m) if m.contains("mtu 72")),
        "{err:?}"
    );
}

#[test]
#[ignore = "needs vcan0"]
fn kernel_filters_are_exact() {
    let (mut a, mut b) = (open(&config()), open(&config()));
    let support = b
        .set_filters(&[
            Filter::standard(0x100),
            Filter::Range {
                from: 0x200,
                to: 0x20F,
                extended: false,
            },
        ])
        .unwrap();
    assert_eq!(support, FilterSupport::Hardware);
    for id in [0x100, 0x101, 0x205, 0x210] {
        a.send(&frame(id, &[]), T).unwrap();
    }
    assert_eq!(b.recv(T).unwrap().unwrap().id(), 0x100);
    assert_eq!(b.recv(T).unwrap().unwrap().id(), 0x205);
    assert_eq!(b.recv(QUIET).unwrap(), None);

    // An unaligned range is still enforced, through the facade's software
    // fallback.
    b.set_filters(&[Filter::Range {
        from: 0x301,
        to: 0x303,
        extended: false,
    }])
    .unwrap();
    for id in [0x300, 0x302] {
        a.send(&frame(id, &[]), T).unwrap();
    }
    assert_eq!(b.recv(T).unwrap().unwrap().id(), 0x302);
    assert_eq!(b.recv(QUIET).unwrap(), None);
}

#[test]
#[ignore = "needs vcan0"]
fn receive_own_messages_are_flagged_as_echoes() {
    let mut peer = open(&config());
    let mut bus = open(&config().receive_own_messages(true));
    common::check_echoes(&mut bus, &mut peer);
    common::check_unix_timestamps(&mut bus, &mut peer);
    common::check_split_echoes(bus, &mut peer);

    let mut legacy = open(&config().option("receive_own_messages", "true"));
    legacy.send(&frame(0x42, &[7]), T).unwrap();
    let rx = legacy.recv(T).unwrap().expect("own frame");
    assert!(rx.is_echo());
    assert_eq!(rx.data(), &[7]);
}

#[test]
#[ignore = "needs vcan0"]
fn no_echoes_by_default() {
    let (mut bus, mut peer) = (open(&config()), open(&config()));
    common::check_no_echoes(&mut bus, &mut peer);
}

#[test]
#[ignore = "needs vcan0"]
fn split_halves_send_and_receive_concurrently() {
    const N: u32 = 200;
    let (bus, mut peer) = (open(&config()), open(&config()));
    let (mut tx, mut rx) = bus.split().unwrap();

    let echo = thread::spawn(move || {
        for _ in 0..N {
            let msg = peer.recv(T).unwrap().expect("peer hears the tx half");
            peer.send(&frame(0x201, msg.data()), T).unwrap();
        }
    });
    let sender = thread::spawn(move || {
        for i in 0..N {
            tx.send(&frame(0x200, &i.to_le_bytes()), T).unwrap();
        }
        tx
    });
    for i in 0..N {
        let msg = rx.recv(T).unwrap().expect("echo arrives");
        assert_eq!(msg.id(), 0x201, "never the tx half's own frames");
        assert_eq!(msg.data(), &i.to_le_bytes());
    }
    echo.join().unwrap();
    let mut tx = sender.join().unwrap();
    assert_eq!(rx.recv(QUIET).unwrap(), None);

    tx.shutdown().unwrap();
    assert_eq!(tx.send(&frame(1, &[]), T), Err(Error::Shutdown));
    let mut peer = open(&config());
    peer.send(&frame(0x202, &[]), T).unwrap();
    assert_eq!(rx.recv(T).unwrap().unwrap().id(), 0x202, "rx outlives tx");
}

#[test]
#[ignore = "needs vcan0"]
fn status_listen_only_and_detect() {
    let bus = open(&config());
    // vcan has no controller, so it reports no state.
    assert_eq!(bus.status().unwrap().state, BusState::Unknown);

    let mut silent = open(&config().listen_only(true));
    assert!(matches!(
        silent.send(&frame(1, &[]), T),
        Err(Error::Unsupported(_))
    ));

    let channels = canbus::detect_available();
    assert!(
        channels
            .iter()
            .any(|c| c.interface == "socketcan" && c.channel == "vcan0"),
        "{channels:?}"
    );
}

#[test]
#[ignore = "needs vcan0"]
fn bad_channels_are_reported() {
    assert_eq!(
        Bus::open(&BusConfig::new("socketcan", "nosuchcan9")).unwrap_err(),
        Error::ChannelNotFound
    );
    assert!(matches!(
        Bus::open(&BusConfig::new("socketcan", "lo")).unwrap_err(),
        Error::InvalidConfig(_)
    ));
}
