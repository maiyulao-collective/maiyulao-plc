//! `decompile()`: frozen `SemIR` → replayable `plc_stdlib.js` builder code
//! (`docs/ARCHITECTURE_SPEC_V1.md` §5.5, D3, L5 gate).
//!
//! Contract:
//! * `code` only calls the public `plc.*` builder surface declared in
//!   `plc_compiler.d.ts`. Replaying it through `plc_eval` and freezing the
//!   rebuilt project yields the **same** `SemIR::semantic_fingerprint()` —
//!   dead rungs, duplicate coils, redundant branches, dangling FBD pins,
//!   LD node ids, rung numbers, FB instances, initial values, addresses,
//!   retain flags, data types and the dialect are emitted verbatim.
//! * Everything the fingerprint ignores is *not* promised: tag comments,
//!   raw vendor text, `SourceSpan`s, POU revisions, the lossy ledger, the
//!   source format and `UnknownAttrBag` contents never reach `SemIR`, so
//!   they are listed in `loss_report.not_preserved` instead of being faked.
//! * A construct the builder surface cannot reproduce exactly (e.g. a name
//!   with surrounding whitespace, which every builder trims) is never
//!   silently "fixed": it is reported as an `UNSUPPORTED_CONSTRUCT` entry in
//!   `loss_report.unsupported` and `loss_report.fingerprint_exact` turns
//!   `false` (or the call fails with `UNSUPPORTED_CONSTRUCT` under
//!   [`DecompileOpts::strict`]).
//!
//! Output order is deterministic: data types and POUs in declaration order,
//! tags and locals in folded-name (`BTreeMap`) order. No unordered maps.

use plc_ir::sem::MarkKind;
use plc_ir::{
    ident, CoilKind, ContactKind, DialectProfile, FuelBudget, LdNode, PinBinding, PlcError,
    PlcErrorCode, PouBody, PouKind, PouLanguage, SemIR, SemPou, SemTag, SourceFormat, VarScope,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Version of the [`DecompileOutput`] snapshot format.
pub const DECOMPILE_SNAPSHOT_VERSION: &str = "maiyulao-plc/decompile/v1";

/// IEC function blocks whose LD instances `pou.rung(...)` auto-declares
/// (must mirror the host's list).
pub(crate) const STANDARD_FBS: &[&str] = &[
    "TON", "TOF", "TP", "CTU", "CTD", "RS", "SR", "R_TRIG", "F_TRIG",
];

/// `plc.fb.*` builders: (block name, builder, input pins, output pins),
/// mirroring `FB_PINS` in `plc_stdlib.js`.
const FB_BUILDERS: &[(&str, &str, &[&str], &[&str])] = &[
    ("TON", "ton", &["IN", "PT"], &["Q", "ET"]),
    ("TOF", "tof", &["IN", "PT"], &["Q", "ET"]),
    ("TP", "tp", &["IN", "PT"], &["Q", "ET"]),
    ("CTU", "ctu", &["CU", "R", "PV"], &["Q", "CV"]),
    ("CTD", "ctd", &["CD", "LD", "PV"], &["Q", "CV"]),
    ("RS", "rs", &["S", "R1"], &["Q1"]),
    ("SR", "sr", &["S1", "R"], &["Q1"]),
];

/// What `decompile()` never carries over, because `SemIR` (and therefore
/// the semantic fingerprint) does not hold it.
const NOT_PRESERVED: &[&str] = &[
    "byte-level / layout-level source text, indentation and vendor graphic coordinates",
    "tag and data-type-field comments on globals and locals (SemTag keeps no comment)",
    "raw vendor rung text (Rung.raw_text) and SourceSpan locations",
    "UnknownAttrBag vendor extensions (bypassed in L0, never frozen into SemIR)",
    "POU revisions, the LossyLedger and the original source_format",
];

/// Options of [`decompile`] (`p.decompile(opts)` / CLI `decompile` / MCP `plc_decompile`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecompileOpts {
    /// Carry rung comments into `rungWith({comment})` (comments are not part
    /// of the fingerprint; default `true`).
    #[serde(alias = "emitComments")]
    pub emit_comments: bool,
    /// Fail with `UNSUPPORTED_CONSTRUCT` instead of reporting it in `loss_report`.
    pub strict: bool,
}

