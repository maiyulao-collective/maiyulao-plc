//! Neutral IEC 61131-3 / PLCopen TC6 semantic intermediate representation.
//!
//! All vendor importers (`plc-io`) lower into [`Project`], and all downstream
//! capabilities (`plc-render`, `plc-lint`, `plc-sim`, exporters) operate solely
//! on this model. Lossy conversions must attach [`ConversionWarning`] entries
//! instead of silently dropping constructs.
//!
//! M10 layers the golden-spec IR stack on top of the legacy model:
//! [`proj`] (`L0 ProjIR`), [`sem`] (`L1 SemIR`, built only by [`freeze`]),
//! [`exec`] (`L2 ExecIR`, built only by [`lower_to_exec`]), plus [`ledger`],
//! [`dialect`], [`ident`] and the single-source [`errors`] registry.

pub mod dialect;
pub mod errors;
pub mod exec;
pub mod ident;
pub mod ledger;
pub mod proj;
pub mod sem;
mod sha256;

pub use dialect::{DialectMeta, DialectProfile};
pub use errors::{PlcError, PlcErrorCode};
pub use exec::{
    lower_pou_to_exec, lower_to_exec, prescan, ExecIR, ExecPou, MemoryArena, PhysAddr,
    PrescanReport, ScanState,
};
pub use ident::IdentKey;
pub use ledger::{DegradedEntry, FuelBudget, LedgerMode, LossyKind, LossyLedger, SnapshotId};
pub use proj::{FieldValue, ProjIR, ProjPou, ProjTag, RawNode, UnknownAttrBag};
pub use sem::{freeze, freeze_incremental, FreezeOpts, PouId, SemIR, SemPou, SemTag};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Current schema version for canonical JSON serialization.
pub const IR_SCHEMA_VERSION: &str = "0.1.0";

/// Source format identifier tracked on imported projects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum SourceFormat {
    #[default]
    IrJson,
    PlcopenXml,
    L5x,
    StructuredText,
    TwincatXml,
    Unknown,
}

/// Severity for conversion warnings and lint findings.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

/// Explicit record of a lossy mapping or unsupported vendor construct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConversionWarning {
    pub code: String,
    pub severity: Severity,
    pub path: String,
    pub message: String,
}

impl ConversionWarning {
    pub fn warn(
        code: impl Into<String>,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            severity: Severity::Warning,
            path: path.into(),
            message: message.into(),
        }
    }

    pub fn info(
        code: impl Into<String>,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            severity: Severity::Info,
            path: path.into(),
            message: message.into(),
        }
    }
}

/// Approximate location in the original source text or XML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SourceSpan {
    pub file: String,
    pub line: usize,
    pub column: usize,
}

/// Root container for an entire PLC project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Project {
    pub schema_version: String,
    pub name: String,
    pub source_format: SourceFormat,
    #[serde(default)]
    pub data_types: Vec<DataTypeDef>,
    #[serde(default)]
    pub global_tags: Vec<Tag>,
    #[serde(default)]
    pub pous: Vec<Pou>,
    #[serde(default)]
    pub warnings: Vec<ConversionWarning>,
}

impl Project {
    pub fn new(name: impl Into<String>, source_format: SourceFormat) -> Self {
        Self {
            schema_version: IR_SCHEMA_VERSION.to_string(),
            name: name.into(),
            source_format,
            data_types: Vec::new(),
            global_tags: Vec::new(),
            pous: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// Serialize to deterministic pretty-printed canonical JSON.
    pub fn to_canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Deserialize from canonical JSON.
    pub fn from_canonical_json(input: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(input)
    }

    /// Return all global tag names (case-sensitive canonical storage).
    pub fn global_tag_names(&self) -> BTreeSet<String> {
        self.global_tags.iter().map(|t| t.name.clone()).collect()
    }
}

/// User-defined or derived IEC data type (struct/enum/alias/array).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DataTypeDef {
    pub name: String,
    pub base_type: String,
    #[serde(default)]
    pub fields: Vec<Tag>,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Variable visibility scope matching IEC 61131-3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum VarScope {
    Input,
    Output,
    InOut,
    #[default]
    Local,
    Temp,
    Global,
    External,
    Constant,
}

/// Tag / variable declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tag {
    pub name: String,
    pub data_type: String,
    #[serde(default)]
    pub scope: VarScope,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub initial_value: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Program Organization Unit kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum PouKind {
    #[default]
    Program,
    Function,
    FunctionBlock,
}

/// IEC 61131-3 language identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum PouLanguage {
    Ld,
    Fbd,
    St,
    Sfc,
    Il,
    #[default]
    Unknown,
}

/// One Program Organization Unit (Program / Function / FunctionBlock).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Pou {
    pub name: String,
    pub kind: PouKind,
    pub language: PouLanguage,
    #[serde(default)]
    pub return_type: Option<String>,
    #[serde(default)]
    pub variables: Vec<Tag>,
    #[serde(default)]
    pub body: PouBody,
    #[serde(default)]
    pub span: Option<SourceSpan>,
}

