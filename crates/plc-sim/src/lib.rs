//! Headless Boolean Ladder evaluator, multi-scan stimulus scenario runner,
//! deterministic IEC 61131-3 Structured Text exporter, and optional external
//! IronPLC CLI adapter.
//!
//! Never fakes readiness: [`probe_ironplc`] checks the real filesystem/PATH and
//! executes `--version` when present, and [`verify_st_with_ironplc`] reports
//! `available: false` instead of pretending a compiler check passed.

use plc_ir::{
    base_tag_name, CoilKind, ContactKind, ConversionWarning, DataTypeDef, LdNode, Pou, PouBody,
    PouKind, Project, Rung, Tag, VarScope,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Real availability report for optional external IronPLC toolchain (`ironplcc`/`ironplcvm`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IronPlcProbe {
    pub available: bool,
    pub compiler_path: Option<String>,
    pub compiler_version: Option<String>,
    pub vm_path: Option<String>,
    pub vm_version: Option<String>,
    pub detail: String,
}

fn find_binary(env_override: &str, name: &str) -> Option<PathBuf> {
    if let Ok(explicit) = env::var(env_override) {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn query_version(path: &PathBuf) -> Option<String> {
    let out = Command::new(path).arg("--version").output().ok()?;
    let txt = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if txt.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.is_empty() {
            None
        } else {
            Some(err)
        }
    } else {
        Some(txt)
    }
}

/// Probe host for real `ironplcc` and `ironplcvm` executables.
pub fn probe_ironplc() -> IronPlcProbe {
    let cc = find_binary("IRONPLCC_BIN", "ironplcc");
    let vm = find_binary("IRONPLCVM_BIN", "ironplcvm");
    let cc_ver = cc.as_ref().and_then(query_version);
    let vm_ver = vm.as_ref().and_then(query_version);
    let available = cc.is_some();
    let detail = if available && vm.is_some() {
        "ironplcc and ironplcvm detected".to_string()
    } else if available {
        "ironplcc detected; ironplcvm not found on PATH".to_string()
    } else {
        "ironplcc not installed (optional external adapter; install IronPLC v0.266.0+ or set IRONPLCC_BIN)".to_string()
    };
    IronPlcProbe {
        available,
        compiler_path: cc.map(|p| p.display().to_string()),
        compiler_version: cc_ver,
        vm_path: vm.map(|p| p.display().to_string()),
        vm_version: vm_ver,
        detail,
    }
}

/// Evaluate one Boolean Ladder rung for a single scan cycle.
///
/// Updates coil outputs in `state` in left-to-right rung order. Function blocks
/// pass through power flow without side effects in this lightweight evaluator;
/// use IronPLC VM for full IEC 61131-3 ST/timer/counter execution.
///
/// Edge contacts have no cross-scan memory here (`RisingEdge` behaves like
/// `XIC`, `FallingEdge` like `XIO`); use [`eval_rung_bool_with_edges`] for real
/// edge detection.
pub fn eval_rung_bool(rung: &Rung, state: &mut BTreeMap<String, bool>) -> bool {
    eval_node(&rung.root, true, state, None)
}

/// Evaluate one Boolean Ladder rung with real cross-scan edge memory.
///
/// `prev_tags` holds every tag value as it stood at the end of the previous
/// scan (missing tags count as `FALSE`). A `RisingEdge` contact passes power
/// only when its operand is `TRUE` now and was `FALSE` in `prev_tags`; a
/// `FallingEdge` contact only when it is `FALSE` now and was `TRUE` before.
pub fn eval_rung_bool_with_edges(
    rung: &Rung,
    state: &mut BTreeMap<String, bool>,
    prev_tags: &BTreeMap<String, bool>,
) -> bool {
    eval_node(&rung.root, true, state, Some(prev_tags))
}

fn eval_node(
    node: &LdNode,
    power_in: bool,
    state: &mut BTreeMap<String, bool>,
    prev: Option<&BTreeMap<String, bool>>,
) -> bool {
    match node {
        LdNode::Empty => power_in,
        LdNode::Series { items } => {
            let mut power = power_in;
            for item in items {
                power = eval_node(item, power, state, prev);
            }
            power
        }
        LdNode::Parallel { branches } => {
            if branches.is_empty() {
                return power_in;
            }
            let mut any_on = false;
            for br in branches {
                if eval_node(br, power_in, state, prev) {
                    any_on = true;
                }
            }
            any_on
        }
        LdNode::Contact {
            operand,
            contact_kind,
            ..
        } => {
            let val = *state.get(operand).unwrap_or(&false);
            let was = prev.map(|p| *p.get(operand).unwrap_or(&false));
            power_in
                && match (contact_kind, was) {
                    (ContactKind::Normal, _) => val,
                    (ContactKind::Negated, _) => !val,
                    (ContactKind::RisingEdge, Some(was)) => val && !was,
                    (ContactKind::FallingEdge, Some(was)) => !val && was,
                    // Legacy single-scan behaviour without edge memory.
                    (ContactKind::RisingEdge, None) => val,
                    (ContactKind::FallingEdge, None) => !val,
                }
        }
        LdNode::Coil {
            operand, coil_kind, ..
        } => {
            match coil_kind {
                CoilKind::Normal => {
                    state.insert(operand.clone(), power_in);
                }
                CoilKind::Negated => {
                    state.insert(operand.clone(), !power_in);
                }
                CoilKind::Set => {
                    if power_in {
                        state.insert(operand.clone(), true);
                    }
                }
                CoilKind::Reset => {
                    if power_in {
                        state.insert(operand.clone(), false);
                    }
                }
            }
            power_in
        }
        LdNode::Block { .. } => power_in,
    }
}

// ---------------------------------------------------------------------------
// Multi-scan stimulus scenarios
// ---------------------------------------------------------------------------

/// One scan cycle of a stimulus scenario.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanStep {
    /// Tag values written into the process image before this scan executes.
    /// Values persist into later scans until overwritten.
    #[serde(default)]
    pub inputs: BTreeMap<String, bool>,
    /// Tag values asserted after this scan has executed every rung.
    #[serde(default)]
    pub expect: BTreeMap<String, bool>,
}

/// Serializable multi-scan stimulus scenario for one Ladder POU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scenario {
    /// Name of the Ladder POU to execute.
    pub pou: String,
    /// Tag values before the first scan (also the edge memory for scan 1).
    #[serde(default)]
    pub initial: BTreeMap<String, bool>,
    /// Scan cycles in execution order.
    #[serde(default)]
    pub scans: Vec<ScanStep>,
}

impl Scenario {
    /// Parse a scenario from JSON text.
    pub fn from_json(input: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(input)
    }
}

/// One failed expectation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanMismatch {
    /// 1-based scan number.
    pub scan: usize,
    pub tag: String,
    pub expected: bool,
    /// Observed value (`false` when the tag was never written).
    pub actual: bool,
    /// Whether the tag existed in the process image at all.
    pub defined: bool,
}

/// Process image snapshot after one scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanTrace {
    /// 1-based scan number.
    pub scan: usize,
    pub inputs: BTreeMap<String, bool>,
    pub state: BTreeMap<String, bool>,
    pub passed: bool,
}

