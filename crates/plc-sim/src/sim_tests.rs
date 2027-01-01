//! Scenario-level tests for the virtual clock, stateful standard function
//! blocks, plant coupling and the IronPLC compile-and-run adapter.

use super::*;
use plc_ir::{PinBinding, Pou, PouKind, PouLanguage, SourceFormat};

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

fn pins(list: &[(&str, &str)]) -> Vec<PinBinding> {
    list.iter()
        .map(|(pin, operand)| PinBinding {
            pin: (*pin).into(),
            operand: (*operand).into(),
        })
        .collect()
}

fn block(
    id: &str,
    name: &str,
    instance: Option<&str>,
    inputs: &[(&str, &str)],
    outputs: &[(&str, &str)],
) -> LdNode {
    LdNode::Block {
        id: id.into(),
        name: name.into(),
        instance: instance.map(Into::into),
        inputs: pins(inputs),
        outputs: pins(outputs),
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

fn project(rungs: Vec<Rung>) -> Project {
    let mut p = Project::new("Demo", SourceFormat::IrJson);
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

fn with_values(mut s: ScanStep, values: &[(&str, i64)]) -> ScanStep {
    s.expect_values = values.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    s
}

fn with_dt(mut s: ScanStep, dt: u64) -> ScanStep {
    s.dt_ms = Some(dt);
    s
}

fn scenario(scans: Vec<ScanStep>) -> Scenario {
    Scenario {
        pou: "Main".into(),
        scans,
        ..Scenario::default()
    }
}

fn run_ok(project: &Project, scenario: &Scenario) -> ScenarioReport {
    let report = run_ld_scenario_budgeted(project, scenario, &mut FuelBudget::default()).unwrap();
    assert!(
        report.passed,
        "mismatches: {:?}\nvalue mismatches: {:?}\nwarnings: {:?}",
        report.mismatches, report.value_mismatches, report.warnings
    );
    // Parity: the ExecIR engine (IecStrict) must accept every legacy scenario too.
    let sem = crate::semir::tests::freeze_project(project, plc_ir::DialectProfile::IecStrict);
    let semir = run_semir_scenario(&sem, scenario, &mut FuelBudget::default()).unwrap();
    assert!(
        semir.passed,
        "ExecIR engine diverged\nmismatches: {:?}\nvalue mismatches: {:?}\nwarnings: {:?}",
        semir.mismatches, semir.value_mismatches, semir.warnings
    );
    assert_eq!(semir.scan_count, report.scan_count);
    report
}

// ---------------------------------------------------------------------------
// Virtual clock and backwards compatibility
// ---------------------------------------------------------------------------

const LEGACY_JSON: &str = r#"{
  "pou": "Main",
  "initial": {"Start": false, "Stop": false},
  "scans": [
    {"inputs": {"Start": true}, "expect": {"Motor": true}},
    {"inputs": {"Start": false}, "expect": {"Motor": true}},
    {"inputs": {"Stop": true}, "expect": {"Motor": false}}
  ]
}"#;

fn seal_in_project() -> Project {
    project(vec![rung(
        0,
        vec![
            LdNode::Parallel {
                branches: vec![xic("c1", "Start"), xic("c2", "Motor")],
            },
            contact("c3", "Stop", ContactKind::Negated),
            ote("q1", "Motor"),
        ],
    )])
}

#[test]
fn legacy_scenario_json_runs_unchanged_with_default_clock() {
    let sc = Scenario::from_json(LEGACY_JSON).unwrap();
    assert_eq!(sc.dt_ms, None);
    assert!(sc.plant_rules.is_empty());
    let report = run_ok(&seal_in_project(), &sc);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    let times: Vec<(u64, u64)> = report.traces.iter().map(|t| (t.dt_ms, t.time_ms)).collect();
    assert_eq!(times, [(100, 100), (100, 200), (100, 300)]);
    // No FB / plant / numeric data -> the trace JSON keeps its old keys only (+ clock).
    let trace = serde_json::to_value(&report.traces[0]).unwrap();
    for absent in ["values", "fb_instances", "plant_writes"] {
        assert!(trace.get(absent).is_none(), "{absent} in {trace}");
    }
    // Re-serialising a legacy scenario does not invent new keys.
    let round = serde_json::to_value(&sc).unwrap();
    let mut keys: Vec<&str> = round
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["initial", "pou", "scans"]);
    assert_eq!(
        serde_json::to_value(&sc.scans[0]).unwrap(),
        serde_json::json!({"inputs": {"Start": true}, "expect": {"Motor": true}})
    );
}

#[test]
fn scenario_and_per_scan_dt_override_the_default() {
    let mut sc = Scenario::from_json(
        r#"{"pou": "Main", "dt_ms": 250,
            "scans": [{"inputs": {"Start": true}}, {"dt_ms": 0}, {}, {"dt_ms": 1}]}"#,
    )
    .unwrap();
    let report = run_ok(&seal_in_project(), &sc);
    let times: Vec<(u64, u64)> = report.traces.iter().map(|t| (t.dt_ms, t.time_ms)).collect();
    assert_eq!(times, [(250, 250), (0, 250), (250, 500), (1, 501)]);
    sc.dt_ms = None;
    let report = run_ok(&seal_in_project(), &sc);
    assert_eq!(report.traces[3].time_ms, 201);
}

