//! PLCopen `retain` / `persistent` / `nonretain` var lists survive
//! `PLCopen → ProjIR → PLCopen → ProjIR` (Issue #54): the legacy `Project` has
//! no retain field, so the exporter reads the flags from `ProjExtras`.

use plc_io::{
    export_plcopen_xml_with_extras, export_plcopen_xml_with_warnings, load_project_ir, LoadOpts,
    LoadSource,
};
use plc_ir::{FieldValue, ProjIR};

const XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<project xmlns="http://www.plcopen.org/xml/tc6_0201" xmlns:xhtml="http://www.w3.org/1999/xhtml">
  <fileHeader companyName="x" productName="x" productVersion="1" creationDateTime="2027-01-01T00:00:00"/>
  <contentHeader name="RetainDemo"/>
  <types><dataTypes/><pous>
    <pou name="Totalizer" pouType="program">
      <interface>
        <inputVars retain="true">
          <variable name="Preset"><type><DINT/></type></variable>
        </inputVars>
        <localVars retain="true">
          <variable name="Total"><type><DINT/></type><initialValue><simpleValue value="0"/></initialValue></variable>
        </localVars>
        <localVars persistent="true">
          <variable name="Shifts"><type><INT/></type></variable>
        </localVars>
        <localVars>
          <variable name="Pulse"><type><DINT/></type></variable>
        </localVars>
        <localVars nonretain="true">
          <variable name="Scratch"><type><BOOL/></type></variable>
        </localVars>
      </interface>
      <body><ST><xhtml:p>Total := Total + Pulse + Preset;</xhtml:p></ST></body>
    </pou>
    <pou name="Twice" pouType="function">
      <interface>
        <returnType><INT/></returnType>
        <localVars retain="true">
          <variable name="Acc"><type><INT/></type></variable>
        </localVars>
      </interface>
      <body><ST><xhtml:p>Twice := Acc;</xhtml:p></ST></body>
    </pou>
  </pous></types>
  <instances><configurations><configuration name="Config">
    <globalVars retain="true">
      <variable name="BatchNo"><type><DINT/></type></variable>
    </globalVars>
    <globalVars>
      <variable name="Running"><type><BOOL/></type></variable>
    </globalVars>
  </configuration></configurations></instances>
</project>
"#;

fn load(xml: &str) -> ProjIR {
    load_project_ir(
        LoadSource::named(xml.as_bytes(), "retain.xml"),
        &LoadOpts::default(),
    )
    .expect("load PLCopen")
}

/// `scope/name → retain`, sorted, so a reordered interface still compares equal.
fn flags(ir: &ProjIR) -> Vec<(String, FieldValue<bool>)> {
    let mut out: Vec<(String, FieldValue<bool>)> = ir
        .global_tags
        .iter()
        .map(|t| (format!("global/{}", t.name), t.retain.clone()))
        .chain(ir.pous.iter().flat_map(|p| {
            p.variables
                .iter()
                .map(move |v| (format!("{}/{}", p.name, v.name), v.retain.clone()))
        }))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn flag(ir: &ProjIR, key: &str) -> FieldValue<bool> {
    flags(ir)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, r)| r)
        .unwrap_or_else(|| panic!("no variable {key}"))
}

#[test]
fn retain_flags_round_trip_through_plcopen_export() {
    let ir = load(XML);
    assert_eq!(flag(&ir, "Totalizer/Total"), FieldValue::Explicit(true));
    assert_eq!(flag(&ir, "Totalizer/Shifts"), FieldValue::Explicit(true));
    assert_eq!(flag(&ir, "Totalizer/Preset"), FieldValue::Explicit(true));
    assert_eq!(flag(&ir, "Totalizer/Pulse"), FieldValue::Inherit);
    assert_eq!(flag(&ir, "Totalizer/Scratch"), FieldValue::Explicit(false));
    assert_eq!(flag(&ir, "global/BatchNo"), FieldValue::Explicit(true));
    assert_eq!(flag(&ir, "global/Running"), FieldValue::Inherit);

    let (project, extras) = ir.clone().into_parts();
    let (xml, warnings) = export_plcopen_xml_with_extras(&project, &extras).expect("export");
    assert!(warnings.is_empty(), "{warnings:?}");
    for section in [
        r#"<inputVars retain="true">"#,
        r#"<localVars retain="true">"#,
        r#"<localVars nonretain="true">"#,
        r#"<globalVars retain="true">"#,
    ] {
        assert!(xml.contains(section), "missing {section}\n{xml}");
    }
    // Shifts and Total share one retain="true" list after Pulse's plain list.
    let pulse = xml.find(r#"name="Pulse""#).expect("Pulse");
    let total = xml.find(r#"name="Total""#).expect("Total");
    let shifts = xml.find(r#"name="Shifts""#).expect("Shifts");
    assert!(pulse < total && total < shifts, "{xml}");

    let back = load(&xml);
    assert_eq!(flags(&back), flags(&ir));
}

#[test]
fn export_without_retain_flags_is_unchanged() {
    let plain = XML
        .replace(r#" retain="true""#, "")
        .replace(r#" persistent="true""#, "")
        .replace(r#" nonretain="true""#, "");
    let (project, extras) = load(&plain).into_parts();
    let with_extras = export_plcopen_xml_with_extras(&project, &extras).expect("export");
    let legacy = export_plcopen_xml_with_warnings(&project).expect("export");
    assert_eq!(with_extras, legacy);
    assert!(!with_extras.0.contains("retain="), "{}", with_extras.0);
}
