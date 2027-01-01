//! Physical-address aliasing analysis over `L2 ExecIR` (`PLC020` / `PLC021`).
//!
//! Every byte / bit layout question is answered by `plc_ir::exec::MemoryArena`
//! itself (the single source of truth for dialect byte order): the footprint of
//! an access is obtained by writing all-ones into a scratch arena of the
//! project's [`DialectProfile`] and reading the touched bits back. Nothing here
//! re-derives endianness, so `SiemensS7` `%MW0` = `%MB0` (high byte, value bits
//! 8–15) + `%MB1` (low byte, bits 0–7), `%M0.0` = bit 8, `%M1.0` = bit 0, and
//! the TIA slice `.%X0` = value LSB, exactly as the simulator sees them.
//!
//! All collections are `BTreeMap` / `BTreeSet` / sorted `Vec`s, so findings are
//! byte-identical across runs.

use crate::LintFinding;
use petgraph::unionfind::UnionFind;
use plc_ir::dialect::{DialectProfile, Endianness, IoSync};
use plc_ir::exec::{AccessSize, Area, ExecIR, ExecOp, ExecPou, MemoryArena, PhysAddr};
use plc_ir::{ident, FbdNodeKind, FuelBudget, PlcError, PouId, SemIR, SemPou, Severity};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// One physical bit: area, absolute byte offset, bit inside the byte (0 = LSB).
pub(crate) type Bit = (Area, u32, u8);

/// A resolved absolute access, optionally narrowed by a TIA slice `.%X<n>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PhysAccess {
    pub(crate) addr: PhysAddr,
    pub(crate) slice: Option<u8>,
}

impl PhysAccess {
    /// Canonical spelling such as `%MW0`, `%M1.0`, `%DB1.DBW2`, `%MW0.%X3`.
    pub(crate) fn canonical(&self) -> String {
        let a = &self.addr;
        let (prefix, bit_letter) = match a.area {
            Area::Input => ("%I".to_string(), ""),
            Area::Output => ("%Q".to_string(), ""),
            Area::Memory => ("%M".to_string(), ""),
            Area::DataBlock(n) => (format!("%DB{n}.DB"), "X"),
        };
        let body = match a.size {
            AccessSize::Bit => format!("{bit_letter}{}.{}", a.byte, a.bit),
            AccessSize::Byte => format!("B{}", a.byte),
            AccessSize::Word => format!("W{}", a.byte),
            AccessSize::DWord => format!("D{}", a.byte),
            AccessSize::LWord => format!("L{}", a.byte),
        };
        match self.slice {
            Some(s) => format!("{prefix}{body}.%X{s}"),
            None => format!("{prefix}{body}"),
        }
    }

    fn is_word_like(&self) -> bool {
        self.slice.is_none() && self.addr.size != AccessSize::Bit
    }
}

/// Operand resolved to a physical access (`tag` is the declared spelling when
/// the operand named a symbolic tag carrying an absolute address).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub(crate) access: PhysAccess,
    pub(crate) tag: Option<String>,
}

fn all_ones(size: AccessSize) -> u64 {
    match size {
        AccessSize::Bit => 1,
        AccessSize::Byte => 0xff,
        AccessSize::Word => 0xffff,
        AccessSize::DWord => 0xffff_ffff,
        AccessSize::LWord => u64::MAX,
    }
}

/// The access relocated to byte 0 of a scratch area (layout is translation invariant).
fn probe_of(acc: &PhysAccess) -> PhysAddr {
    PhysAddr {
        area: Area::Memory,
        size: acc.addr.size,
        byte: 0,
        bit: acc.addr.bit,
    }
}

/// Bits set in the scratch arena, as `(byte offset, bit)`.
fn set_bits(arena: &MemoryArena, width: usize) -> Result<Vec<(u32, u8)>, PlcError> {
    let mut out = Vec::new();
    for i in 0..width {
        let byte = u32::try_from(i).map_err(|_| PlcError::invalid_args("access too wide"))?;
        let v = arena.read(&PhysAddr {
            area: Area::Memory,
            size: AccessSize::Byte,
            byte,
            bit: 0,
        })?;
        for b in 0..8u8 {
            if (v >> b) & 1 == 1 {
                out.push((byte, b));
            }
        }
    }
    Ok(out)
}

fn relocate(acc: &PhysAccess, rel: &[(u32, u8)]) -> Result<Vec<Bit>, PlcError> {
    rel.iter()
        .map(|(off, b)| {
            acc.addr
                .byte
                .checked_add(*off)
                .map(|byte| (acc.addr.area, byte, *b))
                .ok_or_else(|| PlcError::invalid_args("address offset overflow"))
        })
        .collect()
}