#[test]
fn negative_dt_is_rejected_by_the_schema() {
    assert!(Scenario::from_json(r#"{"pou": "Main", "dt_ms": -5}"#).is_err());
    assert!(Scenario::from_json(r#"{"pou": "Main", "scans": [{"dt_ms": -1}]}"#).is_err());
}

// ---------------------------------------------------------------------------
// Timers
// ---------------------------------------------------------------------------

fn ton_project(pt: &str) -> Project {
    project(vec![rung(
        0,
        vec![
            xic("c1", "Start"),
            block("b1", "TON", Some("T1"), &[("PT", pt)], &[]),
            ote("q1", "Lamp"),
        ],
    )])
}

#[test]
fn ton_delays_on_and_input_drop_resets_elapsed_time() {
    let sc = scenario(vec![
        with_values(
            step(&[("Start", true)], &[("Lamp", false), ("T1.Q", false)]),
            &[("T1.ET", 0)],
        ),
        with_values(step(&[], &[("Lamp", false)]), &[("T1.ET", 100)]),
        with_values(step(&[], &[("Lamp", false)]), &[("T1.ET", 200)]),
        with_values(
            step(&[], &[("Lamp", true), ("T1.Q", true)]),
            &[("T1.ET", 300)],
        ),
        with_values(step(&[], &[("Lamp", true)]), &[("T1.ET", 300)]),
        // Input drops: Q and ET clear immediately.
        with_values(
            step(&[("Start", false)], &[("Lamp", false)]),
            &[("T1.ET", 0)],
        ),
        // Restart times again from zero.
        with_values(
            step(&[("Start", true)], &[("Lamp", false)]),
            &[("T1.ET", 0)],
        ),
        // A drop shorter than PT never reaches Q.
        step(&[], &[("Lamp", false)]),
        step(&[("Start", false)], &[("Lamp", false)]),
    ]);
    let report = run_ok(&ton_project("T#300ms"), &sc);
    let fb = &report.traces[3].fb_instances["T1"];
    assert_eq!(fb.kind, FbKind::Ton);
    assert_eq!((fb.q, fb.et_ms, fb.pt_ms), (true, Some(300), Some(300)));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn ton_preset_formats_are_equivalent() {
    for pt in ["T#300ms", "300", "TIME#0.3s", "t#300MS"] {
        let sc = scenario(vec![
            step(&[("Start", true)], &[("Lamp", false)]),
            with_dt(step(&[], &[("Lamp", false)]), 299),
            with_dt(step(&[], &[("Lamp", true)]), 1),
        ]);
        run_ok(&ton_project(pt), &sc);
    }
    // Two-second preset with the default clock: 20 scans of 100 ms.
    let mut scans = vec![step(&[("Start", true)], &[])];
    scans.extend((0..19).map(|_| step(&[], &[("Lamp", false)])));
    scans.push(step(&[], &[("Lamp", true)]));
    run_ok(&ton_project("T#2s"), &scenario(scans));
}

#[test]
fn ton_pt_boundaries_minus_one_exact_plus_one() {
    let p = project(vec![
        rung(
            0,
            vec![
                xic("c1", "Go"),
                block("b1", "TON", Some("Tm"), &[("PT", "T#499ms")], &[]),
            ],
        ),
        rung(
            1,
            vec![
                xic("c2", "Go"),
                block("b2", "TON", Some("Te"), &[("PT", "T#500ms")], &[]),
            ],
        ),
        rung(
            2,
            vec![
                xic("c3", "Go"),
                block("b3", "TON", Some("Tp"), &[("PT", "T#501ms")], &[]),
            ],
        ),
        rung(
            3,
            vec![
                xic("c4", "Go"),
                block("b4", "TON", Some("Tz"), &[("PT", "T#0ms")], &[]),
            ],
        ),
    ]);
    let sc = scenario(vec![
        step(&[("Go", true)], &[("Tz.Q", true), ("Tm.Q", false)]),
        with_dt(
            step(&[], &[("Tm.Q", false), ("Te.Q", false), ("Tp.Q", false)]),
            498,
        ),
        with_dt(
            step(&[], &[("Tm.Q", true), ("Te.Q", false), ("Tp.Q", false)]),
            1,
        ),
        with_dt(
            step(&[], &[("Tm.Q", true), ("Te.Q", true), ("Tp.Q", false)]),
            1,
        ),
        with_values(
            with_dt(
                step(&[], &[("Tm.Q", true), ("Te.Q", true), ("Tp.Q", true)]),
                1,
            ),
            &[("Tm.ET", 499), ("Te.ET", 500), ("Tp.ET", 501), ("Tz.ET", 0)],
        ),
    ]);
    run_ok(&p, &sc);
}

#[test]
fn tof_holds_output_after_input_falls_and_restarts_on_rise() {
    let p = project(vec![rung(
        0,
        vec![
            xic("c1", "Run"),
            block("b1", "TOF", Some("Off"), &[("PT", "T#300ms")], &[]),
            ote("q1", "Fan"),
        ],
    )]);
    let sc = scenario(vec![
        // Never energised: no false off-delay pulse.
        step(&[("Run", false)], &[("Fan", false)]),
        with_values(step(&[("Run", true)], &[("Fan", true)]), &[("Off.ET", 0)]),
        // Falling edge starts the delay; Q stays TRUE until ET reaches PT.
        with_values(step(&[("Run", false)], &[("Fan", true)]), &[("Off.ET", 0)]),
        with_values(step(&[], &[("Fan", true)]), &[("Off.ET", 100)]),
        // Input returns during the delay: timer resets, Q stays TRUE.
        with_values(step(&[("Run", true)], &[("Fan", true)]), &[("Off.ET", 0)]),
        step(&[("Run", false)], &[("Fan", true)]),
        with_dt(step(&[], &[("Fan", true)]), 299),
        with_values(with_dt(step(&[], &[("Fan", false)]), 1), &[("Off.ET", 300)]),
        // ET holds PT while the input stays FALSE.
        with_values(step(&[], &[("Fan", false)]), &[("Off.ET", 300)]),
    ]);
    run_ok(&p, &sc);
}

#[test]
fn tof_with_zero_preset_drops_on_the_falling_scan() {
    let p = project(vec![rung(
        0,
        vec![
            xic("c1", "Run"),
            block("b1", "TOF", Some("Off"), &[("PT", "0")], &[]),
            ote("q1", "Fan"),
        ],
    )]);
    let sc = scenario(vec![
        step(&[("Run", true)], &[("Fan", true)]),
        step(&[("Run", false)], &[("Fan", false)]),
    ]);
    run_ok(&p, &sc);
}

#[test]
fn tp_pulse_ignores_input_drop_and_retrigger_while_running() {
    let p = project(vec![rung(
        0,
        vec![
            xic("c1", "Btn"),
            block("b1", "TP", Some("P"), &[("PT", "T#300ms")], &[]),
            ote("q1", "Pulse"),
        ],
    )]);
    let sc = scenario(vec![
        with_values(step(&[("Btn", true)], &[("Pulse", true)]), &[("P.ET", 0)]),
        // Input dropped during the pulse: pulse keeps running.
        with_values(
            step(&[("Btn", false)], &[("Pulse", true)]),
            &[("P.ET", 100)],
        ),
        // New rising edge during the pulse: ignored, no restart.
        with_values(step(&[("Btn", true)], &[("Pulse", true)]), &[("P.ET", 200)]),
        with_values(step(&[], &[("Pulse", false)]), &[("P.ET", 300)]),
        // ET holds PT while IN stays TRUE, clears once IN is FALSE.
        with_values(step(&[], &[("Pulse", false)]), &[("P.ET", 300)]),
        with_values(step(&[("Btn", false)], &[("Pulse", false)]), &[("P.ET", 0)]),
        step(&[("Btn", true)], &[("Pulse", true)]),
        with_dt(step(&[], &[("Pulse", true)]), 299),
        with_dt(step(&[], &[("Pulse", false)]), 1),
    ]);
    run_ok(&p, &sc);

    let zero = project(vec![rung(
        0,
        vec![
            xic("c1", "Btn"),
            block("b1", "TP", Some("P"), &[("PT", "T#0s")], &[]),
            ote("q1", "Pulse"),
        ],
    )]);
    run_ok(
        &zero,
        &scenario(vec![step(&[("Btn", true)], &[("Pulse", false)])]),
    );
}

// ---------------------------------------------------------------------------
// Counters
// ---------------------------------------------------------------------------

#[test]
fn ctu_counts_rising_edges_with_reset_priority_and_pv_boundaries() {
    let p = project(vec![rung(
        0,
        vec![
            xic("c1", "Part"),
            block(
                "b1",
                "CTU",
                Some("C1"),
                &[("R", "Reset"), ("PV", "INT#3")],
                &[("CV", "Count")],
            ),
            ote("q1", "Full"),
        ],
    )]);
    let sc = scenario(vec![
        with_values(
            step(&[("Part", true)], &[("Full", false)]),
            &[("C1.CV", 1), ("Count", 1)],
        ),
        // Holding CU does not count again.
        with_values(step(&[], &[("Full", false)]), &[("C1.CV", 1)]),
        step(&[("Part", false)], &[]),
        // PV-1: not yet full.
        with_values(step(&[("Part", true)], &[("Full", false)]), &[("C1.CV", 2)]),
        step(&[("Part", false)], &[]),
        // PV: full.
        with_values(step(&[("Part", true)], &[("Full", true)]), &[("C1.CV", 3)]),
        step(&[("Part", false)], &[]),
        // PV+1: still full, CV keeps counting.
        with_values(step(&[("Part", true)], &[("Full", true)]), &[("C1.CV", 4)]),
        step(&[("Part", false)], &[]),
        // Reset wins over a simultaneous count pulse.
        with_values(
            step(&[("Part", true), ("Reset", true)], &[("Full", false)]),
            &[("C1.CV", 0)],
        ),
        step(&[("Part", false), ("Reset", false)], &[]),
        with_values(step(&[("Part", true)], &[("Full", false)]), &[("C1.CV", 1)]),
    ]);
    run_ok(&p, &sc);
}

#[test]
fn ctd_loads_pv_from_numeric_tag_and_counts_down_to_zero() {
    let p = project(vec![rung(
        0,
        vec![
            xic("c1", "Take"),
            block(
                "b1",
                "CTD",
                Some("C2"),
                &[("LD", "Load"), ("PV", "Stock")],
                &[],
            ),
            ote("q1", "Empty"),
        ],
    )]);
    let mut sc = scenario(vec![
        with_values(
            step(&[("Load", true)], &[("Empty", false)]),
            &[("C2.CV", 2)],
        ),
        step(&[("Load", false)], &[]),
        with_values(
            step(&[("Take", true)], &[("Empty", false)]),
            &[("C2.CV", 1)],
        ),
        step(&[("Take", false)], &[]),
        with_values(step(&[("Take", true)], &[("Empty", true)]), &[("C2.CV", 0)]),
        step(&[("Take", false)], &[]),
        with_values(
            step(&[("Take", true)], &[("Empty", true)]),
            &[("C2.CV", -1)],
        ),
    ]);
    sc.initial_values = BTreeMap::from([("Stock".to_string(), 2)]);
    // Changing the numeric source between scans is picked up on the next load.
    let mut reload = step(&[("Load", true), ("Take", false)], &[("Empty", false)]);
    reload.input_values = BTreeMap::from([("Stock".to_string(), 5)]);
    sc.scans.push(with_values(reload, &[("C2.CV", 5)]));
    run_ok(&p, &sc);
}

#[test]
fn counter_with_unresolvable_pv_warns_and_uses_zero() {
    let p = project(vec![rung(
        0,
        vec![
            xic("c1", "Part"),
            block("b1", "CTU", Some("C1"), &[("PV", "Missing")], &[]),
            ote("q1", "Full"),
        ],
    )]);
    let report = run_ok(&p, &scenario(vec![step(&[], &[("Full", true)])]));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("cannot resolve PV 'Missing'")),
        "{:?}",
        report.warnings
    );
}

// ---------------------------------------------------------------------------
// Bistables and triggers
// ---------------------------------------------------------------------------

#[test]
fn rs_is_reset_dominant_and_sr_is_set_dominant() {
    let p = project(vec![
        rung(
            0,
            vec![
                xic("c1", "S"),
                block("b1", "RS", Some("Rs1"), &[("R1", "R")], &[("Q1", "RsOut")]),
            ],
        ),
        rung(
            1,
            vec![
                xic("c2", "S"),
                block("b2", "SR", Some("Sr1"), &[("R", "R")], &[("Q1", "SrOut")]),
            ],
        ),
    ]);
    let sc = scenario(vec![
        step(
            &[("S", false), ("R", false)],
            &[("RsOut", false), ("SrOut", false)],
        ),
        step(
            &[("S", true)],
            &[("RsOut", true), ("SrOut", true), ("Rs1.Q1", true)],
        ),
        // Both released: both latch.
        step(&[("S", false)], &[("RsOut", true), ("SrOut", true)]),
        // Both set and reset asserted: priority decides.
        step(
            &[("S", true), ("R", true)],
            &[("RsOut", false), ("SrOut", true)],
        ),
        step(&[("S", false)], &[("RsOut", false), ("SrOut", false)]),
        step(&[("R", false)], &[("RsOut", false), ("SrOut", false)]),
    ]);
    run_ok(&p, &sc);
}

#[test]
fn trigger_blocks_match_edge_contacts_and_contacts_are_unchanged() {
    let p = project(vec![
        rung(
            0,
            vec![
                xic("c1", "Btn"),
                block("b1", "R_TRIG", Some("Rt"), &[], &[]),
                ote("q1", "Up"),
            ],
        ),
        rung(
            1,
            vec![
                xic("c2", "Btn"),
                block("b2", "F_TRIG", Some("Ft"), &[], &[]),
                ote("q2", "Down"),
            ],
        ),
        rung(
            2,
            vec![
                contact("c3", "Btn", ContactKind::RisingEdge),
                ote("q3", "UpC"),
            ],
        ),
        rung(
            3,
            vec![
                contact("c4", "Btn", ContactKind::FallingEdge),
                ote("q4", "DownC"),
            ],
        ),
    ]);
    let both = |up: bool, down: bool| -> Vec<(&'static str, bool)> {
        vec![("Up", up), ("UpC", up), ("Down", down), ("DownC", down)]
    };
    let sc = scenario(vec![
        step(&[("Btn", false)], &both(false, false)),
        step(&[("Btn", true)], &both(true, false)),
        step(&[], &both(false, false)),
        step(&[("Btn", false)], &both(false, true)),
        step(&[], &both(false, false)),
    ]);
    run_ok(&p, &sc);
}

// ---------------------------------------------------------------------------
// Pass-through, pin binding and instance handling
// ---------------------------------------------------------------------------

#[test]
fn unknown_and_vendor_positional_blocks_pass_power_through_with_warnings() {
    let p = project(vec![
        rung(
            0,
            vec![
                xic("c1", "En"),
                block("b1", "MOV", None, &[("IN0", "A"), ("IN1", "B")], &[]),
                ote("q1", "Done"),
            ],
        ),
        rung(
            1,
            vec![
                xic("c2", "En"),
                // Rockwell L5X `TON(Timer1,?,?)` import form.
                block(
                    "b2",
                    "TON",
                    None,
                    &[("IN0", "Timer1"), ("IN1", "5000")],
                    &[],
                ),
                ote("q2", "Timed"),
            ],
        ),
    ]);
    let report = run_ok(
        &p,
        &scenario(vec![step(
            &[("En", true)],
            &[("Done", true), ("Timed", true)],
        )]),
    );
    assert!(
        report.warnings.iter().any(|w| w
            .starts_with("2 function block(s) only pass power through")
            && w.contains("MOV, TON")),
        "{:?}",
        report.warnings
    );
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("positional operands")));
    assert!(report.traces[0].fb_instances.is_empty());
}

#[test]
fn output_pins_bind_q_and_elapsed_time_and_anonymous_instances_stay_private() {
    let p = project(vec![rung(
        0,
        vec![
            xic("c1", "Go"),
            block(
                "b9",
                "TON",
                None,
                &[("PT", "T#200ms")],
                &[("Q", "Done"), ("ET", "Elapsed"), ("ENO", "Ok")],
            ),
        ],
    )]);
    let sc = scenario(vec![
        step(&[("Go", true)], &[("Done", false), ("Ok", true)]),
        step(&[], &[("Done", false)]),
        with_values(step(&[], &[("Done", true)]), &[("Elapsed", 200)]),
    ]);
    let report = run_ok(&p, &sc);
    let last = report.traces.last().unwrap();
    assert!(last.fb_instances.contains_key("#b9"));
    assert!(!last.state.keys().any(|k| k.starts_with("#b9")));
}

#[test]
fn bound_primary_input_is_anded_with_rung_power() {
    let p = project(vec![rung(
        0,
        vec![
            xic("c1", "Power"),
            block(
                "b1",
                "TON",
                Some("T1"),
                &[("IN", "Enable"), ("PT", "0")],
                &[],
            ),
            ote("q1", "Out"),
        ],
    )]);
    let sc = scenario(vec![
        step(&[("Power", true), ("Enable", false)], &[("Out", false)]),
        step(&[("Enable", true)], &[("Out", true)]),
        step(&[("Power", false)], &[("Out", false)]),
    ]);
    run_ok(&p, &sc);
}

#[test]
fn instance_type_conflict_and_missing_preset_are_reported() {
    let p = project(vec![
        rung(
            0,
            vec![
                xic("c1", "A"),
                block("b1", "TON", Some("X"), &[], &[]),
                ote("q1", "Y1"),
            ],
        ),
        rung(
            1,
            vec![
                xic("c2", "A"),
                block("b2", "CTU", Some("X"), &[("PV", "1")], &[]),
                ote("q2", "Y2"),
            ],
        ),
    ]);
    let report = run_ok(
        &p,
        &scenario(vec![step(&[("A", true)], &[("Y1", true), ("Y2", true)])]),
    );
    assert!(
        report.warnings.iter().any(|w| w.contains("no PT bound")),
        "{:?}",
        report.warnings
    );
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("already used as TON")));
}

