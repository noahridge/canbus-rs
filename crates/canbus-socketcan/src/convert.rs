//! Translation between `canbus-core` types and SocketCAN's kernel ABI.
//!
//! Everything here is plain data, so it compiles and is unit-tested on every
//! platform; only `bus.rs` makes system calls.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::time::Duration;

use canbus_core::{
    BusConfig, CAN_MAX_LEN, CANFD_MAX_LEN, CanMessage, Error, Filter, MessageFlags, Result,
    fd_len_round_up,
};

// <linux/can.h>
pub(crate) const CAN_EFF_FLAG: u32 = 0x8000_0000;
pub(crate) const CAN_RTR_FLAG: u32 = 0x4000_0000;
pub(crate) const CAN_ERR_FLAG: u32 = 0x2000_0000;
pub(crate) const CAN_SFF_MASK: u32 = 0x0000_07FF;
pub(crate) const CAN_EFF_MASK: u32 = 0x1FFF_FFFF;
pub(crate) const CAN_ERR_MASK: u32 = 0x1FFF_FFFF;
pub(crate) const CANFD_BRS: u8 = 0x01;
pub(crate) const CANFD_ESI: u8 = 0x02;
pub(crate) const CANFD_FDF: u8 = 0x04;
/// Size of `struct can_frame`.
pub(crate) const CAN_MTU: usize = 16;
/// Size of `struct canfd_frame`.
pub(crate) const CANFD_MTU: usize = 72;
/// `CAN_RAW_FILTER_MAX`: the most filters one socket accepts.
pub(crate) const CAN_RAW_FILTER_MAX: usize = 512;

// <linux/can/error.h>
const CAN_ERR_CRTL: u32 = 0x0000_0004;
const CAN_ERR_PROT: u32 = 0x0000_0008;
const CAN_ERR_CRTL_RX_OVERFLOW: u8 = 0x01;
const CAN_ERR_PROT_FORM: u8 = 0x02;
const CAN_ERR_PROT_STUFF: u8 = 0x04;
const CAN_ERR_PROT_BIT0: u8 = 0x08;
const CAN_ERR_PROT_BIT1: u8 = 0x10;
const CAN_ERR_PROT_LOC_CRC_SEQ: u8 = 0x08;
const CAN_ERR_PROT_LOC_CRC_DEL: u8 = 0x18;

/// `struct canfd_frame`. A `struct can_frame` has the same layout for its
/// first [`CAN_MTU`] bytes (`len` is `can_dlc`, `flags` is padding).
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawFrame {
    pub can_id: u32,
    pub len: u8,
    pub flags: u8,
    pub res0: u8,
    pub len8_dlc: u8,
    pub data: [u8; CANFD_MAX_LEN],
}

const _: () = assert!(std::mem::size_of::<RawFrame>() == CANFD_MTU);

impl Default for RawFrame {
    fn default() -> Self {
        Self {
            can_id: 0,
            len: 0,
            flags: 0,
            res0: 0,
            len8_dlc: 0,
            data: [0; CANFD_MAX_LEN],
        }
    }
}

/// Encode `msg` for writing; returns the frame and how many bytes to write.
pub(crate) fn to_raw(msg: &CanMessage) -> Result<(RawFrame, usize)> {
    if msg.is_error_frame() {
        return Err(Error::InvalidFrame("error frames can't be sent"));
    }
    let mut raw = RawFrame {
        can_id: msg.id(),
        ..RawFrame::default()
    };
    if msg.is_extended() {
        raw.can_id |= CAN_EFF_FLAG;
    }
    if msg.is_remote() {
        raw.can_id |= CAN_RTR_FLAG;
        raw.len = msg.len().min(CAN_MAX_LEN) as u8;
        return Ok((raw, CAN_MTU));
    }
    let data = msg.data();
    if msg.is_fd() {
        if data.len() > CANFD_MAX_LEN {
            return Err(Error::InvalidFrame("CAN FD payload exceeds 64 bytes"));
        }
        raw.data[..data.len()].copy_from_slice(data);
        raw.len = fd_len_round_up(data.len()) as u8;
        let flags = msg.flags();
        raw.flags = CANFD_FDF;
        if flags.contains(MessageFlags::BRS) {
            raw.flags |= CANFD_BRS;
        }
        if flags.contains(MessageFlags::ESI) {
            raw.flags |= CANFD_ESI;
        }
        Ok((raw, CANFD_MTU))
    } else {
        if data.len() > CAN_MAX_LEN {
            return Err(Error::InvalidFrame("classic CAN payload exceeds 8 bytes"));
        }
        raw.data[..data.len()].copy_from_slice(data);
        raw.len = data.len() as u8;
        Ok((raw, CAN_MTU))
    }
}

