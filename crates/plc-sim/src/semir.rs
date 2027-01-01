//! Architecture-conformant scenario engine: `SemIR -> lower_to_exec() -> ExecIR`
//! executed with the real scan cycle of `docs/ARCHITECTURE_SPEC_V1.md` §3.3.
//!
//! * The flat `ExecIR` stream comes **only** from [`plc_ir::lower_to_exec`]
//!   (success-only `OnceLock` cache, light cost on every hit); this module never
//!   re-expands the rung tree / CFG or FB wiring itself.
//! * Cycle 0 is [`plc_ir::prescan`] of the explicit dialect (`RockwellLogix`
//!   clears non-retentive `OTE` / `TON`, keeps `OTL` / `OTU`, presets edge bits;
//!   `SiemensS7` applies `OB100` + DB `Retain`; `IecStrict` / `TwinCat3` start
//!   from the initial declarations).
//! * Every cycle `N` runs `latch_inputs` (with the optional Logix asynchronous
//!   mid-scan injection hook) → `advance_clock(dt_ms)` → `eval_pous` (FB state
//!   updated inline at the call site) → `commit_outputs`.
//! * Absolute operands (`%I` / `%Q` / `%M` / `%DB`, tags declared `AT %...`, TIA
//!   slices `.%Xn`) live in the [`plc_ir::MemoryArena`] byte array with the
//!   dialect's byte order; symbolic tags live in the folded slot table.
//! * Every phase, op, FB call and plant rule charges the caller's
//!   `&mut FuelBudget`; exhaustion returns `BUDGET_EXCEEDED`.

use crate::fb::{parse_bool_literal, FbKind, FbRuntime, ProcessImage};
use crate::plant::Plant;
use crate::{
    scenario_static_warnings, FbInstance, ScanMismatch, ScanTrace, Scenario, ScenarioError,
    ScenarioReport, ValueMismatch, DEFAULT_DT_MS, VERIFIED_BY_PLC_SIM,
};
use plc_ir::dialect::IoSync;
use plc_ir::exec::{BasicBlock, ExecOp, Value};
use plc_ir::{
    base_tag_name, ident, lower_to_exec, prescan, CoilKind, ContactKind, ExecIR, FuelBudget,
    PhysAddr, PlcError, PouBody, ScanState, SemIR, SemPou, TagRefs,
};
use std::collections::{BTreeMap, BTreeSet};

/// Upper bound of the `MemoryArena` of one scenario run (further capped by the
/// caller's `FuelBudget::max_bytes`).
pub const SEMIR_ARENA_MAX_BYTES: usize = 1 << 20;

/// Resolved storage location of an operand.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Loc {
    /// Absolute address in the `MemoryArena`, with an optional slice bit (`.%Xn`).
    Arena(PhysAddr, Option<u8>),
    /// Folded slot key, with an optional slice bit on an integer slot.
    Slot(String, Option<u8>),
}

impl Loc {
    /// Stable identity used to deduplicate differently spelled operands.
    fn canonical(&self) -> String {
        match self {
            Self::Arena(a, s) => format!("arena:{a:?}:{s:?}"),
            Self::Slot(k, s) => format!("slot:{k}:{s:?}"),
        }
    }
}

/// Split a TIA slice suffix: `Word.%X3` -> (`Word`, `Some(3)`).
fn split_slice(operand: &str) -> Result<(&str, Option<u8>), PlcError> {
    let upper = operand.to_ascii_uppercase();
    match upper.find(".%X") {
        None => Ok((operand, None)),
        Some(i) => {
            let digits = operand[i + 3..].trim();
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(PlcError::invalid_args(format!(
                    "invalid slice `{operand}`: expected `.%X<bit>`"
                )));
            }
            let bit = digits.parse::<u8>().map_err(|_| {
                PlcError::invalid_args(format!("invalid slice `{operand}`: bit out of range"))
            })?;
            Ok((&operand[..i], Some(bit)))
        }
    }
}

fn check_slot_bit(bit: u8) -> Result<u32, PlcError> {
    if bit >= 64 {
        Err(PlcError::invalid_args(format!(
            "slice .%X{bit} out of range for a 64-bit value"
        )))
    } else {
        Ok(u32::from(bit))
    }
}

/// `MemoryArena` + slot-table process image of one POU.
struct SemirImage<'a> {
    sem: &'a SemIR,
    pou: &'a SemPou,
    /// Folded tag key -> absolute address, over every lowered POU (as `prescan` sees it).
    addrs: &'a BTreeMap<String, PhysAddr>,
    state: &'a mut ScanState,
}

