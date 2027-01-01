//! Static analysis, topology verification (`petgraph`), and rung-level semantic diff.
//!
//! # Rules
//!
//! [`lint_project`] runs every default rule below; [`lint_project_with_profile`]
//! additionally runs the opt-in naming rule `PLC018` for a [`NamingProfile`].
//! Identifier matching follows IEC 61131-3 (ASCII case-insensitive) wherever a rule
//! compares names across scopes.
//!
//! | Rule | Severity | Check |
//! |---|---|---|
//! | `PLC001` | error | Double non-latch coil write across rungs |
//! | `PLC002` | info | Unused local variable / global tag |
//! | `PLC003` | error | Undefined tag referenced in LD / FBD |
//! | `PLC004` | warning | Empty POU, rung, textual body, FBD graph or SFC chart |
//! | `PLC005` | error | Cycle in the POU call graph |
//! | `PLC006` | info | Non-program POU never called |
//! | `PLC007` | error / warning | SFC without initial step / unreachable SFC step |
//! | `PLC008` | error | Division or `MOD` by literal zero (ST, FBD) |
//! | `PLC009` | warning | FB instance reused in LD; `R_TRIG`/`F_TRIG` called twice in ST |
//! | `PLC010` | warning | SFC dead-end / constant-`FALSE` trap / dangling transition |
//! | `PLC011` | warning | ST cyclomatic complexity or LD rung count above limit |
//! | `PLC012` | info | Undocumented variables, global tags or rungs |
//! | `PLC013` | warning | Local variable shadows a global tag (PLCopen N5) |
//! | `PLC014` | warning | Identifier is an IEC keyword / standard type name, or meaningless (`Temp`, `Data`, `Info`, `Buf`, `Str`) (PLCopen N3) |
//! | `PLC015` | info | Magic number in ST code (`0`, `1`, `-1`, `0.0`, `1.0` and `VAR CONSTANT` blocks exempt) |
//! | `PLC016` | info | POU uses the Instruction List (`IL`) language deprecated by IEC 61131-3 Ed.3 |
//! | `PLC017` | warning | Stateful `TON`/`TOF`/`TP`/`CTU`/`CTD`/`CTUD`/`RS`/`SR` instance invoked more than once in one POU (LD / FBD / ST) |
//! | `PLC018` | info | Naming convention violation for the selected [`NamingProfile`] (opt-in) |
//! | `PLC019` | error / warning / info | `SemIR` structural mark kept verbatim: dead rung, dangling FBD pin, duplicate output coil (when `PLC001` misses it), redundant parallel branch, invalid identifier, missing type ([`lint_semir`] only) |
//! | `PLC020` | warning | Overlapping physical writes: two different targets share bits under the [`plc_ir::DialectProfile`] byte layout (S7 `%MW0` = `%MB0` high + `%MB1` low, `%M0.0` = bit 8, `%M1.0` = bit 0, slice `.%X0` = LSB) ([`lint_semir`] only) |
//! | `PLC021` | warning | `RockwellLogix` asynchronous I/O: the same physical input read at several sites in one scan without a buffer ([`lint_semir`] only) |
//!
//! `PLC009` and `PLC017` may both fire for a timer/counter instance reused in LD:
//! `PLC009` is the generic instance-reuse check, `PLC017` the type-aware state-tearing
//! check that also covers FBD and ST.
//!
//! # `SemIR` entry points (golden spec v1.2)
//!
//! [`lint_semir`] and [`export_ld_smtlib_from_semir`] accept only a frozen
//! [`plc_ir::SemIR`] plus an explicit `&mut FuelBudget`; their execution view is
//! produced exclusively by [`plc_ir::lower_to_exec`] / [`plc_ir::lower_pou_to_exec`].
//! The legacy `Project` entry points stay unchanged for backward compatibility.
//!
//! # Formal verification
//!
//! [`export_ld_smtlib_skeleton`] lowers a pure-Boolean Ladder POU into an SMT-LIB2
//! single-scan transition relation for Z3 / ESBMC-PLC+ style checks;
//! [`export_ld_smtlib_from_semir`] does the same from the `ExecIR` op stream and
//! states the dialect and every unsupported construct in the file header.

mod naming;
mod phys;
mod safety;
mod semir;
#[cfg(test)]
mod semir_tests;
mod smt;

pub use naming::{NamingProfile, ParseNamingProfileError};
pub use semir::lint_semir;
pub use smt::{
    export_ld_smtlib_from_semir, export_ld_smtlib_from_semir_with, export_ld_smtlib_skeleton,
    export_ld_smtlib_skeleton_with, SmtExportOptions,
};

use petgraph::algo::is_cyclic_directed;
use petgraph::graph::DiGraph;
use petgraph::visit::Bfs;
use petgraph::Direction;
use plc_ir::{
    FbdGraph, FbdNodeKind, LdNode, Pou, PouBody, PouKind, Project, Rung, Severity, Tag, VarScope,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// `PLC011` threshold: a Structured Text POU whose cyclomatic complexity exceeds
/// this value is reported as too complex.
pub const MAX_CYCLOMATIC_COMPLEXITY: usize = 15;

/// `PLC011` threshold: a Ladder POU with more rungs than this is reported as too large.
pub const MAX_RUNGS_PER_POU: usize = 50;

/// Pseudo POU name used for project-wide (global) findings and diffs.
const GLOBAL_SCOPE: &str = "<global>";

/// Standard IEC 61131-3 edge-trigger FB types whose instances keep edge memory
/// and therefore must be called exactly once per scan (`PLC009`).
const EDGE_TRIGGER_FB_TYPES: &[&str] = &["R_TRIG", "F_TRIG"];

/// Structured Text keywords that open a decision point (`PLC011` / metrics).
const ST_BRANCH_KEYWORDS: &[&str] = &["IF", "ELSIF", "CASE", "FOR", "WHILE", "REPEAT"];

/// IEC numeric type prefixes accepted on typed literals such as `INT#0`.
const NUMERIC_TYPE_PREFIXES: &[&str] = &[
    "SINT", "INT", "DINT", "LINT", "USINT", "UINT", "UDINT", "ULINT", "REAL", "LREAL", "BYTE",
    "WORD", "DWORD", "LWORD",
];

/// Single lint finding with stable rule code and IR path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintFinding {
    pub rule: String,
    pub severity: Severity,
    pub pou: String,
    pub location: String,
    pub message: String,
}

/// Aggregated static analysis report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintReport {
    pub project: String,
    pub error_count: usize,
    pub warning_count: usize,
    pub info_count: usize,
    pub findings: Vec<LintFinding>,
    /// Per-POU size / coupling / complexity metrics, in project POU order.
    #[serde(default)]
    pub metrics: Vec<PouMetrics>,
}

/// Size, coupling, and complexity metrics for one POU.
///
/// `call_out_degree` / `call_in_degree` count distinct edges of the project-internal
/// POU call graph (calls to library FBs such as `TON` that are not POUs of the
/// project are not counted). `cyclomatic_complexity` is `0` for an empty body,
/// `1 + branch keywords` for ST, `1 + extra parallel branches` for Ladder,
/// `transitions - steps + 2` (at least 1) for SFC, and `1` otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PouMetrics {
    pub pou: String,
    pub rung_count: usize,
    pub var_count: usize,
    pub call_out_degree: usize,
    pub call_in_degree: usize,
    pub cyclomatic_complexity: usize,
}

impl LintReport {
    pub fn exceeds(&self, threshold: Severity) -> bool {
        self.findings.iter().any(|f| f.severity >= threshold)
    }
}

/// Rung-level diff entry between two project snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RungDiff {
    pub pou: String,
    pub rung: usize,
    pub status: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Semantic project diff report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffReport {
    pub changed: bool,
    pub added_pous: Vec<String>,
    pub removed_pous: Vec<String>,
    pub added_global_tags: Vec<String>,
    pub removed_global_tags: Vec<String>,
    pub rung_diffs: Vec<RungDiff>,
    pub text_body_changes: Vec<String>,
    /// Variable-level changes for every POU present in both snapshots and for
    /// global tags (reported under the `<global>` pseudo POU).
    #[serde(default)]
    pub variable_diffs: Vec<VariableDiff>,
}

/// Variable declaration diff entry (`status` is `added`, `removed`, or `modified`).
///
/// `modified` means the declared `data_type` (compared case-insensitively, as IEC
/// type names are case-insensitive) or the `scope` changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableDiff {
    pub pou: String,
    pub name: String,
    pub status: String,
    pub before_data_type: Option<String>,
    pub after_data_type: Option<String>,
    pub before_scope: Option<VarScope>,
    pub after_scope: Option<VarScope>,
}

/// Run deterministic static analysis rules (`PLC001`–`PLC017`) across a [`Project`].
///
/// Equivalent to [`lint_project_with_profile`] with [`NamingProfile::None`].
pub fn lint_project(project: &Project) -> LintReport {
    lint_project_with_profile(project, NamingProfile::None)
}

/// Run every default rule plus the `PLC018` naming checks for `profile`.
///
/// With [`NamingProfile::None`] the report is identical to [`lint_project`].
pub fn lint_project_with_profile(project: &Project, profile: NamingProfile) -> LintReport {
    lint_core(project, profile, CoreOpts::LEGACY)
}

/// Switches of the shared rule core (legacy `Project` entry vs. `SemIR` view).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CoreOpts {
    /// `PLC012` variable documentation. `SemIR` intentionally drops declaration
    /// comments (non-semantic), so the `SemIR` view cannot evaluate it.
    pub(crate) variable_docs: bool,
}

impl CoreOpts {
    pub(crate) const LEGACY: Self = Self {
        variable_docs: true,
    };
    pub(crate) const SEMIR_VIEW: Self = Self {
        variable_docs: false,
    };
}

