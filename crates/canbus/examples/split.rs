//! Send and receive at the same time from two threads with `Bus::split`.
//!
//! One thread sends a heartbeat every 100 ms while the main thread
//! receives. Runs on the virtual bus by default, or on hardware:
//!
//! ```sh
//! cargo run -p canbus --example split                    # virtual bus
//! cargo run -p canbus --example split -- kvaser 0 500000
//! cargo run -p canbus --example split -- pcan PCAN_USBBUS1 500000
//! ```

use std::thread;
use std::time::{Duration, Instant};

use canbus::{Bus, BusConfig, CanBus, CanMessage, CanTx, StandardId};

fn main() -> canbus::Result<()> {
    let mut args = std::env::args().skip(1);
    let interface = args.next().unwrap_or_else(|| "virtual".into());
    let channel = args.next().unwrap_or_else(|| "split-demo".into());
    let bitrate = args
        .next()
        .map_or(Ok(500_000), |b| b.parse())
        .map_err(|_| canbus::Error::InvalidConfig("bitrate must be a number".into()))?;
    let config = BusConfig::new(interface, channel).bitrate(bitrate);

    let (mut tx, mut rx) = Bus::open(&config)?.split()?;

    // On the virtual bus, a second endpoint plays the other node and
    // answers each heartbeat.
    let peer = (config.interface == "virtual")
        .then(|| Bus::open(&config))
        .transpose()?
        .map(|mut peer| {
            thread::spawn(move || -> canbus::Result<()> {
                while let Some(msg) = peer.recv(Some(Duration::from_secs(1)))? {
                    let id = StandardId::new(0x701).unwrap();
                    peer.send(&CanMessage::new(id, msg.data())?, None)?;
                }
                Ok(())
            })
        });

    let heartbeat = thread::spawn(move || -> canbus::Result<()> {
        let id = StandardId::new(0x700).unwrap();
        for counter in 0u8..10 {
            tx.send(
                &CanMessage::new(id, &[counter])?,
                Some(Duration::from_millis(100)),
            )?;
            thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    });

    let start = Instant::now();
    while let Some(msg) = rx.recv(Some(Duration::from_millis(500)))? {
        println!(
            "{:>6.3}s  id=0x{:03X}  data={:02X?}",
            start.elapsed().as_secs_f64(),
            msg.id(),
            msg.data()
        );
    }

    heartbeat.join().expect("heartbeat thread")?;
    if let Some(peer) = peer {
        peer.join().expect("peer thread")?;
    }
    Ok(())
}
