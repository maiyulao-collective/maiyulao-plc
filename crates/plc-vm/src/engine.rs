//! The ONLY file that touches the JS engine (`docs/ARCHITECTURE_SPEC_V1.md`
//! §5.1 / D2, gate G3). Upstream: `quickagent-lab/quickagent` crate
//! `qa-agent-vm` (Apache-2.0, see `crates/plc-vm/NOTICE`), pinned to commit
//! `c564d307b0506d91126e2b1c7faf62b6718b388f` and compiled only with the
//! `js-vm` feature. Nothing engine-specific crosses this file's signatures:
//! the rest of the crate sees `serde_json::Value`, `PlcError` and `FuelBudget`.

use plc_ir::{FuelBudget, PlcError};
use serde_json::Value;
use std::time::Duration;

/// Per-`eval` limits enforced by the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EngineLimits {
    pub timeout: Duration,
    pub max_return_bytes: usize,
    pub max_heap_bytes: usize,
    /// Lines of preloaded stdlib before the user source (for error locations).
    pub source_line_offset: usize,
}

/// What a finished script produced.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EngineOutput {
    pub value: Value,
    pub logs: Vec<String>,
    pub return_bytes: usize,
}

/// The host side of every `plc.*` tool call.
#[cfg_attr(not(feature = "js-vm"), allow(dead_code))]
pub(crate) trait HostBridge {
    fn host_call(
        &mut self,
        method: &str,
        args: &Value,
        budget: &mut FuelBudget,
    ) -> Result<Value, PlcError>;
}

/// Whether this build carries the JS engine.
pub(crate) const AVAILABLE: bool = cfg!(feature = "js-vm");

#[cfg(not(feature = "js-vm"))]
pub(crate) fn run(
    _source: &str,
    _limits: &EngineLimits,
    _budget: &mut FuelBudget,
    _host: &mut dyn HostBridge,
) -> Result<EngineOutput, PlcError> {
    Err(PlcError::new(
        plc_ir::PlcErrorCode::ToolUnavailable,
        "plc_eval needs the JS VM: rebuild plc-vm with `--features js-vm` (pinned qa-agent-vm); nothing was executed",
    ))
}

#[cfg(feature = "js-vm")]
pub(crate) use imp::run;

#[cfg(feature = "js-vm")]
mod imp {
    use super::{EngineLimits, EngineOutput, HostBridge};
    use crate::host::HOST_METHODS;
    use plc_ir::{FuelBudget, PlcError, PlcErrorCode};
    use qa_agent_vm::libraries::Libraries;
    use qa_agent_vm::runtime::ActionKind;
    use qa_agent_vm::{HostHooks, Runtime, State};
    use serde_json::{json, Map, Value};
    use std::collections::BTreeMap;
    use std::time::Instant;

    /// Library name bound in the VM; its methods are exactly `plc.<method>` tools.
    const LIBRARY: &str = "__plc";
    /// Steps charged per host call on top of the host's own metering.
    const HOST_CALL_STEPS: u64 = 16;
    /// The engine's own per-segment instruction ceiling (upstream `INSTRUCTION_LIMIT`).
    const ENGINE_SEGMENT_CAP: u64 = 2_000_000;
    /// Heap node ceiling paired with the byte ceiling.
    const MAX_HEAP_NODES: usize = 4_000_000;

    /// `__plc` → `{ method: "plc.method" }`. Never exposes process / io / sys /
    /// git / http / browser or any other upstream host library.
    fn plc_libraries() -> Libraries {
        let methods: BTreeMap<String, String> = HOST_METHODS
            .iter()
            .map(|m| ((*m).to_string(), format!("plc.{m}")))
            .collect();
        let mut libs = Libraries::new();
        libs.insert(LIBRARY.to_string(), methods);
        libs
    }

    fn no_hint(_: &str) -> Option<String> {
        None
    }

    fn sandbox(message: impl Into<String>) -> PlcError {
        PlcError::new(PlcErrorCode::SandboxViolation, message)
    }

    /// Install the plc-only host hooks (first registration wins upstream) and
    /// refuse to run if anything else already claimed them.
    fn ensure_hooks() -> Result<(), PlcError> {
        qa_agent_vm::register_host_hooks(HostHooks {
            builtin_libraries: plc_libraries,
            qualified_hint: no_hint,
        });
        if qa_agent_vm::libraries::builtin() != plc_libraries() {
            return Err(sandbox(
                "the JS VM host hooks were registered by another component; refusing to expose them",
            ));
        }
        Ok(())
    }

    fn engine_error(e: impl std::fmt::Display) -> PlcError {
        PlcError::new(PlcErrorCode::InvalidArgs, format!("JS VM: {e:#}"))
    }

