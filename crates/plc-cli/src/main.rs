//! Headless CLI and official `rmcp` stdio MCP server for `maiyulao-plc`.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use plc_io::{export_plcopen_xml, load_project};
use plc_ir::{Project, Severity};
use plc_lint::{diff_projects, lint_project};
use plc_render::{rasterize_svg_to_png, render_pou};
use plc_sim::probe_ironplc;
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
