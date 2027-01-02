//! `PlcVmHost`: the native bridge behind `globalThis.plc` (`docs/ARCHITECTURE_SPEC_V1.md` §5.4).
//!
//! The host owns the writable `L0 ProjIR` documents built or opened by a
//! script (addressed by numeric handles, iterated in `BTreeMap` order). Every
//! analysis, simulation and rendering call freezes the document and goes
//! through the Wave 2 `SemIR` entry points (`freeze` → `lint_semir` /
//! `run_semir_scenario` / `render_semir_*` / `export_ld_smtlib_from_semir`),
//! metered on the caller's `&mut FuelBudget`. Nothing in this file knows the
//! JS engine: it is usable natively through [`PlcVmHost::call`].

use crate::decompiler::{decompile, DecompileOpts, STANDARD_FBS};
use crate::help_catalog::HELP;
use crate::sandbox::{read_checked, write_checked};
use crate::{engine, DTS, STDLIB};
use plc_ir::{
    freeze, ident, DialectProfile, FbdGraph, FieldValue, FreezeOpts, FuelBudget, LdNode, PlcError,
    PlcErrorCode, PouBody, PouKind, PouLanguage, ProjIR, ProjPou, ProjTag, Rung, SemIR, SfcChart,
    SourceFormat, UnknownAttrBag, VarScope,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// The complete host tool surface. The engine exposes exactly these, as
/// `plc.<method>` tools of the `__plc` library, and nothing else.
pub const HOST_METHODS: &[&str] = &[
    "data_type",
    "dts",
    "global_tag",
    "help",
    "pou_add",
    "pou_fbd",
    "pou_il",
    "pou_raw_body",
    "pou_rung",
    "pou_sfc",
    "pou_st",
    "pou_var",
    "project_decompile",
    "project_diff",
    "project_export",
    "project_info",
    "project_lint",
    "project_new",
    "project_open",
    "project_render",
    "project_save",
    "project_sim",
    "project_smt",
    "project_verify_ironplc",
];

/// Sandbox limits of one [`PlcVmHost`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmConfig {
    /// The only directory scripts may read or write (`None`: no file access).
    pub workspace_root: Option<PathBuf>,
    /// Wall-clock limit of one `eval`.
    pub timeout: Duration,
    /// Maximum bytes of the JSON value (plus console log) an `eval` returns.
    pub max_return_bytes: usize,
    /// Maximum bytes of script source.
    pub max_source_bytes: usize,
    /// Maximum bytes of a file read through `plc.open`.
    pub max_file_bytes: usize,
    /// VM heap ceiling in bytes.
    pub max_heap_bytes: usize,
    /// Allow `p.verifyIronPlc()` to probe / spawn the real `ironplcc`
    /// (off by default: the sandbox spawns no subprocess).
    pub allow_external_tools: bool,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            workspace_root: None,
            timeout: Duration::from_secs(10),
            max_return_bytes: 1024 * 1024,
            max_source_bytes: 256 * 1024,
            max_file_bytes: 16 * 1024 * 1024,
            max_heap_bytes: 256 * 1024 * 1024,
            allow_external_tools: false,
        }
    }
}

/// Result of one [`PlcVmHost::eval`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalOutput {
    /// The script's `return` value (`null` when it returns nothing).
    pub value: Value,
    /// `console.*` output, in order.
    pub logs: Vec<String>,
    /// Size of the serialized `value` + logs, checked against `max_return_bytes`.
    pub return_bytes: usize,
}

/// Native bridge holding the script's `L0` documents.
#[derive(Debug, Default)]
pub struct PlcVmHost {
    config: VmConfig,
    projects: BTreeMap<u64, ProjIR>,
    next_id: u64,
}

fn bad(message: impl Into<String>) -> PlcError {
    PlcError::invalid_args(message)
}

fn to_json<T: Serialize>(value: &T) -> Result<Value, PlcError> {
    serde_json::to_value(value).map_err(|e| bad(format!("cannot encode result: {e}")))
}