#[test]
fn failed_value_expectation_fails_the_scenario() {
    let sc = scenario(vec![
        step(&[("Start", true)], &[]),
        with_values(step(&[], &[]), &[("T1.ET", 999), ("Nope.CV", 1)]),
    ]);
    let report =
        run_ld_scenario_budgeted(&ton_project("T#1s"), &sc, &mut FuelBudget::default()).unwrap();
    assert!(!report.passed);
    assert_eq!(report.failed_scan, Some(2));
    assert!(report.mismatches.is_empty());
    assert_eq!(
        report.value_mismatches,
        vec![
            ValueMismatch {
                scan: 2,
                tag: "Nope.CV".into(),
                expected: 1,
                actual: None
            },
            ValueMismatch {
                scan: 2,
                tag: "T1.ET".into(),
                expected: 999,
                actual: Some(100)
            },
        ]
    );
    assert!(report.warnings.iter().any(|w| w.contains("'Nope.CV'")));
}

// ---------------------------------------------------------------------------
// Closed-loop plant coupling
// ---------------------------------------------------------------------------

fn conveyor_project() -> Project {
    project(vec![
        rung(
            0,
            vec![xic("c1", "Start"), coil("q1", "Motor", CoilKind::Set)],
        ),
        rung(
            1,
            vec![xic("c2", "AtEnd"), coil("q2", "Motor", CoilKind::Reset)],
        ),
    ])
}

