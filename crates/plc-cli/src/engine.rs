//! Wave 2 pipeline shared by the CLI subcommands and the stdio MCP server
//! (`docs/ARCHITECTURE_SPEC_V1.md` §3, §7).
//!
//! * Sources are loaded only through `plc_io::load_project_ir*` / the
//!   `SnapshotId`-keyed [`SemIrCache`]; downstream crates only see the frozen
//!   `L1 SemIR` (`lint_semir`, `render_semir_*`, `run_semir_scenario`,
//!   `export_ld_smtlib_from_semir`).
//! * Every request runs on one explicit [`FuelBudget`]; `BUDGET_EXCEEDED` and
//!   `LOSSY_REFUSED` surface as [`PlcError`] (CLI exit code `2`).
//! * The explicit [`DialectProfile`] and `strict_lossy` are part of the cache key
//!   (`LoadOpts`), so a cached snapshot is never reused under other options, and
//!   the key hashes the raw bytes, so an edited file is never served stale.

use plc_io::{detect_format, load_project_ir_with_budget, LoadOpts, SemIrCache};
use plc_ir::proj::ProjExtras;
use plc_ir::{
    DegradedEntry, DialectProfile, FuelBudget, PlcError, PlcErrorCode, PouBody, Project, SemIR,
};
use plc_lint::NamingProfile;
use plc_render::{render_semir_pou, render_semir_project, RenderOpts, ViewPou};
use plc_sim::{IronPlcVerifyResult, Scenario, StExport};
use rmcp::schemars;
use serde::Serialize;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::trace::RequestTrace;

/// Byte budget of the resident MCP snapshot cache (estimated resident size).
pub const MCP_CACHE_BYTES: usize = plc_io::cache::DEFAULT_CACHE_BYTES;

/// Largest accepted virtual scan period (`--dt-ms`, `dt_ms`): one day.
pub const MAX_DT_MS: u64 = 86_400_000;

/// Load options shared by every subcommand / tool. `Default` is the
/// backwards-compatible behaviour (inferred dialect, permissive ledger,
/// default fuel).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoadConfig {
    /// Explicit dialect; `None` infers it from the source format.
    pub dialect: Option<DialectProfile>,
    /// Refuse lossy imports with `LOSSY_REFUSED`.
    pub strict_lossy: bool,
    /// Override of `FuelBudget::remaining_steps` for one request.
    pub fuel_steps: Option<u64>,
}

impl LoadConfig {
    /// Fresh per-request budget.
    pub fn budget(&self) -> FuelBudget {
        let mut budget = FuelBudget::default();
        if let Some(steps) = self.fuel_steps {
            budget.remaining_steps = steps;
        }
        budget
    }

    fn base_opts(&self) -> LoadOpts {
        LoadOpts {
            dialect: self.dialect,
            strict_lossy: self.strict_lossy,
            ..LoadOpts::default()
        }
    }

    /// Options for loading `raw` read from `path` as bytes: the format and
    /// fallback name the path-based loader would derive from the file name are
    /// pinned explicitly, so the cached bytes load exactly like the file.
    fn opts_for(&self, path: &Path, raw: &[u8]) -> LoadOpts {
        let mut opts = self.base_opts();
        if let Ok(text) = std::str::from_utf8(raw) {
            let text = text.strip_prefix('\u{feff}').unwrap_or(text);
            opts.format = Some(detect_format(Some(path), text));
        }
        opts.fallback_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
        opts
    }
}

/// Parse a dialect name: the canonical wire names (`iec_strict`, `siemens_s7`,
/// `rockwell_logix`, `twin_cat3`) or a common alias (`iec`, `s7`, `logix`,
/// `twincat`, ...). Case-insensitive; `-`, `_` and spaces are ignored.
pub fn parse_dialect(s: &str) -> Result<DialectProfile, String> {
    let key: String = s
        .trim()
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect::<String>()
        .to_ascii_lowercase();
    match key.as_str() {
        "iec" | "iecstrict" | "iec61131" | "iec611313" => Ok(DialectProfile::IecStrict),
        "s7" | "siemens" | "siemenss7" | "tia" => Ok(DialectProfile::SiemensS7),
        "logix" | "rockwell" | "rockwelllogix" | "studio5000" => Ok(DialectProfile::RockwellLogix),
        "twincat" | "twincat3" | "beckhoff" => Ok(DialectProfile::TwinCat3),
        _ => Err(format!(
            "unknown dialect '{s}' (expected iec_strict, siemens_s7, rockwell_logix or twin_cat3)"
        )),
    }
}