    /// Apply the wall-clock and instruction limits through the runtime's own
    /// (serde-visible) budget fields; upstream offers no setter for them.
    fn configure(
        rt: Runtime,
        limits: &EngineLimits,
        budget: &FuelBudget,
    ) -> Result<Runtime, PlcError> {
        let mut v = serde_json::to_value(&rt).map_err(engine_error)?;
        let segment = budget.remaining_steps.min(ENGINE_SEGMENT_CAP);
        let ms = u64::try_from(limits.timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        for (key, val) in [
            ("time_limit_ms", json!(ms)),
            ("segment_limit", json!(segment)),
            ("fuel", json!(segment)),
        ] {
            match v.get_mut(key) {
                Some(slot) => *slot = val,
                None => {
                    return Err(engine_error(format!(
                        "pinned runtime lacks budget field `{key}`"
                    )))
                }
            }
        }
        let mut rt: Runtime = serde_json::from_value(v).map_err(engine_error)?;
        rt.set_memory_limits(limits.max_heap_bytes, MAX_HEAP_NODES);
        Ok(rt)
    }

    fn user_location(err: &Value, offset: usize) -> Option<String> {
        let loc = err.get("location")?;
        let line = loc.get("line")?.as_u64()?;
        let col = loc.get("column")?.as_u64()?;
        let line = usize::try_from(line).ok()?.checked_sub(offset)?;
        Some(format!("js:{line}:{col}"))
    }

    fn failure(err: &Value, offset: usize) -> PlcError {
        let text = |k: &str| {
            err.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let (code, message) = match text("code").as_str() {
            "INSTRUCTION_BUDGET_EXHAUSTED" => (
                PlcErrorCode::BudgetExceeded,
                format!("JS instruction budget exhausted: {}", text("message")),
            ),
            "PROGRAM_TIME_BUDGET_EXHAUSTED" => (
                PlcErrorCode::BudgetExceeded,
                format!("wall-clock timeout: {}", text("message")),
            ),
            other => match other.parse::<PlcErrorCode>() {
                Ok(code) => (code, text("message")),
                Err(_) if text("name") == "ResourceLimitError" => {
                    (PlcErrorCode::BudgetExceeded, text("message"))
                }
                Err(_) => (
                    PlcErrorCode::InvalidArgs,
                    format!("script threw {}: {}", text("name"), text("message")),
                ),
            },
        };
        let e = PlcError::new(code, message);
        match user_location(err, offset) {
            Some(loc) => e.with_path(loc),
            None => e,
        }
    }

    fn timed_out(start: Instant, limits: &EngineLimits) -> PlcError {
        PlcError::budget_exceeded(format!(
            "wall-clock timeout: eval ran {} ms, limit {} ms",
            start.elapsed().as_millis(),
            limits.timeout.as_millis()
        ))
    }

    /// Instructions the VM executed (charged to the caller's budget).
    fn instructions(rt: &Runtime) -> u64 {
        serde_json::to_value(rt)
            .ok()
            .and_then(|v| v.get("total_instructions").and_then(Value::as_u64))
            .unwrap_or(0)
    }

    /// `PlcError` as the JS error object a script can `catch` (`e.code`, `e.message`).
    fn error_payload(e: &PlcError) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), Value::String("PlcError".into()));
        m.insert("code".into(), Value::String(e.code.as_str().into()));
        m.insert("message".into(), Value::String(e.message.clone()));
        if let Some(p) = &e.path {
            m.insert("path".into(), Value::String(p.clone()));
        }
        Value::Object(m)
    }

    fn fatal(code: PlcErrorCode) -> bool {
        matches!(
            code,
            PlcErrorCode::BudgetExceeded | PlcErrorCode::SandboxViolation
        )
    }

    pub(crate) fn run(
        source: &str,
        limits: &EngineLimits,
        budget: &mut FuelBudget,
        host: &mut dyn HostBridge,
    ) -> Result<EngineOutput, PlcError> {
        let start = Instant::now();
        ensure_hooks()?;
        let program =
            qa_agent_vm::compile_with_libraries(source, plc_libraries()).map_err(|e| {
                PlcError::new(
                    PlcErrorCode::ParseError,
                    format!("script does not compile: {e:#}"),
                )
            })?;
        let rt = Runtime::new(program, qa_agent_vm::ENTRY, Vec::new()).map_err(engine_error)?;
        let mut rt = configure(rt, limits, budget)?;
        let value = loop {
            if start.elapsed() > limits.timeout {
                return Err(timed_out(start, limits));
            }
            match rt.next() {
                State::Action(action) => {
                    let (name, args) = match action.kind {
                        ActionKind::Tool { name, args } => (name, args),
                        ActionKind::Require { library } => {
                            return Err(sandbox(format!(
                                "require(`{library}`) is not available: the sandbox only exposes `plc`"
                            )))
                        }
                        _ => return Err(sandbox("this VM effect (AI task / fork / library call) is not allowed in plc_eval")),
                    };
                    let tool = name.strip_prefix("async-tool:").unwrap_or(&name);
                    let method = tool
                        .strip_prefix("plc.")
                        .filter(|m| HOST_METHODS.contains(m))
                        .ok_or_else(|| {
                            sandbox(format!("host tool `{name}` is not a plc.* method"))
                        })?;
                    budget.consume(HOST_CALL_STEPS, "plc host call")?;
                    let reply = match host.host_call(method, &args, budget) {
                        Ok(v) => {
                            let bytes = serde_json::to_vec(&v).map(|b| b.len()).unwrap_or(0);
                            budget.consume_bytes(bytes, "plc host reply")?;
                            rt.resume(v, false)
                        }
                        Err(e) if fatal(e.code) => return Err(e),
                        Err(e) => rt.resume(error_payload(&e), true),
                    };
                    reply.map_err(engine_error)?;
                    if start.elapsed() > limits.timeout {
                        return Err(timed_out(start, limits));
                    }
                }
                State::Waiting => {
                    return Err(PlcError::unsupported(
                        "script left timers / asynchronous work pending; plc_eval is synchronous",
                    ))
                }
                State::Returned(v) => break v,
                State::Failed(err) => return Err(failure(&err, limits.source_line_offset)),
            }
        };
        budget.consume(instructions(&rt), "JS instructions")?;
        let logs = rt.logs_since(0);
        let value_bytes = serde_json::to_vec(&value).map_err(engine_error)?.len();
        let return_bytes = logs.iter().map(String::len).sum::<usize>() + value_bytes;
        if return_bytes > limits.max_return_bytes {
            return Err(PlcError::budget_exceeded(format!(
                "eval returned {return_bytes} bytes, above the {}-byte return cap",
                limits.max_return_bytes
            )));
        }
        Ok(EngineOutput {
            value,
            logs,
            return_bytes,
        })
    }
}
