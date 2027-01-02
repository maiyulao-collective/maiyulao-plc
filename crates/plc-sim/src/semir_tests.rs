//! Tests of the `ExecIR` scenario engine: cycle-0 prescan per dialect,
//! `MemoryArena` byte order, inline FB updates, Logix async mid-scan inputs,
//! budget metering and success-only lowering cache.

use super::*;
use crate::{run_ld_scenario_budgeted, AsyncInput, ScanStep};
use plc_ir::{
    freeze, DialectProfile, FreezeOpts, LdNode, PinBinding, PlcErrorCode, Pou, PouKind,
    PouLanguage, ProjIR, Project, Rung, SourceFormat, Tag, VarScope,
};

pub(crate) fn freeze_project(project: &Project, dialect: DialectProfile) -> SemIR {
    let proj = ProjIR::from_project(project, dialect);
    match freeze(&proj, &FreezeOpts::default(), &mut FuelBudget::default()) {
        Ok(s) => s,
        Err(e) => panic!("freeze failed: {e}"),
    }
}

fn contact(id: &str, operand: &str, kind: ContactKind) -> LdNode {
    LdNode::Contact {
        id: id.into(),
        operand: operand.into(),
        contact_kind: kind,
    }
}

fn xic(id: &str, operand: &str) -> LdNode {
    contact(id, operand, ContactKind::Normal)
}

fn xio(id: &str, operand: &str) -> LdNode {
    contact(id, operand, ContactKind::Negated)
}

fn coil(id: &str, operand: &str, kind: CoilKind) -> LdNode {
    LdNode::Coil {
        id: id.into(),
        operand: operand.into(),
        coil_kind: kind,
    }
}

fn ote(id: &str, operand: &str) -> LdNode {
    coil(id, operand, CoilKind::Normal)
}

fn block(id: &str, name: &str, inst: &str, inputs: &[(&str, &str)]) -> LdNode {
    LdNode::Block {
        id: id.into(),
        name: name.into(),
        instance: Some(inst.into()),
        inputs: inputs
            .iter()
            .map(|(p, o)| PinBinding {
                pin: (*p).into(),
                operand: (*o).into(),
            })
            .collect(),
        outputs: Vec::new(),
    }
}

fn rung(number: usize, items: Vec<LdNode>) -> Rung {
    Rung {
        number,
        comment: None,
        raw_text: None,
        root: LdNode::Series { items },
    }
}

fn tag(name: &str, ty: &str, address: Option<&str>, init: Option<&str>) -> Tag {
    Tag {
        name: name.into(),
        data_type: ty.into(),
        scope: VarScope::Global,
        address: address.map(Into::into),
        initial_value: init.map(Into::into),
        comment: None,
    }
}

fn project(globals: Vec<Tag>, rungs: Vec<Rung>) -> Project {
    let mut p = Project::new("Demo", SourceFormat::IrJson);
    p.global_tags = globals;
    p.pous.push(Pou {
        name: "Main".into(),
        kind: PouKind::Program,
        language: PouLanguage::Ld,
        return_type: None,
        variables: Vec::new(),
        body: PouBody::Ladder(rungs),
        span: None,
    });
    p
}

fn step(inputs: &[(&str, bool)], expect: &[(&str, bool)]) -> ScanStep {
    ScanStep {
        inputs: inputs.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        expect: expect.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        ..ScanStep::default()
    }
}

fn scenario(scans: Vec<ScanStep>) -> Scenario {
    Scenario {
        pou: "Main".into(),
        scans,
        ..Scenario::default()
    }
}

fn run(sem: &SemIR, sc: &Scenario) -> ScenarioReport {
    match run_semir_scenario(sem, sc, &mut FuelBudget::default()) {
        Ok(r) => r,
        Err(e) => panic!("run_semir_scenario failed: {e}"),
    }
}

fn assert_passed(r: &ScenarioReport) {
    assert!(
        r.passed,
        "mismatches: {:?}\nvalue mismatches: {:?}\nwarnings: {:?}",
        r.mismatches, r.value_mismatches, r.warnings
    );
}

fn seal_in() -> Project {
    project(
        vec![
            tag("Start", "BOOL", None, None),
            tag("Stop", "BOOL", None, None),
            tag("Motor", "BOOL", None, None),
        ],
        vec![Rung {
            number: 0,
            comment: None,
            raw_text: None,
            root: LdNode::Series {
                items: vec![
                    LdNode::Parallel {
                        branches: vec![xic("c1", "Start"), xic("c2", "Motor")],
                    },
                    xio("c3", "Stop"),
                    ote("q1", "Motor"),
                ],
            },
        }],
    )
}