/// Parse a `PLC018` naming profile (`none`, `plcopen`, `twincat`).
pub fn parse_naming_profile(s: &str) -> Result<NamingProfile, String> {
    s.parse::<NamingProfile>().map_err(|e| e.to_string())
}

/// Validate a virtual scan period (`1..=MAX_DT_MS` ms).
pub fn check_dt_ms(dt_ms: u64) -> Result<u64, PlcError> {
    if (1..=MAX_DT_MS).contains(&dt_ms) {
        Ok(dt_ms)
    } else {
        Err(PlcError::invalid_args(format!(
            "dt_ms must be between 1 and {MAX_DT_MS} ms, got {dt_ms}"
        )))
    }
}

/// clap value parser for `--dt-ms`.
pub fn parse_dt_ms(s: &str) -> Result<u64, String> {
    let v: u64 = s
        .trim()
        .parse()
        .map_err(|e| format!("invalid dt_ms '{s}': {e}"))?;
    check_dt_ms(v).map_err(|e| e.message)
}

/// `--dt-ms` overrides the scenario-level scan period; per-scan `dt_ms` still wins.
pub fn apply_dt_ms(scenario: &mut Scenario, dt_ms: Option<u64>) -> Result<(), PlcError> {
    if let Some(dt) = dt_ms {
        scenario.dt_ms = Some(check_dt_ms(dt)?);
    }
    Ok(())
}

fn read_source(path: &Path) -> Result<Vec<u8>, PlcError> {
    fs::read(path).map_err(|e| {
        PlcError::new(
            PlcErrorCode::IoError,
            format!("failed to read {}: {e}", path.display()),
        )
        .with_path(path.display().to_string())
    })
}

/// `SemIR` source: a bounded `SnapshotId` LRU shared across requests.
#[derive(Debug)]
pub struct Engine {
    cache: SemIrCache,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(MCP_CACHE_BYTES)
    }
}

impl Engine {
    /// Engine whose cache holds at most `max_bytes` (`0` disables caching).
    pub fn new(max_bytes: usize) -> Self {
        Self {
            cache: SemIrCache::new(max_bytes),
        }
    }

    /// Load + freeze `path`, or reuse the cached snapshot of identical bytes
    /// and options (a hit still charges the light cache-hit cost to `budget`).
    #[cfg(test)]
    pub fn semir(
        &mut self,
        path: &Path,
        cfg: &LoadConfig,
        budget: &mut FuelBudget,
    ) -> Result<Arc<SemIR>, PlcError> {
        self.semir_traced(path, cfg, budget, &mut RequestTrace::disabled("semir"))
    }

    /// [`Engine::semir`] recording a `load` step (raw read) and a `cache` step
    /// (`cache_hit`; a miss includes parse + freeze), plus the snapshot's
    /// ledger lineage.
    pub fn semir_traced(
        &mut self,
        path: &Path,
        cfg: &LoadConfig,
        budget: &mut FuelBudget,
        trace: &mut RequestTrace,
    ) -> Result<Arc<SemIR>, PlcError> {
        let raw = trace.stage("load", budget, |_| read_source(path))?;
        let opts = cfg.opts_for(path, &raw);
        let before = (budget.remaining_steps, budget.max_bytes);
        let (hits, start) = (self.cache.stats().hits, Instant::now());
        let out = self
            .cache
            .load_and_freeze(&raw, &opts, budget)
            .map_err(|e| with_default_path(e, path));
        let hit = out.is_ok().then(|| self.cache.stats().hits > hits);
        let detail = serde_json::json!({
            "bytes": raw.len(),
            "format": opts.format.map(|f| format!("{f:?}")),
            "includes": if hit == Some(true) { "cache_hit" } else { "parse+freeze" },
        });
        let code = out.as_ref().err().map(|e| e.code);
        trace.record_step("cache", start, hit, before, budget, code, detail);
        if let Ok(sem) = &out {
            trace.snapshot(sem);
        }
        out
    }

    #[cfg(test)]
    pub fn stats(&self) -> plc_io::CacheStats {
        self.cache.stats()
    }

    #[cfg(test)]
    pub fn cached_snapshots(&self) -> usize {
        self.cache.len()
    }

    #[cfg(test)]
    pub fn max_bytes(&self) -> usize {
        self.cache.max_bytes()
    }
}

fn with_default_path(e: PlcError, path: &Path) -> PlcError {
    if e.path.is_some() {
        e
    } else {
        e.with_path(path.display().to_string())
    }
}