/// Shared rule core (`PLC001`–`PLC018`) over a read-only [`Project`] view.
pub(crate) fn lint_core(project: &Project, profile: NamingProfile, opts: CoreOpts) -> LintReport {
    let mut findings = Vec::new();
    let global_tags = project.global_tag_names();
    let mut global_used: BTreeSet<String> = BTreeSet::new();
    let pou_names: BTreeMap<String, PouKind> = project
        .pous
        .iter()
        .map(|p| (p.name.clone(), p.kind))
        .collect();

    // Build POU call graph via petgraph.
    let mut call_graph = DiGraph::<String, ()>::new();
    let mut node_map = BTreeMap::new();
    for p in &project.pous {
        node_map.insert(p.name.clone(), call_graph.add_node(p.name.clone()));
    }
    let mut called_pous: BTreeSet<String> = BTreeSet::new();

    for pou in &project.pous {
        let local_tags: BTreeSet<String> = pou.variables.iter().map(|v| v.name.clone()).collect();
        let refs = pou.collect_tag_refs();
        let all_refs = refs.all();

        for name in &all_refs {
            if global_tags.contains(name) {
                global_used.insert(name.clone());
            }
        }

        // PLC004: Empty POU / Empty Rung
        match &pou.body {
            PouBody::Empty => findings.push(LintFinding {
                rule: "PLC004".into(),
                severity: Severity::Warning,
                pou: pou.name.clone(),
                location: pou.name.clone(),
                message: "POU body is empty".into(),
            }),
            PouBody::Ladder(rungs) => {
                if rungs.is_empty() {
                    findings.push(LintFinding {
                        rule: "PLC004".into(),
                        severity: Severity::Warning,
                        pou: pou.name.clone(),
                        location: pou.name.clone(),
                        message: "Ladder POU contains no rungs".into(),
                    });
                }
                let mut normal_coil_writes: BTreeMap<String, Vec<usize>> = BTreeMap::new();
                for rung in rungs {
                    if rung.root.is_empty() {
                        findings.push(LintFinding {
                            rule: "PLC004".into(),
                            severity: Severity::Warning,
                            pou: pou.name.clone(),
                            location: format!("{}#rung{}", pou.name, rung.number),
                            message: "Rung has no logic elements".into(),
                        });
                    }
                    let mut coils = Vec::new();
                    rung.root.collect_normal_coils(&mut coils);
                    for (_id, tag) in coils {
                        normal_coil_writes.entry(tag).or_default().push(rung.number);
                    }
                }
                // PLC001: Double non-latch coil write
                for (tag, rung_nums) in normal_coil_writes {
                    if rung_nums.len() > 1 {
                        findings.push(LintFinding {
                            rule: "PLC001".into(),
                            severity: Severity::Error,
                            pou: pou.name.clone(),
                            location: format!("{}:{}", pou.name, tag),
                            message: format!(
                                "Double coil on '{tag}' across rungs {rung_nums:?}; last scan write wins"
                            ),
                        });
                    }
                }
            }
            PouBody::StructuredText(src) | PouBody::InstructionList(src) => {
                if src.trim().is_empty() {
                    findings.push(LintFinding {
                        rule: "PLC004".into(),
                        severity: Severity::Warning,
                        pou: pou.name.clone(),
                        location: pou.name.clone(),
                        message: "Textual POU body is empty".into(),
                    });
                }
            }
            PouBody::Sfc(chart) => {
                check_sfc_topology(&pou.name, chart, &mut findings);
            }
            PouBody::Fbd(graph) => {
                if graph.nodes.is_empty() {
                    findings.push(LintFinding {
                        rule: "PLC004".into(),
                        severity: Severity::Warning,
                        pou: pou.name.clone(),
                        location: pou.name.clone(),
                        message: "FBD graph contains no nodes".into(),
                    });
                }
            }
        }

        // PLC008-PLC012: extended rule pack (literal zero divisors, edge-instance reuse,
        // complexity, missing documentation).
        check_extended_rules(project, pou, opts, &mut findings);

        // PLC013-PLC017: industrial-safety rule pack (shadowing, reserved/meaningless
        // identifiers, magic numbers, deprecated IL, stateful instance reuse).
        safety::check_pou(project, pou, &mut findings);

        // PLC002: Unused local tags
        for tag in &local_tags {
            if !all_refs.contains(tag) {
                findings.push(LintFinding {
                    rule: "PLC002".into(),
                    severity: Severity::Info,
                    pou: pou.name.clone(),
                    location: format!("{}:{}", pou.name, tag),
                    message: format!("Local variable '{tag}' is declared but never referenced"),
                });
            }
        }

        // PLC003: Undefined tags (skip free-form ST/IL identifier scraping to avoid false positives)
        if matches!(pou.body, PouBody::Ladder(_) | PouBody::Fbd(_)) {
            for r in &all_refs {
                if !local_tags.contains(r) && !global_tags.contains(r) {
                    findings.push(LintFinding {
                        rule: "PLC003".into(),
                        severity: Severity::Error,
                        pou: pou.name.clone(),
                        location: format!("{}:{}", pou.name, r),
                        message: format!(
                            "Tag '{r}' is referenced in logic but not declared locally or globally"
                        ),
                    });
                }
            }
        }

        // Record call graph edges for known POUs
        if let Some(&from_idx) = node_map.get(&pou.name) {
            for callee in pou.collect_callees() {
                if pou_names.contains_key(&callee) {
                    called_pous.insert(callee.clone());
                    if let Some(&to_idx) = node_map.get(&callee) {
                        call_graph.add_edge(from_idx, to_idx, ());
                    }
                }
            }
        }
    }

    // PLC002: Unused global tags
    for g in &global_tags {
        if !global_used.contains(g) {
            findings.push(LintFinding {
                rule: "PLC002".into(),
                severity: Severity::Info,
                pou: "<global>".into(),
                location: format!("<global>:{g}"),
                message: format!("Global tag '{g}' is declared but never referenced"),
            });
        }
    }

    // PLC012: Undocumented global tags
    if opts.variable_docs {
        push_undocumented_vars(GLOBAL_SCOPE, &project.global_tags, &mut findings);
    }

    // PLC014: reserved / meaningless global tag and data type names
    safety::check_project_identifiers(project, &mut findings);

    // PLC018: opt-in naming convention profile
    naming::check_naming(project, profile, &mut findings);

    // PLC005: Call-graph cycle
    if is_cyclic_directed(&call_graph) {
        findings.push(LintFinding {
            rule: "PLC005".into(),
            severity: Severity::Error,
            pou: "<project>".into(),
            location: "<call_graph>".into(),
            message: "Cycle detected in POU call graph (forbidden in deterministic PLC scans)"
                .into(),
        });
    }

    // PLC006: Dead non-program POUs
    for pou in &project.pous {
        if !matches!(pou.kind, PouKind::Program) && !called_pous.contains(&pou.name) {
            findings.push(LintFinding {
                rule: "PLC006".into(),
                severity: Severity::Info,
                pou: pou.name.clone(),
                location: pou.name.clone(),
                message: format!("POU '{}' is never called by any other POU", pou.name),
            });
        }
    }

    let metrics: Vec<PouMetrics> = project
        .pous
        .iter()
        .map(|pou| {
            let (call_out_degree, call_in_degree) = node_map
                .get(&pou.name)
                .map(|&ni| {
                    (
                        call_graph
                            .neighbors_directed(ni, Direction::Outgoing)
                            .count(),
                        call_graph
                            .neighbors_directed(ni, Direction::Incoming)
                            .count(),
                    )
                })
                .unwrap_or((0, 0));
            PouMetrics {
                pou: pou.name.clone(),
                rung_count: match &pou.body {
                    PouBody::Ladder(rungs) => rungs.len(),
                    _ => 0,
                },
                var_count: pou.variables.len(),
                call_out_degree,
                call_in_degree,
                cyclomatic_complexity: pou_cyclomatic_complexity(pou),
            }
        })
        .collect();

    let error_count = findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .count();
    let warning_count = findings
        .iter()
        .filter(|f| f.severity == Severity::Warning)
        .count();
    let info_count = findings
        .iter()
        .filter(|f| f.severity == Severity::Info)
        .count();

    LintReport {
        project: project.name.clone(),
        error_count,
        warning_count,
        info_count,
        findings,
        metrics,
    }
}

fn check_sfc_topology(pou_name: &str, chart: &plc_ir::SfcChart, findings: &mut Vec<LintFinding>) {
    if chart.steps.is_empty() {
        findings.push(LintFinding {
            rule: "PLC004".into(),
            severity: Severity::Warning,
            pou: pou_name.into(),
            location: pou_name.into(),
            message: "SFC chart contains no steps".into(),
        });
        return;
    }
    let mut g = DiGraph::<String, ()>::new();
    let mut idx = BTreeMap::new();
    let mut initials = Vec::new();
    for step in &chart.steps {
        let ni = g.add_node(step.id.clone());
        idx.insert(step.id.clone(), ni);
        if step.initial {
            initials.push(ni);
        }
    }
    // Per step: number of outgoing transitions to an existing step, and how many of
    // those can ever fire (condition is not the constant `FALSE`).
    let mut out_any: BTreeMap<&str, usize> = BTreeMap::new();
    let mut out_live: BTreeMap<&str, usize> = BTreeMap::new();
    for tr in &chart.transitions {
        // PLC010: transitions pointing at non-existent steps stall the sequence.
        for (role, step_id) in [("source", &tr.from_step), ("target", &tr.to_step)] {
            if !idx.contains_key(step_id) {
                findings.push(LintFinding {
                    rule: "PLC010".into(),
                    severity: Severity::Warning,
                    pou: pou_name.into(),
                    location: format!("{pou_name}:{}", tr.id),
                    message: format!(
                        "SFC transition '{}' references unknown {role} step '{step_id}'; the sequence cannot advance through it",
                        tr.id
                    ),
                });
            }
        }
        if let (Some(&from), Some(&to)) = (idx.get(&tr.from_step), idx.get(&tr.to_step)) {
            g.add_edge(from, to, ());
            *out_any.entry(tr.from_step.as_str()).or_default() += 1;
            if !tr.condition.trim().eq_ignore_ascii_case("FALSE") {
                *out_live.entry(tr.from_step.as_str()).or_default() += 1;
            }
        }
    }
    // A missing initial step is reported once by PLC007 (Error); PLC010 deliberately
    // does not repeat it, and dead-end checks below need a well-defined start.
    if initials.is_empty() {
        findings.push(LintFinding {
            rule: "PLC007".into(),
            severity: Severity::Error,
            pou: pou_name.into(),
            location: pou_name.into(),
            message: "SFC chart has no initial step".into(),
        });
        return;
    }
    let mut reachable = BTreeSet::new();
    for start in initials {
        let mut bfs = Bfs::new(&g, start);
        while let Some(n) = bfs.next(&g) {
            reachable.insert(n);
        }
    }
    for step in &chart.steps {
        if let Some(&ni) = idx.get(&step.id) {
            if !reachable.contains(&ni) {
                findings.push(LintFinding {
                    rule: "PLC007".into(),
                    severity: Severity::Warning,
                    pou: pou_name.into(),
                    location: format!("{pou_name}:{}", step.name),
                    message: format!(
                        "SFC step '{}' is unreachable from any initial step",
                        step.name
                    ),
                });
            }
        }
    }
    // PLC010: dead-end / trap steps. Only steps reachable from an initial step (i.e.
    // the initial step itself or a step with an incoming path) are checked, so a
    // step already flagged as unreachable by PLC007 is not reported twice.
    for step in &chart.steps {
        let Some(ni) = idx.get(&step.id) else {
            continue;
        };
        if !reachable.contains(ni) {
            continue;
        }
        let any = out_any.get(step.id.as_str()).copied().unwrap_or(0);
        let live = out_live.get(step.id.as_str()).copied().unwrap_or(0);
        let message = if any == 0 {
            format!(
                "SFC step '{}' has no outgoing transition; the chart deadlocks once it becomes active",
                step.name
            )
        } else if live == 0 {
            format!(
                "All outgoing transitions of SFC step '{}' are constant FALSE; the step is a trap",
                step.name
            )
        } else {
            continue;
        };
        findings.push(LintFinding {
            rule: "PLC010".into(),
            severity: Severity::Warning,
            pou: pou_name.into(),
            location: format!("{pou_name}:{}", step.name),
            message,
        });
    }
}

