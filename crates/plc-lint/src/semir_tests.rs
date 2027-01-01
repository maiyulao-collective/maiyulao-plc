//! Tests for the `SemIR` entry points (`lint_semir`, `export_ld_smtlib_from_semir`)
//! and the `ExecIR` physical-address analysis (`PLC019`–`PLC021`).

use super::*;
use crate::phys::{footprint, value_bits, PhysAccess};
use plc_ir::exec::{AccessSize, Area, PhysAddr};
use plc_ir::{
    freeze, CoilKind, ContactKind, DialectProfile, FbdEdge, FbdGraph, FbdNode, FreezeOpts,
    FuelBudget, PinBinding, PlcErrorCode, PouLanguage, ProjIR, Rung, SemIR, SourceFormat,
};

fn tag(name: &str, ty: &str, addr: Option<&str>) -> Tag {
    Tag {
        name: name.into(),
        data_type: ty.into(),
        scope: VarScope::Global,
        address: addr.map(str::to_string),
        initial_value: None,
        comment: Some("documented".into()),
    }
}

fn contact(id: &str, op: &str) -> LdNode {
    LdNode::Contact {
        id: id.into(),
        operand: op.into(),
        contact_kind: ContactKind::Normal,
    }
}

fn coil(id: &str, op: &str) -> LdNode {
    LdNode::Coil {
        id: id.into(),
        operand: op.into(),
        coil_kind: CoilKind::Normal,
    }
}

fn mov(id: &str, out: &str) -> LdNode {
    LdNode::Block {
        id: id.into(),
        name: "MOVE".into(),
        instance: None,
        inputs: vec![PinBinding {
            pin: "IN".into(),
            operand: "5".into(),
        }],
        outputs: vec![PinBinding {
            pin: "OUT".into(),
            operand: out.into(),
        }],
    }
}

fn rung(number: usize, items: Vec<LdNode>) -> Rung {
    Rung {
        number,
        comment: Some(format!("rung {number}")),
        raw_text: None,
        root: LdNode::Series { items },
    }
}

fn ld_project(globals: Vec<Tag>, rungs: Vec<Rung>) -> Project {
    let mut p = Project::new("SemirDemo", SourceFormat::IrJson);
    p.global_tags = globals;
    p.pous.push(Pou {
        name: "Main".into(),
        kind: PouKind::Program,
        language: PouLanguage::Ld,
        return_type: None,
        variables: vec![],
        body: PouBody::Ladder(rungs),
        span: None,
    });
    p
}

fn frozen(p: &Project, dialect: DialectProfile) -> SemIR {
    let ir = ProjIR::from_project(p, dialect);
    match freeze(&ir, &FreezeOpts::default(), &mut FuelBudget::default()) {
        Ok(s) => s,
        Err(e) => panic!("freeze failed: {e}"),
    }
}

fn lint(sem: &SemIR) -> LintReport {
    match lint_semir(sem, NamingProfile::None, &mut FuelBudget::default()) {
        Ok(r) => r,
        Err(e) => panic!("lint_semir failed: {e}"),
    }
}

fn rule<'r>(r: &'r LintReport, code: &str) -> Vec<&'r LintFinding> {
    r.findings.iter().filter(|f| f.rule == code).collect()
}

fn balanced(s: &str) -> bool {
    let mut depth = 0i64;
    let mut in_quote = false;
    for line in s.lines() {
        for c in line.chars() {
            match c {
                '|' => in_quote = !in_quote,
                ';' if !in_quote => break,
                '(' if !in_quote => depth += 1,
                ')' if !in_quote => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                _ => {}
            }
        }
    }
    depth == 0 && !in_quote
}

fn s7_tags() -> Vec<Tag> {
    vec![
        tag("Start", "BOOL", Some("%I0.0")),
        tag("W", "INT", Some("%MW0")),
        tag("HiFlag", "BOOL", Some("%M0.0")),
        tag("LoFlag", "BOOL", Some("%M1.0")),
        tag("OtherFlag", "BOOL", Some("%M2.0")),
    ]
}

