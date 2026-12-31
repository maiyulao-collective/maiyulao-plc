//! Headless CLI and official `rmcp` stdio MCP server for `maiyulao-plc`.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use plc_io::{export_plcopen_xml, load_project};
use plc_ir::{Project, Severity};
use plc_lint::{diff_projects, lint_project};
use plc_render::{rasterize_svg_to_png, render_pou};
use plc_sim::{
    export_project_st_with_warnings, probe_ironplc, run_ld_scenario, verify_st_with_ironplc,
    IronPlcVerifyResult, Scenario, ScenarioReport, StExport,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::{schemars, tool, tool_router, ServiceExt};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "maiyulao-plc",
    version,
    about = "Headless AI-native PLC core engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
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
    /// Run static analysis rules (PLC001-PLC007) and exit 1 when findings exceed threshold.
    Lint {
        input: PathBuf,
        #[arg(long, value_enum, default_value = "error")]
        fail_on: FailThreshold,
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
    /// Run a multi-scan Ladder stimulus scenario (JSON) and exit 1 when an expectation fails.
    SimRun {
        input: PathBuf,
        #[arg(long)]
        scenario: PathBuf,
    },
    /// Run official rmcp stdio MCP server for AI agents.
    Mcp,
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

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct InspectSummary {
    name: String,
    source_format: String,
    global_tag_count: usize,
    pou_count: usize,
    pous: Vec<PouSummary>,
    warning_count: usize,
    warnings: Vec<serde_json::Value>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct PouSummary {
    name: String,
    kind: String,
    language: String,
    var_count: usize,
    canonical_text: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct RenderFileReport {
    pou: String,
    svg_path: String,
    layout_path: String,
    text_path: String,
    png_path: Option<String>,
    box_count: usize,
}

fn summarize_project(project: &Project) -> InspectSummary {
    InspectSummary {
        name: project.name.clone(),
        source_format: format!("{:?}", project.source_format),
        global_tag_count: project.global_tags.len(),
        pou_count: project.pous.len(),
        pous: project
            .pous
            .iter()
            .map(|p| {
                let rendered = render_pou(p);
                PouSummary {
                    name: p.name.clone(),
                    kind: format!("{:?}", p.kind),
                    language: format!("{:?}", p.language),
                    var_count: p.variables.len(),
                    canonical_text: rendered.canonical_text,
                }
            })
            .collect(),
        warning_count: project.warnings.len(),
        warnings: project
            .warnings
            .iter()
            .filter_map(|w| serde_json::to_value(w).ok())
            .collect(),
    }
}

fn sanitize_filename(name: &str) -> String {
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

fn render_to_dir(
    project: &Project,
    out_dir: &Path,
    pou_filter: Option<&str>,
    emit_png: bool,
) -> Result<Vec<RenderFileReport>> {
    fs::create_dir_all(out_dir)?;
    let mut reports = Vec::new();
    for pou in &project.pous {
        if let Some(target) = pou_filter {
            if pou.name != target {
                continue;
            }
        }
        let stem = sanitize_filename(&pou.name);
        let rendered = render_pou(pou);
        let svg_path = out_dir.join(format!("{stem}.svg"));
        let layout_path = out_dir.join(format!("{stem}.layout.json"));
        let text_path = out_dir.join(format!("{stem}.txt"));
        fs::write(&svg_path, &rendered.svg)?;
        fs::write(
            &layout_path,
            serde_json::to_string_pretty(&rendered.layout)?,
        )?;
        fs::write(&text_path, &rendered.canonical_text)?;
        let png_path = if emit_png {
            let png = rasterize_svg_to_png(&rendered.svg)?;
            let pp = out_dir.join(format!("{stem}.png"));
            fs::write(&pp, png)?;
            Some(pp.display().to_string())
        } else {
            None
        };
        reports.push(RenderFileReport {
            pou: pou.name.clone(),
            svg_path: svg_path.display().to_string(),
            layout_path: layout_path.display().to_string(),
            text_path: text_path.display().to_string(),
            png_path,
            box_count: rendered.layout.boxes.len(),
        });
    }
    Ok(reports)
}

fn load_scenario_file(path: &Path) -> Result<Scenario> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read scenario {}", path.display()))?;
    Scenario::from_json(&text)
        .with_context(|| format!("invalid scenario JSON in {}", path.display()))
}

fn simulate_scenario(project_path: &Path, scenario: &Scenario) -> Result<ScenarioReport> {
    let proj = load_project(project_path)
        .with_context(|| format!("failed to load {}", project_path.display()))?;
    Ok(run_ld_scenario(&proj, scenario)?)
}

/// Exit code for `sim-run`: 0 when every expectation held, 1 otherwise.
fn scenario_exit_code(report: &ScenarioReport) -> u8 {
    if report.passed {
        0
    } else {
        1
    }
}

/// Exit code for `export-st`: 1 only when a real IronPLC check ran and failed.
fn export_exit_code(verify: Option<&IronPlcVerifyResult>) -> u8 {
    match verify.and_then(|v| v.passed) {
        Some(false) => 1,
        _ => 0,
    }
}

fn export_st_report(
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
    })
}

#[derive(Debug, Default)]
struct PlcMcpServer;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PathParam {
    path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DiffParam {
    before: String,
    after: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RenderParam {
    input: String,
    out_dir: String,
    pou: Option<String>,
    #[serde(default)]
    png: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ConvertParam {
    input: String,
    output: String,
    #[serde(default = "default_json_fmt")]
    to: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ExportStParam {
    /// Input PLC file (IR JSON / PLCopen XML / L5X / ST / TwinCAT).
    input: String,
    /// Optional output `.st` path; when omitted the ST source is returned inline as `source`.
    output: Option<String>,
    /// Also run a real local `ironplcc check` (reports `available: false` when not installed).
    #[serde(default)]
    verify_ironplc: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SimRunParam {
    /// Input PLC file containing the Ladder POU.
    input: String,
    /// Scenario JSON file (`{pou, initial, scans: [{inputs, expect}]}`); wins over `scenario`.
    scenario_path: Option<String>,
    /// Inline scenario object, used when `scenario_path` is omitted.
    scenario: Option<serde_json::Value>,
}

fn default_json_fmt() -> String {
    "json".to_string()
}

#[tool_router(server_handler)]
impl PlcMcpServer {
    #[tool(
        name = "plc_inspect",
        description = "Parse a PLC file (IR JSON / PLCopen XML / L5X / ST / TwinCAT) and return summary, canonical text, and conversion warnings"
    )]
    fn plc_inspect(
        &self,
        Parameters(p): Parameters<PathParam>,
    ) -> Result<Json<InspectSummary>, String> {
        let proj = load_project(Path::new(&p.path)).map_err(|e| e.to_string())?;
        Ok(Json(summarize_project(&proj)))
    }

    #[tool(
        name = "plc_lint",
        description = "Run static analysis rules PLC001-PLC007 and call-graph cycle checks on a PLC file"
    )]
    fn plc_lint(
        &self,
        Parameters(p): Parameters<PathParam>,
    ) -> Result<Json<serde_json::Value>, String> {
        let proj = load_project(Path::new(&p.path)).map_err(|e| e.to_string())?;
        let report = lint_project(&proj);
        serde_json::to_value(report)
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        name = "plc_diff",
        description = "Compute rung-level semantic diff between two PLC project files"
    )]
    fn plc_diff(
        &self,
        Parameters(p): Parameters<DiffParam>,
    ) -> Result<Json<serde_json::Value>, String> {
        let a = load_project(Path::new(&p.before)).map_err(|e| e.to_string())?;
        let b = load_project(Path::new(&p.after)).map_err(|e| e.to_string())?;
        serde_json::to_value(diff_projects(&a, &b))
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        name = "plc_render",
        description = "Render POU diagrams to structured SVG, layout bbox JSON, canonical text, and optional PNG"
    )]
    fn plc_render(
        &self,
        Parameters(p): Parameters<RenderParam>,
    ) -> Result<Json<Vec<RenderFileReport>>, String> {
        let proj = load_project(Path::new(&p.input)).map_err(|e| e.to_string())?;
        render_to_dir(&proj, Path::new(&p.out_dir), p.pou.as_deref(), p.png)
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        name = "plc_convert",
        description = "Convert a PLC file into canonical IR JSON or PLCopen TC6 XML"
    )]
    fn plc_convert(
        &self,
        Parameters(p): Parameters<ConvertParam>,
    ) -> Result<Json<serde_json::Value>, String> {
        let proj = load_project(Path::new(&p.input)).map_err(|e| e.to_string())?;
        let text = match p.to.to_ascii_lowercase().as_str() {
            "json" => proj.to_canonical_json().map_err(|e| e.to_string())?,
            "plcopen" | "xml" => export_plcopen_xml(&proj).map_err(|e| e.to_string())?,
            other => return Err(format!("unsupported export format: {other}")),
        };
        fs::write(&p.output, text).map_err(|e| e.to_string())?;
        Ok(Json(serde_json::json!({
            "ok": true,
            "output": p.output,
            "warnings": proj.warnings.len(),
        })))
    }

    #[tool(
        name = "plc_sim_probe",
        description = "Probe host honestly for optional external IronPLC (ironplcc/ironplcvm) CLI binaries"
    )]
    fn plc_sim_probe(&self) -> Result<Json<serde_json::Value>, String> {
        serde_json::to_value(probe_ironplc())
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        name = "plc_export_st",
        description = "Export a PLC file as IEC 61131-3 Structured Text (LD lowered to assignments, unsupported FBD/SFC/IL/blocks become TODO comments plus warnings), optionally checked by a real local ironplcc"
    )]
    fn plc_export_st(
        &self,
        Parameters(p): Parameters<ExportStParam>,
    ) -> Result<Json<serde_json::Value>, String> {
        let proj = load_project(Path::new(&p.input)).map_err(|e| e.to_string())?;
        let export = export_project_st_with_warnings(&proj);
        let verify = p
            .verify_ironplc
            .then(|| verify_st_with_ironplc(&export.source));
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
    }

    #[tool(
        name = "plc_sim_run",
        description = "Run a multi-scan Boolean Ladder stimulus scenario (inputs per scan, expected tags, real rising/falling edge memory) and return pass/fail, first failing scan, mismatches and per-scan traces"
    )]
    fn plc_sim_run(
        &self,
        Parameters(p): Parameters<SimRunParam>,
    ) -> Result<Json<serde_json::Value>, String> {
        let scenario = match (&p.scenario_path, p.scenario) {
            (Some(path), _) => load_scenario_file(Path::new(path)).map_err(|e| format!("{e:#}"))?,
            (None, Some(value)) => serde_json::from_value::<Scenario>(value)
                .map_err(|e| format!("invalid scenario: {e}"))?,
            (None, None) => {
                return Err("either scenario_path or scenario must be provided".to_string())
            }
        };
        let report =
            simulate_scenario(Path::new(&p.input), &scenario).map_err(|e| format!("{e:#}"))?;
        serde_json::to_value(report)
            .map(Json)
            .map_err(|e| e.to_string())
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Inspect { file } => {
            let proj = load_project(&file)
                .with_context(|| format!("failed to load {}", file.display()))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&summarize_project(&proj))?
            );
            Ok(ExitCode::SUCCESS)
        }
        Commands::Convert { input, output, to } => {
            let proj = load_project(&input)?;
            let out = match to {
                ExportFormat::Json => proj.to_canonical_json()?,
                ExportFormat::Plcopen => export_plcopen_xml(&proj)?,
            };
            fs::write(&output, out)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "ok": true,
                    "output": output.display().to_string(),
                    "warnings": proj.warnings,
                }))?
            );
            Ok(ExitCode::SUCCESS)
        }
        Commands::Render {
            input,
            out_dir,
            pou,
            png,
        } => {
            let proj = load_project(&input)?;
            let reports = render_to_dir(&proj, &out_dir, pou.as_deref(), png)?;
            if reports.is_empty() {
                bail!("no matching POU found to render");
            }
            println!("{}", serde_json::to_string_pretty(&reports)?);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Lint { input, fail_on } => {
            let proj = load_project(&input)?;
            let report = lint_project(&proj);
            let failed = match fail_on {
                FailThreshold::Error => report.exceeds(Severity::Error),
                FailThreshold::Warning => report.exceeds(Severity::Warning),
                FailThreshold::Info => report.exceeds(Severity::Info),
                FailThreshold::Never => false,
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(if failed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Commands::Diff { before, after } => {
            let a = load_project(&before)?;
            let b = load_project(&after)?;
            let report = diff_projects(&a, &b);
            let changed = report.changed;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(if changed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Commands::SimProbe => {
            println!("{}", serde_json::to_string_pretty(&probe_ironplc())?);
            Ok(ExitCode::SUCCESS)
        }
        Commands::ExportSt {
            input,
            output,
            verify_ironplc,
        } => {
            let proj = load_project(&input)
                .with_context(|| format!("failed to load {}", input.display()))?;
            let export = export_project_st_with_warnings(&proj);
            let verify = verify_ironplc.then(|| verify_st_with_ironplc(&export.source));
            match &output {
                Some(path) => {
                    fs::write(path, &export.source)
                        .with_context(|| format!("failed to write {}", path.display()))?;
                    let report = export_st_report(&export, Some(path.as_path()), verify.as_ref());
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
                None => {
                    print!("{}", export.source);
                    let report = export_st_report(&export, None, verify.as_ref());
                    eprintln!("{}", serde_json::to_string_pretty(&report)?);
                }
            }
            Ok(ExitCode::from(export_exit_code(verify.as_ref())))
        }
        Commands::SimRun { input, scenario } => {
            let scenario = load_scenario_file(&scenario)?;
            let report = simulate_scenario(&input, &scenario)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(ExitCode::from(scenario_exit_code(&report)))
        }
        Commands::Mcp => {
            let server = PlcMcpServer;
            let service = server
                .serve(rmcp::transport::stdio())
                .await
                .context("failed to start rmcp stdio server")?;
            service.waiting().await.context("MCP server task error")?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plc_ir::SourceFormat;
    use plc_ir::{CoilKind, ContactKind, LdNode, Pou, PouBody, PouKind, PouLanguage, Rung};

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
        let report = simulate_scenario(&project, &sc).unwrap();
        assert!(report.passed, "{report:?}");
        assert_eq!(scenario_exit_code(&report), 0);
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
        let report = simulate_scenario(&project, &sc).unwrap();
        assert_eq!(scenario_exit_code(&report), 1);
        assert_eq!(report.failed_scan, Some(2));
        assert_eq!(report.mismatches[0].tag, "Motor");
    }

    #[test]
    fn sim_run_errors_are_not_reported_as_assertion_results() {
        let dir = tempfile::tempdir().unwrap();
        let project = write_project(dir.path());
        let missing_pou = Scenario::from_json(r#"{"pou":"Nope"}"#).unwrap();
        assert!(simulate_scenario(&project, &missing_pou).is_err());
        let bad = write_scenario(dir.path(), r#"{"scans":[]}"#);
        assert!(load_scenario_file(&bad).is_err());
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
        assert_eq!(export_exit_code(None), 0);
        let mut verify = verify_st_with_ironplc(&export.source);
        if !verify.available {
            assert_eq!(verify.passed, None);
            assert_eq!(export_exit_code(Some(&verify)), 0);
        }
        verify.passed = Some(false);
        assert_eq!(export_exit_code(Some(&verify)), 1);
    }

    #[test]
    fn cli_parses_new_subcommands() {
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
        let cli =
            Cli::try_parse_from(["maiyulao-plc", "sim-run", "in.json", "--scenario", "s.json"])
                .unwrap();
        assert!(matches!(cli.command, Commands::SimRun { .. }));
        assert!(Cli::try_parse_from(["maiyulao-plc", "sim-run", "in.json"]).is_err());
    }
}
