//! `L2 ExecIR`: read-only flat execution stream (§3.3), produced only by
//! [`lower_to_exec`] / [`lower_pou_to_exec`].
//!
//! * Success-only caching: each `SemPou` owns an `OnceLock<(Arc<ExecPou>, u64)>`
//!   that is written **only after** a lowering succeeded; a `BUDGET_EXCEEDED`
//!   failure is never cached, and every cache hit still charges
//!   [`EXEC_CACHE_HIT_COST`] to the caller's budget.
//! * [`MemoryArena`]: byte-array view of `%I` / `%Q` / `%M` / `%DB` absolute
//!   addresses with dialect byte order (S7 `%MW0` big endian, slices `.%X0` LSB-based).
//! * [`prescan`]: the cycle-0 contract of the explicit dialect.

use crate::dialect::{DialectProfile, Endianness, PrescanBehavior};
use crate::errors::PlcError;
use crate::ident;
use crate::ledger::FuelBudget;
use crate::sem::{PouId, SemIR, SemPou, SemTag};
use crate::{
    CoilKind, ContactKind, FbdGraph, FbdNodeKind, LdNode, PinBinding, PouBody, PouKind, PouLanguage,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Fixed light cost charged on every cache hit, so cached lowering of a huge
/// project can never bypass a request budget.
pub const EXEC_CACHE_HIT_COST: u64 = 1;

/// One FBD input wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FbdInput {
    pub to_pin: Option<String>,
    pub from_node: String,
    pub from_pin: Option<String>,
}

/// Flat execution operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ExecOp {
    /// Rung start: power flow = TRUE.
    PowerOn,
    Contact {
        id: String,
        operand: String,
        kind: ContactKind,
    },
    /// Save power flow; the following ops evaluate the first branch.
    BranchOpen,
    /// OR the branch result into the accumulator, restart from the saved power flow.
    BranchNext,
    /// OR the last branch and continue with the accumulated power flow.
    BranchClose,
    Coil {
        id: String,
        operand: String,
        kind: CoilKind,
    },
    /// FB / function call evaluated inline (state updated on the spot).
    Call {
        id: String,
        name: String,
        instance: Option<String>,
        inputs: Vec<PinBinding>,
        outputs: Vec<PinBinding>,
    },
    FbdNode {
        id: String,
        kind: FbdNodeKind,
        label: String,
        type_name: Option<String>,
        inputs: Vec<FbdInput>,
    },
    SfcStep {
        id: String,
        name: String,
        initial: bool,
        actions: Vec<String>,
    },
    SfcTransition {
        id: String,
        from_step: String,
        to_step: String,
        condition: String,
    },
    /// Textual body (ST / IL) carried verbatim until a textual lowering exists.
    Opaque {
        language: PouLanguage,
        source: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BasicBlock {
    pub label: String,
    pub ops: Vec<ExecOp>,
}

/// Explicit FB state slot.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct FbSlot {
    pub instance: String,
    pub fb_type: String,
}

/// Lowered POU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecPou {
    pub id: PouId,
    pub name: String,
    pub kind: PouKind,
    pub language: PouLanguage,
    pub revision: u64,
    pub blocks: Vec<BasicBlock>,
    pub fb_slots: Vec<FbSlot>,
    /// Folded tag key -> absolute address (globals and this POU's locals).
    pub addressed: BTreeMap<String, PhysAddr>,
    /// Addresses that are not `%I/%Q/%M/%DB` (e.g. Logix module tags), kept verbatim.
    pub unmapped_addresses: BTreeMap<String, String>,
}

/// Lowered project (per-POU `Arc` shards shared with the `SemPou` caches).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecIR {
    pub dialect: DialectProfile,
    pub pous: BTreeMap<PouId, Arc<ExecPou>>,
    /// Programs in declaration order (the scan order input).
    pub scan_order: Vec<PouId>,
}

/// Lower one POU shard, using its success-only cache.
pub fn lower_pou_to_exec(
    sem: &SemIR,
    pou: &SemPou,
    budget: &mut FuelBudget,
) -> Result<Arc<ExecPou>, PlcError> {
    if let Some((exec, _cost)) = pou.exec_cache.get() {
        budget.consume(EXEC_CACHE_HIT_COST, "lower_pou_to_exec cache hit")?;
        return Ok(Arc::clone(exec));
    }
    let before = budget.remaining_steps;
    // On `Err` we return before touching the cache: failures are never memoized.
    let exec = Arc::new(lower_uncached(sem, pou, budget)?);
    let spent = before.saturating_sub(budget.remaining_steps);
    match pou.exec_cache.set((Arc::clone(&exec), spent)) {
        Ok(()) => Ok(exec),
        // Another thread won the race with an equivalent success; share it.
        Err(_) => Ok(pou
            .exec_cache
            .get()
            .map(|(e, _)| Arc::clone(e))
            .unwrap_or(exec)),
    }
}

/// The single `SemIR -> ExecIR` lowering (success-only cached on the snapshot).
pub fn lower_to_exec(sem: &SemIR, budget: &mut FuelBudget) -> Result<Arc<ExecIR>, PlcError> {
    if let Some((exec, _cost)) = sem.exec_cache().get() {
        budget.consume(EXEC_CACHE_HIT_COST, "lower_to_exec cache hit")?;
        return Ok(Arc::clone(exec));
    }
    let before = budget.remaining_steps;
    let mut pous = BTreeMap::new();
    for pou in sem.pous() {
        pous.insert(pou.id().clone(), lower_pou_to_exec(sem, pou, budget)?);
    }
    let scan_order = sem
        .declaration_order()
        .iter()
        .filter(|id| {
            sem.pou_by_id(id)
                .is_some_and(|p| p.kind() == PouKind::Program)
        })
        .cloned()
        .collect();
    let exec = Arc::new(ExecIR {
        dialect: sem.dialect(),
        pous,
        scan_order,
    });
    let spent = before.saturating_sub(budget.remaining_steps);
    match sem.exec_cache().set((Arc::clone(&exec), spent)) {
        Ok(()) => Ok(exec),
        Err(_) => Ok(sem
            .exec_cache()
            .get()
            .map(|(e, _)| Arc::clone(e))
            .unwrap_or(exec)),
    }
}