/// Physical bits touched by `acc` under `dialect`, in ascending order.
pub(crate) fn footprint(dialect: DialectProfile, acc: &PhysAccess) -> Result<Vec<Bit>, PlcError> {
    let probe = probe_of(acc);
    let width = acc.addr.size.bytes();
    let mut arena = MemoryArena::new(dialect, width);
    match acc.slice {
        Some(bit) => arena.write_slice(&probe, bit, true)?,
        None => arena.write(&probe, all_ones(acc.addr.size))?,
    }
    let mut bits = relocate(acc, &set_bits(&arena, width)?)?;
    bits.sort();
    Ok(bits)
}

/// Physical bit -> value bit index (0 = LSB) of a word-like access (`%MB` / `%MW` / `%MD` / `%ML`).
pub(crate) fn value_bits(
    dialect: DialectProfile,
    acc: &PhysAccess,
) -> Result<BTreeMap<Bit, u8>, PlcError> {
    let mut out = BTreeMap::new();
    if !acc.is_word_like() {
        return Ok(out);
    }
    let probe = probe_of(acc);
    let width = acc.addr.size.bytes();
    let total = u8::try_from(width * 8).map_err(|_| PlcError::invalid_args("access too wide"))?;
    for k in 0..total {
        let mut arena = MemoryArena::new(dialect, width);
        arena.write_slice(&probe, k, true)?;
        for bit in relocate(acc, &set_bits(&arena, width)?)? {
            out.insert(bit, k);
        }
    }
    Ok(out)
}

/// Split a trailing TIA slice `.%X<n>` off `operand`.
/// `Some((base, None))` without slice, `None` for an unsupported slice form.
fn split_slice(operand: &str) -> Option<(&str, Option<u8>)> {
    let upper = operand.to_ascii_uppercase();
    let Some(pos) = upper.rfind(".%") else {
        return Some((operand, None));
    };
    let digits = upper.get(pos + 2..)?.strip_prefix('X')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let bit = digits.parse::<u8>().ok()?;
    Some((operand.get(..pos)?, Some(bit)))
}

fn is_plain_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `ExecPou::addressed` / `unmapped_addresses` key of a declared tag (locals shadow globals).
fn tag_key(sem: &SemIR, pou: &SemPou, name: &str) -> Option<(String, String)> {
    if let Some(t) = pou.local(name, sem.dialect()) {
        return Some((
            format!("{}.{}", pou.id().as_str(), t.key.as_str()),
            t.name.clone(),
        ));
    }
    sem.global(name)
        .map(|t| (t.key.as_str().to_string(), t.name.clone()))
}

/// Resolve an operand (`%MW0`, `Flag`, `Word.%X3`, `%MW0.%X0`) to a physical access.
/// Symbolic tags without an absolute address, member accesses (`T1.Q`) and
/// malformed addresses resolve to `None` (they have no physical footprint).
pub(crate) fn resolve(
    sem: &SemIR,
    pou: &SemPou,
    exec: &ExecPou,
    operand: &str,
) -> Option<Resolved> {
    let (base, slice) = split_slice(operand.trim())?;
    let base = base.trim();
    let (addr, tag) = if base.starts_with('%') {
        (PhysAddr::parse(base).ok()?, None)
    } else {
        if !is_plain_ident(base) {
            return None;
        }
        let (key, name) = tag_key(sem, pou, base)?;
        (*exec.addressed.get(&key)?, Some(name))
    };
    if slice.is_some() && addr.size == AccessSize::Bit {
        return None;
    }
    Some(Resolved {
        access: PhysAccess { addr, slice },
        tag,
    })
}

fn is_module_input(s: &str) -> bool {
    let u = s.trim().to_ascii_uppercase();
    u.contains(":I.") || u.ends_with(":I")
}

/// Rockwell module input tag (`Local:1:I.Data.0`), written directly or through an
/// alias tag whose (unmapped) address is one; returns the folded module path.
fn logix_module_input(sem: &SemIR, pou: &SemPou, exec: &ExecPou, operand: &str) -> Option<String> {
    let t = operand.trim();
    if is_module_input(t) {
        return Some(ident::fold(t));
    }
    if !is_plain_ident(t) {
        return None;
    }
    let (key, _) = tag_key(sem, pou, t)?;
    exec.unmapped_addresses
        .get(&key)
        .filter(|a| is_module_input(a))
        .map(|a| ident::fold(a))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Read,
    Write,
}

#[derive(Debug, Clone)]
struct Site<'a> {
    pou: &'a SemPou,
    exec: &'a ExecPou,
    block: &'a str,
    operand: &'a str,
    dir: Dir,
}

