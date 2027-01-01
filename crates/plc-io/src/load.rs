//! Unified `L0 ProjIR` loading entry (`docs/ARCHITECTURE_SPEC_V1.md` §3.1 / §4.1).
//!
//! [`load_project`] reuses the legacy format importers (PLCopen TC6, L5X,
//! TwinCAT, SimaticML, ST, IR JSON) and lifts their [`Project`] into a real
//! [`ProjIR`]:
//!
//! * absent source attributes stay [`FieldValue::Inherit`] (never invented defaults);
//! * vendor-private source nodes the importers do not lower are copied verbatim
//!   into [`UnknownAttrBag`] slots on the project, POUs and tags;
//! * every POU gets a content-derived `revision` (so `freeze_incremental` never
//!   reuses a stale shard after the source file changed);
//! * the project carries an explicit [`DialectProfile`] (passed in, or inferred
//!   from the source format) and cross-dialect overrides record one
//!   `DIALECT_SEMANTICS_DIVERGENCE` ledger entry per divergent dimension;
//! * a mutually exclusive three-bucket [`LossyLedger`] is built so that
//!   `exact_preserved + unknown_bagged + degraded_or_dropped.len() == source_items_total`
//!   holds by construction; `strict_lossy` refuses any `Warning` / `Error` entry
//!   with `LOSSY_REFUSED`.
//!
//! Ledger unit (documented contract): one item per `L0` declaration the load
//! produced (data type, global tag, POU, POU variable), one item per bagged
//! vendor node, one item per importer diagnostic that reports a degraded or
//! dropped construct, and one item per divergent dialect dimension.
//!
//! The legacy `plc_io::load_project(&Path) -> Result<Project, IoError>` keeps its
//! signature for backward compatibility; this entry is reachable as
//! `plc_io::load::load_project` and re-exported as `plc_io::load_project_ir`.

use crate::{detect_format, parse_project, simaticml, IoError};
use plc_ir::{
    ConversionWarning, DialectProfile, FieldValue, FuelBudget, LedgerMode, LossyKind, LossyLedger,
    PlcError, PlcErrorCode, ProjIR, ProjTag, RawNode, Severity, SnapshotId, SourceFormat,
    UnknownAttrBag,
};
use roxmltree::{Document, Node};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Options of [`load_project`]. Unknown fields are rejected (`INVALID_ARGS`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoadOpts {
    /// Explicit dialect. `None` infers it from the source format.
    #[serde(default)]
    pub dialect: Option<DialectProfile>,
    /// Refuse lossy imports (`LOSSY_REFUSED` on any `Warning` / `Error` ledger entry).
    #[serde(default)]
    pub strict_lossy: bool,
    /// Force a source format instead of content + extension detection.
    #[serde(default)]
    pub format: Option<SourceFormat>,
    /// Project name used when the source carries none (default: file stem or `project`).
    #[serde(default)]
    pub fallback_name: Option<String>,
}

impl LoadOpts {
    /// Parse options from JSON; unknown / misspelled fields yield `INVALID_ARGS`.
    pub fn from_json(json: &str) -> Result<Self, PlcError> {
        serde_json::from_str(json)
            .map_err(|e| PlcError::invalid_args(format!("invalid LoadOpts: {e}")))
    }

    /// Canonical (deterministic) encoding used inside [`SnapshotId`].
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, PlcError> {
        serde_json::to_vec(self)
            .map_err(|e| PlcError::invalid_args(format!("cannot encode LoadOpts: {e}")))
    }

    /// Ledger mode implied by `strict_lossy`.
    pub fn ledger_mode(&self) -> LedgerMode {
        if self.strict_lossy {
            LedgerMode::Strict
        } else {
            LedgerMode::Permissive
        }
    }

    /// Content-addressed identity of `raw_bytes` loaded with these options.
    pub fn snapshot_id(&self, raw_bytes: &[u8]) -> Result<SnapshotId, PlcError> {
        Ok(SnapshotId::compute(
            raw_bytes,
            self.dialect.unwrap_or_default(),
            &self.canonical_bytes()?,
        ))
    }
}

/// What to load: a file on disk or in-memory bytes (with an optional name hint
/// whose extension participates in format detection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadSource<'a> {
    Path(&'a Path),
    Bytes {
        bytes: &'a [u8],
        name_hint: Option<&'a str>,
    },
}

impl<'a> LoadSource<'a> {
    /// In-memory bytes without a name hint.
    pub fn bytes(bytes: &'a [u8]) -> Self {
        Self::Bytes {
            bytes,
            name_hint: None,
        }
    }

    /// In-memory bytes with a file-name hint (e.g. `motor.L5X`).
    pub fn named(bytes: &'a [u8], name_hint: &'a str) -> Self {
        Self::Bytes {
            bytes,
            name_hint: Some(name_hint),
        }
    }
}

impl<'a> From<&'a Path> for LoadSource<'a> {
    fn from(p: &'a Path) -> Self {
        Self::Path(p)
    }
}

impl<'a> From<&'a PathBuf> for LoadSource<'a> {
    fn from(p: &'a PathBuf) -> Self {
        Self::Path(p.as_path())
    }
}

impl<'a> From<&'a [u8]> for LoadSource<'a> {
    fn from(b: &'a [u8]) -> Self {
        Self::bytes(b)
    }
}

impl<'a> From<&'a Vec<u8>> for LoadSource<'a> {
    fn from(b: &'a Vec<u8>) -> Self {
        Self::bytes(b.as_slice())
    }
}

impl<'a, const N: usize> From<&'a [u8; N]> for LoadSource<'a> {
    fn from(b: &'a [u8; N]) -> Self {
        Self::bytes(b.as_slice())
    }
}

/// How the project dialect was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialectOrigin {
    /// Passed in through [`LoadOpts::dialect`].
    Explicit,
    /// Inferred from the source format / vendor header.
    Inferred,
}

/// Dialect the source itself implies, and whether the source is vendor-bound
/// (so that overriding it is a real cross-dialect re-interpretation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeDialect {
    pub dialect: DialectProfile,
    pub vendor_bound: bool,
}

/// `L0` loading entry with a default [`FuelBudget`].
pub fn load_project<'a>(
    source: impl Into<LoadSource<'a>>,
    opts: &LoadOpts,
) -> Result<ProjIR, PlcError> {
    let mut budget = FuelBudget::default();
    load_project_with_budget(source, opts, &mut budget)
}

/// `L0` loading entry metered by the caller's [`FuelBudget`] (input bytes are
/// charged to `max_bytes`, every ledger item / vendor node walk to `remaining_steps`,
/// vendor node nesting to `max_depth`).
pub fn load_project_with_budget<'a>(
    source: impl Into<LoadSource<'a>>,
    opts: &LoadOpts,
    budget: &mut FuelBudget,
) -> Result<ProjIR, PlcError> {
    let (raw, name_hint): (std::borrow::Cow<'_, [u8]>, Option<PathBuf>) = match source.into() {
        LoadSource::Path(p) => {
            let data = std::fs::read(p).map_err(|e| {
                PlcError::new(PlcErrorCode::IoError, e.to_string())
                    .with_path(p.display().to_string())
            })?;
            (std::borrow::Cow::Owned(data), Some(p.to_path_buf()))
        }
        LoadSource::Bytes { bytes, name_hint } => (
            std::borrow::Cow::Borrowed(bytes),
            name_hint.map(PathBuf::from),
        ),
    };
    load_bytes(&raw, name_hint.as_deref(), opts, budget)
}

