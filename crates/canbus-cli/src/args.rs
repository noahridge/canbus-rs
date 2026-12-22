//! Parsing and opening buses, and the value parsers for options.

use std::collections::HashSet;
use std::time::Duration;

use canbus::logs::TimeZone;
use canbus::{
    Bus, BusConfig, CAN_EXT_ID_MAX, CAN_STD_ID_MAX, CanBus, CanMessage, ExtendedId, Filter,
    StandardId, config_from_env,
};
use clap::Args;

use crate::Result;

/// Settings for every bus a command opens.
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct BusOptions {
    /// Nominal bitrate in bit/s, such as 500000 or 500k (default: the
    /// interface's)
    #[arg(short, long, value_parser = rate, help_heading = "Bus")]
    bitrate: Option<u32>,
    /// CAN FD data bitrate in bit/s, such as 2M; enables CAN FD
    #[arg(short = 'D', long, value_parser = rate, help_heading = "Bus")]
    data_bitrate: Option<u32>,
    /// Open the buses listen-only
    #[arg(long, help_heading = "Bus")]
    listen_only: bool,
    /// An interface-specific option (repeatable)
    #[arg(short = 'O', long = "option", value_name = "KEY=VALUE", value_parser = key_value, help_heading = "Bus")]
    options: Vec<(String, String)>,
}

/// A bus on the command line: `INTERFACE:CHANNEL`, for `dump` followed by
/// candump-style filters: `socketcan:can0,123:7FF,400~700`, and `j` to
/// require every filter instead of any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BusArg {
    pub interface: String,
    pub channel: String,
    pub filters: Vec<IdFilter>,
    /// `j`: a frame must pass every filter (candump's
    /// `CAN_RAW_JOIN_FILTERS`), not just one.
    pub join: bool,
}

impl BusArg {
    /// True if `msg` passes this bus's filters (or there are none). Error
    /// frames always pass.
    pub(crate) fn passes(&self, msg: &CanMessage) -> bool {
        if self.filters.is_empty() || msg.is_error_frame() {
            return true;
        }
        if self.join {
            self.filters.iter().all(|f| f.matches(msg))
        } else {
            self.filters.iter().any(|f| f.matches(msg))
        }
    }
}

/// Parse a [`BusArg`].
pub(crate) fn bus_arg(s: &str) -> Result<BusArg, String> {
    let mut parts = s.split(',');
    let spec = parts.next().unwrap_or_default();
    let (interface, channel) = spec
        .split_once(':')
        .filter(|(i, c)| !i.is_empty() && !c.is_empty())
        .ok_or_else(|| {
            format!("`{spec}`: expected INTERFACE:CHANNEL, such as socketcan:can0 or kvaser:0")
        })?;
    let mut filters = Vec::new();
    let mut join = false;
    for part in parts {
        if part.eq_ignore_ascii_case("j") {
            join = true;
        } else if part.starts_with('#') {
            return Err(format!(
                "filter `{part}`: error frame masks aren't supported; error frames are always shown"
            ));
        } else {
            filters.push(id_filter(part)?);
        }
    }
    Ok(BusArg {
        interface: interface.into(),
        channel: channel.into(),
        filters,
        join,
    })
}

/// SocketCAN's flag bits in a CAN ID (`<linux/can.h>`), which candump
/// filters compare too.
const CAN_EFF_FLAG: u32 = 0x8000_0000;
const CAN_RTR_FLAG: u32 = 0x4000_0000;
const CAN_ERR_FLAG: u32 = 0x2000_0000;

/// A candump ID filter, on SocketCAN's 32-bit `can_id` (ID plus the EFF and
/// RTR flags):
/// - `id:mask` passes frames where `can_id & mask == id & mask`;
/// - `id~mask` passes the frames that would not;
/// - an 8-digit `id` sets the EFF flag, so a mask with that bit
///   (`12345678:DFFFFFFF`) matches extended frames only, while
///   `123:7FF` matches standard and extended frames alike.
///
/// A bare `id` (not in candump) is that ID exactly: standard for up to 3
/// digits, extended for more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdFilter {
    code: u32,
    mask: u32,
    invert: bool,
}

