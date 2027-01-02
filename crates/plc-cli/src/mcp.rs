//! Official `rmcp` stdio MCP server (`docs/ARCHITECTURE_SPEC_V1.md` §7.3).
//!
//! The 8 atomic tools keep their names and their original parameters, plus
//! `plc_decompile` (pure Rust, always available) and `plc_eval` (pinned JS VM
//! with the `js-vm` feature, honest `TOOL_UNAVAILABLE` without). Wave 2
//! options (`dialect`, `strict_lossy`, `naming_profile`, `dt_ms`) are optional
//! and default to the server-wide `--dialect` / `--strict-lossy` flags.
//!
//! Every tool call runs under its own [`RequestTrace`] (`transport =
//! mcp_stdio`). `rmcp 3.17` exposes the request `_meta` through the
//! [`RequestMetaObject`] extractor, so a W3C `_meta.traceparent` (SEP-414) is
//! read and its trace id propagated; without a valid one a local trace id is
//! minted. Logs go to stderr only: stdout is JSON-RPC, and the deprecated
//! `notifications/message` log channel (SEP-2577) is not used.
//!
//! The server owns one bounded [`Engine`] (`SnapshotId` LRU of frozen `SemIR`),
//! so consecutive `plc_inspect → plc_lint → plc_render → plc_sim_run` calls on
//! the same unchanged file parse and freeze it once.

use crate::engine::{
    apply_dt_ms, export_st_report, load_project_parts_traced, load_project_view_traced,
    parse_dialect, parse_naming_profile, render_to_dir, scenario_error, summarize_traced, Engine,
    InspectSummary, LoadConfig, RenderFileReport,
};
use crate::trace::{RequestTrace, TraceCode};
use plc_io::export_plcopen_xml_with_extras;
use plc_ir::{FuelBudget, SemIR};
use plc_lint::{diff_projects, lint_semir, NamingProfile};
use plc_sim::{export_project_st_with_extras, probe_ironplc, run_semir_scenario, Scenario};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::RequestMetaObject;
use rmcp::{schemars, tool, tool_router};
use serde::Deserialize;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Debug, Clone, Default)]
pub struct PlcMcpServer {
    engine: Arc<Mutex<Engine>>,
    defaults: LoadConfig,
}

impl PlcMcpServer {
    /// Server whose tools default to `defaults` (CLI global flags).
    pub fn new(defaults: LoadConfig) -> Self {
        Self {
            engine: Arc::new(Mutex::new(Engine::default())),
            defaults,
        }
    }

    /// Frozen snapshot of `path` from the shared cache.
    fn semir(
        &self,
        path: &str,
        cfg: &LoadConfig,
        budget: &mut FuelBudget,
        trace: &mut RequestTrace,
    ) -> Result<Arc<SemIR>, String> {
        // A poisoned lock only means another tool call panicked; the cache
        // holds immutable snapshots, so it stays consistent and is reused.
        let mut engine = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
        engine
            .semir_traced(Path::new(path), cfg, budget, trace)
            .map_err(|e| e.to_string())
    }

