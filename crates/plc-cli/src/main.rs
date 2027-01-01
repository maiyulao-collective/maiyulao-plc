//! Headless CLI and official `rmcp` stdio MCP server for `maiyulao-plc`.
//!
//! Every subcommand runs on the Wave 2 pipeline (`plc_io::load_project_ir` /
//! `SemIrCache` → frozen `SemIR` → `lint_semir` / `render_semir_*` /
//! `run_semir_scenario` / `export_ld_smtlib_from_semir`) with one explicit
//! `FuelBudget` per request. `decompile` / `eval` / `sdk-dts` / `sdk-help`
//! bridge the `plc-vm` build SDK (`eval` needs the `js-vm` feature and
//! otherwise exits 2 with `TOOL_UNAVAILABLE`). Exit codes (`docs/ARCHITECTURE_SPEC_V1.md` §7.2):
//! `0` ok, `1` gate / diff / assertion / IronPLC check failed, `2` arguments,
//! parse, `LOSSY_REFUSED`, `BUDGET_EXCEEDED`, invalid scenario or unavailable tool.

mod engine;
mod logging;
mod mcp;
mod replay;
mod trace;
mod vm;

use anyhow::{bail, Context, Result};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use engine::{
    apply_dt_ms, export_exit_code, export_st_report, load_project_view_traced, parse_dialect,
    parse_dt_ms, parse_naming_profile, render_to_dir, scenario_error, smt_report, smt_target_pou,
    summarize_traced, verify_exit_code, verify_report, Engine, LoadConfig,
};
use logging::{Format, Level, LogConfig};
use plc_io::export_plcopen_xml;
use plc_ir::PlcErrorCode;
use plc_ir::{DialectProfile, FuelBudget, Severity};
use plc_lint::{diff_projects, export_ld_smtlib_from_semir, lint_semir, NamingProfile};
use plc_sim::{
    export_project_st_with_warnings, probe_ironplc, run_semir_scenario, verify_st_with_ironplc,
    Scenario, ScenarioReport,
};
use rmcp::ServiceExt;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;
use trace::RequestTrace;

#[derive(Debug, Parser)]
#[command(
    name = "maiyulao-plc",
    version,
    about = "Headless AI-native PLC core engine"
)]
struct Cli {
    #[command(flatten)]
    load: LoadArgs,
    #[command(flatten)]
    log: LogArgs,
    #[command(subcommand)]
    command: Commands,
}

/// Runtime logging options (logs only ever go to stderr / `--log-file`).
#[derive(Debug, Clone, Default, Args)]
struct LogArgs {
    /// Minimum log level (default: `PLC_LOG`, else `RUST_LOG`, else warn).
    #[arg(long, global = true, value_enum)]
    log_level: Option<Level>,
    /// stderr log format (default: json for `mcp` / non-TTY, pretty on a terminal).
    #[arg(long, global = true, value_enum)]
    log_format: Option<Format>,
    /// Also append JSON log lines to this file (rotated at 64 MiB, 5 kept).
    #[arg(long, global = true)]
    log_file: Option<PathBuf>,
}

/// Load options accepted by every subcommand (and used as `mcp` server defaults).
#[derive(Debug, Clone, Default, Args)]
struct LoadArgs {
    /// Explicit dialect (iec_strict | siemens_s7 | rockwell_logix | twin_cat3);
    /// default: inferred from the source format.
    #[arg(long, global = true, value_parser = parse_dialect)]
    dialect: Option<DialectProfile>,
    /// Refuse lossy imports (exit 2 with LOSSY_REFUSED on any Warning/Error ledger entry).
    #[arg(long, global = true)]
    strict_lossy: bool,
    /// Step budget of the request's FuelBudget (exit 2 with BUDGET_EXCEEDED when exhausted).
    #[arg(long, global = true, value_parser = clap::value_parser!(u64).range(1..))]
    fuel_steps: Option<u64>,
}