impl Default for DecompileOpts {
    fn default() -> Self {
        Self {
            emit_comments: true,
            strict: false,
        }
    }
}

/// Source facts of the decompiled snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompileMeta {
    pub project: String,
    pub source_format: SourceFormat,
    /// Hex `SemIR::semantic_fingerprint()` the replayed `code` must reproduce.
    pub semantic_fingerprint: String,
    pub snapshot_id: String,
    pub pou_count: usize,
    pub global_tag_count: usize,
    pub data_type_count: usize,
    pub code_bytes: usize,
    /// How to replay `code`.
    pub replay: String,
}

/// One standard or user FB instance declared in a POU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FbInstance {
    pub name: String,
    pub fb_type: String,
}

/// Per-POU summary of what `code` rebuilds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompiledPou {
    pub name: String,
    pub kind: PouKind,
    pub language: PouLanguage,
    /// `ladder`, `fbd`, `sfc`, `structured_text`, `instruction_list` or `empty`.
    pub body: String,
    /// `rung`, `fbd`, `sfc`, `st`, `il`, `none` or `body` (verbatim body for a
    /// language / body pair no typed builder produces).
    pub builder: String,
    pub locals: usize,
    pub rungs: usize,
    /// Rung numbers marked `DeadRung` (kept verbatim).
    pub dead_rungs: Vec<usize>,
    /// Number of `DanglingPin` marks (kept verbatim).
    pub dangling_pins: usize,
    pub fb_instances: Vec<FbInstance>,
}

/// One global tag as rebuilt by `p.globalTag(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompiledTag {
    pub name: String,
    pub data_type: String,
    pub scope: VarScope,
    pub address: Option<String>,
    pub initial_value: Option<String>,
    pub retain: bool,
}

/// One construct that could not be lowered faithfully.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UnsupportedEntry {
    pub code: PlcErrorCode,
    pub path: String,
    pub reason: String,
}

/// Honest account of what the replay reproduces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LossReport {
    /// `true` when replaying `code` reproduces the semantic fingerprint exactly.
    pub fingerprint_exact: bool,
    pub unsupported: Vec<UnsupportedEntry>,
    pub not_preserved: Vec<String>,
}

/// Result of [`decompile`] (`{ snapshot_version, dialect, meta, pous, tags, code, loss_report }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompileOutput {
    pub snapshot_version: String,
    pub dialect: DialectProfile,
    pub meta: DecompileMeta,
    pub pous: Vec<DecompiledPou>,
    pub tags: Vec<DecompiledTag>,
    pub code: String,
    pub loss_report: LossReport,
}

/// Lowercase hex of a digest.
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn js_json<T: Serialize>(value: &T) -> Result<String, PlcError> {
    let text = serde_json::to_string(value)
        .map_err(|e| PlcError::invalid_args(format!("cannot encode decompiled literal: {e}")))?;
    // JSON is a JS expression except for raw U+2028/U+2029 on old engines.
    Ok(text
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029"))
}

fn js_str(s: &str) -> Result<String, PlcError> {
    js_json(&s)
}

fn snake<T: Serialize>(value: &T) -> Result<String, PlcError> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => Ok(s),
        Ok(other) => Err(PlcError::invalid_args(format!(
            "expected an enum name, got {other}"
        ))),
        Err(e) => Err(PlcError::invalid_args(e.to_string())),
    }
}

struct Ctx<'a> {
    opts: &'a DecompileOpts,
    unsupported: BTreeSet<UnsupportedEntry>,
}

impl Ctx<'_> {
    fn unsupported(&mut self, path: impl Into<String>, reason: impl Into<String>) {
        self.unsupported.insert(UnsupportedEntry {
            code: PlcErrorCode::UnsupportedConstruct,
            path: path.into(),
            reason: reason.into(),
        });
    }

    /// Builders trim names and refuse empty ones; anything else replays exactly.
    fn name_ok(&mut self, name: &str, path: &str, what: &str) -> bool {
        if name.trim().is_empty() {
            self.unsupported(
                path,
                format!("{what} has an empty name, which the builder surface refuses; skipped"),
            );
            false
        } else if name.trim() != name {
            self.unsupported(
                path,
                format!(
                    "{what} `{name}` has surrounding whitespace; the builders trim it, so the replay spells it `{}`",
                    name.trim()
                ),
            );
            true
        } else {
            true
        }
    }
}