/// Steps recorded for a cached successful lowering of `pou` (`None` if not cached).
pub fn cached_lowering_cost(pou: &SemPou) -> Option<u64> {
    pou.exec_cache.get().map(|(_, cost)| *cost)
}

fn lower_uncached(sem: &SemIR, pou: &SemPou, budget: &mut FuelBudget) -> Result<ExecPou, PlcError> {
    budget.consume(1, "lower pou")?;
    let mut blocks = Vec::new();
    let mut fb_slots = BTreeSet::new();
    match pou.body() {
        PouBody::Ladder(rungs) => {
            for rung in rungs {
                budget.consume(1, "lower rung")?;
                let mut ops = vec![ExecOp::PowerOn];
                lower_ld(&rung.root, 0, budget, &mut ops, &mut fb_slots)?;
                blocks.push(BasicBlock {
                    label: format!("rung_{}", rung.number),
                    ops,
                });
            }
        }
        PouBody::Fbd(graph) => blocks.push(BasicBlock {
            label: "fbd".into(),
            ops: lower_fbd(graph, budget, &mut fb_slots)?,
        }),
        PouBody::Sfc(chart) => {
            let mut ops = Vec::new();
            for s in &chart.steps {
                budget.consume(1, "lower sfc step")?;
                ops.push(ExecOp::SfcStep {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    initial: s.initial,
                    actions: s.actions.clone(),
                });
            }
            for t in &chart.transitions {
                budget.consume(1, "lower sfc transition")?;
                ops.push(ExecOp::SfcTransition {
                    id: t.id.clone(),
                    from_step: t.from_step.clone(),
                    to_step: t.to_step.clone(),
                    condition: t.condition.clone(),
                });
            }
            blocks.push(BasicBlock {
                label: "sfc".into(),
                ops,
            });
        }
        PouBody::StructuredText(src) | PouBody::InstructionList(src) => {
            budget.consume(1, "lower text body")?;
            blocks.push(BasicBlock {
                label: "text".into(),
                ops: vec![ExecOp::Opaque {
                    language: pou.language(),
                    source: src.clone(),
                }],
            });
        }
        PouBody::Empty => {}
    }
    let mut addressed = BTreeMap::new();
    let mut unmapped_addresses = BTreeMap::new();
    let pou_prefix = pou.id().as_str().to_string();
    let tags = sem
        .globals()
        .map(|t| (t.key.as_str().to_string(), t))
        .chain(pou.locals().map(|t| (format!("{pou_prefix}.{}", t.key), t)));
    for (key, tag) in tags {
        if let Some(addr) = &tag.address {
            budget.consume(1, "map address")?;
            match PhysAddr::parse(addr) {
                Ok(a) => {
                    addressed.insert(key, a);
                }
                Err(_) => {
                    unmapped_addresses.insert(key, addr.clone());
                }
            }
        }
    }
    Ok(ExecPou {
        id: pou.id().clone(),
        name: pou.name().to_string(),
        kind: pou.kind(),
        language: pou.language(),
        revision: pou.revision(),
        blocks,
        fb_slots: fb_slots.into_iter().collect(),
        addressed,
        unmapped_addresses,
    })
}

fn lower_ld(
    node: &LdNode,
    depth: usize,
    budget: &mut FuelBudget,
    ops: &mut Vec<ExecOp>,
    slots: &mut BTreeSet<FbSlot>,
) -> Result<(), PlcError> {
    budget.check_depth(depth, "lower ladder")?;
    budget.consume(1, "lower ladder node")?;
    match node {
        LdNode::Series { items } => {
            for i in items {
                lower_ld(i, depth + 1, budget, ops, slots)?;
            }
        }
        LdNode::Parallel { branches } => {
            ops.push(ExecOp::BranchOpen);
            for (i, b) in branches.iter().enumerate() {
                if i > 0 {
                    ops.push(ExecOp::BranchNext);
                }
                lower_ld(b, depth + 1, budget, ops, slots)?;
            }
            ops.push(ExecOp::BranchClose);
        }
        LdNode::Contact {
            id,
            operand,
            contact_kind,
        } => ops.push(ExecOp::Contact {
            id: id.clone(),
            operand: operand.clone(),
            kind: *contact_kind,
        }),
        LdNode::Coil {
            id,
            operand,
            coil_kind,
        } => ops.push(ExecOp::Coil {
            id: id.clone(),
            operand: operand.clone(),
            kind: *coil_kind,
        }),
        LdNode::Block {
            id,
            name,
            instance,
            inputs,
            outputs,
        } => {
            if let Some(inst) = instance {
                slots.insert(FbSlot {
                    instance: inst.clone(),
                    fb_type: name.clone(),
                });
            }
            ops.push(ExecOp::Call {
                id: id.clone(),
                name: name.clone(),
                instance: instance.clone(),
                inputs: inputs.clone(),
                outputs: outputs.clone(),
            });
        }
        LdNode::Empty => {}
    }
    Ok(())
}