fn from_json<T: DeserializeOwned>(value: Value, what: &str) -> Result<T, PlcError> {
    serde_json::from_value(value).map_err(|e| bad(format!("invalid {what}: {e}")))
}

fn field<'a>(args: &'a Value, key: &str) -> Option<&'a Value> {
    args.get(key).filter(|v| !v.is_null())
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, PlcError> {
    field(args, key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("missing string argument `{key}`")))
}

fn opt_str(args: &Value, key: &str) -> Result<Option<String>, PlcError> {
    match field(args, key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad(format!("`{key}` must be a string"))),
    }
}

fn enum_arg<T: DeserializeOwned>(args: &Value, key: &str, default: T) -> Result<T, PlcError> {
    match field(args, key) {
        None => Ok(default),
        Some(v) => from_json(v.clone(), key),
    }
}

fn opts(args: &Value) -> Value {
    field(args, "opts").cloned().unwrap_or_else(|| json!({}))
}

fn steps(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX).max(1)
}

/// `TagSpec` of `plc_compiler.d.ts` → `ProjTag`.
fn tag_from_spec(spec: &Value, default_scope: VarScope) -> Result<ProjTag, PlcError> {
    if !spec.is_object() {
        return Err(bad("tag must be an object {name, type, ...}"));
    }
    let name = str_arg(spec, "name")?.trim().to_string();
    if name.is_empty() {
        return Err(bad("tag name must not be empty"));
    }
    let explicit = |v: Option<String>| v.map_or(FieldValue::Inherit, FieldValue::Explicit);
    Ok(ProjTag {
        name,
        data_type: str_arg(spec, "type")?.to_string(),
        scope: enum_arg(spec, "scope", default_scope)?,
        address: explicit(opt_str(spec, "address")?),
        initial_value: explicit(opt_str(spec, "init")?),
        comment: explicit(opt_str(spec, "comment")?),
        retain: match field(spec, "retain") {
            None => FieldValue::Inherit,
            Some(v) => FieldValue::Explicit(
                v.as_bool()
                    .ok_or_else(|| bad("`retain` must be a boolean"))?,
            ),
        },
        extensions: UnknownAttrBag::default(),
    })
}

/// Assign deterministic ids (`r<rung>_<n>`) to LD leaves that have none.
fn fill_ld_ids(
    node: &mut Value,
    rung: usize,
    next: &mut usize,
    budget: &mut FuelBudget,
    depth: usize,
) -> Result<(), PlcError> {
    budget.check_depth(depth, "ld rung nesting")?;
    budget.consume(1, "ld rung node")?;
    let Some(obj) = node.as_object_mut() else {
        return Err(bad("ladder node must be an object"));
    };
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let children = match kind.as_str() {
        "series" => "items",
        "parallel" => "branches",
        // `LdNode::Empty` carries no id.
        "empty" => return Ok(()),
        _ => {
            if !obj.contains_key("id") {
                *next += 1;
                obj.insert("id".into(), Value::String(format!("r{rung}_{next}")));
            }
            return Ok(());
        }
    };
    if let Some(Value::Array(items)) = obj.get_mut(children) {
        for item in items {
            fill_ld_ids(item, rung, next, budget, depth + 1)?;
        }
    }
    Ok(())
}

fn collect_fb_instances(node: &LdNode, out: &mut Vec<(String, String)>) {
    match node {
        LdNode::Series { items } => items.iter().for_each(|n| collect_fb_instances(n, out)),
        LdNode::Parallel { branches } => branches.iter().for_each(|n| collect_fb_instances(n, out)),
        LdNode::Block {
            name,
            instance: Some(inst),
            ..
        } if STANDARD_FBS.iter().any(|f| f.eq_ignore_ascii_case(name)) => {
            out.push((inst.clone(), name.to_ascii_uppercase()));
        }
        _ => {}
    }
}

fn empty_body(language: PouLanguage) -> PouBody {
    match language {
        PouLanguage::Ld => PouBody::Ladder(Vec::new()),
        PouLanguage::Fbd => PouBody::Fbd(FbdGraph::default()),
        PouLanguage::Sfc => PouBody::Sfc(SfcChart::default()),
        PouLanguage::St => PouBody::StructuredText(String::new()),
        PouLanguage::Il => PouBody::InstructionList(String::new()),
        PouLanguage::Unknown => PouBody::Empty,
    }
}

