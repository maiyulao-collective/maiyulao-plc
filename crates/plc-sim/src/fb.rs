//! Stateful IEC 61131-3 standard function blocks for the Ladder simulator.
//!
//! Implements `TON`, `TOF`, `TP`, `CTU`, `CTD`, `RS`, `SR`, `R_TRIG` and
//! `F_TRIG` (plus the Rockwell Logix `ONS` one-shot imported from L5X, whose
//! state is its storage bit in the process image) against a deterministic
//! virtual clock: every scan advances time by
//! an explicit `dt_ms`, so the same scenario always produces the same trace.
//! Instance state (`Q`, `ET`, `CV`, edge memory) is kept across scans keyed by
//! the block's instance name (or `#<block id>` when the block is anonymous).

use plc_ir::{logix_ons_storage, PinBinding, PlcError, LOGIX_ONS_BLOCK, LOGIX_ONS_STORAGE_PIN};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Default virtual scan period when a scenario does not set `dt_ms`.
pub const DEFAULT_DT_MS: u64 = 100;
/// Upper counter limit (`PVmax` for the default `INT` counters).
pub const COUNTER_MAX: i64 = i16::MAX as i64;
/// Lower counter limit (`PVmin` for the default `INT` counters).
pub const COUNTER_MIN: i64 = i16::MIN as i64;

/// Standard function block types simulated with real state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FbKind {
    #[serde(rename = "TON")]
    Ton,
    #[serde(rename = "TOF")]
    Tof,
    #[serde(rename = "TP")]
    Tp,
    #[serde(rename = "CTU")]
    Ctu,
    #[serde(rename = "CTD")]
    Ctd,
    #[serde(rename = "RS")]
    Rs,
    #[serde(rename = "SR")]
    Sr,
    #[serde(rename = "R_TRIG")]
    RTrig,
    #[serde(rename = "F_TRIG")]
    FTrig,
}

impl FbKind {
    /// Map an IEC block type name (case-insensitive) to a simulated kind.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_uppercase().as_str() {
            "TON" => Self::Ton,
            "TOF" => Self::Tof,
            "TP" => Self::Tp,
            "CTU" => Self::Ctu,
            "CTD" => Self::Ctd,
            "RS" => Self::Rs,
            "SR" => Self::Sr,
            "R_TRIG" => Self::RTrig,
            "F_TRIG" => Self::FTrig,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ton => "TON",
            Self::Tof => "TOF",
            Self::Tp => "TP",
            Self::Ctu => "CTU",
            Self::Ctd => "CTD",
            Self::Rs => "RS",
            Self::Sr => "SR",
            Self::RTrig => "R_TRIG",
            Self::FTrig => "F_TRIG",
        }
    }

    pub fn is_timer(self) -> bool {
        matches!(self, Self::Ton | Self::Tof | Self::Tp)
    }

    pub fn is_counter(self) -> bool {
        matches!(self, Self::Ctu | Self::Ctd)
    }

    /// Boolean input driven by the rung's power flow.
    pub fn primary_input(self) -> &'static str {
        match self {
            Self::Ton | Self::Tof | Self::Tp => "IN",
            Self::Ctu => "CU",
            Self::Ctd => "CD",
            Self::Rs => "S",
            Self::Sr => "S1",
            Self::RTrig | Self::FTrig => "CLK",
        }
    }

    /// Secondary Boolean input (reset / load), if the block has one.
    pub fn aux_input(self) -> Option<&'static str> {
        match self {
            Self::Ctu | Self::Sr => Some("R"),
            Self::Ctd => Some("LD"),
            Self::Rs => Some("R1"),
            _ => None,
        }
    }

    /// Preset input (`PT` for timers, `PV` for counters).
    pub fn preset_input(self) -> Option<&'static str> {
        if self.is_timer() {
            Some("PT")
        } else if self.is_counter() {
            Some("PV")
        } else {
            None
        }
    }

    /// Boolean output that continues the rung's power flow.
    pub fn bool_output(self) -> &'static str {
        match self {
            Self::Rs | Self::Sr => "Q1",
            _ => "Q",
        }
    }

    /// Numeric output (`ET` for timers, `CV` for counters).
    pub fn numeric_output(self) -> Option<&'static str> {
        if self.is_timer() {
            Some("ET")
        } else if self.is_counter() {
            Some("CV")
        } else {
            None
        }
    }
}