    /// Run one tool call under a request trace (SEP-414 `traceparent` from `_meta`).
    fn traced<T>(
        &self,
        tool: &str,
        meta: &RequestMetaObject,
        f: impl FnOnce(&mut RequestTrace) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut trace = RequestTrace::begin(tool, "mcp_stdio", meta.get_traceparent());
        let out = f(&mut trace);
        match &out {
            Ok(_) => trace.end(0, None, None),
            Err(e) => {
                let code = e.trace_code();
                let exit = code.map_or(2, |c| u8::try_from(c.cli_exit_code()).unwrap_or(2));
                trace.end(exit, code, Some(&format!("tool error: {e}")));
            }
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn cache_stats(&self) -> (plc_io::CacheStats, usize) {
        let engine = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
        (engine.stats(), engine.cached_snapshots())
    }
}

/// Optional load options accepted by every file-reading tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct LoadParams {
    /// Explicit dialect (`iec_strict`, `siemens_s7`, `rockwell_logix`, `twin_cat3`);
    /// omitted = server default, else inferred from the source format.
    #[serde(default)]
    pub dialect: Option<String>,
    /// Refuse lossy imports with `LOSSY_REFUSED`; omitted = server default (`false`).
    #[serde(default)]
    pub strict_lossy: Option<bool>,
}

impl LoadParams {
    fn config(&self, defaults: &LoadConfig) -> Result<LoadConfig, String> {
        let mut cfg = *defaults;
        if let Some(d) = &self.dialect {
            cfg.dialect = Some(parse_dialect(d).map_err(|e| format!("INVALID_ARGS: {e}"))?);
        }
        if let Some(strict) = self.strict_lossy {
            cfg.strict_lossy = strict;
        }
        Ok(cfg)
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PathParam {
    pub path: String,
    #[serde(flatten)]
    pub load: LoadParams,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LintParam {
    pub path: String,
    /// Opt-in `PLC018` naming profile: `none` (default), `plcopen`, `twincat`.
    #[serde(default)]
    pub naming_profile: Option<String>,
    #[serde(flatten)]
    pub load: LoadParams,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DiffParam {
    pub before: String,
    pub after: String,
    #[serde(flatten)]
    pub load: LoadParams,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RenderParam {
    pub input: String,
    pub out_dir: String,
    pub pou: Option<String>,
    #[serde(default)]
    pub png: bool,
    #[serde(flatten)]
    pub load: LoadParams,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ConvertParam {
    pub input: String,
    pub output: String,
    #[serde(default = "default_json_fmt")]
    pub to: String,
    #[serde(flatten)]
    pub load: LoadParams,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExportStParam {
    /// Input PLC file (IR JSON / PLCopen XML / L5X / ST / TwinCAT).
    pub input: String,
    /// Optional output `.st` path; when omitted the ST source is returned inline as `source`.
    pub output: Option<String>,
    /// Also run a real local `ironplcc check` (reports `available: false` when not installed).
    #[serde(default)]
    pub verify_ironplc: bool,
    #[serde(flatten)]
    pub load: LoadParams,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SimRunParam {
    /// Input PLC file containing the Ladder POU.
    pub input: String,
    /// Scenario JSON file (`{pou, initial, scans: [{inputs, expect}]}`); wins over `scenario`.
    pub scenario_path: Option<String>,
    /// Inline scenario object, used when `scenario_path` is omitted.
    pub scenario: Option<serde_json::Value>,
    /// Scenario-level virtual scan period in ms (1..=86400000); per-scan `dt_ms` still wins.
    #[serde(default)]
    pub dt_ms: Option<u64>,
    #[serde(flatten)]
    pub load: LoadParams,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DecompileParam {
    /// Input PLC file (IR JSON / PLCopen XML / L5X / ST / TwinCAT).
    pub path: String,
    /// Fail with `UNSUPPORTED_CONSTRUCT` instead of listing non-replayable constructs.
    #[serde(default)]
    pub strict: Option<bool>,
    /// Carry rung comments into the code (default `true`; not part of the fingerprint).
    #[serde(default)]
    pub emit_comments: Option<bool>,
    #[serde(flatten)]
    pub load: LoadParams,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct EvalParam {
    /// JS/TS build script (a function body; `globalThis.plc` is preloaded).
    pub source: String,
    /// The only directory `plc.open` / `p.save` may access (omitted: no file access).
    #[serde(default)]
    pub workspace_root: Option<String>,
}

/// Serialize a tool result as its JSON payload.
fn to_json(v: impl serde::Serialize) -> Result<Json<serde_json::Value>, String> {
    serde_json::to_value(v).map(Json).map_err(|e| e.to_string())
}

fn default_json_fmt() -> String {
    "json".to_string()
}

fn naming(p: Option<&str>) -> Result<NamingProfile, String> {
    match p {
        Some(s) => parse_naming_profile(s).map_err(|e| format!("INVALID_ARGS: {e}")),
        None => Ok(NamingProfile::None),
    }
}

#[tool_router(server_handler)]
impl PlcMcpServer {
    #[tool(
        name = "plc_inspect",
        description = "Parse a PLC file (IR JSON / PLCopen XML / L5X / ST / TwinCAT) and return summary, dialect, snapshot id, canonical text, and lossy-ledger warnings"
    )]
    pub(crate) fn plc_inspect(
        &self,
        Parameters(p): Parameters<PathParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<InspectSummary>, String> {
        self.traced("plc_inspect", &meta, |t| {
            let cfg = p.load.config(&self.defaults)?;
            let mut budget = cfg.budget();
            let sem = self.semir(&p.path, &cfg, &mut budget, t)?;
            summarize_traced(&sem, &mut budget, t)
                .map(Json)
                .map_err(|e| e.to_string())
        })
    }

    #[tool(
        name = "plc_lint",
        description = "Run static analysis rules PLC001-PLC021 (optional PLC018 naming profile) and call-graph cycle checks on a PLC file"
    )]
    pub(crate) fn plc_lint(
        &self,
        Parameters(p): Parameters<LintParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<serde_json::Value>, String> {
        self.traced("plc_lint", &meta, |t| {
            let cfg = p.load.config(&self.defaults)?;
            let profile = naming(p.naming_profile.as_deref())?;
            let mut budget = cfg.budget();
            let sem = self.semir(&p.path, &cfg, &mut budget, t)?;
            let report = t
                .stage("lint", &mut budget, |b| lint_semir(&sem, profile, b))
                .map_err(|e| e.to_string())?;
            t.nodes_of("lint", &report.findings, "flagged");
            to_json(report)
        })
    }

    #[tool(
        name = "plc_diff",
        description = "Compute rung-level semantic diff between two PLC project files"
    )]
    pub(crate) fn plc_diff(
        &self,
        Parameters(p): Parameters<DiffParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<serde_json::Value>, String> {
        self.traced("plc_diff", &meta, |t| {
            let cfg = p.load.config(&self.defaults)?;
            let mut budget = cfg.budget();
            let a = load_project_view_traced(Path::new(&p.before), &cfg, &mut budget, t)
                .map_err(|e| e.to_string())?;
            let b = load_project_view_traced(Path::new(&p.after), &cfg, &mut budget, t)
                .map_err(|e| e.to_string())?;
            let detail = serde_json::json!({"op": "diff"});
            to_json(t.stage_ok("lint", detail, &budget, || diff_projects(&a, &b)))
        })
    }

    #[tool(
        name = "plc_render",
        description = "Render POU diagrams to structured SVG, layout bbox JSON, canonical text, and optional PNG"
    )]
    pub(crate) fn plc_render(
        &self,
        Parameters(p): Parameters<RenderParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<Vec<RenderFileReport>>, String> {
        self.traced("plc_render", &meta, |t| {
            let cfg = p.load.config(&self.defaults)?;
            let mut budget = cfg.budget();
            let sem = self.semir(&p.input, &cfg, &mut budget, t)?;
            let out_dir = Path::new(&p.out_dir);
            render_to_dir(&sem, out_dir, p.pou.as_deref(), p.png, &mut budget, t)
                .map(Json)
                .map_err(|e| e.to_string())
        })
    }

    #[tool(
        name = "plc_convert",
        description = "Convert a PLC file into canonical IR JSON or PLCopen TC6 XML"
    )]
    pub(crate) fn plc_convert(
        &self,
        Parameters(p): Parameters<ConvertParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<serde_json::Value>, String> {
        self.traced("plc_convert", &meta, |t| {
            let cfg = p.load.config(&self.defaults)?;
            let mut budget = cfg.budget();
            let (proj, extras) =
                load_project_parts_traced(Path::new(&p.input), &cfg, &mut budget, t)
                    .map_err(|e| e.to_string())?;
            let fmt = p.to.to_ascii_lowercase();
            let detail = serde_json::json!({ "format": fmt });
            let text = t.stage_detail("export", detail, &mut budget, |_| match fmt.as_str() {
                "json" => proj.to_canonical_json().map_err(|e| e.to_string()),
                "plcopen" | "xml" => export_plcopen_xml_with_extras(&proj, &extras)
                    .map(|(xml, _)| xml)
                    .map_err(|e| e.to_string()),
                other => Err(format!("INVALID_ARGS: unsupported export format: {other}")),
            })?;
            fs::write(&p.output, text).map_err(|e| e.to_string())?;
            Ok(Json(serde_json::json!({
                "ok": true,
                "output": p.output,
                "warnings": proj.warnings.len(),
            })))
        })
    }

    #[tool(
        name = "plc_sim_probe",
        description = "Probe host honestly for optional external IronPLC (ironplcc/ironplcvm) CLI binaries"
    )]
    pub(crate) fn plc_sim_probe(
        &self,
        meta: RequestMetaObject,
    ) -> Result<Json<serde_json::Value>, String> {
        self.traced("plc_sim_probe", &meta, |t| {
            let budget = self.defaults.budget();
            let null = serde_json::Value::Null;
            to_json(t.stage_ok("ironplc", null, &budget, probe_ironplc))
        })
    }

    #[tool(
        name = "plc_export_st",
        description = "Export a PLC file as IEC 61131-3 Structured Text (LD lowered to assignments, unsupported FBD/SFC/IL/blocks become TODO comments plus warnings), optionally checked by a real local ironplcc (verified_by / vendor_ide_tested reported honestly)"
    )]
    pub(crate) fn plc_export_st(
        &self,
        Parameters(p): Parameters<ExportStParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<serde_json::Value>, String> {
        self.traced("plc_export_st", &meta, |t| {
            let cfg = p.load.config(&self.defaults)?;
            let mut budget = cfg.budget();
            let (proj, extras) =
                load_project_parts_traced(Path::new(&p.input), &cfg, &mut budget, t)
                    .map_err(|e| e.to_string())?;
            let null = serde_json::Value::Null;
            let export = t.stage_ok("export", null, &budget, || {
                export_project_st_with_extras(&proj, &extras)
            });
            t.nodes_of("export", &export.warnings, "dropped");
            let verify = p
                .verify_ironplc
                .then(|| crate::traced_ironplc(t, &budget, &export.source));
            if let Some(out) = &p.output {
                fs::write(out, &export.source).map_err(|e| e.to_string())?;
            }
            let mut report =
                export_st_report(&export, p.output.as_deref().map(Path::new), verify.as_ref());
            if p.output.is_none() {
                if let Some(obj) = report.as_object_mut() {
                    obj.insert("source".into(), serde_json::Value::String(export.source));
                }
            }
            Ok(Json(report))
        })
    }

    #[tool(
        name = "plc_sim_run",
        description = "Run a multi-scan Ladder stimulus scenario on the dialect-aware SemIR/ExecIR engine (prescan, virtual clock dt_ms, stateful FBs, real edge memory) and return pass/fail, first failing scan, mismatches, per-scan traces, verified_by and vendor_ide_tested"
    )]
    pub(crate) fn plc_sim_run(
        &self,
        Parameters(p): Parameters<SimRunParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<serde_json::Value>, String> {
        self.traced("plc_sim_run", &meta, |t| {
            let cfg = p.load.config(&self.defaults)?;
            let mut scenario = match (&p.scenario_path, p.scenario) {
                (Some(path), _) => {
                    crate::load_scenario_file(Path::new(path)).map_err(|e| format!("{e:#}"))?
                }
                (None, Some(value)) => serde_json::from_value::<Scenario>(value)
                    .map_err(|e| format!("INVALID_ARGS: invalid scenario: {e}"))?,
                (None, None) => {
                    let msg = "INVALID_ARGS: either scenario_path or scenario must be provided";
                    return Err(msg.to_string());
                }
            };
            apply_dt_ms(&mut scenario, p.dt_ms).map_err(|e| e.to_string())?;
            let mut budget = cfg.budget();
            let sem = self.semir(&p.input, &cfg, &mut budget, t)?;
            let report = t
                .stage("sim", &mut budget, |b| {
                    run_semir_scenario(&sem, &scenario, b).map_err(scenario_error)
                })
                .map_err(|e| e.to_string())?;
            crate::trace_sim(t, &report);
            to_json(report)
        })
    }

    #[tool(
        name = "plc_decompile",
        description = "Decompile a PLC file into replayable plc_stdlib.js builder code: returns {snapshot_version, dialect, meta, pous, tags, code, loss_report}; replaying code with plc_eval rebuilds the same SemIR semantic fingerprint (no byte/layout/comment fidelity claimed; non-replayable constructs are listed as UNSUPPORTED_CONSTRUCT)"
    )]
    pub(crate) fn plc_decompile(
        &self,
        Parameters(p): Parameters<DecompileParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<serde_json::Value>, String> {
        self.traced("plc_decompile", &meta, |t| {
            let cfg = p.load.config(&self.defaults)?;
            let defaults = plc_vm::DecompileOpts::default();
            let opts = plc_vm::DecompileOpts {
                emit_comments: p.emit_comments.unwrap_or(defaults.emit_comments),
                strict: p.strict.unwrap_or(defaults.strict),
            };
            let mut budget = cfg.budget();
            let sem = self.semir(&p.path, &cfg, &mut budget, t)?;
            let out = t
                .stage("decompile", &mut budget, |b| {
                    plc_vm::decompile(&sem, &opts, b)
                })
                .map_err(|e| e.to_string())?;
            crate::vm::trace_decompile(t, &out);
            to_json(out)
        })
    }

    #[tool(
        name = "plc_eval",
        description = "Run a JS/TS build script in the sandboxed plc VM (globalThis.plc SDK, no network/subprocess, fuel + timeout + return cap) and return {value, logs, return_bytes, projects[{id, name, dialect, semantic_fingerprint}]}; needs a build with the js-vm feature, otherwise fails honestly with TOOL_UNAVAILABLE"
    )]
    pub(crate) fn plc_eval(
        &self,
        Parameters(p): Parameters<EvalParam>,
        meta: RequestMetaObject,
    ) -> Result<Json<serde_json::Value>, String> {
        self.traced("plc_eval", &meta, |t| {
            let mut budget = self.defaults.budget();
            let workspace = p.workspace_root.map(std::path::PathBuf::from);
            let report = t
                .stage("eval", &mut budget, |b| {
                    crate::vm::eval_source(&p.source, workspace, b)
                })
                .map_err(|e| e.to_string())?;
            crate::vm::trace_eval(t, &report);
            to_json(report)
        })
    }
}
