//! Rockwell `ONS` one-shot (Issue #46): `ONS(bit)` samples the
//! rung-condition-in and writes `bit` itself, so the importer must not turn it
//! into a rising-edge contact on `bit`, and the L5X exporter must not write an
//! IEC edge contact `XICP(X)` back as `ONS(X)`.

use plc_io::{export_l5x, import_l5x_xml, load_project_ir, LoadOpts, LoadSource};
use plc_ir::{
    ContactKind, FuelBudget, LdNode, LossyKind, PinBinding, PouBody, ProjIR, LOGIX_ONS_BLOCK,
    LOGIX_ONS_STORAGE_PIN,
};

fn l5x(rung: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<RSLogix5000Content SchemaRevision="1.0" SoftwareRevision="32.00" TargetName="OnsDemo" TargetType="Controller">
  <Controller Name="OnsDemo">
    <Tags>
      <Tag Name="Start_PB" DataType="BOOL"/>
      <Tag Name="Start_ONS" DataType="BOOL"/>
      <Tag Name="Pulse" DataType="BOOL"/>
    </Tags>
    <Programs>
      <Program Name="MainProgram">
        <Routines>
          <Routine Name="MainRoutine" Type="RLL">
            <RLLContent>
              <Rung Number="0">
                <Comment><![CDATA[one-shot start pulse]]></Comment>
                <Text><![CDATA[{rung}]]></Text>
              </Rung>
            </RLLContent>
          </Routine>
        </Routines>
      </Program>
    </Programs>
  </Controller>
</RSLogix5000Content>
"#
    )
}

const ONS_RUNG: &str = "XIC(Start_PB)ONS(Start_ONS)OTE(Pulse);";

fn rung_items(body: &PouBody) -> &[LdNode] {
    match body {
        PouBody::Ladder(rungs) => match &rungs[0].root {
            LdNode::Series { items } => items,
            other => panic!("expected a series rung, got {other:?}"),
        },
        other => panic!("expected ladder, got {other:?}"),
    }
}

fn load(xml: &str) -> ProjIR {
    match load_project_ir(
        LoadSource::named(xml.as_bytes(), "ons.L5X"),
        &LoadOpts::default(),
    ) {
        Ok(ir) => ir,
        Err(e) => panic!("load: {e}"),
    }
}

#[test]
fn ons_imports_as_a_rung_in_one_shot_not_an_edge_contact_on_its_storage_bit() {
    let p = match import_l5x_xml(&l5x(ONS_RUNG), "ons") {
        Ok(p) => p,
        Err(e) => panic!("import: {e}"),
    };
    let items = rung_items(&p.pous[0].body);
    assert_eq!(items.len(), 3);
    assert_eq!(
        items[1],
        LdNode::Block {
            id: "n1".into(),
            name: LOGIX_ONS_BLOCK.into(),
            instance: None,
            inputs: vec![PinBinding {
                pin: LOGIX_ONS_STORAGE_PIN.into(),
                operand: "Start_ONS".into(),
            }],
            outputs: Vec::new(),
        }
    );
    assert!(!items.iter().any(|n| matches!(
        n,
        LdNode::Contact {
            contact_kind: ContactKind::RisingEdge,
            ..
        }
    )));
    assert!(
        !p.warnings.iter().any(|w| w.code.contains("ONS")),
        "{:?}",
        p.warnings
    );
}

#[test]
fn ons_without_storage_bit_is_reported() {
    let p = match import_l5x_xml(&l5x("XIC(Start_PB)ONS(?)OTE(Pulse);"), "ons") {
        Ok(p) => p,
        Err(e) => panic!("import: {e}"),
    };
    assert!(matches!(
        &rung_items(&p.pous[0].body)[1],
        LdNode::Block { name, inputs, .. } if name == LOGIX_ONS_BLOCK && inputs.is_empty()
    ));
    assert!(
        p.warnings
            .iter()
            .any(|w| w.code == "L5X_ONS_STORAGE_MISSING" && w.path.contains("MainRoutine")),
        "{:?}",
        p.warnings
    );
}

#[test]
fn ons_round_trips_through_l5x_export_exactly() {
    let ir = load(&l5x(ONS_RUNG));
    let e = match export_l5x(&ir, &mut FuelBudget::default()) {
        Ok(e) => e,
        Err(e) => panic!("export: {e}"),
    };
    assert!(e.xml.contains(ONS_RUNG), "{}", e.xml);
    assert!(
        e.ledger.degraded_or_dropped.is_empty(),
        "{:?}",
        e.ledger.degraded_or_dropped
    );
}

#[test]
fn iec_edge_contact_is_not_exported_as_ons_of_its_operand() {
    let mut ir = load(&l5x("XIC(Start_PB)OTE(Pulse);"));
    if let PouBody::Ladder(rungs) = &mut ir.pous[0].body {
        rungs[0].root = LdNode::Series {
            items: vec![
                LdNode::Contact {
                    id: "n0".into(),
                    operand: "Start_PB".into(),
                    contact_kind: ContactKind::RisingEdge,
                },
                LdNode::Coil {
                    id: "n1".into(),
                    operand: "Pulse".into(),
                    coil_kind: plc_ir::CoilKind::Normal,
                },
            ],
        };
    }
    let e = match export_l5x(&ir, &mut FuelBudget::default()) {
        Ok(e) => e,
        Err(e) => panic!("export: {e}"),
    };
    assert!(!e.xml.contains("ONS("), "{}", e.xml);
    assert!(e.xml.contains("XIC(Start_PB)OTE(Pulse);"), "{}", e.xml);
    assert!(
        e.ledger.degraded_or_dropped.iter().any(|d| {
            d.kind == LossyKind::CoercedWithWarning
                && d.path == "pou:MainProgram.MainRoutine"
                && d.reason.contains("edge contact")
        }),
        "{:?}",
        e.ledger.degraded_or_dropped
    );
}
