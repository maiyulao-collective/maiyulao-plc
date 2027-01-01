//! M14b vendor exporter (Beckhoff TwinCAT 3 `TcPlcObject` XML).
//!
//! Same-dialect exports of the TwinCAT fixtures must re-import
//! (`load_project_ir`) to a project whose frozen `semantic_fingerprint()`
//! equals the source's, with every `UnknownAttrBag` slot (`TcPlcObject`
//! version, POU / GVL / DUT ids, `LineIds`) intact and a lossless, conserved
//! ledger. Lowered or foreign content must say so in the ledger, output is
//! byte-identical across runs, metering is exact to the last step, and
//! `vendor_ide_tested` is never `true`.

use plc_io::{export_twincat, load_project_ir, LoadOpts, LoadSource, VendorExport, VendorFormat};
use plc_ir::{
    freeze, CoilKind, ContactKind, DialectProfile, FieldValue, FreezeOpts, FuelBudget, LdNode,
    LossyKind, PlcErrorCode, PouBody, PouKind, PouLanguage, ProjIR, ProjPou, ProjTag, Rung,
    SourceFormat, Tag, VarScope,
};

macro_rules! repo_fixture {
    ($name:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/",
            $name
        ))
    };
}

const POU: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/twincat_pump.TcPOU"
));
const GVL: &str = repo_fixture!("sample.TcGVL");
const DUT: &str = repo_fixture!("sample.TcDUT");
const MOTOR: &str = repo_fixture!("motor.L5X");
const SCL: &str = repo_fixture!("sample_simatic.xml");

/// TwinCAT files carry no project name: both loads use the same fallback.
const NAME: &str = "plant_project";
const HINT: &str = "export.TcPOU";

fn opts() -> LoadOpts {
    LoadOpts {
        fallback_name: Some(NAME.to_string()),
        ..LoadOpts::default()
    }
}

fn load(text: &str, hint: &str) -> ProjIR {
    match load_project_ir(LoadSource::named(text.as_bytes(), hint), &opts()) {
        Ok(ir) => ir,
        Err(e) => panic!("load {hint}: {e}"),
    }
}

fn export(ir: &ProjIR) -> VendorExport {
    match export_twincat(ir, &mut FuelBudget::default()) {
        Ok(e) => e,
        Err(e) => panic!("export {}: {e}", ir.name),
    }
}

fn fingerprint(ir: &ProjIR) -> [u8; 32] {
    match freeze(ir, &FreezeOpts::default(), &mut FuelBudget::default()) {
        Ok(sem) => sem.semantic_fingerprint(),
        Err(e) => panic!("freeze {}: {e}", ir.name),
    }
}

fn assert_honest(e: &VendorExport) {
    assert_eq!(e.format, VendorFormat::TwinCat);
    assert!(
        !e.vendor_ide_tested,
        "TwinCAT XAE validation must never be claimed"
    );
    let l = &e.ledger;
    assert!(l.is_conserved(), "ledger not conserved: {l:?}");
    assert_eq!(
        l.exact_preserved + l.unknown_bagged + l.degraded_or_dropped.len(),
        l.source_items_total
    );
    assert!(l.source_items_total > 0);
}

fn coerced(e: &VendorExport, path: &str, needle: &str) -> bool {
    e.ledger.degraded_or_dropped.iter().any(|d| {
        d.kind == LossyKind::CoercedWithWarning && d.path == path && d.reason.contains(needle)
    })
}

/// Same-dialect export → re-import → equal fingerprint, lossless ledger.
fn round_trip(text: &str, hint: &str) -> (ProjIR, VendorExport, ProjIR) {
    let ir = load(text, hint);
    assert_eq!(ir.dialect, DialectProfile::TwinCat3);
    let e = export(&ir);
    assert_honest(&e);
    assert!(
        e.ledger.degraded_or_dropped.is_empty(),
        "{hint}: unexpected losses {:#?}",
        e.ledger.degraded_or_dropped
    );
    let back = load(&e.xml, HINT);
    assert_eq!(back.source_format, SourceFormat::TwincatXml);
    assert_eq!(
        fingerprint(&ir),
        fingerprint(&back),
        "{hint}: fingerprint changed"
    );
    (ir, e, back)
}