/// Parse an IEC duration literal (`T#500ms`, `TIME#1m30s`, `T#1.5s`) or a
/// plain non-negative integer of milliseconds (`250`).
///
/// Sub-millisecond parts (`us`/`ns`) are truncated towards zero. Negative or
/// malformed durations are rejected rather than silently clamped.
pub fn parse_time_ms(text: &str) -> Result<u64, String> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err("empty duration".into());
    }
    let compact: String = raw.chars().filter(|c| *c != '_').collect();
    if compact.bytes().all(|b| b.is_ascii_digit()) {
        return compact
            .parse::<u64>()
            .map_err(|_| format!("duration '{raw}' is out of range"));
    }
    let upper = compact.to_ascii_uppercase();
    let body = ["LTIME#", "TIME#", "LT#", "T#"]
        .iter()
        .find_map(|p| upper.strip_prefix(p))
        .ok_or_else(|| format!("'{raw}' is neither T#<duration> nor an integer of milliseconds"))?;
    if body.starts_with('-') {
        return Err(format!("negative duration '{raw}' is not allowed"));
    }
    let body = body.strip_prefix('+').unwrap_or(body);
    if body.is_empty() {
        return Err(format!("duration '{raw}' has no value"));
    }
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut total_ns: u128 = 0;
    let mut last_rank = usize::MAX;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        let number = &body[start..i];
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &body[unit_start..i];
        if number.is_empty() || unit.is_empty() {
            return Err(format!("malformed duration '{raw}'"));
        }
        let (rank, unit_ns): (usize, u128) = match unit {
            "D" => (0, 86_400_000_000_000),
            "H" => (1, 3_600_000_000_000),
            "M" => (2, 60_000_000_000),
            "S" => (3, 1_000_000_000),
            "MS" => (4, 1_000_000),
            "US" => (5, 1_000),
            "NS" => (6, 1),
            _ => return Err(format!("unknown duration unit '{unit}' in '{raw}'")),
        };
        if last_rank != usize::MAX && rank <= last_rank {
            return Err(format!("duration units out of order in '{raw}'"));
        }
        last_rank = rank;
        let (int_part, frac_part) = match number.split_once('.') {
            Some((a, b)) => (a, b),
            None => (number, ""),
        };
        if int_part.is_empty() || frac_part.contains('.') {
            return Err(format!("malformed number '{number}' in '{raw}'"));
        }
        let int_val: u128 = int_part
            .parse()
            .map_err(|_| format!("duration '{raw}' is out of range"))?;
        let mut part = int_val
            .checked_mul(unit_ns)
            .ok_or_else(|| format!("duration '{raw}' is out of range"))?;
        if !frac_part.is_empty() {
            if frac_part.len() > 18 {
                return Err(format!("too many fractional digits in '{raw}'"));
            }
            let frac_val: u128 = frac_part
                .parse()
                .map_err(|_| format!("malformed number '{number}' in '{raw}'"))?;
            let scale = 10u128.pow(frac_part.len() as u32);
            part = part
                .checked_add(frac_val * unit_ns / scale)
                .ok_or_else(|| format!("duration '{raw}' is out of range"))?;
        }
        total_ns = total_ns
            .checked_add(part)
            .ok_or_else(|| format!("duration '{raw}' is out of range"))?;
    }
    u64::try_from(total_ns / 1_000_000).map_err(|_| format!("duration '{raw}' is out of range"))
}