impl Pou {
    /// Collect all tag reads and writes referenced inside this POU body.
    pub fn collect_tag_refs(&self) -> TagRefs {
        let mut refs = TagRefs::default();
        match &self.body {
            PouBody::Ladder(rungs) => {
                for rung in rungs {
                    rung.root.collect_tag_refs(&mut refs);
                }
            }
            PouBody::Fbd(graph) => {
                for node in &graph.nodes {
                    if let FbdNodeKind::VariableRead = node.kind {
                        refs.reads.insert(node.label.clone());
                    } else if let FbdNodeKind::VariableWrite = node.kind {
                        refs.writes.insert(node.label.clone());
                    }
                }
            }
            PouBody::Sfc(chart) => {
                for t in &chart.transitions {
                    if !t.condition.is_empty() && t.condition != "TRUE" && t.condition != "FALSE" {
                        collect_identifiers(&t.condition, &mut refs.reads);
                    }
                }
            }
            PouBody::StructuredText(src) | PouBody::InstructionList(src) => {
                collect_identifiers(src, &mut refs.reads);
            }
            PouBody::Empty => {}
        }
        refs
    }

    /// Collect names of POUs/FBs invoked by this POU body.
    pub fn collect_callees(&self) -> BTreeSet<String> {
        let mut callees = BTreeSet::new();
        match &self.body {
            PouBody::Ladder(rungs) => {
                for rung in rungs {
                    rung.root.collect_callees(&mut callees);
                }
            }
            PouBody::Fbd(graph) => {
                for node in &graph.nodes {
                    if matches!(node.kind, FbdNodeKind::Block) {
                        if let Some(t) = &node.type_name {
                            callees.insert(t.clone());
                        }
                    }
                }
            }
            PouBody::StructuredText(src) => {
                collect_call_names(src, &mut callees);
            }
            PouBody::Sfc(_) | PouBody::InstructionList(_) | PouBody::Empty => {}
        }
        callees
    }
}

/// Tag read/write reference sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagRefs {
    pub reads: BTreeSet<String>,
    pub writes: BTreeSet<String>,
}

impl TagRefs {
    pub fn all(&self) -> BTreeSet<String> {
        self.reads.union(&self.writes).cloned().collect()
    }
}

/// Executable body of a POU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum PouBody {
    Ladder(Vec<Rung>),
    Fbd(FbdGraph),
    Sfc(SfcChart),
    StructuredText(String),
    InstructionList(String),
    #[default]
    Empty,
}

/// Single Ladder Diagram rung.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rung {
    pub number: usize,
    #[serde(default)]
    pub comment: Option<String>,
    pub root: LdNode,
    #[serde(default)]
    pub raw_text: Option<String>,
}

impl Rung {
    /// Deterministic canonical ladder text suitable for clean Git diffs and compact AI context.
    pub fn to_canonical_text(&self) -> String {
        self.root.to_canonical_text()
    }
}

/// Contact polarity / edge mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContactKind {
    Normal,      // XIC
    Negated,     // XIO
    RisingEdge,  // XICP / |P|
    FallingEdge, // XICN / |N|
}

impl ContactKind {
    pub fn mnemonic(self) -> &'static str {
        match self {
            Self::Normal => "XIC",
            Self::Negated => "XIO",
            Self::RisingEdge => "XICP",
            Self::FallingEdge => "XICN",
        }
    }
}

/// Coil actuation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoilKind {
    Normal,  // OTE
    Negated, // OTN
    Set,     // OTL
    Reset,   // OTU
}

impl CoilKind {
    pub fn mnemonic(self) -> &'static str {
        match self {
            Self::Normal => "OTE",
            Self::Negated => "OTN",
            Self::Set => "OTL",
            Self::Reset => "OTU",
        }
    }
}