// ---------------------------------------------------------------------------
// G5: budget threading
// ---------------------------------------------------------------------------

#[test]
fn legacy_entry_points_are_metered_and_depth_bounded() {
    let p = seal_in();
    let PouBody::Ladder(rungs) = &p.pous[0].body else {
        unreachable!()
    };
    let mut s = BTreeMap::from([("Start".to_string(), true)]);
    let mut tiny = FuelBudget::new(2, 64, 1 << 20);
    let e = crate::eval_rung_bool(&rungs[0], &mut s, &mut tiny).err();
    assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
    assert_eq!(tiny.remaining_steps, 0);
    // Series -> Parallel -> Contact is depth 2.
    let mut shallow = FuelBudget::new(1_000, 1, 1 << 20);
    let e =
        crate::eval_rung_bool_with_edges(&rungs[0], &mut s, &BTreeMap::new(), &mut shallow).err();
    assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
    let mut ok = FuelBudget::new(1_000, 2, 1 << 20);
    assert!(matches!(
        crate::eval_rung_bool(&rungs[0], &mut s, &mut ok),
        Ok(true)
    ));
    assert_eq!(s.get("Motor"), Some(&true));

    let sc = scenario(vec![step(&[("Start", true)], &[("Motor", true)]); 5]);
    let e = run_ld_scenario_budgeted(&p, &sc, &mut FuelBudget::new(12, 64, 1 << 20)).err();
    assert!(matches!(e, Some(ref e) if e.code() == PlcErrorCode::BudgetExceeded));
    // A fresh default budget is deterministic: two runs report identically.
    let first = run_ld_scenario_budgeted(&p, &sc, &mut FuelBudget::default());
    let second = run_ld_scenario_budgeted(&p, &sc, &mut FuelBudget::default());
    assert!(first.as_ref().is_ok_and(|r| r.passed));
    assert_eq!(first, second);
}

#[test]
fn semir_engine_matches_legacy_seal_in_and_reports_honest_tiers() {
    let p = seal_in();
    let sc = scenario(vec![
        step(&[("Start", true)], &[("Motor", true)]),
        step(&[("Start", false)], &[("Motor", true)]),
        step(&[("Stop", true)], &[("Motor", false)]),
        step(&[("Stop", false)], &[("Motor", false)]),
    ]);
    let legacy = run_ld_scenario_budgeted(&p, &sc, &mut FuelBudget::default())
        .unwrap_or_else(|e| panic!("{e}"));
    let sem = freeze_project(&p, DialectProfile::IecStrict);
    let r = run(&sem, &sc);
    assert_passed(&r);
    assert!(legacy.passed);
    for (a, b) in r.traces.iter().zip(&legacy.traces) {
        assert_eq!(a.state.get("Motor"), b.state.get("Motor"));
        assert_eq!(a.time_ms, b.time_ms);
    }
    assert_eq!(r.verified_by, vec!["plc_sim".to_string()]);
    assert!(!r.vendor_ide_tested);
    assert_eq!(r.dialect, Some(DialectProfile::IecStrict));
    assert_eq!(legacy.verified_by, vec!["plc_sim".to_string()]);
    assert_eq!(legacy.dialect, None);
    let json = serde_json::to_value(&r).unwrap_or_default();
    assert_eq!(json["vendor_ide_tested"], false);
    assert_eq!(json["verified_by"][0], "plc_sim");
    // Reports serialized before these fields existed still deserialize.
    let old = r#"{"pou":"Main","scan_count":0,"passed":true,"failed_scan":null,
        "mismatches":[],"traces":[]}"#;
    let back: ScenarioReport = serde_json::from_str(old).unwrap_or_else(|e| panic!("{e}"));
    assert!(back.verified_by.is_empty() && !back.vendor_ide_tested);
}

#[test]
fn identifiers_are_case_insensitive_in_the_execir_engine() {
    let sem = freeze_project(&seal_in(), DialectProfile::TwinCat3);
    let r = run(
        &sem,
        &scenario(vec![step(&[("START", true)], &[("motor", true)])]),
    );
    assert_passed(&r);
}

// ---------------------------------------------------------------------------
// Inline FB updates
// ---------------------------------------------------------------------------

