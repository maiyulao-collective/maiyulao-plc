//! `L1 SemIR` entry point of the linter ([`lint_semir`]).
//!
//! * Input is only the frozen, read-only [`SemIR`] snapshot (never the writable L0 document).
//! * The execution view comes exclusively from [`plc_ir::lower_to_exec`]
//!   (success-only cached, budget metered); this crate never lowers CFG / FB
//!   structures itself. `PLC020` / `PLC021` and the SMT export consume that
//!   `ExecIR` op stream.
//! * The declaration-level rule pack `PLC001`–`PLC018` runs unchanged on a
//!   read-only `Project` view rebuilt from the snapshot (same semantics as the
//!   legacy [`crate::lint_project_with_profile`]); `PLC012` variable
//!   documentation is skipped because `SemIR` drops declaration comments by design.
//! * `SemIR` keeps dead rungs, dangling FBD pins, duplicate output coils and
//!   redundant branches verbatim and tags them with structural marks; `PLC019`
//!   surfaces those marks (unless an existing rule already reports the same defect).
//! * Findings are sorted explicitly and metrics follow the folded POU id order, so
//!   the report is byte-identical across runs.

use crate::naming::NamingProfile;
use crate::{lint_core, phys, CoreOpts, LintFinding, LintReport, GLOBAL_SCOPE};
use plc_ir::sem::{MarkKind, StructuralMark};
use plc_ir::{
    ident, lower_to_exec, FuelBudget, PlcError, Pou, PouBody, Project, SemIR, SemPou, SemTag,
    Severity, Tag,
};

/// Lint a frozen [`SemIR`] snapshot: `PLC001`–`PLC018` (plus opt-in `PLC018`
/// naming for `profile`), `PLC019` structural marks, `PLC020` overlapping
/// physical writes and `PLC021` Logix asynchronous input re-reads.
///
/// Every step is metered on `budget`; exhaustion returns `BUDGET_EXCEEDED` and
/// never leaves a cached failure on the snapshot.
pub fn lint_semir(
    sem: &SemIR,
    profile: NamingProfile,
    budget: &mut FuelBudget,
) -> Result<LintReport, PlcError> {
    let exec = lower_to_exec(sem, budget)?;
    let view = project_view(sem, budget)?;
    let ops: usize = exec
        .pous
        .values()
        .flat_map(|p| p.blocks.iter())
        .map(|b| b.ops.len())
        .sum();
    budget.consume(
        u64::try_from(ops).unwrap_or(u64::MAX).max(1),
        "lint_semir rule core",
    )?;
    let base = lint_core(&view, profile, CoreOpts::SEMIR_VIEW);

    let mut findings = base.findings;
    push_structural_marks(sem, budget, &mut findings)?;
    phys::check_overlapping_writes(sem, &exec, budget, &mut findings)?;
    phys::check_async_input_rereads(sem, &exec, budget, &mut findings)?;
    findings.sort_by(|a, b| {
        (&a.pou, &a.rule, &a.location, a.severity, &a.message).cmp(&(
            &b.pou,
            &b.rule,
            &b.location,
            b.severity,
            &b.message,
        ))
    });
    findings.dedup();

    let mut metrics = base.metrics;
    metrics.sort_by(|a, b| {
        ident::fold(&a.pou)
            .cmp(&ident::fold(&b.pou))
            .then_with(|| a.pou.cmp(&b.pou))
    });

    let count = |s: Severity| findings.iter().filter(|f| f.severity == s).count();
    Ok(LintReport {
        project: sem.name().to_string(),
        error_count: count(Severity::Error),
        warning_count: count(Severity::Warning),
        info_count: count(Severity::Info),
        findings,
        metrics,
    })
}

fn tag_of(t: &SemTag) -> Tag {
    Tag {
        name: t.name.clone(),
        data_type: t.data_type.clone(),
        scope: t.scope,
        address: t.address.clone(),
        initial_value: t.initial_value.clone(),
        comment: None,
    }
}

/// Read-only legacy view of the snapshot (globals in folded-key order, POUs in
/// declaration order). Bodies are copied verbatim: nothing is removed.
fn project_view(sem: &SemIR, budget: &mut FuelBudget) -> Result<Project, PlcError> {
    let mut p = Project::new(sem.name(), sem.source_format());
    p.data_types = sem.data_types().to_vec();
    for t in sem.globals() {
        budget.consume(1, "lint_semir view tag")?;
        p.global_tags.push(tag_of(t));
    }
    for id in sem.declaration_order() {
        let Some(pou) = sem.pou_by_id(id) else {
            continue;
        };
        budget.consume(1, "lint_semir view pou")?;
        let variables: Vec<Tag> = pou.locals().map(tag_of).collect();
        budget.consume(
            u64::try_from(variables.len()).unwrap_or(u64::MAX),
            "lint_semir view locals",
        )?;
        p.pous.push(Pou {
            name: pou.name().to_string(),
            kind: pou.kind(),
            language: pou.language(),
            return_type: pou.return_type().map(str::to_string),
            variables,
            body: pou.body().clone(),
            span: pou.span().cloned(),
        });
    }
    Ok(p)
}

