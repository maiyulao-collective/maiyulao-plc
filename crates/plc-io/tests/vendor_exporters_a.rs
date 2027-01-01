//! M14a vendor exporters (Siemens SimaticML + Rockwell L5X).
//!
//! Every same-dialect export must re-import (`load_project_ir`) to a project
//! whose frozen `semantic_fingerprint()` equals the source's, with every
//! `UnknownAttrBag` slot intact and a lossless, conserved ledger. Cross-dialect
//! exports must say so (`DIALECT_SEMANTICS_DIVERGENCE` + degraded items), output
//! is byte-identical across runs, metering is exact to the last step, and
//! `vendor_ide_tested` is never `true`.

use plc_io::{
    export_l5x, export_simaticml, load_project_ir, LoadOpts, LoadSource, VendorExport, VendorFormat,
};
use plc_ir::{
    freeze, DialectProfile, FieldValue, FreezeOpts, FuelBudget, LossyKind, PlcError, PlcErrorCode,
    PouBody, ProjIR, ProjTag, SourceFormat, Tag, VarScope,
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

macro_rules! crate_fixture {
    ($name:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/",
            $name
        ))
    };
}

const SCL: &str = repo_fixture!("sample_simatic.xml");
const LAD_V5: &str = repo_fixture!("simatic_lad_v5.xml");
const FB_RETAIN: &str = crate_fixture!("simatic_fb_retain.xml");
const MOTOR: &str = repo_fixture!("motor.L5X");
const PLANT: &str = crate_fixture!("vendor_plant.L5X");

/// SimaticML carries no project name: both loads use the same fallback.
const NAME: &str = "plant_project";

type Exporter = fn(&ProjIR, &mut FuelBudget) -> Result<VendorExport, PlcError>;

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