#[test]
fn ton_output_is_visible_to_later_rungs_in_the_same_scan() {
    let p = project(
        vec![
            tag("Start", "BOOL", None, None),
            tag("Lamp", "BOOL", None, None),
        ],
        vec![
            rung(
                0,
                vec![
                    xic("c1", "Start"),
                    block("t", "TON", "T1", &[("PT", "T#300ms")]),
                ],
            ),
            rung(1, vec![xic("c2", "T1.Q"), ote("q1", "Lamp")]),
        ],
    );
    let mut steps = vec![step(&[("Start", true)], &[("Lamp", false)])];
    steps.push(step(&[], &[("Lamp", false)]));
    steps.push(step(&[], &[("Lamp", false)]));
    steps.push(step(&[], &[("Lamp", true), ("T1.Q", true)]));
    steps[1].expect_values.insert("T1.ET".into(), 100);
    steps[3].expect_values.insert("T1.ET".into(), 300);
    let sem = freeze_project(&p, DialectProfile::IecStrict);
    let r = run(&sem, &scenario(steps));
    assert_passed(&r);
    assert_eq!(r.traces[3].fb_instances["T1"].et_ms, Some(300));
}

#[test]
fn second_fb_call_in_the_same_scan_really_mutates_the_instance() {
    // Rung 0 calls C1 with CU = Pulse, rung 1 calls the same C1 with CU = NOT Pulse:
    // with Pulse held TRUE the instance sees a rising edge on every scan.
    let p = project(
        vec![tag("Pulse", "BOOL", None, None)],
        vec![
            rung(
                0,
                vec![xic("c1", "Pulse"), block("a", "CTU", "C1", &[("PV", "10")])],
            ),
            rung(
                1,
                vec![xio("c2", "Pulse"), block("b", "CTU", "C1", &[("PV", "10")])],
            ),
        ],
    );
    let mut steps = Vec::new();
    for n in 1..=3 {
        let mut s = step(&[("Pulse", true)], &[]);
        s.expect_values.insert("C1.CV".into(), n);
        steps.push(s);
    }
    let sem = freeze_project(&p, DialectProfile::IecStrict);
    assert_passed(&run(&sem, &scenario(steps)));
}

// ---------------------------------------------------------------------------
// MemoryArena
// ---------------------------------------------------------------------------

fn arena_project() -> Project {
    project(
        vec![
            tag("Word0", "INT", Some("%MW0"), None),
            tag("Cfg", "INT", Some("%MW2"), Some("16#0102")),
            tag("Hi", "BOOL", None, None),
            tag("Lo", "BOOL", None, None),
            tag("Lsb", "BOOL", None, None),
            tag("Bit8", "BOOL", None, None),
        ],
        vec![
            rung(0, vec![xic("c1", "%M1.0"), ote("q1", "Hi")]),
            rung(1, vec![xic("c2", "%M0.0"), ote("q2", "Lo")]),
            rung(2, vec![xic("c3", "%MW0.%X0"), ote("q3", "Lsb")]),
            rung(3, vec![xic("c4", "Word0.%X8"), ote("q4", "Bit8")]),
        ],
    )
}

#[test]
fn s7_mw0_is_big_endian_and_slices_are_lsb_based() {
    let sem = freeze_project(&arena_project(), DialectProfile::SiemensS7);
    let mut s1 = step(
        &[],
        &[("Hi", true), ("Lo", false), ("Lsb", true), ("Bit8", false)],
    );
    s1.input_values.insert("%MW0".into(), 1);
    s1.expect_values.insert("%MB1".into(), 1);
    s1.expect_values.insert("%MB0".into(), 0);
    s1.expect_values.insert("Word0".into(), 1);
    // OB100 / initial declaration of an addressed tag lands in the arena (big endian).
    s1.expect_values.insert("%MB2".into(), 1);
    s1.expect_values.insert("%MB3".into(), 2);
    let mut s2 = step(
        &[],
        &[("Hi", false), ("Lo", true), ("Lsb", false), ("Bit8", true)],
    );
    s2.input_values.insert("Word0".into(), 256);
    s2.expect.insert("%M0.0".into(), true);
    let r = run(&sem, &scenario(vec![s1, s2]));
    assert_passed(&r);
    assert!(r
        .prescan
        .as_ref()
        .is_some_and(|p| p.initialized.contains(&"CFG".to_string())));
}