fn load_bytes(
    raw: &[u8],
    name_hint: Option<&Path>,
    opts: &LoadOpts,
    budget: &mut FuelBudget,
) -> Result<ProjIR, PlcError> {
    budget.consume_bytes(raw.len(), "load_project input")?;
    budget.consume(1, "load_project")?;
    let text = std::str::from_utf8(raw)
        .map_err(|e| PlcError::new(PlcErrorCode::ParseError, format!("input is not UTF-8: {e}")))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim().is_empty() {
        return Err(PlcError::new(PlcErrorCode::ParseError, "input is empty"));
    }
    let fallback = opts
        .fallback_name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            name_hint
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "project".to_string());
    let format = opts
        .format
        .unwrap_or_else(|| detect_format(name_hint, text));
    let simatic = format == SourceFormat::Unknown && simaticml::looks_like_simaticml(text);

    // Canonical L0 JSON: identity load (every field, ledger and revision kept).
    if format == SourceFormat::IrJson {
        if let Some(ir) = try_proj_ir_json(text) {
            return finish_proj_ir_json(ir?, opts, budget);
        }
    }

    let project = parse_project(text, format, &fallback).map_err(io_to_plc)?;
    let native = native_dialect(format, simatic, text);
    let (dialect, origin) = match opts.dialect {
        Some(d) => (d, DialectOrigin::Explicit),
        None => (native.dialect, DialectOrigin::Inferred),
    };
    let mut ir = ProjIR::from_project(&project, dialect);

    let overlay = match (format, simatic) {
        (_, true) => simaticml_overlay(text, &ir, budget)?,
        (SourceFormat::PlcopenXml, _) => plcopen_overlay(text, &ir, budget)?,
        (SourceFormat::L5x, _) => l5x_overlay(text, &ir, budget)?,
        (SourceFormat::TwincatXml, _) => twincat_overlay(text, &ir, budget)?,
        _ => Overlay::default(),
    };
    overlay.apply(&mut ir);

    let mut ledger = build_ledger(&ir, budget)?;
    record_dialect(&mut ir, &mut ledger, native, dialect, origin, budget)?;
    ir.ledger = ledger;
    assign_revisions(&mut ir, budget)?;
    ir.ledger.enforce(opts.ledger_mode())?;
    Ok(ir)
}

fn io_to_plc(e: IoError) -> PlcError {
    let code = match &e {
        IoError::Io(_) => PlcErrorCode::IoError,
        IoError::Unsupported(_) => PlcErrorCode::UnsupportedConstruct,
        IoError::Json(_) | IoError::Xml(_) | IoError::Parse(_) => PlcErrorCode::ParseError,
    };
    PlcError::new(code, e.to_string())
}

/// `Some` when the JSON document is a serialized `ProjIR` (it has a `dialect` key).
fn try_proj_ir_json(text: &str) -> Option<Result<ProjIR, PlcError>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    if !obj.contains_key("dialect") {
        return None;
    }
    Some(serde_json::from_value(value).map_err(|e| {
        PlcError::new(
            PlcErrorCode::ParseError,
            format!("invalid ProjIR JSON: {e}"),
        )
    }))
}

fn finish_proj_ir_json(
    mut ir: ProjIR,
    opts: &LoadOpts,
    budget: &mut FuelBudget,
) -> Result<ProjIR, PlcError> {
    budget.consume(1, "load ProjIR JSON")?;
    ir.ledger.check_conservation()?;
    let native = NativeDialect {
        dialect: ir.dialect,
        vendor_bound: true,
    };
    if let Some(d) = opts.dialect {
        if d != ir.dialect {
            let mut ledger = std::mem::take(&mut ir.ledger);
            record_dialect(
                &mut ir,
                &mut ledger,
                native,
                d,
                DialectOrigin::Explicit,
                budget,
            )?;
            ir.ledger = ledger;
            ir.dialect = d;
        }
    }
    ir.ledger.enforce(opts.ledger_mode())?;
    Ok(ir)
}

/// Dialect implied by a source format (vendor header hints for PLCopen TC6).
pub fn native_dialect(format: SourceFormat, simaticml: bool, text: &str) -> NativeDialect {
    let bound = |dialect| NativeDialect {
        dialect,
        vendor_bound: true,
    };
    if simaticml {
        return bound(DialectProfile::SiemensS7);
    }
    match format {
        SourceFormat::L5x => bound(DialectProfile::RockwellLogix),
        SourceFormat::TwincatXml => bound(DialectProfile::TwinCat3),
        SourceFormat::PlcopenXml => match plcopen_vendor_hint(text) {
            Some(d) => bound(d),
            None => NativeDialect {
                dialect: DialectProfile::IecStrict,
                vendor_bound: false,
            },
        },
        SourceFormat::IrJson | SourceFormat::StructuredText | SourceFormat::Unknown => {
            NativeDialect {
                dialect: DialectProfile::IecStrict,
                vendor_bound: false,
            }
        }
    }
}

fn plcopen_vendor_hint(text: &str) -> Option<DialectProfile> {
    let doc = Document::parse(text).ok()?;
    let header = doc
        .descendants()
        .find(|n| n.tag_name().name() == "fileHeader")?;
    let vendor = ["companyName", "productName"]
        .iter()
        .filter_map(|a| header.attribute(*a))
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if vendor.contains("beckhoff") || vendor.contains("twincat") {
        Some(DialectProfile::TwinCat3)
    } else if vendor.contains("siemens") || vendor.contains("tia portal") {
        Some(DialectProfile::SiemensS7)
    } else if vendor.contains("rockwell") || vendor.contains("allen-bradley") {
        Some(DialectProfile::RockwellLogix)
    } else {
        None
    }
}

fn record_dialect(
    ir: &mut ProjIR,
    ledger: &mut LossyLedger,
    native: NativeDialect,
    dialect: DialectProfile,
    origin: DialectOrigin,
    budget: &mut FuelBudget,
) -> Result<(), PlcError> {
    let origin_text = match origin {
        DialectOrigin::Explicit => "explicit",
        DialectOrigin::Inferred => "inferred from the source format",
    };
    ir.warnings.push(ConversionWarning::info(
        "DIALECT_PROFILE",
        "project",
        format!("dialect {} ({origin_text})", dialect.as_str()),
    ));
    if !native.vendor_bound || native.dialect == dialect {
        return Ok(());
    }
    let dims = native.dialect.divergences(dialect);
    if dims.is_empty() {
        return Ok(());
    }
    for dim in &dims {
        budget.consume(1, "record dialect divergence")?;
        ledger.record(
            LossyKind::CoercedWithWarning,
            PlcErrorCode::DialectSemanticsDivergence,
            Severity::Warning,
            format!("dialect/{dim}"),
            format!(
                "source dialect {} re-interpreted as {}: `{dim}` semantics differ",
                native.dialect.as_str(),
                dialect.as_str()
            ),
        );
    }
    ir.warnings.push(ConversionWarning::warn(
        PlcErrorCode::DialectSemanticsDivergence.as_str(),
        "project",
        format!(
            "source dialect {} re-interpreted as {}; divergent dimensions: {}",
            native.dialect.as_str(),
            dialect.as_str(),
            dims.join(", ")
        ),
    ));
    Ok(())
}