impl Site<'_> {
    fn place(&self) -> String {
        format!("{}/{}", self.pou.name(), self.block)
    }
}

/// POUs in scan order: programs as `ExecIR::scan_order`, then the rest by id.
fn ordered_pous<'a>(sem: &'a SemIR, exec: &'a ExecIR) -> Vec<(&'a Arc<SemPou>, &'a ExecPou)> {
    let mut seen: BTreeSet<&PouId> = BTreeSet::new();
    let mut out = Vec::new();
    let ids = exec.scan_order.iter().chain(exec.pous.keys());
    for id in ids {
        if !seen.insert(id) {
            continue;
        }
        if let (Some(s), Some(e)) = (sem.pou_by_id(id), exec.pous.get(id)) {
            out.push((s, e.as_ref()));
        }
    }
    out
}

/// Every operand access of the lowered op stream, in scan order.
fn sites<'a>(
    sem: &'a SemIR,
    exec: &'a ExecIR,
    budget: &mut FuelBudget,
) -> Result<Vec<Site<'a>>, PlcError> {
    let mut out = Vec::new();
    for (pou, ep) in ordered_pous(sem, exec) {
        for block in &ep.blocks {
            for op in &block.ops {
                budget.consume(1, "plc-lint physical access scan")?;
                let mut push = |operand: &'a str, dir: Dir| {
                    out.push(Site {
                        pou: pou.as_ref(),
                        exec: ep,
                        block: block.label.as_str(),
                        operand,
                        dir,
                    })
                };
                match op {
                    ExecOp::Contact { operand, .. } => push(operand, Dir::Read),
                    ExecOp::Coil { operand, .. } => push(operand, Dir::Write),
                    ExecOp::Call {
                        inputs, outputs, ..
                    } => {
                        for p in inputs {
                            push(&p.operand, Dir::Read);
                        }
                        for p in outputs {
                            push(&p.operand, Dir::Write);
                        }
                    }
                    ExecOp::FbdNode { kind, label, .. } => match kind {
                        FbdNodeKind::VariableRead => push(label, Dir::Read),
                        FbdNodeKind::VariableWrite => push(label, Dir::Write),
                        FbdNodeKind::Block | FbdNodeKind::Constant => {}
                    },
                    ExecOp::PowerOn
                    | ExecOp::BranchOpen
                    | ExecOp::BranchNext
                    | ExecOp::BranchClose
                    | ExecOp::SfcStep { .. }
                    | ExecOp::SfcTransition { .. }
                    | ExecOp::Opaque { .. } => {}
                }
            }
        }
    }
    Ok(out)
}

fn area_prefix(area: Area) -> String {
    match area {
        Area::Input => "%I".into(),
        Area::Output => "%Q".into(),
        Area::Memory => "%M".into(),
        Area::DataBlock(n) => format!("%DB{n}.DB"),
    }
}

/// Render shared bits compactly: whole bytes as `%MB0`, single bits as `%M1.0`.
fn render_bits(bits: &[Bit]) -> String {
    let mut by_byte: BTreeMap<(Area, u32), BTreeSet<u8>> = BTreeMap::new();
    for (area, byte, bit) in bits {
        by_byte.entry((*area, *byte)).or_default().insert(*bit);
    }
    let mut parts = Vec::new();
    for ((area, byte), set) in &by_byte {
        let prefix = area_prefix(*area);
        let bit_letter = if matches!(area, Area::DataBlock(_)) {
            "X"
        } else {
            ""
        };
        if set.len() == 8 {
            parts.push(format!("{prefix}B{byte}"));
        } else {
            parts.extend(
                set.iter()
                    .map(|b| format!("{prefix}{bit_letter}{byte}.{b}")),
            );
        }
    }
    const MAX: usize = 8;
    if parts.len() > MAX {
        let more = parts.len() - MAX;
        parts.truncate(MAX);
        parts.push(format!("... (+{more})"));
    }
    parts.join(", ")
}

/// `bit 8` / `bits 8-15` / `bits 0, 8-9`.
fn render_indexes(idx: &BTreeSet<u8>) -> String {
    let v: Vec<u8> = idx.iter().copied().collect();
    let mut runs: Vec<String> = Vec::new();
    let mut i = 0;
    while i < v.len() {
        let mut j = i;
        while j + 1 < v.len() && v[j + 1] == v[j].saturating_add(1) {
            j += 1;
        }
        runs.push(if i == j {
            v[i].to_string()
        } else {
            format!("{}-{}", v[i], v[j])
        });
        i = j + 1;
    }
    let plural = v.len() > 1;
    format!("bit{} {}", if plural { "s" } else { "" }, runs.join(", "))
}