/// Deterministic Kahn topological order; cyclic remainders keep id order (never dropped).
fn lower_fbd(
    graph: &FbdGraph,
    budget: &mut FuelBudget,
    slots: &mut BTreeSet<FbSlot>,
) -> Result<Vec<ExecOp>, PlcError> {
    let mut indeg: BTreeMap<&str, usize> = graph.nodes.iter().map(|n| (n.id.as_str(), 0)).collect();
    let mut succ: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut inputs: BTreeMap<&str, Vec<FbdInput>> = BTreeMap::new();
    for e in &graph.edges {
        budget.consume(1, "lower fbd edge")?;
        inputs
            .entry(e.to_node.as_str())
            .or_default()
            .push(FbdInput {
                to_pin: e.to_pin.clone(),
                from_node: e.from_node.clone(),
                from_pin: e.from_pin.clone(),
            });
        if indeg.contains_key(e.from_node.as_str()) {
            if let Some(d) = indeg.get_mut(e.to_node.as_str()) {
                *d += 1;
                succ.entry(e.from_node.as_str())
                    .or_default()
                    .push(e.to_node.as_str());
            }
        }
    }
    let mut ready: BTreeSet<&str> = indeg
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut order: Vec<&str> = Vec::with_capacity(graph.nodes.len());
    while let Some(id) = ready.pop_first() {
        budget.consume(1, "lower fbd node")?;
        order.push(id);
        for next in succ.get(id).map(Vec::as_slice).unwrap_or_default() {
            if let Some(d) = indeg.get_mut(next) {
                *d = d.saturating_sub(1);
                if *d == 0 {
                    ready.insert(next);
                }
            }
        }
    }
    let placed: BTreeSet<&str> = order.iter().copied().collect();
    let mut rest: Vec<&str> = indeg
        .keys()
        .copied()
        .filter(|id| !placed.contains(id))
        .collect();
    rest.sort_unstable();
    order.extend(rest);
    let by_id: BTreeMap<&str, &crate::FbdNode> =
        graph.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut ops = Vec::with_capacity(order.len());
    for id in order {
        if let Some(n) = by_id.get(id) {
            if n.kind == FbdNodeKind::Block {
                if let Some(t) = &n.type_name {
                    slots.insert(FbSlot {
                        instance: n.label.clone(),
                        fb_type: t.clone(),
                    });
                }
            }
            ops.push(ExecOp::FbdNode {
                id: n.id.clone(),
                kind: n.kind,
                label: n.label.clone(),
                type_name: n.type_name.clone(),
                inputs: inputs.remove(id).unwrap_or_default(),
            });
        }
    }
    Ok(ops)
}

// ---------------------------------------------------------------------------
// MemoryArena
// ---------------------------------------------------------------------------

/// Absolute memory area.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    Input,
    Output,
    Memory,
    DataBlock(u32),
}

/// Access width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccessSize {
    Bit,
    Byte,
    Word,
    DWord,
    LWord,
}

impl AccessSize {
    /// Bytes touched (`Bit` touches one byte).
    pub fn bytes(self) -> usize {
        match self {
            Self::Bit | Self::Byte => 1,
            Self::Word => 2,
            Self::DWord => 4,
            Self::LWord => 8,
        }
    }
}

/// Parsed absolute address such as `%MW0`, `%M1.0`, `%IX0.3`, `%DB1.DBW2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PhysAddr {
    pub area: Area,
    pub size: AccessSize,
    pub byte: u32,
    pub bit: u8,
}

fn parse_num<T: std::str::FromStr>(s: &str, raw: &str) -> Result<T, PlcError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PlcError::invalid_args(format!(
            "invalid address `{raw}`: bad number `{s}`"
        )));
    }
    s.parse::<T>()
        .map_err(|_| PlcError::invalid_args(format!("invalid address `{raw}`: `{s}` out of range")))
}

fn size_of(c: Option<char>) -> Option<AccessSize> {
    match c {
        Some('X') => Some(AccessSize::Bit),
        Some('B') => Some(AccessSize::Byte),
        Some('W') => Some(AccessSize::Word),
        Some('D') => Some(AccessSize::DWord),
        Some('L') => Some(AccessSize::LWord),
        _ => None,
    }
}

impl PhysAddr {
    /// Parse `%I|%Q|%M [X|B|W|D|L] byte[.bit]` and `%DB<n>.DB<X|B|W|D|L>byte[.bit]`.
    pub fn parse(raw: &str) -> Result<Self, PlcError> {
        let bad = |why: &str| PlcError::invalid_args(format!("invalid address `{raw}`: {why}"));
        let s = ident::fold(raw);
        let Some(rest) = s.strip_prefix('%') else {
            return Err(bad("missing `%`"));
        };
        let (area, rest) = if let Some(db) = rest.strip_prefix("DB") {
            let (num, tail) = db.split_once('.').ok_or_else(|| bad("expected `.DB`"))?;
            let tail = tail
                .strip_prefix("DB")
                .ok_or_else(|| bad("expected `.DB`"))?;
            (Area::DataBlock(parse_num(num, raw)?), tail)
        } else if let Some(r) = rest.strip_prefix('I') {
            (Area::Input, r)
        } else if let Some(r) = rest.strip_prefix('Q') {
            (Area::Output, r)
        } else if let Some(r) = rest.strip_prefix('M') {
            (Area::Memory, r)
        } else {
            return Err(bad("unknown area"));
        };
        let explicit = size_of(rest.chars().next());
        let body = if explicit.is_some() { &rest[1..] } else { rest };
        let (byte_s, bit_s) = match body.split_once('.') {
            Some((b, bit)) => (b, Some(bit)),
            None => (body, None),
        };
        let byte: u32 = parse_num(byte_s, raw)?;
        let size = match (explicit, bit_s) {
            (Some(AccessSize::Bit), Some(_)) | (None, Some(_)) => AccessSize::Bit,
            (Some(AccessSize::Bit), None) | (None, None) => {
                return Err(bad("bit access needs `.bit`"));
            }
            (Some(_), Some(_)) => return Err(bad("only bit access takes `.bit`")),
            (Some(sz), None) => sz,
        };
        let bit: u8 = match bit_s {
            Some(b) => parse_num(b, raw)?,
            None => 0,
        };
        if bit > 7 {
            return Err(bad("bit index must be 0..=7"));
        }
        Ok(Self {
            area,
            size,
            byte,
            bit,
        })
    }
}