/// Function/FB pin binding inside an LD block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PinBinding {
    pub pin: String,
    pub operand: String,
}

/// Block name of the Rockwell Logix `ONS` one-shot instruction.
///
/// The L5X importer lowers `ONS(bit)` to an anonymous [`LdNode::Block`] with
/// this name and a single [`LOGIX_ONS_STORAGE_PIN`] input. `ONS` is an
/// edge detector on its **rung-condition-in**, not on its operand: it passes
/// power for exactly one scan when the power flow reaching it rises, and the
/// instruction itself writes the storage bit
/// (`out := rung_in AND NOT bit; bit := rung_in`). It is therefore never an
/// IEC rising-edge contact (`XICP(bit)`), which samples `bit` itself.
pub const LOGIX_ONS_BLOCK: &str = "ONS";

/// Input pin of a [`LOGIX_ONS_BLOCK`] block that binds its storage bit.
pub const LOGIX_ONS_STORAGE_PIN: &str = "STORAGE";

/// Storage bit of a Logix `ONS` block, given the block's `name` and `inputs`
/// (of an [`LdNode::Block`] or an `ExecOp::Call`).
///
/// `None` unless `name` is [`LOGIX_ONS_BLOCK`] (case-insensitive) with exactly
/// one non-empty [`LOGIX_ONS_STORAGE_PIN`] input.
pub fn logix_ons_storage<'a>(name: &str, inputs: &'a [PinBinding]) -> Option<&'a str> {
    if !name.trim().eq_ignore_ascii_case(LOGIX_ONS_BLOCK) {
        return None;
    }
    match inputs {
        [pin] if pin.pin.trim().eq_ignore_ascii_case(LOGIX_ONS_STORAGE_PIN) => {
            Some(pin.operand.trim()).filter(|bit| !bit.is_empty())
        }
        _ => None,
    }
}

/// Structured series/parallel tree representing a Ladder rung.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LdNode {
    Series {
        items: Vec<LdNode>,
    },
    Parallel {
        branches: Vec<LdNode>,
    },
    Contact {
        id: String,
        operand: String,
        contact_kind: ContactKind,
    },
    Coil {
        id: String,
        operand: String,
        coil_kind: CoilKind,
    },
    Block {
        id: String,
        name: String,
        #[serde(default)]
        instance: Option<String>,
        #[serde(default)]
        inputs: Vec<PinBinding>,
        #[serde(default)]
        outputs: Vec<PinBinding>,
    },
    Empty,
}

impl LdNode {
    pub fn to_canonical_text(&self) -> String {
        match self {
            Self::Series { items } => items
                .iter()
                .map(Self::to_canonical_text)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
            Self::Parallel { branches } => {
                let inner = branches
                    .iter()
                    .map(Self::to_canonical_text)
                    .collect::<Vec<_>>()
                    .join(" , ");
                format!("[{inner}]")
            }
            Self::Contact {
                operand,
                contact_kind,
                ..
            } => format!("{}({operand})", contact_kind.mnemonic()),
            Self::Coil {
                operand, coil_kind, ..
            } => format!("{}({operand})", coil_kind.mnemonic()),
            Self::Block {
                name,
                instance,
                inputs,
                outputs,
                ..
            } => {
                let mut args = Vec::new();
                if let Some(inst) = instance {
                    args.push(inst.clone());
                }
                for b in inputs {
                    args.push(format!("{}:={}", b.pin, b.operand));
                }
                for b in outputs {
                    args.push(format!("{}=>{}", b.pin, b.operand));
                }
                format!("{name}({})", args.join(", "))
            }
            Self::Empty => String::new(),
        }
    }

    pub fn collect_tag_refs(&self, refs: &mut TagRefs) {
        match self {
            Self::Series { items } => {
                for i in items {
                    i.collect_tag_refs(refs);
                }
            }
            Self::Parallel { branches } => {
                for b in branches {
                    b.collect_tag_refs(refs);
                }
            }
            Self::Contact { operand, .. } => {
                if let Some(base) = base_tag_name(operand) {
                    refs.reads.insert(base);
                }
            }
            Self::Coil { operand, .. } => {
                if let Some(base) = base_tag_name(operand) {
                    refs.writes.insert(base);
                }
            }
            Self::Block {
                instance,
                inputs,
                outputs,
                ..
            } => {
                if let Some(inst) = instance {
                    if let Some(base) = base_tag_name(inst) {
                        refs.reads.insert(base);
                    }
                }
                for pin in inputs {
                    if let Some(base) = base_tag_name(&pin.operand) {
                        refs.reads.insert(base);
                    }
                }
                for pin in outputs {
                    if let Some(base) = base_tag_name(&pin.operand) {
                        refs.writes.insert(base);
                    }
                }
            }
            Self::Empty => {}
        }
    }