fn overlap_report(dialect: DialectProfile, second_write: LdNode) -> LintReport {
    let p = ld_project(
        s7_tags(),
        vec![
            rung(0, vec![contact("c0", "Start"), mov("m0", "W")]),
            rung(1, vec![contact("c1", "Start"), second_write]),
        ],
    );
    lint(&frozen(&p, dialect))
}

// ---------------------------------------------------------------------------
// PLC019: SemIR keeps defects verbatim and lint still sees them
// ---------------------------------------------------------------------------

#[test]
fn semir_dead_rungs_dangling_pins_and_duplicate_outputs_are_still_detected() {
    let mut p = ld_project(
        vec![tag("Start", "BOOL", None), tag("Motor", "BOOL", None)],
        vec![
            rung(0, vec![contact("c0", "Start"), coil("q0", "Motor")]),
            rung(1, vec![contact("c1", "Start")]),
            rung(2, vec![contact("c2", "Start"), coil("q2", "Motor")]),
            Rung {
                number: 3,
                comment: None,
                raw_text: None,
                root: LdNode::Empty,
            },
            // Case-folded re-drive: legacy PLC001 compares exact spelling and misses it.
            rung(4, vec![contact("c4", "Start"), coil("q4", "MOTOR")]),
        ],
    );
    p.pous.push(Pou {
        name: "Graph".into(),
        kind: PouKind::Program,
        language: PouLanguage::Fbd,
        return_type: None,
        variables: vec![],
        body: PouBody::Fbd(FbdGraph {
            nodes: vec![
                FbdNode {
                    id: "n1".into(),
                    kind: FbdNodeKind::VariableRead,
                    label: "Start".into(),
                    type_name: None,
                },
                FbdNode {
                    id: "n2".into(),
                    kind: FbdNodeKind::Block,
                    label: "AND1".into(),
                    type_name: Some("AND".into()),
                },
            ],
            edges: vec![FbdEdge {
                from_node: "n1".into(),
                from_pin: None,
                to_node: "ghost".into(),
                to_pin: None,
            }],
        }),
        span: None,
    });
    let sem = frozen(&p, DialectProfile::SiemensS7);
    let Some(main) = sem.pou("Main") else {
        panic!("Main missing")
    };
    let PouBody::Ladder(rungs) = main.body() else {
        panic!("ladder expected")
    };
    assert_eq!(rungs.len(), 5, "SemIR must keep every rung");

    let r = lint(&sem);
    let plc019 = rule(&r, "PLC019");
    let at = |loc: &str, kind: &str| {
        plc019
            .iter()
            .any(|f| f.location == loc && f.message.contains(kind))
    };
    assert!(at("pous/Main/rungs/1", "`dead_rung`"), "{plc019:#?}");
    // The empty rung is PLC004's job; no duplicate PLC019.
    assert!(!at("pous/Main/rungs/3", "`dead_rung`"), "{plc019:#?}");
    assert!(rule(&r, "PLC004")
        .iter()
        .any(|f| f.location == "Main#rung3"));
    assert!(at("pous/Graph/nodes/n2", "`dangling_pin`"), "{plc019:#?}");
    assert!(at("pous/Graph/edges/0", "`dangling_pin`"), "{plc019:#?}");
    // PLC001 reports the exact-spelling double coil; PLC019 adds only the
    // case-folded re-drive it misses.
    assert!(rule(&r, "PLC001")
        .iter()
        .any(|f| f.location == "Main:Motor"));
    assert!(
        at("pous/Main/rungs/4", "`duplicate_output_coil`"),
        "{plc019:#?}"
    );
    assert!(
        !at("pous/Main/rungs/2", "`duplicate_output_coil`"),
        "{plc019:#?}"
    );
    assert!(plc019
        .iter()
        .filter(|f| f.message.contains("`duplicate_output_coil`"))
        .all(|f| f.severity == Severity::Error));
    assert_eq!(
        r.error_count,
        r.findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .count()
    );
}