/// Parse an IEC integer literal: `5`, `-3`, `INT#10`, `16#FF`, `2#1010`, `8#17`.
pub fn parse_int_literal(text: &str) -> Option<i64> {
    let compact: String = text.trim().chars().filter(|c| *c != '_').collect();
    if compact.is_empty() {
        return None;
    }
    let mut rest = compact.as_str();
    // Optional type prefix such as INT# / DINT# / UINT#.
    if let Some((prefix, tail)) = rest.split_once('#') {
        if !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_alphabetic()) {
            rest = tail;
        }
    }
    let (neg, rest) = match rest.as_bytes().first() {
        Some(b'-') => (true, &rest[1..]),
        Some(b'+') => (false, &rest[1..]),
        _ => (false, rest),
    };
    let (radix, digits) = match rest.split_once('#') {
        Some(("2", d)) => (2, d),
        Some(("8", d)) => (8, d),
        Some(("16", d)) => (16, d),
        Some(_) => return None,
        None => (10, rest),
    };
    if digits.is_empty() || digits.starts_with(['+', '-']) {
        return None;
    }
    let value = i64::from_str_radix(digits, radix).ok()?;
    Some(if neg { -value } else { value })
}

/// Parse a Boolean literal (`TRUE`, `FALSE`, `BOOL#1`, `1`, `0`).
pub fn parse_bool_literal(text: &str) -> Option<bool> {
    let upper = text.trim().to_ascii_uppercase();
    let body = upper.strip_prefix("BOOL#").unwrap_or(&upper);
    match body {
        "TRUE" | "1" => Some(true),
        "FALSE" | "0" => Some(false),
        _ => None,
    }
}

/// Inputs of one function block call, already resolved to values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FbInputs {
    /// Primary input (`IN` / `CU` / `CD` / `S` / `S1` / `CLK`).
    pub main: bool,
    /// Secondary input (`R` / `LD` / `R1`); `FALSE` when absent.
    pub aux: bool,
    /// `PT` in milliseconds for timers.
    pub pt_ms: u64,
    /// `PV` for counters.
    pub pv: i64,
}

/// Persistent state of one function block instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FbInstance {
    pub kind: FbKind,
    /// Main Boolean output (`Q`, or `Q1` for `RS`/`SR`).
    pub q: bool,
    /// Elapsed time in ms (timers only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub et_ms: Option<u64>,
    /// Preset time in ms seen by the last call (timers only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pt_ms: Option<u64>,
    /// Current counter value (counters only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cv: Option<i64>,
    /// Preset value seen by the last call (counters only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pv: Option<i64>,
    /// Primary input value of the previous call (edge memory).
    #[serde(skip)]
    prev_main: bool,
    /// `TOF`: falling-edge delay currently running.
    #[serde(skip)]
    timing: bool,
    /// Scan number of the last call; a second call in the same scan sees `dt = 0`.
    #[serde(skip)]
    last_scan: Option<u64>,
}

impl FbInstance {
    pub fn new(kind: FbKind) -> Self {
        Self {
            kind,
            q: false,
            et_ms: kind.is_timer().then_some(0),
            pt_ms: None,
            cv: kind.is_counter().then_some(0),
            pv: None,
            prev_main: false,
            timing: false,
            last_scan: None,
        }
    }