    pub fn collect_callees(&self, callees: &mut BTreeSet<String>) {
        match self {
            Self::Series { items } => {
                for i in items {
                    i.collect_callees(callees);
                }
            }
            Self::Parallel { branches } => {
                for b in branches {
                    b.collect_callees(callees);
                }
            }
            Self::Block { name, .. } => {
                callees.insert(name.clone());
            }
            _ => {}
        }
    }

    pub fn collect_normal_coils(&self, out: &mut Vec<(String, String)>) {
        match self {
            Self::Series { items } => {
                for i in items {
                    i.collect_normal_coils(out);
                }
            }
            Self::Parallel { branches } => {
                for b in branches {
                    b.collect_normal_coils(out);
                }
            }
            Self::Coil {
                id,
                operand,
                coil_kind: CoilKind::Normal | CoilKind::Negated,
            } => {
                if let Some(base) = base_tag_name(operand) {
                    out.push((id.clone(), base));
                }
            }
            _ => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Series { items } => items.is_empty() || items.iter().all(Self::is_empty),
            Self::Parallel { branches } => {
                branches.is_empty() || branches.iter().all(Self::is_empty)
            }
            _ => false,
        }
    }
}

/// FBD node kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FbdNodeKind {
    Block,
    VariableRead,
    VariableWrite,
    Constant,
}

/// Function Block Diagram node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FbdNode {
    pub id: String,
    pub kind: FbdNodeKind,
    pub label: String,
    #[serde(default)]
    pub type_name: Option<String>,
}

/// Function Block Diagram directed signal edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FbdEdge {
    pub from_node: String,
    #[serde(default)]
    pub from_pin: Option<String>,
    pub to_node: String,
    #[serde(default)]
    pub to_pin: Option<String>,
}

/// Function Block Diagram graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
pub struct FbdGraph {
    #[serde(default)]
    pub nodes: Vec<FbdNode>,
    #[serde(default)]
    pub edges: Vec<FbdEdge>,
}

/// Sequential Function Chart step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SfcStep {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub initial: bool,
    #[serde(default)]
    pub actions: Vec<String>,
}

/// Sequential Function Chart transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SfcTransition {
    pub id: String,
    pub from_step: String,
    pub to_step: String,
    pub condition: String,
}

/// Sequential Function Chart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
pub struct SfcChart {
    #[serde(default)]
    pub steps: Vec<SfcStep>,
    #[serde(default)]
    pub transitions: Vec<SfcTransition>,
}