#[test]
fn semir_rule_core_matches_the_legacy_project_entry() {
    let p = ld_project(
        vec![
            tag("Start", "BOOL", None),
            tag("Motor", "BOOL", None),
            tag("Unused", "BOOL", None),
        ],
        vec![
            rung(0, vec![contact("c0", "Start"), coil("q0", "Motor")]),
            rung(1, vec![contact("c1", "Ghost"), coil("q1", "Motor")]),
        ],
    );
    let legacy = lint_project(&p);
    let semir = lint(&frozen(&p, DialectProfile::IecStrict));
    let keys = |r: &LintReport| -> BTreeSet<(String, String, String)> {
        r.findings
            .iter()
            .filter(|f| f.rule.as_str() <= "PLC018" && f.rule != "PLC012")
            .map(|f| (f.rule.clone(), f.pou.clone(), f.location.clone()))
            .collect()
    };
    assert_eq!(keys(&legacy), keys(&semir));
    assert!(keys(&semir).contains(&("PLC003".into(), "Main".into(), "Main:Ghost".into())));
    assert_eq!(legacy.metrics, semir.metrics);
}

// ---------------------------------------------------------------------------
// Byte layout via MemoryArena
// ---------------------------------------------------------------------------

fn access(raw: &str, slice: Option<u8>) -> PhysAccess {
    match PhysAddr::parse(raw) {
        Ok(addr) => PhysAccess { addr, slice },
        Err(e) => panic!("{raw}: {e}"),
    }
}

#[test]
fn s7_footprints_follow_the_arena_byte_layout() {
    let s7 = DialectProfile::SiemensS7;
    let mw0 = access("%MW0", None);
    let Ok(fp) = footprint(s7, &mw0) else {
        panic!("footprint")
    };
    assert_eq!(fp.len(), 16);
    assert!(fp.contains(&(Area::Memory, 0, 0)) && fp.contains(&(Area::Memory, 1, 7)));
    let Ok(vb) = value_bits(s7, &mw0) else {
        panic!("value bits")
    };
    // %M0.0 is bit 8 (high byte), %M1.0 is bit 0 (low byte) of %MW0.
    assert_eq!(vb.get(&(Area::Memory, 0, 0)), Some(&8));
    assert_eq!(vb.get(&(Area::Memory, 0, 7)), Some(&15));
    assert_eq!(vb.get(&(Area::Memory, 1, 0)), Some(&0));
    // The TIA slice .%X0 is the value LSB = %M1.0, .%X8 = %M0.0.
    assert!(matches!(
        footprint(s7, &access("%MW0", Some(0))).as_deref(),
        Ok([(Area::Memory, 1, 0)])
    ));
    assert!(matches!(
        footprint(s7, &access("%MW0", Some(8))).as_deref(),
        Ok([(Area::Memory, 0, 0)])
    ));
    assert!(footprint(s7, &access("%MW0", Some(16))).is_err());
    // Little-endian dialects: %M0.0 is bit 0 of %MW0.
    let Ok(vb) = value_bits(DialectProfile::TwinCat3, &mw0) else {
        panic!("value bits")
    };
    assert_eq!(vb.get(&(Area::Memory, 0, 0)), Some(&0));
    // Offsets are translated, areas kept apart.
    let Ok(db) = footprint(s7, &access("%DB1.DBW2", None)) else {
        panic!("footprint")
    };
    assert!(db.contains(&(Area::DataBlock(1), 2, 0)) && db.contains(&(Area::DataBlock(1), 3, 7)));
    assert_eq!(access("%DB1.DBX3.1", None).canonical(), "%DB1.DBX3.1");
    assert_eq!(access("%mw0", Some(3)).canonical(), "%MW0.%X3");
    assert_eq!(
        access("%I0.0", None).addr,
        PhysAddr {
            area: Area::Input,
            size: AccessSize::Bit,
            byte: 0,
            bit: 0
        }
    );
}

// ---------------------------------------------------------------------------
// PLC020: overlapping physical writes
// ---------------------------------------------------------------------------