/// `TagSpec` object literal of one tag (scope always explicit).
fn tag_spec(tag: &SemTag) -> Result<String, PlcError> {
    let mut s = format!(
        "{{ name: {}, type: {}, scope: {}",
        js_str(tag.name.trim())?,
        js_str(&tag.data_type)?,
        js_str(&snake(&tag.scope)?)?
    );
    if let Some(a) = &tag.address {
        let _ = write!(s, ", address: {}", js_str(a)?);
    }
    if let Some(v) = &tag.initial_value {
        let _ = write!(s, ", init: {}", js_str(v)?);
    }
    if tag.retain {
        s.push_str(", retain: true");
    }
    s.push_str(" }");
    Ok(s)
}

fn pins_literal(pins: &[&PinBinding]) -> Result<String, PlcError> {
    let mut parts = Vec::with_capacity(pins.len());
    for p in pins {
        parts.push(format!("{}: {}", js_str(&p.pin)?, js_str(&p.operand)?));
    }
    Ok(format!("{{ {} }}", parts.join(", ")))
}

fn pins_array(pins: &[PinBinding]) -> Result<String, PlcError> {
    let mut parts = Vec::with_capacity(pins.len());
    for p in pins {
        parts.push(format!(
            "{{ pin: {}, operand: {} }}",
            js_str(&p.pin)?,
            js_str(&p.operand)?
        ));
    }
    Ok(format!("[{}]", parts.join(", ")))
}

/// `plc.fb.<x>(instance, pins, id)` when that builder reproduces the block
/// exactly (same name spelling, instance present, every pin known on the
/// right side, no duplicates); otherwise `None` (a verbatim node literal).
fn fb_call(
    id: &str,
    name: &str,
    instance: Option<&String>,
    inputs: &[PinBinding],
    outputs: &[PinBinding],
) -> Result<Option<String>, PlcError> {
    let Some(instance) = instance else {
        return Ok(None);
    };
    let Some((_, builder, ins, outs)) = FB_BUILDERS.iter().find(|(n, ..)| *n == name) else {
        return Ok(None);
    };
    let mut seen = BTreeSet::new();
    for p in inputs {
        if !ins.contains(&p.pin.as_str()) || !seen.insert(p.pin.as_str()) {
            return Ok(None);
        }
    }
    for p in outputs {
        if !outs.contains(&p.pin.as_str()) || !seen.insert(p.pin.as_str()) {
            return Ok(None);
        }
    }
    let pins: Vec<&PinBinding> = inputs.iter().chain(outputs).collect();
    Ok(Some(format!(
        "plc.fb.{builder}({}, {}, {})",
        js_str(instance)?,
        pins_literal(&pins)?,
        js_str(id)?
    )))
}