/// Outcome of [`run_ld_scenario`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioReport {
    pub pou: String,
    pub scan_count: usize,
    pub passed: bool,
    /// First failing 1-based scan number, if any.
    pub failed_scan: Option<usize>,
    pub mismatches: Vec<ScanMismatch>,
    pub traces: Vec<ScanTrace>,
    /// Non-fatal notes (unknown expectation tags, pass-through blocks, ...).
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Reasons a scenario cannot be executed at all.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScenarioError {
    #[error("POU '{0}' not found in project")]
    PouNotFound(String),
    #[error("POU '{pou}' has a {body} body; run_ld_scenario only simulates Ladder (LD) POUs")]
    NotLadder { pou: String, body: String },
}

fn body_kind_name(body: &PouBody) -> &'static str {
    match body {
        PouBody::Ladder(_) => "Ladder",
        PouBody::Fbd(_) => "FBD",
        PouBody::Sfc(_) => "SFC",
        PouBody::StructuredText(_) => "Structured Text",
        PouBody::InstructionList(_) => "Instruction List",
        PouBody::Empty => "empty",
    }
}

fn count_blocks(node: &LdNode) -> usize {
    match node {
        LdNode::Series { items } => items.iter().map(count_blocks).sum(),
        LdNode::Parallel { branches } => branches.iter().map(count_blocks).sum(),
        LdNode::Block { .. } => 1,
        _ => 0,
    }
}

/// Execute a multi-scan stimulus scenario against one Ladder POU.
///
/// Every scan: apply `inputs`, evaluate all rungs in order with real edge
/// memory ([`eval_rung_bool_with_edges`]), check `expect`, then snapshot the
/// process image as the edge memory for the next scan. All scans are executed
/// even after a failure so the trace stays complete.
pub fn run_ld_scenario(
    project: &Project,
    scenario: &Scenario,
) -> Result<ScenarioReport, ScenarioError> {
    let pou = project
        .pous
        .iter()
        .find(|p| p.name == scenario.pou)
        .ok_or_else(|| ScenarioError::PouNotFound(scenario.pou.clone()))?;
    let rungs = match &pou.body {
        PouBody::Ladder(rungs) => rungs,
        other => {
            return Err(ScenarioError::NotLadder {
                pou: pou.name.clone(),
                body: body_kind_name(other).to_string(),
            })
        }
    };

    let mut warnings = Vec::new();
    if scenario.scans.is_empty() {
        warnings.push("scenario has no scans; nothing was executed".to_string());
    }
    let blocks: usize = rungs.iter().map(|r| count_blocks(&r.root)).sum();
    if blocks > 0 {
        warnings.push(format!(
            "{blocks} function block(s) only pass power through in the Boolean evaluator; their outputs are not simulated"
        ));
    }
    let mut known = pou.collect_tag_refs().all();
    known.extend(scenario.initial.keys().filter_map(|k| base_tag_name(k)));
    for step in &scenario.scans {
        known.extend(step.inputs.keys().filter_map(|k| base_tag_name(k)));
    }
    let mut unknown = BTreeSet::new();
    for step in &scenario.scans {
        for tag in step.expect.keys() {
            let referenced = base_tag_name(tag).is_some_and(|b| known.contains(&b));
            if !referenced {
                unknown.insert(tag.clone());
            }
        }
    }
    for tag in unknown {
        warnings.push(format!(
            "expected tag '{tag}' is not referenced by POU '{}' nor set by the scenario",
            pou.name
        ));
    }

    let mut state = scenario.initial.clone();
    let mut prev = state.clone();
    let mut mismatches = Vec::new();
    let mut traces = Vec::with_capacity(scenario.scans.len());
    let mut failed_scan = None;
    for (idx, step) in scenario.scans.iter().enumerate() {
        let scan = idx + 1;
        for (tag, value) in &step.inputs {
            state.insert(tag.clone(), *value);
        }
        for rung in rungs {
            eval_rung_bool_with_edges(rung, &mut state, &prev);
        }
        let mut scan_ok = true;
        for (tag, expected) in &step.expect {
            let current = state.get(tag).copied();
            let actual = current.unwrap_or(false);
            if actual != *expected {
                scan_ok = false;
                mismatches.push(ScanMismatch {
                    scan,
                    tag: tag.clone(),
                    expected: *expected,
                    actual,
                    defined: current.is_some(),
                });
            }
        }
        if !scan_ok && failed_scan.is_none() {
            failed_scan = Some(scan);
        }
        traces.push(ScanTrace {
            scan,
            inputs: step.inputs.clone(),
            state: state.clone(),
            passed: scan_ok,
        });
        prev = state.clone();
    }

    Ok(ScenarioReport {
        pou: pou.name.clone(),
        scan_count: scenario.scans.len(),
        passed: mismatches.is_empty(),
        failed_scan,
        mismatches,
        traces,
        warnings,
    })
}

// ---------------------------------------------------------------------------
// IEC 61131-3 Structured Text export
// ---------------------------------------------------------------------------

/// Structured Text source plus every lossy-export warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StExport {
    pub source: String,
    pub warnings: Vec<ConversionWarning>,
}

/// Export a project as IEC 61131-3 Structured Text.
///
/// Convenience wrapper around [`export_project_st_with_warnings`]; unsupported
/// constructs still appear as `(* TODO: unsupported ... *)` comments in the text.
pub fn export_project_st(project: &Project) -> String {
    export_project_st_with_warnings(project).source
}

/// Export a project as IEC 61131-3 Structured Text and report lossy mappings.
///
/// * `TYPE` declarations, global tags (`VAR_GLOBAL` / `VAR_GLOBAL CONSTANT`) and
///   every POU with its variable sections are emitted in IR order.
/// * `StructuredText` bodies are copied verbatim.
/// * `Ladder` rungs are lowered deterministically: `Series` = `AND`,
///   `Parallel` = `OR`, `XIC`/`XIO` = operand / `NOT operand`, `OTE` is a
///   per-scan assignment (`Motor := ...;`), `OTN` assigns the negation, and
///   `OTL`/`OTU` become `IF cond THEN X := TRUE/FALSE; END_IF;`. Edge contacts
///   use generated `R_TRIG`/`F_TRIG` instances called at the start of the rung.
///   Rungs with several outputs latch intermediate power flow into generated
///   `BOOL` helpers so later writes inside the rung cannot change earlier
///   conditions (matching the left-to-right evaluator).
/// * LD function blocks, FBD, SFC and IL bodies cannot be lowered: they become
///   `(* TODO: unsupported ... *)` comments that keep the original content, and a
///   warning is recorded for each of them.
pub fn export_project_st_with_warnings(project: &Project) -> StExport {
    let mut out = String::new();
    let mut warnings = Vec::new();
    let _ = writeln!(out, "(* Generated by maiyulao-plc export_project_st *)");
    let _ = writeln!(out, "(* project: {} *)", comment_safe(&project.name));
    if !project.warnings.is_empty() {
        let _ = writeln!(
            out,
            "(* note: the source project carries {} import conversion warning(s); see the IR JSON *)",
            project.warnings.len()
        );
    }

    for dt in &project.data_types {
        out.push('\n');
        export_data_type(dt, &mut out, &mut warnings);
    }

    let globals: Vec<&Tag> = project
        .global_tags
        .iter()
        .filter(|t| t.scope != VarScope::Constant)
        .collect();
    let constants: Vec<&Tag> = project
        .global_tags
        .iter()
        .filter(|t| t.scope == VarScope::Constant)
        .collect();
    if !globals.is_empty() || !constants.is_empty() {
        out.push('\n');
    }
    write_var_section(
        &mut out,
        "VAR_GLOBAL",
        &globals,
        true,
        "global_tags",
        &mut warnings,
    );
    write_var_section(
        &mut out,
        "VAR_GLOBAL CONSTANT",
        &constants,
        true,
        "global_tags",
        &mut warnings,
    );

    let global_names: BTreeSet<String> = project
        .global_tags
        .iter()
        .map(|t| t.name.to_ascii_uppercase())
        .collect();
    for pou in &project.pous {
        out.push('\n');
        export_pou(pou, &global_names, &mut out, &mut warnings);
    }
    StExport {
        source: out,
        warnings,
    }
}

