//! Receive filters.

use core::ops::RangeInclusive;

use embedded_can::{ExtendedId, Id, StandardId};

use crate::frame::{CAN_EXT_ID_MAX, CAN_STD_ID_MAX, CanMessage};

/// A receive filter. A bus with several filters accepts a frame if **any**
/// filter matches; an empty filter list accepts everything.
///
/// Filters apply to the frame's identifier and format (standard or
/// extended). Error frames always pass, so bus errors are never hidden.
///
/// A filter is built from typed IDs ([`StandardId`], [`ExtendedId`]), so it
/// can only name IDs that exist: `Filter::standard` can't be given `0x900`
/// and quietly match `0x100`. Its fields are private for the same reason;
/// backends read them with [`Filter::kind`] and [`Filter::is_extended`].
///
/// ```
/// use canbus_core::{ExtendedId, Filter, StandardId};
///
/// let id = |raw| StandardId::new(raw).expect("11-bit ID");
/// let filters = [
///     Filter::standard(id(0x7E8)),
///     Filter::standard_range(id(0x100)..=id(0x1FF)),
///     Filter::extended_mask(ExtendedId::new(0x18DA_F100).unwrap(), 0x1FFF_FF00),
/// ];
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Filter {
    kind: FilterKind,
    extended: bool,
}

/// What a [`Filter`] compares, as raw IDs for backends to program into
/// hardware. The values always fit the filter's ID format.
///
/// Further kinds may be added, so backends should treat a kind they don't
/// know as one they can't apply in hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FilterKind {
    /// Accept IDs where `id & mask == code & mask`.
    CodeMask {
        /// Bits the ID must have where `mask` is set.
        code: u32,
        /// Which ID bits are compared.
        mask: u32,
    },
    /// Accept IDs in the inclusive range `from..=to`. Empty (matching
    /// nothing) if `from > to`.
    Range {
        /// Lowest accepted ID.
        from: u32,
        /// Highest accepted ID.
        to: u32,
    },
}

impl Filter {
    /// A filter accepting exactly `id`, standard or extended.
    pub fn exact(id: impl Into<Id>) -> Self {
        match id.into() {
            Id::Standard(id) => Self::standard(id),
            Id::Extended(id) => Self::extended(id),
        }
    }

    /// A filter accepting exactly one standard ID.
    pub fn standard(id: StandardId) -> Self {
        Self::code_mask(u32::from(id.as_raw()), CAN_STD_ID_MAX, false)
    }

    /// A filter accepting exactly one extended ID.
    pub fn extended(id: ExtendedId) -> Self {
        Self::code_mask(id.as_raw(), CAN_EXT_ID_MAX, true)
    }

    /// Standard IDs where `id & mask == code & mask`. Mask bits above the
    /// 11 ID bits can't change what matches, so they are cleared.
    pub fn standard_mask(code: StandardId, mask: u16) -> Self {
        Self::code_mask(u32::from(code.as_raw()), u32::from(mask), false)
    }

    /// Extended IDs where `id & mask == code & mask`. Mask bits above the
    /// 29 ID bits can't change what matches, so they are cleared.
    pub fn extended_mask(code: ExtendedId, mask: u32) -> Self {
        Self::code_mask(code.as_raw(), mask, true)
    }

    /// Standard IDs in `ids`, inclusive. An empty range matches nothing.
    pub fn standard_range(ids: RangeInclusive<StandardId>) -> Self {
        let (from, to) = ids.into_inner();
        Self::range(u32::from(from.as_raw()), u32::from(to.as_raw()), false)
    }

    /// Extended IDs in `ids`, inclusive. An empty range matches nothing.
    pub fn extended_range(ids: RangeInclusive<ExtendedId>) -> Self {
        let (from, to) = ids.into_inner();
        Self::range(from.as_raw(), to.as_raw(), true)
    }

    // The only constructors of the fields: callers pass in-range IDs.
    fn code_mask(code: u32, mask: u32, extended: bool) -> Self {
        let mask = mask & id_bits(extended);
        Filter {
            kind: FilterKind::CodeMask { code, mask },
            extended,
        }
    }

    fn range(from: u32, to: u32, extended: bool) -> Self {
        Filter {
            kind: FilterKind::Range { from, to },
            extended,
        }
    }

    /// What this filter compares.
    pub fn kind(&self) -> FilterKind {
        self.kind
    }

    /// True if this filter applies to extended (29-bit) frames, false for
    /// standard (11-bit) frames.
    pub fn is_extended(&self) -> bool {
        self.extended
    }