impl IdFilter {
    pub(crate) fn matches(&self, msg: &CanMessage) -> bool {
        if msg.is_error_frame() {
            return true;
        }
        let mut can_id = msg.id();
        if msg.is_extended() {
            can_id |= CAN_EFF_FLAG;
        }
        if msg.is_remote() {
            can_id |= CAN_RTR_FLAG;
        }
        let hit = can_id & self.mask == self.code & self.mask;
        hit != self.invert
    }

    /// Hardware filters that pass at least what this filter passes, if the
    /// bus filters can express it. Frames are still checked in software,
    /// which also applies the RTR bit bus filters don't have.
    fn hardware(&self) -> Option<Vec<Filter>> {
        if self.invert {
            return None;
        }
        // Masking the code to the ID width can't lose a match: the bits
        // cut off are zero in every ID.
        let one = |extended: bool| {
            if extended {
                let code = ExtendedId::new(self.code & CAN_EXT_ID_MAX)?;
                Some(Filter::extended_mask(code, self.mask))
            } else {
                let code = StandardId::new(u16::try_from(self.code & CAN_STD_ID_MAX).ok()?)?;
                let mask = u16::try_from(self.mask & CAN_STD_ID_MAX).ok()?;
                Some(Filter::standard_mask(code, mask))
            }
        };
        if self.mask & CAN_EFF_FLAG != 0 {
            Some(vec![one(self.code & CAN_EFF_FLAG != 0)?])
        } else {
            Some(vec![one(false)?, one(true)?])
        }
    }
}

fn id_filter(s: &str) -> Result<IdFilter, String> {
    let hex = |v: &str| {
        (!v.is_empty() && v.len() <= 8)
            .then(|| u32::from_str_radix(v, 16).ok())
            .flatten()
            .ok_or_else(|| format!("filter `{s}`: `{v}` isn't a hex number of up to 8 digits"))
    };
    let (id, mask, invert) = if let Some((id, mask)) = s.split_once(':') {
        (id, Some(mask), false)
    } else if let Some((id, mask)) = s.split_once('~') {
        (id, Some(mask), true)
    } else {
        (s, None, false)
    };
    let mut code = hex(id)?;
    let mask = match mask {
        Some(m) => {
            if id.len() == 8 {
                code |= CAN_EFF_FLAG;
            }
            hex(m)? & !CAN_ERR_FLAG
        }
        None => {
            // That ID exactly, data or remote frame.
            if id.len() > 3 || code > CAN_STD_ID_MAX {
                if code > CAN_EXT_ID_MAX {
                    return Err(format!("filter `{s}`: an extended ID has 29 bits"));
                }
                code |= CAN_EFF_FLAG;
                CAN_EFF_FLAG | CAN_EXT_ID_MAX
            } else {
                CAN_EFF_FLAG | CAN_STD_ID_MAX
            }
        }
    };
    Ok(IdFilter { code, mask, invert })
}

/// Join hardware filters for a bus: none if any filter needs software, or
/// if the filters are joined (bus filters accept any, not all).
fn hardware_filters(bus: &BusArg) -> Option<Vec<Filter>> {
    if bus.join {
        return None;
    }
    bus.filters
        .iter()
        .map(IdFilter::hardware)
        .collect::<Option<Vec<_>>>()
        .map(|v| v.concat())
}

/// An open bus and the name to show and log it under.
pub(crate) struct Opened {
    pub bus: Bus,
    pub name: String,
    /// `interface:channel`.
    pub spec: String,
}

/// Open `buses` (or the bus the `CAN_*` variables describe, if there are
/// none) with `options`. Filters given with a bus are set on it when the
/// hardware can apply them; callers still check them with
/// [`IdFilter::matches`].
pub(crate) fn open(buses: &[BusArg], options: &BusOptions) -> Result<Vec<Opened>> {
    let configs = if buses.is_empty() {
        let config = config_from_env().map_err(|e| {
            format!("no bus given: name one as INTERFACE:CHANNEL, or set CAN_INTERFACE and CAN_CHANNEL ({e})")
        })?;
        vec![(config, None)]
    } else {
        buses
            .iter()
            .map(|b| {
                (
                    BusConfig::new(b.interface.clone(), b.channel.clone()),
                    Some(b),
                )
            })
            .collect()
    };
    // Log under the channel name, or `interface:channel` when two buses
    // share a channel name.
    let mut seen = HashSet::new();
    let unique = configs.iter().all(|(c, _)| seen.insert(c.channel.clone()));
    configs
        .into_iter()
        .map(|(config, arg)| {
            let config = options.apply(config);
            let spec = format!("{}:{}", config.interface, config.channel);
            let name = if unique {
                config.channel.clone()
            } else {
                spec.clone()
            };
            let mut bus = Bus::open(&config).map_err(|e| format!("can't open {spec}: {e}"))?;
            if let Some(hw) = arg.and_then(hardware_filters).filter(|f| !f.is_empty()) {
                bus.set_filters(&hw)?;
            }
            Ok(Opened { bus, name, spec })
        })
        .collect()
}