/// Save / export encodings (`.plc.json` is the lossless `L0` document).
fn format_of(path: &str, explicit: Option<String>) -> Result<String, PlcError> {
    if let Some(f) = explicit {
        return Ok(f);
    }
    let lower = path.to_ascii_lowercase();
    let f = if lower.ends_with(".json") {
        "plc.json"
    } else if lower.ends_with(".xml") {
        "xml"
    } else if lower.ends_with(".st") {
        "st"
    } else {
        return Err(bad(format!(
            "cannot infer format of `{path}`: use .plc.json, .xml or .st"
        )));
    };
    Ok(f.to_string())
}

fn encode(ir: &ProjIR, format: &str, budget: &mut FuelBudget) -> Result<(String, Value), PlcError> {
    budget.consume(
        steps(ir.pous.len() + ir.global_tags.len()),
        "encode project",
    )?;
    let (text, warnings) = match format {
        "plc.json" => (
            serde_json::to_string_pretty(ir).map_err(|e| bad(e.to_string()))?,
            json!([]),
        ),
        "xml" => {
            let (project, extras) = ir.clone().into_parts();
            let (xml, w) = plc_io::export_plcopen_xml_with_extras(&project, &extras)
                .map_err(|e| PlcError::new(PlcErrorCode::UnsupportedConstruct, e.to_string()))?;
            (xml, to_json(&w)?)
        }
        "st" => {
            let (project, extras) = ir.clone().into_parts();
            let st = plc_sim::export_project_st_with_extras(&project, &extras);
            (st.source, to_json(&st.warnings)?)
        }
        other => {
            return Err(bad(format!(
                "unknown format `{other}` (expected plc.json, xml or st)"
            )))
        }
    };
    budget.consume_bytes(text.len(), "encoded project")?;
    Ok((text, warnings))
}

impl PlcVmHost {
    pub fn new(config: VmConfig) -> Self {
        Self {
            config,
            projects: BTreeMap::new(),
            next_id: 0,
        }
    }

    pub fn config(&self) -> &VmConfig {
        &self.config
    }

    /// Run a JS/TS script with `globalThis.plc` preloaded, metered on `budget`
    /// (every host call, every VM instruction), the wall-clock `timeout` and
    /// the `max_return_bytes` cap. Built without the `js-vm` feature this is
    /// always `TOOL_UNAVAILABLE`.
    pub fn eval(&mut self, source: &str, budget: &mut FuelBudget) -> Result<EvalOutput, PlcError> {
        budget.consume(1, "plc_eval")?;
        if source.len() > self.config.max_source_bytes {
            return Err(bad(format!(
                "script has {} bytes, above the {}-byte source cap",
                source.len(),
                self.config.max_source_bytes
            )));
        }
        let program = format!("{STDLIB}\n{source}");
        let limits = engine::EngineLimits {
            timeout: self.config.timeout,
            max_return_bytes: self.config.max_return_bytes,
            max_heap_bytes: self.config.max_heap_bytes,
            source_line_offset: STDLIB.lines().count() + 1,
        };
        let out = engine::run(&program, &limits, budget, self)?;
        Ok(EvalOutput {
            value: out.value,
            logs: out.logs,
            return_bytes: out.return_bytes,
        })
    }