fn conveyor_rule(json: &str) -> PlantRule {
    serde_json::from_str(json).unwrap()
}

#[test]
fn plant_feedback_after_ms_closes_the_loop() {
    let mut sc = scenario(vec![
        step(&[("Start", true)], &[("Motor", true)]),
        step(&[("Start", false)], &[("Motor", true), ("AtEnd", false)]),
        step(&[], &[("Motor", true)]),
        step(&[], &[("Motor", true)]),
        // Feedback written after scan 4 (held 300 ms) stops the motor in scan 5.
        step(&[], &[("AtEnd", true), ("Motor", false)]),
        // Motor off -> `otherwise` drops the sensor before scan 6.
        step(&[], &[("AtEnd", false), ("Motor", false)]),
    ]);
    sc.plant_rules = vec![conveyor_rule(
        r#"{"name": "conveyor", "when": "Motor", "after_ms": 300, "set": "AtEnd", "otherwise": false}"#,
    )];
    let report = run_ok(&conveyor_project(), &sc);
    let writes: Vec<&BTreeMap<String, bool>> =
        report.traces.iter().map(|t| &t.plant_writes).collect();
    assert!(writes[..3].iter().all(|w| w.is_empty()), "{writes:?}");
    assert_eq!(writes[3], &BTreeMap::from([("AtEnd".to_string(), true)]));
    assert_eq!(writes[4], &BTreeMap::from([("AtEnd".to_string(), false)]));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    // Fully deterministic.
    assert_eq!(
        run_ld_scenario_budgeted(&conveyor_project(), &sc, &mut FuelBudget::default()).unwrap(),
        report
    );
}