fn ld_expr(node: &LdNode, depth: usize, budget: &mut FuelBudget) -> Result<String, PlcError> {
    budget.check_depth(depth, "decompile ladder nesting")?;
    budget.consume(1, "decompile ladder node")?;
    let list = |items: &[LdNode], budget: &mut FuelBudget| -> Result<Vec<String>, PlcError> {
        items
            .iter()
            .map(|n| ld_expr(n, depth + 1, budget))
            .collect()
    };
    Ok(match node {
        // `plc.ld.series` collapses a single item, so short series stay literal.
        LdNode::Series { items } if items.len() >= 2 => {
            format!("plc.ld.series({})", list(items, budget)?.join(", "))
        }
        LdNode::Series { items } => {
            format!(
                "{{ kind: \"series\", items: [{}] }}",
                list(items, budget)?.join(", ")
            )
        }
        LdNode::Parallel { branches } => {
            format!("plc.ld.parallel({})", list(branches, budget)?.join(", "))
        }
        LdNode::Contact {
            id,
            operand,
            contact_kind,
        } => {
            let f = match contact_kind {
                ContactKind::Normal => "xic",
                ContactKind::Negated => "xio",
                ContactKind::RisingEdge => "xicp",
                ContactKind::FallingEdge => "xicn",
            };
            format!("plc.ld.{f}({}, {})", js_str(operand)?, js_str(id)?)
        }
        LdNode::Coil {
            id,
            operand,
            coil_kind,
        } => {
            let f = match coil_kind {
                CoilKind::Normal => "ote",
                CoilKind::Negated => "otn",
                CoilKind::Set => "otl",
                CoilKind::Reset => "otu",
            };
            format!("plc.ld.{f}({}, {})", js_str(operand)?, js_str(id)?)
        }
        LdNode::Block {
            id,
            name,
            instance,
            inputs,
            outputs,
        } => match fb_call(id, name, instance.as_ref(), inputs, outputs)? {
            Some(call) => call,
            None => {
                let mut s = format!(
                    "{{ kind: \"block\", id: {}, name: {}",
                    js_str(id)?,
                    js_str(name)?
                );
                if let Some(inst) = instance {
                    let _ = write!(s, ", instance: {}", js_str(inst)?);
                }
                let _ = write!(
                    s,
                    ", inputs: {}, outputs: {} }}",
                    pins_array(inputs)?,
                    pins_array(outputs)?
                );
                s
            }
        },
        LdNode::Empty => "plc.ld.empty()".to_string(),
    })
}

fn collect_std_instances(node: &LdNode, out: &mut Vec<String>) {
    match node {
        LdNode::Series { items } => items.iter().for_each(|n| collect_std_instances(n, out)),
        LdNode::Parallel { branches } => {
            branches.iter().for_each(|n| collect_std_instances(n, out))
        }
        LdNode::Block {
            name,
            instance: Some(inst),
            ..
        } if STANDARD_FBS.iter().any(|f| f.eq_ignore_ascii_case(name)) => out.push(inst.clone()),
        _ => {}
    }
}

fn body_name(body: &PouBody) -> &'static str {
    match body {
        PouBody::Ladder(_) => "ladder",
        PouBody::Fbd(_) => "fbd",
        PouBody::Sfc(_) => "sfc",
        PouBody::StructuredText(_) => "structured_text",
        PouBody::InstructionList(_) => "instruction_list",
        PouBody::Empty => "empty",
    }
}

fn mark_rung(path: &str) -> Option<usize> {
    path.rsplit_once("/rungs/")
        .and_then(|(_, n)| n.parse::<usize>().ok())
}