/// `L0` load through `plc_io::load_project_ir_with_budget`, projected onto the
/// legacy [`Project`] for the consumers that still take one (`diff_projects`,
/// IR JSON export), recording a `load` step and the import warnings as lineage.
pub fn load_project_view_traced(
    path: &Path,
    cfg: &LoadConfig,
    budget: &mut FuelBudget,
    trace: &mut RequestTrace,
) -> Result<Project, PlcError> {
    load_project_parts_traced(path, cfg, budget, trace).map(|(proj, _)| proj)
}

/// Like [`load_project_view_traced`], plus the `L0`-only [`ProjExtras`] (retain
/// flags, bags) the legacy [`Project`] cannot carry, for the exporters that must
/// not drop them (ST, PLCopen).
pub fn load_project_parts_traced(
    path: &Path,
    cfg: &LoadConfig,
    budget: &mut FuelBudget,
    trace: &mut RequestTrace,
) -> Result<(Project, ProjExtras), PlcError> {
    let (proj, extras) = trace.stage("load", budget, |b| {
        load_project_ir_with_budget(path, &cfg.base_opts(), b)
            .map(plc_ir::ProjIR::into_parts)
            .map_err(|e| with_default_path(e, path))
    })?;
    trace.nodes_of("load", &proj.warnings, "flagged");
    Ok((proj, extras))
}

// ---------------------------------------------------------------------------
// inspect
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct InspectSummary {
    pub name: String,
    pub source_format: String,
    /// Dialect whose semantics apply (explicit `--dialect` or inferred).
    pub dialect: String,
    /// Content-addressed snapshot id of the frozen `SemIR` (hex).
    pub snapshot_id: String,
    pub global_tag_count: usize,
    pub pou_count: usize,
    pub pous: Vec<PouSummary>,
    /// Number of lossy-ledger `degraded_or_dropped` entries.
    pub warning_count: usize,
    /// The ledger's `degraded_or_dropped` entries in the legacy warning shape
    /// (`code`, `severity`, `path`, `message`) plus `kind` and canonical `error_code`.
    pub warnings: Vec<serde_json::Value>,
    pub ledger: LedgerSummary,
}