fn export(f: Exporter, ir: &ProjIR) -> VendorExport {
    match f(ir, &mut FuelBudget::default()) {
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
    assert!(
        !e.vendor_ide_tested,
        "vendor IDE validation must never be claimed"
    );
    let l = &e.ledger;
    assert!(l.is_conserved(), "ledger not conserved: {l:?}");
    assert_eq!(
        l.exact_preserved + l.unknown_bagged + l.degraded_or_dropped.len(),
        l.source_items_total
    );
    assert!(l.source_items_total > 0);
}

/// Same-dialect export → re-import → equal fingerprint, lossless ledger.
fn round_trip(
    text: &str,
    hint: &str,
    f: Exporter,
    format: VendorFormat,
) -> (ProjIR, VendorExport, ProjIR) {
    let ir = load(text, hint);
    assert_eq!(ir.dialect, format.native_dialect());
    let e = export(f, &ir);
    assert_eq!(e.format, format);
    assert_honest(&e);
    assert!(
        e.ledger.degraded_or_dropped.is_empty(),
        "{hint}: unexpected losses {:#?}",
        e.ledger.degraded_or_dropped
    );
    let back = load(&e.xml, format.file_name_hint());
    assert_eq!(
        fingerprint(&ir),
        fingerprint(&back),
        "{hint}: fingerprint changed"
    );
    (ir, e, back)
}

fn divergences(e: &VendorExport) -> usize {
    e.ledger
        .degraded_or_dropped
        .iter()
        .filter(|d| d.code == PlcErrorCode::DialectSemanticsDivergence)
        .count()
}

#[test]
fn simaticml_scl_fixtures_round_trip_with_equal_fingerprint() {
    for (text, hint) in [
        (SCL, "sample_simatic.xml"),
        (FB_RETAIN, "simatic_fb_retain.xml"),
    ] {
        let (ir, e, back) = round_trip(text, hint, export_simaticml, VendorFormat::SimaticMl);
        assert!(e.xml.contains("NetworkSource/StructuredText/v3"));
        for (a, b) in ir.pous.iter().zip(&back.pous) {
            assert_eq!(a.body, b.body, "{hint}: body of {}", a.name);
            assert_eq!(a.variables, b.variables, "{hint}: variables of {}", a.name);
        }
        assert_eq!(ir.global_tags, back.global_tags);
    }
}

#[test]
fn simaticml_lad_flgnet_v5_round_trips_rung_trees() {
    let (ir, e, back) = round_trip(
        LAD_V5,
        "simatic_lad_v5.xml",
        export_simaticml,
        VendorFormat::SimaticMl,
    );
    assert!(e.xml.contains("NetworkSource/FlgNet/v5"));
    assert!(
        e.xml.contains(r#"<Part Name="O""#),
        "parallel join needs an O part"
    );
    assert!(e.xml.contains(r#"SliceAccessModifier="x0""#));
    assert!(
        e.xml.contains(r#"<Part Name="TON" UId="26">"#),
        "rung ids stay UIds"
    );
    let (PouBody::Ladder(a), PouBody::Ladder(b)) = (&ir.pous[0].body, &back.pous[0].body) else {
        panic!("LAD block must stay a ladder");
    };
    assert_eq!(a.len(), 5);
    for (r, s) in a.iter().zip(b) {
        assert_eq!(
            (r.number, &r.comment, &r.root),
            (s.number, &s.comment, &s.root)
        );
    }
    // The SCL fixture's LAD OB (FlgNet v4 with a block call) also survives.
    let (_, e, _) = round_trip(
        SCL,
        "sample_simatic.xml",
        export_simaticml,
        VendorFormat::SimaticMl,
    );
    assert!(e
        .xml
        .contains(r#"<CallInfo Name="Motor_FC" BlockType="FC"/>"#));
}

#[test]
fn l5x_fixtures_round_trip_with_equal_fingerprint() {
    for (text, hint) in [(MOTOR, "motor.L5X"), (PLANT, "vendor_plant.L5X")] {
        let (ir, e, back) = round_trip(text, hint, export_l5x, VendorFormat::L5x);
        assert_eq!(ir.name, back.name);
        assert_eq!(ir.global_tags, back.global_tags, "{hint}: tags");
        for (a, b) in ir.pous.iter().zip(&back.pous) {
            assert_eq!((&a.name, a.kind, a.language), (&b.name, b.kind, b.language));
            assert_eq!(a.variables, b.variables);
        }
        assert!(e.xml.contains("<RLLContent>"));
    }
}

#[test]
fn unknown_attr_bags_are_written_back_verbatim() {
    let (ir, e, back) = round_trip(
        SCL,
        "sample_simatic.xml",
        export_simaticml,
        VendorFormat::SimaticMl,
    );
    assert!(ir.extensions.get("simaticml:Engineering").is_some());
    assert!(ir.extensions.get("simaticml:DocumentInfo").is_some());
    assert_eq!(ir.extensions, back.extensions);
    for (a, b) in ir.pous.iter().zip(&back.pous) {
        assert!(a.extensions.get("simaticml:Block").is_some());
        assert_eq!(a.extensions, b.extensions, "block slot of {}", a.name);
    }
    assert!(e.xml.contains("<MemoryLayout>Optimized</MemoryLayout>"));
    assert!(e.xml.contains("<Number>1</Number>"));
    assert!(e.xml.contains(r#"<SW.Blocks.OB ID="10">"#));

    let (ir, e, back) = round_trip(PLANT, "vendor_plant.L5X", export_l5x, VendorFormat::L5x);
    for key in [
        "l5x:RSLogix5000Content",
        "l5x:Controller",
        "l5x:Controller/DataTypes",
        "l5x:Controller/Modules",
        "l5x:Controller/Tasks",
    ] {
        assert!(ir.extensions.get(key).is_some(), "fixture lacks {key}");
    }
    assert_eq!(ir.extensions, back.extensions);
    for (a, b) in ir.global_tags.iter().zip(&back.global_tags) {
        assert!(a.extensions.get("l5x:Tag").is_some());
        assert_eq!(a.extensions, b.extensions, "tag slot of {}", a.name);
    }
    for (a, b) in ir.pous.iter().zip(&back.pous) {
        assert_eq!(
            a.extensions, b.extensions,
            "program / routine slots of {}",
            a.name
        );
    }
    let order = [
        "<DataTypes>",
        "<Modules>",
        "<Tags>",
        "<Programs>",
        "<Tasks>",
    ];
    let at: Vec<usize> = order.iter().filter_map(|t| e.xml.find(t)).collect();
    assert_eq!(at.len(), order.len());
    assert!(
        at.windows(2).all(|w| w[0] < w[1]),
        "controller sections out of order"
    );
    assert_eq!(e.ledger.unknown_bagged, 16);
}

#[test]
fn simaticml_remanence_maps_to_tri_state_retain() {
    let ir = load(FB_RETAIN, "simatic_fb_retain.xml");
    let retain = |ir: &ProjIR, name: &str| -> FieldValue<bool> {
        match ir.pous[0].variables.iter().find(|v| v.name == name) {
            Some(v) => v.retain.clone(),
            None => panic!("no variable {name}"),
        }
    };
    assert_eq!(retain(&ir, "TotalRuns"), FieldValue::Explicit(true));
    assert_eq!(retain(&ir, "LastFault"), FieldValue::Explicit(false));
    assert_eq!(retain(&ir, "Scratch"), FieldValue::Inherit);
    assert_eq!(retain(&ir, "Enable"), FieldValue::Inherit);
    let e = export(export_simaticml, &ir);
    assert!(e
        .xml
        .contains(r#"Name="TotalRuns" Datatype="DInt" Remanence="Retain""#));
    assert!(e.xml.contains(r#"Remanence="NonRetain""#));
    assert!(
        !e.xml.contains("SetInIDB"),
        "inherited retain must stay unwritten"
    );
    let back = load(&e.xml, "export.xml");
    for name in ["TotalRuns", "LastFault", "Scratch", "Enable"] {
        assert_eq!(retain(&ir, name), retain(&back, name), "{name}");
    }
    // Flipping a retain flag changes the fingerprint, so it is semantic.
    let mut flipped = ir.clone();
    flipped.pous[0].variables[1].retain = FieldValue::Explicit(false);
    assert_ne!(fingerprint(&ir), fingerprint(&flipped));
}

#[test]
fn cross_dialect_exports_record_divergence_and_losses() {
    let logix = load(PLANT, "vendor_plant.L5X");
    let e = export(export_simaticml, &logix);
    assert_honest(&e);
    let dims = DialectProfile::RockwellLogix
        .divergences(DialectProfile::SiemensS7)
        .len();
    assert!(dims > 0);
    assert_eq!(divergences(&e), dims);
    assert_eq!(
        e.ledger.unknown_bagged, 0,
        "L5X slots cannot live in SimaticML"
    );
    assert!(e
        .ledger
        .degraded_or_dropped
        .iter()
        .any(|d| d.kind == LossyKind::Dropped && d.path == "project/bag:l5x:Controller/Tasks"));

    let s7 = load(SCL, "sample_simatic.xml");
    let e = export(export_l5x, &s7);
    assert_honest(&e);
    assert_eq!(
        divergences(&e),
        DialectProfile::SiemensS7
            .divergences(DialectProfile::RockwellLogix)
            .len()
    );
    let coerced = |path: &str, field: &str| {
        e.ledger.degraded_or_dropped.iter().any(|d| {
            d.kind == LossyKind::CoercedWithWarning && d.path == path && d.reason.contains(field)
        })
    };
    assert!(
        coerced("pou:Motor_FC", "kind"),
        "an FC is not a Logix routine"
    );
    assert!(
        coerced("global:Start_PB", "address"),
        "L5X tags carry no %I address"
    );

    // Same format, foreign dialect: still honest about the re-interpretation.
    let mut iec = s7.clone();
    iec.dialect = DialectProfile::IecStrict;
    let e = export(export_simaticml, &iec);
    assert_eq!(
        divergences(&e),
        DialectProfile::IecStrict
            .divergences(DialectProfile::SiemensS7)
            .len()
    );
    assert!(divergences(&e) > 0);
}

#[test]
fn unsupported_bodies_are_reported_not_hidden() {
    let mut ir = load(SCL, "sample_simatic.xml");
    ir.pous[0].body = PouBody::InstructionList("LD Start\nST Run".to_string());
    let e = export(export_simaticml, &ir);
    assert_honest(&e);
    assert!(e
        .ledger
        .degraded_or_dropped
        .iter()
        .any(|d| d.path == "pou:Motor_FC"
            && d.kind == LossyKind::CoercedWithWarning
            && d.reason.contains("body")));
    let e = export(export_l5x, &ir);
    assert!(e
        .ledger
        .degraded_or_dropped
        .iter()
        .any(|d| d.path == "pou:Motor_FC" && d.kind == LossyKind::Dropped));
}

#[test]
fn repeat_exports_are_byte_identical_and_reach_a_fixpoint() {
    let cases: [(&str, &str, Exporter, VendorFormat); 4] = [
        (
            SCL,
            "sample_simatic.xml",
            export_simaticml,
            VendorFormat::SimaticMl,
        ),
        (
            LAD_V5,
            "simatic_lad_v5.xml",
            export_simaticml,
            VendorFormat::SimaticMl,
        ),
        (MOTOR, "motor.L5X", export_l5x, VendorFormat::L5x),
        (PLANT, "vendor_plant.L5X", export_l5x, VendorFormat::L5x),
    ];
    for (text, hint, f, format) in cases {
        let ir = load(text, hint);
        let first = export(f, &ir);
        assert_eq!(first, export(f, &ir), "{hint}: repeat export differs");
        let back = load(&first.xml, format.file_name_hint());
        assert_eq!(first.xml, export(f, &back).xml, "{hint}: no fixpoint");
    }
    // Cross-dialect output is deterministic as well.
    let ir = load(PLANT, "vendor_plant.L5X");
    assert_eq!(export(export_simaticml, &ir), export(export_simaticml, &ir));
}

#[test]
fn fuel_budget_boundary_is_exact() {
    let cases: [(&str, &str, Exporter); 2] = [
        (LAD_V5, "simatic_lad_v5.xml", export_simaticml),
        (PLANT, "vendor_plant.L5X", export_l5x),
    ];
    for (text, hint, f) in cases {
        let ir = load(text, hint);
        let full = FuelBudget::default();
        let mut probe = full.clone();
        let reference = match f(&ir, &mut probe) {
            Ok(e) => e,
            Err(e) => panic!("{hint}: {e}"),
        };
        let steps = full.remaining_steps - probe.remaining_steps;
        let bytes = full.max_bytes - probe.max_bytes;
        assert!(steps > 0 && bytes >= reference.xml.len());

        let mut exact = FuelBudget::new(steps, full.max_depth, bytes);
        assert_eq!(
            f(&ir, &mut exact).ok().as_ref(),
            Some(&reference),
            "{hint}: exact budget"
        );
        assert_eq!(exact.remaining_steps, 0);

        for mut short in [
            FuelBudget::new(steps - 1, full.max_depth, bytes),
            FuelBudget::new(steps, full.max_depth, bytes - 1),
            FuelBudget::new(steps, 1, bytes),
        ] {
            match f(&ir, &mut short) {
                Err(e) => assert!(e.is(PlcErrorCode::BudgetExceeded), "{hint}: {e}"),
                Ok(_) => panic!("{hint}: {short:?} must be exceeded"),
            }
        }
    }
}

#[test]
fn l5x_cdata_is_split_and_empty_elements_are_expanded() {
    let (_, e, back) = round_trip(PLANT, "vendor_plant.L5X", export_l5x, VendorFormat::L5x);
    assert!(e.xml.contains("guard ]]]]><![CDATA[> marker"));
    assert!(
        !e.xml.contains("/>"),
        "L5X output must not self-close elements"
    );
    let Some(PouBody::StructuredText(src)) = back
        .pous
        .iter()
        .find(|p| p.name == "MainProgram.Calc")
        .map(|p| &p.body)
    else {
        panic!("ST routine missing");
    };
    assert!(src.contains("(* guard ]]> marker *)"));

    // 200 childless tags: self-closing output would exceed the pinned
    // validator's nesting limit (100) on re-import.
    let mut ir = ProjIR::new("Big", SourceFormat::L5x, DialectProfile::RockwellLogix);
    for i in 0..200 {
        ir.global_tags.push(ProjTag::from_tag(&Tag {
            name: format!("B{i}"),
            data_type: "BOOL".to_string(),
            scope: VarScope::Global,
            address: None,
            initial_value: None,
            comment: None,
        }));
    }
    let e = export(export_l5x, &ir);
    assert_honest(&e);
    assert!(e.ledger.degraded_or_dropped.is_empty());
    assert_eq!(e.ledger.exact_preserved, 200);
    assert_eq!(load(&e.xml, "big.L5X").global_tags, ir.global_tags);
}
