//! `export-st` / `convert --to plcopen` keep PLCopen retain var lists (Issue #54):
//! the `L0` retain flags are no longer dropped by the `ProjIR → Project`
//! projection, and a flag ST cannot express is reported, not silently lost.

use std::path::Path;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_maiyulao-plc");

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

fn run(args: &[&Path]) -> Output {
    let out = Command::new(BIN)
        .args(args)
        .output()
        .expect("spawn maiyulao-plc");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
fn export_st_writes_retain_sections() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("retain.xml");
    std::fs::write(&input, XML).expect("write fixture");
    let out = run(&[Path::new("export-st"), &input]);
    let st = String::from_utf8(out.stdout).expect("ST is UTF-8");

    assert!(
        st.contains("VAR_GLOBAL\n    Running : BOOL;\nEND_VAR\nVAR_GLOBAL RETAIN\n    BatchNo : DINT;\nEND_VAR\n"),
        "{st}"
    );
    assert!(
        st.contains("VAR_INPUT RETAIN\n    Preset : DINT;\nEND_VAR\n"),
        "{st}"
    );
    // Plain and explicitly non-retentive locals stay in VAR, retentive ones
    // (retain and persistent) move to VAR RETAIN.
    assert!(
        st.contains("VAR\n    Pulse : DINT;\n    Scratch : BOOL;\nEND_VAR\nVAR RETAIN\n    Total : DINT := 0;\n    Shifts : INT;\nEND_VAR\n"),
        "{st}"
    );

    let report: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("JSON report on stderr");
    let dropped: Vec<&str> = report["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .filter(|w| w["code"] == "ST_EXPORT_RETAIN_DROPPED")
        .filter_map(|w| w["path"].as_str())
        .collect();
    // A FUNCTION keeps no state: its retain flag cannot be written and is reported.
    assert_eq!(dropped, ["pous/Twice/Acc"], "{report:#}");
    assert!(!st.contains("FUNCTION Twice : INT\nVAR RETAIN"), "{st}");
}

#[test]
fn convert_to_plcopen_keeps_retain_var_lists() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("retain.xml");
    let output = dir.path().join("out.xml");
    std::fs::write(&input, XML).expect("write fixture");
    run(&[
        Path::new("convert"),
        &input,
        Path::new("-o"),
        &output,
        Path::new("--to"),
        Path::new("plcopen"),
    ]);
    let xml = std::fs::read_to_string(&output).expect("PLCopen written");
    for section in [
        r#"<inputVars retain="true">"#,
        r#"<localVars retain="true">"#,
        r#"<localVars nonretain="true">"#,
        r#"<globalVars retain="true">"#,
    ] {
        assert!(xml.contains(section), "missing {section}\n{xml}");
    }
}