/// Decode a frame read from the socket. `size` is the number of bytes the
/// kernel returned, which tells classic and FD frames apart.
pub(crate) fn from_raw(
    raw: &RawFrame,
    size: usize,
    timestamp: Option<Duration>,
    echo: bool,
) -> Result<CanMessage> {
    let fd = match size {
        CAN_MTU => false,
        CANFD_MTU => true,
        _ => {
            return Err(Error::Backend {
                interface: crate::NAME,
                code: size as i64,
                message: format!("unexpected CAN frame size {size}"),
            });
        }
    };

    if raw.can_id & CAN_ERR_FLAG != 0 {
        let data = &raw.data[..CAN_MAX_LEN];
        let flags = MessageFlags::ERROR_FRAME | error_flags(raw.can_id, data);
        return Ok(CanMessage::from_raw(
            raw.can_id & CAN_ERR_MASK,
            data,
            CAN_MAX_LEN as u8,
            flags,
            timestamp,
        ));
    }

    let extended = raw.can_id & CAN_EFF_FLAG != 0;
    let (id, mut flags) = if extended {
        (raw.can_id & CAN_EFF_MASK, MessageFlags::EXT)
    } else {
        (raw.can_id & CAN_SFF_MASK, MessageFlags::STD)
    };
    if echo {
        flags |= MessageFlags::ECHO;
    }
    let len = if fd {
        flags |= MessageFlags::FD;
        if raw.flags & CANFD_BRS != 0 {
            flags |= MessageFlags::BRS;
        }
        if raw.flags & CANFD_ESI != 0 {
            flags |= MessageFlags::ESI;
        }
        usize::from(raw.len).min(CANFD_MAX_LEN)
    } else {
        if raw.can_id & CAN_RTR_FLAG != 0 {
            flags |= MessageFlags::RTR;
        }
        usize::from(raw.len).min(CAN_MAX_LEN)
    };
    Ok(CanMessage::from_raw(
        id,
        &raw.data[..len],
        len as u8,
        flags,
        timestamp,
    ))
}

/// Map a SocketCAN error frame's class bits and data onto `ERR_*` flags.
fn error_flags(can_id: u32, data: &[u8]) -> MessageFlags {
    let mut flags = MessageFlags::empty();
    if can_id & CAN_ERR_CRTL != 0 && data[1] & CAN_ERR_CRTL_RX_OVERFLOW != 0 {
        flags |= MessageFlags::ERR_HW_OVERRUN;
    }
    if can_id & CAN_ERR_PROT != 0 {
        let (kind, location) = (data[2], data[3]);
        for (bit, flag) in [
            (CAN_ERR_PROT_FORM, MessageFlags::ERR_FORM),
            (CAN_ERR_PROT_STUFF, MessageFlags::ERR_STUFF),
            (CAN_ERR_PROT_BIT0, MessageFlags::ERR_BIT0),
            (CAN_ERR_PROT_BIT1, MessageFlags::ERR_BIT1),
        ] {
            if kind & bit != 0 {
                flags |= flag;
            }
        }
        if matches!(
            location,
            CAN_ERR_PROT_LOC_CRC_SEQ | CAN_ERR_PROT_LOC_CRC_DEL
        ) {
            flags |= MessageFlags::ERR_CRC;
        }
    }
    flags
}