#[test]
fn plant_after_scans_counts_scans_after_first_observation() {
    for (delay, stop_scan) in [(0usize, 2usize), (1, 3), (3, 5)] {
        let mut scans = vec![step(&[("Start", true)], &[("Motor", true)])];
        scans.push(step(&[("Start", false)], &[]));
        while scans.len() < 7 {
            scans.push(step(&[], &[]));
        }
        for (i, s) in scans.iter_mut().enumerate() {
            let scan = i + 1;
            s.expect.insert("Motor".into(), scan < stop_scan);
        }
        let mut sc = scenario(scans);
        sc.plant_rules = vec![conveyor_rule(&format!(
            r#"{{"when": "Motor", "after_scans": {delay}, "set": "AtEnd"}}"#
        ))];
        run_ok(&conveyor_project(), &sc);
    }
}

#[test]
fn plant_with_both_delays_requires_both() {
    let mut sc = scenario(vec![
        step(&[("Start", true)], &[("Motor", true)]),
        // 1 scan later but 1000 ms elapsed: after_scans=3 not yet met.
        with_dt(step(&[("Start", false)], &[("Motor", true)]), 1000),
        with_dt(step(&[], &[("Motor", true)]), 0),
        with_dt(step(&[], &[("Motor", true)]), 0),
        // Scan count met after scan 4 -> motor stops in scan 5.
        with_dt(step(&[], &[("Motor", false)]), 0),
    ]);
    sc.plant_rules = vec![conveyor_rule(
        r#"{"when": "Motor", "after_scans": 3, "after_ms": 500, "set": "AtEnd"}"#,
    )];
    run_ok(&conveyor_project(), &sc);
}