/// Extended per-POU rules: `PLC008`, `PLC009`, `PLC011`, and `PLC012`.
fn check_extended_rules(
    project: &Project,
    pou: &Pou,
    opts: CoreOpts,
    findings: &mut Vec<LintFinding>,
) {
    match &pou.body {
        PouBody::StructuredText(src) => {
            let clean = strip_st_comments_and_strings(src);
            check_st_zero_divisors(&pou.name, &clean, findings);
            check_st_edge_trigger_reuse(project, pou, &clean, findings);
            let cc = st_cyclomatic_complexity(&clean);
            if cc > MAX_CYCLOMATIC_COMPLEXITY {
                findings.push(LintFinding {
                    rule: "PLC011".into(),
                    severity: Severity::Warning,
                    pou: pou.name.clone(),
                    location: pou.name.clone(),
                    message: format!(
                        "Cyclomatic complexity {cc} exceeds the limit of {MAX_CYCLOMATIC_COMPLEXITY}; consider splitting the POU"
                    ),
                });
            }
        }
        PouBody::Fbd(graph) => check_fbd_zero_divisors(&pou.name, graph, findings),
        PouBody::Ladder(rungs) => {
            check_ld_instance_reuse(&pou.name, rungs, findings);
            if rungs.len() > MAX_RUNGS_PER_POU {
                findings.push(LintFinding {
                    rule: "PLC011".into(),
                    severity: Severity::Warning,
                    pou: pou.name.clone(),
                    location: pou.name.clone(),
                    message: format!(
                        "Ladder POU has {} rungs, exceeding the limit of {MAX_RUNGS_PER_POU}; consider splitting the POU",
                        rungs.len()
                    ),
                });
            }
            // PLC012: undocumented rungs. Empty rungs are already reported by PLC004.
            let undocumented: Vec<usize> = rungs
                .iter()
                .filter(|r| !r.root.is_empty())
                .filter(|r| r.comment.as_deref().is_none_or(|c| c.trim().is_empty()))
                .map(|r| r.number)
                .collect();
            if !undocumented.is_empty() {
                findings.push(LintFinding {
                    rule: "PLC012".into(),
                    severity: Severity::Info,
                    pou: pou.name.clone(),
                    location: format!("{}#rungs", pou.name),
                    message: format!(
                        "{} rung(s) have no comment: {undocumented:?}",
                        undocumented.len()
                    ),
                });
            }
        }
        PouBody::Sfc(_) | PouBody::InstructionList(_) | PouBody::Empty => {}
    }
    if opts.variable_docs {
        push_undocumented_vars(&pou.name, &pou.variables, findings);
    }
}

/// `PLC012`: one aggregated finding per scope listing variables without a description.
fn push_undocumented_vars(scope: &str, tags: &[Tag], findings: &mut Vec<LintFinding>) {
    let names: Vec<&str> = tags
        .iter()
        .filter(|t| t.comment.as_deref().is_none_or(|c| c.trim().is_empty()))
        .map(|t| t.name.as_str())
        .collect();
    if names.is_empty() {
        return;
    }
    findings.push(LintFinding {
        rule: "PLC012".into(),
        severity: Severity::Info,
        pou: scope.into(),
        location: format!("{scope}#variables"),
        message: format!(
            "{} variable(s) have no description: {}",
            names.len(),
            names.join(", ")
        ),
    });
}

/// `PLC009` (Ladder): the same FB instance invoked by more than one block.
fn check_ld_instance_reuse(pou_name: &str, rungs: &[Rung], findings: &mut Vec<LintFinding>) {
    let mut uses: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for rung in rungs {
        collect_block_instances(&rung.root, rung.number, &mut uses);
    }
    for (inst, rung_nums) in uses {
        if rung_nums.len() > 1 {
            findings.push(LintFinding {
                rule: "PLC009".into(),
                severity: Severity::Warning,
                pou: pou_name.into(),
                location: format!("{pou_name}:{inst}"),
                message: format!(
                    "FB instance '{inst}' is invoked {} times (rungs {rung_nums:?}); repeated calls corrupt its internal edge/timer state",
                    rung_nums.len()
                ),
            });
        }
    }
}

fn collect_block_instances(node: &LdNode, rung: usize, out: &mut BTreeMap<String, Vec<usize>>) {
    match node {
        LdNode::Series { items } => {
            for i in items {
                collect_block_instances(i, rung, out);
            }
        }
        LdNode::Parallel { branches } => {
            for b in branches {
                collect_block_instances(b, rung, out);
            }
        }
        LdNode::Block {
            instance: Some(inst),
            ..
        } => {
            let inst = inst.trim();
            if !inst.is_empty() {
                out.entry(inst.to_string()).or_default().push(rung);
            }
        }
        _ => {}
    }
}

/// `PLC009` (ST): an `R_TRIG` / `F_TRIG` instance called more than once.
fn check_st_edge_trigger_reuse(
    project: &Project,
    pou: &Pou,
    clean: &str,
    findings: &mut Vec<LintFinding>,
) {
    // Upper-cased name -> declared name; locals shadow globals.
    let mut edge_instances: BTreeMap<String, &str> = BTreeMap::new();
    for tag in project.global_tags.iter().chain(pou.variables.iter()) {
        let ty = tag.data_type.trim();
        if EDGE_TRIGGER_FB_TYPES
            .iter()
            .any(|t| t.eq_ignore_ascii_case(ty))
        {
            edge_instances.insert(tag.name.to_ascii_uppercase(), tag.name.as_str());
        }
    }
    if edge_instances.is_empty() {
        return;
    }
    let chars: Vec<char> = clean.chars().collect();
    let mut calls: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for word in st_words(&chars) {
        let Some(&name) = edge_instances.get(&word.upper) else {
            continue;
        };
        let preceded_by_dot = word.start > 0 && chars[word.start - 1] == '.';
        let next = chars[word.end..].iter().find(|c| !c.is_whitespace());
        if !preceded_by_dot && next == Some(&'(') {
            calls
                .entry(name)
                .or_default()
                .push(line_of(&chars, word.start));
        }
    }
    for (name, lines) in calls {
        if lines.len() > 1 {
            findings.push(LintFinding {
                rule: "PLC009".into(),
                severity: Severity::Warning,
                pou: pou.name.clone(),
                location: format!("{}:{name}", pou.name),
                message: format!(
                    "Edge trigger instance '{name}' is called {} times (lines {lines:?}); its edge memory is overwritten on each call",
                    lines.len()
                ),
            });
        }
    }
}

/// `PLC008` (ST): division or `MOD` by a literal zero.
fn check_st_zero_divisors(pou_name: &str, clean: &str, findings: &mut Vec<LintFinding>) {
    let chars: Vec<char> = clean.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let op_end = if chars[i] == '/' {
            Some(i + 1)
        } else if is_word_at(&chars, i, "MOD") {
            Some(i + 3)
        } else {
            None
        };
        if let Some(op_end) = op_end {
            if let Some(literal) = zero_operand_after(&chars, op_end) {
                let op = if chars[i] == '/' { "/" } else { "MOD" };
                let line = line_of(&chars, i);
                findings.push(LintFinding {
                    rule: "PLC008".into(),
                    severity: Severity::Error,
                    pou: pou_name.into(),
                    location: format!("{pou_name}:line{line}"),
                    message: format!(
                        "Division by literal zero (`{op} {literal}`) at line {line}; this faults the PLC at runtime"
                    ),
                });
            }
            i = op_end;
        } else {
            i += 1;
        }
    }
}

/// `PLC008` (FBD): constant zero wired into the divisor input `IN2` of `DIV` / `MOD`.
fn check_fbd_zero_divisors(pou_name: &str, graph: &FbdGraph, findings: &mut Vec<LintFinding>) {
    let nodes: BTreeMap<&str, &plc_ir::FbdNode> =
        graph.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    for edge in &graph.edges {
        let (Some(src), Some(dst)) = (
            nodes.get(edge.from_node.as_str()),
            nodes.get(edge.to_node.as_str()),
        ) else {
            continue;
        };
        if !matches!(dst.kind, FbdNodeKind::Block) || !matches!(src.kind, FbdNodeKind::Constant) {
            continue;
        }
        let block_type = dst.type_name.as_deref().unwrap_or(&dst.label).trim();
        let is_divider =
            block_type.eq_ignore_ascii_case("DIV") || block_type.eq_ignore_ascii_case("MOD");
        let is_divisor_pin = edge
            .to_pin
            .as_deref()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("IN2"));
        if is_divider && is_divisor_pin && is_zero_literal(&src.label) {
            findings.push(LintFinding {
                rule: "PLC008".into(),
                severity: Severity::Error,
                pou: pou_name.into(),
                location: format!("{pou_name}:{}", dst.id),
                message: format!(
                    "{} block '{}' receives literal zero '{}' on its divisor input IN2; this faults the PLC at runtime",
                    block_type.to_ascii_uppercase(),
                    dst.id,
                    src.label.trim()
                ),
            });
        }
    }
}

/// If the operand following an operator ending at `start` is a literal zero
/// (optionally signed and/or wrapped in parentheses), return its text.
fn zero_operand_after(chars: &[char], start: usize) -> Option<String> {
    let mut i = skip_ws(chars, start);
    let mut open_parens = 0usize;
    loop {
        match chars.get(i) {
            Some('(') => {
                open_parens += 1;
                i = skip_ws(chars, i + 1);
            }
            Some('+') | Some('-') => i = skip_ws(chars, i + 1),
            _ => break,
        }
    }
    let lit_start = i;
    let (end, is_zero) = parse_numeric_literal(chars, i)?;
    if !is_zero
        || chars
            .get(end)
            .is_some_and(|&c| is_ident_char(c) || c == '.' || c == '#')
    {
        return None;
    }
    if open_parens > 0 && chars.get(skip_ws(chars, end)) != Some(&')') {
        return None;
    }
    Some(chars[lit_start..end].iter().collect())
}

/// True when the whole `text` is a numeric literal equal to zero (`0`, `-0.0`, `INT#0`, `16#00`).
fn is_zero_literal(text: &str) -> bool {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut i = 0;
    if matches!(chars.first(), Some('+') | Some('-')) {
        i = 1;
    }
    matches!(parse_numeric_literal(&chars, i), Some((end, true)) if end == chars.len())
}

/// Parse an IEC numeric literal starting at `start`.
/// Returns the end index and whether its value is zero.
fn parse_numeric_literal(chars: &[char], start: usize) -> Option<(usize, bool)> {
    let mut i = start;
    // Optional typed-literal prefix such as `INT#` or `REAL#`.
    if chars.get(i).is_some_and(|c| c.is_ascii_alphabetic()) {
        let ident_end = scan_while(chars, i, is_ident_char);
        let ident: String = chars[i..ident_end].iter().collect();
        let typed = chars.get(ident_end) == Some(&'#')
            && NUMERIC_TYPE_PREFIXES
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&ident));
        if !typed {
            return None;
        }
        i = ident_end + 1;
    }
    if !chars.get(i).is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    let int_end = scan_while(chars, i, |c| c.is_ascii_digit() || c == '_');
    // Based literal: `2#...`, `8#...`, `16#...`.
    if chars.get(int_end) == Some(&'#') {
        let base: String = chars[i..int_end].iter().filter(|&&c| c != '_').collect();
        if !matches!(base.as_str(), "2" | "8" | "16") {
            return None;
        }
        let digits_start = int_end + 1;
        let end = scan_while(chars, digits_start, |c| c.is_ascii_hexdigit() || c == '_');
        let digits = &chars[digits_start..end];
        if !digits.iter().any(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        return Some((end, digits.iter().all(|&c| c == '0' || c == '_')));
    }
    let mut end = int_end;
    let mut zero = chars[i..int_end].iter().all(|&c| c == '0' || c == '_');
    if chars.get(end) == Some(&'.') && chars.get(end + 1).is_some_and(|c| c.is_ascii_digit()) {
        let frac_end = scan_while(chars, end + 1, |c| c.is_ascii_digit() || c == '_');
        zero &= chars[end + 1..frac_end]
            .iter()
            .all(|&c| c == '0' || c == '_');
        end = frac_end;
    }
    if matches!(chars.get(end), Some('e') | Some('E')) {
        let mut j = end + 1;
        if matches!(chars.get(j), Some('+') | Some('-')) {
            j += 1;
        }
        if chars.get(j).is_some_and(|c| c.is_ascii_digit()) {
            end = scan_while(chars, j, |c| c.is_ascii_digit() || c == '_');
        }
    }
    Some((end, zero))
}