/// Byte-array view of the absolute memory areas; overlapping accesses
/// (`%MW0` vs `%MB1` vs `%M1.0`) alias the same bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryArena {
    order: Endianness,
    max_bytes: usize,
    areas: BTreeMap<Area, Vec<u8>>,
}

impl MemoryArena {
    /// Arena using the dialect's word byte order; `max_bytes` bounds total growth.
    pub fn new(dialect: DialectProfile, max_bytes: usize) -> Self {
        Self {
            order: dialect.meta().word_byte_order,
            max_bytes,
            areas: BTreeMap::new(),
        }
    }

    pub fn byte_order(&self) -> Endianness {
        self.order
    }

    fn allocated(&self) -> usize {
        self.areas.values().map(Vec::len).sum()
    }

    fn range(addr: &PhysAddr) -> Result<(usize, usize), PlcError> {
        let start = usize::try_from(addr.byte)
            .map_err(|_| PlcError::invalid_args("address offset out of range"))?;
        let end = start
            .checked_add(addr.size.bytes())
            .ok_or_else(|| PlcError::invalid_args("address offset overflow"))?;
        Ok((start, end))
    }

    fn bytes_mut(&mut self, addr: &PhysAddr) -> Result<&mut [u8], PlcError> {
        let (start, end) = Self::range(addr)?;
        let current = self.areas.get(&addr.area).map_or(0, Vec::len);
        if end > current {
            let grow = end - current;
            if self.allocated().saturating_add(grow) > self.max_bytes {
                return Err(PlcError::budget_exceeded(format!(
                    "MemoryArena: growing {:?} to {end} bytes exceeds max_bytes {}",
                    addr.area, self.max_bytes
                )));
            }
        }
        let area = self.areas.entry(addr.area).or_default();
        if area.len() < end {
            area.resize(end, 0);
        }
        Ok(&mut area[start..end])
    }

    fn bytes(&self, addr: &PhysAddr) -> Result<Vec<u8>, PlcError> {
        let (start, end) = Self::range(addr)?;
        let area = self.areas.get(&addr.area).map_or(&[][..], Vec::as_slice);
        Ok((start..end)
            .map(|i| area.get(i).copied().unwrap_or(0))
            .collect())
    }

    /// Read an unsigned value (bit accesses yield `0` / `1`). Unwritten bytes read as `0`.
    pub fn read(&self, addr: &PhysAddr) -> Result<u64, PlcError> {
        let bytes = self.bytes(addr)?;
        if addr.size == AccessSize::Bit {
            return Ok(u64::from((bytes[0] >> addr.bit) & 1));
        }
        Ok(match self.order {
            Endianness::Big => bytes.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b)),
            Endianness::Little => bytes
                .iter()
                .rev()
                .fold(0u64, |acc, b| (acc << 8) | u64::from(*b)),
        })
    }

    /// Write an unsigned value; `INVALID_ARGS` when it does not fit the access width.
    pub fn write(&mut self, addr: &PhysAddr, value: u64) -> Result<(), PlcError> {
        let width = addr.size.bytes();
        let fits = match addr.size {
            AccessSize::Bit => value <= 1,
            AccessSize::LWord => true,
            _ => value >> (width * 8) == 0,
        };
        if !fits {
            return Err(PlcError::invalid_args(format!(
                "value {value} does not fit {:?}",
                addr.size
            )));
        }
        let order = self.order;
        let bit = addr.bit;
        let bytes = self.bytes_mut(addr)?;
        if addr.size == AccessSize::Bit {
            if value == 1 {
                bytes[0] |= 1 << bit;
            } else {
                bytes[0] &= !(1 << bit);
            }
            return Ok(());
        }
        for (i, slot) in bytes.iter_mut().enumerate() {
            let shift = match order {
                Endianness::Big => (width - 1 - i) * 8,
                Endianness::Little => i * 8,
            };
            *slot = ((value >> shift) & 0xff) as u8;
        }
        Ok(())
    }

    fn slice_bit_addr(&self, addr: &PhysAddr, bit: u8) -> Result<PhysAddr, PlcError> {
        let width = addr.size.bytes();
        if addr.size == AccessSize::Bit || usize::from(bit) >= width * 8 {
            return Err(PlcError::invalid_args(format!(
                "slice .%X{bit} out of range for {:?}",
                addr.size
            )));
        }
        let idx = usize::from(bit / 8);
        let byte_off = match self.order {
            Endianness::Big => width - 1 - idx,
            Endianness::Little => idx,
        };
        let byte = u32::try_from(byte_off)
            .ok()
            .and_then(|o| addr.byte.checked_add(o))
            .ok_or_else(|| PlcError::invalid_args("slice offset overflow"))?;
        Ok(PhysAddr {
            area: addr.area,
            size: AccessSize::Bit,
            byte,
            bit: bit % 8,
        })
    }

    /// TIA slice read `<word>.%X<bit>`: bit counted from the value's LSB,
    /// independent of the storage byte order.
    pub fn read_slice(&self, addr: &PhysAddr, bit: u8) -> Result<bool, PlcError> {
        let a = self.slice_bit_addr(addr, bit)?;
        Ok(self.read(&a)? == 1)
    }

    pub fn write_slice(&mut self, addr: &PhysAddr, bit: u8, value: bool) -> Result<(), PlcError> {
        let a = self.slice_bit_addr(addr, bit)?;
        self.write(&a, u64::from(value))
    }

    /// Convenience: parse and read.
    pub fn read_str(&self, addr: &str) -> Result<u64, PlcError> {
        self.read(&PhysAddr::parse(addr)?)
    }

    /// Convenience: parse and write.
    pub fn write_str(&mut self, addr: &str, value: u64) -> Result<(), PlcError> {
        self.write(&PhysAddr::parse(addr)?, value)
    }
}