fn bool_tag(name: &str, scope: VarScope) -> ProjTag {
    ProjTag::from_tag(&Tag {
        name: name.to_string(),
        data_type: "BOOL".to_string(),
        scope,
        address: None,
        initial_value: None,
        comment: None,
    })
}

fn contact(operand: &str, contact_kind: ContactKind) -> LdNode {
    LdNode::Contact {
        id: format!("c_{operand}"),
        operand: operand.to_string(),
        contact_kind,
    }
}

/// `bMotor := (bStart OR bMotor) AND NOT bStop;` plus an edge-triggered set coil.
fn ladder_project() -> ProjIR {
    let mut ir = ProjIR::new(NAME, SourceFormat::IrJson, DialectProfile::TwinCat3);
    let rungs = vec![
        Rung {
            number: 0,
            comment: Some("seal-in *) start".to_string()),
            root: LdNode::Series {
                items: vec![
                    LdNode::Parallel {
                        branches: vec![
                            contact("bStart", ContactKind::Normal),
                            contact("bMotor", ContactKind::Normal),
                        ],
                    },
                    contact("bStop", ContactKind::Negated),
                    LdNode::Coil {
                        id: "q".to_string(),
                        operand: "bMotor".to_string(),
                        coil_kind: CoilKind::Normal,
                    },
                ],
            },
            raw_text: None,
        },
        Rung {
            number: 1,
            comment: None,
            root: LdNode::Series {
                items: vec![
                    contact("bFault", ContactKind::RisingEdge),
                    LdNode::Coil {
                        id: "s".to_string(),
                        operand: "bLatched".to_string(),
                        coil_kind: CoilKind::Set,
                    },
                ],
            },
            raw_text: None,
        },
    ];
    ir.pous.push(ProjPou {
        name: "MAIN".to_string(),
        kind: PouKind::Program,
        language: PouLanguage::Ld,
        revision: 0,
        return_type: FieldValue::Inherit,
        variables: ["bStart", "bStop", "bMotor", "bFault", "bLatched"]
            .iter()
            .map(|n| bool_tag(n, VarScope::Local))
            .collect(),
        body: PouBody::Ladder(rungs),
        span: None,
        extensions: Default::default(),
    });
    ir
}

#[test]
fn twincat_fixtures_round_trip_with_equal_fingerprint() {
    let (ir, e, back) = round_trip(POU, "twincat_pump.TcPOU");
    assert_eq!(ir.pous.len(), 1);
    let (a, b) = (&ir.pous[0], &back.pous[0]);
    assert_eq!((&a.name, a.kind, a.language), (&b.name, b.kind, b.language));
    assert_eq!(
        a.body, b.body,
        "declaration + ST body must come back verbatim"
    );
    assert_eq!(a.variables, b.variables);
    assert_eq!(a.variables.len(), 6);
    // Pragmas, comments and layout of the declaration stay untouched.
    assert!(e.xml.contains("{attribute 'hide_all_locals'}"));
    assert!(e.xml.contains("(* scan counter *)"));
    // `]]>` inside the ST is split across CDATA sections and restored.
    assert!(e.xml.contains("guard ]]]]><![CDATA[> marker"));
    let PouBody::StructuredText(src) = &b.body else {
        panic!("TwinCAT POU must stay ST");
    };
    assert!(src.contains("(* guard ]]> marker *)"));

    let (ir, e, back) = round_trip(GVL, "sample.TcGVL");
    assert_eq!(ir.global_tags, back.global_tags);
    assert_eq!(ir.global_tags.len(), 8);
    assert!(e.xml.contains("VAR_GLOBAL CONSTANT"));
    assert!(e
        .xml
        .contains("bStartPB AT %IX0.0 : BOOL; // start push button"));
    assert!(e.xml.contains("sLineName : STRING(20) := 'Line;1';"));

    let (ir, e, back) = round_trip(DUT, "sample.TcDUT");
    assert_eq!(ir.data_types, back.data_types);
    assert_eq!(ir.data_types.len(), 1);
    assert!(e.xml.contains("END_STRUCT\nEND_TYPE"));
}

