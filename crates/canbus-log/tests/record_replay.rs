//! Recording live buses and replaying logs, on the in-process virtual bus.

use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use canbus_core::{BusConfig, CanBus, CanMessage, CanTx, StandardId};
use canbus_log::{Direction, Player, Record, Recorder, WriteOptions, create, open};
use canbus_virtual::VirtualBus;

const T: Option<Duration> = Some(Duration::from_secs(1));
const GAP: Duration = Duration::from_millis(60);

fn frame(id: u16, data: &[u8]) -> CanMessage {
    CanMessage::new(StandardId::new(id).unwrap(), data).unwrap()
}

fn virtual_bus(channel: &str, echoes: bool) -> VirtualBus {
    VirtualBus::open(&BusConfig::new("virtual", channel).receive_own_messages(echoes)).unwrap()
}

/// A log file path unique to this test run.
fn temp_log(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("canbus-log-{}-{name}.log", std::process::id()))
}

fn read_all(path: &PathBuf) -> Vec<Record> {
    open(path)
        .unwrap()
        .collect::<canbus_log::Result<_>>()
        .unwrap()
}

/// Record a bus whose application sends on its split transmit half while a
/// peer also sends. Sent frames come back as echoes and are logged as Tx.
fn record_conversation(path: &PathBuf, channel: &str) {
    let mut logger = virtual_bus(channel, true);
    let mut tx = logger.open_tx().unwrap();
    let mut peer = virtual_bus(channel, false);

    let writer = create(path, &WriteOptions::new().channel_names(["vcan0"])).unwrap();
    let recorder = Recorder::start(logger, writer);
    for i in 0..3u8 {
        tx.send(&frame(0x100, &[i]), T).unwrap();
        thread::sleep(GAP);
        peer.send(&frame(0x200, &[i, i]), T).unwrap();
        thread::sleep(GAP);
    }
    // Let the recorder drain before stopping.
    while recorder.frames() < 6 {
        thread::sleep(Duration::from_millis(5));
    }
    let recording = recorder.stop().unwrap();
    assert_eq!(recording.frames, 6);
    assert_eq!(recording.buses.len(), 1);
}