fn order_name(e: Endianness) -> &'static str {
    match e {
        Endianness::Big => "big-endian",
        Endianness::Little => "little-endian",
    }
}

#[derive(Debug, Clone)]
struct Writer {
    label: String,
    canonical: String,
    access: PhysAccess,
    bits: Vec<Bit>,
    pou: String,
    place: String,
}

/// Explain how two overlapping accesses alias, in the wider access's value bits.
pub(crate) fn describe_overlap(
    dialect: DialectProfile,
    a: (&PhysAccess, &[Bit]),
    b: (&PhysAccess, &[Bit]),
) -> String {
    let set_a: BTreeSet<&Bit> = a.1.iter().collect();
    let shared: Vec<Bit> = b.1.iter().filter(|x| set_a.contains(x)).copied().collect();
    let (wide, narrow) = if b.1.len() > a.1.len() {
        (b, a)
    } else {
        (a, b)
    };
    let (w, n) = (wide.0.canonical(), narrow.0.canonical());
    let indexes: BTreeSet<u8> = value_bits(dialect, wide.0)
        .map(|m| shared.iter().filter_map(|x| m.get(x).copied()).collect())
        .unwrap_or_default();
    if indexes.is_empty() || w == n {
        format!("`{n}` and `{w}` alias {}", render_bits(&shared))
    } else {
        format!(
            "`{n}` is {} of `{w}` ({}; {} word byte order)",
            render_indexes(&indexes),
            render_bits(&shared),
            order_name(dialect.meta().word_byte_order)
        )
    }
}

/// `PLC020`: two different write targets whose physical footprints overlap
/// (e.g. S7 `%MW0` and `%M0.0` / `%MB1`, or a TIA slice `Word.%X0` and `%M1.0`).
pub(crate) fn check_overlapping_writes(
    sem: &SemIR,
    exec: &ExecIR,
    budget: &mut FuelBudget,
    findings: &mut Vec<LintFinding>,
) -> Result<(), PlcError> {
    let dialect = sem.dialect();
    let mut writers: BTreeMap<(String, String), Writer> = BTreeMap::new();
    for site in sites(sem, exec, budget)? {
        if site.dir != Dir::Write {
            continue;
        }
        let Some(r) = resolve(sem, site.pou, site.exec, site.operand) else {
            continue;
        };
        let canonical = r.access.canonical();
        let id = (
            canonical.clone(),
            r.tag.as_deref().map(ident::fold).unwrap_or_default(),
        );
        if writers.contains_key(&id) {
            // Re-writing the very same target is PLC001's concern, not aliasing.
            continue;
        }
        let Ok(bits) = footprint(dialect, &r.access) else {
            continue;
        };
        budget.consume(
            u64::try_from(bits.len()).unwrap_or(u64::MAX).max(1),
            "plc-lint footprint",
        )?;
        writers.insert(
            id,
            Writer {
                label: site.operand.trim().to_string(),
                canonical,
                access: r.access,
                bits,
                pou: site.pou.name().to_string(),
                place: site.place(),
            },
        );
    }
    let list: Vec<&Writer> = writers.values().collect();
    let mut by_bit: BTreeMap<Bit, Vec<usize>> = BTreeMap::new();
    for (i, w) in list.iter().enumerate() {
        for bit in &w.bits {
            by_bit.entry(*bit).or_default().push(i);
        }
    }
    let mut pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    for ids in by_bit.values() {
        for (k, a) in ids.iter().enumerate() {
            for b in &ids[k + 1..] {
                budget.consume(1, "plc-lint overlap pair")?;
                pairs.insert((*a, *b));
            }
        }
    }
    for (a, b) in pairs {
        let (Some(wa), Some(wb)) = (list.get(a), list.get(b)) else {
            continue;
        };
        let how = describe_overlap(dialect, (&wa.access, &wa.bits), (&wb.access, &wb.bits));
        findings.push(LintFinding {
            rule: "PLC020".into(),
            severity: Severity::Warning,
            pou: wa.pou.clone(),
            location: format!("{}:{}<>{}", wa.pou, wa.label, wb.label),
            message: format!(
                "Overlapping physical writes under {}: `{}` ({}, {}) and `{}` ({}, {}) write the same memory: {how}; the later write in the scan silently clobbers the other",
                dialect.as_str(),
                wa.label,
                wa.canonical,
                wa.place,
                wb.label,
                wb.canonical,
                wb.place
            ),
        });
    }
    Ok(())
}