/// Three-bucket ledger totals
/// (`exact_preserved + unknown_bagged + degraded_or_dropped == source_items_total`).
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct LedgerSummary {
    pub source_items_total: usize,
    pub exact_preserved: usize,
    pub unknown_bagged: usize,
    pub degraded_or_dropped: usize,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct PouSummary {
    pub name: String,
    pub kind: String,
    pub language: String,
    pub var_count: usize,
    /// Canonical body text (the `ViewIR` body section, unchanged legacy shape).
    pub canonical_text: String,
    /// Structural marks (`SemIR` + view findings) drawn on this POU.
    pub mark_count: usize,
}

/// Body section of a `ViewIR` canonical text
/// (`"POU <name> (<lang>) id=<id>\n<body>\n-- nodes --\n..."`). Everything after
/// the body is one escaped line per node / mark, so the last separator is the
/// body's end. Falls back to the whole text if the layout is not recognised.
pub fn view_body_text(view_text: &str) -> &str {
    const NODES: &str = "\n-- nodes --\n";
    match (view_text.split_once('\n'), view_text.rfind(NODES)) {
        (Some((header, _)), Some(end)) if header.starts_with("POU ") && end >= header.len() => {
            view_text.get(header.len() + 1..end).unwrap_or(view_text)
        }
        _ => view_text,
    }
}

/// One ledger entry in the legacy `ConversionWarning` shape. `plc-io` records an
/// importer diagnostic as reason `"[<IMPORTER_CODE>] <message>"`; that code is
/// restored as `code`, otherwise the canonical error code is used.
pub fn warning_value(w: &DegradedEntry) -> serde_json::Value {
    let (code, message) = w
        .reason
        .strip_prefix('[')
        .and_then(|r| r.split_once("] "))
        .filter(|(c, _)| !c.is_empty() && !c.contains(char::is_whitespace))
        .unwrap_or((w.code.as_str(), w.reason.as_str()));
    serde_json::json!({
        "code": code,
        "severity": w.severity,
        "path": w.path,
        "message": message,
        "kind": w.kind,
        "error_code": w.code,
    })
}

/// Emit the structural marks of rendered views as `render` lineage.
fn trace_marks(trace: &mut RequestTrace, views: &[ViewPou]) {
    if !trace.records_nodes() {
        return;
    }
    for view in views {
        let marks = serde_json::to_value(&view.marks).unwrap_or_default();
        for mark in marks.as_array().into_iter().flatten() {
            let mut ev = crate::trace::NodeEvent::from_item(mark, "flagged");
            ev.pou = Some(view.name.clone());
            trace.node("render", ev);
        }
    }
}

/// Inspect summary of a frozen snapshot, recording a `render` step and the view marks.
pub fn summarize_traced(
    sem: &SemIR,
    budget: &mut FuelBudget,
    trace: &mut RequestTrace,
) -> Result<InspectSummary, PlcError> {
    let view = trace.stage("render", budget, |b| {
        render_semir_project(sem, &RenderOpts::default(), b)
    })?;
    trace_marks(trace, &view.pous);
    let mut pous = Vec::with_capacity(view.pous.len());
    for v in view.pous {
        let (kind, var_count) = match sem.pou(&v.name) {
            Some(p) => (format!("{:?}", p.kind()), p.locals().count()),
            None => {
                return Err(PlcError::verify_failed(format!(
                    "rendered POU `{}` has no SemIR shard",
                    v.name
                )))
            }
        };
        pous.push(PouSummary {
            name: v.name,
            kind,
            language: format!("{:?}", v.language),
            var_count,
            canonical_text: view_body_text(&v.canonical_text).to_string(),
            mark_count: v.marks.len(),
        });
    }
    let ledger = sem.ledger();
    let warnings: Vec<serde_json::Value> = ledger
        .degraded_or_dropped
        .iter()
        .map(warning_value)
        .collect();
    Ok(InspectSummary {
        name: sem.name().to_string(),
        source_format: format!("{:?}", sem.source_format()),
        dialect: sem.dialect().as_str().to_string(),
        snapshot_id: sem.snapshot_id().to_hex(),
        global_tag_count: sem.globals().count(),
        pou_count: pous.len(),
        pous,
        warning_count: warnings.len(),
        warnings,
        ledger: LedgerSummary {
            source_items_total: ledger.source_items_total,
            exact_preserved: ledger.exact_preserved,
            unknown_bagged: ledger.unknown_bagged,
            degraded_or_dropped: ledger.degraded_or_dropped.len(),
        },
    })
}

// ---------------------------------------------------------------------------
// render
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct RenderFileReport {
    pub pou: String,
    pub svg_path: String,
    pub layout_path: String,
    pub text_path: String,
    pub png_path: Option<String>,
    pub box_count: usize,
    /// Structural marks drawn on this POU (dead rungs, dangling pins, ...).
    pub mark_count: usize,
}

pub fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn io_err(what: &str, path: &Path, e: impl std::fmt::Display) -> PlcError {
    PlcError::new(
        PlcErrorCode::IoError,
        format!("failed to {what} {}: {e}", path.display()),
    )
    .with_path(path.display().to_string())
}

/// Render the POU `pou_filter` (IEC case-insensitive match) or every POU of
/// `sem` in declaration order into `out_dir`. An unknown POU yields an empty list.
pub fn render_to_dir(
    sem: &SemIR,
    out_dir: &Path,
    pou_filter: Option<&str>,
    emit_png: bool,
    budget: &mut FuelBudget,
    trace: &mut RequestTrace,
) -> Result<Vec<RenderFileReport>, PlcError> {
    fs::create_dir_all(out_dir).map_err(|e| io_err("create", out_dir, e))?;
    let opts = RenderOpts {
        png: emit_png,
        ..RenderOpts::default()
    };
    let views: Vec<ViewPou> = trace.stage("render", budget, |b| match pou_filter {
        Some(name) if sem.pou(name).is_none() => Ok(Vec::new()),
        Some(name) => Ok(vec![render_semir_pou(sem, name, &opts, b)?]),
        None => Ok(render_semir_project(sem, &opts, b)?.pous),
    })?;
    trace_marks(trace, &views);
    let mut reports = Vec::with_capacity(views.len());
    for view in views {
        let stem = sanitize_filename(&view.name);
        let svg_path = out_dir.join(format!("{stem}.svg"));
        let layout_path = out_dir.join(format!("{stem}.layout.json"));
        let text_path = out_dir.join(format!("{stem}.txt"));
        fs::write(&svg_path, &view.svg).map_err(|e| io_err("write", &svg_path, e))?;
        let layout = serde_json::to_string_pretty(&view.layout)
            .map_err(|e| PlcError::invalid_args(format!("cannot encode layout: {e}")))?;
        fs::write(&layout_path, layout).map_err(|e| io_err("write", &layout_path, e))?;
        fs::write(&text_path, &view.canonical_text).map_err(|e| io_err("write", &text_path, e))?;
        let png_path = if emit_png {
            let png = view.png.as_deref().ok_or_else(|| {
                PlcError::verify_failed(format!("renderer returned no PNG for `{}`", view.name))
            })?;
            let pp = out_dir.join(format!("{stem}.png"));
            fs::write(&pp, png).map_err(|e| io_err("write", &pp, e))?;
            Some(pp.display().to_string())
        } else {
            None
        };
        reports.push(RenderFileReport {
            pou: view.name,
            svg_path: svg_path.display().to_string(),
            layout_path: layout_path.display().to_string(),
            text_path: text_path.display().to_string(),
            png_path,
            box_count: view.layout.boxes.len(),
            mark_count: view.marks.len(),
        });
    }
    Ok(reports)
}

// ---------------------------------------------------------------------------
// export-smt
// ---------------------------------------------------------------------------

/// The Ladder POU to export: `requested`, or the project's only Ladder POU.
pub fn smt_target_pou(sem: &SemIR, requested: Option<&str>) -> Result<String, PlcError> {
    if let Some(name) = requested {
        return sem.pou(name).map(|p| p.name().to_string()).ok_or_else(|| {
            PlcError::invalid_args(format!("unknown POU `{name}`"))
                .with_path(format!("pous/{name}"))
        });
    }
    let ladder: Vec<&str> = sem
        .declaration_order()
        .iter()
        .filter_map(|id| sem.pou_by_id(id))
        .filter(|p| matches!(p.body(), PouBody::Ladder(_)))
        .map(|p| p.name())
        .collect();
    match ladder.as_slice() {
        [one] => Ok((*one).to_string()),
        [] => Err(PlcError::invalid_args(
            "project has no Ladder POU to export as SMT-LIB2; pass --pou",
        )),
        many => Err(PlcError::invalid_args(format!(
            "project has {} Ladder POUs ({}); pass --pou",
            many.len(),
            many.join(", ")
        ))),
    }
}

/// Honest report of an SMT-LIB2 export: no solver ran, no vendor IDE involved.
pub fn smt_report(sem: &SemIR, pou: &str, output: Option<&Path>, smt: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "output": output.map(|p| p.display().to_string()),
        "pou": pou,
        "dialect": sem.dialect().as_str(),
        "snapshot_id": sem.snapshot_id().to_hex(),
        "bytes": smt.len(),
        "verified_by": Vec::<String>::new(),
        "vendor_ide_tested": false,
        "detail": "SMT-LIB2 transition skeleton only; no solver (z3) was run",
    })
}

