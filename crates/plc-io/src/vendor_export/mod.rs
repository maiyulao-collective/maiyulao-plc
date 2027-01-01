//! Vendor exporters for the `L0 ProjIR` (milestones M14a / M14b,
//! `docs/ARCHITECTURE_SPEC_V1.md` §4.2): Siemens TIA Portal Openness
//! **SimaticML** ([`export_simaticml`]), Rockwell Studio 5000 **L5X**
//! ([`export_l5x`]) and Beckhoff TwinCAT 3 **`TcPlcObject` XML**
//! ([`export_twincat`]).
//!
//! Contract shared by every exporter:
//!
//! * output is deterministic (no clock, no unordered maps; attributes of bagged
//!   vendor nodes come from the `BTreeMap` of [`RawNode`]), so two exports of
//!   the same project are byte-identical;
//! * every unit of work is charged to the caller's [`FuelBudget`]; recursive
//!   walks (LD trees, bagged vendor nodes) also check `max_depth`;
//! * vendor-private [`UnknownAttrBag`] slots recorded by the importer are
//!   written back verbatim;
//! * the export is **re-imported in-process** through the regular
//!   [`load_project_ir`](crate::load_project_ir) entry and compared item by item
//!   with the source project. The resulting [`LossyLedger`] is the honest outcome,
//!   with three mutually exclusive buckets: an item that comes back equal is
//!   `exact_preserved` (or `unknown_bagged` for a bag slot), an item that comes
//!   back different is `CoercedWithWarning`, and an item that does not come
//!   back is `Dropped`. A project whose dialect is not the target vendor's
//!   adds one `DIALECT_SEMANTICS_DIVERGENCE` entry per divergent dimension;
//! * [`VendorExport::vendor_ide_tested`] is always `false`: the files are checked
//!   against this crate's own importers only, never against TIA Portal,
//!   Studio 5000 or TwinCAT XAE;
//! * an exporter may attach a note to a POU it had to lower (LD rungs written as
//!   ST, an FBD body left out, ...); the note is appended to that POU's
//!   `CoercedWithWarning` reason, it never turns a difference into a match.
//!
//! Ledger unit (one item each): data type, global tag, POU, POU variable,
//! bag slot (project / POU / tag), the scrubbing of characters XML 1.0 cannot
//! carry, and each divergent dialect dimension.

mod l5x;
mod simaticml;
mod twincat;

pub use l5x::export_l5x;
pub use simaticml::export_simaticml;
pub use twincat::export_twincat;

use crate::load::{load_project_with_budget, LoadOpts, LoadSource};
use crate::xml_out::XmlOut;
use crate::IoError;
use plc_ir::{
    DialectProfile, FuelBudget, LossyKind, LossyLedger, PlcError, PlcErrorCode, PouBody, ProjIR,
    ProjPou, ProjTag, RawNode, Severity, SourceFormat, UnknownAttrBag,
};
use std::collections::BTreeMap;

/// Target vendor format of a [`VendorExport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VendorFormat {
    /// Siemens TIA Portal Openness SimaticML XML.
    SimaticMl,
    /// Rockwell Studio 5000 L5X XML.
    L5x,
    /// Beckhoff TwinCAT 3 `TcPlcObject` XML (`.TcPOU` / `.TcGVL` / `.TcDUT`).
    TwinCat,
}

impl VendorFormat {
    /// Dialect the target vendor format implies.
    pub fn native_dialect(self) -> DialectProfile {
        match self {
            Self::SimaticMl => DialectProfile::SiemensS7,
            Self::L5x => DialectProfile::RockwellLogix,
            Self::TwinCat => DialectProfile::TwinCat3,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SimaticMl => "simaticml",
            Self::L5x => "l5x",
            Self::TwinCat => "twincat",
        }
    }

    /// File name hint whose extension matches the format.
    pub fn file_name_hint(self) -> &'static str {
        match self {
            Self::SimaticMl => "export.xml",
            Self::L5x => "export.L5X",
            Self::TwinCat => "export.TcPOU",
        }
    }
}

/// Result of a vendor export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorExport {
    pub format: VendorFormat,
    /// The exported XML document.
    pub xml: String,
    /// Conserved three-bucket ledger of the export (see the module docs).
    pub ledger: LossyLedger,
    /// Always `false`: the document was only re-imported by `plc-io` itself and
    /// has never been opened by TIA Portal / Studio 5000 / TwinCAT XAE.
    pub vendor_ide_tested: bool,
}

pub(crate) fn xml_err(e: IoError) -> PlcError {
    PlcError::new(PlcErrorCode::IoError, format!("XML writer: {e}"))
}

