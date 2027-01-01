//! Explicit vendor dialect semantics (`docs/ARCHITECTURE_SPEC_V1.md` §4.3).
//!
//! Cross-vendor ambiguity is never flattened silently: every project carries an
//! explicit [`DialectProfile`] whose [`DialectMeta`] spells out each divergent
//! dimension, and [`DialectProfile::divergences`] lists what a conversion must
//! record as `DIALECT_SEMANTICS_DIVERGENCE`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Largest Siemens S7 `TIME` value: signed 32-bit milliseconds = `T#24d20h31m23s647ms`.
pub const S7_TIME_MAX_MS: i64 = i32::MAX as i64;
/// Smallest Siemens S7 `TIME` value: `-T#24d20h31m23s648ms`.
pub const S7_TIME_MIN_MS: i64 = i32::MIN as i64;

/// Vendor dialect profile.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DialectProfile {
    #[default]
    IecStrict,
    SiemensS7,
    RockwellLogix,
    TwinCat3,
}

/// Integer overflow semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OverflowSemantics {
    /// Undefined by the standard; tools must warn.
    UndefinedWarn,
    Wrap,
    InstructionDependent,
}

/// What happens to a `TON` elapsed time when its input drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TonResetRule {
    ClearEt,
    /// Logix: accumulator handling follows the `RES` instruction rules.
    ResInstruction,
}

/// Scan execution order of networks / rungs / POUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScanOrder {
    LeftToRightNetwork,
    Network,
    Rung,
    PouDeclaration,
}

/// First-scan (cycle 0) behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrescanBehavior {
    /// IEC: implementation defined; baseline from initial declarations.
    InitialDeclarations,
    /// S7: `OB100` startup plus DB `Retain` bits.
    Ob100WithRetain,
    /// Logix: prescan clears non-retentive `OTE` / `TON`, keeps `OTL` / `OTU`, presets edge bits.
    ClearNonRetentive,
    /// TwinCAT: initial declarations, `RETAIN` / `PERSISTENT` kept.
    InitialDeclarationsRetain,
}

/// I/O image refresh synchronicity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IoSync {
    CycleStartImage,
    ProcessImage,
    /// Logix: asynchronous mid-scan refresh (needs input buffering / `CPS`).
    AsyncMidScan,
    CycleSyncMapping,
}

/// Byte / bit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Endianness {
    Big,
    Little,
}

/// Bit width / range of a duration type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DurationRepr {
    /// Storage width in bits (`None` = implementation defined).
    pub bits: Option<u8>,
    /// Resolution of one tick in nanoseconds.
    pub tick_ns: u64,
    pub min_ticks: Option<i64>,
    pub max_ticks: Option<i64>,
}

const TIME_S7: DurationRepr = DurationRepr {
    bits: Some(32),
    tick_ns: 1_000_000,
    min_ticks: Some(S7_TIME_MIN_MS),
    max_ticks: Some(S7_TIME_MAX_MS),
};
const TIME_IMPL: DurationRepr = DurationRepr {
    bits: None,
    tick_ns: 1_000_000,
    min_ticks: None,
    max_ticks: None,
};
const TIME_U32_MS: DurationRepr = DurationRepr {
    bits: Some(32),
    tick_ns: 1_000_000,
    min_ticks: Some(0),
    max_ticks: Some(u32::MAX as i64),
};
const LTIME_NS: DurationRepr = DurationRepr {
    bits: Some(64),
    tick_ns: 1,
    min_ticks: Some(i64::MIN),
    max_ticks: Some(i64::MAX),
};