impl BusOptions {
    fn apply(&self, mut config: BusConfig) -> BusConfig {
        if let Some(b) = self.bitrate {
            config = config.bitrate(b);
        }
        if let Some(d) = self.data_bitrate {
            config = config.fd(d);
        }
        if self.listen_only {
            config = config.listen_only(true);
        }
        for (k, v) in &self.options {
            config = config.option(k.clone(), v.clone());
        }
        config
    }
}

fn key_value(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, v)| (k.into(), v.into()))
        .ok_or_else(|| format!("`{s}`: expected KEY=VALUE"))
}

/// Split a number from its unit: `500k` is `(500.0, "k")`.
fn number_unit(s: &str) -> Option<(f64, &str)> {
    let s = s.trim();
    let at = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let n: f64 = s[..at].parse().ok()?;
    (n.is_finite() && n >= 0.0).then_some((n, s[at..].trim()))
}

/// A bitrate: `500000`, `500k`, `1M`.
pub(crate) fn rate(s: &str) -> Result<u32, String> {
    let bad = || format!("`{s}`: expected a bitrate such as 500000, 500k or 2M");
    let (n, unit) = number_unit(s).ok_or_else(bad)?;
    let scale = match unit {
        "" => 1.0,
        "k" | "K" => 1e3,
        "M" => 1e6,
        _ => return Err(bad()),
    };
    let v = (n * scale).round();
    if v < 1.0 || v > f64::from(u32::MAX) {
        return Err(bad());
    }
    Ok(v as u32)
}

/// A size in bytes: `1000000`, `500k`, `10M`, `1G`, or binary `64Ki`,
/// `10MiB`.
pub(crate) fn size(s: &str) -> Result<u64, String> {
    let bad = || format!("`{s}`: expected a size such as 10M, 500k or 64KiB");
    let (n, unit) = number_unit(s).ok_or_else(bad)?;
    let unit = unit.strip_suffix('B').unwrap_or(unit);
    let scale = match unit {
        "" => 1.0,
        "k" | "K" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "Ki" => 1024.0,
        "Mi" => 1024.0 * 1024.0,
        "Gi" => 1024.0 * 1024.0 * 1024.0,
        _ => return Err(bad()),
    };
    let v = (n * scale).round();
    if v < 1.0 || v >= u64::MAX as f64 {
        return Err(bad());
    }
    Ok(v as u64)
}

/// A duration: `90` (seconds), `1.5s`, `250ms`, `10m`, `2h`.
pub(crate) fn duration(s: &str) -> Result<Duration, String> {
    let bad = || format!("`{s}`: expected a duration such as 30s, 250ms, 10m or 2h");
    let (n, unit) = number_unit(s).ok_or_else(bad)?;
    let secs = match unit {
        "" | "s" => n,
        "ms" => n / 1e3,
        "us" | "µs" => n / 1e6,
        "m" | "min" => n * 60.0,
        "h" => n * 3600.0,
        _ => return Err(bad()),
    };
    Duration::try_from_secs_f64(secs).map_err(|_| bad())
}

/// A replay speed factor: `2`, `0.5`, or `max` to send back to back.
pub(crate) fn speed(s: &str) -> Result<f64, String> {
    if s.eq_ignore_ascii_case("max") || s.eq_ignore_ascii_case("inf") {
        return Ok(f64::INFINITY);
    }
    s.parse::<f64>().ok().filter(|f| *f > 0.0).ok_or_else(|| {
        format!("`{s}`: expected a speed factor above 0, such as 2 or 0.5, or `max`")
    })
}

