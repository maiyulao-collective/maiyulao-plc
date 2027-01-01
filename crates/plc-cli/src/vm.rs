//! `plc-vm` bridge for the CLI and MCP server (`docs/ARCHITECTURE_SPEC_V1.md`
//! §5.5 / §7.3): `decompile` (pure Rust, always available) and `eval`
//! (pinned JS VM, only with the `js-vm` feature; otherwise an honest
//! `TOOL_UNAVAILABLE`).

use crate::engine::{Engine, LoadConfig};
use plc_ir::{freeze, DialectProfile, FreezeOpts, FuelBudget, PlcError};
use plc_vm::{decompile, decompiler::hex, DecompileOpts, DecompileOutput, PlcVmHost, VmConfig};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Script source cap of CLI / MCP `eval` (decompiled corpus projects can be
/// far larger than the in-process sandbox default).
pub const EVAL_MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;

/// Load + freeze `path` (shared `SemIR` cache) and decompile it.
pub fn decompile_file(
    engine: &mut Engine,
    path: &Path,
    cfg: &LoadConfig,
    opts: &DecompileOpts,
    budget: &mut FuelBudget,
) -> Result<DecompileOutput, PlcError> {
    let sem = engine.semir(path, cfg, budget)?;
    decompile(&sem, opts, budget)
}

/// One project a script left in the VM host, frozen for comparison.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct EvalProject {
    pub id: u64,
    pub name: String,
    pub dialect: DialectProfile,
    /// Hex `SemIR::semantic_fingerprint()` (`None` when freezing failed).
    pub semantic_fingerprint: Option<String>,
    /// Why the project could not be frozen, if it could not.
    pub freeze_error: Option<String>,
}

/// Result of [`eval_source`].
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct EvalReport {
    /// The script's `return` value.
    pub value: serde_json::Value,
    pub logs: Vec<String>,
    pub return_bytes: usize,
    /// Every project the script built or opened, in handle order.
    pub projects: Vec<EvalProject>,
}

/// Run `source` in a fresh sandboxed VM (`workspace` is the only directory
/// `plc.open` / `p.save` may touch; `None` disables file access).
pub fn eval_source(
    source: &str,
    workspace: Option<PathBuf>,
    budget: &mut FuelBudget,
) -> Result<EvalReport, PlcError> {
    let mut host = PlcVmHost::new(VmConfig {
        workspace_root: workspace,
        max_source_bytes: EVAL_MAX_SOURCE_BYTES,
        ..VmConfig::default()
    });
    let out = host.eval(source, budget)?;
    let mut projects = Vec::new();
    for (id, ir) in host.documents() {
        let (semantic_fingerprint, freeze_error) = match freeze(ir, &FreezeOpts::default(), budget)
        {
            Ok(sem) => (Some(hex(&sem.semantic_fingerprint())), None),
            Err(e) => (None, Some(e.to_string())),
        };
        projects.push(EvalProject {
            id,
            name: ir.name.clone(),
            dialect: ir.dialect,
            semantic_fingerprint,
            freeze_error,
        });
    }
    Ok(EvalReport {
        value: out.value,
        logs: out.logs,
        return_bytes: out.return_bytes,
        projects,
    })
}