#[test]
fn plant_feedback_creates_edges_and_explicit_inputs_override_it() {
    // Sensor rising edge produced by the plant is seen as an edge by the program.
    let p = project(vec![
        rung(0, vec![xic("c1", "Valve"), ote("q1", "ValveOut")]),
        rung(
            1,
            vec![
                contact("c2", "Full", ContactKind::RisingEdge),
                ote("q2", "FullPulse"),
            ],
        ),
    ]);
    let mut sc = scenario(vec![
        step(
            &[("Valve", true)],
            &[("ValveOut", true), ("FullPulse", false)],
        ),
        step(&[], &[("Full", true), ("FullPulse", true)]),
        step(&[], &[("FullPulse", false)]),
        // Scenario input wins over plant feedback for the same tag.
        step(&[("Full", false)], &[("Full", false)]),
    ]);
    sc.plant_rules = vec![conveyor_rule(r#"{"when": "ValveOut", "set": "Full"}"#)];
    run_ok(&p, &sc);
}

#[test]
fn plant_rule_with_inverted_condition_and_value() {
    let p = project(vec![rung(
        0,
        vec![xic("c1", "Heater"), ote("q1", "HeaterOn")],
    )]);
    let mut sc = scenario(vec![
        step(&[("Heater", false)], &[]),
        step(&[], &[("Cold", true)]),
        step(&[("Heater", true)], &[("Cold", true)]),
        step(&[], &[("Cold", true)]),
    ]);
    sc.plant_rules = vec![conveyor_rule(
        r#"{"when": "HeaterOn", "equals": false, "set": "Cold", "value": true}"#,
    )];
    run_ok(&p, &sc);
}

#[test]
fn invalid_or_unknown_plant_rules_are_reported() {
    let mut sc = scenario(vec![step(&[("Start", true)], &[("Motor", true)])]);
    sc.plant_rules = vec![
        conveyor_rule(r#"{"name": "broken", "when": " ", "set": "X"}"#),
        conveyor_rule(r#"{"when": "Ghost", "set": "AtEnd"}"#),
    ];
    let report = run_ok(&conveyor_project(), &sc);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("plant rule 'broken'")),
        "{:?}",
        report.warnings
    );
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("plant rule #1 watches tag 'Ghost'")));
}