    /// Execute one call of the block during scan `scan`, `dt_ms` after the
    /// previous scan. Returns the main Boolean output.
    pub fn call(&mut self, inputs: FbInputs, scan: u64, dt_ms: u64) -> bool {
        let dt = if self.last_scan == Some(scan) {
            0
        } else {
            dt_ms
        };
        self.last_scan = Some(scan);
        let main = inputs.main;
        let rising = main && !self.prev_main;
        match self.kind {
            FbKind::Ton => {
                let pt = inputs.pt_ms;
                let mut et = self.et_ms.unwrap_or(0);
                if main {
                    et = if rising { 0 } else { et.saturating_add(dt) }.min(pt);
                    self.q = et >= pt;
                } else {
                    et = 0;
                    self.q = false;
                }
                self.et_ms = Some(et);
                self.pt_ms = Some(pt);
            }
            FbKind::Tof => {
                let pt = inputs.pt_ms;
                let mut et = self.et_ms.unwrap_or(0);
                if main {
                    et = 0;
                    self.timing = false;
                    self.q = true;
                } else {
                    if self.prev_main {
                        self.timing = true;
                        et = 0;
                    } else if self.timing {
                        et = et.saturating_add(dt).min(pt);
                    }
                    if self.timing && et >= pt {
                        self.timing = false;
                        et = et.min(pt);
                    }
                    self.q = self.timing;
                }
                self.et_ms = Some(et);
                self.pt_ms = Some(pt);
            }
            FbKind::Tp => {
                let pt = inputs.pt_ms;
                let mut et = self.et_ms.unwrap_or(0);
                if self.q {
                    // Input changes are ignored while the pulse runs.
                    et = et.saturating_add(dt).min(pt);
                } else if rising {
                    self.q = true;
                    et = 0;
                }
                if self.q && et >= pt {
                    self.q = false;
                    et = et.min(pt);
                }
                if !self.q && !main {
                    et = 0;
                }
                self.et_ms = Some(et);
                self.pt_ms = Some(pt);
            }
            FbKind::Ctu => {
                let mut cv = self.cv.unwrap_or(0);
                if inputs.aux {
                    cv = 0;
                } else if rising && cv < COUNTER_MAX {
                    cv += 1;
                }
                self.q = cv >= inputs.pv;
                self.cv = Some(cv);
                self.pv = Some(inputs.pv);
            }
            FbKind::Ctd => {
                let mut cv = self.cv.unwrap_or(0);
                if inputs.aux {
                    cv = inputs.pv.clamp(COUNTER_MIN, COUNTER_MAX);
                } else if rising && cv > COUNTER_MIN {
                    cv -= 1;
                }
                self.q = cv <= 0;
                self.cv = Some(cv);
                self.pv = Some(inputs.pv);
            }
            FbKind::Rs => {
                // Reset dominant.
                self.q = !inputs.aux && (main || self.q);
            }
            FbKind::Sr => {
                // Set dominant.
                self.q = main || (!inputs.aux && self.q);
            }
            FbKind::RTrig => {
                self.q = rising;
            }
            FbKind::FTrig => {
                // IEC 61131-3 3rd edition: Q := NOT CLK AND M; M := CLK (M starts FALSE).
                self.q = !main && self.prev_main;
            }
        }
        self.prev_main = main;
        self.q
    }
}

