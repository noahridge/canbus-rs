//! Parsing and opening buses, and the value parsers for options.

use std::collections::HashSet;
use std::time::Duration;

use canbus::logs::TimeZone;
use canbus::{
    Bus, BusConfig, CAN_EXT_ID_MAX, CAN_STD_ID_MAX, CanBus, CanMessage, Filter, config_from_env,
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
/// candump-style filters: `socketcan:can0,123:7FF,400~700`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BusArg {
    pub interface: String,
    pub channel: String,
    pub filters: Vec<IdFilter>,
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
    let filters = parts.map(id_filter).collect::<Result<_, _>>()?;
    Ok(BusArg {
        interface: interface.into(),
        channel: channel.into(),
        filters,
    })
}

/// A candump-style ID filter: `id:mask` passes frames where
/// `id & mask == frame_id & mask`, `id~mask` the others. A bare `id` is
/// that ID exactly. When ID and mask are both written with 8 digits (or a
/// bare ID with more than 3), only extended frames match; otherwise the
/// mask applies to standard and extended frames alike, as in candump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdFilter {
    code: u32,
    mask: u32,
    invert: bool,
    /// `Some(true)`: extended frames only; `Some(false)`: standard only.
    extended: Option<bool>,
}

impl IdFilter {
    pub(crate) fn matches(&self, msg: &CanMessage) -> bool {
        if msg.is_error_frame() {
            return true;
        }
        let hit = self.extended.is_none_or(|e| e == msg.is_extended())
            && msg.id() & self.mask == self.code & self.mask;
        hit != self.invert
    }

    /// The same filter for the bus to apply in hardware, if it can be
    /// written as one.
    fn hardware(&self) -> Option<Vec<Filter>> {
        if self.invert {
            return None;
        }
        let one = |extended: bool| {
            let max = if extended {
                CAN_EXT_ID_MAX
            } else {
                CAN_STD_ID_MAX
            };
            Filter::CodeMask {
                code: self.code & max,
                mask: self.mask & max,
                extended,
            }
        };
        Some(match self.extended {
            Some(e) => vec![one(e)],
            None => vec![one(false), one(true)],
        })
    }
}

fn id_filter(s: &str) -> Result<IdFilter, String> {
    let hex = |v: &str| {
        (!v.is_empty() && v.len() <= 8)
            .then(|| u32::from_str_radix(v, 16).ok())
            .flatten()
            .filter(|n| *n <= CAN_EXT_ID_MAX)
            .ok_or_else(|| format!("filter `{s}`: `{v}` isn't a CAN ID in hex"))
    };
    let (id, mask, invert) = if let Some((id, mask)) = s.split_once(':') {
        (id, Some(mask), false)
    } else if let Some((id, mask)) = s.split_once('~') {
        (id, Some(mask), true)
    } else {
        (s, None, false)
    };
    let code = hex(id)?;
    let (mask, extended) = match mask {
        Some(m) => {
            let ext = id.len() == 8 && m.len() == 8;
            (hex(m)?, ext.then_some(true))
        }
        None if id.len() > 3 || code > CAN_STD_ID_MAX => (CAN_EXT_ID_MAX, Some(true)),
        None => (CAN_STD_ID_MAX, Some(false)),
    };
    Ok(IdFilter {
        code,
        mask,
        invert,
        extended,
    })
}

/// An open bus and the name to show and log it under.
pub(crate) struct Opened {
    pub bus: Bus,
    pub name: String,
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
        vec![(config, &[][..])]
    } else {
        buses
            .iter()
            .map(|b| {
                (
                    BusConfig::new(b.interface.clone(), b.channel.clone()),
                    &b.filters[..],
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
        .map(|(config, filters)| {
            let config = options.apply(config);
            let name = if unique {
                config.channel.clone()
            } else {
                format!("{}:{}", config.interface, config.channel)
            };
            let mut bus = Bus::open(&config)
                .map_err(|e| format!("can't open {}:{}: {e}", config.interface, config.channel))?;
            let hardware: Option<Vec<Filter>> = filters
                .iter()
                .map(IdFilter::hardware)
                .collect::<Option<Vec<_>>>()
                .map(|v| v.concat());
            if let Some(hw) = hardware.filter(|f| !f.is_empty()) {
                bus.set_filters(&hw)?;
            }
            Ok(Opened { bus, name })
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
    let (h, m) = match rest.split_once(':') {
        Some((h, m)) => (h, m),
        None if rest.len() == 4 => rest.split_at(2),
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
    use canbus::{ExtendedId, StandardId};

    fn std(id: u16) -> CanMessage {
        CanMessage::new(StandardId::new(id).unwrap(), &[]).unwrap()
    }
    fn ext(id: u32) -> CanMessage {
        CanMessage::new(ExtendedId::new(id).unwrap(), &[]).unwrap()
    }

    #[test]
    fn buses_and_filters() {
        let b = bus_arg("socketcan:can0,123:7FF,400~700,12345678:1FFFFFFF,1AB").unwrap();
        assert_eq!(
            (b.interface.as_str(), b.channel.as_str()),
            ("socketcan", "can0")
        );
        let [exact, inverted, extended, bare] = b.filters[..] else {
            panic!("{b:?}")
        };
        assert!(exact.matches(&std(0x123)) && exact.matches(&ext(0x123)));
        assert!(!exact.matches(&std(0x124)));
        assert!(!inverted.matches(&std(0x456)) && inverted.matches(&std(0x123)));
        assert!(extended.matches(&ext(0x1234_5678)) && !extended.matches(&std(0x678)));
        assert!(bare.matches(&std(0x1AB)) && !bare.matches(&ext(0x1AB)));
        assert_eq!(bus_arg("pcan:PCAN_USBBUS1").unwrap().filters, []);
        for bad in ["can0", ":x", "kvaser:", "v:x,12G", "v:x,123:"] {
            assert!(bus_arg(bad).is_err(), "{bad}");
        }
        // Error frames always pass.
        let err = CanMessage::from_raw(0, &[], 0, canbus::MessageFlags::ERROR_FRAME, None);
        assert!(inverted.matches(&err) && exact.matches(&err));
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
}