// ---------------------------------------------------------------------------
// Scan state and cycle-0 prescan
// ---------------------------------------------------------------------------

/// Symbolic slot value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Value {
    Bool(bool),
    Int(i64),
    Text(String),
}

/// Runtime state: absolute arena + symbolic slot table (folded keys, deterministic).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanState {
    pub arena: MemoryArena,
    pub slots: BTreeMap<String, Value>,
    /// Number of completed prescans (0 = cold start).
    pub prescans: u64,
}

impl ScanState {
    pub fn new(dialect: DialectProfile, max_arena_bytes: usize) -> Self {
        Self {
            arena: MemoryArena::new(dialect, max_arena_bytes),
            slots: BTreeMap::new(),
            prescans: 0,
        }
    }
}

/// What the cycle-0 prescan did (all lists sorted, deterministic).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct PrescanReport {
    pub initialized: Vec<String>,
    pub preserved: Vec<String>,
    pub cleared: Vec<String>,
    pub edge_preset: Vec<String>,
}

fn is_int_type(t: &str) -> bool {
    matches!(
        ident::fold(t).as_str(),
        "SINT"
            | "INT"
            | "DINT"
            | "LINT"
            | "USINT"
            | "UINT"
            | "UDINT"
            | "ULINT"
            | "BYTE"
            | "WORD"
            | "DWORD"
            | "LWORD"
            | "TIME"
            | "LTIME"
    )
}

fn parse_int_literal(s: &str) -> Option<i64> {
    let clean: String = s.chars().filter(|c| *c != '_').collect();
    let (neg, body) = match clean.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, clean.strip_prefix('+').unwrap_or(&clean)),
    };
    let v = if let Some(h) = body.strip_prefix("16#") {
        i64::from_str_radix(h, 16).ok()?
    } else if let Some(b) = body.strip_prefix("2#") {
        i64::from_str_radix(b, 2).ok()?
    } else if let Some(o) = body.strip_prefix("8#") {
        i64::from_str_radix(o, 8).ok()?
    } else {
        body.parse::<i64>().ok()?
    };
    Some(if neg { -v } else { v })
}

/// IEC initial value of a declaration (standard default initial values when none is declared).
pub fn initial_value(tag: &SemTag) -> Value {
    let is_bool = ident::fold(&tag.data_type) == "BOOL";
    match tag.initial_value.as_deref().map(str::trim) {
        Some(v) if is_bool => Value::Bool(matches!(ident::fold(v).as_str(), "TRUE" | "1")),
        Some(v) => match parse_int_literal(v) {
            Some(i) => Value::Int(i),
            None => Value::Text(v.to_string()),
        },
        None if is_bool => Value::Bool(false),
        None if is_int_type(&tag.data_type) => Value::Int(0),
        None => Value::Text(String::new()),
    }
}

fn store(
    state: &mut ScanState,
    key: &str,
    addr: Option<&PhysAddr>,
    v: &Value,
) -> Result<(), PlcError> {
    match addr {
        Some(a) => {
            let raw = match v {
                Value::Bool(b) => u64::from(*b),
                Value::Int(i) => {
                    let width_bits = (a.size.bytes() * 8) as u32;
                    if width_bits >= 64 {
                        *i as u64
                    } else {
                        (*i as u64) & ((1u64 << width_bits) - 1)
                    }
                }
                Value::Text(_) => return Ok(()),
            };
            state.arena.write(a, raw)
        }
        None => {
            state.slots.insert(key.to_string(), v.clone());
            Ok(())
        }
    }
}

fn load_bool(state: &ScanState, key: &str, addr: Option<&PhysAddr>) -> bool {
    match addr {
        Some(a) => matches!(state.arena.read(a), Ok(v) if v != 0),
        None => matches!(
            state.slots.get(key),
            Some(Value::Bool(true)) | Some(Value::Int(1..))
        ),
    }
}