/// Why an LD block is not simulated and only passes power through.
pub(crate) fn unsupported_reason(name: &str, inputs: &[PinBinding]) -> Option<String> {
    if name.trim().eq_ignore_ascii_case(LOGIX_ONS_BLOCK) {
        return match logix_ons_storage(name, inputs) {
            Some(_) => None,
            None => Some(format!(
                "'{}' needs exactly one {LOGIX_ONS_STORAGE_PIN} (storage bit) input",
                name.trim()
            )),
        };
    }
    let Some(kind) = FbKind::from_name(name) else {
        return Some(format!(
            "'{}' is not a simulated standard block",
            name.trim()
        ));
    };
    let positional = !inputs.is_empty()
        && inputs.iter().all(|p| {
            let pin = p.pin.trim().to_ascii_uppercase();
            pin.strip_prefix("IN")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
    if positional {
        return Some(format!(
            "'{}' uses vendor positional operands (IN0, IN1, ...), not IEC {} pins",
            name.trim(),
            kind.as_str()
        ));
    }
    None
}

/// Read / write access to a process image, abstracting over the legacy
/// name-keyed maps ([`crate::LdSimulator`]) and the `MemoryArena` + slot table
/// of the `ExecIR` engine ([`crate::run_semir_scenario`]).
///
/// Operands are passed exactly as written in the program (`Start`, `T1.PT`,
/// `%MW0`, `%MW0.%X3`); each image resolves them under its own rules.
pub(crate) trait ProcessImage {
    /// Boolean value of `operand`; `None` when it is unknown to the image.
    fn read_bool(&self, operand: &str) -> Result<Option<bool>, PlcError>;
    /// Integer value of `operand`; `None` when it is unknown to the image.
    fn read_int(&self, operand: &str) -> Result<Option<i64>, PlcError>;
    fn write_bool(&mut self, operand: &str, value: bool) -> Result<(), PlcError>;
    fn write_int(&mut self, operand: &str, value: i64) -> Result<(), PlcError>;
    /// Canonical key of a function block instance (`#<id>` scheme when anonymous).
    fn instance_key(&self, id: &str, instance: Option<&str>) -> String;
}

/// Cross-scan runtime for standard function blocks.
///
/// Every call updates the instance state inline, at the call site, so later
/// rungs of the same scan read the new `Q` / `ET` / `CV` and a second call in
/// the same scan really mutates the instance twice (with `dt = 0`).
#[derive(Debug, Clone, Default)]
pub(crate) struct FbRuntime {
    pub instances: BTreeMap<String, FbInstance>,
    pub scan: u64,
    pub dt_ms: u64,
    pub warnings: BTreeSet<String>,
}

impl FbRuntime {
    /// Boolean pin operand: literal or image value. Unknown tags read as
    /// `FALSE`, exactly like contacts.
    fn resolve_bool(&self, operand: &str, image: &dyn ProcessImage) -> Result<bool, PlcError> {
        if let Some(v) = parse_bool_literal(operand) {
            return Ok(v);
        }
        Ok(image.read_bool(operand)?.unwrap_or(false))
    }

    fn resolve_time(
        &mut self,
        operand: &str,
        ctx: &str,
        image: &dyn ProcessImage,
    ) -> Result<u64, PlcError> {
        Ok(match parse_time_ms(operand) {
            Ok(ms) => ms,
            Err(err) => match image.read_int(operand)? {
                Some(v) if v >= 0 => v.unsigned_abs(),
                Some(v) => {
                    self.warnings.insert(format!(
                        "{ctx}: PT tag '{}' holds negative value {v}; using T#0ms",
                        operand.trim()
                    ));
                    0
                }
                None => {
                    self.warnings
                        .insert(format!("{ctx}: cannot resolve PT ({err}); using T#0ms"));
                    0
                }
            },
        })
    }

    fn resolve_int(
        &mut self,
        operand: &str,
        ctx: &str,
        image: &dyn ProcessImage,
    ) -> Result<i64, PlcError> {
        if let Some(v) = parse_int_literal(operand) {
            return Ok(v);
        }
        Ok(match image.read_int(operand)? {
            Some(v) => v,
            None => {
                self.warnings.insert(format!(
                    "{ctx}: cannot resolve PV '{}' (not an integer literal nor a numeric tag); using 0",
                    operand.trim()
                ));
                0
            }
        })
    }

    /// Execute one LD block inline. Returns the power flow leaving the block.
    #[allow(clippy::too_many_arguments)]
    pub fn call_block(
        &mut self,
        id: &str,
        name: &str,
        instance: Option<&str>,
        inputs: &[PinBinding],
        outputs: &[PinBinding],
        power_in: bool,
        image: &mut dyn ProcessImage,
    ) -> Result<bool, PlcError> {
        if unsupported_reason(name, inputs).is_some() {
            return Ok(power_in);
        }
        if let Some(bit) = logix_ons_storage(name, inputs) {
            // Logix `ONS`: one-shot on the rung-condition-in, the storage bit
            // holds the previous rung-in and is written by the instruction.
            let was = image.read_bool(bit)?.unwrap_or(false);
            image.write_bool(bit, power_in)?;
            return Ok(power_in && !was);
        }
        let Some(kind) = FbKind::from_name(name) else {
            return Ok(power_in);
        };
        let named = instance.map(str::trim).filter(|s| !s.is_empty());
        let key = image.instance_key(id, named);
        let ctx = format!("block {id} ({} {key})", kind.as_str());

        let mut fb_in = FbInputs {
            main: power_in,
            ..FbInputs::default()
        };
        let mut pt_seen = false;
        let mut pv_seen = false;
        for pin in inputs {
            let p = pin.pin.trim().to_ascii_uppercase();
            if p == kind.primary_input() || p == "EN" {
                // An explicitly bound primary input is ANDed with the rung power.
                fb_in.main = fb_in.main && self.resolve_bool(&pin.operand, image)?;
            } else if Some(p.as_str()) == kind.aux_input() {
                fb_in.aux = self.resolve_bool(&pin.operand, image)?;
            } else if Some(p.as_str()) == kind.preset_input() {
                if kind.is_timer() {
                    fb_in.pt_ms = self.resolve_time(&pin.operand, &ctx, image)?;
                    pt_seen = true;
                } else {
                    fb_in.pv = self.resolve_int(&pin.operand, &ctx, image)?;
                    pv_seen = true;
                }
            } else {
                self.warnings.insert(format!(
                    "{ctx}: input pin '{}' is not an input of {}; ignored",
                    pin.pin.trim(),
                    kind.as_str()
                ));
            }
        }
        if kind.is_timer() && !pt_seen {
            self.warnings
                .insert(format!("{ctx}: no PT bound; IEC default T#0s used"));
        }
        if kind.is_counter() && !pv_seen {
            self.warnings
                .insert(format!("{ctx}: no PV bound; IEC default 0 used"));
        }

        let inst = self
            .instances
            .entry(key.clone())
            .or_insert_with(|| FbInstance::new(kind));
        if inst.kind != kind {
            self.warnings.insert(format!(
                "{ctx}: instance '{key}' already used as {}; this call only passes power through",
                inst.kind.as_str()
            ));
            return Ok(power_in);
        }
        let q = inst.call(fb_in, self.scan, self.dt_ms);
        let numeric = inst
            .et_ms
            .map(|v| i64::try_from(v).unwrap_or(i64::MAX))
            .or(inst.cv);

        if let Some(name) = named {
            image.write_bool(&format!("{name}.{}", kind.bool_output()), q)?;
            if let (Some(out), Some(v)) = (kind.numeric_output(), numeric) {
                image.write_int(&format!("{name}.{out}"), v)?;
            }
        }
        for pin in outputs {
            let p = pin.pin.trim().to_ascii_uppercase();
            let target = pin.operand.trim();
            if target.is_empty() {
                continue;
            }
            if p == kind.bool_output() {
                image.write_bool(target, q)?;
            } else if p == "ENO" {
                image.write_bool(target, power_in)?;
            } else if Some(p.as_str()) == kind.numeric_output() {
                if let Some(v) = numeric {
                    image.write_int(target, v)?;
                }
            } else {
                self.warnings.insert(format!(
                    "{ctx}: output pin '{}' is not an output of {}; ignored",
                    pin.pin.trim(),
                    kind.as_str()
                ));
            }
        }
        Ok(q)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iec_durations_and_plain_milliseconds() {
        assert_eq!(parse_time_ms("T#500ms"), Ok(500));
        assert_eq!(parse_time_ms("T#2s"), Ok(2000));
        assert_eq!(parse_time_ms("500"), Ok(500));
        assert_eq!(parse_time_ms(" 0 "), Ok(0));
        assert_eq!(parse_time_ms("T#0s"), Ok(0));
        assert_eq!(parse_time_ms("t#1m30s"), Ok(90_000));
        assert_eq!(parse_time_ms("TIME#1.5s"), Ok(1500));
        assert_eq!(parse_time_ms("T#1h_2m"), Ok(3_720_000));
        assert_eq!(parse_time_ms("LTIME#1d"), Ok(86_400_000));
        assert_eq!(parse_time_ms("LT#10ms"), Ok(10));
        assert_eq!(parse_time_ms("T#+20ms"), Ok(20));
        // Sub-millisecond parts truncate towards zero.
        assert_eq!(parse_time_ms("T#1500us"), Ok(1));
        assert_eq!(parse_time_ms("T#999us"), Ok(0));
        assert_eq!(parse_time_ms("1_000"), Ok(1000));
    }

    #[test]
    fn rejects_negative_or_malformed_durations() {
        for bad in [
            "",
            "T#",
            "T#-5s",
            "-5",
            "T#5x",
            "T#5ms2s",
            "T#2s2s",
            "abc",
            "T#1.2.3s",
            "T#.5s",
            "T#5",
            "T#99999999999999999999d",
            "5s",
        ] {
            assert!(parse_time_ms(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn parses_iec_integer_literals() {
        assert_eq!(parse_int_literal("5"), Some(5));
        assert_eq!(parse_int_literal("-3"), Some(-3));
        assert_eq!(parse_int_literal("INT#10"), Some(10));
        assert_eq!(parse_int_literal("DINT#-7"), Some(-7));
        assert_eq!(parse_int_literal("16#FF"), Some(255));
        assert_eq!(parse_int_literal("2#1010"), Some(10));
        assert_eq!(parse_int_literal("8#17"), Some(15));
        assert_eq!(parse_int_literal("1_000"), Some(1000));
        for bad in ["", "abc", "16#", "3#1", "--1", "Preset", "1.5"] {
            assert_eq!(parse_int_literal(bad), None, "{bad:?}");
        }
        assert_eq!(parse_bool_literal("true"), Some(true));
        assert_eq!(parse_bool_literal("BOOL#0"), Some(false));
        assert_eq!(parse_bool_literal("Motor"), None);
    }

    fn timer_inputs(main: bool, pt_ms: u64) -> FbInputs {
        FbInputs {
            main,
            pt_ms,
            ..FbInputs::default()
        }
    }

    #[test]
    fn ton_boundaries_pt_minus_one_exact_plus_one() {
        for (pt, expect_at_500) in [(499, true), (500, true), (501, false)] {
            let mut t = FbInstance::new(FbKind::Ton);
            assert!(
                !t.call(timer_inputs(true, pt), 1, 100),
                "PT={pt}: starts at ET=0"
            );
            assert!(!t.call(timer_inputs(true, pt), 2, 498));
            assert_eq!(t.et_ms, Some(498));
            let q499 = t.call(timer_inputs(true, pt), 3, 1);
            assert_eq!(q499, pt <= 499, "PT={pt} at ET=499");
            let q500 = t.call(timer_inputs(true, pt), 4, 1);
            assert_eq!(q500, expect_at_500, "PT={pt} at ET=500");
            assert!(t.call(timer_inputs(true, pt), 5, 1), "PT={pt} at ET=501");
            assert_eq!(t.et_ms, Some(pt.min(501)), "ET saturates at PT");
        }
    }

    #[test]
    fn ton_with_zero_preset_is_immediate_and_input_drop_clears() {
        let mut t = FbInstance::new(FbKind::Ton);
        assert!(t.call(timer_inputs(true, 0), 1, 100));
        assert!(!t.call(timer_inputs(false, 0), 2, 100));
        assert_eq!(t.et_ms, Some(0));
    }

    #[test]
    fn second_call_in_same_scan_does_not_advance_time() {
        let mut t = FbInstance::new(FbKind::Ton);
        t.call(timer_inputs(true, 1000), 1, 100);
        t.call(timer_inputs(true, 1000), 2, 100);
        t.call(timer_inputs(true, 1000), 2, 100);
        assert_eq!(t.et_ms, Some(100));
    }

    #[test]
    fn counters_saturate_at_int_limits() {
        let mut up = FbInstance::new(FbKind::Ctu);
        up.cv = Some(COUNTER_MAX - 1);
        let pulse = |main| FbInputs {
            main,
            pv: 5,
            ..FbInputs::default()
        };
        for scan in 0..6 {
            up.call(pulse(scan % 2 == 0), scan, 100);
        }
        assert_eq!(up.cv, Some(COUNTER_MAX));
        assert!(up.q);

        let mut down = FbInstance::new(FbKind::Ctd);
        down.cv = Some(COUNTER_MIN + 1);
        for scan in 0..6 {
            down.call(pulse(scan % 2 == 0), scan, 100);
        }
        assert_eq!(down.cv, Some(COUNTER_MIN));
        assert!(down.q);
        // LD clamps an out-of-range PV into the INT range.
        down.call(
            FbInputs {
                aux: true,
                pv: 100_000,
                ..FbInputs::default()
            },
            10,
            100,
        );
        assert_eq!(down.cv, Some(COUNTER_MAX));
    }

    #[test]
    fn kind_names_round_trip() {
        for name in [
            "TON", "tof", "Tp", "CTU", "CTD", "RS", "SR", "r_trig", "F_TRIG",
        ] {
            let kind = FbKind::from_name(name).unwrap();
            assert_eq!(kind.as_str(), name.to_ascii_uppercase());
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
        }
        assert_eq!(FbKind::from_name("RTO"), None);
    }
}