    /// True if this filter accepts `msg`.
    pub fn matches(&self, msg: &CanMessage) -> bool {
        if msg.is_error_frame() {
            return true;
        }
        if msg.is_extended() != self.extended {
            return false;
        }
        let id = msg.id();
        match self.kind {
            FilterKind::CodeMask { code, mask } => id & mask == code & mask,
            FilterKind::Range { from, to } => (from..=to).contains(&id),
        }
    }

    /// True if any filter in `filters` accepts `msg` (or `filters` is empty).
    pub fn any_matches(filters: &[Filter], msg: &CanMessage) -> bool {
        filters.is_empty() || filters.iter().any(|f| f.matches(msg))
    }
}

fn id_bits(extended: bool) -> u32 {
    if extended {
        CAN_EXT_ID_MAX
    } else {
        CAN_STD_ID_MAX
    }
}

/// How a backend applied a set of filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterSupport {
    /// The hardware/driver enforces the filters exactly; every received
    /// frame already matches.
    Hardware,
    /// The backend could not enforce the filters exactly. It may have
    /// applied a looser hardware filter (or none), so the caller must check
    /// received frames with [`Filter::any_matches`]. The `canbus::Bus`
    /// facade does this automatically.
    Software,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{CanMessage, MessageFlags};

    fn sid(id: u16) -> StandardId {
        StandardId::new(id).unwrap()
    }
    fn eid(id: u32) -> ExtendedId {
        ExtendedId::new(id).unwrap()
    }
    fn std_msg(id: u16) -> CanMessage {
        CanMessage::new(sid(id), &[]).unwrap()
    }
    fn ext_msg(id: u32) -> CanMessage {
        CanMessage::new(eid(id), &[]).unwrap()
    }

    #[test]
    fn code_mask_matches_masked_bits() {
        let f = Filter::standard_mask(sid(0x100), 0x7F0);
        assert!(f.matches(&std_msg(0x100)));
        assert!(f.matches(&std_msg(0x10F)));
        assert!(!f.matches(&std_msg(0x110)));
        assert!(!f.matches(&ext_msg(0x100)), "format must match");
    }

    #[test]
    fn masks_are_cut_to_the_id_width() {
        let f = Filter::standard_mask(sid(0x100), 0xFFFF);
        assert_eq!(
            f.kind(),
            FilterKind::CodeMask {
                code: 0x100,
                mask: 0x7FF
            }
        );
        assert!(f.matches(&std_msg(0x100)) && !f.matches(&std_msg(0x101)));
        let f = Filter::extended_mask(eid(0x100), u32::MAX);
        assert_eq!(
            f.kind(),
            FilterKind::CodeMask {
                code: 0x100,
                mask: CAN_EXT_ID_MAX
            }
        );
    }

    #[test]
    fn range_is_inclusive() {
        let f = Filter::extended_range(eid(0x10)..=eid(0x20));
        assert!(f.matches(&ext_msg(0x10)));
        assert!(f.matches(&ext_msg(0x20)));
        assert!(!f.matches(&ext_msg(0x21)));
        assert!(!f.matches(&std_msg(0x15)));
        assert!(f.is_extended());
    }

    #[test]
    fn an_empty_range_matches_nothing() {
        #[allow(clippy::reversed_empty_ranges)]
        let f = Filter::standard_range(sid(0x20)..=sid(0x10));
        assert!(!f.matches(&std_msg(0x10)) && !f.matches(&std_msg(0x20)));
    }

    #[test]
    fn exact_helpers() {
        assert!(Filter::standard(sid(0x7FF)).matches(&std_msg(0x7FF)));
        assert!(!Filter::standard(sid(0x7FF)).matches(&std_msg(0x7FE)));
        assert!(Filter::extended(eid(0x1234_5678)).matches(&ext_msg(0x1234_5678)));
        assert_eq!(Filter::exact(sid(0x123)), Filter::standard(sid(0x123)));
        assert_eq!(Filter::exact(eid(0x123)), Filter::extended(eid(0x123)));
        assert!(!Filter::exact(eid(0x123)).matches(&std_msg(0x123)));
    }

    #[test]
    fn standard_filters_only_name_real_ids() {
        // `Filter::standard(0x900)` used to be accepted and match 0x100.
        assert_eq!(StandardId::new(0x900), None);
        let f = Filter::standard(sid(0x100));
        assert_eq!(
            f.kind(),
            FilterKind::CodeMask {
                code: 0x100,
                mask: 0x7FF
            }
        );
    }

    #[test]
    fn empty_list_accepts_all_and_errors_always_pass() {
        assert!(Filter::any_matches(&[], &std_msg(1)));
        let err = CanMessage::from_raw(0, &[], 0, MessageFlags::ERROR_FRAME, None);
        assert!(Filter::any_matches(&[Filter::standard(sid(5))], &err));
        assert!(!Filter::any_matches(
            &[Filter::standard(sid(5))],
            &std_msg(6)
        ));
    }
}