#[test]
fn twincat_enum_alias_extends_and_function_round_trip() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<TcPlcObject Version="1.1.0.1" ProductVersion="3.1.4026.5">
  <DUT Name="E_State" Id="{00000000-0000-0000-0000-000000000001}">
    <Declaration><![CDATA[TYPE E_State :
(
    Idle := 0,
    Run,
    Fault := 9
) UDINT;
END_TYPE]]></Declaration>
  </DUT>
  <DUT Name="T_Buf" Id="{00000000-0000-0000-0000-000000000002}">
    <Declaration><![CDATA[TYPE T_Buf : ARRAY[0..15] OF BYTE; END_TYPE]]></Declaration>
  </DUT>
  <DUT Name="ST_Ext" Id="{00000000-0000-0000-0000-000000000003}">
    <Declaration><![CDATA[TYPE ST_Ext EXTENDS ST_Base :
STRUCT
    nExtra : INT;
END_STRUCT
END_TYPE]]></Declaration>
  </DUT>
  <POU Name="F_Scale" Id="{00000000-0000-0000-0000-000000000004}" SpecialFunc="None">
    <Declaration><![CDATA[FUNCTION F_Scale : REAL
VAR_INPUT
    nRaw : INT;
END_VAR]]></Declaration>
    <Implementation>
      <ST><![CDATA[F_Scale := INT_TO_REAL(nRaw) / 10.0;]]></ST>
    </Implementation>
  </POU>
</TcPlcObject>"#;
    let (ir, e, back) = round_trip(xml, "mixed.TcPOU");
    assert_eq!(ir.data_types, back.data_types);
    assert_eq!(ir.data_types.len(), 3);
    assert_eq!(ir.pous[0].return_type, FieldValue::Explicit("REAL".into()));
    assert_eq!(ir.pous[0].body, back.pous[0].body);
    assert!(e.xml.contains(") UDINT;"));
    assert!(e.xml.contains("TYPE ST_Ext EXTENDS ST_Base :"));
    assert_eq!(ir.extensions, back.extensions);
}