#[test]
fn little_endian_dialects_map_mw0_low_byte_first() {
    let sem = freeze_project(&arena_project(), DialectProfile::IecStrict);
    let mut s1 = step(
        &[],
        &[("Hi", false), ("Lo", true), ("Lsb", true), ("Bit8", false)],
    );
    s1.input_values.insert("%MW0".into(), 1);
    assert_passed(&run(&sem, &scenario(vec![s1])));
}

#[test]
fn negative_words_wrap_and_bad_slices_are_invalid_args() {
    let sem = freeze_project(&arena_project(), DialectProfile::SiemensS7);
    let mut s = step(&[], &[("Hi", true), ("Lsb", true)]);
    s.input_values.insert("%MW0".into(), -1);
    s.expect_values.insert("%MW0".into(), 0xFFFF);
    assert_passed(&run(&sem, &scenario(vec![s])));

    let mut bad = step(&[], &[]);
    bad.expect.insert("%MW0.%X16".into(), false);
    let e = run_semir_scenario(&sem, &scenario(vec![bad]), &mut FuelBudget::default()).err();
    assert!(matches!(e, Some(ref e) if e.code() == PlcErrorCode::InvalidArgs));
    let mut bad = step(&[], &[]);
    bad.inputs.insert("%MX0".into(), true);
    let e = run_semir_scenario(&sem, &scenario(vec![bad]), &mut FuelBudget::default()).err();
    assert!(matches!(e, Some(ref e) if e.code() == PlcErrorCode::InvalidArgs));
}

#[test]
fn arena_growth_is_bounded_by_the_budget_bytes() {
    let sem = freeze_project(&arena_project(), DialectProfile::SiemensS7);
    let mut s = step(&[], &[]);
    s.input_values.insert("%MW4000".into(), 1);
    let e = run_semir_scenario(
        &sem,
        &scenario(vec![s]),
        &mut FuelBudget::new(10_000, 64, 64),
    )
    .err();
    assert!(matches!(e, Some(ref e) if e.code() == PlcErrorCode::BudgetExceeded));
}

// ---------------------------------------------------------------------------
// Cycle-0 prescan per dialect
// ---------------------------------------------------------------------------

fn prescan_project() -> Project {
    project(
        vec![
            tag("Start", "BOOL", None, Some("TRUE")),
            tag("Lamp", "BOOL", None, Some("TRUE")),
            tag("Latched", "BOOL", None, Some("TRUE")),
            tag("Echo", "BOOL", None, None),
            tag("Echo2", "BOOL", None, None),
            tag("Pulse", "BOOL", None, None),
        ],
        vec![
            // Reads the OTE / OTL targets before they are written this scan.
            rung(0, vec![xic("c0", "Lamp"), ote("q0", "Echo")]),
            rung(1, vec![xic("c1", "Latched"), ote("q1", "Echo2")]),
            rung(2, vec![xic("c2", "Start"), ote("q2", "Lamp")]),
            rung(
                3,
                vec![xic("c3", "Start"), coil("q3", "Latched", CoilKind::Set)],
            ),
            rung(
                4,
                vec![
                    contact("e1", "Start", ContactKind::RisingEdge),
                    ote("q4", "Pulse"),
                ],
            ),
        ],
    )
}

#[test]
fn logix_prescan_clears_ote_keeps_otl_and_presets_edges() {
    let sem = freeze_project(&prescan_project(), DialectProfile::RockwellLogix);
    let r = run(
        &sem,
        &scenario(vec![step(
            &[],
            &[("Echo", false), ("Echo2", true), ("Pulse", false)],
        )]),
    );
    assert_passed(&r);
    let Some(pre) = r.prescan.as_ref() else {
        panic!("missing prescan report")
    };
    assert!(pre.cleared.contains(&"LAMP".to_string()));
    assert!(pre.preserved.contains(&"LATCHED".to_string()));
    assert_eq!(pre.edge_preset, vec!["__EDGE.MAIN.e1".to_string()]);
}

#[test]
fn iec_and_s7_prescan_start_from_initial_declarations() {
    for dialect in [DialectProfile::IecStrict, DialectProfile::SiemensS7] {
        let sem = freeze_project(&prescan_project(), dialect);
        let r = run(
            &sem,
            &scenario(vec![step(
                &[],
                &[("Echo", true), ("Echo2", true), ("Pulse", false)],
            )]),
        );
        assert_passed(&r);
        let Some(pre) = r.prescan.as_ref() else {
            panic!("missing prescan report")
        };
        assert!(pre.cleared.is_empty() && pre.edge_preset.is_empty());
        assert!(pre.initialized.contains(&"LAMP".to_string()));
    }
}