impl LoadArgs {
    fn config(&self) -> LoadConfig {
        LoadConfig {
            dialect: self.dialect,
            strict_lossy: self.strict_lossy,
            fuel_steps: self.fuel_steps,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect any supported PLC file and print summary + canonical text as JSON.
    Inspect { file: PathBuf },
    /// Convert a PLC file into canonical IR JSON or PLCopen TC6 XML.
    Convert {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, value_enum, default_value = "json")]
        to: ExportFormat,
    },
    /// Render POU diagrams to structured SVG, bbox layout JSON, canonical text, and optional PNG.
    Render {
        input: PathBuf,
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long)]
        pou: Option<String>,
        #[arg(long)]
        png: bool,
    },
    /// Run static analysis rules (PLC001-PLC021) and exit 1 when findings exceed threshold.
    Lint {
        input: PathBuf,
        #[arg(long, value_enum, default_value = "error")]
        fail_on: FailThreshold,
        /// Opt-in PLC018 naming profile (none | plcopen | twincat).
        #[arg(long, default_value = "none", value_parser = parse_naming_profile)]
        naming_profile: NamingProfile,
    },
    /// Rung-level semantic diff between two PLC files (exit 1 when changed).
    Diff { before: PathBuf, after: PathBuf },
    /// Honestly probe host for optional external IronPLC CLI binaries.
    SimProbe,
    /// Export a PLC file as IEC 61131-3 Structured Text (LD lowered deterministically;
    /// unsupported bodies become TODO comments and are listed as warnings).
    ExportSt {
        input: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Also run a real local `ironplcc check` on the exported ST (exit 1 when it fails;
        /// reports `available: false` when IronPLC is not installed).
        #[arg(long)]
        verify_ironplc: bool,
    },
    /// Export a Ladder POU as an SMT-LIB2 single-scan transition skeleton (no solver is run).
    ExportSmt {
        input: PathBuf,
        /// Ladder POU to export (default: the project's only Ladder POU).
        #[arg(long)]
        pou: Option<String>,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Export ST and check it with a real local `ironplcc` (exit 0 passed, 1 failed,
    /// 2 when IronPLC is unavailable and nothing was verified).
    VerifyIronplc { input: PathBuf },
    /// Run a multi-scan Ladder stimulus scenario (JSON) and exit 1 when an expectation fails.
    SimRun {
        input: PathBuf,
        #[arg(long)]
        scenario: PathBuf,
        /// Scenario-level virtual scan period in ms (1..=86400000); per-scan `dt_ms` still wins.
        #[arg(long, value_parser = parse_dt_ms)]
        dt_ms: Option<u64>,
    },
    /// Decompile a PLC file into replayable `plc_stdlib.js` builder code (JSON report
    /// with `code` and an honest `loss_report`; `eval` of the code rebuilds the same
    /// semantic fingerprint).
    Decompile {
        input: PathBuf,
        /// Also write the builder code to this `.js` file.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Exit 2 with UNSUPPORTED_CONSTRUCT instead of reporting non-replayable constructs.
        #[arg(long)]
        strict: bool,
        /// Leave rung comments out of the code (they are not part of the fingerprint).
        #[arg(long)]
        no_comments: bool,
    },
    /// Run a JS/TS build script in the sandboxed VM (needs the `js-vm` feature; otherwise
    /// exits 2 with TOOL_UNAVAILABLE) and report the semantic fingerprint of every project it built.
    Eval {
        script: PathBuf,
        /// The only directory `plc.open` / `p.save` may access (default: no file access).
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Print the `plc` SDK TypeScript declarations (`plc_compiler.d.ts`).
    SdkDts,
    /// Print the compact `plc.help()` SDK catalog.
    SdkHelp,
    /// Run official rmcp stdio MCP server for AI agents (global flags become tool defaults).
    Mcp,
    /// Print runtime diagnostics, or (with `--replay`) read-only replay a
    /// `MAIYULAO_PLC_TRACE_JSONL` journal (exit 2 when it is damaged).
    Doctor {
        /// JSONL flight-recorder journal to replay (never modified).
        #[arg(long)]
        replay: Option<PathBuf>,
        /// Only the request with this trace id.
        #[arg(long, requires = "replay")]
        trace_id: Option<String>,
        /// Only requests with a `trace.node` of this POU (ASCII case-insensitive).
        #[arg(long, requires = "replay")]
        pou: Option<String>,
        /// Only requests with a `trace.node` whose `node_id` or `tag` is exactly this.
        #[arg(long, requires = "replay")]
        node: Option<String>,
        /// Skip this many selected events.
        #[arg(long, default_value_t = 0, requires = "replay")]
        offset: u64,
        /// Events per page (1..=1000).
        #[arg(long, default_value_t = replay::MAX_PAGE_EVENTS, requires = "replay",
              value_parser = clap::value_parser!(u64).range(1..=1000))]
        limit: u64,
        /// Print JSON instead of a human summary.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ExportFormat {
    Json,
    Plcopen,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FailThreshold {
    Error,
    Warning,
    Info,
    Never,
}

pub(crate) fn load_scenario_file(path: &Path) -> Result<Scenario> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read scenario {}", path.display()))?;
    Scenario::from_json(&text)
        .with_context(|| format!("invalid scenario JSON in {}", path.display()))
}

/// Run `scenario` on the frozen snapshot of `project_path` (dialect-aware engine).
fn simulate_scenario(
    engine: &mut Engine,
    project_path: &Path,
    scenario: &Scenario,
    cfg: &LoadConfig,
    budget: &mut FuelBudget,
    trace: &mut RequestTrace,
) -> Result<ScenarioReport> {
    let sem = engine
        .semir_traced(project_path, cfg, budget, trace)
        .with_context(|| format!("failed to load {}", project_path.display()))?;
    let report = trace.stage("sim", budget, |b| {
        run_semir_scenario(&sem, scenario, b).map_err(scenario_error)
    })?;
    trace_sim(trace, &report);
    Ok(report)
}

/// `sim` lineage: every failed expectation is a `flagged` tag.
pub(crate) fn trace_sim(trace: &mut RequestTrace, report: &ScenarioReport) {
    trace.nodes_of("sim", &report.mismatches, "flagged");
    trace.nodes_of("sim", &report.value_mismatches, "flagged");
}

/// Run the real local `ironplcc` check as an `ironplc` step.
pub(crate) fn traced_ironplc(
    trace: &mut RequestTrace,
    budget: &FuelBudget,
    source: &str,
) -> plc_sim::IronPlcVerifyResult {
    let (start, before) = (Instant::now(), (budget.remaining_steps, budget.max_bytes));
    let verify = verify_st_with_ironplc(source);
    let code = match verify.passed {
        Some(true) => None,
        Some(false) => Some(PlcErrorCode::VerifyFailed),
        None => Some(PlcErrorCode::ToolUnavailable),
    };
    trace.record_step("ironplc", start, None, before, budget, code, Value::Null);
    verify
}

/// Exit code for `sim-run`: 0 when every expectation held, 1 otherwise.
fn scenario_exit_code(report: &ScenarioReport) -> u8 {
    if report.passed {
        0
    } else {
        1
    }
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let matches = Cli::command().get_matches();
    let name = matches.subcommand_name().unwrap_or_default().to_string();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let mcp = matches!(cli.command, Commands::Mcp);
    logging::init(&LogConfig::resolve(
        cli.log.log_level,
        cli.log.log_format,
        cli.log.log_file.clone(),
        mcp,
    ));
    trace::init_from_env();
    if mcp {
        return match serve_mcp(cli.load.config()).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                logging::error("mcp", &format!("error: {err:#}"), logging::fields([]));
                ExitCode::from(2)
            }
        };
    }
    // Never append to the journal being replayed.
    let canonical = |p: &Path| fs::canonicalize(p).ok();
    let replaying_journal = match &cli.command {
        Commands::Doctor {
            replay: Some(path), ..
        } => trace::journal_path().is_some_and(|j| canonical(j) == canonical(path)),
        _ => false,
    };
    let mut trace = RequestTrace::begin_with(&name, "cli", None, !replaying_journal);
    match run(cli, &mut trace) {
        Ok((code, error)) => {
            trace.end(code, error, None);
            ExitCode::from(code)
        }
        Err(err) => {
            let code = trace::TraceCode::trace_code(&err);
            trace.end(2, code, Some(&format!("error: {err:#}")));
            ExitCode::from(2)
        }
    }
}