#[test]
fn s7_word_write_conflicts_with_its_bits_and_bytes() {
    let s7 = DialectProfile::SiemensS7;
    let r = overlap_report(s7, coil("q1", "HiFlag"));
    let f = rule(&r, "PLC020");
    assert_eq!(f.len(), 1, "{:#?}", r.findings);
    assert!(
        f[0].message.contains("`%M0.0` is bit 8 of `%MW0`"),
        "{}",
        f[0].message
    );
    assert!(f[0].message.contains("big-endian"));

    let r = overlap_report(s7, coil("q1", "LoFlag"));
    let f = rule(&r, "PLC020");
    assert_eq!(f.len(), 1);
    assert!(
        f[0].message.contains("`%M1.0` is bit 0 of `%MW0`"),
        "{}",
        f[0].message
    );

    let r = overlap_report(s7, mov("m1", "%MB0"));
    let f = rule(&r, "PLC020");
    assert_eq!(f.len(), 1);
    assert!(
        f[0].message.contains("`%MB0` is bits 8-15 of `%MW0`"),
        "{}",
        f[0].message
    );
    let r = overlap_report(s7, mov("m1", "%MB1"));
    assert!(rule(&r, "PLC020")[0]
        .message
        .contains("`%MB1` is bits 0-7 of `%MW0`"));

    // Negative: disjoint byte, and a mere read of an overlapping bit.
    assert!(rule(&overlap_report(s7, coil("q1", "OtherFlag")), "PLC020").is_empty());
    assert!(rule(&overlap_report(s7, contact("c9", "HiFlag")), "PLC020").is_empty());
    // Re-writing the very same word is PLC001 territory, not aliasing.
    assert!(rule(&overlap_report(s7, mov("m1", "W")), "PLC020").is_empty());
}

#[test]
fn s7_slices_are_lsb_based_while_words_are_big_endian() {
    let s7 = DialectProfile::SiemensS7;
    // W.%X0 is %M1.0: conflicts with LoFlag, not with HiFlag.
    let r = overlap_report(s7, coil("q1", "W.%X0"));
    let lo = ld_project(
        s7_tags(),
        vec![
            rung(0, vec![contact("c0", "Start"), coil("q0", "W.%X0")]),
            rung(1, vec![contact("c1", "Start"), coil("q1", "LoFlag")]),
        ],
    );
    let hi = ld_project(
        s7_tags(),
        vec![
            rung(0, vec![contact("c0", "Start"), coil("q0", "W.%X0")]),
            rung(1, vec![contact("c1", "Start"), coil("q1", "HiFlag")]),
        ],
    );
    let x8 = ld_project(
        s7_tags(),
        vec![
            rung(0, vec![contact("c0", "Start"), coil("q0", "%MW0.%X8")]),
            rung(1, vec![contact("c1", "Start"), coil("q1", "%M0.0")]),
        ],
    );
    let lo = lint(&frozen(&lo, s7));
    let f = rule(&lo, "PLC020");
    assert_eq!(f.len(), 1, "{:#?}", lo.findings);
    assert!(f[0].message.contains("%M1.0"), "{}", f[0].message);
    assert!(rule(&lint(&frozen(&hi, s7)), "PLC020").is_empty());
    assert_eq!(rule(&lint(&frozen(&x8, s7)), "PLC020").len(), 1);
    // The word write itself overlaps its own slice (different target spelling).
    assert!(rule(&r, "PLC020")
        .iter()
        .any(|f| f.message.contains("`%MW0.%X0`") && f.message.contains("%M1.0")));
    // On a little-endian dialect %M0.0 is the LSB of %MW0 instead.
    let tc = overlap_report(DialectProfile::TwinCat3, coil("q1", "HiFlag"));
    assert!(rule(&tc, "PLC020")[0]
        .message
        .contains("`%M0.0` is bit 0 of `%MW0`"));
}

// ---------------------------------------------------------------------------
// PLC021: Logix asynchronous input re-reads
// ---------------------------------------------------------------------------