fn mark_name(kind: MarkKind) -> &'static str {
    match kind {
        MarkKind::DeadRung => "dead_rung",
        MarkKind::DanglingPin => "dangling_pin",
        MarkKind::DuplicateOutputCoil => "duplicate_output_coil",
        MarkKind::RedundantParallelBranch => "redundant_parallel_branch",
        MarkKind::UnresolvedReference => "unresolved_reference",
        MarkKind::InvalidIdentifier => "invalid_identifier",
        MarkKind::MissingType => "missing_type",
    }
}

/// Whether the dead-rung mark refers to an empty rung (already `PLC004`).
fn is_empty_rung(pou: &SemPou, mark: &StructuralMark) -> bool {
    let Some(n) = rung_of_path(&mark.path) else {
        return false;
    };
    match pou.body() {
        PouBody::Ladder(rungs) => rungs.iter().any(|r| r.number == n && r.root.is_empty()),
        _ => false,
    }
}

fn rung_of_path(path: &str) -> Option<usize> {
    path.rsplit_once("/rungs/")
        .and_then(|(_, n)| n.parse::<usize>().ok())
}

/// Whether `PLC001` already reports the duplicate coil named by `mark`: same
/// spelling (legacy `PLC001` compares exact names) and both rungs listed.
fn duplicate_already_reported(pou: &SemPou, mark: &StructuralMark, found: &[LintFinding]) -> bool {
    let operand = mark
        .detail
        .split("re-drives `")
        .nth(1)
        .and_then(|r| r.split('`').next());
    let first = mark
        .detail
        .rsplit_once("first driven in rung ")
        .and_then(|(_, r)| r.trim_end_matches(')').parse::<usize>().ok());
    let (Some(operand), Some(first), Some(this)) = (operand, first, rung_of_path(&mark.path))
    else {
        return false;
    };
    let location = format!("{}:{operand}", pou.name());
    found.iter().any(|f| {
        f.rule == "PLC001" && f.pou == pou.name() && f.location == location && {
            let listed: Vec<usize> = f
                .message
                .split_once('[')
                .and_then(|(_, r)| r.split_once(']'))
                .map(|(list, _)| {
                    list.split(',')
                        .filter_map(|n| n.trim().parse::<usize>().ok())
                        .collect()
                })
                .unwrap_or_default();
            listed.contains(&first) && listed.contains(&this)
        }
    })
}

fn mark_finding(
    scope: &str,
    pou: Option<&SemPou>,
    mark: &StructuralMark,
    found: &[LintFinding],
) -> Option<LintFinding> {
    let severity = match mark.kind {
        MarkKind::DeadRung => {
            if pou.is_some_and(|p| is_empty_rung(p, mark)) {
                return None;
            }
            Severity::Warning
        }
        MarkKind::DuplicateOutputCoil => {
            if pou.is_some_and(|p| duplicate_already_reported(p, mark, found)) {
                return None;
            }
            Severity::Error
        }
        // PLC003 reports undeclared references with the rung / FBD context.
        MarkKind::UnresolvedReference => return None,
        MarkKind::DanglingPin | MarkKind::InvalidIdentifier => Severity::Warning,
        MarkKind::RedundantParallelBranch => Severity::Info,
        MarkKind::MissingType => Severity::Error,
    };
    Some(LintFinding {
        rule: "PLC019".into(),
        severity,
        pou: scope.to_string(),
        location: mark.path.clone(),
        message: format!(
            "SemIR structural mark `{}` (kept verbatim, never deleted): {}",
            mark_name(mark.kind),
            mark.detail
        ),
    })
}

/// `PLC019`: structural marks recorded by the `SemIR` `VerifyPass`.
fn push_structural_marks(
    sem: &SemIR,
    budget: &mut FuelBudget,
    findings: &mut Vec<LintFinding>,
) -> Result<(), PlcError> {
    let mut extra = Vec::new();
    for mark in sem.marks() {
        budget.consume(1, "lint_semir mark")?;
        extra.extend(mark_finding(GLOBAL_SCOPE, None, mark, findings));
    }
    for pou in sem.pous() {
        for mark in pou.marks() {
            budget.consume(1, "lint_semir mark")?;
            extra.extend(mark_finding(pou.name(), Some(pou), mark, findings));
        }
    }
    findings.extend(extra);
    Ok(())
}
