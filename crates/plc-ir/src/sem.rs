//! `L1 SemIR`: privately constructed, per-POU sharded, read-only snapshot (§3.2).
//!
//! The only constructor is [`freeze`] (plus its incremental twin
//! [`freeze_incremental`]), which runs exactly two passes:
//!
//! 1. `NormalizePass`: identifier folding / charset check via [`crate::ident`],
//!    symbol-table binding under the explicit [`DialectProfile`];
//! 2. `VerifyPass`: ledger conservation / strict policy, type presence, cross
//!    references and structural marks.
//!
//! Dead rungs, dangling FBD pins, duplicate output coils and redundant parallel
//! branches are **kept verbatim** and only tagged with a [`StructuralMark`];
//! dead-edge elimination belongs to the diff comparator or an `ExecIR` view.

use crate::dialect::DialectProfile;
use crate::errors::PlcError;
use crate::exec::{ExecIR, ExecPou};
use crate::ident::{self, IdentKey};
use crate::ledger::{FuelBudget, LedgerMode, LossyLedger, SnapshotId};
use crate::proj::{ProjIR, ProjTag};
use crate::sha256;
use crate::{
    DataTypeDef, FbdGraph, LdNode, PouBody, PouKind, PouLanguage, SourceFormat, SourceSpan,
    VarScope,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, OnceLock};

/// Case-folded POU identity.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct PouId(IdentKey);