impl SemirImage<'_> {
    /// Folded key of a symbolic base (`Start`, `T1.Q`): POU locals shadow globals.
    fn symbol_key(&self, base: &str) -> String {
        let trimmed = base.trim();
        let Some(name) = base_tag_name(trimmed) else {
            return ident::fold(trimmed);
        };
        let member = ident::fold(&trimmed[name.len()..]);
        let key = if self.pou.local(&name, self.sem.dialect()).is_some() {
            format!("{}.{}", self.pou.id(), ident::fold(&name))
        } else {
            ident::fold(&name)
        };
        format!("{key}{member}")
    }

    fn resolve(&self, operand: &str) -> Result<Loc, PlcError> {
        let (base, slice) = split_slice(operand)?;
        let base = base.trim();
        if base.starts_with('%') {
            return Ok(Loc::Arena(PhysAddr::parse(base)?, slice));
        }
        let key = self.symbol_key(base);
        if let Some(addr) = self.addrs.get(&key) {
            return Ok(Loc::Arena(*addr, slice));
        }
        Ok(Loc::Slot(key, slice))
    }

    fn defined(&self, loc: &Loc) -> bool {
        match loc {
            Loc::Arena(..) => true,
            Loc::Slot(k, _) => self.state.slots.contains_key(k),
        }
    }

    fn read_loc_bool(&self, loc: &Loc) -> Result<Option<bool>, PlcError> {
        Ok(match loc {
            Loc::Arena(a, None) => Some(self.state.arena.read(a)? != 0),
            Loc::Arena(a, Some(bit)) => Some(self.state.arena.read_slice(a, *bit)?),
            Loc::Slot(k, None) => match self.state.slots.get(k) {
                Some(Value::Bool(b)) => Some(*b),
                Some(Value::Int(i)) => Some(*i != 0),
                Some(Value::Text(_)) => Some(false),
                None => None,
            },
            Loc::Slot(k, Some(bit)) => {
                let bit = check_slot_bit(*bit)?;
                match self.state.slots.get(k) {
                    Some(Value::Int(i)) => Some((*i >> bit) & 1 == 1),
                    Some(Value::Bool(b)) => Some(bit == 0 && *b),
                    Some(Value::Text(_)) => Some(false),
                    None => None,
                }
            }
        })
    }

    fn read_loc_int(&self, loc: &Loc) -> Result<Option<i64>, PlcError> {
        Ok(match loc {
            // Unsigned storage view, reinterpreted as two's complement only for LWORD.
            Loc::Arena(a, None) => Some(self.state.arena.read(a)? as i64),
            Loc::Arena(a, Some(bit)) => Some(i64::from(self.state.arena.read_slice(a, *bit)?)),
            Loc::Slot(k, None) => match self.state.slots.get(k) {
                Some(Value::Int(i)) => Some(*i),
                Some(Value::Bool(b)) => Some(i64::from(*b)),
                Some(Value::Text(_)) | None => None,
            },
            Loc::Slot(..) => self.read_loc_bool(loc)?.map(i64::from),
        })
    }

    fn write_loc_bool(&mut self, loc: &Loc, value: bool) -> Result<(), PlcError> {
        match loc {
            Loc::Arena(a, None) => self.state.arena.write(a, u64::from(value)),
            Loc::Arena(a, Some(bit)) => self.state.arena.write_slice(a, *bit, value),
            Loc::Slot(k, None) => {
                self.state.slots.insert(k.clone(), Value::Bool(value));
                Ok(())
            }
            Loc::Slot(k, Some(bit)) => {
                let bit = check_slot_bit(*bit)?;
                let current = match self.state.slots.get(k) {
                    Some(Value::Int(i)) => *i,
                    Some(Value::Bool(b)) => i64::from(*b),
                    _ => 0,
                };
                let mask = 1i64 << bit;
                let next = if value {
                    current | mask
                } else {
                    current & !mask
                };
                self.state.slots.insert(k.clone(), Value::Int(next));
                Ok(())
            }
        }
    }

    fn write_loc_int(&mut self, loc: &Loc, value: i64) -> Result<(), PlcError> {
        match loc {
            Loc::Arena(a, None) => {
                let width_bits = a.size.bytes() * 8;
                let raw = if a.size == plc_ir::exec::AccessSize::Bit {
                    u64::from(value != 0)
                } else if width_bits >= 64 {
                    value as u64
                } else {
                    // Two's complement truncation to the access width (wrap).
                    (value as u64) & ((1u64 << width_bits) - 1)
                };
                self.state.arena.write(a, raw)
            }
            Loc::Arena(_, Some(_)) | Loc::Slot(_, Some(_)) => self.write_loc_bool(loc, value != 0),
            Loc::Slot(k, None) => {
                self.state.slots.insert(k.clone(), Value::Int(value));
                Ok(())
            }
        }
    }

    /// Contact / coil operand value: literal, else image value (unknown = `FALSE`).
    fn operand_bool(&self, operand: &str) -> Result<bool, PlcError> {
        if let Some(v) = parse_bool_literal(operand) {
            return Ok(v);
        }
        Ok(self.read_bool(operand)?.unwrap_or(false))
    }

    fn edge_key(&self, contact_id: &str) -> String {
        format!("__EDGE.{}.{contact_id}", self.pou.id())
    }
}