/// Explicit metadata for every divergent dimension of §4.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DialectMeta {
    pub case_insensitive_identifiers: bool,
    /// First character index of `STRING` functions (`1` or `0`).
    pub string_first_index: u8,
    pub integer_overflow: OverflowSemantics,
    pub ton_reset: TonResetRule,
    pub scan_order: ScanOrder,
    pub prescan: PrescanBehavior,
    pub io_sync: IoSync,
    /// Byte order of multi-byte absolute accesses (`%MW0`, `%MD4`, `DBW`).
    pub word_byte_order: Endianness,
    /// `true` when the standard leaves the word byte order to the implementation.
    pub word_byte_order_impl_defined: bool,
    /// Bit numbering of TIA-style slices (`.%X0`): always counted from the value's LSB.
    pub slice_bit_order: Endianness,
    pub time: DurationRepr,
    pub ltime: DurationRepr,
}

impl DialectProfile {
    pub const ALL: [DialectProfile; 4] = [
        Self::IecStrict,
        Self::SiemensS7,
        Self::RockwellLogix,
        Self::TwinCat3,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::IecStrict => "iec_strict",
            Self::SiemensS7 => "siemens_s7",
            Self::RockwellLogix => "rockwell_logix",
            Self::TwinCat3 => "twin_cat3",
        }
    }

    /// The explicit semantics table row for this dialect.
    pub fn meta(self) -> DialectMeta {
        match self {
            Self::IecStrict => DialectMeta {
                case_insensitive_identifiers: true,
                string_first_index: 1,
                integer_overflow: OverflowSemantics::UndefinedWarn,
                ton_reset: TonResetRule::ClearEt,
                scan_order: ScanOrder::LeftToRightNetwork,
                prescan: PrescanBehavior::InitialDeclarations,
                io_sync: IoSync::CycleStartImage,
                word_byte_order: Endianness::Little,
                word_byte_order_impl_defined: true,
                slice_bit_order: Endianness::Little,
                time: TIME_IMPL,
                ltime: LTIME_NS,
            },
            Self::SiemensS7 => DialectMeta {
                case_insensitive_identifiers: true,
                string_first_index: 1,
                integer_overflow: OverflowSemantics::Wrap,
                ton_reset: TonResetRule::ClearEt,
                scan_order: ScanOrder::Network,
                prescan: PrescanBehavior::Ob100WithRetain,
                io_sync: IoSync::ProcessImage,
                word_byte_order: Endianness::Big,
                word_byte_order_impl_defined: false,
                slice_bit_order: Endianness::Little,
                time: TIME_S7,
                ltime: LTIME_NS,
            },
            Self::RockwellLogix => DialectMeta {
                case_insensitive_identifiers: true,
                string_first_index: 0,
                integer_overflow: OverflowSemantics::InstructionDependent,
                ton_reset: TonResetRule::ResInstruction,
                scan_order: ScanOrder::Rung,
                prescan: PrescanBehavior::ClearNonRetentive,
                io_sync: IoSync::AsyncMidScan,
                word_byte_order: Endianness::Little,
                word_byte_order_impl_defined: false,
                slice_bit_order: Endianness::Little,
                // `PRE` / `ACC` are DINT milliseconds.
                time: TIME_S7,
                ltime: LTIME_NS,
            },
            Self::TwinCat3 => DialectMeta {
                case_insensitive_identifiers: true,
                string_first_index: 1,
                integer_overflow: OverflowSemantics::Wrap,
                ton_reset: TonResetRule::ClearEt,
                scan_order: ScanOrder::PouDeclaration,
                prescan: PrescanBehavior::InitialDeclarationsRetain,
                io_sync: IoSync::CycleSyncMapping,
                word_byte_order: Endianness::Little,
                word_byte_order_impl_defined: false,
                slice_bit_order: Endianness::Little,
                time: TIME_U32_MS,
                ltime: LTIME_NS,
            },
        }
    }

    /// Names of the semantic dimensions on which `self` and `other` diverge
    /// (deterministic order). Each entry must become a
    /// `DIALECT_SEMANTICS_DIVERGENCE` ledger record when converting.
    pub fn divergences(self, other: DialectProfile) -> Vec<&'static str> {
        let (a, b) = (self.meta(), other.meta());
        let mut out = Vec::new();
        let checks: [(&'static str, bool); 11] = [
            (
                "case_insensitive_identifiers",
                a.case_insensitive_identifiers != b.case_insensitive_identifiers,
            ),
            (
                "string_first_index",
                a.string_first_index != b.string_first_index,
            ),
            ("integer_overflow", a.integer_overflow != b.integer_overflow),
            ("ton_reset", a.ton_reset != b.ton_reset),
            ("scan_order", a.scan_order != b.scan_order),
            ("prescan", a.prescan != b.prescan),
            ("io_sync", a.io_sync != b.io_sync),
            (
                "word_byte_order",
                a.word_byte_order != b.word_byte_order
                    || a.word_byte_order_impl_defined != b.word_byte_order_impl_defined,
            ),
            ("slice_bit_order", a.slice_bit_order != b.slice_bit_order),
            ("time", a.time != b.time),
            ("ltime", a.ltime != b.ltime),
        ];
        for (name, differs) in checks {
            if differs {
                out.push(name);
            }
        }
        out
    }

    /// Whether `ms` fits this dialect's `TIME` range (`true` when the range is implementation defined).
    pub fn time_in_range(self, ms: i64) -> bool {
        let t = self.meta().time;
        t.min_ticks.is_none_or(|lo| ms >= lo) && t.max_ticks.is_none_or(|hi| ms <= hi)
    }
}