#[test]
fn ld_simulator_can_be_driven_directly() {
    let p = ton_project("T#250ms");
    let PouBody::Ladder(rungs) = &p.pous[0].body else {
        unreachable!()
    };
    let mut sim = LdSimulator::new(rungs, BTreeMap::new(), BTreeMap::new());
    sim.set_input("Start", true);
    let mut fuel = FuelBudget::default();
    sim.scan(0, &mut fuel).unwrap();
    sim.scan(250, &mut fuel).unwrap();
    assert_eq!(sim.state().get("Lamp"), Some(&true));
    assert_eq!(sim.values().get("T1.ET"), Some(&250));
    assert_eq!((sim.time_ms(), sim.scan_count()), (250, 2));
    assert_eq!(sim.runtime_warnings().count(), 0);
    // The stateless helpers keep their pass-through behaviour.
    let mut state = BTreeMap::from([("Start".to_string(), true)]);
    eval_rung_bool(&rungs[0], &mut state, &mut fuel).unwrap();
    assert_eq!(state.get("Lamp"), Some(&true));
    assert!(!state.contains_key("T1.Q"));
}

// ---------------------------------------------------------------------------
// IronPLC compile + VM adapter
// ---------------------------------------------------------------------------

fn probe_with(cc: Option<&str>, vm: Option<&str>) -> IronPlcProbe {
    IronPlcProbe {
        available: cc.is_some(),
        compiler_path: cc.map(Into::into),
        compiler_version: None,
        vm_path: vm.map(Into::into),
        vm_version: None,
        detail: "test probe".into(),
    }
}

#[test]
fn run_st_reports_unavailable_without_compiler_or_vm() {
    for probe in [
        probe_with(None, None),
        probe_with(Some("/opt/ironplc/ironplcc"), None),
        probe_with(None, Some("/opt/ironplc/ironplcvm")),
    ] {
        let r = ironplc_vm::run_st_with_probe(
            "PROGRAM Main\nEND_PROGRAM\n",
            &IronPlcRunOptions::default(),
            probe,
        );
        assert!(!r.available);
        assert_eq!((r.compiled, r.ran), (None, None));
        assert!(r.verified_by.is_empty() && !r.vendor_ide_tested);
        assert!(r.compile.is_none() && r.run.is_none());
        assert!(r.variables.is_empty());
        assert!(
            r.detail.contains("nothing was compiled or run"),
            "{}",
            r.detail
        );
    }
}

#[test]
fn run_st_matches_real_probe() {
    let real = probe_ironplc();
    let r = run_st_with_ironplc("PROGRAM Main\nEND_PROGRAM\n", &IronPlcRunOptions::default());
    assert_eq!(r.available, real.available && real.vm_path.is_some());
    if !r.available {
        assert_eq!((r.compiled, r.ran), (None, None));
    }
}

#[test]
fn dump_vars_parser_reads_name_value_lines() {
    let vars =
        parse_dump_vars("Button: FALSE\nBuzzer: TRUE\n\nvar[3]: 42\nT: T#1s\ngarbage\n: x\n");
    assert_eq!(vars.len(), 4);
    assert_eq!(vars["Buzzer"], "TRUE");
    assert_eq!(vars["var[3]"], "42");
    assert_eq!(vars["T"], "T#1s");
}

#[cfg(unix)]
mod fake_toolchain {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    /// Stand-in executables that behave like the documented IronPLC CLI
    /// (`compile <src> --output <out>`, `run <file> --scans N --dump-vars <f>`).
    /// They exercise the real process plumbing; production code never uses them.
    /// All scripts are written once, before any of them is spawned.
    fn scripts() -> &'static PathBuf {
        static DIR: OnceLock<PathBuf> = OnceLock::new();
        DIR.get_or_init(|| {
            let dir = std::env::temp_dir()
                .join(format!("maiyulao-plc-fake-ironplc-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let write = |name: &str, body: &str| {
                let path = dir.join(name);
                fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            };
            write(
                "ironplcc",
                r#"[ "$1" = compile ] || exit 9
grep -q 'PROGRAM' "$2" || { echo "P0001: expected PROGRAM" >&2; exit 1; }
[ "$3" = --output ] || exit 8
cp "$2" "$4""#,
            );
            write("ironplcc-noout", "exit 0");
            write(
                "ironplcvm",
                r#"[ "$1" = run ] && [ "$3" = --scans ] && [ "$5" = --dump-vars ] || exit 7
printf 'Lamp: TRUE\nScans: %s\n' "$4" > "$6"
echo "ran $4 scans""#,
            );
            write(
                "ironplcvm-trap",
                r#"printf 'Lamp: FALSE\n' > "$6"
echo "V4001: divide by zero" >&2
exit 3"#,
            );
            write("ironplcvm-hang", "sleep 5");
            dir
        })
    }