/// Translate filters into kernel `(can_id, can_mask)` pairs, or `None` if
/// any of them can't be expressed exactly (an unaligned range) or there are
/// too many. The kernel accepts a frame if any pair matches, as `Filter`
/// does.
pub(crate) fn kernel_filters(filters: &[Filter]) -> Option<Vec<(u32, u32)>> {
    if filters.len() > CAN_RAW_FILTER_MAX {
        return None;
    }
    filters
        .iter()
        .map(|f| {
            let (code, mask, extended) = match *f {
                Filter::CodeMask {
                    code,
                    mask,
                    extended,
                } => (code, mask, extended),
                Filter::Range { from, to, extended } => {
                    let (code, mask) = range_to_code_mask(from, to, extended)?;
                    (code, mask, extended)
                }
            };
            let id_bits = if extended { CAN_EFF_MASK } else { CAN_SFF_MASK };
            let mask = mask & id_bits;
            let format = if extended { CAN_EFF_FLAG } else { 0 };
            // Including CAN_EFF_FLAG in the mask makes the filter match one
            // ID format only, as `Filter` does.
            Some(((code & mask) | format, mask | CAN_EFF_FLAG))
        })
        .collect()
}

/// An inclusive ID range as one code/mask pair, when it is a power-of-two
/// sized, aligned block.
fn range_to_code_mask(from: u32, to: u32, extended: bool) -> Option<(u32, u32)> {
    let id_bits = if extended { CAN_EFF_MASK } else { CAN_SFF_MASK };
    if from > to || to > id_bits {
        return None;
    }
    let size = to - from + 1;
    if !size.is_power_of_two() || from & (size - 1) != 0 {
        return None;
    }
    let mask = !(size - 1) & id_bits;
    Some((from & mask, mask))
}

/// How an interface is configured, as far as the kernel reports it.
/// `None` means "not reported" (a `vcan` interface has no bit timing or
/// controller modes).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinkParams {
    pub bitrate: Option<u32>,
    pub data_bitrate: Option<u32>,
    pub listen_only: Option<bool>,
    pub mtu: Option<u32>,
}

/// Check that the interface is configured the way `config` asks.
///
/// SocketCAN interfaces are configured with `ip link` (which needs
/// `CAP_NET_ADMIN`), so the backend doesn't change them; it reports a
/// mismatch instead of silently running at the wrong bitrate or mode.
pub(crate) fn check_link(ifname: &str, config: &BusConfig, link: &LinkParams) -> Result<()> {
    let wanted = config.timing.map(|t| t.bitrate()).or(config.bitrate);
    if let (Some(want), Some(have)) = (wanted, link.bitrate)
        && have != 0
        && !close_enough(have, want)
    {
        return Err(Error::InvalidConfig(format!(
            "{ifname} is configured for {have} bit/s, not {want}; change it with \
                 `ip link set {ifname} down && ip link set {ifname} type can bitrate {want} \
                 && ip link set {ifname} up`"
        )));
    }

    if let Some(fd) = config.fd {
        if let Some(mtu) = link.mtu
            && mtu as usize != CANFD_MTU
        {
            return Err(Error::InvalidConfig(format!(
                "{ifname} is not in CAN FD mode (MTU {mtu}); enable it with \
                     `ip link set {ifname} type can ... fd on` (hardware) or \
                     `ip link set {ifname} mtu 72` (vcan)"
            )));
        }
        let want = fd
            .data_timing
            .map(|t| t.bitrate())
            .unwrap_or(fd.data_bitrate);
        if let Some(have) = link.data_bitrate
            && have != 0
            && !close_enough(have, want)
        {
            return Err(Error::InvalidConfig(format!(
                "{ifname} has a CAN FD data bitrate of {have} bit/s, not {want}; change \
                     it with `ip link set {ifname} type can ... dbitrate {want} fd on`"
            )));
        }
    }

    if config.listen_only && link.listen_only == Some(false) {
        return Err(Error::InvalidConfig(format!(
            "{ifname} is not in listen-only mode; enable it with \
             `ip link set {ifname} type can ... listen-only on`"
        )));
    }
    Ok(())
}

