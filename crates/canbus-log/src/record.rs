//! One entry of a log.

use std::time::Duration;

use canbus_core::{CanMessage, MessageFlags};

/// Whether the logging node received a frame or transmitted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Direction {
    /// Received from the bus.
    #[default]
    Rx,
    /// Transmitted by the logging node. Live, this is an echo: a bus opened
    /// with [`receive_own_messages`](canbus_core::BusConfig::receive_own_messages)
    /// reports each frame it sends, timestamped when it went out.
    Tx,
}

/// One frame in a log: the message, which channel it was on, and its
/// direction.
///
/// The message's [`timestamp`](CanMessage::timestamp) is time since the Unix
/// epoch, whatever the file format stores; readers convert relative times
/// back using the file's start time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The frame, with its timestamp. Readers never set
    /// [`MessageFlags::ECHO`]; [`direction`](Self::direction) says whether
    /// it was sent or received.
    pub message: CanMessage,
    /// 0-based channel index. Formats that name channels (candump uses
    /// interface names) map indices to names; formats that number them
    /// (ASC, BLF) write `channel + 1`.
    pub channel: u16,
    /// Received or transmitted.
    pub direction: Direction,
}

impl Record {
    /// A record for a frame received from a bus. The direction is
    /// [`Direction::Tx`] for echoes ([`CanMessage::is_echo`]) and
    /// [`Direction::Rx`] otherwise.
    pub fn new(channel: u16, message: CanMessage) -> Self {
        let direction = if message.is_echo() {
            Direction::Tx
        } else {
            Direction::Rx
        };
        Self {
            message,
            channel,
            direction,
        }
    }

    /// The message's timestamp: time since the Unix epoch.
    pub fn timestamp(&self) -> Option<Duration> {
        self.message.timestamp()
    }

    /// The message ready to send: no timestamp and no echo flag.
    pub fn to_send(&self) -> CanMessage {
        let m = &self.message;
        CanMessage::from_raw(
            m.id(),
            m.data(),
            m.len() as u8,
            m.flags() - MessageFlags::ECHO,
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canbus_core::StandardId;

    #[test]
    fn direction_follows_the_echo_flag() {
        let id = StandardId::new(0x10).unwrap();
        let rx = CanMessage::new(id, &[1]).unwrap();
        assert_eq!(Record::new(0, rx.clone()).direction, Direction::Rx);
        let echo = CanMessage::from_raw(
            0x10,
            &[1],
            1,
            MessageFlags::STD | MessageFlags::ECHO,
            Some(Duration::from_secs(1)),
        );
        let rec = Record::new(2, echo);
        assert_eq!((rec.direction, rec.channel), (Direction::Tx, 2));
        let send = rec.to_send();
        assert!(!send.is_echo() && send.timestamp().is_none());
        assert_eq!(send, rx);
    }
}