fn reread_project(buffered: bool) -> Project {
    let mut tags = vec![
        tag("Start", "BOOL", Some("%I0.0")),
        tag("Motor", "BOOL", None),
    ];
    tags.push(tag("Lamp", "BOOL", None));
    tags.push(tag("StartBuf", "BOOL", None));
    let src = if buffered { "StartBuf" } else { "Start" };
    let mut rungs = Vec::new();
    if buffered {
        rungs.push(rung(
            0,
            vec![contact("b0", "Start"), coil("b1", "StartBuf")],
        ));
    }
    rungs.push(rung(1, vec![contact("c1", src), coil("q1", "Motor")]));
    rungs.push(rung(2, vec![contact("c2", src), coil("q2", "Lamp")]));
    ld_project(tags, rungs)
}

#[test]
fn logix_unbuffered_input_reread_is_flagged_only_for_async_io() {
    let logix = DialectProfile::RockwellLogix;
    let r = lint(&frozen(&reread_project(false), logix));
    let f = rule(&r, "PLC021");
    assert_eq!(f.len(), 1, "{:#?}", r.findings);
    assert!(
        f[0].message.contains("`%I0.0` is read 2 times"),
        "{}",
        f[0].message
    );
    assert!(f[0].message.contains("Main/rung_1") && f[0].message.contains("Main/rung_2"));
    // Buffered once per scan: no warning.
    assert!(rule(&lint(&frozen(&reread_project(true), logix)), "PLC021").is_empty());
    // Synchronous process image dialects do not drift within a scan.
    for d in [
        DialectProfile::SiemensS7,
        DialectProfile::IecStrict,
        DialectProfile::TwinCat3,
    ] {
        assert!(rule(&lint(&frozen(&reread_project(false), d)), "PLC021").is_empty());
    }
    // Module input tags (`Local:1:I.Data.0`) are physical inputs too.
    let m = ld_project(
        vec![tag("Motor", "BOOL", None), tag("Lamp", "BOOL", None)],
        vec![
            rung(
                0,
                vec![contact("c0", "Local:1:I.Data.0"), coil("q0", "Motor")],
            ),
            rung(
                1,
                vec![contact("c1", "local:1:i.data.0"), coil("q1", "Lamp")],
            ),
        ],
    );
    let r = lint(&frozen(&m, logix));
    assert_eq!(rule(&r, "PLC021").len(), 1, "{:#?}", r.findings);
}

// ---------------------------------------------------------------------------
// Budget boundaries and determinism
// ---------------------------------------------------------------------------

#[test]
fn lint_semir_budget_boundary_is_exact_and_never_poisons_the_snapshot() {
    let p = overlap_report_project();
    let big = 1_000_000u64;
    let mut b = FuelBudget::new(big, 512, 1 << 30);
    let Ok(reference) = lint_semir(
        &frozen(&p, DialectProfile::SiemensS7),
        NamingProfile::None,
        &mut b,
    ) else {
        panic!("reference lint failed")
    };
    let cost = big - b.remaining_steps;
    assert!(cost > 10);

    let exact = frozen(&p, DialectProfile::SiemensS7);
    let mut b = FuelBudget::new(cost, 512, 1 << 30);
    assert!(
        matches!(lint_semir(&exact, NamingProfile::None, &mut b), Ok(ref r) if *r == reference)
    );
    assert_eq!(b.remaining_steps, 0);

    let short = frozen(&p, DialectProfile::SiemensS7);
    let mut b = FuelBudget::new(cost - 1, 512, 1 << 30);
    let e = lint_semir(&short, NamingProfile::None, &mut b).err();
    assert!(
        matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded),
        "{e:?}"
    );
    // The failure left nothing poisoned: a retry with enough fuel succeeds identically.
    let retry = lint_semir(&short, NamingProfile::None, &mut FuelBudget::default());
    assert!(matches!(retry, Ok(ref r) if *r == reference));
    // A cached lowering still charges the caller's budget.
    let e = lint_semir(
        &short,
        NamingProfile::None,
        &mut FuelBudget::new(0, 512, 1 << 30),
    )
    .err();
    assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
    // Depth limits are honoured through lower_to_exec.
    let deep = frozen(&p, DialectProfile::SiemensS7);
    let e = lint_semir(
        &deep,
        NamingProfile::None,
        &mut FuelBudget::new(big, 0, 1 << 30),
    )
    .err();
    assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
}