impl PouId {
    pub fn new(name: &str, dialect: DialectProfile) -> Self {
        Self(IdentKey::new(name, dialect))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for PouId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Options for [`freeze`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FreezeOpts {
    /// `Strict` refuses lossy ledgers (`LOSSY_REFUSED`) and turns every
    /// identifier / type problem into `VERIFY_FAILED`.
    #[serde(default)]
    pub ledger_mode: LedgerMode,
}

/// Structural finding kept on the snapshot (never "fixed" by deleting code).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MarkKind {
    DeadRung,
    DanglingPin,
    DuplicateOutputCoil,
    RedundantParallelBranch,
    UnresolvedReference,
    InvalidIdentifier,
    MissingType,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct StructuralMark {
    pub kind: MarkKind,
    pub path: String,
    pub detail: String,
}

/// Normalized, bound tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SemTag {
    /// Original spelling (kept for output).
    pub name: String,
    pub key: IdentKey,
    pub data_type: String,
    pub scope: VarScope,
    pub address: Option<String>,
    pub initial_value: Option<String>,
    /// Resolved retain flag (`Inherit` resolves to the non-retentive default).
    pub retain: bool,
}

/// One frozen POU shard with its own success-only `ExecPou` cache.
#[derive(Debug, Clone)]
pub struct SemPou {
    id: PouId,
    name: String,
    kind: PouKind,
    language: PouLanguage,
    revision: u64,
    return_type: Option<String>,
    locals: BTreeMap<IdentKey, SemTag>,
    body: PouBody,
    span: Option<SourceSpan>,
    marks: Vec<StructuralMark>,
    pub(crate) exec_cache: OnceLock<(Arc<ExecPou>, u64)>,
}

impl SemPou {
    pub fn id(&self) -> &PouId {
        &self.id
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn kind(&self) -> PouKind {
        self.kind
    }
    pub fn language(&self) -> PouLanguage {
        self.language
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn return_type(&self) -> Option<&str> {
        self.return_type.as_deref()
    }
    pub fn locals(&self) -> impl Iterator<Item = &SemTag> {
        self.locals.values()
    }
    pub fn local(&self, name: &str, dialect: DialectProfile) -> Option<&SemTag> {
        self.locals.get(&IdentKey::new(name, dialect))
    }
    pub fn body(&self) -> &PouBody {
        &self.body
    }
    pub fn span(&self) -> Option<&SourceSpan> {
        self.span.as_ref()
    }
    pub fn marks(&self) -> &[StructuralMark] {
        &self.marks
    }
    /// Whether a successful `ExecPou` lowering is cached on this shard.
    pub fn is_exec_cached(&self) -> bool {
        self.exec_cache.get().is_some()
    }
}

#[derive(Debug, Clone)]
struct SemInner {
    name: String,
    source_format: SourceFormat,
    dialect: DialectProfile,
    data_types: Vec<DataTypeDef>,
    globals: BTreeMap<IdentKey, SemTag>,
    globals_fp: [u8; 32],
    pous: BTreeMap<PouId, Arc<SemPou>>,
    declaration_order: Vec<PouId>,
    ledger: LossyLedger,
    marks: Vec<StructuralMark>,
    fingerprint: [u8; 32],
    exec_cache: OnceLock<(Arc<ExecIR>, u64)>,
}

/// Frozen, read-only semantic snapshot. Only [`freeze`] can construct it.
#[derive(Debug, Clone)]
pub struct SemIR(SemInner);

impl SemIR {
    pub fn name(&self) -> &str {
        &self.0.name
    }
    pub fn source_format(&self) -> SourceFormat {
        self.0.source_format
    }
    pub fn dialect(&self) -> DialectProfile {
        self.0.dialect
    }
    pub fn data_types(&self) -> &[DataTypeDef] {
        &self.0.data_types
    }
    pub fn globals(&self) -> impl Iterator<Item = &SemTag> {
        self.0.globals.values()
    }
    pub fn global(&self, name: &str) -> Option<&SemTag> {
        self.0.globals.get(&IdentKey::new(name, self.0.dialect))
    }
    /// POU shards in deterministic (folded-name) order.
    pub fn pous(&self) -> impl Iterator<Item = &Arc<SemPou>> {
        self.0.pous.values()
    }
    /// POU ids in source declaration order (scan order input).
    pub fn declaration_order(&self) -> &[PouId] {
        &self.0.declaration_order
    }
    pub fn pou(&self, name: &str) -> Option<&Arc<SemPou>> {
        self.0.pous.get(&PouId::new(name, self.0.dialect))
    }
    pub fn pou_by_id(&self, id: &PouId) -> Option<&Arc<SemPou>> {
        self.0.pous.get(id)
    }
    pub fn ledger(&self) -> &LossyLedger {
        &self.0.ledger
    }
    /// Project-level structural marks (identifier / type findings on globals).
    pub fn marks(&self) -> &[StructuralMark] {
        &self.0.marks
    }
    /// Every mark of the project and its POUs, deterministic order.
    pub fn all_marks(&self) -> Vec<&StructuralMark> {
        let mut v: Vec<&StructuralMark> = self.0.marks.iter().collect();
        v.extend(self.0.pous.values().flat_map(|p| p.marks.iter()));
        v.sort();
        v
    }
    /// Deterministic SHA-256 over the semantic content; ignores `SourceSpan`,
    /// comments, raw vendor text, POU revisions and the ledger.
    pub fn semantic_fingerprint(&self) -> [u8; 32] {
        self.0.fingerprint
    }
    pub fn snapshot_id(&self) -> SnapshotId {
        SnapshotId::from_normalized_content(&self.0.fingerprint, self.0.dialect)
    }
    pub(crate) fn exec_cache(&self) -> &OnceLock<(Arc<ExecIR>, u64)> {
        &self.0.exec_cache
    }
}

/// The single `ProjIR -> SemIR` constructor.
pub fn freeze(
    proj: &ProjIR,
    opts: &FreezeOpts,
    budget: &mut FuelBudget,
) -> Result<SemIR, PlcError> {
    freeze_impl(proj, None, opts, budget)
}

/// Incremental freeze: POU shards whose `revision`, name and kind are unchanged
/// — with identical dialect, globals and data types — reuse the previous
/// `Arc<SemPou>` (and therefore its cached `ExecPou`) in O(1).
///
/// Contract: every edit of a `ProjPou` bumps its `revision` (see `ProjIR::edit_pou`).
pub fn freeze_incremental(
    proj: &ProjIR,
    previous: &SemIR,
    opts: &FreezeOpts,
    budget: &mut FuelBudget,
) -> Result<SemIR, PlcError> {
    freeze_impl(proj, Some(previous), opts, budget)
}

fn strict(opts: &FreezeOpts) -> bool {
    opts.ledger_mode == LedgerMode::Strict
}

fn freeze_impl(
    proj: &ProjIR,
    previous: Option<&SemIR>,
    opts: &FreezeOpts,
    budget: &mut FuelBudget,
) -> Result<SemIR, PlcError> {
    let dialect = proj.dialect;
    budget.consume(1, "freeze")?;

    // VerifyPass (ledger part) first: a non-conserved ledger is never frozen.
    proj.ledger.enforce(opts.ledger_mode)?;

    // NormalizePass: globals.
    let mut marks = Vec::new();
    let globals = normalize_tags(
        &proj.global_tags,
        "globals",
        dialect,
        opts,
        budget,
        &mut marks,
    )?;
    let globals_fp = hash_json(&(&globals, &proj.data_types), "globals")?;

    let reuse = previous.filter(|p| p.0.dialect == dialect && p.0.globals_fp == globals_fp);
    let mut pous: BTreeMap<PouId, Arc<SemPou>> = BTreeMap::new();
    let mut declaration_order = Vec::with_capacity(proj.pous.len());
    let pou_names: BTreeSet<IdentKey> = proj
        .pous
        .iter()
        .map(|p| IdentKey::new(&p.name, dialect))
        .collect();

    for pou in &proj.pous {
        budget.consume(1, "freeze pou")?;
        let id = PouId::new(&pou.name, dialect);
        if pous.contains_key(&id) {
            return Err(PlcError::verify_failed(format!(
                "duplicate POU `{}` (case-insensitive collision)",
                pou.name
            ))
            .with_path(format!("pous/{}", pou.name)));
        }
        let reused = reuse.and_then(|prev| prev.0.pous.get(&id)).filter(|old| {
            old.revision == pou.revision && old.name == pou.name && old.kind == pou.kind
        });
        let shard = match reused {
            Some(old) => Arc::clone(old),
            None => Arc::new(build_pou(pou, &globals, &pou_names, dialect, opts, budget)?),
        };
        declaration_order.push(id.clone());
        pous.insert(id, shard);
    }
    marks.sort();

    let fingerprint = fingerprint(
        &proj.name,
        dialect,
        &proj.data_types,
        &globals,
        &declaration_order,
        &pous,
    )?;
    Ok(SemIR(SemInner {
        name: proj.name.clone(),
        source_format: proj.source_format,
        dialect,
        data_types: proj.data_types.clone(),
        globals,
        globals_fp,
        pous,
        declaration_order,
        ledger: proj.ledger.clone(),
        marks,
        fingerprint,
        exec_cache: OnceLock::new(),
    }))
}

fn normalize_tags(
    tags: &[ProjTag],
    scope_path: &str,
    dialect: DialectProfile,
    opts: &FreezeOpts,
    budget: &mut FuelBudget,
    marks: &mut Vec<StructuralMark>,
) -> Result<BTreeMap<IdentKey, SemTag>, PlcError> {
    let mut out = BTreeMap::new();
    for tag in tags {
        budget.consume(1, "normalize tag")?;
        let path = format!("{scope_path}/{}", tag.name);
        if let Err(e) = ident::validate(&tag.name, dialect) {
            if strict(opts) {
                return Err(PlcError::verify_failed(e.message).with_path(path));
            }
            marks.push(mark(MarkKind::InvalidIdentifier, &path, e.message));
        }
        if tag.data_type.trim().is_empty() {
            if strict(opts) {
                return Err(PlcError::verify_failed("missing data type").with_path(path));
            }
            marks.push(mark(
                MarkKind::MissingType,
                &path,
                "missing data type".into(),
            ));
        }
        let key = IdentKey::new(&tag.name, dialect);
        if out.contains_key(&key) {
            return Err(PlcError::verify_failed(format!(
                "duplicate identifier `{}` (case-insensitive collision)",
                tag.name
            ))
            .with_path(path));
        }
        let sem = SemTag {
            name: tag.name.clone(),
            key: key.clone(),
            data_type: tag.data_type.trim().to_string(),
            scope: tag.scope,
            address: tag.address.as_explicit().cloned(),
            initial_value: tag.initial_value.as_explicit().cloned(),
            retain: *tag.retain.resolve(&false),
        };
        out.insert(key, sem);
    }
    Ok(out)
}

fn mark(kind: MarkKind, path: &str, detail: String) -> StructuralMark {
    StructuralMark {
        kind,
        path: path.to_string(),
        detail,
    }
}

fn build_pou(
    pou: &crate::proj::ProjPou,
    globals: &BTreeMap<IdentKey, SemTag>,
    pou_names: &BTreeSet<IdentKey>,
    dialect: DialectProfile,
    opts: &FreezeOpts,
    budget: &mut FuelBudget,
) -> Result<SemPou, PlcError> {
    let base = format!("pous/{}", pou.name);
    let mut marks = Vec::new();
    if let Err(e) = ident::validate(&pou.name, dialect) {
        if strict(opts) {
            return Err(PlcError::verify_failed(e.message).with_path(base));
        }
        marks.push(mark(MarkKind::InvalidIdentifier, &base, e.message));
    }
    let locals = normalize_tags(
        &pou.variables,
        &format!("{base}/vars"),
        dialect,
        opts,
        budget,
        &mut marks,
    )?;
    let known = |name: &str| {
        let k = IdentKey::new(name, dialect);
        locals.contains_key(&k) || globals.contains_key(&k) || pou_names.contains(&k)
    };
    match &pou.body {
        PouBody::Ladder(rungs) => verify_ladder(rungs, &base, &known, budget, &mut marks)?,
        PouBody::Fbd(graph) => verify_fbd(graph, &base, &known, budget, &mut marks)?,
        PouBody::Sfc(_)
        | PouBody::StructuredText(_)
        | PouBody::InstructionList(_)
        | PouBody::Empty => {}
    }
    marks.sort();
    Ok(SemPou {
        id: PouId::new(&pou.name, dialect),
        name: pou.name.clone(),
        kind: pou.kind,
        language: pou.language,
        revision: pou.revision,
        return_type: pou.return_type.as_explicit().cloned(),
        locals,
        body: pou.body.clone(),
        span: pou.span.clone(),
        marks,
        exec_cache: OnceLock::new(),
    })
}

#[derive(Default)]
struct RungScan {
    outputs: usize,
    operands: Vec<String>,
}

fn scan_ld(
    node: &LdNode,
    depth: usize,
    path: &str,
    budget: &mut FuelBudget,
    scan: &mut RungScan,
    marks: &mut Vec<StructuralMark>,
) -> Result<(), PlcError> {
    budget.check_depth(depth, "verify ladder")?;
    budget.consume(1, "verify ladder node")?;
    match node {
        LdNode::Series { items } => {
            for item in items {
                scan_ld(item, depth + 1, path, budget, scan, marks)?;
            }
        }
        LdNode::Parallel { branches } => {
            let mut seen = BTreeSet::new();
            for b in branches {
                let text = b.to_canonical_text();
                if !text.is_empty() && !seen.insert(text.clone()) {
                    marks.push(mark(
                        MarkKind::RedundantParallelBranch,
                        path,
                        format!("duplicate parallel branch `{text}`"),
                    ));
                }
                scan_ld(b, depth + 1, path, budget, scan, marks)?;
            }
        }
        LdNode::Contact { operand, .. } => scan.operands.push(operand.clone()),
        LdNode::Coil { operand, .. } => {
            scan.outputs += 1;
            scan.operands.push(operand.clone());
        }
        LdNode::Block {
            instance,
            inputs,
            outputs,
            ..
        } => {
            scan.outputs += 1;
            scan.operands.extend(instance.iter().cloned());
            scan.operands
                .extend(inputs.iter().chain(outputs).map(|p| p.operand.clone()));
        }
        LdNode::Empty => {}
    }
    Ok(())
}

fn verify_ladder(
    rungs: &[crate::Rung],
    base: &str,
    known: &dyn Fn(&str) -> bool,
    budget: &mut FuelBudget,
    marks: &mut Vec<StructuralMark>,
) -> Result<(), PlcError> {
    let mut coil_owner: BTreeMap<String, usize> = BTreeMap::new();
    for rung in rungs {
        let path = format!("{base}/rungs/{}", rung.number);
        let mut scan = RungScan::default();
        scan_ld(&rung.root, 0, &path, budget, &mut scan, marks)?;
        if rung.root.is_empty() || scan.outputs == 0 {
            marks.push(mark(
                MarkKind::DeadRung,
                &path,
                "rung drives no coil or block (kept verbatim)".into(),
            ));
        }
        let mut unresolved = BTreeSet::new();
        for op in &scan.operands {
            if let Some(b) = crate::base_tag_name(op) {
                if !known(&b) {
                    unresolved.insert(b);
                }
            }
        }
        for name in unresolved {
            marks.push(mark(
                MarkKind::UnresolvedReference,
                &path,
                format!("`{name}` is not declared"),
            ));
        }
        let mut coils = Vec::new();
        rung.root.collect_normal_coils(&mut coils);
        for (id, operand) in coils {
            let key = ident::fold(&operand);
            match coil_owner.get(&key) {
                Some(first) => marks.push(mark(
                    MarkKind::DuplicateOutputCoil,
                    &path,
                    format!("coil `{id}` re-drives `{operand}` (first driven in rung {first})"),
                )),
                None => {
                    coil_owner.insert(key, rung.number);
                }
            }
        }
    }
    Ok(())
}

fn verify_fbd(
    graph: &FbdGraph,
    base: &str,
    known: &dyn Fn(&str) -> bool,
    budget: &mut FuelBudget,
    marks: &mut Vec<StructuralMark>,
) -> Result<(), PlcError> {
    let ids: BTreeSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
    let mut incoming: BTreeMap<&str, usize> = BTreeMap::new();
    let mut outgoing: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, e) in graph.edges.iter().enumerate() {
        budget.consume(1, "verify fbd edge")?;
        for end in [e.from_node.as_str(), e.to_node.as_str()] {
            if !ids.contains(end) {
                marks.push(mark(
                    MarkKind::DanglingPin,
                    &format!("{base}/edges/{i}"),
                    format!("edge endpoint `{end}` does not exist"),
                ));
            }
        }
        *outgoing.entry(e.from_node.as_str()).or_insert(0) += 1;
        *incoming.entry(e.to_node.as_str()).or_insert(0) += 1;
    }
    for node in &graph.nodes {
        budget.consume(1, "verify fbd node")?;
        let path = format!("{base}/nodes/{}", node.id);
        let ins = incoming.get(node.id.as_str()).copied().unwrap_or(0);
        let outs = outgoing.get(node.id.as_str()).copied().unwrap_or(0);
        use crate::FbdNodeKind as K;
        let dangling = match node.kind {
            K::Block => ins == 0 || outs == 0,
            K::VariableRead | K::Constant => outs == 0,
            K::VariableWrite => ins == 0,
        };
        if dangling {
            marks.push(mark(
                MarkKind::DanglingPin,
                &path,
                format!("{:?} `{}` has unconnected pins", node.kind, node.label),
            ));
        }
        if matches!(node.kind, K::VariableRead | K::VariableWrite) {
            if let Some(b) = crate::base_tag_name(&node.label) {
                if !known(&b) {
                    marks.push(mark(
                        MarkKind::UnresolvedReference,
                        &path,
                        format!("`{b}` is not declared"),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn hash_json<T: Serialize>(value: &T, what: &str) -> Result<[u8; 32], PlcError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| PlcError::verify_failed(format!("{what}: canonical encoding failed: {e}")))?;
    Ok(sha256::digest(&bytes))
}

#[derive(Serialize)]
struct FpRung<'a> {
    number: usize,
    root: &'a LdNode,
}

#[derive(Serialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
enum FpBody<'a> {
    Ladder(Vec<FpRung<'a>>),
    Other(&'a PouBody),
}

#[derive(Serialize)]
struct FpPou<'a> {
    id: &'a PouId,
    name: &'a str,
    kind: PouKind,
    language: PouLanguage,
    return_type: &'a Option<String>,
    locals: &'a BTreeMap<IdentKey, SemTag>,
    body: FpBody<'a>,
}

#[derive(Serialize)]
struct FpProject<'a> {
    version: &'static str,
    name: &'a str,
    dialect: DialectProfile,
    data_types: &'a [DataTypeDef],
    globals: &'a BTreeMap<IdentKey, SemTag>,
    order: &'a [PouId],
    pous: Vec<FpPou<'a>>,
}

fn fingerprint(
    name: &str,
    dialect: DialectProfile,
    data_types: &[DataTypeDef],
    globals: &BTreeMap<IdentKey, SemTag>,
    order: &[PouId],
    pous: &BTreeMap<PouId, Arc<SemPou>>,
) -> Result<[u8; 32], PlcError> {
    let view = FpProject {
        version: "maiyulao-plc/semantic-fingerprint/v1",
        name,
        dialect,
        data_types,
        globals,
        order,
        pous: pous
            .values()
            .map(|p| FpPou {
                id: &p.id,
                name: &p.name,
                kind: p.kind,
                language: p.language,
                return_type: &p.return_type,
                locals: &p.locals,
                body: match &p.body {
                    PouBody::Ladder(rungs) => FpBody::Ladder(
                        rungs
                            .iter()
                            .map(|r| FpRung {
                                number: r.number,
                                root: &r.root,
                            })
                            .collect(),
                    ),
                    other => FpBody::Other(other),
                },
            })
            .collect(),
    };
    hash_json(&view, "semantic_fingerprint")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::PlcErrorCode;
    use crate::proj::tests::sample_project;
    use crate::{CoilKind, ContactKind, FbdEdge, FbdNode, FbdNodeKind, Rung};

    fn ir() -> ProjIR {
        ProjIR::from_project(&sample_project(), DialectProfile::SiemensS7)
    }

    fn frozen(p: &ProjIR) -> SemIR {
        match freeze(p, &FreezeOpts::default(), &mut FuelBudget::default()) {
            Ok(s) => s,
            Err(e) => panic!("freeze failed: {e}"),
        }
    }

    fn coil(id: &str, op: &str) -> LdNode {
        LdNode::Coil {
            id: id.into(),
            operand: op.into(),
            coil_kind: CoilKind::Normal,
        }
    }

    fn contact(id: &str, op: &str) -> LdNode {
        LdNode::Contact {
            id: id.into(),
            operand: op.into(),
            contact_kind: ContactKind::Normal,
        }
    }

    #[test]
    fn freeze_keeps_dead_rungs_duplicate_coils_and_redundant_branches() {
        let mut p = ir();
        assert!(p.edit_pou("Main", |pou| {
            if let PouBody::Ladder(rungs) = &mut pou.body {
                rungs.push(Rung {
                    number: 1,
                    comment: None,
                    raw_text: None,
                    root: LdNode::Series {
                        items: vec![contact("c9", "Start")],
                    },
                });
                rungs.push(Rung {
                    number: 2,
                    comment: None,
                    raw_text: None,
                    root: LdNode::Series {
                        items: vec![
                            LdNode::Parallel {
                                branches: vec![contact("a", "Start"), contact("b", "Start")],
                            },
                            coil("q2", "Motor"),
                        ],
                    },
                });
                rungs.push(Rung {
                    number: 3,
                    comment: None,
                    raw_text: None,
                    root: LdNode::Empty,
                });
            }
        }));
        let sem = frozen(&p);
        let main = match sem.pou("MAIN") {
            Some(m) => m,
            None => panic!("Main missing"),
        };
        let PouBody::Ladder(rungs) = main.body() else {
            panic!("ladder expected");
        };
        assert_eq!(rungs.len(), 4, "SemIR must never delete rungs");
        let kinds: Vec<(MarkKind, &str)> = main
            .marks()
            .iter()
            .map(|m| (m.kind, m.path.as_str()))
            .collect();
        assert!(kinds.contains(&(MarkKind::DeadRung, "pous/Main/rungs/1")));
        assert!(kinds.contains(&(MarkKind::DeadRung, "pous/Main/rungs/3")));
        assert!(kinds.contains(&(MarkKind::DuplicateOutputCoil, "pous/Main/rungs/2")));
        assert!(kinds.contains(&(MarkKind::RedundantParallelBranch, "pous/Main/rungs/2")));
    }

    #[test]
    fn fbd_dangling_pins_are_marked_not_removed() {
        let mut p = ir();
        p.pous[0].language = PouLanguage::Fbd;
        p.pous[0].body = PouBody::Fbd(FbdGraph {
            nodes: vec![
                FbdNode {
                    id: "n1".into(),
                    kind: FbdNodeKind::VariableRead,
                    label: "Start".into(),
                    type_name: None,
                },
                FbdNode {
                    id: "n2".into(),
                    kind: FbdNodeKind::Block,
                    label: "AND1".into(),
                    type_name: Some("AND".into()),
                },
            ],
            edges: vec![FbdEdge {
                from_node: "n1".into(),
                from_pin: None,
                to_node: "ghost".into(),
                to_pin: None,
            }],
        });
        let sem = frozen(&p);
        let main = sem.pou("main");
        let Some(main) = main else { panic!("missing") };
        let PouBody::Fbd(g) = main.body() else {
            panic!("fbd expected")
        };
        assert_eq!(g.nodes.len(), 2);
        assert_eq!(g.edges.len(), 1);
        let dangling = main
            .marks()
            .iter()
            .filter(|m| m.kind == MarkKind::DanglingPin)
            .count();
        assert_eq!(dangling, 2, "{:?}", main.marks());
    }

    #[test]
    fn fingerprint_ignores_spans_comments_and_revisions_but_not_semantics() {
        let a = ir();
        let mut b = a.clone();
        b.pous[0].span = Some(SourceSpan {
            file: "x.xml".into(),
            line: 42,
            column: 7,
        });
        b.pous[0].revision = 9;
        b.global_tags[0].comment = crate::proj::FieldValue::Explicit("other".into());
        if let PouBody::Ladder(r) = &mut b.pous[0].body {
            r[0].comment = Some("note".into());
        }
        let (fa, fb) = (
            frozen(&a).semantic_fingerprint(),
            frozen(&b).semantic_fingerprint(),
        );
        assert_eq!(fa, fb);
        assert_eq!(frozen(&a).snapshot_id(), frozen(&b).snapshot_id());
        let mut c = a.clone();
        c.global_tags[1].initial_value = crate::proj::FieldValue::Explicit("TRUE".into());
        assert_ne!(fa, frozen(&c).semantic_fingerprint());
        let mut d = a.clone();
        d.dialect = DialectProfile::TwinCat3;
        assert_ne!(fa, frozen(&d).semantic_fingerprint());
    }

    #[test]
    fn case_collisions_and_strict_mode_fail_verification() {
        let mut p = ir();
        let mut dup = p.global_tags[0].clone();
        dup.name = "START".into();
        p.global_tags.push(dup);
        let e = freeze(&p, &FreezeOpts::default(), &mut FuelBudget::default()).err();
        assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::VerifyFailed));

        let mut q = ir();
        q.global_tags[0].name = "bad name".into();
        let sem = frozen(&q);
        assert!(sem
            .marks()
            .iter()
            .any(|m| m.kind == MarkKind::InvalidIdentifier));
        let strict = FreezeOpts {
            ledger_mode: LedgerMode::Strict,
        };
        let e = freeze(&q, &strict, &mut FuelBudget::default()).err();
        assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::VerifyFailed));

        let mut r = ir();
        r.ledger.source_items_total = 1;
        let e = freeze(&r, &FreezeOpts::default(), &mut FuelBudget::default()).err();
        assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::VerifyFailed));
    }