impl ProcessImage for SemirImage<'_> {
    fn read_bool(&self, operand: &str) -> Result<Option<bool>, PlcError> {
        let loc = self.resolve(operand)?;
        self.read_loc_bool(&loc)
    }

    fn read_int(&self, operand: &str) -> Result<Option<i64>, PlcError> {
        let loc = self.resolve(operand)?;
        self.read_loc_int(&loc)
    }

    fn write_bool(&mut self, operand: &str, value: bool) -> Result<(), PlcError> {
        let loc = self.resolve(operand)?;
        self.write_loc_bool(&loc, value)
    }

    fn write_int(&mut self, operand: &str, value: i64) -> Result<(), PlcError> {
        let loc = self.resolve(operand)?;
        self.write_loc_int(&loc, value)
    }

    fn instance_key(&self, id: &str, instance: Option<&str>) -> String {
        match instance {
            Some(name) => self.symbol_key(name),
            None => format!("#{}.{id}", self.pou.id()),
        }
    }
}

/// Display names shown in traces, deduplicated by resolved location.
#[derive(Default)]
struct Watch {
    bools: BTreeMap<String, String>,
    ints: BTreeMap<String, String>,
}

impl Watch {
    fn add(map: &mut BTreeMap<String, String>, image: &SemirImage<'_>, name: &str) {
        let name = name.trim();
        if name.is_empty() || parse_bool_literal(name).is_some() {
            return;
        }
        if let Ok(loc) = image.resolve(name) {
            map.entry(loc.canonical())
                .or_insert_with(|| name.to_string());
        }
    }

    fn bool(&mut self, image: &SemirImage<'_>, name: &str) {
        Self::add(&mut self.bools, image, name);
    }

    fn int(&mut self, image: &SemirImage<'_>, name: &str) {
        if crate::fb::parse_int_literal(name).is_some() || crate::fb::parse_time_ms(name).is_ok() {
            return;
        }
        Self::add(&mut self.ints, image, name);
    }
}

/// Run one ladder block (rung) of the flat `ExecIR` stream.
fn eval_block(
    block: &BasicBlock,
    image: &mut SemirImage<'_>,
    rt: &mut FbRuntime,
    budget: &mut FuelBudget,
) -> Result<(), PlcError> {
    let mut power = true;
    // (power flow saved at BranchOpen, OR of the finished branches)
    let mut stack: Vec<(bool, bool)> = Vec::new();
    for op in &block.ops {
        budget.consume(1, "eval_pous op")?;
        match op {
            ExecOp::PowerOn => {
                power = true;
                stack.clear();
            }
            ExecOp::Contact { id, operand, kind } => {
                let v = image.operand_bool(operand)?;
                let pass = match kind {
                    ContactKind::Normal => v,
                    ContactKind::Negated => !v,
                    ContactKind::RisingEdge | ContactKind::FallingEdge => {
                        let key = image.edge_key(id);
                        let was = matches!(image.state.slots.get(&key), Some(Value::Bool(true)));
                        image.state.slots.insert(key, Value::Bool(v));
                        if *kind == ContactKind::RisingEdge {
                            v && !was
                        } else {
                            !v && was
                        }
                    }
                };
                power = power && pass;
            }
            ExecOp::BranchOpen => {
                budget.check_depth(stack.len() + 1, "eval_pous branch nesting")?;
                stack.push((power, false));
            }
            ExecOp::BranchNext => {
                if let Some(top) = stack.last_mut() {
                    top.1 = top.1 || power;
                    power = top.0;
                }
            }
            ExecOp::BranchClose => {
                if let Some((_, acc)) = stack.pop() {
                    power = acc || power;
                }
            }
            ExecOp::Coil { operand, kind, .. } => match kind {
                CoilKind::Normal => image.write_bool(operand, power)?,
                CoilKind::Negated => image.write_bool(operand, !power)?,
                CoilKind::Set => {
                    if power {
                        image.write_bool(operand, true)?;
                    }
                }
                CoilKind::Reset => {
                    if power {
                        image.write_bool(operand, false)?;
                    }
                }
            },
            ExecOp::Call {
                id,
                name,
                instance,
                inputs,
                outputs,
            } => {
                budget.consume(1, "eval_pous fb call")?;
                power =
                    rt.call_block(id, name, instance.as_deref(), inputs, outputs, power, image)?;
            }
            ExecOp::FbdNode { .. }
            | ExecOp::SfcStep { .. }
            | ExecOp::SfcTransition { .. }
            | ExecOp::Opaque { .. } => {
                rt.warnings.insert(format!(
                    "block '{}' contains a non-ladder op that the ladder scan does not execute",
                    block.label
                ));
            }
        }
    }
    Ok(())
}