fn overlap_report_project() -> Project {
    ld_project(
        s7_tags(),
        vec![
            rung(0, vec![contact("c0", "Start"), mov("m0", "W")]),
            rung(
                1,
                vec![
                    LdNode::Parallel {
                        branches: vec![contact("c1", "Start"), contact("c2", "LoFlag")],
                    },
                    coil("q1", "HiFlag"),
                ],
            ),
        ],
    )
}

#[test]
fn lint_semir_report_is_deterministic_across_runs() {
    let p = overlap_report_project();
    let a = lint(&frozen(&p, DialectProfile::SiemensS7));
    let b = lint(&frozen(&p, DialectProfile::SiemensS7));
    let (Ok(ja), Ok(jb)) = (serde_json::to_string(&a), serde_json::to_string(&b)) else {
        panic!("serialize")
    };
    assert_eq!(ja, jb);
    let mut sorted = a.findings.clone();
    sorted.sort_by(|x, y| {
        (&x.pou, &x.rule, &x.location, x.severity, &x.message).cmp(&(
            &y.pou,
            &y.rule,
            &y.location,
            y.severity,
            &y.message,
        ))
    });
    assert_eq!(sorted, a.findings, "findings must be explicitly ordered");
}

// ---------------------------------------------------------------------------
// SMT-LIB2 from SemIR
// ---------------------------------------------------------------------------

fn seal_in_project() -> Project {
    ld_project(
        vec![
            tag("Start_PB", "BOOL", Some("%I0.0")),
            tag("Stop_PB", "BOOL", Some("%I0.1")),
            tag("Motor_Run", "BOOL", Some("%M0.0")),
            tag("Word", "INT", Some("%MW0")),
            tag("Lamp", "BOOL", None),
            tag("Done", "BOOL", None),
        ],
        vec![
            rung(
                0,
                vec![
                    LdNode::Parallel {
                        branches: vec![contact("c0", "Start_PB"), contact("c1", "Motor_Run")],
                    },
                    LdNode::Contact {
                        id: "c2".into(),
                        operand: "Stop_PB".into(),
                        contact_kind: ContactKind::Negated,
                    },
                    coil("q0", "Motor_Run"),
                ],
            ),
            rung(
                1,
                vec![
                    contact("c3", "Word"),
                    LdNode::Block {
                        id: "t1".into(),
                        name: "TON".into(),
                        instance: Some("Tmr".into()),
                        inputs: vec![],
                        outputs: vec![PinBinding {
                            pin: "Q".into(),
                            operand: "Done".into(),
                        }],
                    },
                    coil("q1", "Lamp"),
                ],
            ),
            rung(2, vec![contact("c4", "Done"), coil("q2", "Done")]),
        ],
    )
}

fn smt_of(sem: &SemIR, pou: &str) -> String {
    match export_ld_smtlib_from_semir(sem, pou, &mut FuelBudget::default()) {
        Ok(s) => s,
        Err(e) => panic!("export failed: {e}"),
    }
}