/// Replace ST comments (`(* *)` with nesting, `/* */`, `//`) and string literals
/// with spaces, preserving line breaks so line numbers stay accurate.
fn strip_st_comments_and_strings(src: &str) -> String {
    fn blank(c: char) -> char {
        if c == '\n' {
            '\n'
        } else {
            ' '
        }
    }
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match (c, next) {
            ('(', Some('*')) => {
                let mut depth = 0usize;
                while i < chars.len() {
                    let nx = chars.get(i + 1).copied();
                    if chars[i] == '(' && nx == Some('*') {
                        depth += 1;
                        out.push_str("  ");
                        i += 2;
                    } else if chars[i] == '*' && nx == Some(')') {
                        depth -= 1;
                        out.push_str("  ");
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        out.push(blank(chars[i]));
                        i += 1;
                    }
                }
            }
            ('/', Some('*')) => {
                out.push_str("  ");
                i += 2;
                while i < chars.len() {
                    if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                        out.push_str("  ");
                        i += 2;
                        break;
                    }
                    out.push(blank(chars[i]));
                    i += 1;
                }
            }
            ('/', Some('/')) => {
                while i < chars.len() && chars[i] != '\n' {
                    out.push(' ');
                    i += 1;
                }
            }
            ('\'' | '"', _) => {
                out.push(' ');
                i += 1;
                while i < chars.len() {
                    let ch = chars[i];
                    if ch == '$' {
                        // `$` escapes the next character (e.g. `$'`, `$N`).
                        out.push(' ');
                        i += 1;
                        if i < chars.len() {
                            out.push(blank(chars[i]));
                            i += 1;
                        }
                        continue;
                    }
                    out.push(blank(ch));
                    i += 1;
                    if ch == c {
                        break;
                    }
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Identifier-like word in comment-free ST text.
struct StWord {
    upper: String,
    start: usize,
    end: usize,
}

/// Split comment-free ST into identifier words (numeric tokens are skipped).
fn st_words(chars: &[char]) -> Vec<StWord> {
    let mut words = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_alphabetic() || c == '_' {
            let end = scan_while(chars, i, is_ident_char);
            words.push(StWord {
                upper: chars[i..end]
                    .iter()
                    .collect::<String>()
                    .to_ascii_uppercase(),
                start: i,
                end,
            });
            i = end;
        } else if c.is_ascii_digit() {
            i = scan_while(chars, i, is_ident_char);
        } else {
            i += 1;
        }
    }
    words
}

/// `1 + number of branch keywords` in comment-free ST.
fn st_cyclomatic_complexity(clean: &str) -> usize {
    let chars: Vec<char> = clean.chars().collect();
    1 + st_words(&chars)
        .iter()
        .filter(|w| ST_BRANCH_KEYWORDS.contains(&w.upper.as_str()))
        .count()
}

/// Cyclomatic complexity estimate for any POU body (see [`PouMetrics`]).
fn pou_cyclomatic_complexity(pou: &Pou) -> usize {
    match &pou.body {
        PouBody::Empty => 0,
        PouBody::StructuredText(src) => {
            st_cyclomatic_complexity(&strip_st_comments_and_strings(src))
        }
        PouBody::Ladder(rungs) => {
            1 + rungs
                .iter()
                .map(|r| ld_extra_branches(&r.root))
                .sum::<usize>()
        }
        PouBody::Sfc(chart) => (chart.transitions.len() + 2)
            .saturating_sub(chart.steps.len())
            .max(1),
        PouBody::Fbd(_) | PouBody::InstructionList(_) => 1,
    }
}

fn ld_extra_branches(node: &LdNode) -> usize {
    match node {
        LdNode::Series { items } => items.iter().map(ld_extra_branches).sum(),
        LdNode::Parallel { branches } => {
            branches.len().saturating_sub(1) + branches.iter().map(ld_extra_branches).sum::<usize>()
        }
        _ => 0,
    }
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn scan_while(chars: &[char], start: usize, pred: impl Fn(char) -> bool) -> usize {
    let mut i = start;
    while i < chars.len() && pred(chars[i]) {
        i += 1;
    }
    i
}

fn skip_ws(chars: &[char], start: usize) -> usize {
    scan_while(chars, start, char::is_whitespace)
}

/// Case-insensitive whole-word match of `word` at `pos`.
fn is_word_at(chars: &[char], pos: usize, word: &str) -> bool {
    let len = word.chars().count();
    if pos + len > chars.len() || (pos > 0 && is_ident_char(chars[pos - 1])) {
        return false;
    }
    if chars.get(pos + len).is_some_and(|&c| is_ident_char(c)) {
        return false;
    }
    chars[pos..pos + len]
        .iter()
        .zip(word.chars())
        .all(|(a, b)| a.eq_ignore_ascii_case(&b))
}

/// 1-based line number of the character at `pos`.
fn line_of(chars: &[char], pos: usize) -> usize {
    1 + chars[..pos].iter().filter(|&&c| c == '\n').count()
}

/// Variable add/remove/type/scope changes between two declaration lists.
fn diff_variables(pou: &str, before: &[Tag], after: &[Tag], out: &mut Vec<VariableDiff>) {
    let b: BTreeMap<&str, &Tag> = before.iter().map(|t| (t.name.as_str(), t)).collect();
    let a: BTreeMap<&str, &Tag> = after.iter().map(|t| (t.name.as_str(), t)).collect();
    let names: BTreeSet<&str> = b.keys().chain(a.keys()).copied().collect();
    for name in names {
        let entry = |status: &str, bt: Option<&Tag>, at: Option<&Tag>| VariableDiff {
            pou: pou.to_string(),
            name: name.to_string(),
            status: status.into(),
            before_data_type: bt.map(|t| t.data_type.clone()),
            after_data_type: at.map(|t| t.data_type.clone()),
            before_scope: bt.map(|t| t.scope),
            after_scope: at.map(|t| t.scope),
        };
        match (b.get(name).copied(), a.get(name).copied()) {
            (Some(bt), Some(at)) => {
                let type_changed = !bt
                    .data_type
                    .trim()
                    .eq_ignore_ascii_case(at.data_type.trim());
                if type_changed || bt.scope != at.scope {
                    out.push(entry("modified", Some(bt), Some(at)));
                }
            }
            (None, Some(at)) => out.push(entry("added", None, Some(at))),
            (Some(bt), None) => out.push(entry("removed", Some(bt), None)),
            (None, None) => {}
        }
    }
}

/// Compare two [`Project`] snapshots at POU, global-tag, variable, and canonical rung level.
pub fn diff_projects(before: &Project, after: &Project) -> DiffReport {
    let b_tags = before.global_tag_names();
    let a_tags = after.global_tag_names();
    let added_global_tags: Vec<String> = a_tags.difference(&b_tags).cloned().collect();
    let removed_global_tags: Vec<String> = b_tags.difference(&a_tags).cloned().collect();

    let b_pous: BTreeMap<&str, &plc_ir::Pou> =
        before.pous.iter().map(|p| (p.name.as_str(), p)).collect();
    let a_pous: BTreeMap<&str, &plc_ir::Pou> =
        after.pous.iter().map(|p| (p.name.as_str(), p)).collect();

    let added_pous: Vec<String> = a_pous
        .keys()
        .filter(|k| !b_pous.contains_key(*k))
        .map(|s| (*s).to_string())
        .collect();
    let removed_pous: Vec<String> = b_pous
        .keys()
        .filter(|k| !a_pous.contains_key(*k))
        .map(|s| (*s).to_string())
        .collect();

    let mut rung_diffs = Vec::new();
    let mut text_body_changes = Vec::new();
    let mut variable_diffs = Vec::new();
    diff_variables(
        GLOBAL_SCOPE,
        &before.global_tags,
        &after.global_tags,
        &mut variable_diffs,
    );

    for (name, bp) in &b_pous {
        if let Some(ap) = a_pous.get(name) {
            diff_variables(name, &bp.variables, &ap.variables, &mut variable_diffs);
            match (&bp.body, &ap.body) {
                (PouBody::Ladder(br), PouBody::Ladder(ar)) => {
                    let bmap: BTreeMap<usize, String> = br
                        .iter()
                        .map(|r| (r.number, r.to_canonical_text()))
                        .collect();
                    let amap: BTreeMap<usize, String> = ar
                        .iter()
                        .map(|r| (r.number, r.to_canonical_text()))
                        .collect();
                    let all_nums: BTreeSet<usize> =
                        bmap.keys().chain(amap.keys()).copied().collect();
                    for num in all_nums {
                        match (bmap.get(&num), amap.get(&num)) {
                            (Some(bt), Some(at)) if bt != at => rung_diffs.push(RungDiff {
                                pou: (*name).to_string(),
                                rung: num,
                                status: "modified".into(),
                                before: Some(bt.clone()),
                                after: Some(at.clone()),
                            }),
                            (None, Some(at)) => rung_diffs.push(RungDiff {
                                pou: (*name).to_string(),
                                rung: num,
                                status: "added".into(),
                                before: None,
                                after: Some(at.clone()),
                            }),
                            (Some(bt), None) => rung_diffs.push(RungDiff {
                                pou: (*name).to_string(),
                                rung: num,
                                status: "removed".into(),
                                before: Some(bt.clone()),
                                after: None,
                            }),
                            _ => {}
                        }
                    }
                }
                (PouBody::StructuredText(bs), PouBody::StructuredText(asrc)) if bs != asrc => {
                    text_body_changes.push((*name).to_string());
                }
                (lb, rb) if lb != rb => {
                    text_body_changes.push((*name).to_string());
                }
                _ => {}
            }
        }
    }

    let changed = !added_pous.is_empty()
        || !removed_pous.is_empty()
        || !added_global_tags.is_empty()
        || !removed_global_tags.is_empty()
        || !rung_diffs.is_empty()
        || !text_body_changes.is_empty()
        || !variable_diffs.is_empty();

    DiffReport {
        changed,
        added_pous,
        removed_pous,
        added_global_tags,
        removed_global_tags,
        rung_diffs,
        text_body_changes,
        variable_diffs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plc_ir::{
        CoilKind, ContactKind, FbdEdge, FbdNode, LdNode, Pou, PouLanguage, Rung, SfcChart, SfcStep,
        SfcTransition, SourceFormat, Tag, VarScope,
    };

    #[test]
    fn detects_double_coil_and_undefined_tag() {
        let mut p = Project::new("demo", SourceFormat::IrJson);
        p.global_tags.push(Tag {
            name: "Start".into(),
            data_type: "BOOL".into(),
            scope: VarScope::Global,
            address: None,
            initial_value: None,
            comment: None,
        });
        p.global_tags.push(Tag {
            name: "Motor".into(),
            data_type: "BOOL".into(),
            scope: VarScope::Global,
            address: None,
            initial_value: None,
            comment: None,
        });
        p.pous.push(Pou {
            name: "Main".into(),
            kind: PouKind::Program,
            language: PouLanguage::Ld,
            return_type: None,
            variables: vec![],
            span: None,
            body: PouBody::Ladder(vec![
                Rung {
                    number: 0,
                    comment: None,
                    raw_text: None,
                    root: LdNode::Series {
                        items: vec![
                            LdNode::Contact {
                                id: "c1".into(),
                                operand: "Start".into(),
                                contact_kind: ContactKind::Normal,
                            },
                            LdNode::Coil {
                                id: "q1".into(),
                                operand: "Motor".into(),
                                coil_kind: CoilKind::Normal,
                            },
                        ],
                    },
                },
                Rung {
                    number: 1,
                    comment: None,
                    raw_text: None,
                    root: LdNode::Series {
                        items: vec![
                            LdNode::Contact {
                                id: "c2".into(),
                                operand: "Ghost".into(),
                                contact_kind: ContactKind::Normal,
                            },
                            LdNode::Coil {
                                id: "q2".into(),
                                operand: "Motor".into(),
                                coil_kind: CoilKind::Normal,
                            },
                        ],
                    },
                },
            ]),
        });
        let report = lint_project(&p);
        assert!(report.findings.iter().any(|f| f.rule == "PLC001"));
        assert!(report.findings.iter().any(|f| f.rule == "PLC003"));
        assert_eq!(report.error_count, 2);
    }

    #[test]
    fn semantic_diff_reports_modified_rung() {
        let mut a = Project::new("demo", SourceFormat::IrJson);
        a.pous.push(Pou {
            name: "Main".into(),
            kind: PouKind::Program,
            language: PouLanguage::Ld,
            return_type: None,
            variables: vec![],
            span: None,
            body: PouBody::Ladder(vec![Rung {
                number: 0,
                comment: None,
                raw_text: None,
                root: LdNode::Coil {
                    id: "q1".into(),
                    operand: "M1".into(),
                    coil_kind: CoilKind::Normal,
                },
            }]),
        });
        let mut b = a.clone();
        if let PouBody::Ladder(rungs) = &mut b.pous[0].body {
            rungs[0].root = LdNode::Coil {
                id: "q1".into(),
                operand: "M2".into(),
                coil_kind: CoilKind::Normal,
            };
        }
        let d = diff_projects(&a, &b);
        assert!(d.changed);
        assert_eq!(d.rung_diffs.len(), 1);
        assert_eq!(d.rung_diffs[0].status, "modified");
    }

    fn tag(name: &str, ty: &str, scope: VarScope, comment: Option<&str>) -> Tag {
        Tag {
            name: name.into(),
            data_type: ty.into(),
            scope,
            address: None,
            initial_value: None,
            comment: comment.map(Into::into),
        }
    }

    fn pou(name: &str, kind: PouKind, variables: Vec<Tag>, body: PouBody) -> Pou {
        let language = match &body {
            PouBody::Ladder(_) => PouLanguage::Ld,
            PouBody::Fbd(_) => PouLanguage::Fbd,
            PouBody::Sfc(_) => PouLanguage::Sfc,
            PouBody::StructuredText(_) => PouLanguage::St,
            PouBody::InstructionList(_) => PouLanguage::Il,
            PouBody::Empty => PouLanguage::Unknown,
        };
        Pou {
            name: name.into(),
            kind,
            language,
            return_type: None,
            variables,
            body,
            span: None,
        }
    }

    fn project_with(pous: Vec<Pou>) -> Project {
        let mut p = Project::new("demo", SourceFormat::IrJson);
        p.pous = pous;
        p
    }

    fn st_project(src: &str, variables: Vec<Tag>) -> Project {
        project_with(vec![pou(
            "Main",
            PouKind::Program,
            variables,
            PouBody::StructuredText(src.into()),
        )])
    }

    fn rule_findings<'a>(report: &'a LintReport, rule: &str) -> Vec<&'a LintFinding> {
        report.findings.iter().filter(|f| f.rule == rule).collect()
    }

    fn contact_rung(number: usize, operand: &str, comment: Option<&str>) -> Rung {
        Rung {
            number,
            comment: comment.map(Into::into),
            raw_text: None,
            root: LdNode::Contact {
                id: format!("c{number}"),
                operand: operand.into(),
                contact_kind: ContactKind::Normal,
            },
        }
    }

    fn block_rung(number: usize, instance: &str) -> Rung {
        Rung {
            number,
            comment: Some("edge".into()),
            raw_text: None,
            root: LdNode::Block {
                id: format!("b{number}"),
                name: "R_TRIG".into(),
                instance: Some(instance.into()),
                inputs: vec![],
                outputs: vec![],
            },
        }
    }

    fn step(id: &str, initial: bool) -> SfcStep {
        SfcStep {
            id: id.into(),
            name: id.into(),
            initial,
            actions: vec![],
        }
    }

    fn transition(id: &str, from: &str, to: &str, condition: &str) -> SfcTransition {
        SfcTransition {
            id: id.into(),
            from_step: from.into(),
            to_step: to.into(),
            condition: condition.into(),
        }
    }

    fn sfc_project(steps: Vec<SfcStep>, transitions: Vec<SfcTransition>) -> Project {
        project_with(vec![pou(
            "Seq",
            PouKind::Program,
            vec![],
            PouBody::Sfc(SfcChart { steps, transitions }),
        )])
    }

    #[test]
    fn plc008_flags_literal_zero_divisors_in_st() {
        let src = "x := a / 0;\ny := b MOD 0;\nz := c / 0.0;\nw := d / (0);\nv := e / INT#0;\nu := f mod 16#0;\nt := g / -0.0E3;";
        let report = lint_project(&st_project(src, vec![]));
        let hits = rule_findings(&report, "PLC008");
        assert_eq!(hits.len(), 7, "{hits:#?}");
        assert!(hits.iter().all(|f| f.severity == Severity::Error));
        assert_eq!(hits[0].location, "Main:line1");
        assert_eq!(hits[1].location, "Main:line2");
        assert_eq!(hits[6].location, "Main:line7");
    }

    #[test]
    fn plc008_ignores_comments_strings_and_nonzero_divisors() {
        let src = "(* a / 0 *)\n// b / 0\n/* c MOD 0 */\n(* outer (* inner / 0 *) still / 0 *)\nx := a / 0.5;\ny := b / 10;\nz := c MOD 3;\nmsg := 'n / 0 and $' MOD 0';\nw := d / (0 + k);\nv := e / 0_1;\nr := f / 0.001;\nq := g / 16#10;\nmodulo := 0;\np := h / modulo;";
        let report = lint_project(&st_project(src, vec![]));
        assert!(
            rule_findings(&report, "PLC008").is_empty(),
            "{:#?}",
            report.findings
        );
    }

    #[test]
    fn plc008_flags_fbd_div_with_constant_zero_divisor_only() {
        let fbd = |divisor: &str, pin: &str| {
            let graph = FbdGraph {
                nodes: vec![
                    FbdNode {
                        id: "a".into(),
                        kind: FbdNodeKind::VariableRead,
                        label: "A".into(),
                        type_name: None,
                    },
                    FbdNode {
                        id: "k".into(),
                        kind: FbdNodeKind::Constant,
                        label: divisor.into(),
                        type_name: None,
                    },
                    FbdNode {
                        id: "div1".into(),
                        kind: FbdNodeKind::Block,
                        label: "DIV".into(),
                        type_name: Some("DIV".into()),
                    },
                ],
                edges: vec![
                    FbdEdge {
                        from_node: "a".into(),
                        from_pin: None,
                        to_node: "div1".into(),
                        to_pin: Some(if pin == "IN2" { "IN1" } else { "IN2" }.into()),
                    },
                    FbdEdge {
                        from_node: "k".into(),
                        from_pin: None,
                        to_node: "div1".into(),
                        to_pin: Some(pin.into()),
                    },
                ],
            };
            lint_project(&project_with(vec![pou(
                "Calc",
                PouKind::Program,
                vec![],
                PouBody::Fbd(graph),
            )]))
        };
        let hit = fbd("0.0", "IN2");
        let hits = rule_findings(&hit, "PLC008");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].location, "Calc:div1");
        assert!(rule_findings(&fbd("2", "IN2"), "PLC008").is_empty());
        assert!(rule_findings(&fbd("0", "IN1"), "PLC008").is_empty());
    }

    #[test]
    fn plc009_flags_reused_ladder_fb_instance() {
        let rungs = vec![
            block_rung(0, "Edge1"),
            block_rung(1, "Edge1"),
            block_rung(2, "Edge2"),
        ];
        let report = lint_project(&project_with(vec![pou(
            "Main",
            PouKind::Program,
            vec![],
            PouBody::Ladder(rungs),
        )]));
        let hits = rule_findings(&report, "PLC009");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].location, "Main:Edge1");
        assert_eq!(hits[0].severity, Severity::Warning);
        assert!(hits[0].message.contains("[0, 1]"));
    }

    #[test]
    fn plc009_flags_st_edge_trigger_called_twice() {
        let vars = vec![
            tag("rt", "R_TRIG", VarScope::Local, Some("start edge")),
            tag("ft", "f_trig", VarScope::Local, Some("stop edge")),
            tag("tmr", "TON", VarScope::Local, Some("timer")),
        ];
        let src = "rt(CLK := a);\nIF rt.Q THEN x := 1; END_IF;\nRT (CLK := b);\nft(CLK := c);\n(* ft(CLK := d); *)\ntmr(IN := a);\ntmr(IN := b);";
        let report = lint_project(&st_project(src, vars));
        let hits = rule_findings(&report, "PLC009");
        assert_eq!(hits.len(), 1, "{hits:#?}");
        assert_eq!(hits[0].location, "Main:rt");
        assert!(hits[0].message.contains("[1, 3]"));
    }

    #[test]
    fn plc010_flags_dead_end_and_constant_false_trap() {
        let report = sfc_project(
            vec![step("S0", true), step("S1", false), step("S2", false)],
            vec![
                transition("T0", "S0", "S1", "Go"),
                transition("T1", "S1", "S2", "FALSE"),
            ],
        );
        let report = lint_project(&report);
        let hits = rule_findings(&report, "PLC010");
        let locations: Vec<&str> = hits.iter().map(|f| f.location.as_str()).collect();
        assert_eq!(locations, vec!["Seq:S1", "Seq:S2"]);
        assert!(rule_findings(&report, "PLC007").is_empty());
    }

    #[test]
    fn plc010_flags_dangling_transition_but_not_healthy_loop() {
        let healthy = lint_project(&sfc_project(
            vec![step("S0", true), step("S1", false)],
            vec![
                transition("T0", "S0", "S1", "Go"),
                transition("T1", "S1", "S0", "Done"),
            ],
        ));
        assert!(rule_findings(&healthy, "PLC010").is_empty());

        let dangling = lint_project(&sfc_project(
            vec![step("S0", true), step("S1", false)],
            vec![
                transition("T0", "S0", "S1", "Go"),
                transition("T1", "S1", "S0", "Done"),
                transition("T2", "S1", "Ghost", "Abort"),
            ],
        ));
        let hits = rule_findings(&dangling, "PLC010");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].location, "Seq:T2");
    }

    #[test]
    fn plc010_does_not_duplicate_plc007() {
        let no_initial = lint_project(&sfc_project(
            vec![step("A", false), step("B", false)],
            vec![transition("T0", "A", "B", "Go")],
        ));
        assert_eq!(rule_findings(&no_initial, "PLC007").len(), 1);
        assert!(rule_findings(&no_initial, "PLC010").is_empty());

        let unreachable = lint_project(&sfc_project(
            vec![step("S0", true), step("S1", false), step("S9", false)],
            vec![
                transition("T0", "S0", "S1", "Go"),
                transition("T1", "S1", "S0", "Done"),
            ],
        ));
        let plc007 = rule_findings(&unreachable, "PLC007");
        assert_eq!(plc007.len(), 1);
        assert_eq!(plc007[0].location, "Seq:S9");
        assert!(rule_findings(&unreachable, "PLC010").is_empty());
    }

    #[test]
    fn plc011_flags_st_complexity_above_threshold_only() {
        let branch = "IF a THEN x := 1; END_IF;\n";
        let over = lint_project(&st_project(
            &branch.repeat(MAX_CYCLOMATIC_COMPLEXITY),
            vec![],
        ));
        let hits = rule_findings(&over, "PLC011");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].message.contains("16"));
        assert_eq!(over.metrics[0].cyclomatic_complexity, 16);

        let at_limit = lint_project(&st_project(
            &branch.repeat(MAX_CYCLOMATIC_COMPLEXITY - 1),
            vec![],
        ));
        assert!(rule_findings(&at_limit, "PLC011").is_empty());
        assert_eq!(
            at_limit.metrics[0].cyclomatic_complexity,
            MAX_CYCLOMATIC_COMPLEXITY
        );

        // Keywords inside comments do not count.
        let commented = lint_project(&st_project(&format!("(* {} *)", branch.repeat(20)), vec![]));
        assert!(rule_findings(&commented, "PLC011").is_empty());
    }

    #[test]
    fn plc011_flags_too_many_rungs() {
        let ladder = |n: usize| {
            let mut p = project_with(vec![pou(
                "Main",
                PouKind::Program,
                vec![],
                PouBody::Ladder(
                    (0..n)
                        .map(|i| contact_rung(i, "In1", Some("doc")))
                        .collect(),
                ),
            )]);
            p.global_tags
                .push(tag("In1", "BOOL", VarScope::Global, Some("input")));
            lint_project(&p)
        };
        assert_eq!(
            rule_findings(&ladder(MAX_RUNGS_PER_POU + 1), "PLC011").len(),
            1
        );
        assert!(rule_findings(&ladder(MAX_RUNGS_PER_POU), "PLC011").is_empty());
    }

    #[test]
    fn plc012_reports_undocumented_rungs_and_variables_once() {
        let rungs = vec![
            contact_rung(0, "In1", Some("documented")),
            contact_rung(1, "In1", None),
            contact_rung(2, "In1", Some("   ")),
            Rung {
                number: 3,
                comment: None,
                raw_text: None,
                root: LdNode::Empty,
            },
        ];
        let vars = vec![
            tag("In1", "BOOL", VarScope::Local, Some("input")),
            tag("Aux", "BOOL", VarScope::Local, None),
        ];
        let mut p = project_with(vec![pou(
            "Main",
            PouKind::Program,
            vars,
            PouBody::Ladder(rungs),
        )]);
        p.global_tags.push(tag("G1", "INT", VarScope::Global, None));
        let report = lint_project(&p);
        let hits = rule_findings(&report, "PLC012");
        assert_eq!(hits.len(), 3, "{hits:#?}");
        assert!(hits.iter().all(|f| f.severity == Severity::Info));
        let rung_hit = hits
            .iter()
            .find(|f| f.location == "Main#rungs")
            .expect("rung finding");
        assert!(rung_hit.message.contains("[1, 2]"));
        let var_hit = hits
            .iter()
            .find(|f| f.location == "Main#variables")
            .expect("variable finding");
        assert!(var_hit.message.contains("Aux") && !var_hit.message.contains("In1"));
        assert!(hits.iter().any(|f| f.location == "<global>#variables"));

        let documented = lint_project(&project_with(vec![pou(
            "Main",
            PouKind::Program,
            vec![tag("In1", "BOOL", VarScope::Local, Some("input"))],
            PouBody::Ladder(vec![contact_rung(0, "In1", Some("doc"))]),
        )]));
        assert!(rule_findings(&documented, "PLC012").is_empty());
    }

    #[test]
    fn metrics_report_size_coupling_and_complexity() {
        let main = pou(
            "Main",
            PouKind::Program,
            vec![
                tag("x", "INT", VarScope::Local, Some("x")),
                tag("y", "INT", VarScope::Local, Some("y")),
            ],
            PouBody::StructuredText(
                "Helper(x := 1);\nIF x > 0 THEN y := 1; END_IF;\nWHILE y < 3 DO y := y + 1; END_WHILE;"
                    .into(),
            ),
        );
        let helper = pou(
            "Helper",
            PouKind::FunctionBlock,
            vec![],
            PouBody::StructuredText("z := 1;".into()),
        );
        let ladder = pou(
            "Lad",
            PouKind::Program,
            vec![],
            PouBody::Ladder(vec![
                Rung {
                    number: 0,
                    comment: None,
                    raw_text: None,
                    root: LdNode::Parallel {
                        branches: vec![
                            LdNode::Contact {
                                id: "c1".into(),
                                operand: "A".into(),
                                contact_kind: ContactKind::Normal,
                            },
                            LdNode::Contact {
                                id: "c2".into(),
                                operand: "B".into(),
                                contact_kind: ContactKind::Normal,
                            },
                        ],
                    },
                },
                contact_rung(1, "A", None),
            ]),
        );
        let report = lint_project(&project_with(vec![main, helper, ladder]));
        assert_eq!(report.metrics.len(), 3);
        let m = &report.metrics[0];
        assert_eq!(m.pou, "Main");
        assert_eq!(
            (
                m.var_count,
                m.call_out_degree,
                m.call_in_degree,
                m.cyclomatic_complexity
            ),
            (2, 1, 0, 3)
        );
        let h = &report.metrics[1];
        assert_eq!((h.call_out_degree, h.call_in_degree), (0, 1));
        assert_eq!(h.cyclomatic_complexity, 1);
        let l = &report.metrics[2];
        assert_eq!((l.rung_count, l.cyclomatic_complexity), (2, 2));
    }

    #[test]
    fn reports_without_new_fields_still_deserialize() {
        let lint: LintReport = serde_json::from_str(
            r#"{"project":"p","error_count":0,"warning_count":0,"info_count":0,"findings":[]}"#,
        )
        .expect("legacy lint report");
        assert!(lint.metrics.is_empty());
        let diff: DiffReport = serde_json::from_str(
            r#"{"changed":false,"added_pous":[],"removed_pous":[],"added_global_tags":[],"removed_global_tags":[],"rung_diffs":[],"text_body_changes":[]}"#,
        )
        .expect("legacy diff report");
        assert!(diff.variable_diffs.is_empty());
    }

    #[test]
    fn variable_diffs_track_added_removed_type_and_scope_changes() {
        let mut before = project_with(vec![pou(
            "Main",
            PouKind::Program,
            vec![
                tag("Cnt", "INT", VarScope::Local, None),
                tag("Flag", "bool", VarScope::Local, None),
            ],
            PouBody::StructuredText("Cnt := Cnt + 1;".into()),
        )]);
        before.global_tags = vec![
            tag("Speed", "INT", VarScope::Global, None),
            tag("Old", "BOOL", VarScope::Global, None),
        ];
        let mut after = before.clone();
        after.global_tags = vec![
            tag("Speed", "DINT", VarScope::Global, None),
            tag("New", "BOOL", VarScope::Global, None),
        ];
        after.pous[0].variables = vec![
            tag("Cnt", "INT", VarScope::Input, None),
            tag("Flag", "BOOL", VarScope::Local, None),
        ];

        let d = diff_projects(&before, &after);
        assert!(d.changed);
        assert!(d.text_body_changes.is_empty() && d.rung_diffs.is_empty());
        let summary: Vec<(&str, &str, &str)> = d
            .variable_diffs
            .iter()
            .map(|v| (v.pou.as_str(), v.name.as_str(), v.status.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("<global>", "New", "added"),
                ("<global>", "Old", "removed"),
                ("<global>", "Speed", "modified"),
                ("Main", "Cnt", "modified"),
            ]
        );
        let speed = &d.variable_diffs[2];
        assert_eq!(speed.before_data_type.as_deref(), Some("INT"));
        assert_eq!(speed.after_data_type.as_deref(), Some("DINT"));
        let cnt = &d.variable_diffs[3];
        assert_eq!(cnt.before_scope, Some(VarScope::Local));
        assert_eq!(cnt.after_scope, Some(VarScope::Input));

        let unchanged = diff_projects(&before, &before.clone());
        assert!(!unchanged.changed && unchanged.variable_diffs.is_empty());
    }

    // -----------------------------------------------------------------------
    // M9: PLC013-PLC018, NamingProfile, SMT-LIB2 export
    // -----------------------------------------------------------------------

    fn block(id: &str, name: &str, instance: &str) -> LdNode {
        LdNode::Block {
            id: id.into(),
            name: name.into(),
            instance: Some(instance.into()),
            inputs: vec![],
            outputs: vec![],
        }
    }

    fn contact(id: &str, operand: &str, kind: ContactKind) -> LdNode {
        LdNode::Contact {
            id: id.into(),
            operand: operand.into(),
            contact_kind: kind,
        }
    }

    fn coil(id: &str, operand: &str, kind: CoilKind) -> LdNode {
        LdNode::Coil {
            id: id.into(),
            operand: operand.into(),
            coil_kind: kind,
        }
    }

    fn rung(number: usize, items: Vec<LdNode>) -> Rung {
        Rung {
            number,
            comment: Some("doc".into()),
            raw_text: None,
            root: LdNode::Series { items },
        }
    }

    const M9_RULES: &[&str] = &["PLC013", "PLC014", "PLC015", "PLC016", "PLC017", "PLC018"];

    fn m9_findings(report: &LintReport) -> Vec<&LintFinding> {
        report
            .findings
            .iter()
            .filter(|f| M9_RULES.contains(&f.rule.as_str()))
            .collect()
    }

    #[test]
    fn plc013_flags_case_insensitive_local_shadowing_only() {
        let mut p = project_with(vec![pou(
            "Main",
            PouKind::Program,
            vec![
                tag("motor", "BOOL", VarScope::Local, Some("x")),
                tag("SPEED", "INT", VarScope::Input, Some("x")),
                tag("Level", "INT", VarScope::External, Some("x")),
                tag("Other", "INT", VarScope::Local, Some("x")),
            ],
            PouBody::StructuredText("motor := SPEED > Level;".into()),
        )]);
        p.global_tags = vec![
            tag("Motor", "BOOL", VarScope::Global, Some("g")),
            tag("Speed", "INT", VarScope::Global, Some("g")),
            tag("Level", "INT", VarScope::Global, Some("g")),
        ];
        let report = lint_project(&p);
        let hits = rule_findings(&report, "PLC013");
        let locations: Vec<&str> = hits.iter().map(|f| f.location.as_str()).collect();
        assert_eq!(locations, vec!["Main:motor", "Main:SPEED"], "{hits:#?}");
        assert!(hits.iter().all(|f| f.severity == Severity::Warning));
        assert!(
            hits[0].message.contains("'Motor'") && hits[0].message.contains("case-insensitive")
        );

        // Exact-case shadowing is reported too, without the case note.
        let mut exact = p.clone();
        exact.pous[0].variables = vec![tag("Motor", "BOOL", VarScope::Local, Some("x"))];
        let hits = lint_project(&exact);
        let hits = rule_findings(&hits, "PLC013");
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].message.contains("case-insensitive"));

        // No globals: nothing to shadow.
        p.global_tags.clear();
        assert!(rule_findings(&lint_project(&p), "PLC013").is_empty());
    }

    #[test]
    fn plc014_flags_reserved_type_and_meaningless_names() {
        let mut p = project_with(vec![
            pou(
                "Info",
                PouKind::Program,
                vec![
                    tag("int", "INT", VarScope::Local, Some("x")),
                    tag("Then", "BOOL", VarScope::Local, Some("x")),
                    tag("str", "STRING", VarScope::Local, Some("x")),
                    tag("TempSensor", "REAL", VarScope::Local, Some("x")),
                    tag("Data", "INT", VarScope::External, Some("x")),
                ],
                PouBody::StructuredText("TempSensor := 1.0;".into()),
            ),
            pou(
                "MotorCtrl",
                PouKind::Program,
                vec![tag("MotorSpeed", "INT", VarScope::Local, Some("x"))],
                PouBody::StructuredText("MotorSpeed := 0;".into()),
            ),
        ]);
        p.global_tags = vec![
            tag("Temp", "REAL", VarScope::Global, Some("g")),
            tag("Data", "INT", VarScope::Global, Some("g")),
        ];
        p.data_types.push(plc_ir::DataTypeDef {
            name: "Word".into(),
            base_type: "STRUCT".into(),
            fields: vec![tag("buf", "INT", VarScope::Local, None)],
            comment: None,
        });
        let report = lint_project(&p);
        let hits = rule_findings(&report, "PLC014");
        let locations: Vec<&str> = hits.iter().map(|f| f.location.as_str()).collect();
        assert_eq!(
            locations,
            vec![
                "Info",
                "Info:int",
                "Info:Then",
                "Info:str",
                "<global>:Temp",
                "<global>:Data",
                "<global>:Word",
                "<global>:Word.buf",
            ],
            "{hits:#?}"
        );
        assert!(hits.iter().all(|f| f.severity == Severity::Warning));
        assert!(hits[1].message.contains("standard data type"));
        assert!(hits[2].message.contains("reserved keyword"));
        assert!(hits[3].message.contains("meaningless"));
    }

    #[test]
    fn plc015_flags_magic_numbers_with_constant_and_unit_exemptions() {
        let src = "VAR CONSTANT\n    MAX_SPEED : INT := 1500;\nEND_VAR\nVAR\n    arr : ARRAY[1..10] OF INT;\n    k : INT := 42;\nEND_VAR\nx := 0; y := 1; z := -1; a := 0.0; b := 1.0; c := INT#1; d := 16#0; e := -0.0;\nIF speed > 1500 THEN m := -5; END_IF;\nCASE s OF 2: q := TRUE; 3..4: q := FALSE; END_CASE;\nw := status.3; t := T#5s; u := Motor2;\n(* 99 in comment *) msg := 'id 77';\nr := a - 3;";
        let report = lint_project(&st_project(src, vec![]));
        let hits = rule_findings(&report, "PLC015");
        let got: Vec<(&str, bool)> = hits
            .iter()
            .map(|f| (f.location.as_str(), f.severity == Severity::Info))
            .collect();
        assert_eq!(
            got,
            vec![
                ("Main:line6", true),
                ("Main:line9", true),
                ("Main:line9", true),
                ("Main:line13", true),
            ],
            "{hits:#?}"
        );
        assert!(hits[0].message.contains("`42`"));
        assert!(hits[1].message.contains("`1500`"));
        assert!(hits[2].message.contains("`-5`"));
        assert!(hits[3].message.contains("`3`") && !hits[3].message.contains("`-3`"));

        // Exempt literals only (0 / 1 / -1 / 0.0 / 1.0 and typed/based forms).
        let clean = lint_project(&st_project(
            "x := 0; y := 1; z := -1; a := 0.0; b := 1.0; c := -1.0; d := INT#0; e := 2#1;",
            vec![],
        ));
        assert!(rule_findings(&clean, "PLC015").is_empty());
        // Other literal forms are not exempt.
        let based = lint_project(&st_project("x := 16#FF; y := 1E3; z := REAL#2.5;", vec![]));
        assert_eq!(rule_findings(&based, "PLC015").len(), 3);
    }

    #[test]
    fn plc016_flags_instruction_list_pous_only() {
        let report = lint_project(&project_with(vec![
            pou(
                "Legacy",
                PouKind::Program,
                vec![],
                PouBody::InstructionList("LD a\nST b".into()),
            ),
            pou(
                "Modern",
                PouKind::Program,
                vec![],
                PouBody::StructuredText("b := a;".into()),
            ),
        ]));
        let hits = rule_findings(&report, "PLC016");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].location, "Legacy");
        assert_eq!(hits[0].severity, Severity::Info);
    }

    #[test]
    fn plc017_flags_repeated_stateful_instance_calls_in_st_ld_fbd() {
        // ST: declared instances, case-insensitive calls, comments ignored, member reads ignored.
        let vars = vec![
            tag("tmr", "TON", VarScope::Local, Some("x")),
            tag("cnt", "ctu", VarScope::Local, Some("x")),
            tag("edge", "R_TRIG", VarScope::Local, Some("x")),
        ];
        let src = "tmr(IN := a, PT := T#1s);\nTMR(IN := b);\ncnt(CU := a);\n(* tmr(IN := c); *)\nx := tmr.Q;\nedge(CLK := a);\nedge(CLK := b);";
        let report = lint_project(&st_project(src, vars));
        let hits = rule_findings(&report, "PLC017");
        assert_eq!(hits.len(), 1, "{hits:#?}");
        assert_eq!(hits[0].location, "Main:tmr");
        assert_eq!(hits[0].severity, Severity::Warning);
        assert!(hits[0].message.contains("TON") && hits[0].message.contains("line 1, line 2"));

        // LD: three TON calls on T1 (undeclared, typed by the block), one CTU call.
        let ld = project_with(vec![pou(
            "Lad",
            PouKind::Program,
            vec![],
            PouBody::Ladder(vec![
                rung(0, vec![block("b0", "TON", "T1")]),
                rung(1, vec![block("b1", "CTU", "C1")]),
                rung(2, vec![block("b2", "ton", "T1")]),
                rung(3, vec![block("b3", "TON", "t1")]),
            ]),
        )]);
        let report = lint_project(&ld);
        let hits = rule_findings(&report, "PLC017");
        assert_eq!(hits.len(), 1, "{hits:#?}");
        assert!(
            hits[0].message.contains("3 times")
                && hits[0].message.contains("rung 0, rung 2, rung 3")
        );

        // FBD: named instance twice -> hit; anonymous blocks (label == type) ignored.
        let fbd_node = |id: &str, label: &str| FbdNode {
            id: id.into(),
            kind: FbdNodeKind::Block,
            label: label.into(),
            type_name: Some("TOF".into()),
        };
        let fbd = project_with(vec![pou(
            "Fbd",
            PouKind::Program,
            vec![],
            PouBody::Fbd(FbdGraph {
                nodes: vec![
                    fbd_node("1", "OffDelay"),
                    fbd_node("2", "OffDelay"),
                    fbd_node("3", "TOF"),
                    fbd_node("4", "TOF"),
                ],
                edges: vec![],
            }),
        )]);
        let report = lint_project(&fbd);
        let hits = rule_findings(&report, "PLC017");
        assert_eq!(hits.len(), 1, "{hits:#?}");
        assert_eq!(hits[0].location, "Fbd:OffDelay");

        // Single calls of each instance: no finding.
        let once = lint_project(&st_project(
            "tmr(IN := a);\nx := tmr.Q;",
            vec![tag("tmr", "TP", VarScope::Local, Some("x"))],
        ));
        assert!(rule_findings(&once, "PLC017").is_empty());
    }

    #[test]
    fn m9_rules_are_silent_on_empty_and_clean_pous() {
        let p = project_with(vec![
            pou("Empty", PouKind::Program, vec![], PouBody::Empty),
            pou("NoRungs", PouKind::Program, vec![], PouBody::Ladder(vec![])),
            pou(
                "Blank",
                PouKind::Program,
                vec![],
                PouBody::StructuredText(String::new()),
            ),
        ]);
        for profile in [NamingProfile::None, NamingProfile::PlcOpen] {
            let report = lint_project_with_profile(&p, profile);
            assert!(m9_findings(&report).is_empty(), "{profile}: {report:#?}");
        }
    }

    #[test]
    fn naming_profile_none_matches_lint_project() {
        let p = project_with(vec![pou(
            "motor_ctrl",
            PouKind::Program,
            vec![tag("Bad_Name", "BOOL", VarScope::Local, None)],
            PouBody::StructuredText("Bad_Name := TRUE;".into()),
        )]);
        let plain = lint_project(&p);
        assert_eq!(plain, lint_project_with_profile(&p, NamingProfile::None));
        assert!(rule_findings(&plain, "PLC018").is_empty());
        assert_eq!(NamingProfile::default(), NamingProfile::None);
    }

    #[test]
    fn naming_profile_plcopen_checks_pascal_camel_and_constants() {
        let mut p = project_with(vec![
            pou(
                "MotorCtrl",
                PouKind::Program,
                vec![
                    tag("startBtn", "BOOL", VarScope::Input, Some("x")),
                    tag("StopBtn", "BOOL", VarScope::Input, Some("x")),
                    tag("MAX_SPEED", "INT", VarScope::Constant, Some("x")),
                    tag("maxLevel", "INT", VarScope::Constant, Some("x")),
                    tag("Ext_Tag", "BOOL", VarScope::External, Some("x")),
                ],
                PouBody::StructuredText("x := startBtn AND StopBtn;".into()),
            ),
            pou(
                "motor_helper",
                PouKind::Function,
                vec![],
                PouBody::StructuredText("y := 0;".into()),
            ),
        ]);
        p.global_tags = vec![
            tag("lineSpeed", "INT", VarScope::Global, Some("g")),
            tag("Line_Speed2", "INT", VarScope::Global, Some("g")),
        ];
        p.data_types.push(plc_ir::DataTypeDef {
            name: "motorData".into(),
            base_type: "STRUCT".into(),
            fields: vec![],
            comment: None,
        });
        let report = lint_project_with_profile(&p, NamingProfile::PlcOpen);
        let hits = rule_findings(&report, "PLC018");
        let locations: Vec<&str> = hits.iter().map(|f| f.location.as_str()).collect();
        assert_eq!(
            locations,
            vec![
                "<global>:motorData",
                "<global>:Line_Speed2",
                "MotorCtrl:StopBtn",
                "MotorCtrl:maxLevel",
                "motor_helper",
            ],
            "{hits:#?}"
        );
        assert!(hits.iter().all(|f| f.severity == Severity::Info));
        assert!(hits[3].message.contains("UPPER_SNAKE_CASE"));
        assert!(hits[0].message.contains("plc_open"));
        // Counts include the new info findings.
        assert_eq!(
            report.info_count,
            report
                .findings
                .iter()
                .filter(|f| f.severity == Severity::Info)
                .count()
        );
        assert!(report.info_count > lint_project(&p).info_count);
    }

    #[test]
    fn naming_profile_twincat_checks_prefixes_and_hungarian_notation() {
        let mut p = project_with(vec![
            pou(
                "PRG_Main",
                PouKind::Program,
                vec![
                    tag("bStart", "BOOL", VarScope::Local, Some("x")),
                    tag("nCount", "DINT", VarScope::Local, Some("x")),
                    tag("fbTimer", "TON", VarScope::Local, Some("x")),
                    tag("sName", "STRING(80)", VarScope::Local, Some("x")),
                    tag("aValues", "ARRAY[1..3] OF INT", VarScope::Local, Some("x")),
                    tag("stMotor", "ST_Motor", VarScope::Local, Some("x")),
                    tag("MAX_SPEED", "INT", VarScope::Constant, Some("x")),
                    tag("start", "BOOL", VarScope::Local, Some("x")),
                    tag("fSpeed", "INT", VarScope::Local, Some("x")),
                    tag("custom", "MyType", VarScope::Local, Some("x")),
                ],
                PouBody::StructuredText("fbTimer(IN := bStart);".into()),
            ),
            pou(
                "FB_Motor",
                PouKind::FunctionBlock,
                vec![],
                PouBody::StructuredText("x := 0;".into()),
            ),
            pou(
                "Motor",
                PouKind::FunctionBlock,
                vec![],
                PouBody::StructuredText("x := 0;".into()),
            ),
            pou(
                "F_Scale",
                PouKind::Function,
                vec![],
                PouBody::StructuredText("x := 0;".into()),
            ),
        ]);
        for (name, base) in [("ST_Motor", "STRUCT"), ("E_Mode", "ENUM"), ("Mode", "ENUM")] {
            p.data_types.push(plc_ir::DataTypeDef {
                name: name.into(),
                base_type: base.into(),
                fields: vec![],
                comment: None,
            });
        }
        p.global_tags = vec![tag("gbReady", "BOOL", VarScope::Global, Some("g"))];
        let report = lint_project_with_profile(&p, NamingProfile::TwinCat);
        let hits = rule_findings(&report, "PLC018");
        let locations: Vec<&str> = hits.iter().map(|f| f.location.as_str()).collect();
        assert_eq!(
            locations,
            vec![
                "<global>:Mode",
                "<global>:gbReady",
                "PRG_Main:start",
                "PRG_Main:fSpeed",
                "PRG_Main:custom",
                "Motor",
            ],
            "{hits:#?}"
        );
        assert!(hits[0].message.contains("`E_`"));
        assert!(hits[3].message.contains("`n`"));
        assert!(hits[5].message.contains("`FB_`"));
    }

    #[test]
    fn naming_profile_parses_and_serializes() {
        assert_eq!(
            "PLCopen".parse::<NamingProfile>(),
            Ok(NamingProfile::PlcOpen)
        );
        assert_eq!(
            "plc_open".parse::<NamingProfile>(),
            Ok(NamingProfile::PlcOpen)
        );
        assert_eq!(
            "twin-cat".parse::<NamingProfile>(),
            Ok(NamingProfile::TwinCat)
        );
        assert_eq!(" NONE ".parse::<NamingProfile>(), Ok(NamingProfile::None));
        assert!("codesys".parse::<NamingProfile>().is_err());
        assert_eq!(
            serde_json::to_string(&NamingProfile::TwinCat).unwrap(),
            "\"twin_cat\""
        );
        assert_eq!(
            serde_json::from_str::<NamingProfile>("\"plc_open\"").unwrap(),
            NamingProfile::PlcOpen
        );
        assert_eq!(NamingProfile::PlcOpen.to_string(), "plc_open");
    }

    /// Parenthesis depth check that ignores `;` comments and `|quoted|` symbols.
    fn smt_parens_balanced(src: &str) -> bool {
        let mut depth: i64 = 0;
        let mut in_comment = false;
        let mut in_quote = false;
        for c in src.chars() {
            match c {
                '\n' if in_comment => in_comment = false,
                _ if in_comment => {}
                '|' => in_quote = !in_quote,
                _ if in_quote => {}
                ';' => in_comment = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                _ => {}
            }
        }
        depth == 0 && !in_quote
    }

    fn smt_lad_pou() -> Pou {
        pou(
            "Main",
            PouKind::Program,
            vec![tag("Speed", "INT", VarScope::Local, None)],
            PouBody::Ladder(vec![
                rung(
                    0,
                    vec![
                        LdNode::Parallel {
                            branches: vec![
                                contact("c1", "Start_PB", ContactKind::Normal),
                                contact("c2", "Motor_Run", ContactKind::Normal),
                            ],
                        },
                        contact("c3", "Stop_PB", ContactKind::Negated),
                        coil("q1", "Motor_Run", CoilKind::Normal),
                    ],
                ),
                rung(
                    1,
                    vec![
                        contact("c4", "Jog", ContactKind::RisingEdge),
                        coil("q2", "motor_run", CoilKind::Normal),
                    ],
                ),
                rung(
                    2,
                    vec![
                        contact("c5", "Fault", ContactKind::Normal),
                        coil("q3", "Alarm", CoilKind::Set),
                    ],
                ),
                rung(
                    3,
                    vec![
                        contact("c6", "Ack", ContactKind::Normal),
                        coil("q4", "Alarm", CoilKind::Reset),
                        coil("q5", "Arr[3]", CoilKind::Negated),
                    ],
                ),
                rung(
                    4,
                    vec![
                        contact("c7", "Speed", ContactKind::Normal),
                        LdNode::Block {
                            id: "t1".into(),
                            name: "TON".into(),
                            instance: Some("Tmr".into()),
                            inputs: vec![plc_ir::PinBinding {
                                pin: "PT".into(),
                                operand: "T#5s".into(),
                            }],
                            outputs: vec![plc_ir::PinBinding {
                                pin: "Q".into(),
                                operand: "Done".into(),
                            }],
                        },
                        coil("q6", "Lamp", CoilKind::Normal),
                    ],
                ),
                rung(5, vec![contact("c8", "Done", ContactKind::Normal)]),
            ]),
        )
    }

    #[test]
    fn smtlib_export_builds_balanced_single_scan_transition() {
        let smt = export_ld_smtlib_skeleton(&smt_lad_pou());
        assert!(smt_parens_balanced(&smt), "{smt}");
        for needle in [
            "(set-logic QF_UF)",
            "(declare-const Start_PB Bool)",
            "(declare-const Stop_PB Bool)",
            "(declare-const Motor_Run Bool)",
            "(declare-const Motor_Run@next Bool)",
            "(declare-const Jog@prev Bool)",
            // seal-in rung: (Start OR Motor) AND NOT Stop
            "(assert (= Motor_Run@r0.1 (and (or Start_PB Motor_Run) (not Stop_PB))))",
            // rung 1 writes the same coil (case-insensitive merge), rising edge on Jog
            "(assert (= Motor_Run@r1.2 (and Jog (not Jog@prev))))",
            // latch / unlatch chain uses SSA versions
            "(assert (= Alarm@r2.1 (or Alarm Fault)))",
            "(assert (= Alarm@r3.2 (and Alarm@r2.1 (not Ack))))",
            "(assert (= |Arr[3]@r3.1| (not Ack)))",
            "(assert (= Motor_Run@next Motor_Run@r1.2))",
            "(assert (= Alarm@next Alarm@r3.2))",
            // unsupported FB: commented and havoc'd
            "; unsupported FB/function block 'TON' instance 'Tmr'",
            "(declare-const Done@r4.1 Bool) ; havoc: TON.Q => Done",
            "(assert (= Lamp@r4.1 t1@blk.r4))",
            "'Speed' is declared as INT",
            // double coil query
            "(assert (distinct Motor_Run@r0.1 Motor_Run@r1.2))",
            "; ---- safety property template",
        ] {
            assert!(smt.contains(needle), "missing `{needle}` in:\n{smt}");
        }
        // Signals driven by a coil or a Bool FB output pin are state; pure reads are inputs.
        assert!(smt.contains("(declare-const Done Bool)\n(declare-const Done@next Bool)"));
        assert!(!smt.contains("Start_PB@next") && !smt.contains("Speed@next"));
        assert!(!smt.contains("(declare-const motor_run"));
        assert_eq!(smt.matches("\n(push 1)\n").count(), 1);
        assert_eq!(smt.matches("\n(pop 1)\n").count(), 1);
        assert_eq!(smt.matches("\n(check-sat)\n").count(), 2);
        // Every symbol is declared before it is used in an assertion.
        let declared_at = smt.find("(declare-const Alarm@r2.1 Bool)").unwrap();
        let used_at = smt.find("(assert (= Alarm@r2.1").unwrap();
        assert!(declared_at < used_at);

        let bare = export_ld_smtlib_skeleton_with(
            &smt_lad_pou(),
            &SmtExportOptions {
                double_coil_checks: false,
                safety_template: false,
            },
        );
        assert!(smt_parens_balanced(&bare));
        assert!(!bare.contains("(push 1)") && !bare.contains("safety property"));
    }

    #[test]
    fn smtlib_export_handles_empty_and_non_ladder_pous() {
        let empty = export_ld_smtlib_skeleton(&pou(
            "NoRungs",
            PouKind::Program,
            vec![],
            PouBody::Ladder(vec![]),
        ));
        assert!(smt_parens_balanced(&empty), "{empty}");
        assert!(empty.contains("(check-sat)") && !empty.contains("declare-const"));
        assert!(empty.contains("; (assert false)"));

        for body in [PouBody::Empty, PouBody::StructuredText("x := y;".into())] {
            let smt = export_ld_smtlib_skeleton(&pou("Other", PouKind::Program, vec![], body));
            assert!(smt_parens_balanced(&smt), "{smt}");
            assert!(smt.contains("; unsupported: POU body is"));
            assert!(smt.contains("(set-logic QF_UF)") && smt.contains("(check-sat)"));
            assert!(!smt.contains("declare-const"));
        }

        // Pathological names are quoted or sanitized into valid symbols.
        assert_eq!(smt::sym("Motor_Run"), "Motor_Run");
        assert_eq!(smt::sym("Arr[3]"), "|Arr[3]|");
        assert_eq!(smt::sym("not"), "|not|");
        assert_eq!(smt::sym("1abc"), "|1abc|");
        assert_eq!(smt::sym("a|b"), "a_b");
        assert!(smt_parens_balanced("(a |)(| b) ; ((\n(c)"));
        assert!(!smt_parens_balanced("((a)"));
    }
}
