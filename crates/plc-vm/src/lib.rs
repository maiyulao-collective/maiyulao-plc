//! `plc-vm`: sandboxed JS/TS build VM for maiyulao-plc (`docs/ARCHITECTURE_SPEC_V1.md` §5, M11).
//!
//! * [`PlcVmHost::eval`] runs a script with `globalThis.plc` (`plc_stdlib.js`)
//!   preloaded; the JS engine (pinned `qa-agent-vm`) lives only in the private
//!   `engine` module and only with the `js-vm` feature. Without it `eval`
//!   returns `TOOL_UNAVAILABLE` and no engine dependency is compiled.
//! * The host surface is `plc.*` only: no network, no subprocess (unless the
//!   embedder opts into [`VmConfig::allow_external_tools`]), no environment
//!   access, and file I/O restricted to the mounted workspace root through
//!   [`check_save_path`]. Every eval is metered by `&mut FuelBudget`, a
//!   wall-clock timeout and a return-body byte cap.
//! * [`decompile`] turns a frozen `SemIR` back into replayable `plc.*`
//!   builder code whose `plc_eval` replay reproduces the same
//!   `semantic_fingerprint()` (§5.5); it is pure Rust and needs no JS engine.
//! * [`DTS`] (`plc_compiler.d.ts`) is the single TS declaration source; [`HELP`]
//!   is the <= 2 KiB `plc.help()` catalog.

pub mod decompiler;
mod engine;
mod help_catalog;
pub mod host;
pub mod sandbox;

pub use decompiler::{
    decompile, DecompileMeta, DecompileOpts, DecompileOutput, DecompiledPou, DecompiledTag,
    FbInstance, LossReport, UnsupportedEntry, DECOMPILE_SNAPSHOT_VERSION,
};
pub use help_catalog::{HELP, HELP_MAX_BYTES};
pub use host::{EvalOutput, PlcVmHost, VmConfig, HOST_METHODS};
pub use sandbox::{check_save_path, PathAccess};

/// The single TypeScript declaration source of the `plc` SDK (`plc.dts()`).
pub const DTS: &str = include_str!("plc_compiler.d.ts");

/// The SDK preloaded into every VM as `globalThis.plc`.
pub const STDLIB: &str = include_str!("plc_stdlib.js");

/// Whether this build carries the JS engine (`js-vm` feature).
pub fn js_vm_available() -> bool {
    engine::AVAILABLE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dts_declares_every_public_surface_member() {
        for name in [
            "class Project",
            "globalTag(",
            "pou(",
            "rung(",
            "fbd(",
            "sfc(",
            "st(",
            "il(",
            "body(",
            "rungWith(",
            "dataType(",
            "empty(",
            "ton(",
            "tof(",
            "tp(",
            "ctu(",
            "ctd(",
            "rs(",
            "sr(",
            "open(",
            "save(",
            "lint(",
            "diff(",
            "exportSmt(",
            "verifyIronPlc(",
            "sim(",
            "render(",
            "decompile(",
            "help(",
            "dts(",
        ] {
            assert!(DTS.contains(name), "plc_compiler.d.ts lacks {name}");
        }
    }

    #[test]
    fn stdlib_only_calls_declared_host_methods() {
        let mut rest = STDLIB;
        while let Some(i) = rest.find("__plc.") {
            rest = &rest[i + "__plc.".len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            assert!(
                HOST_METHODS.contains(&name.as_str()),
                "stdlib calls undeclared __plc.{name}"
            );
        }
    }

    #[test]
    fn availability_matches_feature() {
        assert_eq!(js_vm_available(), cfg!(feature = "js-vm"));
    }

    #[cfg(not(feature = "js-vm"))]
    #[test]
    fn eval_without_js_vm_is_honest_tool_unavailable() {
        use plc_ir::{FuelBudget, PlcErrorCode};
        assert!(!js_vm_available());
        let mut host = PlcVmHost::new(VmConfig::default());
        let mut budget = FuelBudget::default();
        let err = host.eval("return 1", &mut budget).err().map(|e| e.code);
        assert_eq!(err, Some(PlcErrorCode::ToolUnavailable));
    }
}