#[test]
fn semir_smt_matches_legacy_transition_relation_and_states_dialect() {
    let p = seal_in_project();
    let sem = frozen(&p, DialectProfile::SiemensS7);
    let smt = smt_of(&sem, "main");
    assert!(balanced(&smt), "{smt}");
    let header: Vec<&str> = smt.lines().take_while(|l| l.starts_with(';')).collect();
    assert!(header.iter().any(|l| l.starts_with(
        "; dialect: siemens_s7 (scan_order=network, io_sync=process_image, word_byte_order=big, slice_bit_order=little"
    )), "{smt}");
    for needle in [
        "; unsupported: - FB/function block 'TON' instance 'Tmr'",
        "; unsupported: - cycle-0 prescan (ob100_with_retain) is not modelled",
        "; unsupported: - 'Word' is declared as INT but is used as a Bool contact/coil",
        "; unsupported: - 'Motor_Run' (%M0.0) and 'Word' (%MW0) alias physical memory (`%M0.0` is bit 8 of `%MW0`",
    ] {
        assert!(header.iter().any(|l| l.starts_with(needle)), "missing `{needle}` in:\n{smt}");
    }
    assert!(header
        .iter()
        .any(|l| l.starts_with("; unsupported: ") && l.ends_with(" item(s)")));
    assert!(smt.contains("(assert (= Motor_Run@r0.1 (and (or Start_PB Motor_Run) (not Stop_PB))))"));
    assert!(smt.contains("; [ XIC(Start_PB) , XIC(Motor_Run) ] XIO(Stop_PB) OTE(Motor_Run)"));

    // The ExecIR stack machine yields exactly the legacy tree evaluation.
    let legacy = export_ld_smtlib_skeleton(&p.pous[0]);
    let logic = |s: &str| -> Vec<String> {
        s.lines()
            .filter(|l| l.starts_with('('))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(logic(&legacy), logic(&smt));
}

#[test]
fn semir_smt_is_byte_identical_across_runs_and_snapshots() {
    let p = seal_in_project();
    let first = smt_of(&frozen(&p, DialectProfile::SiemensS7), "Main");
    let cached = frozen(&p, DialectProfile::SiemensS7);
    let a = smt_of(&cached, "Main");
    let b = smt_of(&cached, "MAIN");
    assert_eq!(first, a);
    assert_eq!(a, b);
    for _ in 0..3 {
        assert_eq!(
            smt_of(&frozen(&p, DialectProfile::SiemensS7), "Main"),
            first
        );
    }
    // A different dialect is a different (explicit) header.
    let logix = smt_of(&frozen(&p, DialectProfile::RockwellLogix), "Main");
    assert_ne!(logix, first);
    assert!(logix.contains("; dialect: rockwell_logix ("));
    assert!(logix.contains("; unsupported: - io_sync=async_mid_scan: inputs are assumed stable"));
}

#[test]
fn semir_smt_budget_unknown_pou_and_non_ladder() {
    let p = seal_in_project();
    let big = 1_000_000u64;
    let mut b = FuelBudget::new(big, 512, 1 << 30);
    let reference =
        export_ld_smtlib_from_semir(&frozen(&p, DialectProfile::SiemensS7), "Main", &mut b);
    let Ok(reference) = reference else {
        panic!("export failed")
    };
    let cost = big - b.remaining_steps;
    let mut exact = FuelBudget::new(cost, 512, 1 << 30);
    let ok =
        export_ld_smtlib_from_semir(&frozen(&p, DialectProfile::SiemensS7), "Main", &mut exact);
    assert!(matches!(ok, Ok(ref s) if *s == reference));
    assert_eq!(exact.remaining_steps, 0);
    let short = frozen(&p, DialectProfile::SiemensS7);
    let e =
        export_ld_smtlib_from_semir(&short, "Main", &mut FuelBudget::new(cost - 1, 512, 1 << 30))
            .err();
    assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
    assert_eq!(smt_of(&short, "Main"), reference);

    let e = export_ld_smtlib_from_semir(&short, "Nope", &mut FuelBudget::default()).err();
    assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::InvalidArgs));

    let mut st = ld_project(vec![tag("X", "BOOL", None)], vec![]);
    st.pous[0].language = PouLanguage::St;
    st.pous[0].body = PouBody::StructuredText("X := NOT X;".into());
    let smt = smt_of(&frozen(&st, DialectProfile::IecStrict), "Main");
    assert!(balanced(&smt), "{smt}");
    assert!(smt.contains(
        "; unsupported: - POU body is Structured Text; only Ladder (LD) bodies are exported"
    ));
    assert!(smt.contains("; dialect: iec_strict ("));
    assert!(smt.ends_with("(set-logic QF_UF)\n(check-sat)\n"), "{smt}");
    assert!(!smt.contains("declare-const"));
}