/// Importer notes that describe the import itself, not a degraded construct.
fn is_note(code: &str) -> bool {
    code.ends_with("_FORMAT") || code.ends_with("_NOTE") || code == "DIALECT_PROFILE"
}

fn warning_kind(code: &str) -> LossyKind {
    const DROP_MARKERS: [&str; 6] = [
        "DROPPED",
        "SKIPPED",
        "UNSUPPORTED",
        "PARSE_FAIL",
        "UNPARSED",
        "IGNORED",
    ];
    if DROP_MARKERS.iter().any(|m| code.contains(m)) {
        LossyKind::Dropped
    } else {
        LossyKind::CoercedWithWarning
    }
}

fn warning_code(code: &str) -> PlcErrorCode {
    if code == PlcErrorCode::DialectSemanticsDivergence.as_str() {
        PlcErrorCode::DialectSemanticsDivergence
    } else if code.contains("PARSE") {
        PlcErrorCode::ParseError
    } else {
        PlcErrorCode::UnsupportedConstruct
    }
}

fn tag_bag_count(tag: &ProjTag) -> usize {
    tag.extensions.0.len()
}

/// Build the three-bucket ledger from the lifted project (before dialect records).
fn build_ledger(ir: &ProjIR, budget: &mut FuelBudget) -> Result<LossyLedger, PlcError> {
    fn exact(
        budget: &mut FuelBudget,
        ledger: &mut LossyLedger,
        what: &str,
    ) -> Result<(), PlcError> {
        budget.consume(1, what)?;
        ledger.record_exact();
        Ok(())
    }
    let mut ledger = LossyLedger::new();
    for _ in &ir.data_types {
        exact(budget, &mut ledger, "ledger data type")?;
    }
    for tag in &ir.global_tags {
        exact(budget, &mut ledger, "ledger global tag")?;
        for _ in 0..tag_bag_count(tag) {
            budget.consume(1, "ledger bagged node")?;
            ledger.record_bagged();
        }
    }
    for pou in &ir.pous {
        exact(budget, &mut ledger, "ledger pou")?;
        for _ in 0..pou.extensions.0.len() {
            budget.consume(1, "ledger bagged node")?;
            ledger.record_bagged();
        }
        for var in &pou.variables {
            exact(budget, &mut ledger, "ledger pou variable")?;
            for _ in 0..tag_bag_count(var) {
                budget.consume(1, "ledger bagged node")?;
                ledger.record_bagged();
            }
        }
    }
    for _ in 0..ir.extensions.0.len() {
        budget.consume(1, "ledger bagged node")?;
        ledger.record_bagged();
    }
    for w in ir.warnings.iter().filter(|w| !is_note(&w.code)) {
        budget.consume(1, "ledger diagnostic")?;
        ledger.record(
            warning_kind(&w.code),
            warning_code(&w.code),
            w.severity,
            w.path.clone(),
            format!("[{}] {}", w.code, w.message),
        );
    }
    Ok(ledger)
}