/// Cycle-0 `prescan(dialect)` run once before cycle 1, following `exec.dialect`:
///
/// * every declaration gets its initial value, except retentive ones on a warm
///   restart (`state.prescans > 0`), which are preserved;
/// * `RockwellLogix`: non-retentive `OTE` targets and `TON`/`TOF`/`TP`
///   instances are cleared, `OTL`/`OTU` targets are preserved, edge memories are
///   preset to the current operand value and `ONS` storage bits are set (no
///   false edge / one-shot on the first scan);
/// * `SiemensS7`: `OB100` semantics — non-retain reinitialized, DB `Retain` kept;
/// * `IecStrict` / `TwinCat3`: baseline from the initial declarations.
pub fn prescan(
    exec: &ExecIR,
    sem: &SemIR,
    state: &mut ScanState,
    budget: &mut FuelBudget,
) -> Result<PrescanReport, PlcError> {
    let warm = state.prescans > 0;
    let mut initialized = BTreeSet::new();
    let mut preserved = BTreeSet::new();
    let mut cleared = BTreeSet::new();
    let mut edge_preset = BTreeSet::new();
    let addr_of = |key: &str| -> Option<PhysAddr> {
        exec.pous
            .values()
            .find_map(|p| p.addressed.get(key).copied())
    };

    let mut decls: Vec<(String, &SemTag)> = sem
        .globals()
        .map(|t| (t.key.as_str().to_string(), t))
        .collect();
    for pou in sem.pous() {
        decls.extend(pou.locals().map(|t| (format!("{}.{}", pou.id(), t.key), t)));
    }
    for (key, tag) in &decls {
        budget.consume(1, "prescan declaration")?;
        if warm && tag.retain {
            preserved.insert(key.clone());
            continue;
        }
        store(state, key, addr_of(key).as_ref(), &initial_value(tag))?;
        initialized.insert(key.clone());
    }

    if exec.dialect.meta().prescan == PrescanBehavior::ClearNonRetentive {
        for (pou_id, pou) in &exec.pous {
            let sem_pou = sem.pou_by_id(pou_id);
            let resolve = |operand: &str| -> Option<String> {
                let base = crate::base_tag_name(operand)?;
                let local = format!("{pou_id}.{}", ident::fold(&base));
                let is_local = sem_pou.is_some_and(|p| p.local(&base, exec.dialect).is_some());
                Some(if is_local { local } else { ident::fold(&base) })
            };
            for op in pou.blocks.iter().flat_map(|b| b.ops.iter()) {
                budget.consume(1, "prescan op")?;
                match op {
                    ExecOp::Coil { operand, kind, .. } => {
                        let Some(key) = resolve(operand) else {
                            continue;
                        };
                        let retentive = decls.iter().any(|(k, t)| *k == key && t.retain);
                        match kind {
                            CoilKind::Normal | CoilKind::Negated if !retentive => {
                                store(state, &key, addr_of(&key).as_ref(), &Value::Bool(false))?;
                                cleared.insert(key);
                            }
                            _ => {
                                preserved.insert(key);
                            }
                        }
                    }
                    ExecOp::Call {
                        name,
                        instance: Some(inst),
                        ..
                    } if matches!(ident::fold(name).as_str(), "TON" | "TOF" | "TP") => {
                        let Some(key) = resolve(inst) else { continue };
                        state.slots.insert(format!("{key}.Q"), Value::Bool(false));
                        state.slots.insert(format!("{key}.ET"), Value::Int(0));
                        cleared.insert(key);
                    }
                    ExecOp::Contact {
                        id,
                        operand,
                        kind: ContactKind::RisingEdge | ContactKind::FallingEdge,
                    } => {
                        let Some(key) = resolve(operand) else {
                            continue;
                        };
                        let current = load_bool(state, &key, addr_of(&key).as_ref());
                        let mem = format!("__EDGE.{pou_id}.{id}");
                        state.slots.insert(mem.clone(), Value::Bool(current));
                        edge_preset.insert(mem);
                    }
                    // Logix `ONS`: prescan sets the storage bit so a rung that is
                    // already true on the first scan does not fire a false one-shot.
                    ExecOp::Call { name, inputs, .. } => {
                        let Some(bit) = crate::logix_ons_storage(name, inputs) else {
                            continue;
                        };
                        let Some(key) = resolve(bit) else { continue };
                        store(state, &key, addr_of(&key).as_ref(), &Value::Bool(true))?;
                        edge_preset.insert(key);
                    }
                    _ => {}
                }
            }
        }
    }
    // An output both cleared and preserved (mixed OTE/OTL) is reported as cleared only.
    let preserved: BTreeSet<String> = preserved.difference(&cleared).cloned().collect();
    state.prescans = state.prescans.saturating_add(1);
    Ok(PrescanReport {
        initialized: initialized.into_iter().collect(),
        preserved: preserved.into_iter().collect(),
        cleared: cleared.into_iter().collect(),
        edge_preset: edge_preset.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::PlcErrorCode;
    use crate::ledger::FuelBudget;
    use crate::proj::tests::sample_project;
    use crate::proj::{FieldValue, ProjIR};
    use crate::sem::{freeze, FreezeOpts};
    use crate::{Rung, SfcChart, SfcStep, SfcTransition};

    fn sem_for(dialect: DialectProfile) -> SemIR {
        let p = ProjIR::from_project(&sample_project(), dialect);
        match freeze(&p, &FreezeOpts::default(), &mut FuelBudget::default()) {
            Ok(s) => s,
            Err(e) => panic!("freeze: {e}"),
        }
    }

    #[test]
    fn small_budget_failure_never_poisons_the_cache() {
        let sem = sem_for(DialectProfile::SiemensS7);
        let Some(main) = sem.pou("Main") else {
            panic!("missing")
        };
        let mut tiny = FuelBudget::new(2, 64, 1 << 20);
        let e = lower_pou_to_exec(&sem, main, &mut tiny).err();
        assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
        assert!(
            !main.is_exec_cached(),
            "Err(BudgetExceeded) must not be cached"
        );
        let e = lower_to_exec(&sem, &mut FuelBudget::new(1, 64, 1 << 20)).err();
        assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
        assert!(!main.is_exec_cached());

        let mut big = FuelBudget::new(1_000, 64, 1 << 20);
        let first = lower_pou_to_exec(&sem, main, &mut big);
        let Ok(first) = first else {
            panic!("lowering failed")
        };
        let cost = 1_000 - big.remaining_steps;
        assert!(cost > EXEC_CACHE_HIT_COST);
        assert_eq!(cached_lowering_cost(main), Some(cost));

        // Cache hit: same Arc, but still charges the light read cost.
        let mut hit = FuelBudget::new(10, 64, 1 << 20);
        let second = lower_pou_to_exec(&sem, main, &mut hit);
        let Ok(second) = second else {
            panic!("hit failed")
        };
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(hit.remaining_steps, 10 - EXEC_CACHE_HIT_COST);
        let mut empty = FuelBudget::new(0, 64, 1 << 20);
        assert!(lower_pou_to_exec(&sem, main, &mut empty).is_err());

        let mut b = FuelBudget::default();
        let whole = lower_to_exec(&sem, &mut b);
        let Ok(whole) = whole else {
            panic!("whole failed")
        };
        assert_eq!(whole.scan_order.len(), 1);
        let again = lower_to_exec(&sem, &mut b);
        assert!(matches!(again, Ok(ref a) if Arc::ptr_eq(a, &whole)));
    }

    #[test]
    fn ladder_lowering_keeps_every_rung_and_branch_structure() {
        let sem = sem_for(DialectProfile::IecStrict);
        let Some(main) = sem.pou("Main") else {
            panic!("missing")
        };
        let Ok(exec) = lower_pou_to_exec(&sem, main, &mut FuelBudget::default()) else {
            panic!("lowering failed")
        };
        assert_eq!(exec.blocks.len(), 1);
        assert_eq!(exec.blocks[0].ops.len(), 3);
        assert!(matches!(exec.blocks[0].ops[0], ExecOp::PowerOn));
        assert_eq!(
            exec.addressed.get("START"),
            Some(&PhysAddr {
                area: Area::Input,
                size: AccessSize::Bit,
                byte: 0,
                bit: 0
            })
        );
    }

    #[test]
    fn s7_mw0_is_big_endian_and_slices_are_lsb_based() {
        let mut m = MemoryArena::new(DialectProfile::SiemensS7, 64);
        assert!(m.write_str("%MW0", 1).is_ok());
        assert!(matches!(m.read_str("%M1.0"), Ok(1)));
        assert!(matches!(m.read_str("%M0.0"), Ok(0)));
        assert!(matches!(m.read_str("%MB0"), Ok(0)));
        assert!(matches!(m.read_str("%MB1"), Ok(1)));
        let Ok(mw0) = PhysAddr::parse("%MW0") else {
            panic!("parse")
        };
        assert!(matches!(m.read_slice(&mw0, 0), Ok(true)));
        assert!(matches!(m.read_slice(&mw0, 8), Ok(false)));
        assert!(m.write_str("%MW0", 0x0100).is_ok());
        assert!(matches!(m.read_str("%M0.0"), Ok(1)));
        assert!(matches!(m.read_slice(&mw0, 8), Ok(true)));
        assert!(matches!(m.read_slice(&mw0, 0), Ok(false)));
        assert!(m.write_slice(&mw0, 15, true).is_ok());
        assert!(matches!(m.read_str("%MW0"), Ok(0x8100)));
        assert!(matches!(m.read_str("%M0.7"), Ok(1)));
        assert!(m.read_slice(&mw0, 16).is_err());
        // Overlap with the next word and DB areas stays isolated per area.
        assert!(m.write_str("%MD0", 0x0102_0304).is_ok());
        assert!(matches!(m.read_str("%MW2"), Ok(0x0304)));
        assert!(m.write_str("%DB1.DBW0", 1).is_ok());
        assert!(matches!(m.read_str("%DB1.DBX1.0"), Ok(1)));
        assert!(matches!(m.read_str("%MW0"), Ok(0x0102)));
    }

    #[test]
    fn little_endian_dialects_and_address_boundaries() {
        let mut m = MemoryArena::new(DialectProfile::TwinCat3, 16);
        assert!(m.write_str("%MW0", 1).is_ok());
        assert!(matches!(m.read_str("%MX0.0"), Ok(1)));
        assert!(matches!(m.read_str("%M1.0"), Ok(0)));
        let Ok(mw0) = PhysAddr::parse("%MW0") else {
            panic!("parse")
        };
        assert!(matches!(m.read_slice(&mw0, 0), Ok(true)));
        assert!(m.write_str("%MW0", 0x1_0000).is_err());
        assert!(m.write_str("%MX0.0", 2).is_err());
        assert!(m.write_str("%MB16", 1).is_err(), "exceeds max_bytes");
        assert!(matches!(m.read_str("%QW100"), Ok(0)));
        for bad in [
            "MW0", "%M0.8", "%MW0.1", "%M3", "%Z0", "%DB1.W0", "%MW", "%M-1.0", "",
        ] {
            assert!(PhysAddr::parse(bad).is_err(), "{bad}");
        }
        assert!(matches!(
            PhysAddr::parse("%ix2.7"),
            Ok(PhysAddr {
                area: Area::Input,
                size: AccessSize::Bit,
                byte: 2,
                bit: 7
            })
        ));
    }

    #[test]
    fn prescan_logix_clears_ote_and_presets_edges_keeps_otl() {
        let mut p = ProjIR::from_project(&sample_project(), DialectProfile::RockwellLogix);
        p.global_tags[0].address = FieldValue::Inherit;
        p.global_tags.push(crate::proj::ProjTag {
            name: "Latched".into(),
            data_type: "BOOL".into(),
            scope: crate::VarScope::Global,
            address: FieldValue::Inherit,
            initial_value: FieldValue::Explicit("TRUE".into()),
            comment: FieldValue::Inherit,
            retain: FieldValue::Explicit(true),
            extensions: Default::default(),
        });
        if let PouBody::Ladder(rungs) = &mut p.pous[0].body {
            rungs.push(Rung {
                number: 1,
                comment: None,
                raw_text: None,
                root: LdNode::Series {
                    items: vec![
                        LdNode::Contact {
                            id: "e1".into(),
                            operand: "Start".into(),
                            contact_kind: ContactKind::RisingEdge,
                        },
                        LdNode::Coil {
                            id: "l1".into(),
                            operand: "Latched".into(),
                            coil_kind: CoilKind::Set,
                        },
                        LdNode::Block {
                            id: "t1".into(),
                            name: "TON".into(),
                            instance: Some("Timer1".into()),
                            inputs: vec![],
                            outputs: vec![],
                        },
                    ],
                },
            });
        }
        let Ok(sem) = freeze(&p, &FreezeOpts::default(), &mut FuelBudget::default()) else {
            panic!("freeze")
        };
        let mut b = FuelBudget::default();
        let Ok(exec) = lower_to_exec(&sem, &mut b) else {
            panic!("lower")
        };
        let mut st = ScanState::new(DialectProfile::RockwellLogix, 64);
        st.slots.insert("START".into(), Value::Bool(true));
        let Ok(r) = prescan(&exec, &sem, &mut st, &mut b) else {
            panic!("prescan")
        };
        assert_eq!(r.cleared, vec!["MOTOR".to_string(), "TIMER1".to_string()]);
        assert!(r.preserved.contains(&"LATCHED".to_string()));
        assert_eq!(r.edge_preset, vec!["__EDGE.MAIN.e1".to_string()]);
        assert_eq!(st.slots.get("MOTOR"), Some(&Value::Bool(false)));
        assert_eq!(st.slots.get("LATCHED"), Some(&Value::Bool(true)));
        // Warm restart: the retentive latch is preserved, not re-initialized.
        st.slots.insert("LATCHED".into(), Value::Bool(false));
        let Ok(r2) = prescan(&exec, &sem, &mut st, &mut b) else {
            panic!("prescan")
        };
        assert!(r2.preserved.contains(&"LATCHED".to_string()));
        assert_eq!(st.slots.get("LATCHED"), Some(&Value::Bool(false)));
    }

    #[test]
    fn prescan_logix_sets_ons_storage_bits_only_for_logix() {
        let mut project = sample_project();
        project.global_tags.push(crate::Tag {
            name: "Start_ONS".into(),
            data_type: "BOOL".into(),
            scope: crate::VarScope::Global,
            address: None,
            initial_value: Some("FALSE".into()),
            comment: None,
        });
        if let PouBody::Ladder(rungs) = &mut project.pous[0].body {
            rungs[0].root = LdNode::Series {
                items: vec![
                    LdNode::Contact {
                        id: "c1".into(),
                        operand: "Start".into(),
                        contact_kind: ContactKind::Normal,
                    },
                    LdNode::Block {
                        id: "o1".into(),
                        name: crate::LOGIX_ONS_BLOCK.into(),
                        instance: None,
                        inputs: vec![crate::PinBinding {
                            pin: crate::LOGIX_ONS_STORAGE_PIN.into(),
                            operand: "Start_ONS".into(),
                        }],
                        outputs: vec![],
                    },
                    LdNode::Coil {
                        id: "q1".into(),
                        operand: "Motor".into(),
                        coil_kind: CoilKind::Normal,
                    },
                ],
            };
        }
        for (dialect, expect_set) in [
            (DialectProfile::RockwellLogix, true),
            (DialectProfile::IecStrict, false),
        ] {
            let mut p = ProjIR::from_project(&project, dialect);
            p.global_tags[0].address = FieldValue::Inherit;
            let Ok(sem) = freeze(&p, &FreezeOpts::default(), &mut FuelBudget::default()) else {
                panic!("freeze")
            };
            let mut b = FuelBudget::default();
            let Ok(exec) = lower_to_exec(&sem, &mut b) else {
                panic!("lower")
            };
            let mut st = ScanState::new(dialect, 64);
            let Ok(r) = prescan(&exec, &sem, &mut st, &mut b) else {
                panic!("prescan")
            };
            assert_eq!(
                st.slots.get("START_ONS"),
                Some(&Value::Bool(expect_set)),
                "{dialect:?}"
            );
            assert_eq!(
                r.edge_preset.contains(&"START_ONS".to_string()),
                expect_set,
                "{dialect:?}"
            );
        }
    }

    #[test]
    fn prescan_s7_initializes_addressed_tags_in_the_arena() {
        let mut p = ProjIR::from_project(&sample_project(), DialectProfile::SiemensS7);
        p.global_tags[1].address = FieldValue::Explicit("%MW0".into());
        p.global_tags[1].data_type = "INT".into();
        p.global_tags[1].initial_value = FieldValue::Explicit("16#0001".into());
        p.pous[0].language = PouLanguage::Sfc;
        p.pous[0].body = PouBody::Sfc(SfcChart {
            steps: vec![SfcStep {
                id: "s0".into(),
                name: "Init".into(),
                initial: true,
                actions: vec![],
            }],
            transitions: vec![SfcTransition {
                id: "t0".into(),
                from_step: "s0".into(),
                to_step: "s0".into(),
                condition: "Start".into(),
            }],
        });
        let Ok(sem) = freeze(&p, &FreezeOpts::default(), &mut FuelBudget::default()) else {
            panic!("freeze")
        };
        let mut b = FuelBudget::default();
        let Ok(exec) = lower_to_exec(&sem, &mut b) else {
            panic!("lower")
        };
        let mut st = ScanState::new(DialectProfile::SiemensS7, 64);
        let Ok(r) = prescan(&exec, &sem, &mut st, &mut b) else {
            panic!("prescan")
        };
        assert!(r.cleared.is_empty());
        assert_eq!(
            r.initialized,
            vec!["MOTOR".to_string(), "START".to_string()]
        );
        assert!(matches!(st.arena.read_str("%M1.0"), Ok(1)));
        assert!(matches!(st.arena.read_str("%M0.0"), Ok(0)));
        assert!(matches!(st.arena.read_str("%I0.0"), Ok(0)));
    }
}