/// Neutralise comment delimiters so arbitrary text can live inside `(* ... *)`.
fn comment_safe(text: &str) -> String {
    text.replace("(*", "( *").replace("*)", "* )")
}

fn var_decl_line(
    tag: &Tag,
    keep_init: bool,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> String {
    let mut line = format!("    {}", tag.name);
    let mut notes = Vec::new();
    if let Some(addr) = tag.address.as_deref().map(str::trim) {
        if addr.starts_with('%') {
            line.push_str(" AT ");
            line.push_str(addr);
        } else if !addr.is_empty() {
            notes.push(format!("vendor address: {addr}"));
            warnings.push(ConversionWarning::warn(
                "ST_EXPORT_ADDRESS_NOT_IEC",
                format!("{path}/{}", tag.name),
                format!(
                    "address '{addr}' is not an IEC direct address (%I/%Q/%M); kept as a comment"
                ),
            ));
        }
    }
    let data_type = tag.data_type.trim();
    line.push_str(" : ");
    if data_type.is_empty() {
        line.push_str("BOOL");
        notes.push("TODO: data type missing in IR, defaulted to BOOL".to_string());
        warnings.push(ConversionWarning::warn(
            "ST_EXPORT_MISSING_TYPE",
            format!("{path}/{}", tag.name),
            "variable has no data type in the IR; exported as BOOL",
        ));
    } else {
        line.push_str(data_type);
    }
    if let Some(init) = tag.initial_value.as_deref().map(str::trim) {
        if !init.is_empty() {
            if keep_init {
                line.push_str(" := ");
                line.push_str(init);
            } else {
                notes.push(format!("initial value dropped: {init}"));
                warnings.push(ConversionWarning::warn(
                    "ST_EXPORT_INIT_DROPPED",
                    format!("{path}/{}", tag.name),
                    format!(
                        "initial value '{init}' is not allowed in this variable section; kept as a comment"
                    ),
                ));
            }
        }
    }
    line.push(';');
    if let Some(comment) = &tag.comment {
        notes.insert(0, comment.clone());
    }
    if !notes.is_empty() {
        let _ = write!(line, " (* {} *)", comment_safe(&notes.join("; ")));
    }
    line
}

fn write_var_section(
    out: &mut String,
    header: &str,
    tags: &[&Tag],
    keep_init: bool,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) {
    if tags.is_empty() {
        return;
    }
    let _ = writeln!(out, "{header}");
    for tag in tags {
        let _ = writeln!(out, "{}", var_decl_line(tag, keep_init, path, warnings));
    }
    let _ = writeln!(out, "END_VAR");
}

fn export_data_type(dt: &DataTypeDef, out: &mut String, warnings: &mut Vec<ConversionWarning>) {
    let path = format!("data_types/{}", dt.name);
    if let Some(comment) = &dt.comment {
        let _ = writeln!(out, "(* {} *)", comment_safe(comment));
    }
    let base = dt.base_type.trim();
    match base.to_ascii_uppercase().as_str() {
        kw @ ("STRUCT" | "UNION") => {
            if kw == "UNION" {
                warnings.push(ConversionWarning::info(
                    "ST_EXPORT_UNION_EXTENSION",
                    path.clone(),
                    "UNION is a vendor extension (CODESYS/TwinCAT), not IEC 61131-3",
                ));
            }
            let _ = writeln!(out, "TYPE {} :", dt.name);
            let _ = writeln!(out, "{kw}");
            for field in &dt.fields {
                let _ = writeln!(out, "{}", var_decl_line(field, true, &path, warnings));
            }
            let _ = writeln!(out, "END_{kw};");
            let _ = writeln!(out, "END_TYPE");
        }
        "ENUM" if !dt.fields.is_empty() => {
            let members = dt
                .fields
                .iter()
                .map(|f| match f.initial_value.as_deref().map(str::trim) {
                    Some(v) if !v.is_empty() => format!("{} := {v}", f.name),
                    _ => f.name.clone(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            let underlying = dt
                .fields
                .first()
                .map(|f| f.data_type.trim())
                .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("INT"));
            match underlying {
                Some(t) => {
                    let _ = writeln!(out, "TYPE {} : {t} ({members}); END_TYPE", dt.name);
                }
                None => {
                    let _ = writeln!(out, "TYPE {} : ({members}); END_TYPE", dt.name);
                }
            }
        }
        _ if dt.fields.is_empty() && !base.is_empty() && !base.eq_ignore_ascii_case("ENUM") => {
            let _ = writeln!(out, "TYPE {} : {base}; END_TYPE", dt.name);
        }
        _ => {
            let fields = dt
                .fields
                .iter()
                .map(|f| format!("{} : {}", f.name, f.data_type))
                .collect::<Vec<_>>()
                .join("; ");
            let _ = writeln!(
                out,
                "(* TODO: unsupported data type '{}' (base '{}', fields: {}) not exported *)",
                comment_safe(&dt.name),
                comment_safe(base),
                comment_safe(&fields)
            );
            warnings.push(ConversionWarning::warn(
                "ST_EXPORT_UNSUPPORTED_TYPE",
                path,
                format!(
                    "data type with base '{base}' and {} field(s) cannot be expressed in ST",
                    dt.fields.len()
                ),
            ));
        }
    }
}

/// Variable section for a POU-level scope: (order, header, initial values allowed).
fn scope_section(scope: VarScope) -> (u8, &'static str, bool) {
    match scope {
        VarScope::Input => (0, "VAR_INPUT", true),
        VarScope::Output => (1, "VAR_OUTPUT", true),
        VarScope::InOut => (2, "VAR_IN_OUT", false),
        VarScope::Global | VarScope::External => (3, "VAR_EXTERNAL", false),
        VarScope::Local => (4, "VAR", true),
        VarScope::Constant => (5, "VAR CONSTANT", true),
        VarScope::Temp => (6, "VAR_TEMP", true),
    }
}

fn export_pou(
    pou: &Pou,
    global_names: &BTreeSet<String>,
    out: &mut String,
    warnings: &mut Vec<ConversionWarning>,
) {
    let path = format!("pous/{}", pou.name);
    let return_type = pou
        .return_type
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let (open, close) = match pou.kind {
        PouKind::Program => (format!("PROGRAM {}", pou.name), "END_PROGRAM"),
        PouKind::FunctionBlock => (format!("FUNCTION_BLOCK {}", pou.name), "END_FUNCTION_BLOCK"),
        PouKind::Function => match return_type {
            Some(rt) => (format!("FUNCTION {} : {rt}", pou.name), "END_FUNCTION"),
            None => (format!("FUNCTION {}", pou.name), "END_FUNCTION"),
        },
    };
    if pou.kind != PouKind::Function {
        if let Some(rt) = return_type {
            warnings.push(ConversionWarning::warn(
                "ST_EXPORT_RETURN_TYPE_IGNORED",
                path.clone(),
                format!("return type '{rt}' is only meaningful on a FUNCTION; not exported"),
            ));
        }
    }

    let mut used: BTreeSet<String> = global_names.clone();
    used.extend(pou.variables.iter().map(|v| v.name.to_ascii_uppercase()));
    let mut helpers = HelperVars {
        used,
        decls: Vec::new(),
        stable: BTreeSet::new(),
    };
    let body = export_body(pou, &path, &mut helpers, warnings);

    let _ = writeln!(out, "{open}");
    for rank in 0..7u8 {
        let tags: Vec<&Tag> = pou
            .variables
            .iter()
            .filter(|t| scope_section(t.scope).0 == rank)
            .collect();
        if let Some(first) = tags.first() {
            let (_, header, keep_init) = scope_section(first.scope);
            write_var_section(out, header, &tags, keep_init, &path, warnings);
        }
    }
    if !helpers.decls.is_empty() {
        let _ = writeln!(out, "VAR (* generated by maiyulao-plc LD lowering *)");
        for (name, ty) in &helpers.decls {
            let _ = writeln!(out, "    {name} : {ty};");
        }
        let _ = writeln!(out, "END_VAR");
    }
    out.push_str(&body);
    if !body.is_empty() && !body.ends_with('\n') {
        out.push('\n');
    }
    let _ = writeln!(out, "{close}");
}

fn export_body(
    pou: &Pou,
    path: &str,
    helpers: &mut HelperVars,
    warnings: &mut Vec<ConversionWarning>,
) -> String {
    let mut body = String::new();
    match &pou.body {
        PouBody::StructuredText(src) => body.push_str(src),
        PouBody::Ladder(rungs) => {
            let in_function = pou.kind == PouKind::Function;
            for (ri, rung) in rungs.iter().enumerate() {
                let lines = lower_rung(ri, rung, path, in_function, helpers, warnings);
                for line in lines {
                    for sub in line.lines() {
                        let _ = writeln!(body, "    {sub}");
                    }
                }
            }
        }
        PouBody::Fbd(graph) => {
            let _ = writeln!(
                body,
                "    (* TODO: unsupported FBD body in POU '{}' was not lowered to ST ({} nodes, {} edges).",
                comment_safe(&pou.name),
                graph.nodes.len(),
                graph.edges.len()
            );
            for node in &graph.nodes {
                let type_name = node.type_name.as_deref().unwrap_or("-");
                let _ = writeln!(
                    body,
                    "       node {} [{:?}] label={} type={}",
                    comment_safe(&node.id),
                    node.kind,
                    comment_safe(&node.label),
                    comment_safe(type_name)
                );
            }
            for edge in &graph.edges {
                let from_pin = edge.from_pin.as_deref().unwrap_or("OUT");
                let to_pin = edge.to_pin.as_deref().unwrap_or("IN");
                let _ = writeln!(
                    body,
                    "       edge {}.{} -> {}.{}",
                    comment_safe(&edge.from_node),
                    comment_safe(from_pin),
                    comment_safe(&edge.to_node),
                    comment_safe(to_pin)
                );
            }
            let _ = writeln!(body, "    *)");
            warnings.push(ConversionWarning::warn(
                "ST_EXPORT_UNSUPPORTED_FBD",
                path,
                format!(
                    "FBD body ({} nodes, {} edges) cannot be lowered to ST; emitted as TODO comment",
                    graph.nodes.len(),
                    graph.edges.len()
                ),
            ));
        }
        PouBody::Sfc(chart) => {
            let _ = writeln!(
                body,
                "    (* TODO: unsupported SFC body in POU '{}' was not lowered to ST ({} steps, {} transitions).",
                comment_safe(&pou.name),
                chart.steps.len(),
                chart.transitions.len()
            );
            for step in &chart.steps {
                let _ = writeln!(
                    body,
                    "       step {}{} actions: [{}]",
                    comment_safe(&step.name),
                    if step.initial { " (initial)" } else { "" },
                    comment_safe(&step.actions.join(", "))
                );
            }
            for t in &chart.transitions {
                let _ = writeln!(
                    body,
                    "       transition {}: {} -> {} WHEN {}",
                    comment_safe(&t.id),
                    comment_safe(&t.from_step),
                    comment_safe(&t.to_step),
                    comment_safe(&t.condition)
                );
            }
            let _ = writeln!(body, "    *)");
            warnings.push(ConversionWarning::warn(
                "ST_EXPORT_UNSUPPORTED_SFC",
                path,
                format!(
                    "SFC body ({} steps, {} transitions) cannot be lowered to ST; emitted as TODO comment",
                    chart.steps.len(),
                    chart.transitions.len()
                ),
            ));
        }
        PouBody::InstructionList(src) => {
            let _ = writeln!(
                body,
                "    (* TODO: unsupported IL body in POU '{}' was not translated to ST; original IL follows:",
                comment_safe(&pou.name)
            );
            for line in src.lines() {
                let _ = writeln!(body, "       {}", comment_safe(line));
            }
            let _ = writeln!(body, "    *)");
            warnings.push(ConversionWarning::warn(
                "ST_EXPORT_UNSUPPORTED_IL",
                path,
                "IL body cannot be translated to ST; original source kept inside a TODO comment",
            ));
        }
        PouBody::Empty => {
            let _ = writeln!(body, "    (* empty body *)");
        }
    }
    body
}

/// Generated helper variables (edge instances, latched power-flow temporaries).
struct HelperVars {
    /// Upper-cased identifiers already taken in this POU scope.
    used: BTreeSet<String>,
    decls: Vec<(String, &'static str)>,
    /// Expressions whose value cannot change within the rung once computed.
    stable: BTreeSet<String>,
}

impl HelperVars {
    fn alloc(&mut self, base: String, ty: &'static str) -> String {
        let mut name = base.clone();
        let mut n = 1;
        while self.used.contains(&name.to_ascii_uppercase()) {
            name = format!("{base}_{n}");
            n += 1;
        }
        self.used.insert(name.to_ascii_uppercase());
        self.decls.push((name.clone(), ty));
        name
    }
}

/// Boolean power-flow expression built while lowering a rung.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BExpr {
    Const(bool),
    Var(String),
    Not(Box<BExpr>),
    And(Vec<BExpr>),
    Or(Vec<BExpr>),
}

impl BExpr {
    fn and(a: BExpr, b: BExpr) -> BExpr {
        match (a, b) {
            (BExpr::Const(true), x) | (x, BExpr::Const(true)) => x,
            (BExpr::And(mut xs), BExpr::And(ys)) => {
                xs.extend(ys);
                BExpr::And(xs)
            }
            (BExpr::And(mut xs), y) => {
                xs.push(y);
                BExpr::And(xs)
            }
            (x, BExpr::And(ys)) => {
                let mut v = vec![x];
                v.extend(ys);
                BExpr::And(v)
            }
            (x, y) => BExpr::And(vec![x, y]),
        }
    }

    fn or_all(items: Vec<BExpr>) -> BExpr {
        let mut flat = Vec::new();
        for item in items {
            match item {
                BExpr::Const(true) => return BExpr::Const(true),
                BExpr::Or(xs) => flat.extend(xs),
                other => flat.push(other),
            }
        }
        match flat.len() {
            0 => BExpr::Const(false),
            1 => flat.pop().unwrap_or(BExpr::Const(false)),
            _ => BExpr::Or(flat),
        }
    }

    fn negate(self) -> BExpr {
        match self {
            BExpr::Const(b) => BExpr::Const(!b),
            BExpr::Not(inner) => *inner,
            other => BExpr::Not(Box::new(other)),
        }
    }

    fn render(&self) -> String {
        match self {
            BExpr::Const(true) => "TRUE".to_string(),
            BExpr::Const(false) => "FALSE".to_string(),
            BExpr::Var(v) => v.clone(),
            BExpr::Not(inner) => match inner.as_ref() {
                BExpr::Var(_) | BExpr::Const(_) => format!("NOT {}", inner.render()),
                _ => format!("NOT ({})", inner.render()),
            },
            BExpr::And(xs) => xs
                .iter()
                .map(|x| match x {
                    BExpr::Or(_) => format!("({})", x.render()),
                    _ => x.render(),
                })
                .collect::<Vec<_>>()
                .join(" AND "),
            BExpr::Or(xs) => xs
                .iter()
                .map(BExpr::render)
                .collect::<Vec<_>>()
                .join(" OR "),
        }
    }
}

/// Coils, the only nodes that write state in the lowered ST (blocks are TODO comments).
fn count_effects(node: &LdNode) -> usize {
    match node {
        LdNode::Series { items } => items.iter().map(count_effects).sum(),
        LdNode::Parallel { branches } => branches.iter().map(count_effects).sum(),
        LdNode::Coil { .. } => 1,
        LdNode::Contact { .. } | LdNode::Block { .. } | LdNode::Empty => 0,
    }
}

struct RungCtx<'a> {
    ri: usize,
    /// Latch intermediate power flow into helpers (rung has several outputs).
    multi: bool,
    in_function: bool,
    path: &'a str,
    pre: Vec<String>,
    stmts: Vec<String>,
    temp_counter: usize,
    edge_counter: usize,
    helpers: &'a mut HelperVars,
    warnings: &'a mut Vec<ConversionWarning>,
}

impl RungCtx<'_> {
    fn materialize(&mut self, expr: BExpr) -> BExpr {
        if !self.multi {
            return expr;
        }
        match expr {
            BExpr::Const(_) => expr,
            BExpr::Var(ref v) if self.helpers.stable.contains(v) => expr,
            other => {
                let name = self
                    .helpers
                    .alloc(format!("mlp_r{}_p{}", self.ri, self.temp_counter), "BOOL");
                self.temp_counter += 1;
                self.stmts.push(format!("{name} := {};", other.render()));
                self.helpers.stable.insert(name.clone());
                BExpr::Var(name)
            }
        }
    }

    fn edge_term(&mut self, id: &str, operand: &str, rising: bool) -> BExpr {
        let (fb, tag) = if rising {
            ("R_TRIG", "rt")
        } else {
            ("F_TRIG", "ft")
        };
        let inst = self
            .helpers
            .alloc(format!("mlp_r{}_{tag}{}", self.ri, self.edge_counter), fb);
        self.edge_counter += 1;
        self.pre.push(format!(
            "{inst}(CLK := {operand}); (* edge memory for contact {} *)",
            comment_safe(id)
        ));
        if self.in_function {
            self.warnings.push(ConversionWarning::warn(
                "ST_EXPORT_EDGE_IN_FUNCTION",
                format!("{}/contacts/{id}", self.path),
                format!(
                    "edge contact on '{operand}' needs a persistent {fb} instance, which a FUNCTION cannot keep between calls"
                ),
            ));
        }
        let q = format!("{inst}.Q");
        self.helpers.stable.insert(q.clone());
        BExpr::Var(q)
    }

    fn lower(&mut self, node: &LdNode, power: BExpr) -> BExpr {
        match node {
            LdNode::Empty => power,
            LdNode::Series { items } => {
                let mut p = power;
                for item in items {
                    p = self.lower(item, p);
                }
                p
            }
            LdNode::Parallel { branches } => {
                if branches.is_empty() {
                    return power;
                }
                let any_effect = branches.iter().any(|b| count_effects(b) > 0);
                let entry = if any_effect {
                    self.materialize(power)
                } else {
                    power
                };
                let mut pure_terms = Vec::new();
                let mut effect_terms = Vec::new();
                for br in branches {
                    if count_effects(br) > 0 {
                        let r = self.lower(br, entry.clone());
                        effect_terms.push(self.materialize(r));
                    } else {
                        let r = self.lower(br, BExpr::Const(true));
                        // Latch now so writes in later sibling branches cannot alter it.
                        let r = if any_effect { self.materialize(r) } else { r };
                        pure_terms.push(r);
                    }
                }
                let mut terms = Vec::new();
                if !pure_terms.is_empty() {
                    terms.push(BExpr::and(entry, BExpr::or_all(pure_terms)));
                }
                terms.extend(effect_terms);
                BExpr::or_all(terms)
            }
            LdNode::Contact {
                id,
                operand,
                contact_kind,
            } => {
                let term = match contact_kind {
                    ContactKind::Normal => BExpr::Var(operand.clone()),
                    ContactKind::Negated => BExpr::Var(operand.clone()).negate(),
                    ContactKind::RisingEdge => self.edge_term(id, operand, true),
                    ContactKind::FallingEdge => self.edge_term(id, operand, false),
                };
                BExpr::and(power, term)
            }
            LdNode::Coil {
                operand, coil_kind, ..
            } => {
                let p = self.materialize(power);
                let stmt = match coil_kind {
                    CoilKind::Normal => format!("{operand} := {};", p.render()),
                    CoilKind::Negated => format!("{operand} := {};", p.clone().negate().render()),
                    CoilKind::Set | CoilKind::Reset => {
                        let value = if *coil_kind == CoilKind::Set {
                            "TRUE"
                        } else {
                            "FALSE"
                        };
                        if p == BExpr::Const(true) {
                            format!("{operand} := {value};")
                        } else {
                            format!("IF {} THEN\n    {operand} := {value};\nEND_IF;", p.render())
                        }
                    }
                };
                self.stmts.push(stmt);
                p
            }
            LdNode::Block { id, .. } => {
                self.stmts.push(format!(
                    "(* TODO: unsupported LD function block (id {}) not lowered to ST: {} *)",
                    comment_safe(id),
                    comment_safe(&node.to_canonical_text())
                ));
                self.warnings.push(ConversionWarning::warn(
                    "ST_EXPORT_UNSUPPORTED_LD_BLOCK",
                    format!("{}/blocks/{id}", self.path),
                    format!(
                        "LD block '{}' cannot be lowered to ST; power flow passes through and its outputs are not driven",
                        node.to_canonical_text()
                    ),
                ));
                power
            }
        }
    }
}

fn lower_rung(
    ri: usize,
    rung: &Rung,
    path: &str,
    in_function: bool,
    helpers: &mut HelperVars,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<String> {
    let mut lines = Vec::new();
    match &rung.comment {
        Some(c) => lines.push(format!("(* Rung {}: {} *)", rung.number, comment_safe(c))),
        None => lines.push(format!("(* Rung {} *)", rung.number)),
    }
    let canonical = rung.to_canonical_text();
    if !canonical.is_empty() {
        lines.push(format!("(* LD: {} *)", comment_safe(&canonical)));
    }
    if let Some(raw) = rung.raw_text.as_deref().map(str::trim) {
        if !raw.is_empty() && raw != canonical {
            lines.push(format!("(* source: {} *)", comment_safe(raw)));
        }
    }
    if rung.root.is_empty() {
        lines.push("(* empty rung *)".to_string());
        return lines;
    }
    let effects = count_effects(&rung.root);
    let rung_path = format!("{path}/rungs/{}", rung.number);
    let mut cx = RungCtx {
        ri,
        multi: effects >= 2,
        in_function,
        path: &rung_path,
        pre: Vec::new(),
        stmts: Vec::new(),
        temp_counter: 0,
        edge_counter: 0,
        helpers: &mut *helpers,
        warnings: &mut *warnings,
    };
    let _ = cx.lower(&rung.root, BExpr::Const(true));
    let RungCtx { pre, stmts, .. } = cx;
    if effects == 0 && count_blocks(&rung.root) == 0 {
        lines.push("(* rung drives no output; nothing to assign *)".to_string());
        warnings.push(ConversionWarning::info(
            "ST_EXPORT_RUNG_NO_OUTPUT",
            rung_path.clone(),
            "rung has no coil or block; no ST statement emitted",
        ));
    }
    lines.extend(pre);
    lines.extend(stmts);
    lines
}

// ---------------------------------------------------------------------------
// Real IronPLC compile check
// ---------------------------------------------------------------------------

/// Result of checking Structured Text with a real local `ironplcc check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IronPlcVerifyResult {
    /// Whether `ironplcc` was found; `false` means nothing was verified.
    pub available: bool,
    /// `Some(true/false)` only when `ironplcc check` really ran.
    pub passed: Option<bool>,
    pub exit_code: Option<i32>,
    pub compiler_path: Option<String>,
    pub compiler_version: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub detail: String,
}

/// Check Structured Text with the real IronPLC compiler (`ironplcc check <file>.st`).
///
/// Calls [`probe_ironplc`] first. When the compiler is absent the result is
/// `available: false, passed: None`: this function never reports success it
/// did not observe.
pub fn verify_st_with_ironplc(st_source: &str) -> IronPlcVerifyResult {
    verify_st_with_probe(st_source, probe_ironplc())
}

fn verify_st_with_probe(st_source: &str, probe: IronPlcProbe) -> IronPlcVerifyResult {
    let mut result = IronPlcVerifyResult {
        available: probe.available,
        passed: None,
        exit_code: None,
        compiler_path: probe.compiler_path.clone(),
        compiler_version: probe.compiler_version.clone(),
        stdout: String::new(),
        stderr: String::new(),
        detail: probe.detail.clone(),
    };
    let compiler = match (probe.available, probe.compiler_path.as_deref()) {
        (true, Some(p)) => PathBuf::from(p),
        _ => {
            result.available = false;
            result.detail = format!(
                "IronPLC compiler unavailable; ST was NOT verified: {}",
                probe.detail
            );
            return result;
        }
    };
    let file = match TempStFile::create(st_source) {
        Ok(f) => f,
        Err(e) => {
            result.detail = format!("failed to write temporary .st file: {e}");
            return result;
        }
    };
    match Command::new(&compiler)
        .arg("check")
        .arg(&file.path)
        .output()
    {
        Ok(out) => {
            result.exit_code = out.status.code();
            result.passed = Some(out.status.success());
            result.stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            result.stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            result.detail = format!("ran `{} check {}`", compiler.display(), file.path.display());
        }
        Err(e) => {
            result.detail = format!("failed to execute {}: {e}", compiler.display());
        }
    }
    result
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Temporary `.st` file removed on drop.
struct TempStFile {
    path: PathBuf,
}

impl TempStFile {
    fn create(contents: &str) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "maiyulao-plc-{}-{nanos}-{seq}.st",
            std::process::id()
        ));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let guard = TempStFile { path };
        f.write_all(contents.as_bytes())?;
        f.flush()?;
        Ok(guard)
    }
}