/// Content-derived POU revision: stable for identical content, different after
/// any edit of the source, so incremental freezing never reuses a stale shard.
fn assign_revisions(ir: &mut ProjIR, budget: &mut FuelBudget) -> Result<(), PlcError> {
    let dialect = ir.dialect;
    for pou in &mut ir.pous {
        budget.consume(1, "pou revision")?;
        pou.revision = 0;
        let bytes = serde_json::to_vec(&*pou).map_err(|e| {
            PlcError::new(
                PlcErrorCode::VerifyFailed,
                format!("cannot hash POU `{}`: {e}", pou.name),
            )
        })?;
        let id = SnapshotId::from_normalized_content(&bytes, dialect);
        let mut head = [0u8; 8];
        head.copy_from_slice(&id.0[..8]);
        pou.revision = u64::from_be_bytes(head);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Vendor overlays: UnknownAttrBag slots and tri-state attributes the legacy
// `Project` model cannot carry.
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct TagOverlay {
    retain: FieldValue<bool>,
    bag: Vec<(String, RawNode)>,
}

#[derive(Debug, Default)]
struct PouOverlay {
    bag: Vec<(String, RawNode)>,
    vars: Vec<Option<TagOverlay>>,
}

#[derive(Debug, Default)]
struct Overlay {
    project: Vec<(String, RawNode)>,
    globals: Vec<Option<TagOverlay>>,
    pous: Vec<Option<PouOverlay>>,
}

fn insert_unique(bag: &mut UnknownAttrBag, key: String, node: RawNode) {
    if bag.get(&key).is_none() {
        bag.insert(key, node);
        return;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{key}#{n}");
        if bag.get(&candidate).is_none() {
            bag.insert(candidate, node);
            return;
        }
        n = n.saturating_add(1);
    }
}

fn apply_tag(tag: &mut ProjTag, o: TagOverlay) {
    if o.retain.is_explicit() {
        tag.retain = o.retain;
    }
    for (k, node) in o.bag {
        insert_unique(&mut tag.extensions, k, node);
    }
}

impl Overlay {
    fn apply(self, ir: &mut ProjIR) {
        for (k, node) in self.project {
            insert_unique(&mut ir.extensions, k, node);
        }
        for (tag, o) in ir.global_tags.iter_mut().zip(self.globals) {
            if let Some(o) = o {
                apply_tag(tag, o);
            }
        }
        for (pou, o) in ir.pous.iter_mut().zip(self.pous) {
            let Some(o) = o else { continue };
            for (k, node) in o.bag {
                insert_unique(&mut pou.extensions, k, node);
            }
            for (var, vo) in pou.variables.iter_mut().zip(o.vars) {
                if let Some(vo) = vo {
                    apply_tag(var, vo);
                }
            }
        }
    }
}

fn parse_doc(text: &str) -> Result<Document<'_>, PlcError> {
    Document::parse(text).map_err(|e| PlcError::new(PlcErrorCode::ParseError, e.to_string()))
}

/// Verbatim copy of an XML element (attributes, trimmed text, element children),
/// metered per node and bounded by `max_depth`.
fn raw_node(
    node: Node<'_, '_>,
    depth: usize,
    budget: &mut FuelBudget,
) -> Result<RawNode, PlcError> {
    budget.check_depth(depth, "bag vendor node")?;
    budget.consume(1, "bag vendor node")?;
    let mut out = RawNode {
        name: node.tag_name().name().to_string(),
        ..RawNode::default()
    };
    for a in node.attributes() {
        out.attrs
            .insert(a.name().to_string(), a.value().to_string());
    }
    let text: String = node
        .children()
        .filter(|c| c.is_text())
        .filter_map(|c| c.text())
        .collect();
    let text = text.trim();
    if !text.is_empty() {
        out.text = Some(text.to_string());
    }
    for c in node.children().filter(Node::is_element) {
        out.children.push(raw_node(c, depth + 1, budget)?);
    }
    Ok(out)
}

/// Attributes of `node` except `skip`, as a childless raw node (`None` when empty).
fn attrs_node(
    node: Node<'_, '_>,
    skip: &[&str],
    budget: &mut FuelBudget,
) -> Result<Option<RawNode>, PlcError> {
    budget.consume(1, "bag vendor attributes")?;
    let mut out = RawNode {
        name: node.tag_name().name().to_string(),
        ..RawNode::default()
    };
    for a in node.attributes().filter(|a| !skip.contains(&a.name())) {
        out.attrs
            .insert(a.name().to_string(), a.value().to_string());
    }
    Ok((!out.attrs.is_empty()).then_some(out))
}

fn named<'a, 'i: 'a, 'n>(
    node: Node<'a, 'i>,
    name: &'n str,
) -> impl Iterator<Item = Node<'a, 'i>> + 'n
where
    'a: 'n,
{
    node.children()
        .filter(move |n| n.is_element() && n.tag_name().name() == name)
}

fn eq_name(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

/// PLCopen TC6: `fileHeader` / `addData` bags and `retain` / `nonretain` / `persistent`.
fn plcopen_overlay(text: &str, ir: &ProjIR, budget: &mut FuelBudget) -> Result<Overlay, PlcError> {
    let doc = parse_doc(text)?;
    let root = doc.root_element();
    let mut ov = Overlay::default();
    if let Some(h) = named(root, "fileHeader").next() {
        if let Some(node) = attrs_node(h, &[], budget)? {
            ov.project.push(("tc6:fileHeader".into(), node));
        }
    }
    for add in named(root, "addData") {
        for d in named(add, "data") {
            let key = format!("tc6:addData:{}", d.attribute("name").unwrap_or("?"));
            ov.project.push((key, raw_node(d, 1, budget)?));
        }
    }

    let var_overlay = |var: Node<'_, '_>,
                       retain: FieldValue<bool>,
                       budget: &mut FuelBudget|
     -> Result<TagOverlay, PlcError> {
        let mut o = TagOverlay {
            retain,
            bag: Vec::new(),
        };
        for add in named(var, "addData") {
            for d in named(add, "data") {
                let key = format!("tc6:addData:{}", d.attribute("name").unwrap_or("?"));
                o.bag.push((key, raw_node(d, 1, budget)?));
            }
        }
        Ok(o)
    };
    let section_retain = |sec: Node<'_, '_>| -> FieldValue<bool> {
        if sec.attribute("retain") == Some("true") || sec.attribute("persistent") == Some("true") {
            FieldValue::Explicit(true)
        } else if sec.attribute("nonretain") == Some("true") {
            FieldValue::Explicit(false)
        } else {
            FieldValue::Inherit
        }
    };

    // Globals mirror `import_plcopen_xml`: every `globalVars` in document order.
    let mut gi = 0usize;
    for gv in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "globalVars")
    {
        let retain = section_retain(gv);
        for var in named(gv, "variable").filter(|v| v.attribute("name").is_some()) {
            budget.consume(1, "tc6 global overlay")?;
            let matches = ir
                .global_tags
                .get(gi)
                .zip(var.attribute("name"))
                .is_some_and(|(t, n)| eq_name(&t.name, n));
            ov.globals.push(if matches {
                Some(var_overlay(var, retain.clone(), budget)?)
            } else {
                None
            });
            gi += 1;
        }
    }

    for (pi, pou_node) in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "pou")
        .enumerate()
    {
        budget.consume(1, "tc6 pou overlay")?;
        let Some(pou) = ir.pous.get(pi) else { break };
        if !eq_name(&pou.name, pou_node.attribute("name").unwrap_or("Unnamed")) {
            ov.pous.push(None);
            continue;
        }
        let mut po = PouOverlay::default();
        for add in named(pou_node, "addData") {
            for d in named(add, "data") {
                let key = format!("tc6:addData:{}", d.attribute("name").unwrap_or("?"));
                po.bag.push((key, raw_node(d, 1, budget)?));
            }
        }
        let mut vi = 0usize;
        if let Some(iface) = named(pou_node, "interface").next() {
            for sec in iface.children().filter(|n| n.is_element()) {
                if sec.tag_name().name() == "returnType" {
                    continue;
                }
                let retain = section_retain(sec);
                for var in named(sec, "variable").filter(|v| v.attribute("name").is_some()) {
                    budget.consume(1, "tc6 variable overlay")?;
                    let matches = pou
                        .variables
                        .get(vi)
                        .zip(var.attribute("name"))
                        .is_some_and(|(t, n)| eq_name(&t.name, n));
                    po.vars.push(if matches {
                        Some(var_overlay(var, retain.clone(), budget)?)
                    } else {
                        None
                    });
                    vi += 1;
                }
            }
        }
        ov.pous.push(Some(po));
    }
    Ok(ov)
}

/// L5X: header / controller attributes, un-lowered controller sections, and
/// per-tag attributes + data the importer does not map.
fn l5x_overlay(text: &str, ir: &ProjIR, budget: &mut FuelBudget) -> Result<Overlay, PlcError> {
    let doc = parse_doc(text)?;
    let root = doc.root_element();
    let mut ov = Overlay::default();
    if let Some(node) = attrs_node(root, &[], budget)? {
        ov.project.push(("l5x:RSLogix5000Content".into(), node));
    }
    let tag_overlay = |t: Node<'_, '_>,
                       skip_children: &[&str],
                       budget: &mut FuelBudget|
     -> Result<TagOverlay, PlcError> {
        let mut o = TagOverlay::default();
        let mut node = attrs_node(t, &["Name", "DataType"], budget)?.unwrap_or_else(|| RawNode {
            name: "Tag".into(),
            ..RawNode::default()
        });
        for c in t
            .children()
            .filter(|c| c.is_element() && !skip_children.contains(&c.tag_name().name()))
        {
            node.children.push(raw_node(c, 1, budget)?);
        }
        if !node.attrs.is_empty() || !node.children.is_empty() {
            o.bag.push(("l5x:Tag".into(), node));
        }
        Ok(o)
    };

    if let Some(ctrl) = doc
        .descendants()
        .find(|n| n.tag_name().name() == "Controller")
    {
        if let Some(node) = attrs_node(ctrl, &["Name"], budget)? {
            ov.project.push(("l5x:Controller".into(), node));
        }
        for sec in ctrl
            .children()
            .filter(|c| c.is_element() && !matches!(c.tag_name().name(), "Tags" | "Programs"))
        {
            let key = format!("l5x:Controller/{}", sec.tag_name().name());
            ov.project.push((key, raw_node(sec, 1, budget)?));
        }
        if let Some(tags) = named(ctrl, "Tags").next() {
            for (gi, t) in named(tags, "Tag")
                .filter(|t| t.attribute("Name").is_some())
                .enumerate()
            {
                let matches = ir
                    .global_tags
                    .get(gi)
                    .zip(t.attribute("Name"))
                    .is_some_and(|(g, n)| eq_name(&g.name, n));
                ov.globals.push(if matches {
                    Some(tag_overlay(t, &["Description"], budget)?)
                } else {
                    None
                });
            }
        }
    }

    let mut pi = 0usize;
    for prog in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "Program")
    {
        budget.consume(1, "l5x program overlay")?;
        let prog_name = prog.attribute("Name").unwrap_or("Program");
        let prog_attrs = attrs_node(prog, &["Name"], budget)?;
        let mut local: Vec<Node<'_, '_>> = Vec::new();
        if let Some(tags) = named(prog, "Tags").next() {
            local.extend(named(tags, "Tag").filter(|t| t.attribute("Name").is_some()));
        }
        let Some(routines) = named(prog, "Routines").next() else {
            continue;
        };
        for r in named(routines, "Routine") {
            let rtype = r.attribute("Type").unwrap_or("RLL");
            if rtype != "RLL" && rtype != "ST" {
                continue;
            }
            let full = format!("{prog_name}.{}", r.attribute("Name").unwrap_or("Routine"));
            let Some(pou) = ir.pous.get(pi) else { break };
            if eq_name(&pou.name, &full) {
                let mut po = PouOverlay::default();
                if let Some(a) = prog_attrs.clone() {
                    po.bag.push(("l5x:Program".into(), a));
                }
                if let Some(a) = attrs_node(r, &["Name", "Type"], budget)? {
                    po.bag.push(("l5x:Routine".into(), a));
                }
                for (vi, t) in local.iter().enumerate() {
                    let matches = pou
                        .variables
                        .get(vi)
                        .zip(t.attribute("Name"))
                        .is_some_and(|(v, n)| eq_name(&v.name, n));
                    po.vars.push(if matches {
                        Some(tag_overlay(*t, &[], budget)?)
                    } else {
                        None
                    });
                }
                ov.pous.push(Some(po));
            } else {
                ov.pous.push(None);
            }
            pi += 1;
        }
    }
    Ok(ov)
}