fn emit_pou(
    sem: &SemIR,
    pou: &SemPou,
    var: &str,
    ctx: &mut Ctx<'_>,
    code: &mut String,
    budget: &mut FuelBudget,
) -> Result<Option<DecompiledPou>, PlcError> {
    let path = format!("pous/{}", pou.name());
    if !ctx.name_ok(pou.name(), &path, "POU") {
        return Ok(None);
    }
    let mut vars = Vec::new();
    for tag in pou.locals() {
        budget.consume(1, "decompile local")?;
        if ctx.name_ok(&tag.name, &format!("{path}/vars/{}", tag.name), "variable") {
            vars.push(tag_spec(tag)?);
        }
    }
    let mut spec = format!(
        "{{ name: {}, kind: {}, lang: {}",
        js_str(pou.name().trim())?,
        js_str(&snake(&pou.kind())?)?,
        js_str(&snake(&pou.language())?)?
    );
    if let Some(rt) = pou.return_type() {
        let _ = write!(spec, ", returnType: {}", js_str(rt)?);
    }
    if !vars.is_empty() {
        let _ = write!(spec, ", vars: [\n  {}\n]", vars.join(",\n  "));
    }
    spec.push_str(" }");
    let _ = writeln!(code, "const {var} = p.pou({spec});");

    let canonical = matches!(
        (pou.language(), pou.body()),
        (PouLanguage::Ld, PouBody::Ladder(_))
            | (PouLanguage::Fbd, PouBody::Fbd(_))
            | (PouLanguage::Sfc, PouBody::Sfc(_))
            | (PouLanguage::St, PouBody::StructuredText(_))
            | (PouLanguage::Il, PouBody::InstructionList(_))
            | (PouLanguage::Unknown, PouBody::Empty)
    );
    let builder = if !canonical {
        // No typed builder yields this language/body pair: keep both verbatim.
        budget.consume(1, "decompile verbatim body")?;
        let _ = writeln!(code, "{var}.body({});", js_json(pou.body())?);
        "body"
    } else {
        match pou.body() {
            PouBody::Ladder(rungs) => {
                let declared = |name: &str| {
                    pou.locals().any(|t| ident::eq_ignore_case(&t.name, name))
                        || sem.globals().any(|t| ident::eq_ignore_case(&t.name, name))
                };
                for (index, rung) in rungs.iter().enumerate() {
                    let root = ld_expr(&rung.root, 0, budget)?;
                    let mut instances = Vec::new();
                    collect_std_instances(&rung.root, &mut instances);
                    let no_auto = instances.iter().any(|i| !declared(i));
                    let comment = rung.comment.as_ref().filter(|_| ctx.opts.emit_comments);
                    if rung.number == index && comment.is_none() && !no_auto {
                        let _ = writeln!(code, "{var}.rung({root});");
                    } else {
                        let mut o = format!("number: {}", rung.number);
                        if let Some(c) = comment {
                            let _ = write!(o, ", comment: {}", js_str(c)?);
                        }
                        if no_auto {
                            o.push_str(", autoDeclare: false");
                        }
                        let _ = writeln!(code, "{var}.rungWith({{ {o} }}, {root});");
                    }
                }
                "rung"
            }
            PouBody::Fbd(graph) => {
                budget.consume(
                    u64::try_from(graph.nodes.len() + graph.edges.len())
                        .unwrap_or(u64::MAX)
                        .max(1),
                    "decompile fbd",
                )?;
                if graph.nodes.is_empty() && graph.edges.is_empty() {
                    "none"
                } else {
                    let _ = writeln!(code, "{var}.fbd({});", js_json(graph)?);
                    "fbd"
                }
            }
            PouBody::Sfc(chart) => {
                budget.consume(
                    u64::try_from(chart.steps.len() + chart.transitions.len())
                        .unwrap_or(u64::MAX)
                        .max(1),
                    "decompile sfc",
                )?;
                if chart.steps.is_empty() && chart.transitions.is_empty() {
                    "none"
                } else {
                    let _ = writeln!(code, "{var}.sfc({});", js_json(chart)?);
                    "sfc"
                }
            }
            PouBody::StructuredText(src) if src.is_empty() => "none",
            PouBody::StructuredText(src) => {
                let _ = writeln!(code, "{var}.st({});", js_str(src)?);
                "st"
            }
            PouBody::InstructionList(src) if src.is_empty() => "none",
            PouBody::InstructionList(src) => {
                let _ = writeln!(code, "{var}.il({});", js_str(src)?);
                "il"
            }
            PouBody::Empty => "none",
        }
    };

    let fb_pous: BTreeSet<String> = sem
        .pous()
        .filter(|p| p.kind() == PouKind::FunctionBlock)
        .map(|p| ident::fold(p.name()))
        .collect();
    let fb_instances = pou
        .locals()
        .filter(|t| {
            let ty = ident::fold(&t.data_type);
            STANDARD_FBS.contains(&ty.as_str()) || fb_pous.contains(&ty)
        })
        .map(|t| FbInstance {
            name: t.name.clone(),
            fb_type: t.data_type.clone(),
        })
        .collect();
    let mut dead_rungs: Vec<usize> = pou
        .marks()
        .iter()
        .filter(|m| m.kind == MarkKind::DeadRung)
        .filter_map(|m| mark_rung(&m.path))
        .collect();
    dead_rungs.sort_unstable();
    dead_rungs.dedup();
    Ok(Some(DecompiledPou {
        name: pou.name().to_string(),
        kind: pou.kind(),
        language: pou.language(),
        body: body_name(pou.body()).to_string(),
        builder: builder.to_string(),
        locals: pou.locals().count(),
        rungs: match pou.body() {
            PouBody::Ladder(r) => r.len(),
            _ => 0,
        },
        dead_rungs,
        dangling_pins: pou
            .marks()
            .iter()
            .filter(|m| m.kind == MarkKind::DanglingPin)
            .count(),
        fb_instances,
    }))
}

