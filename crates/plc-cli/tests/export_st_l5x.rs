//! `export-st` on a Rockwell L5X project (Issue #23): the Logix predefined
//! `TIMER` used by a program tag is declared as an IEC struct, so the exported
//! unit no longer references an undeclared type; the Logix `ONS` one-shot
//! fires on the rung-condition-in (Issue #46).

use std::path::Path;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_maiyulao-plc");

#[test]
fn export_st_declares_logix_timer_for_l5x_projects() {
    let input =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../plc-io/tests/fixtures/vendor_plant.L5X");
    let out = Command::new(BIN)
        .arg("export-st")
        .arg(&input)
        .output()
        .expect("spawn maiyulao-plc");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let st = String::from_utf8(out.stdout).expect("ST is UTF-8");
    let decl = st.find("TYPE TIMER :\nSTRUCT\n").unwrap_or(usize::MAX);
    let used = st.find("T1 : TIMER;").unwrap_or(0);
    assert!(decl < used, "{st}");
    assert!(!st.contains("UNKNOWN"), "{st}");
    let report: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("JSON report on stderr");
    assert_eq!(report["ok"], true, "{report:#}");
}

/// Issue #46: `XIC(Start_PB)ONS(Start_ONS)OTE(Pulse);` must one-shot the
/// rung-condition-in in both `export-st` and `sim-run`.
const ONS_L5X: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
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
                <Text><![CDATA[XIC(Start_PB)ONS(Start_ONS)OTE(Pulse);]]></Text>
              </Rung>
            </RLLContent>
          </Routine>
        </Routines>
      </Program>
    </Programs>
  </Controller>
</RSLogix5000Content>
"#;

#[test]
fn l5x_ons_pulses_once_in_export_st_and_sim_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("ons.L5X");
    std::fs::write(&src, ONS_L5X).expect("write L5X");

    let out = Command::new(BIN)
        .arg("export-st")
        .arg(&src)
        .output()
        .expect("spawn maiyulao-plc");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let st = String::from_utf8(out.stdout).expect("ST is UTF-8");
    assert!(
        st.contains("mlp_r0_os0 := Start_PB AND NOT Start_ONS;"),
        "{st}"
    );
    assert!(st.contains("Start_ONS := Start_PB;"), "{st}");
    assert!(st.contains("Pulse := mlp_r0_os0;"), "{st}");
    assert!(!st.contains("CLK := Start_ONS"), "{st}");

    let scenario = dir.path().join("ons.scenario.json");
    let sc = serde_json::json!({
        "pou": "MainProgram.MainRoutine",
        "initial": {"Start_PB": false, "Start_ONS": false, "Pulse": false},
        "scans": [
            {"inputs": {"Start_PB": false}, "expect": {"Pulse": false}},
            {"inputs": {"Start_PB": true}, "expect": {"Pulse": true, "Start_ONS": true}},
            {"inputs": {"Start_PB": true}, "expect": {"Pulse": false}},
            {"inputs": {"Start_PB": false}, "expect": {"Pulse": false, "Start_ONS": false}},
            {"inputs": {"Start_PB": true}, "expect": {"Pulse": true}}
        ]
    });
    std::fs::write(&scenario, sc.to_string()).expect("write scenario");
    let out = Command::new(BIN)
        .arg("sim-run")
        .arg(&src)
        .arg("--scenario")
        .arg(&scenario)
        .output()
        .expect("spawn maiyulao-plc");
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("JSON report on stdout");
    assert_eq!(out.status.code(), Some(0), "{report:#}");
    assert_eq!(report["passed"], true, "{report:#}");
}