/// TwinCAT: `TcPlcObject` versions, POU ids / `LineIds`, GVL / DUT object ids.
fn twincat_overlay(text: &str, ir: &ProjIR, budget: &mut FuelBudget) -> Result<Overlay, PlcError> {
    let doc = parse_doc(text)?;
    let root = doc.root_element();
    let mut ov = Overlay::default();
    if let Some(node) = attrs_node(root, &[], budget)? {
        ov.project.push(("twincat:TcPlcObject".into(), node));
    }
    for (pi, pou_node) in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "POU")
        .enumerate()
    {
        let Some(pou) = ir.pous.get(pi) else { break };
        if !eq_name(
            &pou.name,
            pou_node.attribute("Name").unwrap_or("TwinCatPOU"),
        ) {
            ov.pous.push(None);
            continue;
        }
        let mut po = PouOverlay::default();
        if let Some(a) = attrs_node(pou_node, &["Name"], budget)? {
            po.bag.push(("twincat:POU".into(), a));
        }
        for li in named(pou_node, "LineIds") {
            po.bag
                .push(("twincat:LineIds".into(), raw_node(li, 1, budget)?));
        }
        ov.pous.push(Some(po));
    }
    for kind in ["GVL", "DUT"] {
        for node in doc.descendants().filter(|n| n.tag_name().name() == kind) {
            if let Some(a) = attrs_node(node, &["Name"], budget)? {
                let key = format!("twincat:{kind}:{}", node.attribute("Name").unwrap_or(kind));
                ov.project.push((key, a));
            }
        }
    }
    Ok(ov)
}

/// SimaticML: `Engineering` / `DocumentInfo`, the block attributes
/// (`MemoryLayout`, `Number`, `Namespace`, ...) the importer does not lower, and
/// interface member `Remanence` as the tri-state retain flag.
fn simaticml_overlay(
    text: &str,
    ir: &ProjIR,
    budget: &mut FuelBudget,
) -> Result<Overlay, PlcError> {
    let doc = parse_doc(text)?;
    let root = doc.root_element();
    let mut ov = Overlay::default();
    for name in ["Engineering", "DocumentInfo"] {
        if let Some(n) = named(root, name).next() {
            ov.project
                .push((format!("simaticml:{name}"), raw_node(n, 1, budget)?));
        }
    }
    const HANDLED: [&str; 3] = ["Name", "ProgrammingLanguage", "Interface"];
    for (pi, block) in root
        .descendants()
        .filter(|n| {
            matches!(
                n.tag_name().name(),
                "SW.Blocks.OB" | "SW.Blocks.FC" | "SW.Blocks.FB"
            )
        })
        .enumerate()
    {
        let Some(pou) = ir.pous.get(pi) else { break };
        let attrs = named(block, "AttributeList").next();
        let block_name = attrs
            .and_then(|a| named(a, "Name").next())
            .and_then(|n| n.text())
            .map(str::trim)
            .unwrap_or("");
        if !block_name.is_empty() && !eq_name(&pou.name, block_name) {
            ov.pous.push(None);
            continue;
        }
        let mut node = RawNode {
            name: block.tag_name().name().to_string(),
            ..RawNode::default()
        };
        for a in block.attributes() {
            node.attrs
                .insert(a.name().to_string(), a.value().to_string());
        }
        if let Some(list) = attrs {
            for c in list
                .children()
                .filter(|c| c.is_element() && !HANDLED.contains(&c.tag_name().name()))
            {
                node.children.push(raw_node(c, 1, budget)?);
            }
        }
        let mut po = PouOverlay::default();
        if !node.attrs.is_empty() || !node.children.is_empty() {
            po.bag.push(("simaticml:Block".into(), node));
        }
        // Interface members in importer order (every section but `Return`,
        // named members only): `Remanence` becomes the tri-state retain flag.
        let sections = attrs
            .and_then(|a| a.descendants().find(|n| n.tag_name().name() == "Sections"))
            .or_else(|| {
                named(block, "Interface")
                    .next()
                    .and_then(|i| i.descendants().find(|n| n.tag_name().name() == "Sections"))
            });
        let members = sections
            .into_iter()
            .flat_map(|s| named(s, "Section"))
            .filter(|s| s.attribute("Name") != Some("Return"))
            .flat_map(|s| named(s, "Member"))
            .filter(|m| m.attribute("Name").is_some_and(|n| !n.trim().is_empty()));
        for (vi, member) in members.enumerate() {
            budget.consume(1, "simaticml member overlay")?;
            let matches = pou
                .variables
                .get(vi)
                .zip(member.attribute("Name"))
                .is_some_and(|(v, n)| eq_name(&v.name, n));
            po.vars.push(matches.then(|| TagOverlay {
                retain: simatic_remanence(member.attribute("Remanence")),
                bag: Vec::new(),
            }));
        }
        ov.pous.push(Some(po));
    }
    Ok(ov)
}