/// Extract the root tag identifier from operands like `Timer1.DN` or `Arr[0]`.
/// Returns `None` for numeric/boolean/time literals.
pub fn base_tag_name(operand: &str) -> Option<String> {
    let trimmed = operand.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    if matches!(upper.as_str(), "TRUE" | "FALSE" | "NULL")
        || upper.starts_with("T#")
        || upper.starts_with("TIME#")
        || upper.starts_with("16#")
        || upper.starts_with("2#")
    {
        return None;
    }
    let first = trimmed.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let name: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

pub(crate) const IEC_KEYWORDS: &[&str] = &[
    "PROGRAM",
    "END_PROGRAM",
    "FUNCTION",
    "END_FUNCTION",
    "FUNCTION_BLOCK",
    "END_FUNCTION_BLOCK",
    "VAR",
    "VAR_INPUT",
    "VAR_OUTPUT",
    "VAR_IN_OUT",
    "VAR_GLOBAL",
    "VAR_TEMP",
    "END_VAR",
    "IF",
    "THEN",
    "ELSIF",
    "ELSE",
    "END_IF",
    "CASE",
    "OF",
    "END_CASE",
    "FOR",
    "TO",
    "BY",
    "DO",
    "END_FOR",
    "WHILE",
    "END_WHILE",
    "REPEAT",
    "UNTIL",
    "END_REPEAT",
    "AND",
    "OR",
    "XOR",
    "NOT",
    "MOD",
    "TRUE",
    "FALSE",
    "RETURN",
    "EXIT",
    "BOOL",
    "BYTE",
    "WORD",
    "DWORD",
    "LWORD",
    "SINT",
    "INT",
    "DINT",
    "LINT",
    "USINT",
    "UINT",
    "UDINT",
    "ULINT",
    "REAL",
    "LREAL",
    "TIME",
    "STRING",
    "WSTRING",
    "ARRAY",
    "STRUCT",
    "END_STRUCT",
    "TYPE",
    "END_TYPE",
    "AT",
];

fn collect_identifiers(src: &str, out: &mut BTreeSet<String>) {
    let mut cur = String::new();
    for ch in src.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            let first = cur.chars().next().unwrap_or('0');
            if (first.is_ascii_alphabetic() || first == '_')
                && !IEC_KEYWORDS.contains(&cur.to_ascii_uppercase().as_str())
            {
                out.insert(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty() {
        let first = cur.chars().next().unwrap_or('0');
        if (first.is_ascii_alphabetic() || first == '_')
            && !IEC_KEYWORDS.contains(&cur.to_ascii_uppercase().as_str())
        {
            out.insert(cur);
        }
    }
}

fn collect_call_names(src: &str, out: &mut BTreeSet<String>) {
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let name = &src[start..i];
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len()
                && bytes[j] == b'('
                && !IEC_KEYWORDS.contains(&name.to_ascii_uppercase().as_str())
            {
                out.insert(name.to_string());
            }
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logix_ons_storage_needs_one_storage_pin() {
        let pin = |p: &str, o: &str| PinBinding {
            pin: p.into(),
            operand: o.into(),
        };
        assert_eq!(
            logix_ons_storage("ONS", &[pin("STORAGE", " Start_ONS ")]),
            Some("Start_ONS")
        );
        assert_eq!(logix_ons_storage("ons", &[pin("storage", "b")]), Some("b"));
        assert_eq!(logix_ons_storage("ONS", &[]), None);
        assert_eq!(logix_ons_storage("ONS", &[pin("STORAGE", " ")]), None);
        assert_eq!(logix_ons_storage("ONS", &[pin("IN0", "b")]), None);
        assert_eq!(
            logix_ons_storage("ONS", &[pin("STORAGE", "a"), pin("STORAGE", "b")]),
            None
        );
        assert_eq!(logix_ons_storage("R_TRIG", &[pin("STORAGE", "b")]), None);
    }

    #[test]
    fn rung_canonical_text_and_tag_refs() {
        let rung = Rung {
            number: 0,
            comment: Some("Motor seal-in".into()),
            raw_text: None,
            root: LdNode::Series {
                items: vec![
                    LdNode::Parallel {
                        branches: vec![
                            LdNode::Contact {
                                id: "c1".into(),
                                operand: "Start_PB".into(),
                                contact_kind: ContactKind::Normal,
                            },
                            LdNode::Contact {
                                id: "c2".into(),
                                operand: "Motor_Run".into(),
                                contact_kind: ContactKind::Normal,
                            },
                        ],
                    },
                    LdNode::Contact {
                        id: "c3".into(),
                        operand: "Stop_PB".into(),
                        contact_kind: ContactKind::Negated,
                    },
                    LdNode::Coil {
                        id: "q1".into(),
                        operand: "Motor_Run".into(),
                        coil_kind: CoilKind::Normal,
                    },
                ],
            },
        };
        assert_eq!(
            rung.to_canonical_text(),
            "[XIC(Start_PB) , XIC(Motor_Run)] XIO(Stop_PB) OTE(Motor_Run)"
        );
        let mut refs = TagRefs::default();
        rung.root.collect_tag_refs(&mut refs);
        assert!(refs.reads.contains("Start_PB"));
        assert!(refs.reads.contains("Stop_PB"));
        assert!(refs.reads.contains("Motor_Run"));
        assert!(refs.writes.contains("Motor_Run"));
    }

    #[test]
    fn base_tag_name_skips_literals() {
        assert_eq!(base_tag_name("Timer1.DN").as_deref(), Some("Timer1"));
        assert_eq!(base_tag_name("Arr[3]").as_deref(), Some("Arr"));
        assert_eq!(base_tag_name("123"), None);
        assert_eq!(base_tag_name("T#5s"), None);
        assert_eq!(base_tag_name("TRUE"), None);
    }
}