async fn serve_mcp(cfg: LoadConfig) -> Result<()> {
    let f = logging::fields([("trace_enabled", Value::Bool(trace::is_enabled()))]);
    let msg = "stdio MCP server starting (stdout carries JSON-RPC only)";
    logging::info("mcp", msg, f);
    let server = mcp::PlcMcpServer::new(cfg);
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .context("failed to start rmcp stdio server")?;
    service.waiting().await.context("MCP server task error")?;
    Ok(())
}

/// `doctor` without `--replay`: honest local runtime diagnostics.
fn doctor_report() -> Value {
    let probe = probe_ironplc();
    let trace_path_set = std::env::var_os(trace::ENV_TRACE_JSONL).is_some_and(|p| !p.is_empty());
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "js_vm_available": plc_vm::js_vm_available(),
        "ironplcc_available": probe.compiler_path.is_some(),
        "ironplcvm_available": probe.vm_path.is_some(),
        "ironplc_detail": probe.detail,
        "trace_enabled": trace::is_enabled(),
        "trace_path_set": trace_path_set,
        "trace_node_limit": trace::node_limit(),
        "log_level": logging::level().as_str(),
        "vendor_ide_tested": false,
    })
}

/// Outcome of a subcommand: exit code and the canonical code of a non-zero exit.
type RunOutcome = (u8, Option<PlcErrorCode>);