/// Decompile a frozen snapshot into replayable `plc_stdlib.js` builder code.
///
/// Every emitted node, tag and POU charges `budget`; the code size charges
/// its byte quota. See the module docs for the exact fidelity contract.
pub fn decompile(
    sem: &SemIR,
    opts: &DecompileOpts,
    budget: &mut FuelBudget,
) -> Result<DecompileOutput, PlcError> {
    budget.consume(1, "decompile")?;
    let mut ctx = Ctx {
        opts,
        unsupported: BTreeSet::new(),
    };
    let fingerprint = hex(&sem.semantic_fingerprint());
    let mut code = String::new();
    let _ = writeln!(
        code,
        "// {DECOMPILE_SNAPSHOT_VERSION}: replay with plc_eval; rebuilds semantic fingerprint {fingerprint}"
    );
    let project_name = if ctx.name_ok(sem.name(), "project", "project") {
        sem.name().trim().to_string()
    } else {
        "decompiled".to_string()
    };
    let _ = writeln!(
        code,
        "const p = new plc.Project({{ name: {}, dialect: {} }});",
        js_str(&project_name)?,
        js_str(sem.dialect().as_str())?
    );
    for dt in sem.data_types() {
        budget.consume(1, "decompile data type")?;
        let _ = writeln!(code, "p.dataType({});", js_json(dt)?);
    }
    let mut tags = Vec::new();
    for tag in sem.globals() {
        budget.consume(1, "decompile global")?;
        if !ctx.name_ok(&tag.name, &format!("globals/{}", tag.name), "global tag") {
            continue;
        }
        let _ = writeln!(code, "p.globalTag({});", tag_spec(tag)?);
        tags.push(DecompiledTag {
            name: tag.name.clone(),
            data_type: tag.data_type.clone(),
            scope: tag.scope,
            address: tag.address.clone(),
            initial_value: tag.initial_value.clone(),
            retain: tag.retain,
        });
    }
    let mut pous = Vec::new();
    for (i, id) in sem.declaration_order().iter().enumerate() {
        let Some(pou) = sem.pou_by_id(id) else {
            ctx.unsupported(
                format!("pous/{id}"),
                "declared POU missing from the snapshot",
            );
            continue;
        };
        if let Some(summary) = emit_pou(sem, pou, &format!("u{i}"), &mut ctx, &mut code, budget)? {
            pous.push(summary);
        }
    }
    code.push_str("return { id: p.id, name: p.name, dialect: p.dialect };\n");
    budget.consume_bytes(code.len(), "decompiled code")?;

    let unsupported: Vec<UnsupportedEntry> = ctx.unsupported.into_iter().collect();
    if opts.strict {
        if let Some(first) = unsupported.first() {
            return Err(PlcError::unsupported(format!(
                "{} construct(s) cannot be replayed exactly; first: {}",
                unsupported.len(),
                first.reason
            ))
            .with_path(first.path.clone()));
        }
    }
    Ok(DecompileOutput {
        snapshot_version: DECOMPILE_SNAPSHOT_VERSION.to_string(),
        dialect: sem.dialect(),
        meta: DecompileMeta {
            project: sem.name().to_string(),
            source_format: sem.source_format(),
            semantic_fingerprint: fingerprint,
            snapshot_id: sem.snapshot_id().to_hex(),
            pou_count: sem.declaration_order().len(),
            global_tag_count: sem.globals().count(),
            data_type_count: sem.data_types().len(),
            code_bytes: code.len(),
            replay: "plc_eval(code) rebuilds the project and returns {id, name, dialect}; freeze it and compare semantic_fingerprint".to_string(),
        },
        pous,
        tags,
        loss_report: LossReport {
            fingerprint_exact: unsupported.is_empty(),
            unsupported,
            not_preserved: NOT_PRESERVED.iter().map(|s| (*s).to_string()).collect(),
        },
        code,
    })
}
