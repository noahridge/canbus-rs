//! Echo and timestamp checks shared by the integration tests, so every
//! backend is held to the same contract.

// Each test file uses a different subset.
#![allow(dead_code)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use canbus::{Bus, CanBus, CanMessage, CanTx, Error, MessageFlags, StandardId};

const T: Option<Duration> = Some(Duration::from_secs(2));
const QUIET: Option<Duration> = Some(Duration::from_millis(200));
const N: u8 = 20;

fn frame(i: u8) -> CanMessage {
    CanMessage::new(StandardId::new(0x3E0).unwrap(), &[i, !i]).unwrap()
}

/// `bus` was opened with `receive_own_messages`: each frame it sends comes
/// back as one echo, in order, with a timestamp, while `peer` (another node,
/// which also acknowledges the frames on a real bus) receives it as an
/// ordinary frame.
pub fn check_echoes(bus: &mut Bus, peer: &mut Bus) {
    assert!(bus.capabilities().echo, "capabilities report echo");
    let mut last = None;
    for i in 0..N {
        let sent = frame(i);
        bus.send(&sent, T).unwrap();
        let echo = bus.recv(T).unwrap().expect("echo arrives");
        assert!(echo.is_echo(), "frame {i} is flagged as an echo");
        assert_eq!((echo.id(), echo.data()), (sent.id(), sent.data()));
        let ts = echo.timestamp().expect("echo has a timestamp");
        assert!(last.is_none_or(|l| ts >= l), "timestamps go backwards");
        last = Some(ts);

        let heard = peer.recv(T).unwrap().expect("peer receives the frame");
        assert!(!heard.is_echo());
        assert_eq!(heard.data(), sent.data());
    }
    assert_eq!(bus.recv(QUIET).unwrap(), None, "one echo per frame");
}

/// How far a timestamp may be from the host clock, and an echo from the
/// same frame received on another bus.
const CLOCK_SLACK: Duration = Duration::from_millis(500);
const ECHO_SLACK: Duration = Duration::from_millis(50);

fn unix_now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
}

/// `bus` was opened with `receive_own_messages`. Timestamps are Unix time:
/// they fall between the host clock readings around each frame, and the
/// echo on `bus` matches the same frame's arrival on `peer`.
pub fn check_unix_timestamps(bus: &mut Bus, peer: &mut Bus) {
    for i in 0..5 {
        let before = unix_now();
        bus.send(&frame(i), T).unwrap();
        let echo = bus.recv(T).unwrap().expect("echo arrives");
        let heard = peer.recv(T).unwrap().expect("peer receives the frame");
        let after = unix_now();
        for (what, msg) in [("echo", &echo), ("received frame", &heard)] {
            let ts = msg.timestamp().expect("frame has a timestamp");
            assert!(
                ts + CLOCK_SLACK >= before && ts <= after + CLOCK_SLACK,
                "{what} timestamp {ts:?} is not Unix time near {before:?}..{after:?}"
            );
        }
        let (e, h) = (echo.timestamp().unwrap(), heard.timestamp().unwrap());
        assert!(
            e.abs_diff(h) <= ECHO_SLACK,
            "echo at {e:?} but the peer received the frame at {h:?}"
        );
    }
}

/// Send `n` frames on `tx`, more than `rx` can queue, before `rx` reads any.
/// The gap must be reported by one error frame, exactly where it is: after
/// it comes the first frame that arrived once there was room again.
pub fn check_overrun(tx: &mut Bus, rx: &mut Bus, n: u32) {
    let id = StandardId::new(0x100).unwrap();
    let frame = |i: u32| CanMessage::new(id, &i.to_le_bytes()).unwrap();
    let number = |m: &CanMessage| u32::from_le_bytes(m.data().try_into().unwrap());
    for i in 0..n {
        tx.send(&frame(i), T).unwrap();
    }

    let mut kept = 0;
    while let Some(msg) = rx.recv(QUIET).unwrap() {
        assert!(!msg.is_error_frame(), "nothing known to be lost yet");
        assert_eq!(number(&msg), kept, "no gap yet");
        kept += 1;
    }
    assert!(kept < n, "all {n} frames fitted; send more");

    for i in [n, n + 1] {
        tx.send(&frame(i), T).unwrap();
    }
    let lost = rx.recv(T).unwrap().expect("the loss is reported");
    assert!(lost.is_overrun(), "{lost:?}");
    assert!(lost.flags().contains(MessageFlags::ERR_SW_OVERRUN));
    assert!(lost.timestamp().is_some());
    for i in [n, n + 1] {
        let msg = rx.recv(T).unwrap().expect("frames after the gap arrive");
        assert_eq!(number(&msg), i);
        let overrun = MessageFlags::ERR_HW_OVERRUN | MessageFlags::ERR_SW_OVERRUN;
        assert!(!msg.flags().intersects(overrun), "the frame itself is fine");
    }
    assert_eq!(rx.recv(QUIET).unwrap(), None);
}

/// Without `receive_own_messages`, a bus never receives its own frames.
pub fn check_no_echoes(bus: &mut Bus, peer: &mut Bus) {
    assert!(!bus.capabilities().echo);
    bus.send(&frame(0), T).unwrap();
    assert!(peer.recv(T).unwrap().is_some(), "peer receives the frame");
    assert_eq!(bus.recv(QUIET).unwrap(), None);
}

/// Split a bus opened with `receive_own_messages`: frames sent on the
/// transmit half come back as echoes on the receive half.
pub fn check_split_echoes(bus: Bus, peer: &mut Bus) {
    let (mut tx, mut rx) = bus.split().expect("split");
    assert!(tx.capabilities().echo && rx.capabilities().echo);
    for i in 0..N {
        tx.send(&frame(i), T).unwrap();
        let echo = rx.recv(T).unwrap().expect("echo arrives at the rx half");
        assert!(echo.is_echo(), "frame {i} is flagged as an echo");
        assert_eq!(echo.data(), frame(i).data());
        assert!(peer.recv(T).unwrap().is_some(), "peer receives the frame");
    }
}

/// The backend can't split a bus opened with `receive_own_messages`: the
/// split fails with `Unsupported` and hands back a bus that still echoes.
pub fn check_split_unsupported(bus: Bus, peer: &mut Bus) {
    let err = bus.split().expect_err("split is refused");
    assert!(matches!(err.error, Error::Unsupported(_)), "{}", err.error);
    let mut bus = err.bus;
    check_echoes(&mut bus, peer);
}
