//! Honest compile-and-run adapter for the external IronPLC toolchain:
//! `ironplcc compile <file>.st -o <file>.iplc` followed by
//! `ironplcvm run <file>.iplc --scans N --dump-vars <dump>`.
//!
//! Nothing here is simulated: when either binary is missing the result says
//! `available: false` and no step is reported as run.

use crate::{probe_ironplc, IronPlcProbe, TempStFile, VERIFIED_BY_IRONPLCC, VERIFIED_BY_IRONPLCVM};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Options for [`run_st_with_ironplc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IronPlcRunOptions {
    /// Scheduling rounds passed to `ironplcvm run --scans` (must be ≥ 1; the VM
    /// runs forever without it, so it is always passed).
    pub scans: u32,
    /// Wall-clock limit for each external process; it is killed afterwards.
    pub timeout_ms: u64,
}

impl Default for IronPlcRunOptions {
    fn default() -> Self {
        Self {
            scans: 1,
            timeout_ms: 30_000,
        }
    }
}

/// Real outcome of one external process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessOutcome {
    /// The exact command line that was executed.
    pub command: Vec<String>,
    /// `false` when the executable could not be spawned at all.
    pub started: bool,
    /// `None` when the process was killed (timeout) or terminated by a signal.
    pub exit_code: Option<i32>,
    pub success: bool,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Result of [`run_st_with_ironplc`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IronPlcRunResult {
    /// Both `ironplcc` and `ironplcvm` were found. `false` means nothing ran.
    pub available: bool,
    pub compiler_path: Option<String>,
    pub compiler_version: Option<String>,
    pub vm_path: Option<String>,
    pub vm_version: Option<String>,
    /// `Some(..)` only when `ironplcc compile` really executed.
    pub compiled: Option<bool>,
    pub compile: Option<ProcessOutcome>,
    /// `Some(..)` only when `ironplcvm run` really executed.
    pub ran: Option<bool>,
    pub run: Option<ProcessOutcome>,
    pub scans: u32,
    /// Variables parsed from the real `--dump-vars` file (`NAME: VALUE` lines).
    pub variables: BTreeMap<String, String>,
    pub detail: String,
    /// Tools whose process really started on this source (`"ironplcc"`,
    /// then `"ironplcvm"`); empty when nothing ran.
    #[serde(default)]
    pub verified_by: Vec<String>,
    /// Always `false`: no vendor IDE was involved.
    #[serde(default)]
    pub vendor_ide_tested: bool,
}

/// Compile Structured Text with the real `ironplcc compile` and execute it with
/// the real `ironplcvm run --scans N --dump-vars`.
///
/// Calls [`probe_ironplc`] first; when either binary is missing the result is
/// `available: false` with `compiled`/`ran` left `None`.
pub fn run_st_with_ironplc(st_source: &str, options: &IronPlcRunOptions) -> IronPlcRunResult {
    run_st_with_probe(st_source, options, probe_ironplc())
}

pub(crate) fn run_st_with_probe(
    st_source: &str,
    options: &IronPlcRunOptions,
    probe: IronPlcProbe,
) -> IronPlcRunResult {
    let mut result = IronPlcRunResult {
        available: false,
        compiler_path: probe.compiler_path.clone(),
        compiler_version: probe.compiler_version.clone(),
        vm_path: probe.vm_path.clone(),
        vm_version: probe.vm_version.clone(),
        compiled: None,
        compile: None,
        ran: None,
        run: None,
        scans: options.scans,
        variables: BTreeMap::new(),
        detail: String::new(),
        verified_by: Vec::new(),
        vendor_ide_tested: false,
    };
    let (compiler, vm) = match (
        probe.available,
        probe.compiler_path.as_deref(),
        probe.vm_path.as_deref(),
    ) {
        (true, Some(cc), Some(vm)) => (PathBuf::from(cc), PathBuf::from(vm)),
        _ => {
            result.detail = format!(
                "IronPLC compiler and VM are both required; nothing was compiled or run: {}",
                probe.detail
            );
            return result;
        }
    };
    result.available = true;
    if options.scans == 0 {
        result.detail =
            "scans must be at least 1 (ironplcvm would otherwise run forever); nothing was run"
                .into();
        return result;
    }
    let source = match TempStFile::create(st_source) {
        Ok(f) => f,
        Err(e) => {
            result.detail = format!("failed to write temporary .st file: {e}");
            return result;
        }
    };
    let container = TempPath(source.path.with_extension("iplc"));
    let dump = TempPath(source.path.with_extension("vars.txt"));
    let timeout = Duration::from_millis(options.timeout_ms.max(1));

    let mut cc = Command::new(&compiler);
    cc.arg("compile")
        .arg(&source.path)
        .arg("--output")
        .arg(&container.0);
    let compile = run_process(cc, timeout);
    if compile.started {
        result.verified_by.push(VERIFIED_BY_IRONPLCC.to_string());
    }
    let compiled = compile.success && container.0.is_file();
    result.compiled = Some(compiled);
    let compile_failed_detail = if compile.success && !compiled {
        format!(
            "`ironplcc compile` exited 0 but produced no container at {}",
            container.0.display()
        )
    } else {
        describe_failure("ironplcc compile", &compile)
    };
    result.compile = Some(compile);
    if !compiled {
        result.detail = compile_failed_detail;
        return result;
    }

    let mut run = Command::new(&vm);
    run.arg("run")
        .arg(&container.0)
        .arg("--scans")
        .arg(options.scans.to_string())
        .arg("--dump-vars")
        .arg(&dump.0);
    let outcome = run_process(run, timeout);
    if outcome.started {
        result.verified_by.push(VERIFIED_BY_IRONPLCVM.to_string());
    }
    result.ran = Some(outcome.success);
    // Variables are dumped on normal shutdown and after runtime errors alike.
    if let Ok(text) = fs::read_to_string(&dump.0) {
        result.variables = parse_dump_vars(&text);
    }
    result.detail = if outcome.success {
        format!(
            "compiled with {} and ran {} scan(s) on {}",
            compiler.display(),
            options.scans,
            vm.display()
        )
    } else {
        describe_failure("ironplcvm run", &outcome)
    };
    result.run = Some(outcome);
    result
}

fn describe_failure(step: &str, outcome: &ProcessOutcome) -> String {
    if outcome.timed_out {
        format!("`{step}` timed out and was killed")
    } else if outcome.success {
        format!("`{step}` succeeded")
    } else if !outcome.started {
        format!("`{step}` could not be started: {}", outcome.stderr.trim())
    } else {
        match outcome.exit_code {
            Some(code) => format!("`{step}` failed with exit code {code}"),
            None => format!("`{step}` was terminated by a signal"),
        }
    }
}

/// Parse `NAME: VALUE` lines written by `ironplcvm run --dump-vars`.
pub fn parse_dump_vars(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            let name = name.trim();
            (!name.is_empty()).then(|| (name.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Read a child pipe to the end on a helper thread.
fn drain<R: Read + Send + 'static>(reader: Option<R>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = reader {
            let _ = r.read_to_end(&mut buf);
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

/// Collect drained output. After a timeout kill, a grandchild may still hold
/// the pipe open, so only wait briefly instead of blocking until it exits.
fn collect(rx: &mpsc::Receiver<String>, timed_out: bool) -> String {
    if timed_out {
        rx.recv_timeout(Duration::from_millis(200))
            .unwrap_or_default()
    } else {
        rx.recv().unwrap_or_default()
    }
}

fn run_process(mut cmd: Command, timeout: Duration) -> ProcessOutcome {
    let command: Vec<String> = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let stderr = format!("failed to execute {}: {e}", command[0]);
            return ProcessOutcome {
                command,
                stderr,
                ..ProcessOutcome::default()
            };
        }
    };
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if start.elapsed() >= timeout => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(_) => break None,
        }
    };
    let stdout = collect(&out, timed_out);
    let stderr = collect(&err, timed_out);
    let exit_code = if timed_out {
        None
    } else {
        status.and_then(|s| s.code())
    };
    ProcessOutcome {
        command,
        started: true,
        exit_code,
        success: !timed_out && status.is_some_and(|s| s.success()),
        timed_out,
        stdout,
        stderr,
    }
}

/// Path removed on drop (files the external tools create).
struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