/// Write a bagged vendor node verbatim (text as CDATA when `cdata`).
pub(crate) fn write_raw(
    out: &mut XmlOut,
    node: &RawNode,
    cdata: bool,
    depth: usize,
    budget: &mut FuelBudget,
) -> Result<(), PlcError> {
    budget.check_depth(depth, "export vendor node")?;
    budget.consume(1, "export vendor node")?;
    let attrs: Vec<(&str, &str)> = node
        .attrs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    if node.text.is_none() && node.children.is_empty() {
        return out.empty(&node.name, &attrs).map_err(xml_err);
    }
    out.start(&node.name, &attrs).map_err(xml_err)?;
    if let Some(text) = &node.text {
        if cdata {
            out.cdata(text).map_err(xml_err)?;
        } else {
            out.text(text).map_err(xml_err)?;
        }
    }
    for child in &node.children {
        write_raw(out, child, cdata, depth + 1, budget)?;
    }
    out.end(&node.name).map_err(xml_err)
}

/// Finish the document, re-import it and build the conserved ledger.
///
/// `pou_names[i]` is the name POU `i` of `ir` gets on re-import (`None` when the
/// exporter did not write it); `pou_notes[i]` (may be shorter) explains how the
/// exporter had to lower POU `i`.
pub(crate) fn finish(
    format: VendorFormat,
    ir: &ProjIR,
    out: XmlOut,
    pou_names: &[Option<String>],
    pou_notes: &[Option<String>],
    budget: &mut FuelBudget,
) -> Result<VendorExport, PlcError> {
    let (xml, scrubbed) = out.finish().map_err(xml_err)?;
    budget.consume_bytes(xml.len(), "vendor export output")?;
    let opts = LoadOpts {
        dialect: Some(format.native_dialect()),
        strict_lossy: false,
        format: match format {
            VendorFormat::SimaticMl => None,
            VendorFormat::L5x => Some(SourceFormat::L5x),
            VendorFormat::TwinCat => Some(SourceFormat::TwincatXml),
        },
        fallback_name: Some(ir.name.clone()),
    };
    let source = LoadSource::named(xml.as_bytes(), format.file_name_hint());
    let back = load_project_with_budget(source, &opts, budget).map_err(|e| {
        if e.is(PlcErrorCode::BudgetExceeded) {
            e
        } else {
            PlcError::verify_failed(format!(
                "{} export does not re-import: {e}",
                format.as_str()
            ))
        }
    })?;
    let mut ledger = Ledger::default();
    ledger.compare(ir, &back, pou_names, pou_notes, budget)?;
    if scrubbed > 0 {
        ledger.coerced(
            budget,
            "project",
            format!("{scrubbed} character(s) not allowed in XML 1.0 were replaced with U+FFFD"),
        )?;
    }
    let native = format.native_dialect();
    if ir.dialect != native {
        for dim in ir.dialect.divergences(native) {
            budget.consume(1, "export dialect divergence")?;
            ledger.0.record(
                LossyKind::CoercedWithWarning,
                PlcErrorCode::DialectSemanticsDivergence,
                Severity::Warning,
                format!("dialect/{dim}"),
                format!(
                    "project dialect {} exported as {} ({}): `{dim}` semantics differ",
                    ir.dialect.as_str(),
                    native.as_str(),
                    format.as_str()
                ),
            );
        }
    }
    ledger.0.check_conservation()?;
    Ok(VendorExport {
        format,
        xml,
        ledger: ledger.0,
        vendor_ide_tested: false,
    })
}

/// Metered ledger builder.
#[derive(Default)]
struct Ledger(LossyLedger);

impl Ledger {
    fn exact(&mut self, budget: &mut FuelBudget) -> Result<(), PlcError> {
        budget.consume(1, "export ledger item")?;
        self.0.record_exact();
        Ok(())
    }

    fn bagged(&mut self, budget: &mut FuelBudget) -> Result<(), PlcError> {
        budget.consume(1, "export ledger item")?;
        self.0.record_bagged();
        Ok(())
    }

    fn lossy(
        &mut self,
        budget: &mut FuelBudget,
        kind: LossyKind,
        path: &str,
        reason: String,
    ) -> Result<(), PlcError> {
        budget.consume(1, "export ledger item")?;
        self.0.record(
            kind,
            PlcErrorCode::UnsupportedConstruct,
            Severity::Warning,
            path,
            reason,
        );
        Ok(())
    }

    fn coerced(
        &mut self,
        budget: &mut FuelBudget,
        path: &str,
        reason: String,
    ) -> Result<(), PlcError> {
        self.lossy(budget, LossyKind::CoercedWithWarning, path, reason)
    }

    fn dropped(&mut self, budget: &mut FuelBudget, path: &str, what: &str) -> Result<(), PlcError> {
        self.lossy(
            budget,
            LossyKind::Dropped,
            path,
            format!("{what} is not written by this exporter or does not re-import"),
        )
    }

    /// `diffs` empty: exact; otherwise coerced with the differing fields.
    fn outcome(
        &mut self,
        budget: &mut FuelBudget,
        path: &str,
        diffs: &[&str],
    ) -> Result<(), PlcError> {
        if diffs.is_empty() {
            self.exact(budget)
        } else {
            self.coerced(
                budget,
                path,
                format!("re-imported with different {}", diffs.join(", ")),
            )
        }
    }