fn run(cli: Cli, t: &mut RequestTrace) -> Result<RunOutcome> {
    let cfg = cli.load.config();
    let mut budget = cfg.budget();
    let mut engine = Engine::default();
    let ok = Ok((0, None));
    match cli.command {
        Commands::Inspect { file } => {
            let sem = engine
                .semir_traced(&file, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", file.display()))?;
            print_json(&summarize_traced(&sem, &mut budget, t)?)?;
            ok
        }
        Commands::Convert { input, output, to } => {
            let proj = load_project_view_traced(&input, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", input.display()))?;
            let detail = json!({ "format": format!("{to:?}") });
            let out = t.stage_detail("export", detail, &mut budget, |_| -> Result<String> {
                Ok(match to {
                    ExportFormat::Json => proj.to_canonical_json()?,
                    ExportFormat::Plcopen => export_plcopen_xml(&proj)?,
                })
            })?;
            fs::write(&output, out)
                .with_context(|| format!("failed to write {}", output.display()))?;
            print_json(&json!({
                "ok": true,
                "output": output.display().to_string(),
                "warnings": proj.warnings,
            }))?;
            ok
        }
        Commands::Render {
            input,
            out_dir,
            pou,
            png,
        } => {
            let sem = engine
                .semir_traced(&input, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", input.display()))?;
            let reports = render_to_dir(&sem, &out_dir, pou.as_deref(), png, &mut budget, t)?;
            if reports.is_empty() {
                bail!("no matching POU found to render");
            }
            print_json(&reports)?;
            ok
        }
        Commands::Lint {
            input,
            fail_on,
            naming_profile,
        } => {
            let sem = engine
                .semir_traced(&input, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", input.display()))?;
            let report = t.stage("lint", &mut budget, |b| lint_semir(&sem, naming_profile, b))?;
            t.nodes_of("lint", &report.findings, "flagged");
            let failed = match fail_on {
                FailThreshold::Error => report.exceeds(Severity::Error),
                FailThreshold::Warning => report.exceeds(Severity::Warning),
                FailThreshold::Info => report.exceeds(Severity::Info),
                FailThreshold::Never => false,
            };
            print_json(&report)?;
            Ok((u8::from(failed), None))
        }
        Commands::Diff { before, after } => {
            let a = load_project_view_traced(&before, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", before.display()))?;
            let b = load_project_view_traced(&after, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", after.display()))?;
            let report = t.stage_ok("lint", json!({"op": "diff"}), &budget, || {
                diff_projects(&a, &b)
            });
            print_json(&report)?;
            Ok((u8::from(report.changed), None))
        }
        Commands::SimProbe => {
            let probe = t.stage_ok("ironplc", Value::Null, &budget, probe_ironplc);
            print_json(&probe)?;
            ok
        }
        Commands::ExportSt {
            input,
            output,
            verify_ironplc,
        } => {
            let proj = load_project_view_traced(&input, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", input.display()))?;
            let export = t.stage_ok("export", Value::Null, &budget, || {
                export_project_st_with_warnings(&proj)
            });
            t.nodes_of("export", &export.warnings, "dropped");
            let verify = verify_ironplc.then(|| traced_ironplc(t, &budget, &export.source));
            match &output {
                Some(path) => {
                    fs::write(path, &export.source)
                        .with_context(|| format!("failed to write {}", path.display()))?;
                    print_json(&export_st_report(
                        &export,
                        Some(path.as_path()),
                        verify.as_ref(),
                    ))?;
                }
                None => {
                    print!("{}", export.source);
                    logging::stderr_report(&export_st_report(&export, None, verify.as_ref()));
                }
            }
            let code = export_exit_code(verify.as_ref());
            Ok((code, (code == 1).then_some(PlcErrorCode::VerifyFailed)))
        }
        Commands::ExportSmt { input, pou, output } => {
            let sem = engine
                .semir_traced(&input, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", input.display()))?;
            let target = smt_target_pou(&sem, pou.as_deref())?;
            let detail = json!({ "format": "smtlib2", "pou": target });
            let smt = t.stage_detail("export", detail, &mut budget, |b| {
                export_ld_smtlib_from_semir(&sem, &target, b)
            })?;
            match &output {
                Some(path) => {
                    fs::write(path, &smt)
                        .with_context(|| format!("failed to write {}", path.display()))?;
                    print_json(&smt_report(&sem, &target, Some(path.as_path()), &smt))?;
                }
                None => {
                    print!("{smt}");
                    logging::stderr_report(&smt_report(&sem, &target, None, &smt));
                }
            }
            ok
        }
        Commands::VerifyIronplc { input } => {
            let proj = load_project_view_traced(&input, &cfg, &mut budget, t)
                .with_context(|| format!("failed to load {}", input.display()))?;
            let export = t.stage_ok("export", Value::Null, &budget, || {
                export_project_st_with_warnings(&proj)
            });
            t.nodes_of("export", &export.warnings, "dropped");
            let verify = traced_ironplc(t, &budget, &export.source);
            print_json(&verify_report(&export, &verify))?;
            let code = verify_exit_code(&verify);
            let error = match code {
                1 => Some(PlcErrorCode::VerifyFailed),
                2 => Some(PlcErrorCode::ToolUnavailable),
                _ => None,
            };
            Ok((code, error))
        }
        Commands::SimRun {
            input,
            scenario,
            dt_ms,
        } => {
            let mut scenario = load_scenario_file(&scenario)?;
            apply_dt_ms(&mut scenario, dt_ms)?;
            let report = simulate_scenario(&mut engine, &input, &scenario, &cfg, &mut budget, t)?;
            print_json(&report)?;
            let code = scenario_exit_code(&report);
            Ok((code, (code == 1).then_some(PlcErrorCode::SimAssertFailed)))
        }
        Commands::Decompile {
            input,
            output,
            strict,
            no_comments,
        } => {
            let opts = plc_vm::DecompileOpts {
                emit_comments: !no_comments,
                strict,
            };
            let out = vm::decompile_file(&mut engine, &input, &cfg, &opts, &mut budget, t)
                .with_context(|| format!("failed to decompile {}", input.display()))?;
            if let Some(path) = &output {
                fs::write(path, &out.code)
                    .with_context(|| format!("failed to write {}", path.display()))?;
            }
            print_json(&out)?;
            ok
        }
        Commands::Eval { script, workspace } => {
            let source = fs::read_to_string(&script)
                .with_context(|| format!("failed to read script {}", script.display()))?;
            let report = t
                .stage("eval", &mut budget, |b| {
                    vm::eval_source(&source, workspace, b)
                })
                .with_context(|| format!("failed to evaluate {}", script.display()))?;
            vm::trace_eval(t, &report);
            print_json(&report)?;
            ok
        }
        Commands::SdkDts => {
            print!("{}", plc_vm::DTS);
            ok
        }
        Commands::SdkHelp => {
            print!("{}", plc_vm::HELP);
            ok
        }
        Commands::Doctor {
            replay: None, json, ..
        } => {
            let report = doctor_report();
            if json {
                print_json(&report)?;
            } else if let Some(map) = report.as_object() {
                for (k, v) in map {
                    println!("{k}: {v}");
                }
            }
            ok
        }
        Commands::Doctor {
            replay: Some(path),
            trace_id,
            pou,
            node,
            offset,
            limit,
            json,
        } => {
            let q = replay::ReplayQuery {
                trace_id,
                pou,
                node,
                offset,
                limit,
            };
            match replay::replay(&path, &q) {
                Ok(report) if json => print_json(&report)?,
                Ok(report) => print!("{}", replay::human_summary(&report)),
                Err(e) => {
                    if json {
                        print_json(&json!({
                            "schema_version": replay::REPLAY_SCHEMA_VERSION,
                            "ok": false,
                            "error_code": e.code,
                            "message": e.message,
                        }))?;
                    }
                    return Err(anyhow::Error::new(e).context("doctor --replay"));
                }
            }
            ok
        }
        Commands::Mcp => bail!("`mcp` is served by main()"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{check_dt_ms, MAX_DT_MS};
    use crate::mcp::{LintParam, LoadParams, PathParam, PlcMcpServer, SimRunParam};
    use plc_ir::{CoilKind, ContactKind, LdNode, Pou, PouBody, PouKind, PouLanguage, Rung};
    use plc_ir::{PlcErrorCode, Project, SourceFormat};
    use rmcp::handler::server::wrapper::Parameters;
    use rmcp::model::RequestMetaObject;
    use std::sync::Arc;

    fn seal_in_project() -> Project {
        let mut proj = Project::new("Motor", SourceFormat::IrJson);
        proj.pous.push(Pou {
            name: "Main".into(),
            kind: PouKind::Program,
            language: PouLanguage::Ld,
            return_type: None,
            variables: Vec::new(),
            body: PouBody::Ladder(vec![Rung {
                number: 0,
                comment: None,
                raw_text: None,
                root: LdNode::Series {
                    items: vec![
                        LdNode::Parallel {
                            branches: vec![
                                LdNode::Contact {
                                    id: "c1".into(),
                                    operand: "Start".into(),
                                    contact_kind: ContactKind::Normal,
                                },
                                LdNode::Contact {
                                    id: "c2".into(),
                                    operand: "Motor".into(),
                                    contact_kind: ContactKind::Normal,
                                },
                            ],
                        },
                        LdNode::Contact {
                            id: "c3".into(),
                            operand: "Stop".into(),
                            contact_kind: ContactKind::Negated,
                        },
                        LdNode::Coil {
                            id: "q1".into(),
                            operand: "Motor".into(),
                            coil_kind: CoilKind::Normal,
                        },
                    ],
                },
            }]),
            span: None,
        });
        proj
    }

    fn write_project(dir: &Path) -> PathBuf {
        let path = dir.join("motor.json");
        fs::write(&path, seal_in_project().to_canonical_json().unwrap()).unwrap();
        path
    }

    fn write_scenario(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("scenario.json");
        fs::write(&path, body).unwrap();
        path
    }

    fn simulate(project: &Path, sc: &Scenario) -> Result<ScenarioReport> {
        let cfg = LoadConfig::default();
        simulate_scenario(
            &mut Engine::default(),
            project,
            sc,
            &cfg,
            &mut cfg.budget(),
            &mut RequestTrace::disabled("test"),
        )
    }

    #[test]
    fn sim_run_passing_scenario_exits_zero() {
        let dir = tempfile::tempdir().unwrap();
        let project = write_project(dir.path());
        let scenario = write_scenario(
            dir.path(),
            r#"{"pou":"Main","initial":{"Stop":false},"scans":[
                {"inputs":{"Start":true},"expect":{"Motor":true}},
                {"inputs":{"Start":false},"expect":{"Motor":true}},
                {"inputs":{"Stop":true},"expect":{"Motor":false}}
            ]}"#,
        );
        let sc = load_scenario_file(&scenario).unwrap();
        let report = simulate(&project, &sc).unwrap();
        assert!(report.passed, "{report:?}");
        assert_eq!(scenario_exit_code(&report), 0);
        assert_eq!(report.verified_by, ["plc_sim"]);
        assert!(!report.vendor_ide_tested);
        assert_eq!(report.dialect, Some(DialectProfile::IecStrict));
    }

    #[test]
    fn sim_run_failing_scenario_exits_one_with_location() {
        let dir = tempfile::tempdir().unwrap();
        let project = write_project(dir.path());
        let scenario = write_scenario(
            dir.path(),
            r#"{"pou":"Main","scans":[
                {"inputs":{"Start":true},"expect":{"Motor":true}},
                {"inputs":{"Start":false,"Stop":true},"expect":{"Motor":true}}
            ]}"#,
        );
        let sc = load_scenario_file(&scenario).unwrap();
        let report = simulate(&project, &sc).unwrap();
        assert_eq!(scenario_exit_code(&report), 1);
        assert_eq!(report.failed_scan, Some(2));
        assert_eq!(report.mismatches[0].tag, "Motor");
    }

    #[test]
    fn sim_run_errors_are_not_reported_as_assertion_results() {
        let dir = tempfile::tempdir().unwrap();
        let project = write_project(dir.path());
        let missing_pou = Scenario::from_json(r#"{"pou":"Nope"}"#).unwrap();
        let err = simulate(&project, &missing_pou).unwrap_err();
        let plc = err.downcast_ref::<plc_ir::PlcError>().unwrap();
        assert_eq!(plc.code, PlcErrorCode::InvalidArgs);
        let bad = write_scenario(dir.path(), r#"{"scans":[]}"#);
        assert!(load_scenario_file(&bad).is_err());
    }

    #[test]
    fn budget_exhaustion_is_budget_exceeded_and_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let project = write_project(dir.path());
        let mut engine = Engine::default();
        let tiny = LoadConfig {
            fuel_steps: Some(1),
            ..LoadConfig::default()
        };
        let err = engine
            .semir(&project, &tiny, &mut tiny.budget())
            .unwrap_err();
        assert_eq!(err.code, PlcErrorCode::BudgetExceeded);
        assert_eq!(engine.cached_snapshots(), 0);
        let cfg = LoadConfig::default();
        assert!(engine.semir(&project, &cfg, &mut cfg.budget()).is_ok());
        assert_eq!(engine.cached_snapshots(), 1);
    }

    #[test]
    fn engine_cache_is_keyed_by_bytes_and_options() {
        let dir = tempfile::tempdir().unwrap();
        let project = write_project(dir.path());
        let mut engine = Engine::default();
        let cfg = LoadConfig::default();
        let a = engine.semir(&project, &cfg, &mut cfg.budget()).unwrap();
        let b = engine.semir(&project, &cfg, &mut cfg.budget()).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(engine.stats().hits, 1);
        assert_eq!(engine.stats().misses, 1);
        assert_eq!(a.name(), "Motor");

        // Another dialect is another snapshot.
        let logix = LoadConfig {
            dialect: Some(DialectProfile::RockwellLogix),
            ..cfg
        };
        let c = engine.semir(&project, &logix, &mut logix.budget()).unwrap();
        assert_eq!(c.dialect(), DialectProfile::RockwellLogix);
        assert_eq!(engine.stats().misses, 2);

        // Editing the file changes the key: never served stale.
        let mut edited = seal_in_project();
        edited.name = "Edited".into();
        fs::write(&project, edited.to_canonical_json().unwrap()).unwrap();
        let d = engine.semir(&project, &cfg, &mut cfg.budget()).unwrap();
        assert_eq!(d.name(), "Edited");
        assert_eq!(engine.stats().misses, 3);

        // Disabled cache keeps working, never stores.
        let mut off = Engine::new(0);
        assert!(off.semir(&project, &cfg, &mut cfg.budget()).is_ok());
        assert_eq!(off.cached_snapshots(), 0);
        assert_eq!(off.max_bytes(), 0);
    }

    #[test]
    fn missing_file_is_io_error_with_path() {
        let mut engine = Engine::default();
        let cfg = LoadConfig::default();
        let err = engine
            .semir(
                Path::new("/definitely/missing.L5X"),
                &cfg,
                &mut cfg.budget(),
            )
            .unwrap_err();
        assert_eq!(err.code, PlcErrorCode::IoError);
        assert_eq!(err.path.as_deref(), Some("/definitely/missing.L5X"));
    }

    #[test]
    fn mcp_server_reuses_semir_cache_across_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let project = write_project(dir.path());
        let path = project.display().to_string();
        let server = PlcMcpServer::new(LoadConfig::default());

        let summary = server
            .plc_inspect(
                Parameters(PathParam {
                    path: path.clone(),
                    load: LoadParams::default(),
                }),
                RequestMetaObject::default(),
            )
            .unwrap();
        assert_eq!(summary.0.dialect, "iec_strict");
        let lint = server
            .plc_lint(
                Parameters(LintParam {
                    path: path.clone(),
                    naming_profile: Some("plcopen".into()),
                    load: LoadParams::default(),
                }),
                RequestMetaObject::default(),
            )
            .unwrap();
        assert_eq!(lint.0["project"], "Motor");
        let sim = server
            .plc_sim_run(
                Parameters(SimRunParam {
                    input: path.clone(),
                    scenario_path: None,
                    scenario: Some(serde_json::json!({
                        "pou": "Main",
                        "scans": [{"inputs": {"Start": true}, "expect": {"Motor": true}}]
                    })),
                    dt_ms: Some(50),
                    load: LoadParams::default(),
                }),
                RequestMetaObject::default(),
            )
            .unwrap();
        assert_eq!(sim.0["passed"], true);
        assert_eq!(sim.0["traces"][0]["dt_ms"], 50);

        let (stats, entries) = server.cache_stats();
        assert_eq!(stats.misses, 1, "{stats:?}");
        assert_eq!(stats.hits, 2, "{stats:?}");
        assert_eq!(entries, 1);

        // Per-call options override the defaults and form their own snapshot.
        let s7 = server
            .plc_inspect(
                Parameters(PathParam {
                    path: path.clone(),
                    load: LoadParams {
                        dialect: Some("s7".into()),
                        strict_lossy: None,
                    },
                }),
                RequestMetaObject::default(),
            )
            .unwrap();
        assert_eq!(s7.0.dialect, "siemens_s7");
        assert_eq!(server.cache_stats().1, 2);

        // Bad option values are INVALID_ARGS, not silent defaults.
        let bad = server.plc_lint(
            Parameters(LintParam {
                path: path.clone(),
                naming_profile: Some("hungarian".into()),
                load: LoadParams::default(),
            }),
            RequestMetaObject::default(),
        );
        assert!(matches!(bad, Err(e) if e.starts_with("INVALID_ARGS")));
        let bad = server.plc_sim_run(
            Parameters(SimRunParam {
                input: path,
                scenario_path: None,
                scenario: Some(serde_json::json!({"pou": "Main"})),
                dt_ms: Some(0),
                load: LoadParams::default(),
            }),
            RequestMetaObject::default(),
        );
        assert!(matches!(bad, Err(e) if e.starts_with("INVALID_ARGS")));
    }

    #[test]
    fn export_st_report_and_exit_code() {
        let export = export_project_st_with_warnings(&seal_in_project());
        assert!(export
            .source
            .contains("Motor := (Start OR Motor) AND NOT Stop;"));
        let report = export_st_report(&export, Some(Path::new("out.st")), None);
        assert_eq!(report["output"], "out.st");
        assert_eq!(report["warning_count"], 0);
        assert!(report["ironplc"].is_null());
        assert_eq!(report["verified_by"], serde_json::json!([]));
        assert_eq!(report["vendor_ide_tested"], false);
        assert_eq!(export_exit_code(None), 0);
        let mut verify = verify_st_with_ironplc(&export.source);
        assert!(!verify.vendor_ide_tested);
        let vr = verify_report(&export, &verify);
        assert_eq!(vr["vendor_ide_tested"], false);
        if !verify.available {
            assert_eq!(verify.passed, None);
            assert!(verify.verified_by.is_empty());
            assert_eq!(export_exit_code(Some(&verify)), 0);
            assert_eq!(verify_exit_code(&verify), 2);
            assert_eq!(vr["error_code"], "TOOL_UNAVAILABLE");
            assert_eq!(vr["ok"], false);
        }
        verify.passed = Some(false);
        assert_eq!(export_exit_code(Some(&verify)), 1);
        assert_eq!(verify_exit_code(&verify), 1);
        assert_eq!(
            verify_report(&export, &verify)["error_code"],
            "VERIFY_FAILED"
        );
        verify.passed = Some(true);
        assert_eq!(verify_exit_code(&verify), 0);
        assert!(verify_report(&export, &verify)["error_code"].is_null());
    }

    #[test]
    fn dialect_and_naming_parsers() {
        for d in DialectProfile::ALL {
            assert_eq!(parse_dialect(d.as_str()), Ok(d));
            assert_eq!(parse_dialect(&d.as_str().to_ascii_uppercase()), Ok(d));
        }
        assert_eq!(parse_dialect("S7"), Ok(DialectProfile::SiemensS7));
        assert_eq!(parse_dialect(" twin-cat-3 "), Ok(DialectProfile::TwinCat3));
        assert_eq!(parse_dialect("Logix"), Ok(DialectProfile::RockwellLogix));
        assert!(parse_dialect("").is_err());
        assert!(parse_dialect("codesys").is_err());
        assert_eq!(parse_naming_profile("PLCopen"), Ok(NamingProfile::PlcOpen));
        assert_eq!(parse_naming_profile("twin_cat"), Ok(NamingProfile::TwinCat));
        assert!(parse_naming_profile("hungarian").is_err());
    }

    #[test]
    fn view_body_text_extracts_body_section() {
        use crate::engine::view_body_text;
        let text = "POU Main (Ld) id=MAIN\nRung 0: XIC(A) OTE(B)\n-- nodes --\n[n0] XIC \"A\" rung=0\n-- marks --\n";
        assert_eq!(view_body_text(text), "Rung 0: XIC(A) OTE(B)");
        let multi =
            "POU P (St) id=P\nPROGRAM P\n-- nodes -- x\nEND_PROGRAM\n-- nodes --\n-- marks --\n";
        assert_eq!(
            view_body_text(multi),
            "PROGRAM P\n-- nodes -- x\nEND_PROGRAM"
        );
        let empty = "POU E (St) id=E\n\n-- nodes --\n-- marks --\n";
        assert_eq!(view_body_text(empty), "");
        assert_eq!(view_body_text("legacy text"), "legacy text");
        assert_eq!(view_body_text(""), "");
    }

    #[test]
    fn ledger_warning_keeps_legacy_shape() {
        use crate::engine::warning_value;
        use plc_ir::{DegradedEntry, LossyKind};
        let entry = |reason: &str| DegradedEntry {
            kind: LossyKind::Dropped,
            code: PlcErrorCode::UnsupportedConstruct,
            path: "pous/Main".into(),
            reason: reason.into(),
            severity: Severity::Warning,
        };
        let w = warning_value(&entry("[L5X_EDGE_DROPPED] edge memory dropped"));
        assert_eq!(w["code"], "L5X_EDGE_DROPPED");
        assert_eq!(w["message"], "edge memory dropped");
        assert_eq!(w["error_code"], "UNSUPPORTED_CONSTRUCT");
        assert_eq!(w["path"], "pous/Main");
        assert_eq!(
            w["severity"],
            serde_json::to_value(Severity::Warning).unwrap()
        );
        for plain in [
            "dialect override",
            "[] empty",
            "[a b] spaced",
            "[UNCLOSED reason",
            "",
        ] {
            let w = warning_value(&entry(plain));
            assert_eq!(w["code"], "UNSUPPORTED_CONSTRUCT", "{plain}");
            assert_eq!(w["message"], plain);
        }
    }

    #[test]
    fn dt_ms_bounds() {
        assert!(check_dt_ms(0).is_err());
        assert_eq!(check_dt_ms(1).ok(), Some(1));
        assert_eq!(check_dt_ms(MAX_DT_MS).ok(), Some(MAX_DT_MS));
        assert!(check_dt_ms(MAX_DT_MS + 1).is_err());
        assert!(parse_dt_ms("-1").is_err());
        assert!(parse_dt_ms("abc").is_err());
        let mut sc = Scenario::default();
        apply_dt_ms(&mut sc, None).unwrap();
        assert_eq!(sc.dt_ms, None);
        apply_dt_ms(&mut sc, Some(250)).unwrap();
        assert_eq!(sc.dt_ms, Some(250));
        assert_eq!(
            apply_dt_ms(&mut sc, Some(0)).unwrap_err().code,
            PlcErrorCode::InvalidArgs
        );
    }

    #[test]
    fn cli_parses_m12b_vm_subcommands() {
        let cli = Cli::try_parse_from([
            "maiyulao-plc",
            "decompile",
            "in.L5X",
            "-o",
            "out.js",
            "--strict",
            "--no-comments",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Decompile {
                strict: true,
                no_comments: true,
                output: Some(_),
                ..
            }
        ));
        let cli =
            Cli::try_parse_from(["maiyulao-plc", "eval", "s.js", "--workspace", "ws"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Eval {
                workspace: Some(_),
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["maiyulao-plc", "sdk-dts"])
                .unwrap()
                .command,
            Commands::SdkDts
        ));
        assert!(matches!(
            Cli::try_parse_from(["maiyulao-plc", "sdk-help"])
                .unwrap()
                .command,
            Commands::SdkHelp
        ));
        assert!(Cli::try_parse_from(["maiyulao-plc", "eval"]).is_err());
    }

    #[test]
    fn decompile_file_and_eval_source_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_project(dir.path());
        let mut engine = Engine::default();
        let cfg = LoadConfig::default();
        let mut budget = cfg.budget();
        let out = vm::decompile_file(
            &mut engine,
            &path,
            &cfg,
            &plc_vm::DecompileOpts::default(),
            &mut budget,
            &mut RequestTrace::disabled("test"),
        )
        .unwrap();
        assert!(out.loss_report.fingerprint_exact);
        assert!(
            out.code.contains("plc.ld.xio(\"Stop\", \"c3\")"),
            "{}",
            out.code
        );
        let ev = vm::eval_source(&out.code, None, &mut cfg.budget());
        if plc_vm::js_vm_available() {
            let ev = ev.unwrap();
            assert_eq!(
                ev.projects[0].semantic_fingerprint.as_deref(),
                Some(out.meta.semantic_fingerprint.as_str())
            );
        } else {
            assert_eq!(
                ev.err().map(|e| e.code),
                Some(PlcErrorCode::ToolUnavailable)
            );
        }
    }

    #[test]
    fn mcp_decompile_and_eval_tools() {
        use crate::mcp::{DecompileParam, EvalParam};
        let dir = tempfile::tempdir().unwrap();
        let path = write_project(dir.path());
        let server = PlcMcpServer::new(LoadConfig::default());
        let dec = server
            .plc_decompile(
                Parameters(DecompileParam {
                    path: path.display().to_string(),
                    strict: Some(true),
                    emit_comments: None,
                    load: LoadParams::default(),
                }),
                RequestMetaObject::default(),
            )
            .unwrap()
            .0;
        assert_eq!(dec["loss_report"]["fingerprint_exact"], true);
        let ev = server.plc_eval(
            Parameters(EvalParam {
                source: dec["code"].as_str().unwrap().to_string(),
                workspace_root: None,
            }),
            RequestMetaObject::default(),
        );
        let js_vm = plc_vm::js_vm_available();
        match ev {
            Ok(v) => {
                assert!(js_vm, "eval must not succeed without js-vm");
                assert_eq!(
                    v.0["projects"][0]["semantic_fingerprint"],
                    dec["meta"]["semantic_fingerprint"]
                );
            }
            Err(e) => {
                assert!(!js_vm, "{e}");
                assert!(e.starts_with("TOOL_UNAVAILABLE"), "{e}");
            }
        }
        let missing = server.plc_decompile(
            Parameters(DecompileParam {
                path: dir.path().join("nope.json").display().to_string(),
                strict: None,
                emit_comments: Some(false),
                load: LoadParams::default(),
            }),
            RequestMetaObject::default(),
        );
        assert!(missing.is_err());
    }

    #[test]
    fn cli_parses_new_subcommands_and_global_options() {
        let cli =
            Cli::try_parse_from(["maiyulao-plc", "export-st", "in.json", "-o", "out.st"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::ExportSt {
                output: Some(_),
                verify_ironplc: false,
                ..
            }
        ));
        assert_eq!(cli.load.config(), LoadConfig::default());
        let cli =
            Cli::try_parse_from(["maiyulao-plc", "sim-run", "in.json", "--scenario", "s.json"])
                .unwrap();
        assert!(matches!(cli.command, Commands::SimRun { dt_ms: None, .. }));
        assert!(Cli::try_parse_from(["maiyulao-plc", "sim-run", "in.json"]).is_err());

        let cli = Cli::try_parse_from([
            "maiyulao-plc",
            "lint",
            "in.json",
            "--dialect",
            "siemens_s7",
            "--strict-lossy",
            "--naming-profile",
            "twincat",
        ])
        .unwrap();
        assert_eq!(cli.load.dialect, Some(DialectProfile::SiemensS7));
        assert!(cli.load.strict_lossy);
        assert!(matches!(
            cli.command,
            Commands::Lint {
                naming_profile: NamingProfile::TwinCat,
                ..
            }
        ));
        let cli = Cli::try_parse_from(["maiyulao-plc", "--dialect", "logix", "mcp"]).unwrap();
        assert_eq!(cli.load.dialect, Some(DialectProfile::RockwellLogix));
        let cli = Cli::try_parse_from(["maiyulao-plc", "export-smt", "in.json", "--pou", "Main"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Commands::ExportSmt { pou: Some(_), .. }
        ));
        assert!(Cli::try_parse_from(["maiyulao-plc", "verify-ironplc", "in.json"]).is_ok());
        for bad in [
            vec!["maiyulao-plc", "inspect", "x", "--dialect", "codesys"],
            vec!["maiyulao-plc", "lint", "x", "--naming-profile", "nope"],
            vec![
                "maiyulao-plc",
                "sim-run",
                "x",
                "--scenario",
                "s",
                "--dt-ms",
                "0",
            ],
            vec!["maiyulao-plc", "inspect", "x", "--fuel-steps", "0"],
        ] {
            assert!(Cli::try_parse_from(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn export_smt_target_selection() {
        let dir = tempfile::tempdir().unwrap();
        let project = write_project(dir.path());
        let mut engine = Engine::default();
        let cfg = LoadConfig::default();
        let sem = engine.semir(&project, &cfg, &mut cfg.budget()).unwrap();
        assert_eq!(smt_target_pou(&sem, None).unwrap(), "Main");
        assert_eq!(smt_target_pou(&sem, Some("main")).unwrap(), "Main");
        assert_eq!(
            smt_target_pou(&sem, Some("Nope")).unwrap_err().code,
            PlcErrorCode::InvalidArgs
        );
        let mut budget = cfg.budget();
        let smt = export_ld_smtlib_from_semir(&sem, "Main", &mut budget).unwrap();
        let again = export_ld_smtlib_from_semir(&sem, "Main", &mut cfg.budget()).unwrap();
        assert_eq!(smt, again, "SMT export must be deterministic");
        let report = smt_report(&sem, "Main", None, &smt);
        assert_eq!(report["verified_by"], serde_json::json!([]));
        assert_eq!(report["vendor_ide_tested"], false);
        assert_eq!(report["dialect"], "iec_strict");
    }
}