// ---------------------------------------------------------------------------
// Logix asynchronous mid-scan inputs
// ---------------------------------------------------------------------------

fn async_scenario() -> (Project, Scenario) {
    let p = project(
        vec![
            tag("In", "BOOL", None, None),
            tag("A", "BOOL", None, None),
            tag("B", "BOOL", None, None),
        ],
        vec![
            rung(0, vec![xic("c0", "In"), ote("q0", "A")]),
            rung(1, vec![xic("c1", "In"), ote("q1", "B")]),
        ],
    );
    let mut s = step(&[("In", false)], &[]);
    s.async_inputs.push(AsyncInput {
        before_rung: 1,
        inputs: BTreeMap::from([("In".to_string(), true)]),
    });
    (p, scenario(vec![s]))
}

#[test]
fn logix_async_inputs_land_mid_scan() {
    let (p, mut sc) = async_scenario();
    sc.scans[0].expect = BTreeMap::from([("A".to_string(), false), ("B".to_string(), true)]);
    let sem = freeze_project(&p, DialectProfile::RockwellLogix);
    assert_passed(&run(&sem, &sc));
}

#[test]
fn synchronous_dialects_ignore_async_inputs_with_a_warning() {
    let (p, mut sc) = async_scenario();
    sc.scans[0].expect = BTreeMap::from([("A".to_string(), false), ("B".to_string(), false)]);
    let sem = freeze_project(&p, DialectProfile::SiemensS7);
    let r = run(&sem, &sc);
    assert_passed(&r);
    assert!(r
        .warnings
        .iter()
        .any(|w| w.contains("async_inputs ignored")));
    let legacy = run_ld_scenario_budgeted(&p, &sc, &mut FuelBudget::default())
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(legacy.warnings.iter().any(|w| w.contains("async_inputs")));
}

// ---------------------------------------------------------------------------
// Budget + success-only lowering cache
// ---------------------------------------------------------------------------

#[test]
fn budget_exceeded_never_poisons_the_cache_and_hits_still_charge() {
    let sem = freeze_project(&seal_in(), DialectProfile::SiemensS7);
    let sc = scenario(vec![step(&[("Start", true)], &[("Motor", true)]); 3]);
    let Some(main) = sem.pou("Main") else {
        panic!("missing POU")
    };

    let e = run_semir_scenario(&sem, &sc, &mut FuelBudget::new(3, 64, 1 << 20)).err();
    assert!(matches!(e, Some(ref e) if e.code() == PlcErrorCode::BudgetExceeded));
    assert!(
        !main.is_exec_cached(),
        "Err(BudgetExceeded) must not be cached"
    );

    let mut first = FuelBudget::default();
    let before = first.remaining_steps;
    let r1 = run_semir_scenario(&sem, &sc, &mut first).unwrap_or_else(|e| panic!("{e}"));
    let spent_cold = before - first.remaining_steps;
    assert!(main.is_exec_cached());

    let mut second = FuelBudget::default();
    let r2 = run_semir_scenario(&sem, &sc, &mut second).unwrap_or_else(|e| panic!("{e}"));
    let spent_warm = before - second.remaining_steps;
    assert_eq!(r1, r2);
    assert!(spent_warm < spent_cold, "{spent_warm} !< {spent_cold}");
    assert!(spent_warm > 0);

    // A cache hit is not free: an empty budget is refused even when cached.
    let e = lower_to_exec(&sem, &mut FuelBudget::new(0, 64, 1 << 20)).err();
    assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
    assert!(main.is_exec_cached());
}

#[test]
fn unknown_and_non_ladder_pous_are_rejected() {
    let mut p = seal_in();
    p.pous.push(Pou {
        name: "Calc".into(),
        kind: PouKind::Program,
        language: PouLanguage::St,
        return_type: None,
        variables: Vec::new(),
        body: PouBody::StructuredText("x := 1;".into()),
        span: None,
    });
    let sem = freeze_project(&p, DialectProfile::IecStrict);
    let mut sc = scenario(vec![]);
    sc.pou = "Nope".into();
    assert!(matches!(
        run_semir_scenario(&sem, &sc, &mut FuelBudget::default()),
        Err(ScenarioError::PouNotFound(_))
    ));
    sc.pou = "Calc".into();
    let e = run_semir_scenario(&sem, &sc, &mut FuelBudget::default()).err();
    assert!(matches!(e, Some(ScenarioError::NotLadder { .. })));
    assert!(matches!(e, Some(ref e) if e.code() == PlcErrorCode::UnsupportedConstruct));
}