impl Drop for TempStFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plc_ir::{
        FbdEdge, FbdGraph, FbdNode, FbdNodeKind, PinBinding, PouLanguage, SfcChart, SfcStep,
        SfcTransition, SourceFormat,
    };

    fn contact(id: &str, operand: &str, kind: ContactKind) -> LdNode {
        LdNode::Contact {
            id: id.into(),
            operand: operand.into(),
            contact_kind: kind,
        }
    }

    fn coil(id: &str, operand: &str, kind: CoilKind) -> LdNode {
        LdNode::Coil {
            id: id.into(),
            operand: operand.into(),
            coil_kind: kind,
        }
    }

    fn rung(number: usize, items: Vec<LdNode>) -> Rung {
        Rung {
            number,
            comment: None,
            raw_text: None,
            root: LdNode::Series { items },
        }
    }

    fn bool_tag(name: &str, scope: VarScope) -> Tag {
        Tag {
            name: name.into(),
            data_type: "BOOL".into(),
            scope,
            address: None,
            initial_value: None,
            comment: None,
        }
    }

    fn pou(name: &str, language: PouLanguage, body: PouBody) -> Pou {
        Pou {
            name: name.into(),
            kind: PouKind::Program,
            language,
            return_type: None,
            variables: Vec::new(),
            body,
            span: None,
        }
    }

    fn ld_project(rungs: Vec<Rung>) -> Project {
        let mut p = Project::new("Demo", SourceFormat::IrJson);
        p.pous
            .push(pou("Main", PouLanguage::Ld, PouBody::Ladder(rungs)));
        p
    }

    fn seal_in_rung() -> Rung {
        rung(
            0,
            vec![
                LdNode::Parallel {
                    branches: vec![
                        contact("c1", "Start", ContactKind::Normal),
                        contact("c2", "Motor", ContactKind::Normal),
                    ],
                },
                contact("c3", "Stop", ContactKind::Negated),
                coil("q1", "Motor", CoilKind::Normal),
            ],
        )
    }

    fn step(inputs: &[(&str, bool)], expect: &[(&str, bool)]) -> ScanStep {
        ScanStep {
            inputs: inputs.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            expect: expect.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }

    #[test]
    fn seal_in_rung_latches_and_breaks() {
        let rung = seal_in_rung();
        let mut s = BTreeMap::new();
        // Scan 1: Start pressed -> Motor ON
        s.insert("Start".into(), true);
        s.insert("Stop".into(), false);
        eval_rung_bool(&rung, &mut s);
        assert_eq!(s.get("Motor"), Some(&true));

        // Scan 2: Start released -> sealed in via Motor
        s.insert("Start".into(), false);
        eval_rung_bool(&rung, &mut s);
        assert_eq!(s.get("Motor"), Some(&true));

        // Scan 3: Stop pressed -> Motor OFF
        s.insert("Stop".into(), true);
        eval_rung_bool(&rung, &mut s);
        assert_eq!(s.get("Motor"), Some(&false));
    }

    #[test]
    fn legacy_eval_keeps_level_semantics_for_edge_contacts() {
        let r = rung(
            0,
            vec![
                contact("c1", "Btn", ContactKind::RisingEdge),
                coil("q1", "Pulse", CoilKind::Normal),
            ],
        );
        let mut s = BTreeMap::from([("Btn".to_string(), true)]);
        eval_rung_bool(&r, &mut s);
        eval_rung_bool(&r, &mut s);
        assert_eq!(s.get("Pulse"), Some(&true));
    }

    #[test]
    fn export_seal_in_rung_as_per_scan_assignment() {
        let mut project = ld_project(vec![seal_in_rung()]);
        project.global_tags = vec![
            bool_tag("Start", VarScope::Global),
            bool_tag("Stop", VarScope::Global),
            bool_tag("Motor", VarScope::Global),
        ];
        let export = export_project_st_with_warnings(&project);
        let st = &export.source;
        assert!(st.contains("VAR_GLOBAL\n    Start : BOOL;\n"), "{st}");
        assert!(st.contains("PROGRAM Main\n"), "{st}");
        assert!(
            st.contains("    Motor := (Start OR Motor) AND NOT Stop;\n"),
            "{st}"
        );
        assert!(st.contains("(* LD: [XIC(Start) , XIC(Motor)] XIO(Stop) OTE(Motor) *)"));
        assert!(st.trim_end().ends_with("END_PROGRAM"), "{st}");
        assert!(export.warnings.is_empty(), "{:?}", export.warnings);
        assert_eq!(export_project_st(&project), export.source);
    }

    #[test]
    fn export_set_reset_as_if_blocks() {
        let project = ld_project(vec![
            rung(
                0,
                vec![
                    contact("c1", "Start", ContactKind::Normal),
                    coil("q1", "Motor", CoilKind::Set),
                ],
            ),
            rung(
                1,
                vec![
                    contact("c2", "Stop", ContactKind::Normal),
                    contact("c3", "Ready", ContactKind::Negated),
                    coil("q2", "Motor", CoilKind::Reset),
                ],
            ),
            rung(2, vec![coil("q3", "Lamp", CoilKind::Set)]),
        ]);
        let export = export_project_st_with_warnings(&project);
        let st = &export.source;
        assert!(
            st.contains("    IF Start THEN\n        Motor := TRUE;\n    END_IF;\n"),
            "{st}"
        );
        assert!(
            st.contains("    IF Stop AND NOT Ready THEN\n        Motor := FALSE;\n    END_IF;\n"),
            "{st}"
        );
        assert!(st.contains("    Lamp := TRUE;\n"), "{st}");
        assert!(export.warnings.is_empty());
    }

    #[test]
    fn export_multi_output_rung_latches_power_flow() {
        let project = ld_project(vec![rung(
            0,
            vec![
                contact("c1", "A", ContactKind::Normal),
                LdNode::Parallel {
                    branches: vec![
                        coil("q1", "A", CoilKind::Reset),
                        coil("q2", "Z", CoilKind::Normal),
                    ],
                },
            ],
        )]);
        let st = export_project_st(&project);
        assert!(st.contains("    mlp_r0_p0 : BOOL;\n"), "{st}");
        assert!(st.contains("    mlp_r0_p0 := A;\n"), "{st}");
        assert!(
            st.contains("    IF mlp_r0_p0 THEN\n        A := FALSE;\n    END_IF;\n"),
            "{st}"
        );
        assert!(st.contains("    Z := mlp_r0_p0;\n"), "{st}");
    }

    #[test]
    fn export_edge_contact_uses_trigger_instance() {
        let project = ld_project(vec![rung(
            0,
            vec![
                contact("c1", "Btn", ContactKind::RisingEdge),
                contact("c2", "Off", ContactKind::FallingEdge),
                coil("q1", "Pulse", CoilKind::Normal),
            ],
        )]);
        let st = export_project_st(&project);
        assert!(st.contains("    mlp_r0_rt0 : R_TRIG;\n"), "{st}");
        assert!(st.contains("    mlp_r0_ft1 : F_TRIG;\n"), "{st}");
        assert!(st.contains("mlp_r0_rt0(CLK := Btn);"), "{st}");
        assert!(
            st.contains("    Pulse := mlp_r0_rt0.Q AND mlp_r0_ft1.Q;\n"),
            "{st}"
        );
    }

    #[test]
    fn export_keeps_structured_text_verbatim() {
        let mut project = Project::new("Demo", SourceFormat::IrJson);
        let body = "IF Run THEN\n    Counter := Counter + 1;\nEND_IF;";
        let mut p = pou(
            "Count",
            PouLanguage::St,
            PouBody::StructuredText(body.into()),
        );
        p.variables = vec![
            bool_tag("Run", VarScope::Input),
            Tag {
                name: "Counter".into(),
                data_type: "INT".into(),
                scope: VarScope::Local,
                address: None,
                initial_value: Some("0".into()),
                comment: Some("pulses".into()),
            },
        ];
        project.pous.push(p);
        let st = export_project_st(&project);
        assert!(st.contains(body), "{st}");
        assert!(st.contains("VAR_INPUT\n    Run : BOOL;\nEND_VAR\n"), "{st}");
        assert!(
            st.contains("VAR\n    Counter : INT := 0; (* pulses *)\nEND_VAR\n"),
            "{st}"
        );
    }

    #[test]
    fn export_reports_unsupported_bodies_without_dropping_content() {
        let mut project = ld_project(vec![rung(
            0,
            vec![
                contact("c1", "En", ContactKind::Normal),
                LdNode::Block {
                    id: "b1".into(),
                    name: "TON".into(),
                    instance: Some("T1".into()),
                    inputs: vec![PinBinding {
                        pin: "PT".into(),
                        operand: "T#5s".into(),
                    }],
                    outputs: Vec::new(),
                },
                coil("q1", "Done", CoilKind::Normal),
            ],
        )]);
        project.pous.push(pou(
            "Graph",
            PouLanguage::Fbd,
            PouBody::Fbd(FbdGraph {
                nodes: vec![FbdNode {
                    id: "n1".into(),
                    kind: FbdNodeKind::Block,
                    label: "AND_1".into(),
                    type_name: Some("AND".into()),
                }],
                edges: vec![FbdEdge {
                    from_node: "n0".into(),
                    from_pin: None,
                    to_node: "n1".into(),
                    to_pin: Some("IN1".into()),
                }],
            }),
        ));
        project.pous.push(pou(
            "Seq",
            PouLanguage::Sfc,
            PouBody::Sfc(SfcChart {
                steps: vec![SfcStep {
                    id: "s0".into(),
                    name: "Init".into(),
                    initial: true,
                    actions: vec!["Reset".into()],
                }],
                transitions: vec![SfcTransition {
                    id: "t0".into(),
                    from_step: "s0".into(),
                    to_step: "s1".into(),
                    condition: "Go".into(),
                }],
            }),
        ));
        project.pous.push(pou(
            "Legacy",
            PouLanguage::Il,
            PouBody::InstructionList("LD In (* x *)\nST Out".into()),
        ));
        let export = export_project_st_with_warnings(&project);
        let st = &export.source;
        let codes: Vec<&str> = export.warnings.iter().map(|w| w.code.as_str()).collect();
        for code in [
            "ST_EXPORT_UNSUPPORTED_LD_BLOCK",
            "ST_EXPORT_UNSUPPORTED_FBD",
            "ST_EXPORT_UNSUPPORTED_SFC",
            "ST_EXPORT_UNSUPPORTED_IL",
        ] {
            assert!(codes.contains(&code), "missing {code} in {codes:?}");
        }
        assert!(
            st.contains("(* TODO: unsupported LD function block (id b1)"),
            "{st}"
        );
        assert!(st.contains("TON(T1, PT:=T#5s)"), "{st}");
        assert!(
            st.contains("(* TODO: unsupported FBD body in POU 'Graph'"),
            "{st}"
        );
        assert!(st.contains("edge n0.OUT -> n1.IN1"), "{st}");
        assert!(
            st.contains("(* TODO: unsupported SFC body in POU 'Seq'"),
            "{st}"
        );
        assert!(st.contains("transition t0: s0 -> s1 WHEN Go"), "{st}");
        assert!(
            st.contains("(* TODO: unsupported IL body in POU 'Legacy'"),
            "{st}"
        );
        // Nested comment delimiters are neutralised so the TODO comment stays closed.
        assert!(st.contains("LD In ( * x * )"), "{st}");
        assert!(st.contains("ST Out"), "{st}");
        assert!(st.contains("    Done := En;\n"), "{st}");
    }

    #[test]
    fn export_warns_on_non_iec_address_and_dropped_init() {
        let mut project = ld_project(Vec::new());
        project.global_tags.push(Tag {
            name: "Sensor".into(),
            data_type: "BOOL".into(),
            scope: VarScope::Global,
            address: Some("Local:1:I.Data.0".into()),
            initial_value: None,
            comment: None,
        });
        project.pous[0].variables.push(Tag {
            name: "Ext".into(),
            data_type: "BOOL".into(),
            scope: VarScope::External,
            address: None,
            initial_value: Some("TRUE".into()),
            comment: None,
        });
        let export = export_project_st_with_warnings(&project);
        let codes: Vec<&str> = export.warnings.iter().map(|w| w.code.as_str()).collect();
        assert!(codes.contains(&"ST_EXPORT_ADDRESS_NOT_IEC"), "{codes:?}");
        assert!(codes.contains(&"ST_EXPORT_INIT_DROPPED"), "{codes:?}");
        assert!(export
            .source
            .contains("Sensor : BOOL; (* vendor address: Local:1:I.Data.0 *)"));
        assert!(export.source.contains("VAR_EXTERNAL\n    Ext : BOOL;"));
    }

    #[test]
    fn scenario_seal_in_passes() {
        let project = ld_project(vec![seal_in_rung()]);
        let scenario = Scenario {
            pou: "Main".into(),
            initial: BTreeMap::from([("Stop".to_string(), false)]),
            scans: vec![
                step(&[("Start", true)], &[("Motor", true)]),
                step(&[("Start", false)], &[("Motor", true)]),
                step(&[("Stop", true)], &[("Motor", false)]),
            ],
        };
        let report = run_ld_scenario(&project, &scenario).unwrap();
        assert!(report.passed, "{report:?}");
        assert_eq!(report.failed_scan, None);
        assert_eq!(report.traces.len(), 3);
        assert_eq!(report.traces[1].state.get("Motor"), Some(&true));
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    #[test]
    fn rising_edge_produces_single_scan_pulse() {
        let project = ld_project(vec![rung(
            0,
            vec![
                contact("c1", "Btn", ContactKind::RisingEdge),
                coil("q1", "Pulse", CoilKind::Normal),
            ],
        )]);
        let scenario = Scenario {
            pou: "Main".into(),
            initial: BTreeMap::new(),
            scans: vec![
                step(&[("Btn", false)], &[("Pulse", false)]),
                step(&[("Btn", true)], &[("Pulse", true)]),
                step(&[], &[("Pulse", false)]),
                step(&[("Btn", false)], &[("Pulse", false)]),
                step(&[("Btn", true)], &[("Pulse", true)]),
            ],
        };
        let report = run_ld_scenario(&project, &scenario).unwrap();
        assert!(report.passed, "{report:?}");
    }

    #[test]
    fn falling_edge_fires_on_release_only() {
        let project = ld_project(vec![rung(
            0,
            vec![
                contact("c1", "Btn", ContactKind::FallingEdge),
                coil("q1", "Released", CoilKind::Normal),
            ],
        )]);
        let scenario = Scenario {
            pou: "Main".into(),
            initial: BTreeMap::new(),
            scans: vec![
                // Never TRUE before -> no falling edge even though Btn is FALSE.
                step(&[("Btn", false)], &[("Released", false)]),
                step(&[("Btn", true)], &[("Released", false)]),
                step(&[("Btn", false)], &[("Released", true)]),
                step(&[], &[("Released", false)]),
            ],
        };
        let report = run_ld_scenario(&project, &scenario).unwrap();
        assert!(report.passed, "{report:?}");
    }

    #[test]
    fn failed_assertion_reports_scan_and_tag() {
        let project = ld_project(vec![seal_in_rung()]);
        let scenario = Scenario::from_json(
            r#"{
                "pou": "Main",
                "scans": [
                    {"inputs": {"Start": true}, "expect": {"Motor": true}},
                    {"inputs": {"Start": false, "Stop": true}, "expect": {"Motor": true}},
                    {"expect": {"Motor": true, "Ghost": false}}
                ]
            }"#,
        )
        .unwrap();
        let report = run_ld_scenario(&project, &scenario).unwrap();
        assert!(!report.passed);
        assert_eq!(report.failed_scan, Some(2));
        assert_eq!(report.mismatches.len(), 2);
        assert_eq!(report.mismatches[0].scan, 2);
        assert_eq!(report.mismatches[0].tag, "Motor");
        assert!(report.mismatches[0].expected);
        assert!(!report.mismatches[0].actual);
        assert!(report.mismatches[0].defined);
        assert_eq!(report.mismatches[1].scan, 3);
        assert!(!report.traces[1].passed);
        assert!(report.traces[0].passed);
        // `Ghost` is unknown to the POU: flagged instead of silently trusted.
        assert!(report.warnings.iter().any(|w| w.contains("'Ghost'")));
    }

    #[test]
    fn scenario_rejects_missing_or_non_ladder_pou() {
        let mut project = ld_project(vec![seal_in_rung()]);
        project.pous.push(pou(
            "Code",
            PouLanguage::St,
            PouBody::StructuredText(String::new()),
        ));
        let missing = Scenario {
            pou: "Nope".into(),
            initial: BTreeMap::new(),
            scans: Vec::new(),
        };
        assert_eq!(
            run_ld_scenario(&project, &missing),
            Err(ScenarioError::PouNotFound("Nope".into()))
        );
        let st = Scenario {
            pou: "Code".into(),
            initial: BTreeMap::new(),
            scans: Vec::new(),
        };
        assert!(matches!(
            run_ld_scenario(&project, &st),
            Err(ScenarioError::NotLadder { .. })
        ));
    }

    #[test]
    fn verify_reports_unavailable_honestly() {
        let probe = IronPlcProbe {
            available: false,
            compiler_path: None,
            compiler_version: None,
            vm_path: None,
            vm_version: None,
            detail: "ironplcc not installed".into(),
        };
        let r = verify_st_with_probe("PROGRAM Main\nEND_PROGRAM\n", probe);
        assert!(!r.available);
        assert_eq!(r.passed, None);
        assert_eq!(r.exit_code, None);
        assert!(r.detail.contains("NOT verified"), "{}", r.detail);
    }

    #[test]
    fn verify_matches_real_probe() {
        let real = probe_ironplc();
        let r = verify_st_with_ironplc("PROGRAM Main\nEND_PROGRAM\n");
        assert_eq!(r.available, real.available);
        if !real.available {
            assert_eq!(r.passed, None);
        }
    }
}