    fn bag(
        &mut self,
        budget: &mut FuelBudget,
        owner: &str,
        src: &UnknownAttrBag,
        back: Option<&UnknownAttrBag>,
    ) -> Result<(), PlcError> {
        for (key, node) in &src.0 {
            let path = format!("{owner}/bag:{key}");
            match back.and_then(|b| b.get(key)) {
                Some(n) if n == node => self.bagged(budget)?,
                Some(_) => self.coerced(
                    budget,
                    &path,
                    "vendor node re-imported with different content".to_string(),
                )?,
                None => self.dropped(budget, &path, "vendor node")?,
            }
        }
        Ok(())
    }

    fn tag(
        &mut self,
        budget: &mut FuelBudget,
        path: &str,
        src: &ProjTag,
        back: Option<&ProjTag>,
    ) -> Result<(), PlcError> {
        match back {
            Some(b) => self.outcome(budget, path, &tag_diffs(src, b))?,
            None => self.dropped(budget, path, "tag")?,
        }
        self.bag(budget, path, &src.extensions, back.map(|b| &b.extensions))
    }

    fn compare(
        &mut self,
        ir: &ProjIR,
        back: &ProjIR,
        pou_names: &[Option<String>],
        pou_notes: &[Option<String>],
        budget: &mut FuelBudget,
    ) -> Result<(), PlcError> {
        for dt in &ir.data_types {
            let path = format!("datatype:{}", dt.name);
            if back.data_types.contains(dt) {
                self.exact(budget)?;
            } else {
                self.dropped(budget, &path, "user data type")?;
            }
        }
        self.bag(budget, "project", &ir.extensions, Some(&back.extensions))?;
        let globals = by_name(back.global_tags.iter().map(|t| (t.name.as_str(), t)));
        for tag in &ir.global_tags {
            let path = format!("global:{}", tag.name);
            self.tag(budget, &path, tag, globals.get(tag.name.as_str()).copied())?;
        }
        let pous = by_name(back.pous.iter().map(|p| (p.name.as_str(), p)));
        for (i, pou) in ir.pous.iter().enumerate() {
            let path = format!("pou:{}", pou.name);
            let expected = pou_names.get(i).and_then(Option::as_deref);
            let got = expected.and_then(|n| pous.get(n).copied());
            match got {
                Some(b) => {
                    let mut diffs = pou_diffs(pou, b);
                    if expected != Some(pou.name.as_str()) {
                        diffs.insert(0, "name");
                    }
                    match pou_notes.get(i).and_then(Option::as_deref) {
                        Some(note) if !diffs.is_empty() => self.coerced(
                            budget,
                            &path,
                            format!("re-imported with different {}; {note}", diffs.join(", ")),
                        )?,
                        _ => self.outcome(budget, &path, &diffs)?,
                    }
                }
                None => self.dropped(budget, &path, "POU")?,
            }
            self.bag(budget, &path, &pou.extensions, got.map(|b| &b.extensions))?;
            let vars = by_name(
                got.iter()
                    .flat_map(|b| b.variables.iter())
                    .map(|v| (v.name.as_str(), v)),
            );
            for var in &pou.variables {
                let vpath = format!("{path}/var:{}", var.name);
                self.tag(budget, &vpath, var, vars.get(var.name.as_str()).copied())?;
            }
        }
        Ok(())
    }
}

/// First entry per name (deterministic `BTreeMap`).
fn by_name<'a, T>(items: impl Iterator<Item = (&'a str, &'a T)>) -> BTreeMap<&'a str, &'a T> {
    let mut map = BTreeMap::new();
    for (name, item) in items {
        map.entry(name).or_insert(item);
    }
    map
}

fn tag_diffs(a: &ProjTag, b: &ProjTag) -> Vec<&'static str> {
    let checks = [
        ("data_type", a.data_type == b.data_type),
        ("scope", a.scope == b.scope),
        ("address", a.address == b.address),
        ("initial_value", a.initial_value == b.initial_value),
        ("comment", a.comment == b.comment),
        ("retain", a.retain == b.retain),
    ];
    checks
        .into_iter()
        .filter(|(_, same)| !same)
        .map(|(f, _)| f)
        .collect()
}

fn pou_diffs(a: &ProjPou, b: &ProjPou) -> Vec<&'static str> {
    let same_body = match (&a.body, &b.body) {
        // Rung `raw_text` is vendor formatting, not semantics.
        (PouBody::Ladder(x), PouBody::Ladder(y)) => {
            x.len() == y.len()
                && x.iter().zip(y).all(|(r, s)| {
                    r.number == s.number && r.comment == s.comment && r.root == s.root
                })
        }
        (x, y) => x == y,
    };
    let checks = [
        ("kind", a.kind == b.kind),
        ("language", a.language == b.language),
        ("return_type", a.return_type == b.return_type),
        ("body", same_body),
    ];
    checks
        .into_iter()
        .filter(|(_, same)| !same)
        .map(|(f, _)| f)
        .collect()
}