/// SimaticML `Remanence`: `Retain` / `NonRetain` are explicit, anything else
/// (`SetInIDB`, absent) inherits the block / instance default.
fn simatic_remanence(value: Option<&str>) -> FieldValue<bool> {
    match value.map(str::trim) {
        Some("Retain") => FieldValue::Explicit(true),
        Some("NonRetain") => FieldValue::Explicit(false),
        _ => FieldValue::Inherit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export_plcopen_xml;
    use plc_ir::{
        freeze, freeze_incremental, DataTypeDef, DegradedEntry, FreezeOpts, Pou, PouBody, PouKind,
        PouLanguage, Project, Tag, VarScope,
    };
    use std::sync::Arc;

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/fixtures/",
                $name
            ))
        };
    }

    fn load_str(text: &str, hint: &str, opts: &LoadOpts) -> Result<ProjIR, PlcError> {
        load_project(LoadSource::named(text.as_bytes(), hint), opts)
    }

    fn ok(text: &str, hint: &str, opts: &LoadOpts) -> ProjIR {
        match load_str(text, hint, opts) {
            Ok(ir) => ir,
            Err(e) => panic!("load {hint} failed: {e}"),
        }
    }

    fn assert_conserved(ir: &ProjIR) {
        let l = &ir.ledger;
        assert!(l.is_conserved(), "ledger not conserved: {l:?}");
        assert_eq!(
            l.exact_preserved + l.unknown_bagged + l.degraded_or_dropped.len(),
            l.source_items_total
        );
        assert!(l.source_items_total > 0);
    }

    fn divergence_entries(ir: &ProjIR) -> Vec<&DegradedEntry> {
        ir.ledger
            .degraded_or_dropped
            .iter()
            .filter(|e| e.code == PlcErrorCode::DialectSemanticsDivergence)
            .collect()
    }

    #[test]
    fn every_fixture_loads_with_conserved_ledger_and_inferred_dialect() {
        let cases: [(&str, &str, DialectProfile); 9] = [
            (
                fixture!("plcopen_ld_fbd_sfc.xml"),
                "a.xml",
                DialectProfile::IecStrict,
            ),
            (
                fixture!("plcopen_fbd_sfc_edge.xml"),
                "b.xml",
                DialectProfile::IecStrict,
            ),
            (
                fixture!("motor.L5X"),
                "motor.L5X",
                DialectProfile::RockwellLogix,
            ),
            (
                fixture!("sample.TcGVL"),
                "s.TcGVL",
                DialectProfile::TwinCat3,
            ),
            (
                fixture!("sample.TcDUT"),
                "s.TcDUT",
                DialectProfile::TwinCat3,
            ),
            (fixture!("sample.st"), "s.st", DialectProfile::IecStrict),
            (
                fixture!("sample_simatic.xml"),
                "s.xml",
                DialectProfile::SiemensS7,
            ),
            (
                fixture!("simatic_lad_v5.xml"),
                "v5.xml",
                DialectProfile::SiemensS7,
            ),
            (
                fixture!("motor_seal_in.plc.json"),
                "m.plc.json",
                DialectProfile::IecStrict,
            ),
        ];
        for (text, hint, dialect) in cases {
            let ir = ok(text, hint, &LoadOpts::default());
            assert_eq!(ir.dialect, dialect, "{hint}");
            assert_conserved(&ir);
            assert!(divergence_entries(&ir).is_empty(), "{hint}");
            assert!(ir
                .warnings
                .iter()
                .any(|w| w.code == "DIALECT_PROFILE" && w.message.contains("inferred")));
            // Legacy projection is unchanged by the L0 lift.
            assert_eq!(ir.to_project().pous.len(), ir.pous.len());
        }
    }

    #[test]
    fn legacy_and_l0_entries_agree_on_the_project() {
        let text = fixture!("plcopen_ld_fbd_sfc.xml");
        let legacy = crate::import_plcopen_xml(text, "a").unwrap_or_else(|e| panic!("{e}"));
        let ir = ok(text, "a.xml", &LoadOpts::default());
        let mut back = ir.to_project();
        back.warnings.retain(|w| w.code != "DIALECT_PROFILE");
        assert_eq!(back, legacy);
    }

    fn full_project() -> Project {
        let tag = |name: &str, scope| Tag {
            name: name.into(),
            data_type: "INT".into(),
            scope,
            address: Some("%MW10".into()),
            initial_value: Some("0".into()),
            comment: Some(format!("{name} comment")),
        };
        let mut p = Project::new("Full", SourceFormat::PlcopenXml);
        p.global_tags.push(tag("G_Count", VarScope::Global));
        p.pous.push(Pou {
            name: "Main".into(),
            kind: PouKind::Program,
            language: PouLanguage::St,
            return_type: None,
            variables: vec![tag("L_In", VarScope::Input), tag("L_Out", VarScope::Output)],
            body: PouBody::StructuredText("L_Out := L_In + G_Count;".into()),
            span: None,
        });
        p.pous.push(Pou {
            name: "Twice".into(),
            kind: PouKind::Function,
            language: PouLanguage::St,
            return_type: Some("INT".into()),
            variables: vec![tag("X", VarScope::Input)],
            body: PouBody::StructuredText("Twice := X * 2;".into()),
            span: None,
        });
        p
    }

    #[test]
    fn full_field_tc6_round_trip_keeps_every_field_explicit() {
        let xml = export_plcopen_xml(&full_project()).unwrap_or_else(|e| panic!("{e}"));
        let ir = ok(&xml, "full.xml", &LoadOpts::default());
        assert_conserved(&ir);
        let g = &ir.global_tags[0];
        assert_eq!(g.address, FieldValue::Explicit("%MW10".into()));
        assert_eq!(g.initial_value, FieldValue::Explicit("0".into()));
        assert_eq!(g.comment, FieldValue::Explicit("G_Count comment".into()));
        let main = &ir.pous[0];
        assert_eq!(main.variables.len(), 2);
        for v in &main.variables {
            assert!(v.address.is_explicit() && v.initial_value.is_explicit());
            assert!(v.comment.is_explicit());
            assert!(v.retain.is_inherit(), "absent retain must stay Inherit");
        }
        assert_eq!(main.return_type, FieldValue::Inherit);
        assert_eq!(ir.pous[1].return_type, FieldValue::Explicit("INT".into()));
        // data type + global + 2 POUs + 3 vars are exact; the fileHeader is bagged.
        assert!(ir.ledger.exact_preserved >= 6);
        assert!(ir.extensions.get("tc6:fileHeader").is_some());
    }

    fn full_proj_ir() -> ProjIR {
        let mut p = full_project();
        p.data_types.push(DataTypeDef {
            name: "UDT_Motor".into(),
            base_type: "STRUCT".into(),
            fields: vec![],
            comment: Some("motor".into()),
        });
        let mut ir = ProjIR::from_project(&p, DialectProfile::SiemensS7);
        let raw = |name: &str| RawNode {
            name: name.into(),
            attrs: [("k".to_string(), "v".to_string())].into_iter().collect(),
            text: Some("t".into()),
            children: vec![RawNode {
                name: "child".into(),
                ..RawNode::default()
            }],
        };
        ir.extensions.insert("vendor:project", raw("P"));
        ir.global_tags[0].retain = FieldValue::Explicit(true);
        ir.global_tags[0].extensions.insert("vendor:tag", raw("T"));
        for (i, pou) in ir.pous.iter_mut().enumerate() {
            pou.revision = 41 + i as u64;
            pou.extensions.insert("vendor:pou", raw("U"));
            for v in &mut pou.variables {
                v.retain = FieldValue::Explicit(false);
                v.extensions.insert("vendor:var", raw("V"));
            }
        }
        ir.ledger.record_exact();
        ir.ledger.record_bagged();
        ir.ledger.record(
            LossyKind::Dropped,
            PlcErrorCode::UnsupportedConstruct,
            Severity::Info,
            "pous/Main",
            "demo",
        );
        ir
    }

    #[test]
    fn full_field_proj_ir_json_round_trip_loses_nothing() {
        let ir = full_proj_ir();
        let json = serde_json::to_string(&ir).unwrap_or_else(|e| panic!("{e}"));
        let back = ok(&json, "full.plc.json", &LoadOpts::default());
        assert_eq!(back, ir);
        assert_conserved(&back);
        // Same dialect passed explicitly: still the identity.
        let opts = LoadOpts {
            dialect: Some(DialectProfile::SiemensS7),
            ..LoadOpts::default()
        };
        assert_eq!(ok(&json, "full.plc.json", &opts), ir);
    }

    #[test]
    fn proj_ir_json_with_fake_lossless_ledger_is_rejected() {
        let mut ir = full_proj_ir();
        ir.ledger.exact_preserved += 1;
        let json = serde_json::to_string(&ir).unwrap_or_else(|e| panic!("{e}"));
        let err = load_str(&json, "x.json", &LoadOpts::default()).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::VerifyFailed));
    }

    #[test]
    fn strict_mode_refuses_lossy_imports() {
        let strict = LoadOpts {
            strict_lossy: true,
            ..LoadOpts::default()
        };
        // LAD v5 fixture carries Warning-level importer diagnostics.
        let lossy = fixture!("simatic_lad_v5.xml");
        let permissive = ok(lossy, "v5.xml", &LoadOpts::default());
        assert!(permissive
            .ledger
            .degraded_or_dropped
            .iter()
            .any(|e| e.severity >= Severity::Warning));
        let err = load_str(lossy, "v5.xml", &strict).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::LossyRefused));
        // A clean ST file passes strict mode.
        let st = ok(fixture!("sample.st"), "s.st", &strict);
        assert_conserved(&st);
        // Info-only ledgers pass strict mode too (ProjIR JSON with an Info entry).
        let json = serde_json::to_string(&full_proj_ir()).unwrap_or_else(|e| panic!("{e}"));
        assert!(load_str(&json, "f.json", &strict).is_ok());
    }

    #[test]
    fn cross_dialect_override_records_divergence() {
        let l5x = fixture!("motor.L5X");
        let opts = LoadOpts {
            dialect: Some(DialectProfile::SiemensS7),
            ..LoadOpts::default()
        };
        let ir = ok(l5x, "motor.L5X", &opts);
        assert_eq!(ir.dialect, DialectProfile::SiemensS7);
        assert_conserved(&ir);
        let expected = DialectProfile::RockwellLogix.divergences(DialectProfile::SiemensS7);
        let entries = divergence_entries(&ir);
        assert_eq!(entries.len(), expected.len());
        assert!(entries.iter().all(|e| e.severity == Severity::Warning
            && e.kind == LossyKind::CoercedWithWarning
            && e.path.starts_with("dialect/")));
        assert!(ir
            .warnings
            .iter()
            .any(|w| w.code == "DIALECT_SEMANTICS_DIVERGENCE"));
        // Strict refuses the silent re-interpretation.
        let strict = LoadOpts {
            strict_lossy: true,
            ..opts.clone()
        };
        let err = load_str(l5x, "motor.L5X", &strict).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::LossyRefused));
        // Same dialect as the source: no divergence.
        let same = LoadOpts {
            dialect: Some(DialectProfile::RockwellLogix),
            ..LoadOpts::default()
        };
        assert!(divergence_entries(&ok(l5x, "motor.L5X", &same)).is_empty());
        // Vendor-neutral ST merely declares its dialect: no divergence.
        let st = ok(fixture!("sample.st"), "s.st", &opts);
        assert_eq!(st.dialect, DialectProfile::SiemensS7);
        assert!(divergence_entries(&st).is_empty());
        assert!(st
            .warnings
            .iter()
            .any(|w| w.code == "DIALECT_PROFILE" && w.message.contains("explicit")));
        // ProjIR JSON re-declared under another dialect diverges as well.
        let json = serde_json::to_string(&full_proj_ir()).unwrap_or_else(|e| panic!("{e}"));
        let tc = LoadOpts {
            dialect: Some(DialectProfile::TwinCat3),
            ..LoadOpts::default()
        };
        let moved = ok(&json, "f.json", &tc);
        assert_eq!(moved.dialect, DialectProfile::TwinCat3);
        assert!(!divergence_entries(&moved).is_empty());
        assert_conserved(&moved);
    }

    #[test]
    fn plcopen_vendor_header_drives_inference() {
        let xml = fixture!("plcopen_ld_fbd_sfc.xml").replace(
            "companyName=\"maiyulao-plc\"",
            "companyName=\"Beckhoff Automation\"",
        );
        let ir = ok(&xml, "tc.xml", &LoadOpts::default());
        assert_eq!(ir.dialect, DialectProfile::TwinCat3);
        let opts = LoadOpts {
            dialect: Some(DialectProfile::RockwellLogix),
            ..LoadOpts::default()
        };
        assert!(!divergence_entries(&ok(&xml, "tc.xml", &opts)).is_empty());
    }

    const TC6_VENDOR: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<project xmlns="http://www.plcopen.org/xml/tc6_0201">
  <fileHeader companyName="ACME" productName="X" productVersion="1" creationDateTime="2026-12-31T00:00:00"/>
  <contentHeader name="Vendor"/>
  <types><dataTypes/><pous>
    <pou name="Main" pouType="program">
      <interface>
        <localVars retain="true">
          <variable name="Keep"><type><INT/></type>
            <addData><data name="http://acme/var" handleUnknown="preserve"><Opaque depth="1"/></data></addData>
          </variable>
        </localVars>
        <localVars nonretain="true"><variable name="Volatile"><type><BOOL/></type></variable></localVars>
        <localVars><variable name="Plain"><type><BOOL/></type></variable></localVars>
      </interface>
      <body><ST><xhtml xmlns="http://www.w3.org/1999/xhtml">Plain := Volatile;</xhtml></ST></body>
      <addData><data name="http://acme/pou" handleUnknown="implementation"><Layout x="1"/></data></addData>
    </pou>
  </pous></types>
  <instances><configurations/></instances>
  <addData><data name="http://acme/project" handleUnknown="discard"><Info>v</Info></data></addData>