    #[test]
    fn freeze_honours_budget_and_incremental_reuse() {
        let p = ir();
        let e = freeze(
            &p,
            &FreezeOpts::default(),
            &mut FuelBudget::new(2, 64, 1 << 20),
        )
        .err();
        assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
        let e = freeze(
            &p,
            &FreezeOpts::default(),
            &mut FuelBudget::new(1_000, 0, 1 << 20),
        )
        .err();
        assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));

        let first = frozen(&p);
        let mut budget = FuelBudget::default();
        let again = freeze_incremental(&p, &first, &FreezeOpts::default(), &mut budget);
        let Ok(again) = again else {
            panic!("incremental failed")
        };
        let (Some(a), Some(b)) = (first.pou("Main"), again.pou("Main")) else {
            panic!("missing")
        };
        assert!(Arc::ptr_eq(a, b));
        let mut edited = p.clone();
        assert!(edited.edit_pou("Main", |_| {}));
        let third = freeze_incremental(&edited, &first, &FreezeOpts::default(), &mut budget);
        let Ok(third) = third else {
            panic!("incremental failed")
        };
        let Some(c) = third.pou("Main") else {
            panic!("missing")
        };
        assert!(!Arc::ptr_eq(a, c));
        assert_eq!(c.revision(), 1);
    }
}