// ---------------------------------------------------------------------------
// Rockwell Logix ONS one-shot (Issue #46)
// ---------------------------------------------------------------------------

fn ons(id: &str, storage: &str) -> LdNode {
    LdNode::Block {
        id: id.into(),
        name: plc_ir::LOGIX_ONS_BLOCK.into(),
        instance: None,
        inputs: vec![PinBinding {
            pin: plc_ir::LOGIX_ONS_STORAGE_PIN.into(),
            operand: storage.into(),
        }],
        outputs: Vec::new(),
    }
}

/// `XIC(Start_PB)ONS(Start_ONS)OTE(Pulse);` as the L5X importer lowers it.
fn ons_project() -> Project {
    project(
        vec![
            tag("Start_PB", "BOOL", None, None),
            tag("Start_ONS", "BOOL", None, None),
            tag("Pulse", "BOOL", None, None),
        ],
        vec![rung(
            0,
            vec![
                xic("n0", "Start_PB"),
                ons("n1", "Start_ONS"),
                ote("n2", "Pulse"),
            ],
        )],
    )
}

fn ons_scenario() -> Scenario {
    let mut sc = scenario(vec![
        step(
            &[("Start_PB", false)],
            &[("Pulse", false), ("Start_ONS", false)],
        ),
        step(
            &[("Start_PB", true)],
            &[("Pulse", true), ("Start_ONS", true)],
        ),
        step(
            &[("Start_PB", true)],
            &[("Pulse", false), ("Start_ONS", true)],
        ),
        step(
            &[("Start_PB", false)],
            &[("Pulse", false), ("Start_ONS", false)],
        ),
        step(
            &[("Start_PB", true)],
            &[("Pulse", true), ("Start_ONS", true)],
        ),
    ]);
    sc.initial = [("Start_PB", false), ("Start_ONS", false), ("Pulse", false)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    sc
}

#[test]
fn logix_ons_one_shots_the_rung_condition_in_and_writes_its_storage_bit() {
    for dialect in [DialectProfile::RockwellLogix, DialectProfile::IecStrict] {
        let sem = freeze_project(&ons_project(), dialect);
        let r = run(&sem, &ons_scenario());
        assert_passed(&r);
        assert!(
            r.warnings.iter().all(|w| !w.contains("ONS")),
            "{dialect:?}: {:?}",
            r.warnings
        );
    }
    // The legacy name-keyed engine shares the FB runtime and agrees.
    let (p, sc) = (ons_project(), ons_scenario());
    let r = match run_ld_scenario_budgeted(&p, &sc, &mut FuelBudget::default()) {
        Ok(r) => r,
        Err(e) => panic!("legacy engine failed: {e}"),
    };
    assert_passed(&r);
}

#[test]
fn logix_prescan_sets_ons_storage_so_a_held_rung_does_not_fire() {
    let sem = freeze_project(&ons_project(), DialectProfile::RockwellLogix);
    let r = run(
        &sem,
        &scenario(vec![
            step(
                &[("Start_PB", true)],
                &[("Pulse", false), ("Start_ONS", true)],
            ),
            step(
                &[("Start_PB", false)],
                &[("Pulse", false), ("Start_ONS", false)],
            ),
            step(&[("Start_PB", true)], &[("Pulse", true)]),
        ]),
    );
    assert_passed(&r);
    let Some(pre) = r.prescan.as_ref() else {
        panic!("missing prescan report")
    };
    assert!(
        pre.edge_preset.contains(&"START_ONS".to_string()),
        "{pre:?}"
    );
}

#[test]
fn ons_without_a_storage_bit_is_reported_and_passes_power() {
    let mut p = ons_project();
    if let PouBody::Ladder(rungs) = &mut p.pous[0].body {
        rungs[0] = rung(
            0,
            vec![
                xic("n0", "Start_PB"),
                LdNode::Block {
                    id: "n1".into(),
                    name: "ONS".into(),
                    instance: None,
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                },
                ote("n2", "Pulse"),
            ],
        );
    }
    let sem = freeze_project(&p, DialectProfile::RockwellLogix);
    let r = run(
        &sem,
        &scenario(vec![step(&[("Start_PB", true)], &[("Pulse", true)])]),
    );
    assert_passed(&r);
    assert!(
        r.warnings.iter().any(|w| w.contains("ONS")),
        "{:?}",
        r.warnings
    );
}