/// Bitrates match within 1 %, since the kernel reports the rate its
/// computed timing actually achieves.
fn close_enough(have: u32, want: u32) -> bool {
    have.abs_diff(want) <= want / 100
}

#[cfg(test)]
mod tests {
    use super::*;
    use canbus_core::{Brs, ExtendedId, StandardId, Timing};

    fn round_trip(msg: &CanMessage) -> CanMessage {
        let (raw, size) = to_raw(msg).unwrap();
        from_raw(&raw, size, None, false).unwrap()
    }

    #[test]
    fn classic_frames_round_trip() {
        let std = CanMessage::new(StandardId::new(0x123).unwrap(), &[1, 2, 3]).unwrap();
        let (raw, size) = to_raw(&std).unwrap();
        assert_eq!((raw.can_id, raw.len, size), (0x123, 3, CAN_MTU));
        assert_eq!(round_trip(&std), std);

        let ext = CanMessage::new(ExtendedId::new(0x1ABC_DEF0).unwrap(), &[9; 8]).unwrap();
        let (raw, _) = to_raw(&ext).unwrap();
        assert_eq!(raw.can_id, 0x1ABC_DEF0 | CAN_EFF_FLAG);
        assert_eq!(round_trip(&ext), ext);
    }

    #[test]
    fn remote_frames_round_trip() {
        let rtr = CanMessage::new_remote(StandardId::new(0x10).unwrap(), 4).unwrap();
        let (raw, size) = to_raw(&rtr).unwrap();
        assert_eq!(
            (raw.can_id, raw.len, size),
            (0x10 | CAN_RTR_FLAG, 4, CAN_MTU)
        );
        let back = round_trip(&rtr);
        assert!(back.is_remote());
        assert_eq!((back.id(), back.len()), (0x10, 4));
    }

    #[test]
    fn fd_frames_round_trip_with_flags() {
        let payload: Vec<u8> = (0..21).collect();
        let msg = CanMessage::new_fd(StandardId::new(0x55).unwrap(), &payload, Brs::On).unwrap();
        let (raw, size) = to_raw(&msg).unwrap();
        assert_eq!(size, CANFD_MTU);
        assert_eq!(raw.len, 24, "rounded up to a valid FD length");
        assert_eq!(raw.flags, CANFD_FDF | CANFD_BRS);
        let back = round_trip(&msg);
        assert!(back.is_fd() && back.flags().contains(MessageFlags::BRS));
        assert_eq!(back.len(), 24);
        assert_eq!(&back.data()[..21], &payload[..]);
    }

    #[test]
    fn received_frames_carry_timestamp_and_echo() {
        let msg = CanMessage::new(StandardId::new(1).unwrap(), &[]).unwrap();
        let (raw, size) = to_raw(&msg).unwrap();
        let t = Duration::from_millis(1234);
        let back = from_raw(&raw, size, Some(t), true).unwrap();
        assert_eq!(back.timestamp(), Some(t));
        assert!(back.is_echo());
    }

    #[test]
    fn error_frames_decode_class_and_details() {
        let mut raw = RawFrame {
            can_id: CAN_ERR_FLAG | CAN_ERR_PROT | CAN_ERR_CRTL,
            len: 8,
            ..RawFrame::default()
        };
        raw.data[1] = CAN_ERR_CRTL_RX_OVERFLOW;
        raw.data[2] = CAN_ERR_PROT_STUFF | CAN_ERR_PROT_BIT1;
        raw.data[3] = CAN_ERR_PROT_LOC_CRC_SEQ;
        let msg = from_raw(&raw, CAN_MTU, None, false).unwrap();
        assert!(msg.is_error_frame());
        assert_eq!(msg.id(), CAN_ERR_PROT | CAN_ERR_CRTL);
        let f = msg.flags();
        for flag in [
            MessageFlags::ERR_HW_OVERRUN,
            MessageFlags::ERR_STUFF,
            MessageFlags::ERR_BIT1,
            MessageFlags::ERR_CRC,
        ] {
            assert!(f.contains(flag), "{flag:?}");
        }
        assert!(!f.contains(MessageFlags::ERR_FORM));
    }