/// A time zone: `local`, `utc`, or an offset `+02:00`, `-7`, `+0530`.
pub(crate) fn zone(s: &str) -> Result<TimeZone, String> {
    let bad = || format!("`{s}`: expected local, utc or an offset such as +02:00");
    match s.to_ascii_lowercase().as_str() {
        "local" => return Ok(TimeZone::Local),
        "utc" | "z" => return Ok(TimeZone::Utc),
        _ => {}
    }
    let (sign, rest) = match s.as_bytes().first() {
        Some(b'+') => (1, &s[1..]),
        Some(b'-') => (-1, &s[1..]),
        _ => return Err(bad()),
    };
    // Only ASCII digits and ':' may follow the sign. Besides rejecting
    // non-numeric offsets, this ensures every byte boundary is a char
    // boundary, so slicing the fixed-width `HHMM` form is always safe.
    if !rest.bytes().all(|b| b.is_ascii_digit() || b == b':') {
        return Err(bad());
    }
    let (h, m) = match rest.split_once(':') {
        Some((h, m)) => (h, m),
        None if rest.len() == 4 => rest.split_at_checked(2).ok_or_else(bad)?,
        None => (rest, "0"),
    };
    let (h, m): (i32, i32) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
    if !(0..=23).contains(&h) || !(0..60).contains(&m) {
        return Err(bad());
    }
    Ok(TimeZone::Offset(sign * (h * 3600 + m * 60)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid(id: u16) -> StandardId {
        StandardId::new(id).unwrap()
    }
    fn std(id: u16) -> CanMessage {
        CanMessage::new(StandardId::new(id).unwrap(), &[]).unwrap()
    }
    fn ext(id: u32) -> CanMessage {
        CanMessage::new(ExtendedId::new(id).unwrap(), &[]).unwrap()
    }

    fn remote(id: u16) -> CanMessage {
        CanMessage::new_remote(StandardId::new(id).unwrap(), 0).unwrap()
    }

    #[test]
    fn buses_and_filters() {
        let b = bus_arg("socketcan:can0,123:7FF,400~700,12345678:DFFFFFFF,1AB").unwrap();
        assert_eq!(
            (b.interface.as_str(), b.channel.as_str(), b.join),
            ("socketcan", "can0", false)
        );
        let [masked, inverted, extended, bare] = b.filters[..] else {
            panic!("{b:?}")
        };
        // As in candump, a mask without the EFF bit matches both formats.
        assert!(masked.matches(&std(0x123)) && masked.matches(&ext(0x123)));
        assert!(!masked.matches(&std(0x124)));
        assert!(!inverted.matches(&std(0x456)) && inverted.matches(&std(0x123)));
        assert!(extended.matches(&ext(0x1234_5678)) && !extended.matches(&std(0x678)));
        assert!(bare.matches(&std(0x1AB)) && bare.matches(&remote(0x1AB)));
        assert!(!bare.matches(&ext(0x1AB)));
        assert_eq!(bus_arg("pcan:PCAN_USBBUS1").unwrap().filters, []);
        for bad in [
            "can0",
            ":x",
            "kvaser:",
            "v:x,12G",
            "v:x,123:",
            "v:x,#FF",
            "v:x,123456789",
        ] {
            assert!(bus_arg(bad).is_err(), "{bad}");
        }
        // Error frames always pass.
        let err = CanMessage::new_error(canbus::MessageFlags::ERR_STUFF);
        assert!(inverted.matches(&err) && masked.matches(&err) && b.passes(&err));
    }

    #[test]
    fn candump_filter_examples() {
        // candump's help: 12345678:DFFFFFFF matches only extended 12345678.
        let f = id_filter("12345678:DFFFFFFF").unwrap();
        assert!(f.matches(&ext(0x1234_5678)) && !f.matches(&ext(0x1234_5679)));
        // An 8-digit ID without EFF in the mask matches standard frames too.
        let f = id_filter("00000123:000007FF").unwrap();
        assert!(f.matches(&std(0x123)) && f.matches(&ext(0x123)));
        // The RTR bit: 123:C00007FF passes standard data frames only.
        let f = id_filter("123:C00007FF").unwrap();
        assert!(f.matches(&std(0x123)) && !f.matches(&remote(0x123)));
        assert!(!f.matches(&ext(0x123)));
        assert_eq!(f.hardware(), Some(vec![Filter::standard(sid(0x123))]));
        // Joined filters must all pass.
        let b = bus_arg("v:x,100:700,j,7F:7F").unwrap();
        assert!(b.join);
        assert!(b.passes(&std(0x17F)) && !b.passes(&std(0x170)));
        assert!(!bus_arg("v:x,100:700,7F:7F").unwrap().passes(&std(0x200)));
        assert_eq!(hardware_filters(&b), None);
    }

    #[test]
    fn hardware_filters_cover_the_software_ones() {
        let hw = |s: &str| id_filter(s).unwrap().hardware();
        assert_eq!(
            hw("123:7FF"),
            Some(vec![
                Filter::standard_mask(sid(0x123), 0x7FF),
                Filter::extended_mask(ExtendedId::new(0x123).unwrap(), 0x7FF),
            ])
        );
        assert_eq!(
            hw("12345678:DFFFFFFF"),
            Some(vec![Filter::extended(
                ExtendedId::new(0x1234_5678).unwrap()
            )])
        );
        assert_eq!(hw("1AB"), Some(vec![Filter::standard(sid(0x1AB))]));
        assert_eq!(hw("123~7FF"), None);
    }

    #[test]
    fn values() {
        assert_eq!(rate("500k"), Ok(500_000));
        assert_eq!(rate("2M"), Ok(2_000_000));
        assert_eq!(rate("125000"), Ok(125_000));
        assert!(rate("fast").is_err() && rate("0").is_err());
        assert_eq!(size("10M"), Ok(10_000_000));
        assert_eq!(size("64KiB"), Ok(65_536));
        assert_eq!(size("1.5k"), Ok(1500));
        assert!(size("10X").is_err());
        assert_eq!(duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("250ms"), Ok(Duration::from_millis(250)));
        assert_eq!(duration("1.5h"), Ok(Duration::from_secs(5400)));
        assert!(duration("-1s").is_err() && duration("soon").is_err());
        assert_eq!(speed("max"), Ok(f64::INFINITY));
        assert!(speed("0").is_err());
        assert_eq!(zone("utc"), Ok(TimeZone::Utc));
        assert_eq!(zone("+02:00"), Ok(TimeZone::Offset(7200)));
        assert_eq!(zone("-7"), Ok(TimeZone::Offset(-25200)));
        assert_eq!(zone("+0530"), Ok(TimeZone::Offset(19800)));
        assert!(zone("+25:00").is_err() && zone("mars").is_err());
        assert_eq!(key_value("a=b=c"), Ok(("a".into(), "b=c".into())));
        assert!(key_value("=x").is_err());
    }

    #[test]
    fn time_zones() {
        assert_eq!(zone("local"), Ok(TimeZone::Local));
        assert_eq!(zone("LOCAL"), Ok(TimeZone::Local));
        assert_eq!(zone("utc"), Ok(TimeZone::Utc));
        assert_eq!(zone("UTC"), Ok(TimeZone::Utc));
        assert_eq!(zone("z"), Ok(TimeZone::Utc));
        assert_eq!(zone("+02:00"), Ok(TimeZone::Offset(7200)));
        assert_eq!(zone("-05:30"), Ok(TimeZone::Offset(-19800)));
        assert_eq!(zone("+0530"), Ok(TimeZone::Offset(19800)));
        assert_eq!(zone("-7"), Ok(TimeZone::Offset(-25200)));
        assert_eq!(zone("+02"), Ok(TimeZone::Offset(7200)));
        assert_eq!(zone("+00:00"), Ok(TimeZone::Offset(0)));

        for bad in [
            "+a€", // 4 bytes, but a multi-byte char straddles the split
            "-a€",
            "+€€€",
            "+02:€",
            "+€2:00",
            "+",
            "-",
            "+02000",
            "02:00",
            "+ 2:00",
            "+2a:00",
            "+02:6x",
            "+25:00",
            "+02:60",
            "mars",
            "locál",
        ] {
            assert_eq!(
                zone(bad).unwrap_err(),
                format!("`{bad}`: expected local, utc or an offset such as +02:00"),
                "{bad}"
            );
        }
    }
}