/// `PLC021` (`RockwellLogix`, asynchronous mid-scan I/O): the same physical input
/// read at more than one site in one scan without an input buffer.
pub(crate) fn check_async_input_rereads(
    sem: &SemIR,
    exec: &ExecIR,
    budget: &mut FuelBudget,
    findings: &mut Vec<LintFinding>,
) -> Result<(), PlcError> {
    let dialect = sem.dialect();
    if dialect.meta().io_sync != IoSync::AsyncMidScan {
        return Ok(());
    }
    // (site, physical label) per input read; grouped by shared bits / module path.
    let mut reads: Vec<(Site<'_>, String)> = Vec::new();
    let mut groups_bit: BTreeMap<Bit, usize> = BTreeMap::new();
    let mut groups_mod: BTreeMap<String, usize> = BTreeMap::new();
    let mut links: Vec<(usize, usize)> = Vec::new();
    for site in sites(sem, exec, budget)? {
        if site.dir != Dir::Read {
            continue;
        }
        let idx = reads.len();
        if let Some(r) = resolve(sem, site.pou, site.exec, site.operand) {
            if r.access.addr.area != Area::Input {
                continue;
            }
            let Ok(bits) = footprint(dialect, &r.access) else {
                continue;
            };
            budget.consume(
                u64::try_from(bits.len()).unwrap_or(u64::MAX).max(1),
                "plc-lint footprint",
            )?;
            for bit in bits {
                match groups_bit.get(&bit) {
                    Some(first) => links.push((*first, idx)),
                    None => {
                        groups_bit.insert(bit, idx);
                    }
                }
            }
            reads.push((site, r.access.canonical()));
        } else if let Some(module) = logix_module_input(sem, site.pou, site.exec, site.operand) {
            match groups_mod.get(&module) {
                Some(first) => links.push((*first, idx)),
                None => {
                    groups_mod.insert(module.clone(), idx);
                }
            }
            reads.push((site, module));
        }
    }
    let mut uf: UnionFind<usize> = UnionFind::new(reads.len());
    for (a, b) in links {
        budget.consume(1, "plc-lint input alias")?;
        uf.union(a, b);
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..reads.len() {
        groups.entry(uf.find(i)).or_default().push(i);
    }
    let mut ordered: Vec<Vec<usize>> = groups.into_values().filter(|g| g.len() > 1).collect();
    ordered.sort();
    for group in ordered {
        let Some((first, phys)) = group.first().and_then(|i| reads.get(*i)) else {
            continue;
        };
        let places: Vec<String> = group
            .iter()
            .filter_map(|i| reads.get(*i))
            .map(|(s, _)| format!("{} `{}`", s.place(), s.operand.trim()))
            .collect();
        findings.push(LintFinding {
            rule: "PLC021".into(),
            severity: Severity::Warning,
            pou: first.pou.name().to_string(),
            location: format!("{}:{}", first.pou.name(), first.operand.trim()),
            message: format!(
                "Physical input `{phys}` is read {} times in one scan ({}); {} refreshes I/O asynchronously mid-scan, so the reads may disagree within one cycle: buffer it once per scan (CPS/COP into an internal tag) and read the buffer",
                group.len(),
                places.join(", "),
                dialect.as_str()
            ),
        });
    }
    Ok(())
}

/// Modelled SMT signals that alias overlapping physical bits (deterministic pairs).
pub(crate) fn aliasing_pairs(
    sem: &SemIR,
    pou: &SemPou,
    exec: &ExecPou,
    operands: &[String],
    budget: &mut FuelBudget,
) -> Result<Vec<String>, PlcError> {
    let dialect = sem.dialect();
    let mut resolved: Vec<(&String, PhysAccess, Vec<Bit>)> = Vec::new();
    for op in operands {
        budget.consume(1, "smt alias scan")?;
        if let Some(r) = resolve(sem, pou, exec, op) {
            if let Ok(bits) = footprint(dialect, &r.access) {
                resolved.push((op, r.access, bits));
            }
        }
    }
    let mut out = Vec::new();
    for (i, (na, aa, ba)) in resolved.iter().enumerate() {
        let set: BTreeSet<&Bit> = ba.iter().collect();
        for (nb, ab, bb) in &resolved[i + 1..] {
            budget.consume(1, "smt alias pair")?;
            if bb.iter().any(|x| set.contains(x)) {
                out.push(format!(
                    "'{na}' ({}) and '{nb}' ({}) alias physical memory ({}); modelled as independent Bools",
                    aa.canonical(),
                    ab.canonical(),
                    describe_overlap(dialect, (aa, ba), (ab, bb))
                ));
            }
        }
    }
    Ok(out)
}