/// Format milliseconds as an IEC duration body, e.g. `24d20h31m23s647ms`.
pub fn format_duration_ms(ms: i64) -> String {
    let neg = ms < 0;
    let mut rest = ms.unsigned_abs();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    for (unit, size) in [
        ("d", 86_400_000u64),
        ("h", 3_600_000),
        ("m", 60_000),
        ("s", 1_000),
    ] {
        let n = rest / size;
        rest %= size;
        if n > 0 {
            out.push_str(&format!("{n}{unit}"));
        }
    }
    if rest > 0 || out.is_empty() || out == "-" {
        out.push_str(&format!("{rest}ms"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s7_time_upper_bound_is_24d20h31m23s647ms() {
        assert_eq!(format_duration_ms(S7_TIME_MAX_MS), "24d20h31m23s647ms");
        assert_eq!(format_duration_ms(S7_TIME_MIN_MS), "-24d20h31m23s648ms");
        assert_eq!(format_duration_ms(0), "0ms");
        assert!(DialectProfile::SiemensS7.time_in_range(S7_TIME_MAX_MS));
        assert!(!DialectProfile::SiemensS7.time_in_range(S7_TIME_MAX_MS + 1));
        assert!(!DialectProfile::TwinCat3.time_in_range(-1));
        assert!(DialectProfile::IecStrict.time_in_range(i64::MAX));
        let s7 = DialectProfile::SiemensS7.meta();
        assert_eq!(s7.time.bits, Some(32));
        assert_eq!(s7.ltime.bits, Some(64));
    }

    #[test]
    fn s7_word_order_is_big_but_slices_are_lsb_based() {
        let s7 = DialectProfile::SiemensS7.meta();
        assert_eq!(s7.word_byte_order, Endianness::Big);
        assert_eq!(s7.slice_bit_order, Endianness::Little);
        assert_eq!(DialectProfile::RockwellLogix.meta().string_first_index, 0);
        assert_eq!(
            DialectProfile::RockwellLogix.meta().io_sync,
            IoSync::AsyncMidScan
        );
        assert!(
            DialectProfile::IecStrict
                .meta()
                .word_byte_order_impl_defined
        );
    }

    #[test]
    fn divergences_are_symmetric_and_empty_for_self() {
        for a in DialectProfile::ALL {
            assert!(a.divergences(a).is_empty());
            for b in DialectProfile::ALL {
                assert_eq!(a.divergences(b), b.divergences(a));
            }
        }
        let d = DialectProfile::SiemensS7.divergences(DialectProfile::RockwellLogix);
        assert!(d.contains(&"word_byte_order"));
        assert!(d.contains(&"string_first_index"));
        assert!(d.contains(&"io_sync"));
    }
}