    #[test]
    fn sending_error_frames_is_rejected() {
        let raw = RawFrame {
            can_id: CAN_ERR_FLAG,
            ..RawFrame::default()
        };
        let msg = from_raw(&raw, CAN_MTU, None, false).unwrap();
        assert!(matches!(to_raw(&msg), Err(Error::InvalidFrame(_))));
    }

    #[test]
    fn odd_sizes_are_rejected() {
        assert!(from_raw(&RawFrame::default(), 8, None, false).is_err());
    }

    #[test]
    fn filters_map_to_kernel_pairs() {
        assert_eq!(
            kernel_filters(&[Filter::standard(0x123), Filter::extended(0x1234_5678)]),
            Some(vec![
                (0x123, CAN_SFF_MASK | CAN_EFF_FLAG),
                (0x1234_5678 | CAN_EFF_FLAG, CAN_EFF_MASK | CAN_EFF_FLAG),
            ])
        );
        let aligned = Filter::Range {
            from: 0x100,
            to: 0x10F,
            extended: false,
        };
        assert_eq!(
            kernel_filters(&[aligned]),
            Some(vec![(0x100, 0x7F0 | CAN_EFF_FLAG)])
        );
        let unaligned = Filter::Range {
            from: 0x101,
            to: 0x10F,
            extended: false,
        };
        assert_eq!(kernel_filters(&[aligned, unaligned]), None);
        assert_eq!(kernel_filters(&[]), Some(vec![]));
        assert_eq!(kernel_filters(&vec![Filter::standard(1); 513]), None);
    }

    fn cfg() -> BusConfig {
        BusConfig::new(crate::NAME, "can0")
    }

    #[test]
    fn link_check_accepts_matching_or_unreported_settings() {
        let vcan = LinkParams {
            mtu: Some(72),
            ..LinkParams::default()
        };
        let config = cfg().bitrate(500_000).fd(2_000_000).listen_only(true);
        assert!(check_link("vcan0", &config, &vcan).is_ok());

        let hw = LinkParams {
            bitrate: Some(500_000),
            data_bitrate: Some(2_000_000),
            listen_only: Some(false),
            mtu: Some(72),
        };
        assert!(check_link("can0", &cfg().bitrate(500_000).fd(2_000_000), &hw).is_ok());
        assert!(
            check_link("can0", &cfg(), &hw).is_ok(),
            "no bitrate asked for"
        );
        let near = LinkParams {
            bitrate: Some(83_300),
            ..hw
        };
        assert!(check_link("can0", &cfg().bitrate(83_333), &near).is_ok());
    }

    #[test]
    fn link_check_reports_mismatches() {
        let hw = LinkParams {
            bitrate: Some(250_000),
            data_bitrate: Some(1_000_000),
            listen_only: Some(false),
            mtu: Some(16),
        };
        let err = |config: BusConfig| match check_link("can0", &config, &hw) {
            Err(Error::InvalidConfig(m)) => m,
            other => panic!("expected InvalidConfig, got {other:?}"),
        };
        assert!(err(cfg().bitrate(500_000)).contains("bitrate 500000"));
        let timing = Timing {
            clock_hz: 8_000_000,
            brp: 1,
            tseg1: 12,
            tseg2: 3,
            sjw: 1,
        };
        assert!(err(cfg().timing(timing)).contains("not 500000"));
        assert!(err(cfg().fd(2_000_000)).contains("CAN FD"));
        assert!(err(cfg().listen_only(true)).contains("listen-only"));

        let fd_hw = LinkParams {
            mtu: Some(72),
            ..hw
        };
        assert!(
            check_link("can0", &cfg().fd(2_000_000), &fd_hw)
                .unwrap_err()
                .to_string()
                .contains("dbitrate")
        );
    }
}