    fn fake_probe(cc: &str, vm: &str) -> IronPlcProbe {
        let dir = scripts();
        probe_with(
            Some(&dir.join(cc).display().to_string()),
            Some(&dir.join(vm).display().to_string()),
        )
    }

    #[test]
    fn compile_and_run_report_real_process_output() {
        let opts = IronPlcRunOptions {
            scans: 3,
            ..IronPlcRunOptions::default()
        };
        let r = ironplc_vm::run_st_with_probe(
            "PROGRAM Main\nEND_PROGRAM\n",
            &opts,
            fake_probe("ironplcc", "ironplcvm"),
        );
        assert!(r.available);
        assert_eq!((r.compiled, r.ran), (Some(true), Some(true)), "{r:?}");
        assert_eq!(
            r.verified_by,
            vec!["ironplcc".to_string(), "ironplcvm".to_string()]
        );
        let run = r.run.as_ref().unwrap();
        assert_eq!(run.exit_code, Some(0));
        assert_eq!(run.stdout.trim(), "ran 3 scans");
        assert!(run.command.iter().any(|a| a == "--dump-vars"));
        assert_eq!(r.variables["Lamp"], "TRUE");
        assert_eq!(r.variables["Scans"], "3");
        assert_eq!(r.scans, 3);
    }

    #[test]
    fn compile_errors_stop_before_the_vm() {
        let r = ironplc_vm::run_st_with_probe(
            "FUNCTION_BLOCK Broken",
            &IronPlcRunOptions::default(),
            fake_probe("ironplcc", "ironplcvm"),
        );
        assert_eq!((r.compiled, r.ran), (Some(false), None));
        assert_eq!(r.verified_by, vec!["ironplcc".to_string()]);
        let compile = r.compile.unwrap();
        assert_eq!(compile.exit_code, Some(1));
        assert!(compile.stderr.contains("P0001"));
        assert!(r.detail.contains("exit code 1"), "{}", r.detail);

        let silent = ironplc_vm::run_st_with_probe(
            "PROGRAM Main\nEND_PROGRAM\n",
            &IronPlcRunOptions::default(),
            fake_probe("ironplcc-noout", "ironplcvm"),
        );
        assert_eq!((silent.compiled, silent.ran), (Some(false), None));
        assert!(
            silent.detail.contains("produced no container"),
            "{}",
            silent.detail
        );
    }

    #[test]
    fn vm_runtime_error_keeps_exit_code_and_dumped_vars() {
        let r = ironplc_vm::run_st_with_probe(
            "PROGRAM Main\nEND_PROGRAM\n",
            &IronPlcRunOptions::default(),
            fake_probe("ironplcc", "ironplcvm-trap"),
        );
        assert_eq!((r.compiled, r.ran), (Some(true), Some(false)));
        let run = r.run.unwrap();
        assert_eq!(run.exit_code, Some(3));
        assert!(run.stderr.contains("V4001"));
        assert_eq!(r.variables["Lamp"], "FALSE");
    }

    #[test]
    fn hanging_vm_is_killed_after_timeout_and_zero_scans_never_run() {
        let opts = IronPlcRunOptions {
            scans: 1,
            timeout_ms: 200,
        };
        let r = ironplc_vm::run_st_with_probe(
            "PROGRAM Main\nEND_PROGRAM\n",
            &opts,
            fake_probe("ironplcc", "ironplcvm-hang"),
        );
        let run = r.run.unwrap();
        assert!(run.timed_out);
        assert_eq!((run.exit_code, r.ran), (None, Some(false)));
        assert!(r.detail.contains("timed out"));

        let zero = ironplc_vm::run_st_with_probe(
            "PROGRAM Main\nEND_PROGRAM\n",
            &IronPlcRunOptions {
                scans: 0,
                ..IronPlcRunOptions::default()
            },
            fake_probe("ironplcc", "ironplcvm"),
        );
        assert!(zero.available);
        assert_eq!((zero.compiled, zero.ran), (None, None));
    }

    #[test]
    fn missing_executable_is_reported_not_faked() {
        let r = ironplc_vm::run_st_with_probe(
            "PROGRAM Main\nEND_PROGRAM\n",
            &IronPlcRunOptions::default(),
            probe_with(
                Some("/nonexistent/ironplcc"),
                Some("/nonexistent/ironplcvm"),
            ),
        );
        assert_eq!(r.compiled, Some(false));
        let compile = r.compile.unwrap();
        assert!(!compile.started);
        assert!(r.detail.contains("could not be started"), "{}", r.detail);
    }
}
