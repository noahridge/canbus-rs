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

fn sid(id: u16) -> StandardId {
    StandardId::new(id).unwrap()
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
            Filter::standard(sid(0x100)),
            Filter::standard_range(sid(0x200)..=sid(0x20F)),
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
    b.set_filters(&[Filter::standard_range(sid(0x301)..=sid(0x303))])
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
fn frames_dropped_by_the_kernel_are_reported() {
    let (mut tx, mut rx) = (open(&config()), open(&config()));
    // Filters must not hide the report.
    rx.set_filters(&[Filter::standard(sid(0x100))]).unwrap();
    common::check_overrun(&mut tx, &mut rx, 20_000);
}

#[test]
#[ignore = "needs vcan0"]
fn error_frames_cannot_be_sent() {
    let mut bus = open(&config());
    let error = CanMessage::new_error(canbus::MessageFlags::ERR_STUFF);
    assert!(matches!(bus.send(&error, T), Err(Error::InvalidFrame(_))));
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

/// candump log files against the real can-utils tools on vcan0. Needs
/// `candump` and `canplayer` on `PATH` and the `logs` feature:
/// `cargo test -p canbus --test socketcan --features logs -- --ignored --test-threads=1`.
#[cfg(feature = "logs")]
mod logs {
    use std::process::{Command, Stdio};

    use canbus::logs::{CandumpReader, CandumpWriter, Direction, LogWriter, Record};

    use super::*;

    fn frames() -> Vec<CanMessage> {
        vec![
            frame(0x123, &[0xDE, 0xAD, 0xBE, 0xEF]),
            CanMessage::new(ExtendedId::new(0x1ABC_DEF0).unwrap(), &[1, 2, 3]).unwrap(),
            CanMessage::new_remote(StandardId::new(0x7FF).unwrap(), 4).unwrap(),
            CanMessage::new_fd(StandardId::new(0x456).unwrap(), &[0x55; 20], Brs::On).unwrap(),
        ]
    }

    fn strip(m: &CanMessage) -> CanMessage {
        m.clone().with_timestamp(None)
    }

    #[test]
    #[ignore = "needs vcan0 and can-utils"]
    fn canplayer_replays_our_log() {
        let path =
            std::env::temp_dir().join(format!("canbus-canplayer-{}.log", std::process::id()));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let mut w =
            CandumpWriter::new(std::fs::File::create(&path).unwrap()).channel_names(["vcan0"]);
        for (i, m) in frames().into_iter().enumerate() {
            let ts = now + Duration::from_millis(10 * i as u64);
            w.write(&Record::new(0, m.with_timestamp(Some(ts))))
                .unwrap();
        }
        w.finish().unwrap();

        // The log has an FD frame; a classic socket never sees those.
        let mut bus = open(&config().fd(2_000_000));
        let status = Command::new("canplayer")
            .arg("-I")
            .arg(&path)
            .status()
            .expect("run canplayer");
        assert!(status.success());
        for want in frames() {
            let got = bus.recv(T).unwrap().expect("canplayer sent the frame");
            assert_eq!(strip(&got), want);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[ignore = "needs vcan0 and can-utils"]
    fn we_read_candump_output() {
        let mut candump = Command::new("candump")
            .args(["-L", "-x", "vcan0"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("run candump");
        thread::sleep(Duration::from_millis(300)); // let it bind
        let mut bus = open(&config().fd(2_000_000));
        let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        for m in frames() {
            bus.send(&m, T).unwrap();
        }
        thread::sleep(Duration::from_millis(300));
        candump.kill().unwrap();
        let out = candump.wait_with_output().unwrap();

        let text = String::from_utf8(out.stdout).unwrap();
        let records: Vec<Record> = CandumpReader::new(text.as_bytes())
            .collect::<canbus::logs::Result<_>>()
            .unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(records.len(), frames().len(), "{text}");
        for (rec, want) in records.iter().zip(frames()) {
            assert_eq!(strip(&rec.message), want, "{text}");
            // Sent from this host, so candump -x marks it T.
            assert_eq!(rec.direction, Direction::Tx, "{text}");
            let ts = rec.timestamp().unwrap();
            assert!(ts >= before - Duration::from_secs(1), "{ts:?}");
        }
    }
}
