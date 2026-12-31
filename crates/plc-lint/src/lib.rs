//! Static analysis, topology verification (`petgraph`), and rung-level semantic diff.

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

/// Run deterministic static analysis rules across a [`Project`].
pub fn lint_project(project: &Project) -> LintReport {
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
        check_extended_rules(project, pou, &mut findings);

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
    push_undocumented_vars(GLOBAL_SCOPE, &project.global_tags, &mut findings);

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
fn check_extended_rules(project: &Project, pou: &Pou, findings: &mut Vec<LintFinding>) {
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
    push_undocumented_vars(&pou.name, &pou.variables, findings);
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
}