    /// Call one host method natively (the same code path the VM uses).
    pub fn call(
        &mut self,
        method: &str,
        args: &Value,
        budget: &mut FuelBudget,
    ) -> Result<Value, PlcError> {
        if !HOST_METHODS.contains(&method) {
            return Err(PlcError::new(
                PlcErrorCode::SandboxViolation,
                format!("`plc.{method}` is not a PlcVmHost method"),
            ));
        }
        budget.consume(1, method)?;
        match method {
            "help" => Ok(Value::String(HELP.to_string())),
            "dts" => Ok(Value::String(DTS.to_string())),
            "project_new" => self.project_new(args),
            "project_open" => self.project_open(args, budget),
            "project_info" => self.project_info(args),
            "global_tag" => self.global_tag(args),
            "data_type" => self.data_type(args, budget),
            "pou_add" => self.pou_add(args),
            "pou_var" => self.pou_var(args),
            "pou_rung" => self.pou_rung(args, budget),
            "pou_st" | "pou_il" | "pou_fbd" | "pou_sfc" => self.pou_body(method, args),
            "pou_raw_body" => self.pou_raw_body(args, budget),
            "project_save" => self.project_save(args, budget),
            "project_export" => {
                let format = str_arg(args, "format")?.to_string();
                let (text, warnings) = encode(self.project(args, "id")?, &format, budget)?;
                Ok(json!({ "format": format, "text": text, "warnings": warnings }))
            }
            "project_lint" => {
                let naming = enum_arg(&opts(args), "naming", plc_lint::NamingProfile::None)?;
                let sem = self.freeze_project(args, budget)?;
                to_json(&plc_lint::lint_semir(&sem, naming, budget)?)
            }
            "project_diff" => {
                let a = self.project(args, "a")?.to_project();
                let b = self.project(args, "b")?.to_project();
                budget.consume(
                    steps(a.pous.len() + b.pous.len() + a.global_tags.len() + b.global_tags.len()),
                    "plc.diff",
                )?;
                to_json(&plc_lint::diff_projects(&a, &b))
            }
            "project_smt" => {
                let pou = str_arg(args, "pou")?.to_string();
                let sem = self.freeze_project(args, budget)?;
                Ok(Value::String(plc_lint::export_ld_smtlib_from_semir(
                    &sem, &pou, budget,
                )?))
            }
            "project_verify_ironplc" => self.verify_ironplc(args, budget),
            "project_sim" => {
                let scenario: plc_sim::Scenario = from_json(
                    field(args, "scenario").cloned().unwrap_or(Value::Null),
                    "scenario",
                )?;
                let sem = self.freeze_project(args, budget)?;
                let report =
                    plc_sim::run_semir_scenario(&sem, &scenario, budget).map_err(|e| match e {
                        plc_sim::ScenarioError::Plc(p) => p,
                        other => PlcError::new(other.code(), other.to_string()),
                    })?;
                to_json(&report)
            }
            "project_render" => self.render(args, budget),
            "project_decompile" => {
                let decompile_opts: DecompileOpts = from_json(opts(args), "decompile options")?;
                let sem = self.freeze_project(args, budget)?;
                to_json(&decompile(&sem, &decompile_opts, budget)?)
            }
            other => Err(PlcError::new(
                PlcErrorCode::SandboxViolation,
                format!("`plc.{other}` has no handler"),
            )),
        }
    }

    /// The `L0` document behind a script's project handle (`p.id`).
    pub fn document(&self, id: u64) -> Option<&ProjIR> {
        self.projects.get(&id)
    }

    /// Every `L0` document the host holds, by handle (ascending).
    pub fn documents(&self) -> impl Iterator<Item = (u64, &ProjIR)> {
        self.projects.iter().map(|(id, ir)| (*id, ir))
    }

    fn project(&self, args: &Value, key: &str) -> Result<&ProjIR, PlcError> {
        let id = field(args, key)
            .and_then(Value::as_u64)
            .ok_or_else(|| bad(format!("missing project handle `{key}`")))?;
        self.projects
            .get(&id)
            .ok_or_else(|| bad(format!("unknown project handle {id}")))
    }