// ---------------------------------------------------------------------------
// export-st / verify-ironplc
// ---------------------------------------------------------------------------

/// Exit code for `export-st`: 1 only when a real IronPLC check ran and failed.
pub fn export_exit_code(verify: Option<&IronPlcVerifyResult>) -> u8 {
    match verify.and_then(|v| v.passed) {
        Some(false) => 1,
        _ => 0,
    }
}

/// Exit code for `verify-ironplc`: 0 passed, 1 failed, 2 nothing verified
/// (`TOOL_UNAVAILABLE`: `ironplcc` missing or could not run).
pub fn verify_exit_code(verify: &IronPlcVerifyResult) -> u8 {
    match verify.passed {
        Some(true) => 0,
        Some(false) => 1,
        None => 2,
    }
}

pub fn export_st_report(
    export: &StExport,
    output: Option<&Path>,
    verify: Option<&IronPlcVerifyResult>,
) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "output": output.map(|p| p.display().to_string()),
        "warning_count": export.warnings.len(),
        "warnings": export.warnings,
        "ironplc": verify,
        "verified_by": verify.map(|v| v.verified_by.clone()).unwrap_or_default(),
        "vendor_ide_tested": false,
    })
}

pub fn verify_report(export: &StExport, verify: &IronPlcVerifyResult) -> serde_json::Value {
    let error_code = match verify.passed {
        Some(true) => None,
        Some(false) => Some(PlcErrorCode::VerifyFailed.as_str()),
        None => Some(PlcErrorCode::ToolUnavailable.as_str()),
    };
    serde_json::json!({
        "ok": verify.passed == Some(true),
        "available": verify.available,
        "passed": verify.passed,
        "error_code": error_code,
        "verified_by": verify.verified_by,
        "vendor_ide_tested": false,
        "warning_count": export.warnings.len(),
        "warnings": export.warnings,
        "ironplc": verify,
    })
}

/// Canonical [`PlcError`] of a scenario failure (`PouNotFound` → `INVALID_ARGS`,
/// `NotLadder` → `UNSUPPORTED_CONSTRUCT`, budget / argument errors unchanged).
pub fn scenario_error(e: plc_sim::ScenarioError) -> PlcError {
    match e {
        plc_sim::ScenarioError::Plc(p) => p,
        other => PlcError::new(other.code(), other.to_string()),
    }
}