</project>"#;

    #[test]
    fn plcopen_retain_and_add_data_are_carried() {
        let ir = ok(TC6_VENDOR, "v.xml", &LoadOpts::default());
        assert_conserved(&ir);
        let main = &ir.pous[0];
        let retain: Vec<_> = main.variables.iter().map(|v| v.retain.clone()).collect();
        assert_eq!(
            retain,
            vec![
                FieldValue::Explicit(true),
                FieldValue::Explicit(false),
                FieldValue::Inherit
            ]
        );
        let var_bag = main.variables[0]
            .extensions
            .get("tc6:addData:http://acme/var");
        assert!(
            matches!(var_bag, Some(n) if n.children.len() == 1 && n.attrs.get("handleUnknown").map(String::as_str) == Some("preserve"))
        );
        assert!(main.extensions.get("tc6:addData:http://acme/pou").is_some());
        assert!(ir
            .extensions
            .get("tc6:addData:http://acme/project")
            .is_some());
        assert!(ir.extensions.get("tc6:fileHeader").is_some());
        // project: fileHeader + addData; pou: addData; var: addData.
        assert_eq!(ir.ledger.unknown_bagged, 4);
    }

    #[test]
    fn vendor_bags_for_l5x_twincat_and_simaticml() {
        let l5x = ok(fixture!("motor.L5X"), "motor.L5X", &LoadOpts::default());
        let hdr = l5x.extensions.get("l5x:RSLogix5000Content");
        assert!(
            matches!(hdr, Some(n) if n.attrs.get("SoftwareRevision").map(String::as_str) == Some("32.00"))
        );
        assert!(l5x.ledger.unknown_bagged >= 1);

        let gvl = ok(fixture!("sample.TcGVL"), "s.TcGVL", &LoadOpts::default());
        assert!(gvl.extensions.get("twincat:TcPlcObject").is_some());
        assert!(gvl
            .extensions
            .0
            .keys()
            .any(|k| k.starts_with("twincat:GVL:")));

        let sim = ok(
            fixture!("sample_simatic.xml"),
            "s.xml",
            &LoadOpts::default(),
        );
        assert!(sim.extensions.get("simaticml:DocumentInfo").is_some());
        let fc = sim
            .pous
            .iter()
            .find(|p| p.name == "Motor_FC")
            .unwrap_or_else(|| panic!("Motor_FC"));
        let block = fc.extensions.get("simaticml:Block");
        assert!(matches!(block, Some(n) if n.children.iter().any(|c| c.name == "MemoryLayout")));
        assert_conserved(&sim);
    }

    #[test]
    fn revisions_are_content_derived_and_drive_incremental_freeze() {
        let st = "PROGRAM A\nVAR x : BOOL; END_VAR\nx := TRUE;\nEND_PROGRAM\n";
        let a1 = ok(st, "a.st", &LoadOpts::default());
        let a2 = ok(st, "a.st", &LoadOpts::default());
        assert_eq!(a1.pous[0].revision, a2.pous[0].revision);
        assert_ne!(a1.pous[0].revision, 0);
        let changed = st.replace("TRUE", "FALSE");
        let b = ok(&changed, "a.st", &LoadOpts::default());
        assert_ne!(a1.pous[0].revision, b.pous[0].revision);

        let mut budget = FuelBudget::default();
        let opts = FreezeOpts::default();
        let s1 = freeze(&a1, &opts, &mut budget).unwrap_or_else(|e| panic!("{e}"));
        let same =
            freeze_incremental(&a2, &s1, &opts, &mut budget).unwrap_or_else(|e| panic!("{e}"));
        let first = s1.pous().next().unwrap_or_else(|| panic!("pou"));
        let reused = same.pous().next().unwrap_or_else(|| panic!("pou"));
        assert!(Arc::ptr_eq(first, reused));
        let other =
            freeze_incremental(&b, &s1, &opts, &mut budget).unwrap_or_else(|e| panic!("{e}"));
        let fresh = other.pous().next().unwrap_or_else(|| panic!("pou"));
        assert!(!Arc::ptr_eq(first, fresh));
        assert_ne!(s1.semantic_fingerprint(), other.semantic_fingerprint());
    }

    #[test]
    fn opts_reject_unknown_fields_and_encode_canonically() {
        let err = LoadOpts::from_json(r#"{"dialcet":"siemens_s7"}"#).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::InvalidArgs));
        let opts = LoadOpts::from_json(r#"{"dialect":"siemens_s7","strict_lossy":true}"#)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(opts.dialect, Some(DialectProfile::SiemensS7));
        assert_eq!(opts.ledger_mode(), LedgerMode::Strict);
        assert_eq!(LoadOpts::from_json("{}"), Ok(LoadOpts::default()));
        // `None` and an explicit default dialect are different snapshots.
        let explicit = LoadOpts {
            dialect: Some(DialectProfile::IecStrict),
            ..LoadOpts::default()
        };
        let a = LoadOpts::default()
            .snapshot_id(b"x")
            .unwrap_or_else(|e| panic!("{e}"));
        let b = explicit.snapshot_id(b"x").unwrap_or_else(|e| panic!("{e}"));
        assert_ne!(a, b);
    }

    #[test]
    fn edge_inputs_fail_cleanly() {
        let opts = LoadOpts::default();
        let empty = load_project(LoadSource::bytes(b""), &opts).err();
        assert!(matches!(empty, Some(ref e) if e.code == PlcErrorCode::ParseError));
        let blank = load_project(LoadSource::bytes(b"  \n\t"), &opts).err();
        assert!(matches!(blank, Some(ref e) if e.code == PlcErrorCode::ParseError));
        let bad_utf8 = load_project(&[0xffu8, 0xfe, 0x00], &opts).err();
        assert!(matches!(bad_utf8, Some(ref e) if e.code == PlcErrorCode::ParseError));
        let unknown = load_project(LoadSource::bytes(b"hello world"), &opts).err();
        assert!(matches!(unknown, Some(ref e) if e.code == PlcErrorCode::UnsupportedConstruct));
        let missing = load_project(Path::new("/definitely/not/here.st"), &opts).err();
        assert!(matches!(missing, Some(ref e) if e.code == PlcErrorCode::IoError));
        // UTF-8 BOM is tolerated.
        let bom = format!("\u{feff}{}", fixture!("sample.st"));
        assert!(load_project(bom.as_bytes(), &opts).is_ok());
    }

    #[test]
    fn budget_is_charged_and_enforced() {
        let text = fixture!("sample_simatic.xml");
        let mut tiny = FuelBudget::new(3, 64, usize::MAX);
        let err = load_project_with_budget(text.as_bytes(), &LoadOpts::default(), &mut tiny).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
        let mut no_bytes = FuelBudget::new(1_000_000, 64, text.len() - 1);
        let err =
            load_project_with_budget(text.as_bytes(), &LoadOpts::default(), &mut no_bytes).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
        let mut shallow = FuelBudget::new(1_000_000, 0, usize::MAX);
        let err =
            load_project_with_budget(text.as_bytes(), &LoadOpts::default(), &mut shallow).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
        let mut ample = FuelBudget::default();
        let before = ample.remaining_steps;
        assert!(
            load_project_with_budget(text.as_bytes(), &LoadOpts::default(), &mut ample).is_ok()
        );
        assert!(ample.remaining_steps < before);
    }

    #[test]
    fn path_source_uses_the_file_stem_and_extension() {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/sample.TcGVL"
        ));
        let ir = load_project(path, &LoadOpts::default()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(ir.source_format, SourceFormat::TwincatXml);
        assert_eq!(ir.name, "sample");
        let owned = path.to_path_buf();
        assert!(load_project(&owned, &LoadOpts::default()).is_ok());
    }
}