    fn project_mut(&mut self, args: &Value) -> Result<&mut ProjIR, PlcError> {
        let id = field(args, "id")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("missing project handle `id`"))?;
        self.projects
            .get_mut(&id)
            .ok_or_else(|| bad(format!("unknown project handle {id}")))
    }

    fn freeze_project(&self, args: &Value, budget: &mut FuelBudget) -> Result<SemIR, PlcError> {
        freeze(self.project(args, "id")?, &FreezeOpts::default(), budget)
    }

    fn insert(&mut self, ir: ProjIR) -> Value {
        self.next_id += 1;
        let summary =
            json!({ "id": self.next_id, "name": ir.name, "dialect": ir.dialect.as_str() });
        self.projects.insert(self.next_id, ir);
        summary
    }

    fn project_new(&mut self, args: &Value) -> Result<Value, PlcError> {
        let name = str_arg(args, "name")?.trim().to_string();
        if name.is_empty() {
            return Err(bad("project name must not be empty"));
        }
        let dialect = enum_arg(args, "dialect", DialectProfile::IecStrict)?;
        Ok(self.insert(ProjIR::new(name, SourceFormat::IrJson, dialect)))
    }

    fn project_open(&mut self, args: &Value, budget: &mut FuelBudget) -> Result<Value, PlcError> {
        let path = str_arg(args, "path")?;
        let o = opts(args);
        let load = plc_io::LoadOpts {
            dialect: match field(&o, "dialect") {
                None => None,
                Some(d) => Some(from_json(d.clone(), "dialect")?),
            },
            strict_lossy: field(&o, "strictLossy")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ..plc_io::LoadOpts::default()
        };
        let root = self.config.workspace_root.clone();
        let (full, bytes) = read_checked(root.as_deref(), path, self.config.max_file_bytes)?;
        let hint = full
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project")
            .to_string();
        let ir = plc_io::load_project_ir_with_budget(
            plc_io::LoadSource::named(&bytes, &hint),
            &load,
            budget,
        )?;
        Ok(self.insert(ir))
    }

    fn project_info(&self, args: &Value) -> Result<Value, PlcError> {
        let ir = self.project(args, "id")?;
        Ok(json!({
            "name": ir.name,
            "dialect": ir.dialect.as_str(),
            "global_tags": ir.global_tags.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            "pous": ir.pous.iter().map(|p| json!({
                "name": p.name, "kind": p.kind, "language": p.language, "revision": p.revision,
            })).collect::<Vec<_>>(),
            "ledger": ir.ledger,
        }))
    }

    fn global_tag(&mut self, args: &Value) -> Result<Value, PlcError> {
        let tag = tag_from_spec(field(args, "tag").unwrap_or(&Value::Null), VarScope::Global)?;
        let ir = self.project_mut(args)?;
        if ir
            .global_tags
            .iter()
            .any(|t| ident::eq_ignore_case(&t.name, &tag.name))
        {
            return Err(bad(format!("global tag `{}` already exists", tag.name)));
        }
        ir.global_tags.push(tag);
        Ok(Value::Bool(true))
    }

    fn pou_add(&mut self, args: &Value) -> Result<Value, PlcError> {
        let spec = field(args, "pou").cloned().unwrap_or(Value::Null);
        let name = str_arg(&spec, "name")?.trim().to_string();
        if name.is_empty() {
            return Err(bad("POU name must not be empty"));
        }
        let kind = enum_arg(&spec, "kind", PouKind::Program)?;
        let language = enum_arg(&spec, "lang", PouLanguage::Ld)?;
        let mut variables = Vec::new();
        if let Some(vars) = field(&spec, "vars") {
            for v in vars
                .as_array()
                .ok_or_else(|| bad("`vars` must be an array"))?
            {
                let tag = tag_from_spec(v, VarScope::Local)?;
                if variables
                    .iter()
                    .any(|t: &ProjTag| ident::eq_ignore_case(&t.name, &tag.name))
                {
                    return Err(bad(format!("variable `{}` declared twice", tag.name)));
                }
                variables.push(tag);
            }
        }
        let return_type = opt_str(&spec, "returnType")?;
        let ir = self.project_mut(args)?;
        if ir
            .pous
            .iter()
            .any(|p| ident::eq_ignore_case(&p.name, &name))
        {
            return Err(bad(format!("POU `{name}` already exists")));
        }
        ir.pous.push(ProjPou {
            name: name.clone(),
            kind,
            language,
            revision: 0,
            return_type: return_type.map_or(FieldValue::Inherit, FieldValue::Explicit),
            variables,
            body: empty_body(language),
            span: None,
            extensions: UnknownAttrBag::default(),
        });
        Ok(json!({ "name": name }))
    }

    fn edit(
        &mut self,
        args: &Value,
        edit: impl FnOnce(&mut ProjPou) -> Result<(), PlcError>,
    ) -> Result<Value, PlcError> {
        let pou = str_arg(args, "pou")?.to_string();
        let ir = self.project_mut(args)?;
        let mut result = Ok(());
        if !ir.edit_pou(&pou, |p| result = edit(p)) {
            return Err(bad(format!("unknown POU `{pou}`")).with_path(format!("pous/{pou}")));
        }
        result.map(|()| Value::Bool(true))
    }

    /// `p.dataType(def)`: append a UDT / alias definition verbatim.
    fn data_type(&mut self, args: &Value, budget: &mut FuelBudget) -> Result<Value, PlcError> {
        let def: plc_ir::DataTypeDef = from_json(
            field(args, "def").cloned().unwrap_or(Value::Null),
            "data type definition",
        )?;
        budget.consume(steps(def.fields.len()), "data type fields")?;
        let ir = self.project_mut(args)?;
        if !def.name.trim().is_empty()
            && ir
                .data_types
                .iter()
                .any(|d| ident::eq_ignore_case(&d.name, &def.name))
        {
            return Err(bad(format!("data type `{}` already exists", def.name)));
        }
        ir.data_types.push(def);
        Ok(Value::Bool(true))
    }

    /// `pou.body(body)`: set a `PouBody` verbatim, keeping the POU language
    /// (for language / body pairs no typed builder produces).
    fn pou_raw_body(&mut self, args: &Value, budget: &mut FuelBudget) -> Result<Value, PlcError> {
        let raw = field(args, "body").cloned().unwrap_or(Value::Null);
        budget.consume_bytes(raw.to_string().len(), "raw POU body")?;
        let body: PouBody = from_json(raw, "POU body")?;
        self.edit(args, |p| {
            p.body = body;
            Ok(())
        })
    }

    fn pou_var(&mut self, args: &Value) -> Result<Value, PlcError> {
        let tag = tag_from_spec(field(args, "tag").unwrap_or(&Value::Null), VarScope::Local)?;
        self.edit(args, |p| {
            if p.variables
                .iter()
                .any(|t| ident::eq_ignore_case(&t.name, &tag.name))
            {
                return Err(bad(format!(
                    "variable `{}` already declared in `{}`",
                    tag.name, p.name
                )));
            }
            p.variables.push(tag);
            Ok(())
        })
    }

    fn pou_rung(&mut self, args: &Value, budget: &mut FuelBudget) -> Result<Value, PlcError> {
        let comment = opt_str(args, "comment")?;
        let explicit_number = match field(args, "number") {
            None => None,
            Some(n) => Some(
                n.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| bad("rung `number` must be a non-negative integer"))?,
            ),
        };
        let auto_declare = match field(args, "autoDeclare") {
            None => true,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| bad("`autoDeclare` must be a boolean"))?,
        };
        let mut raw = field(args, "root")
            .cloned()
            .ok_or_else(|| bad("missing rung `root`"))?;
        let number = {
            let ir = self.project(args, "id")?;
            let pou = str_arg(args, "pou")?;
            match ir
                .pous
                .iter()
                .find(|p| ident::eq_ignore_case(&p.name, pou))
                .map(|p| &p.body)
            {
                Some(PouBody::Ladder(rungs)) => explicit_number.unwrap_or(rungs.len()),
                Some(_) => {
                    return Err(PlcError::unsupported(format!(
                        "POU `{pou}` is not a Ladder (lang: 'ld') POU"
                    )))
                }
                None => return Err(bad(format!("unknown POU `{pou}`"))),
            }
        };
        let mut next = 0;
        fill_ld_ids(&mut raw, number, &mut next, budget, 0)?;
        let root: LdNode = from_json(raw, "ladder rung")?;
        let mut instances = Vec::new();
        if auto_declare {
            collect_fb_instances(&root, &mut instances);
        }
        let globals: Vec<String> = self
            .project(args, "id")?
            .global_tags
            .iter()
            .map(|t| t.name.clone())
            .collect();
        self.edit(args, |p| {
            for (inst, fb) in instances {
                let declared = p
                    .variables
                    .iter()
                    .any(|t| ident::eq_ignore_case(&t.name, &inst))
                    || globals.iter().any(|g| ident::eq_ignore_case(g, &inst));
                if !declared {
                    p.variables.push(ProjTag {
                        name: inst,
                        data_type: fb,
                        scope: VarScope::Local,
                        address: FieldValue::Inherit,
                        initial_value: FieldValue::Inherit,
                        comment: FieldValue::Inherit,
                        retain: FieldValue::Inherit,
                        extensions: UnknownAttrBag::default(),
                    });
                }
            }
            if let PouBody::Ladder(rungs) = &mut p.body {
                rungs.push(Rung {
                    number,
                    comment,
                    root,
                    raw_text: None,
                });
            }
            Ok(())
        })
    }

    fn pou_body(&mut self, method: &str, args: &Value) -> Result<Value, PlcError> {
        let (language, body) = match method {
            "pou_st" => (
                PouLanguage::St,
                PouBody::StructuredText(str_arg(args, "source")?.to_string()),
            ),
            "pou_il" => (
                PouLanguage::Il,
                PouBody::InstructionList(str_arg(args, "source")?.to_string()),
            ),
            "pou_fbd" => (
                PouLanguage::Fbd,
                PouBody::Fbd(from_json(
                    field(args, "graph").cloned().unwrap_or(Value::Null),
                    "FBD graph",
                )?),
            ),
            _ => (
                PouLanguage::Sfc,
                PouBody::Sfc(from_json(
                    field(args, "chart").cloned().unwrap_or(Value::Null),
                    "SFC chart",
                )?),
            ),
        };
        self.edit(args, |p| {
            p.language = language;
            p.body = body;
            Ok(())
        })
    }

    fn project_save(&mut self, args: &Value, budget: &mut FuelBudget) -> Result<Value, PlcError> {
        let path = str_arg(args, "path")?.to_string();
        let o = opts(args);
        let format = format_of(&path, opt_str(&o, "format")?)?;
        let overwrite = field(&o, "overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (text, warnings) = encode(self.project(args, "id")?, &format, budget)?;
        let root = self.config.workspace_root.clone();
        write_checked(root.as_deref(), &path, text.as_bytes(), overwrite)?;
        Ok(json!({ "path": path, "format": format, "bytes": text.len(), "warnings": warnings }))
    }

    fn verify_ironplc(&self, args: &Value, budget: &mut FuelBudget) -> Result<Value, PlcError> {
        let ir = self.project(args, "id")?;
        if !self.config.allow_external_tools {
            return Ok(json!({
                "available": false,
                "passed": null,
                "verified_by": [],
                "vendor_ide_tested": false,
                "detail": "external tools are disabled in this sandbox (VmConfig::allow_external_tools = false); nothing was verified",
            }));
        }
        let (st, _) = encode(ir, "st", budget)?;
        to_json(&plc_sim::verify_st_with_ironplc(&st))
    }

    fn render(&self, args: &Value, budget: &mut FuelBudget) -> Result<Value, PlcError> {
        let o = opts(args);
        let mut render = plc_render::RenderOpts::default();
        if let Some(n) = field(&o, "textMaxLines") {
            render.text_max_lines = n
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| bad("`textMaxLines` must be a non-negative integer"))?;
        }
        let pou = opt_str(&o, "pou")?;
        let sem = self.freeze_project(args, budget)?;
        match pou {
            Some(name) => to_json(&plc_render::render_semir_pou(&sem, &name, &render, budget)?),
            None => to_json(&plc_render::render_semir_project(&sem, &render, budget)?),
        }
    }
}

impl engine::HostBridge for PlcVmHost {
    fn host_call(
        &mut self,
        method: &str,
        args: &Value,
        budget: &mut FuelBudget,
    ) -> Result<Value, PlcError> {
        self.call(method, args, budget)
    }
}
