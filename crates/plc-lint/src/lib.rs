//! Static analysis, topology verification (`petgraph`), and rung-level semantic diff.

use petgraph::algo::is_cyclic_directed;
use petgraph::graph::DiGraph;
use petgraph::visit::Bfs;
use plc_ir::{PouBody, PouKind, Project, Severity};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
    for tr in &chart.transitions {
        if let (Some(&from), Some(&to)) = (idx.get(&tr.from_step), idx.get(&tr.to_step)) {
            g.add_edge(from, to, ());
        }
    }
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
}

/// Compare two [`Project`] snapshots at POU, global-tag, and canonical rung level.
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

    for (name, bp) in &b_pous {
        if let Some(ap) = a_pous.get(name) {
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
        || !text_body_changes.is_empty();

    DiffReport {
        changed,
        added_pous,
        removed_pous,
        added_global_tags,
        removed_global_tags,
        rung_diffs,
        text_body_changes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plc_ir::{
        CoilKind, ContactKind, LdNode, Pou, PouLanguage, Rung, SourceFormat, Tag, VarScope,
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
}