#[test]
fn records_sent_and_received_frames_in_order() {
    let path = temp_log("record");
    record_conversation(&path, "log-record");

    let records = read_all(&path);
    assert_eq!(records.len(), 6);
    for (i, rec) in records.iter().enumerate() {
        let n = (i / 2) as u8;
        let (id, data, dir) = if i % 2 == 0 {
            (0x100, vec![n], Direction::Tx)
        } else {
            (0x200, vec![n, n], Direction::Rx)
        };
        assert_eq!(
            (
                rec.message.id(),
                rec.message.data(),
                rec.direction,
                rec.channel
            ),
            (id, data.as_slice(), dir, 0),
            "record {i}"
        );
        assert!(!rec.message.is_echo(), "readers never set the echo flag");
    }
    let ts: Vec<Duration> = records.iter().map(|r| r.timestamp().unwrap()).collect();
    for pair in ts.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(
            gap >= GAP - Duration::from_millis(5),
            "gap {gap:?} is shorter than the sleep between frames"
        );
    }
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn replays_with_the_recorded_timing() {
    let path = temp_log("replay");
    record_conversation(&path, "log-replay-src");
    let recorded = read_all(&path);

    let mut player = virtual_bus("log-replay", false);
    let mut listener = virtual_bus("log-replay", false);
    let stats = Player::new()
        .play(open(&path).unwrap(), &mut player)
        .unwrap();
    assert_eq!((stats.sent, stats.skipped), (6, 0));

    let mut heard = Vec::new();
    while let Some(m) = listener.recv(Some(Duration::from_millis(200))).unwrap() {
        heard.push(m);
    }
    assert_eq!(heard.len(), 6);
    for (rec, got) in recorded.iter().zip(&heard) {
        assert_eq!(
            (got.id(), got.data()),
            (rec.message.id(), rec.message.data())
        );
    }
    // Each frame goes out on the recording's schedule: never early, and
    // late only by how much a sleep overshoots. CI runners (macOS
    // especially) can oversleep by tens of milliseconds, so the bound
    // on lateness is loose; the player schedules from the start of the
    // replay, so one late frame doesn't delay the ones after it.
    let (r0, h0) = (
        recorded[0].timestamp().unwrap(),
        heard[0].timestamp().unwrap(),
    );
    for (i, (r, h)) in recorded.iter().zip(&heard).enumerate() {
        let due = r.timestamp().unwrap() - r0;
        let sent = h.timestamp().unwrap() - h0;
        assert!(
            sent + Duration::from_millis(5) >= due,
            "frame {i} replayed early: due {due:?}, sent {sent:?}"
        );
        assert!(
            sent < due + Duration::from_millis(250),
            "frame {i} replayed late: due {due:?}, sent {sent:?}"
        );
    }
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn replay_options() {
    let path = temp_log("options");
    record_conversation(&path, "log-options-src");

    let mut player = virtual_bus("log-options", false);
    let mut listener = virtual_bus("log-options", false);
    let start = std::time::Instant::now();
    let stats = Player::new()
        .only(Direction::Rx)
        .speed(f64::INFINITY)
        .play(open(&path).unwrap(), &mut player)
        .unwrap();
    assert!(start.elapsed() < GAP, "infinite speed doesn't wait");
    assert_eq!((stats.sent, stats.skipped), (3, 3));
    for i in 0..3u8 {
        let m = listener.recv(T).unwrap().unwrap();
        assert_eq!((m.id(), m.data()), (0x200, [i, i].as_slice()));
    }

    // Route by channel through a closure.
    let mut sent = Vec::new();
    Player::new()
        .max_gap(Duration::ZERO)
        .play_with(open(&path).unwrap(), |channel, msg| {
            sent.push((channel, msg.id()));
            Ok(())
        })
        .unwrap();
    assert_eq!(sent.len(), 6);
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn records_several_buses_as_channels() {
    let path = temp_log("multi");
    let (a, mut a_peer) = (
        virtual_bus("log-multi-a", false),
        virtual_bus("log-multi-a", false),
    );
    let (b, mut b_peer) = (
        virtual_bus("log-multi-b", false),
        virtual_bus("log-multi-b", false),
    );
    let writer = create(&path, &WriteOptions::new().channel_names(["busA", "busB"])).unwrap();
    let recorder = Recorder::builder().bus(0, a).bus(1, b).start(writer);
    for _ in 0..20 {
        a_peer.send(&frame(0x1, &[]), T).unwrap();
        b_peer.send(&frame(0x2, &[]), T).unwrap();
    }
    while recorder.frames() < 40 {
        thread::sleep(Duration::from_millis(5));
    }
    let recording = recorder.stop().unwrap();
    let channels: Vec<u16> = recording.buses.iter().map(|(c, _)| *c).collect();
    assert_eq!(channels, [0, 1]);

    // Frames from the two buses are written in timestamp order.
    let times: Vec<_> = read_all(&path).iter().map(|r| r.timestamp()).collect();
    assert_eq!(times.len(), 40);
    assert!(times.is_sorted(), "{times:?}");

    let mut reader = open(&path).unwrap();
    let mut seen: Vec<(u16, u32)> = reader
        .by_ref()
        .map(|r| r.map(|r| (r.channel, r.message.id())))
        .collect::<canbus_log::Result<_>>()
        .unwrap();
    seen.sort();
    // Channel indices come from the order names appear in the file.
    let names = reader.channel_names().to_vec();
    let by_name: Vec<(&str, u32)> = seen
        .iter()
        .map(|(c, id)| (names[usize::from(*c)].as_str(), *id))
        .collect();
    assert!(by_name.contains(&("busA", 1)) && by_name.contains(&("busB", 2)));
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn quiet_buses_are_flushed_and_shutdown_ends_recording() {
    let path = temp_log("flush");
    let mut bus = virtual_bus("log-flush", false);
    let mut peer = virtual_bus("log-flush", false);
    let mut tx = bus.open_tx().unwrap();
    let writer = create(&path, &WriteOptions::new()).unwrap();
    let recorder = Recorder::start(bus, writer);
    peer.send(&frame(0x7, &[7]), T).unwrap();
    thread::sleep(Duration::from_millis(300));
    // The writer flushed while the bus was quiet.
    assert_eq!(read_all(&path).len(), 1);
    assert!(recorder.is_running());
    tx.shutdown().unwrap();
    let recording = recorder.stop().unwrap();
    assert_eq!(recording.frames, 1);
    std::fs::remove_file(&path).unwrap();
}