#[test]
fn unknown_attr_bags_and_line_ids_are_written_back_verbatim() {
    let (ir, e, back) = round_trip(POU, "twincat_pump.TcPOU");
    let Some(root) = ir.extensions.get("twincat:TcPlcObject") else {
        panic!("fixture lacks the TcPlcObject slot");
    };
    assert_eq!(
        root.attrs.get("ProductVersion").map(String::as_str),
        Some("3.1.4024.12")
    );
    assert_eq!(ir.extensions, back.extensions);
    let pou = &ir.pous[0];
    for key in ["twincat:POU", "twincat:LineIds", "twincat:LineIds#2"] {
        assert!(pou.extensions.get(key).is_some(), "fixture lacks {key}");
    }
    assert_eq!(pou.extensions, back.pous[0].extensions);
    assert!(e
        .xml
        .contains(r#"<TcPlcObject ProductVersion="3.1.4024.12" Version="1.1.0.1">"#));
    assert!(e.xml.contains(
        r#"<POU Name="FB_Pump" Id="{8c1b2f3e-4d5a-4b6c-9d7e-0f1a2b3c4d5e}" SpecialFunc="None">"#
    ));
    assert!(e.xml.contains(r#"<LineId Count="2" Id="5"/>"#));
    let (first, second) = (
        e.xml.find(r#"<LineIds Name="FB_Pump">"#),
        e.xml.find(r#"<LineIds Name="FB_Pump.Reset">"#),
    );
    assert!(matches!((first, second), (Some(a), Some(b)) if a < b));
    // Project slot + POU attributes + 2 LineIds.
    assert_eq!(e.ledger.unknown_bagged, 4);

    for (text, hint, key) in [
        (GVL, "sample.TcGVL", "twincat:GVL:GVL_IO"),
        (DUT, "sample.TcDUT", "twincat:DUT:ST_Motor"),
    ] {
        let (ir, e, back) = round_trip(text, hint);
        assert!(ir.extensions.get(key).is_some(), "{hint} lacks {key}");
        assert_eq!(ir.extensions, back.extensions, "{hint}");
        assert_eq!(e.ledger.unknown_bagged, 2, "{hint}: root + object id");
    }
}

#[test]
fn edited_variables_regenerate_the_declaration_honestly() {
    let mut ir = load(POU, "twincat_pump.TcPOU");
    ir.pous[0]
        .variables
        .push(bool_tag("bAlarm", VarScope::Output));
    let e = export(&ir);
    assert_honest(&e);
    assert!(e.xml.contains("FUNCTION_BLOCK FB_Pump\nVAR_INPUT"));
    assert!(
        !e.xml.contains("hide_all_locals"),
        "stale declaration reused"
    );
    let back = load(&e.xml, HINT);
    assert_eq!(ir.pous[0].variables, back.pous[0].variables);
    assert!(coerced(&e, "pou:FB_Pump", "body"));
    assert_eq!(e.ledger.degraded_or_dropped.len(), 1);

    // A retain flag the TwinCAT importer cannot read back is coerced, not hidden.
    let mut ir = load(GVL, "sample.TcGVL");
    ir.global_tags[2].retain = FieldValue::Explicit(true);
    let e = export(&ir);
    assert_honest(&e);
    assert!(e.xml.contains("VAR_GLOBAL RETAIN\n    nSpeedSet"));
    assert!(coerced(&e, "global:nSpeedSet", "retain"));
}

#[test]
fn ladder_is_lowered_to_st_and_reported() {
    let ir = ladder_project();
    let e = export(&ir);
    assert_honest(&e);
    assert!(e
        .xml
        .contains("bMotor := (bStart OR bMotor) AND NOT bStop;"));
    assert!(e.xml.contains("(* seal-in * ) start *)"));
    assert!(e.xml.contains("UNSUPPORTED: rising edge contact on bFault"));
    assert!(e
        .xml
        .contains("IF bFault THEN\n    bLatched := TRUE;\nEND_IF"));
    assert!(coerced(&e, "pou:MAIN", "language"));
    assert!(coerced(&e, "pou:MAIN", "LD rungs lowered to ST"));
    assert!(coerced(&e, "pou:MAIN", "1 edge contact(s)"));
    let back = load(&e.xml, HINT);
    assert_eq!(back.pous[0].language, PouLanguage::St);
    assert_eq!(ir.pous[0].variables, back.pous[0].variables);
}

#[test]
fn unsupported_bodies_are_reported_not_hidden() {
    let mut ir = load(POU, "twincat_pump.TcPOU");
    for (body, what) in [
        (
            PouBody::InstructionList("LD bEnable\nST bRunning".into()),
            "IL",
        ),
        (PouBody::Sfc(Default::default()), "SFC"),
        (PouBody::Fbd(Default::default()), "FBD"),
        (PouBody::Empty, "empty body"),
    ] {
        ir.pous[0].body = body;
        let e = export(&ir);
        assert_honest(&e);
        assert!(coerced(&e, "pou:FB_Pump", "body"), "{what}");
        assert!(coerced(&e, "pou:FB_Pump", what), "{what}: note missing");
        // Ids and LineIds still travel.
        assert!(e.xml.contains(r#"<LineIds Name="FB_Pump">"#));
    }
}

#[test]
fn cross_dialect_exports_record_divergence_and_losses() {
    let logix = load(MOTOR, "motor.L5X");
    let e = export(&logix);
    assert_honest(&e);
    let dims = DialectProfile::RockwellLogix
        .divergences(DialectProfile::TwinCat3)
        .len();
    assert!(dims > 0);
    let divergences = e
        .ledger
        .degraded_or_dropped
        .iter()
        .filter(|d| d.code == PlcErrorCode::DialectSemanticsDivergence)
        .count();
    assert_eq!(divergences, dims);
    assert_eq!(
        e.ledger.unknown_bagged, 0,
        "L5X slots cannot live in TwinCAT"
    );
    assert!(e
        .ledger
        .degraded_or_dropped
        .iter()
        .any(|d| d.kind == LossyKind::Dropped && d.path.starts_with("project/bag:l5x:")));
    let ld = logix
        .pous
        .iter()
        .find(|p| matches!(p.body, PouBody::Ladder(_)))
        .map(|p| format!("pou:{}", p.name));
    let Some(ld) = ld else {
        panic!("motor.L5X has an RLL routine");
    };
    assert!(coerced(&e, &ld, "LD rungs lowered to ST"));
    // `Program.Routine` is no IEC identifier: renamed, and the ledger says so.
    assert!(coerced(&e, &ld, "name"));
    assert!(coerced(&e, &ld, "is not an IEC identifier"));
    assert!(e.xml.contains(r#"<POU Name="MainProgram_MainRoutine">"#));

    let s7 = load(SCL, "sample_simatic.xml");
    let e = export(&s7);
    assert_honest(&e);
    assert!(e.ledger.degraded_or_dropped.iter().any(|d| {
        d.code == PlcErrorCode::DialectSemanticsDivergence && d.path.starts_with("dialect/")
    }));

    // Same format, foreign dialect: still honest about the re-interpretation.
    let mut iec = load(POU, "twincat_pump.TcPOU");
    iec.dialect = DialectProfile::IecStrict;
    let e = export(&iec);
    assert_honest(&e);
    let dims = DialectProfile::IecStrict
        .divergences(DialectProfile::TwinCat3)
        .len();
    assert_eq!(
        e.ledger
            .degraded_or_dropped
            .iter()
            .filter(|d| d.code == PlcErrorCode::DialectSemanticsDivergence)
            .count(),
        dims
    );
}

#[test]
fn repeat_exports_are_byte_identical_and_reach_a_fixpoint() {
    for (text, hint) in [
        (POU, "twincat_pump.TcPOU"),
        (GVL, "sample.TcGVL"),
        (DUT, "sample.TcDUT"),
    ] {
        let ir = load(text, hint);
        let first = export(&ir);
        assert_eq!(first, export(&ir), "{hint}: repeat export differs");
        let back = load(&first.xml, HINT);
        assert_eq!(first.xml, export(&back).xml, "{hint}: no fixpoint");
    }
    let ir = ladder_project();
    assert_eq!(export(&ir), export(&ir));
    let ir = load(MOTOR, "motor.L5X");
    assert_eq!(export(&ir), export(&ir));
}

#[test]
fn fuel_budget_boundary_is_exact() {
    let pump = load(POU, "twincat_pump.TcPOU");
    for (ir, hint) in [(pump, "pump"), (ladder_project(), "ladder")] {
        let full = FuelBudget::default();
        let mut probe = full.clone();
        let reference = match export_twincat(&ir, &mut probe) {
            Ok(e) => e,
            Err(e) => panic!("{hint}: {e}"),
        };
        let steps = full.remaining_steps - probe.remaining_steps;
        let bytes = full.max_bytes - probe.max_bytes;
        assert!(steps > 0 && bytes >= reference.xml.len());

        let mut exact = FuelBudget::new(steps, full.max_depth, bytes);
        assert_eq!(
            export_twincat(&ir, &mut exact).ok().as_ref(),
            Some(&reference),
            "{hint}: exact budget"
        );
        assert_eq!(exact.remaining_steps, 0);

        for mut short in [
            FuelBudget::new(steps - 1, full.max_depth, bytes),
            FuelBudget::new(steps, full.max_depth, bytes - 1),
            FuelBudget::new(steps, 1, bytes),
        ] {
            match export_twincat(&ir, &mut short) {
                Err(e) => assert!(e.is(PlcErrorCode::BudgetExceeded), "{hint}: {e}"),
                Ok(_) => panic!("{hint}: {short:?} must be exceeded"),
            }
        }
    }
}

#[test]
fn xml_invalid_characters_are_scrubbed_and_counted() {
    let mut ir = load(POU, "twincat_pump.TcPOU");
    ir.pous[0].variables[0].comment = FieldValue::Explicit("bad\u{1}char".into());
    let e = export(&ir);
    assert_honest(&e);
    assert!(coerced(&e, "project", "U+FFFD"));
    assert!(!e.xml.contains('\u{1}'));
}