/// Execute a multi-scan stimulus scenario against one Ladder POU of a frozen
/// [`SemIR`] snapshot, through the single `L1 -> L2` lowering
/// [`plc_ir::lower_to_exec`] and the §3.3 scan cycle:
///
/// 1. **cycle 0** — [`plc_ir::prescan`] of `sem.dialect()`; then the scenario's
///    `initial` / `initial_values` are applied as the power-on stimulus, and
///    every edge contact's memory is seeded from that image (so `initial` keeps
///    its documented "edge memory for scan 1" meaning on every dialect);
/// 2. per scan: `latch_inputs` (`inputs` / `input_values`; `async_inputs` are
///    injected before their rung only for `AsyncMidScan` dialects) →
///    `advance_clock(dt_ms)` → `eval_pous` (flat `ExecOp` stream, TON / CTU / …
///    updated inline at the call site) → `commit_outputs` (expectations, trace
///    and `plant_rules` read the committed image; plant feedback lands for the
///    next scan).
///
/// Identifiers are case-insensitive (IEC folding); absolute operands and tags
/// declared `AT %...` read and write the dialect-ordered `MemoryArena`
/// (S7: `%MW0 := 1` makes `%M1.0` TRUE and `%M0.0` FALSE; `%MW0.%X0` is the
/// value's LSB). Integers read from the arena are the unsigned storage view.
///
/// Errors: `PouNotFound`, `NotLadder`, or `ScenarioError::Plc` carrying
/// `BUDGET_EXCEEDED` (budget exhausted — never cached by `lower_to_exec`) or
/// `INVALID_ARGS` (malformed absolute address / slice in the scenario).
pub fn run_semir_scenario(
    sem: &SemIR,
    scenario: &Scenario,
    budget: &mut FuelBudget,
) -> Result<ScenarioReport, ScenarioError> {
    let sem_pou = sem
        .pou(&scenario.pou)
        .ok_or_else(|| ScenarioError::PouNotFound(scenario.pou.clone()))?;
    let rungs = match sem_pou.body() {
        PouBody::Ladder(rungs) => rungs,
        other => {
            return Err(ScenarioError::NotLadder {
                pou: sem_pou.name().to_string(),
                body: crate::body_kind_name(other).to_string(),
            })
        }
    };
    let exec: std::sync::Arc<ExecIR> = lower_to_exec(sem, budget)?;
    let exec_pou = exec.pous.get(sem_pou.id()).ok_or_else(|| {
        PlcError::verify_failed(format!(
            "lower_to_exec produced no shard for POU '{}'",
            sem_pou.name()
        ))
    })?;
    let dialect = exec.dialect;
    let mut addrs: BTreeMap<String, PhysAddr> = BTreeMap::new();
    for p in exec.pous.values() {
        for (k, a) in &p.addressed {
            addrs.entry(k.clone()).or_insert(*a);
        }
    }

    // Static diagnostics (identifiers folded).
    let mut refs = TagRefs::default();
    for r in rungs {
        r.root.collect_tag_refs(&mut refs);
    }
    let mut known: BTreeSet<String> = refs
        .all()
        .iter()
        .filter_map(|t| base_tag_name(t))
        .map(|b| ident::fold(&b))
        .collect();
    known.extend(sem.globals().map(|t| t.key.as_str().to_string()));
    known.extend(sem_pou.locals().map(|t| t.key.as_str().to_string()));
    let mut warnings =
        scenario_static_warnings(sem_pou.name(), rungs, known, scenario, &|s: &str| {
            ident::fold(s)
        });
    let async_io = dialect.meta().io_sync == IoSync::AsyncMidScan;
    if !async_io && scenario.scans.iter().any(|s| !s.async_inputs.is_empty()) {
        warnings.push(format!(
            "async_inputs ignored: dialect '{}' refreshes I/O synchronously (only rockwell_logix has asynchronous mid-scan I/O)",
            dialect.as_str()
        ));
    }

    // ---- cycle 0: prescan(dialect) -------------------------------------------
    let mut state = ScanState::new(dialect, budget.max_bytes.min(SEMIR_ARENA_MAX_BYTES));
    let prescan_report = prescan(&exec, sem, &mut state, budget)?;
    let mut image = SemirImage {
        sem,
        pou: sem_pou,
        addrs: &addrs,
        state: &mut state,
    };
    for (tag, v) in &scenario.initial {
        budget.consume(1, "power-on stimulus")?;
        image.write_bool(tag, *v)?;
    }
    for (tag, v) in &scenario.initial_values {
        budget.consume(1, "power-on stimulus")?;
        image.write_int(tag, *v)?;
    }

    // Watch list + edge seeding + FB display names, from the lowered stream only.
    let mut watch = Watch::default();
    let mut fb_names: BTreeMap<String, String> = BTreeMap::new();
    for op in exec_pou.blocks.iter().flat_map(|b| b.ops.iter()) {
        match op {
            ExecOp::Contact { id, operand, kind } => {
                watch.bool(&image, operand);
                if matches!(kind, ContactKind::RisingEdge | ContactKind::FallingEdge) {
                    let current = image.operand_bool(operand)?;
                    let key = image.edge_key(id);
                    image.state.slots.insert(key, Value::Bool(current));
                }
            }
            ExecOp::Coil { operand, .. } => watch.bool(&image, operand),
            ExecOp::Call {
                id,
                name,
                instance,
                inputs,
                outputs,
            } => {
                let named = instance.as_deref().map(str::trim).filter(|s| !s.is_empty());
                fb_names.insert(
                    image.instance_key(id, named),
                    named.map_or_else(|| format!("#{id}"), str::to_string),
                );
                let kind = FbKind::from_name(name);
                if let (Some(n), Some(k)) = (named, kind) {
                    watch.bool(&image, &format!("{n}.{}", k.bool_output()));
                    if let Some(out) = k.numeric_output() {
                        watch.int(&image, &format!("{n}.{out}"));
                    }
                }
                for pin in inputs {
                    let p = pin.pin.trim().to_ascii_uppercase();
                    match kind {
                        Some(k) if Some(p.as_str()) == k.preset_input() => {
                            watch.int(&image, &pin.operand)
                        }
                        _ => watch.bool(&image, &pin.operand),
                    }
                }
                for pin in outputs {
                    let p = pin.pin.trim().to_ascii_uppercase();
                    match kind {
                        Some(k) if Some(p.as_str()) == k.numeric_output() => {
                            watch.int(&image, &pin.operand)
                        }
                        _ => watch.bool(&image, &pin.operand),
                    }
                }
            }
            _ => {}
        }
    }
    for tag in scenario.initial.keys() {
        watch.bool(&image, tag);
    }
    for tag in scenario.initial_values.keys() {
        watch.int(&image, tag);
    }
    for step in &scenario.scans {
        for tag in step.inputs.keys().chain(step.expect.keys()) {
            watch.bool(&image, tag);
        }
        for a in &step.async_inputs {
            for tag in a.inputs.keys() {
                watch.bool(&image, tag);
            }
        }
        for tag in step.input_values.keys().chain(step.expect_values.keys()) {
            watch.int(&image, tag);
        }
    }
    for rule in &scenario.plant_rules {
        watch.bool(&image, &rule.when);
        watch.bool(&image, &rule.set);
    }

    // ---- cycles 1..N ---------------------------------------------------------
    let default_dt = scenario.dt_ms.unwrap_or(DEFAULT_DT_MS);
    let mut rt = FbRuntime::default();
    let mut plant = Plant::new(&scenario.plant_rules);
    let mut time_ms: u64 = 0;
    let mut mismatches = Vec::new();
    let mut value_mismatches = Vec::new();
    let mut traces = Vec::with_capacity(scenario.scans.len());
    let mut failed_scan = None;
    let rung_count = exec_pou.blocks.len();
    for (idx, step) in scenario.scans.iter().enumerate() {
        let scan = idx + 1;
        let dt_ms = step.dt_ms.unwrap_or(default_dt);
        budget.consume(1, "scan cycle")?;

        // latch_inputs
        for (tag, v) in &step.inputs {
            image.write_bool(tag, *v)?;
        }
        for (tag, v) in &step.input_values {
            image.write_int(tag, *v)?;
        }

        // advance_clock(dt_ms)
        time_ms = time_ms.saturating_add(dt_ms);
        rt.scan = rt.scan.saturating_add(1);
        rt.dt_ms = dt_ms;

        // eval_pous (FB state updated inline at each call site)
        for (ri, block) in exec_pou.blocks.iter().enumerate() {
            if async_io {
                for a in step.async_inputs.iter().filter(|a| a.before_rung == ri) {
                    for (tag, v) in &a.inputs {
                        budget.consume(1, "async mid-scan input")?;
                        image.write_bool(tag, *v)?;
                    }
                }
            }
            eval_block(block, &mut image, &mut rt, budget)?;
        }
        if async_io {
            for a in step
                .async_inputs
                .iter()
                .filter(|a| a.before_rung >= rung_count)
            {
                for (tag, v) in &a.inputs {
                    budget.consume(1, "async mid-scan input")?;
                    image.write_bool(tag, *v)?;
                }
            }
        }

        // commit_outputs: everything below reads the committed image.
        budget.consume(1, "commit_outputs")?;
        let mut scan_ok = true;
        for (tag, expected) in &step.expect {
            let loc = image.resolve(tag)?;
            let current = image.read_loc_bool(&loc)?;
            let actual = current.unwrap_or(false);
            if actual != *expected {
                scan_ok = false;
                mismatches.push(ScanMismatch {
                    scan,
                    tag: tag.clone(),
                    expected: *expected,
                    actual,
                    defined: current.is_some() && image.defined(&loc),
                });
            }
        }
        for (tag, expected) in &step.expect_values {
            let actual = image.read_int(tag)?;
            if actual != Some(*expected) {
                scan_ok = false;
                value_mismatches.push(ValueMismatch {
                    scan,
                    tag: tag.clone(),
                    expected: *expected,
                    actual,
                });
            }
        }
        if !scan_ok && failed_scan.is_none() {
            failed_scan = Some(scan);
        }
        let mut committed = BTreeMap::new();
        for name in watch.bools.values() {
            if let Some(v) = image.read_bool(name)? {
                committed.insert(name.clone(), v);
            }
        }
        let mut values = BTreeMap::new();
        for name in watch.ints.values() {
            if let Some(v) = image.read_int(name)? {
                values.insert(name.clone(), v);
            }
        }
        let fb_instances: BTreeMap<String, FbInstance> = rt
            .instances
            .iter()
            .map(|(k, v)| {
                (
                    fb_names.get(k).cloned().unwrap_or_else(|| k.clone()),
                    v.clone(),
                )
            })
            .collect();
        let plant_writes = {
            let view = &image;
            plant.step(
                &|tag: &str| Ok(view.read_bool(tag)?.unwrap_or(false)),
                dt_ms,
                budget,
            )?
        };
        traces.push(ScanTrace {
            scan,
            inputs: step.inputs.clone(),
            state: committed,
            passed: scan_ok,
            dt_ms,
            time_ms,
            values,
            fb_instances,
            plant_writes: plant_writes.clone(),
        });
        // Plant feedback becomes visible to the next scan's logic.
        for (tag, v) in &plant_writes {
            image.write_bool(tag, *v)?;
        }
    }
    warnings.extend(rt.warnings.iter().cloned());

    Ok(ScenarioReport {
        pou: sem_pou.name().to_string(),
        scan_count: scenario.scans.len(),
        passed: mismatches.is_empty() && value_mismatches.is_empty(),
        failed_scan,
        mismatches,
        value_mismatches,
        traces,
        warnings,
        dialect: Some(dialect),
        prescan: Some(prescan_report),
        verified_by: vec![VERIFIED_BY_PLC_SIM.to_string()],
        vendor_ide_tested: false,
    })
}

#[cfg(test)]
#[path = "semir_tests.rs"]
pub(crate) mod tests;
