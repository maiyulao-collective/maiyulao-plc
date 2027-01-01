#!/usr/bin/env python3
"""Black-box Assurance Plane oracle for maiyulao-plc (docs/ASSURANCE_CHARTER_V1.md).

Pure standard library; talks ONLY to public CLI boundaries (`maiyulao-plc`,
`ironplcc`, `ironplcvm`). Never imports private Rust modules or fabricates PASS:
when an external engine or optional feature (`js-vm`) is absent, affected checks
report `status: "unavailable"` and `verified_by: []`.

Output JSON is strictly deterministic (`sort_keys=True`, no timestamps, no wall
durations, no absolute host paths).
"""

from __future__ import annotations

import argparse
import copy
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple

SCHEMA_VERSION = 1
DEFAULT_TIMEOUT_S = 30
REPO_ROOT = Path(__file__).resolve().parents[2]
MOTOR_FIXTURE = REPO_ROOT / "tests" / "fixtures" / "motor_seal_in.plc.json"
MOTOR_SCENARIO = REPO_ROOT / "tests" / "fixtures" / "motor_seal_in.scenario.json"


# ---------------------------------------------------------------------------
# Helpers (pure & deterministic)
# ---------------------------------------------------------------------------

def _run(cmd: Sequence[str], *, timeout: int = DEFAULT_TIMEOUT_S, cwd: Optional[Path] = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        list(cmd),
        cwd=str(cwd) if cwd else None,
        text=True,
        capture_output=True,
        timeout=timeout,
    )


def _sanitize_text(text: str, limit: int = 320) -> str:
    cleaned = re.sub(r"\x1b\[[0-9;]*m", "", text or "")
    cleaned = re.sub(r"/tmp/[^\s:\"']+", "<tmp>", cleaned)
    cleaned = cleaned.replace(str(REPO_ROOT), "<repo>")
    return cleaned.strip()[:limit]


def parse_dump_vars(text: str) -> Dict[str, str]:
    """Parse `NAME: VALUE` lines written by `ironplcvm run --dump-vars`."""
    out: Dict[str, str] = {}
    for line in (text or "").splitlines():
        if ":" not in line:
            continue
        k, v = line.split(":", 1)
        k = k.strip()
        if k:
            out[k.upper()] = v.strip()
    return out


def normalize_scalar(value: Any) -> Any:
    """Normalize booleans/ints across plc-sim JSON and ironplcvm dump text."""
    if isinstance(value, bool):
        return value
    if isinstance(value, int):
        return value
    if isinstance(value, str):
        s = value.strip()
        up = s.upper()
        if up == "TRUE":
            return True
        if up == "FALSE":
            return False
        if re.fullmatch(r"-?\d+", s):
            return int(s)
        return s
    return value


def _extract_tag_trace(report: Dict[str, Any], tags: Sequence[str]) -> List[Dict[str, Any]]:
    """Project `sim-run` traces to sorted uppercase tag snapshots per scan."""
    wanted = {t.upper() for t in tags}
    projected: List[Dict[str, Any]] = []
    for tr in report.get("traces") or []:
        raw_state = tr.get("state") or {}
        upper_state = {str(k).upper(): normalize_scalar(v) for k, v in raw_state.items()}
        projected.append({t.upper(): upper_state.get(t.upper()) for t in sorted(wanted)})
    return projected


def reverse_parallel_branches(node: Any) -> Any:
    """Domain-valid Boolean commutativity mutation (OR branch order)."""
    if isinstance(node, dict):
        out = copy.deepcopy(node)
        kind = out.get("kind")
        if kind == "parallel" and isinstance(out.get("branches"), list):
            out["branches"] = [reverse_parallel_branches(b) for b in reversed(out["branches"])]
        elif kind == "series" and isinstance(out.get("items"), list):
            out["items"] = [reverse_parallel_branches(it) for it in out["items"]]
        return out
    return copy.deepcopy(node)


def alpha_rename_project_and_scenario(
    project: Dict[str, Any],
    scenario: Dict[str, Any],
    pou_map: Dict[str, str],
    tag_map: Dict[str, str],
) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    """Bijectively rename POU and tags across IR JSON project and scenario."""
    p = copy.deepcopy(project)
    s = copy.deepcopy(scenario)

    def _map_tag(name: str) -> str:
        return tag_map.get(name, name)

    def _map_node(node: Dict[str, Any]) -> None:
        kind = node.get("kind")
        if kind in ("contact", "coil") and isinstance(node.get("operand"), str):
            node["operand"] = _map_tag(node["operand"])
        elif kind == "series":
            for it in node.get("items") or []:
                _map_node(it)
        elif kind == "parallel":
            for br in node.get("branches") or []:
                _map_node(br)
        elif kind == "block":
            for pin in (node.get("inputs") or []) + (node.get("outputs") or []):
                if isinstance(pin.get("operand"), str):
                    pin["operand"] = _map_tag(pin["operand"])

    for t in p.get("global_tags") or []:
        t["name"] = _map_tag(t["name"])
    for pou in p.get("pous") or []:
        pou["name"] = pou_map.get(pou["name"], pou["name"])
        for v in pou.get("variables") or []:
            v["name"] = _map_tag(v["name"])
        body = pou.get("body") or {}
        if body.get("type") == "ladder":
            for rung in body.get("value") or []:
                if isinstance(rung.get("root"), dict):
                    _map_node(rung["root"])

    s["pou"] = pou_map.get(s["pou"], s["pou"])
    if isinstance(s.get("initial"), dict):
        s["initial"] = {_map_tag(k): v for k, v in s["initial"].items()}
    for scan in s.get("scans") or []:
        if isinstance(scan.get("inputs"), dict):
            scan["inputs"] = {_map_tag(k): v for k, v in scan["inputs"].items()}
        if isinstance(scan.get("expect"), dict):
            scan["expect"] = {_map_tag(k): v for k, v in scan["expect"].items()}
        if isinstance(scan.get("expect_values"), dict):
            scan["expect_values"] = {_map_tag(k): v for k, v in scan["expect_values"].items()}
    return p, s


def add_identity_guards(
    project: Dict[str, Any],
    scenario: Dict[str, Any],
    true_tag: str = "Always_True_Guard",
    false_tag: str = "Always_False_Guard",
) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    """Wrap rung 0 with domain-valid neutral elements: AND TRUE, OR FALSE."""
    p = copy.deepcopy(project)
    s = copy.deepcopy(scenario)
    p.setdefault("global_tags", []).extend([
        {"name": true_tag, "data_type": "BOOL", "scope": "global", "comment": "neutral element TRUE"},
        {"name": false_tag, "data_type": "BOOL", "scope": "global", "comment": "neutral element FALSE"},
    ])
    rung0 = p["pous"][0]["body"]["value"][0]
    root = rung0["root"]
    assert root.get("kind") == "series" and isinstance(root.get("items"), list)
    items = root["items"]
    # Insert Always_True before final coil, and wrap first condition with OR Always_False.
    first = items[0]
    wrapped_first = {
        "kind": "parallel",
        "branches": [
            first,
            {"kind": "contact", "id": "c_false_guard", "operand": false_tag, "contact_kind": "normal"},
        ],
    }
    true_contact = {"kind": "contact", "id": "c_true_guard", "operand": true_tag, "contact_kind": "normal"}
    rung0["root"] = {"kind": "series", "items": [wrapped_first, true_contact] + items[1:]}
    s.setdefault("initial", {})[true_tag] = True
    s["initial"][false_tag] = False
    return p, s


def build_ton_project(pt_literal: str = "T#100ms") -> Dict[str, Any]:
    return {
        "schema_version": "0.1.0",
        "name": "oracle_ton_check",
        "source_format": "ir_json",
        "data_types": [],
        "global_tags": [
            {"name": "Enable", "data_type": "BOOL", "scope": "global"},
            {"name": "Done", "data_type": "BOOL", "scope": "global"},
        ],
        "pous": [
            {
                "name": "Main",
                "kind": "program",
                "language": "ld",
                "variables": [],
                "body": {
                    "type": "ladder",
                    "value": [
                        {
                            "number": 0,
                            "root": {
                                "kind": "series",
                                "items": [
                                    {"kind": "contact", "id": "c_en", "operand": "Enable", "contact_kind": "normal"},
                                    {
                                        "kind": "block",
                                        "id": "b_ton",
                                        "name": "TON",
                                        "instance": "T1",
                                        "inputs": [{"pin": "PT", "operand": pt_literal}],
                                        "outputs": [],
                                    },
                                ],
                            },
                        },
                        {
                            "number": 1,
                            "root": {
                                "kind": "series",
                                "items": [
                                    {"kind": "contact", "id": "c_q", "operand": "T1.Q", "contact_kind": "normal"},
                                    {"kind": "coil", "id": "q_done", "operand": "Done", "coil_kind": "normal"},
                                ],
                            },
                        },
                    ],
                },
            }
        ],
        "warnings": [],
    }


def _sim_run(cli: Path, proj_path: Path, scen_path: Path, *, dt_ms: Optional[int] = None, timeout: int = DEFAULT_TIMEOUT_S) -> Tuple[int, Optional[Dict[str, Any]], str]:
    cmd = [str(cli), "sim-run", str(proj_path), "--scenario", str(scen_path)]
    if dt_ms is not None:
        cmd.extend(["--dt-ms", str(dt_ms)])
    proc = _run(cmd, timeout=timeout)
    data = None
    if proc.stdout.strip():
        try:
            data = json.loads(proc.stdout)
        except json.JSONDecodeError:
            data = None
    return proc.returncode, data, _sanitize_text(proc.stderr or proc.stdout)


def _lint_codes(cli: Path, proj_path: Path, *, timeout: int = DEFAULT_TIMEOUT_S) -> Tuple[int, Optional[List[str]], str]:
    proc = _run([str(cli), "lint", str(proj_path), "--fail-on", "never"], timeout=timeout)
    if proc.returncode != 0:
        return proc.returncode, None, _sanitize_text(proc.stderr or proc.stdout)
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return proc.returncode, None, _sanitize_text(proc.stdout)
    findings = data.get("findings") or []
    return 0, sorted(str(f.get("code") or "") for f in findings), ""


def _write_json(path: Path, obj: Any) -> Path:
    path.write_text(json.dumps(obj, indent=2, sort_keys=True), encoding="utf-8")
    return path


# ---------------------------------------------------------------------------
# Metamorphic suite (MR1–MR5, zero vendor license needed)
# ---------------------------------------------------------------------------

def run_metamorphic_suite(cli: Path, work: Path, timeout: int = DEFAULT_TIMEOUT_S) -> List[Dict[str, Any]]:
    results: List[Dict[str, Any]] = []
    motor_proj = json.loads(MOTOR_FIXTURE.read_text(encoding="utf-8"))
    motor_scen = json.loads(MOTOR_SCENARIO.read_text(encoding="utf-8"))
    motor_tags = [t["name"] for t in motor_proj["global_tags"]]

    base_p = _write_json(work / "motor_base.plc.json", motor_proj)
    base_s = _write_json(work / "motor_base.scenario.json", motor_scen)
    rc_b, rep_b, err_b = _sim_run(cli, base_p, base_s, timeout=timeout)
    if rc_b != 0 or not isinstance(rep_b, dict):
        return [{
            "clause": "IEC 61131-3 §6.6",
            "detail": f"baseline sim-run failed (rc={rc_b}): {err_b}",
            "id": "MR0_baseline_motor_seal_in",
            "status": "fail",
            "verified_by": ["maiyulao-plc"],
        }]
    base_trace = _extract_tag_trace(rep_b, motor_tags)

    # MR1: Boolean OR commutativity.
    m1_proj = copy.deepcopy(motor_proj)
    m1_proj["pous"][0]["body"]["value"][0]["root"] = reverse_parallel_branches(
        m1_proj["pous"][0]["body"]["value"][0]["root"]
    )
    m1_p = _write_json(work / "mr1_commute.plc.json", m1_proj)
    rc1, rep1, err1 = _sim_run(cli, m1_p, base_s, timeout=timeout)
    t1 = _extract_tag_trace(rep1, motor_tags) if isinstance(rep1, dict) else None
    ok1 = rc1 == 0 and t1 == base_trace
    results.append({
        "clause": "IEC 61131-3 §6.6 (OR commutativity)",
        "detail": "per-scan trace matched" if ok1 else f"mismatch rc={rc1} err={err1} base={base_trace} got={t1}",
        "id": "MR1_commute_branches",
        "status": "pass" if ok1 else "fail",
        "verified_by": ["maiyulao-plc"],
    })

    # MR2: Alpha-renaming bijection (simulation + lint rule codes).
    pou_map = {"Main": "CtrlMain"}
    tag_map = {
        "Start_PB": "Sig_A",
        "Stop_PB": "Sig_B",
        "Overload_OK": "Sig_C",
        "Motor_Run": "Out_M",
    }
    inv_tag = {v.upper(): k.upper() for k, v in tag_map.items()}
    m2_proj, m2_scen = alpha_rename_project_and_scenario(motor_proj, motor_scen, pou_map, tag_map)
    m2_p = _write_json(work / "mr2_rename.plc.json", m2_proj)
    m2_s = _write_json(work / "mr2_rename.scenario.json", m2_scen)
    rc2, rep2, err2 = _sim_run(cli, m2_p, m2_s, timeout=timeout)
    rc_lb, codes_b, err_lb = _lint_codes(cli, base_p, timeout=timeout)
    rc_l2, codes_2, err_l2 = _lint_codes(cli, m2_p, timeout=timeout)
    mapped_trace = None
    if isinstance(rep2, dict):
        raw_t2 = _extract_tag_trace(rep2, list(tag_map.values()))
        mapped_trace = [{inv_tag.get(k, k): v for k, v in row.items()} for row in raw_t2]
    ok2 = rc2 == 0 and mapped_trace == base_trace and rc_lb == 0 and rc_l2 == 0 and codes_b == codes_2
    results.append({
        "clause": "IEC 61131-3 §6.5.2 (alpha-rename invariance)",
        "detail": (
            f"per-scan trace & lint codes ({codes_b}) invariant"
            if ok2
            else f"mismatch rc={rc2}/{rc_lb}/{rc_l2} err={err2 or err_lb or err_l2} codes={codes_b} vs {codes_2}"
        ),
        "id": "MR2_alpha_rename",
        "status": "pass" if ok2 else "fail",
        "verified_by": ["maiyulao-plc"],
    })

    # MR3: Neutral elements (AND TRUE, OR FALSE).
    m3_proj, m3_scen = add_identity_guards(motor_proj, motor_scen)
    m3_p = _write_json(work / "mr3_identity.plc.json", m3_proj)
    m3_s = _write_json(work / "mr3_identity.scenario.json", m3_scen)
    rc3, rep3, err3 = _sim_run(cli, m3_p, m3_s, timeout=timeout)
    t3 = _extract_tag_trace(rep3, motor_tags) if isinstance(rep3, dict) else None
    ok3 = rc3 == 0 and t3 == base_trace
    results.append({
        "clause": "IEC 61131-3 §6.6 (Boolean identity elements)",
        "detail": "per-scan trace matched" if ok3 else f"mismatch rc={rc3} err={err3} base={base_trace} got={t3}",
        "id": "MR3_identity_guard",
        "status": "pass" if ok3 else "fail",
        "verified_by": ["maiyulao-plc"],
    })

    # MR4: TON PT=100ms boundary (99ms->false, 100ms->true, 101ms->true, reset->false) & step-split invariance.
    ton_p = _write_json(work / "mr4_ton.plc.json", build_ton_project("T#100ms"))
    boundary_scen = _write_json(work / "mr4_boundary.scenario.json", {
        "pou": "Main",
        "initial": {"Enable": False, "Done": False},
        "scans": [
            {"inputs": {"Enable": True}, "dt_ms": 10, "expect": {"Done": False}},
            {"inputs": {}, "dt_ms": 99, "expect": {"Done": False}},
            {"inputs": {}, "dt_ms": 1, "expect": {"Done": True}},
            {"inputs": {}, "dt_ms": 1, "expect": {"Done": True}},
            {"inputs": {"Enable": False}, "dt_ms": 10, "expect": {"Done": False}},
        ],
    })
    rc4b, rep4b, err4b = _sim_run(cli, ton_p, boundary_scen, timeout=timeout)
    split_outcomes: Dict[str, Any] = {}
    split_ok = rc4b == 0
    for label, dts in (("1x100", [100]), ("2x50", [50, 50]), ("4x25", [25, 25, 25, 25]), ("10x10", [10] * 10)):
        scans = [{"inputs": {"Enable": True}, "dt_ms": 10}] + [{"inputs": {}, "dt_ms": d} for d in dts]
        sp = _write_json(work / f"mr4_{label}.scenario.json", {"pou": "Main", "initial": {"Enable": False}, "scans": scans})
        rcs, reps, errs = _sim_run(cli, ton_p, sp, timeout=timeout)
        if rcs != 0 or not isinstance(reps, dict):
            split_ok = False
            split_outcomes[label] = f"rc={rcs}:{errs}"
        else:
            last_state = (reps.get("traces") or [])[-1].get("state") or {}
            split_outcomes[label] = normalize_scalar(last_state.get("Done"))
    sub_outcomes: Dict[str, Any] = {}
    for label, dts in (("1x99", [99]), ("50+49", [50, 49])):
        scans = [{"inputs": {"Enable": True}, "dt_ms": 10}] + [{"inputs": {}, "dt_ms": d} for d in dts]
        sp = _write_json(work / f"mr4_sub_{label}.scenario.json", {"pou": "Main", "initial": {"Enable": False}, "scans": scans})
        rcs, reps, errs = _sim_run(cli, ton_p, sp, timeout=timeout)
        if rcs != 0 or not isinstance(reps, dict):
            split_ok = False
            sub_outcomes[label] = f"rc={rcs}:{errs}"
        else:
            last_state = (reps.get("traces") or [])[-1].get("state") or {}
            sub_outcomes[label] = normalize_scalar(last_state.get("Done"))
    ok4 = (
        split_ok
        and all(v is True for v in split_outcomes.values())
        and all(v is False for v in sub_outcomes.values())
    )
    results.append({
        "clause": "IEC 61131-3 §6.6.2.5 (TON PT boundary & step-split invariance)",
        "detail": (
            f"100ms={split_outcomes}, 99ms={sub_outcomes}"
            if ok4
            else f"boundary_rc={rc4b} err={err4b} 100ms={split_outcomes} 99ms={sub_outcomes}"
        ),
        "id": "MR4_timer_step_invariance",
        "status": "pass" if ok4 else "fail",
        "verified_by": ["maiyulao-plc"],
    })

    # MR5a: PLCopen XML roundtrip simulation equivalence.
    xml_out = work / "mr5_motor.xml"
    conv = _run([str(cli), "convert", str(base_p), "--to", "plcopen", "-o", str(xml_out)], timeout=timeout)
    if conv.returncode != 0 or not xml_out.is_file():
        results.append({
            "clause": "PLCopen TC6 §2.1 (XML roundtrip simulation equivalence)",
            "detail": f"convert failed rc={conv.returncode}: {_sanitize_text(conv.stderr)}",
            "id": "MR5a_plcopen_xml_roundtrip",
            "status": "fail",
            "verified_by": ["maiyulao-plc"],
        })
    else:
        rc5a, rep5a, err5a = _sim_run(cli, xml_out, base_s, timeout=timeout)
        t5a = _extract_tag_trace(rep5a, motor_tags) if isinstance(rep5a, dict) else None
        ok5a = rc5a == 0 and t5a == base_trace
        results.append({
            "clause": "PLCopen TC6 §2.1 (XML roundtrip simulation equivalence)",
            "detail": "per-scan trace matched after XML roundtrip" if ok5a else f"mismatch rc={rc5a} err={err5a} base={base_trace} got={t5a}",
            "id": "MR5a_plcopen_xml_roundtrip",
            "status": "pass" if ok5a else "fail",
            "verified_by": ["maiyulao-plc"],
        })

    # MR5b: decompile -> eval fingerprint roundtrip (honest unavailable when js-vm is off).
    code_js = work / "mr5_motor.js"
    dec = _run([str(cli), "decompile", str(base_p), "-o", str(code_js)], timeout=timeout)
    if dec.returncode != 0 or not code_js.is_file():
        results.append({
            "clause": "Build SDK roundtrip (decompile -> eval fingerprint)",
            "detail": f"decompile failed rc={dec.returncode}: {_sanitize_text(dec.stderr)}",
            "id": "MR5b_decompile_eval_roundtrip",
            "status": "fail",
            "verified_by": ["maiyulao-plc"],
        })
    else:
        dec_meta = json.loads(dec.stdout)
        want_fp = (dec_meta.get("meta") or {}).get("semantic_fingerprint")
        ev = _run([str(cli), "eval", str(code_js)], timeout=timeout)
        if ev.returncode == 2 and "TOOL_UNAVAILABLE" in (ev.stderr + ev.stdout):
            results.append({
                "clause": "Build SDK roundtrip (decompile -> eval fingerprint)",
                "detail": "CLI built without --features js-vm; replay not executed",
                "id": "MR5b_decompile_eval_roundtrip",
                "status": "unavailable",
                "verified_by": [],
            })
        elif ev.returncode != 0:
            results.append({
                "clause": "Build SDK roundtrip (decompile -> eval fingerprint)",
                "detail": f"eval failed rc={ev.returncode}: {_sanitize_text(ev.stderr or ev.stdout)}",
                "id": "MR5b_decompile_eval_roundtrip",
                "status": "fail",
                "verified_by": ["maiyulao-plc"],
            })
        else:
            ev_json = json.loads(ev.stdout)
            got_fp = ((ev_json.get("projects") or [{}])[0]).get("semantic_fingerprint")
            ok5b = bool(want_fp) and got_fp == want_fp
            results.append({
                "clause": "Build SDK roundtrip (decompile -> eval fingerprint)",
                "detail": "semantic fingerprint matched" if ok5b else f"fingerprint mismatch want={want_fp} got={got_fp}",
                "id": "MR5b_decompile_eval_roundtrip",
                "status": "pass" if ok5b else "fail",
                "verified_by": ["maiyulao-plc"],
            })

    return results


# ---------------------------------------------------------------------------
# Differential suite: plc-sim vs real ironplcc + ironplcvm
# ---------------------------------------------------------------------------

def _diff_cases() -> List[Dict[str, Any]]:
    """Canonical self-contained IEC 61131-3 ST programs with scan-indexed stimuli."""
    motor_proj = json.loads(MOTOR_FIXTURE.read_text(encoding="utf-8"))
    motor_scen = json.loads(MOTOR_SCENARIO.read_text(encoding="utf-8"))

    # Case 1: Start/Stop/Overload seal-in motor (per-scan comparison 1..4).
    seal_in_st = """PROGRAM Main
VAR
    CycleIdx : INT := 0;
    Start_PB : BOOL := FALSE;
    Stop_PB : BOOL := FALSE;
    Overload_OK : BOOL := TRUE;
    Motor_Run : BOOL := FALSE;
END_VAR
CycleIdx := CycleIdx + 1;
Start_PB := (CycleIdx = 1) OR (CycleIdx = 4);
Stop_PB := (CycleIdx = 3);
Overload_OK := (CycleIdx <> 4);
Motor_Run := (Start_PB OR Motor_Run) AND (NOT Stop_PB) AND Overload_OK;
END_PROGRAM

CONFIGURATION Config0
    RESOURCE Res0 ON PLC
        TASK Task0(INTERVAL := T#100ms, PRIORITY := 0);
        PROGRAM Inst0 WITH Task0 : Main;
    END_RESOURCE
END_CONFIGURATION
"""
    # Case 2: SR (set-dominant) vs RS (reset-dominant) on simultaneous S=TRUE, R=TRUE.
    sr_rs_st = """PROGRAM Main
VAR
    SR_Latch : SR;
    RS_Latch : RS;
    Q_SR : BOOL := FALSE;
    Q_RS : BOOL := FALSE;
END_VAR
SR_Latch(S1 := TRUE, R := TRUE);
RS_Latch(S := TRUE, R1 := TRUE);
Q_SR := SR_Latch.Q1;
Q_RS := RS_Latch.Q1;
END_PROGRAM

CONFIGURATION Config0
    RESOURCE Res0 ON PLC
        TASK Task0(INTERVAL := T#100ms, PRIORITY := 0);
        PROGRAM Inst0 WITH Task0 : Main;
    END_RESOURCE
END_CONFIGURATION
"""
    # Case 3: CTU rising-edge sensitivity (CU = [T, T, F, T, F], PV = 2 -> CV = 2, Q = TRUE).
    ctu_st = """PROGRAM Main
VAR
    CycleIdx : INT := 0;
    Pulse : BOOL := FALSE;
    Cnt : CTU;
    CV_Out : INT := 0;
    Q_Out : BOOL := FALSE;
END_VAR
CycleIdx := CycleIdx + 1;
Pulse := (CycleIdx = 1) OR (CycleIdx = 2) OR (CycleIdx = 4);
Cnt(CU := Pulse, R := FALSE, PV := 2);
CV_Out := Cnt.CV;
Q_Out := Cnt.Q;
END_PROGRAM

CONFIGURATION Config0
    RESOURCE Res0 ON PLC
        TASK Task0(INTERVAL := T#100ms, PRIORITY := 0);
        PROGRAM Inst0 WITH Task0 : Main;
    END_RESOURCE
END_CONFIGURATION
"""
    # Case 4: TON with PT = T#0ms boundary.
    ton0_st = """PROGRAM Main
VAR
    CycleIdx : INT := 0;
    Enable : BOOL := FALSE;
    T0 : TON;
    Q_Out : BOOL := FALSE;
END_VAR
CycleIdx := CycleIdx + 1;
Enable := (CycleIdx >= 1) AND (CycleIdx <= 2);
T0(IN := Enable, PT := T#0ms);
Q_Out := T0.Q;
END_PROGRAM

CONFIGURATION Config0
    RESOURCE Res0 ON PLC
        TASK Task0(INTERVAL := T#100ms, PRIORITY := 0);
        PROGRAM Inst0 WITH Task0 : Main;
    END_RESOURCE
END_CONFIGURATION
"""
    return [
        {
            "id": "DIFF1_seal_in_motor",
            "clause": "IEC 61131-3 §6.6 (seal-in ladder vs ST VM)",
            "st": seal_in_st,
            "kind": "ir_vs_ironplcvm",
            "project": motor_proj,
            "scenario": motor_scen,
            "check_vars": ["MOTOR_RUN"],
            "scans": 4,
            "export_st_check": True,
        },
        {
            "id": "DIFF2_sr_rs_dominance",
            "clause": "IEC 61131-3 §6.6.2.3 (SR/RS bistable dominance)",
            "st": sr_rs_st,
            "kind": "spec_vs_ironplcvm",
            "expected_final": {"Q_SR": True, "Q_RS": False},
            "scans": 2,
        },
        {
            "id": "DIFF3_ctu_rising_edge",
            "clause": "IEC 61131-3 §6.6.2.4 (CTU rising-edge counting)",
            "st": ctu_st,
            "kind": "spec_vs_ironplcvm",
            "expected_final": {"CV_OUT": 2, "Q_OUT": True},
            "scans": 5,
        },
        {
            "id": "DIFF4_ton_zero_pt",
            "clause": "IEC 61131-3 §6.6.2.5 (TON PT=T#0ms boundary)",
            "st": ton0_st,
            "kind": "spec_vs_ironplcvm",
            "expected_by_scan": {1: {"Q_OUT": True}, 3: {"Q_OUT": False}},
            "scans": 3,
        },
    ]


def _run_ironplc_scans(
    ironplcc: str,
    ironplcvm: str,
    st_path: Path,
    iplc_path: Path,
    scans: int,
    dump_path: Path,
    timeout: int,
) -> Tuple[bool, Dict[str, str], str]:
    if not iplc_path.is_file():
        cc = _run([ironplcc, "compile", str(st_path), "--output", str(iplc_path)], timeout=timeout)
        if cc.returncode != 0 or not iplc_path.is_file():
            return False, {}, f"ironplcc compile failed rc={cc.returncode}: {_sanitize_text(cc.stderr or cc.stdout)}"
    dump_path.unlink(missing_ok=True)
    vm = _run([ironplcvm, "run", str(iplc_path), "--scans", str(scans), "--dump-vars", str(dump_path)], timeout=timeout)
    if vm.returncode != 0 or not dump_path.is_file():
        return False, {}, f"ironplcvm run failed rc={vm.returncode}: {_sanitize_text(vm.stderr or vm.stdout)}"
    return True, parse_dump_vars(dump_path.read_text(encoding="utf-8", errors="replace")), ""


def _lookup_dump_var(dumped: Dict[str, str], var_name: str) -> Tuple[bool, Any]:
    """Match bare var name or qualified `INST0.VAR` suffix dumped by ironplcvm."""
    want = var_name.upper()
    if want in dumped:
        return True, normalize_scalar(dumped[want])
    suffix = "." + want
    matches = [(k, v) for k, v in dumped.items() if k.endswith(suffix)]
    if len(matches) == 1:
        return True, normalize_scalar(matches[0][1])
    return False, None


def run_differential_suite(
    cli: Path,
    work: Path,
    ironplcc: Optional[str],
    ironplcvm: Optional[str],
    timeout: int = DEFAULT_TIMEOUT_S,
) -> Tuple[bool, List[Dict[str, Any]]]:
    cases = _diff_cases()
    if not ironplcc or not ironplcvm:
        return False, [
            {
                "clause": c["clause"],
                "detail": "ironplcc and ironplcvm are both required; nothing was executed",
                "id": c["id"],
                "status": "unavailable",
                "verified_by": [],
            }
            for c in cases
        ]

    out: List[Dict[str, Any]] = []
    for c in cases:
        cdir = work / c["id"]
        cdir.mkdir(parents=True, exist_ok=True)
        st_path = cdir / "oracle.st"
        iplc_path = cdir / "oracle.iplc"
        st_path.write_text(c["st"], encoding="utf-8")

        if c["kind"] == "ir_vs_ironplcvm":
            p_path = _write_json(cdir / "proj.plc.json", c["project"])
            s_path = _write_json(cdir / "scen.json", c["scenario"])
            rc_sim, rep_sim, err_sim = _sim_run(cli, p_path, s_path, timeout=timeout)
            if rc_sim != 0 or not isinstance(rep_sim, dict):
                out.append({
                    "clause": c["clause"],
                    "detail": f"plc-sim failed rc={rc_sim}: {err_sim}",
                    "id": c["id"],
                    "status": "fail",
                    "verified_by": ["maiyulao-plc"],
                })
                continue
            sim_trace = _extract_tag_trace(rep_sim, c["check_vars"])
            mismatches: List[str] = []
            for k in range(1, c["scans"] + 1):
                ok_vm, dumped, err_vm = _run_ironplc_scans(
                    ironplcc, ironplcvm, st_path, iplc_path, k, cdir / f"vars_{k}.txt", timeout
                )
                if not ok_vm:
                    mismatches.append(f"scan {k}: {err_vm}")
                    break
                for vname in c["check_vars"]:
                    found, vm_val = _lookup_dump_var(dumped, vname)
                    sim_val = sim_trace[k - 1].get(vname.upper())
                    if not found:
                        mismatches.append(f"scan {k}: var {vname} missing in dump keys={sorted(dumped.keys())[:10]}")
                    elif vm_val != sim_val:
                        mismatches.append(f"scan {k}: {vname} plc_sim={sim_val!r} != ironplcvm={vm_val!r}")
            export_note = ""
            if c.get("export_st_check"):
                exp_st = cdir / "exported.st"
                ex = _run([str(cli), "export-st", str(p_path), "-o", str(exp_st)], timeout=timeout)
                if ex.returncode != 0 or not exp_st.is_file():
                    export_note = f"; export-st failed rc={ex.returncode}"
                else:
                    ec = _run([ironplcc, "compile", str(exp_st), "--output", str(cdir / "exported.iplc")], timeout=timeout)
                    export_note = (
                        "; export-st compiled by ironplcc"
                        if ec.returncode == 0
                        else f"; export-st rejected by ironplcc (known gap): {_sanitize_text(ec.stderr or ec.stdout, 180)}"
                    )
            out.append({
                "clause": c["clause"],
                "detail": (f"all {c['scans']} scans matched ironplcvm" if not mismatches else "; ".join(mismatches)) + export_note,
                "id": c["id"],
                "status": "pass" if not mismatches else "fail",
                "verified_by": ["maiyulao-plc", "ironplcc", "ironplcvm"],
            })
        else:
            mismatches = []
            by_scan = c.get("expected_by_scan") or {c["scans"]: c["expected_final"]}
            for k in sorted(by_scan.keys()):
                ok_vm, dumped, err_vm = _run_ironplc_scans(
                    ironplcc, ironplcvm, st_path, iplc_path, k, cdir / f"vars_{k}.txt", timeout
                )
                if not ok_vm:
                    mismatches.append(f"scan {k}: {err_vm}")
                    break
                for vname, want_val in by_scan[k].items():
                    found, vm_val = _lookup_dump_var(dumped, vname)
                    if not found:
                        mismatches.append(f"scan {k}: var {vname} missing in dump keys={sorted(dumped.keys())[:10]}")
                    elif vm_val != want_val:
                        mismatches.append(f"scan {k}: {vname} expected={want_val!r} != ironplcvm={vm_val!r}")
            out.append({
                "clause": c["clause"],
                "detail": "matched reference IEC 61131-3 oracle on ironplcvm" if not mismatches else "; ".join(mismatches),
                "id": c["id"],
                "status": "pass" if not mismatches else "fail",
                "verified_by": ["ironplcc", "ironplcvm"],
            })
    return True, out


def summarize(rows: Sequence[Dict[str, Any]]) -> Dict[str, int]:
    counts = {"fail": 0, "pass": 0, "total": len(rows), "unavailable": 0}
    for r in rows:
        st = str(r.get("status") or "fail")
        if st in counts:
            counts[st] += 1
        else:
            counts["fail"] += 1
    return counts


def build_report(
    *,
    metamorphic: List[Dict[str, Any]],
    differential: List[Dict[str, Any]],
    ironplc_available: bool,
) -> Dict[str, Any]:
    all_rows = metamorphic + differential
    meta_s = summarize(metamorphic)
    diff_s = summarize(differential)
    total_s = summarize(all_rows)
    return {
        "charter_coverage": {
            "clauses_checked": sorted({r["clause"] for r in all_rows if r["status"] in ("pass", "fail")}),
            "clauses_unavailable": sorted({r["clause"] for r in all_rows if r["status"] == "unavailable"}),
            "summary": total_s,
        },
        "differential": {
            "available": ironplc_available,
            "cases": differential,
            "summary": diff_s,
        },
        "metamorphic": {
            "cases": metamorphic,
            "summary": meta_s,
        },
        "schema_version": SCHEMA_VERSION,
        "spec_ref": "docs/ASSURANCE_CHARTER_V1.md",
        "vendor_ide_tested": False,
    }


def self_test() -> int:
    assert parse_dump_vars("Motor_Run: TRUE\nInst0.CV_Out: 2\nignored\n") == {
        "MOTOR_RUN": "TRUE",
        "INST0.CV_OUT": "2",
    }
    assert normalize_scalar("TRUE") is True
    assert normalize_scalar("false") is False
    assert normalize_scalar("42") == 42
    found, val = _lookup_dump_var({"INST0.MOTOR_RUN": "TRUE"}, "Motor_Run")
    assert found and val is True
    proj = {"global_tags": [{"name": "A"}], "pous": [{"name": "Main", "variables": [], "body": {"type": "ladder", "value": [{"root": {"kind": "series", "items": [{"kind": "parallel", "branches": [{"kind": "contact", "id": "1", "operand": "A"}, {"kind": "contact", "id": "2", "operand": "B"}]}, {"kind": "coil", "id": "3", "operand": "A"}]}}]}}]}
    rev = reverse_parallel_branches(proj["pous"][0]["body"]["value"][0]["root"])
    assert [b["id"] for b in rev["items"][0]["branches"]] == ["2", "1"]
    rp, rs = alpha_rename_project_and_scenario(proj, {"pou": "Main", "initial": {"A": True}, "scans": [{"inputs": {"A": False}, "expect": {"A": True}}]}, {"Main": "M2"}, {"A": "X"})
    assert rp["pous"][0]["name"] == "M2" and rs["pou"] == "M2" and rs["initial"] == {"X": True}
    print("plc_assurance_oracle self-test: OK")
    return 0


def main(argv: Optional[Sequence[str]] = None) -> int:
    ap = argparse.ArgumentParser(description="Black-box Assurance Plane oracle for maiyulao-plc")
    ap.add_argument("--cli", help="Path to maiyulao-plc binary")
    ap.add_argument("--ironplcc", default=os.environ.get("IRONPLCC_BIN") or shutil.which("ironplcc"))
    ap.add_argument("--ironplcvm", default=os.environ.get("IRONPLCVM_BIN") or shutil.which("ironplcvm"))
    ap.add_argument("--out", help="Write deterministic JSON report to this path")
    ap.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT_S)
    ap.add_argument("--require-ironplc", action="store_true", help="Exit 2 when ironplcc/ironplcvm are unavailable")
    ap.add_argument("--self-test", action="store_true")
    args = ap.parse_args(argv)

    if args.self_test:
        return self_test()
    if not args.cli:
        print("ERROR: --cli is required (unless --self-test)", file=sys.stderr)
        return 2
    cli = Path(args.cli)
    if not cli.is_file() or not os.access(cli, os.X_OK):
        print(f"ERROR: CLI binary not executable: {cli}", file=sys.stderr)
        return 2
    if args.require_ironplc and (not args.ironplcc or not args.ironplcvm):
        print("ERROR: --require-ironplc set, but ironplcc/ironplcvm not both found", file=sys.stderr)
        return 2

    with tempfile.TemporaryDirectory(prefix="plc_assurance_oracle_") as td:
        work = Path(td)
        meta_rows = run_metamorphic_suite(cli, work, timeout=args.timeout)
        ironplc_ok, diff_rows = run_differential_suite(cli, work, args.ironplcc, args.ironplcvm, timeout=args.timeout)

    report = build_report(metamorphic=meta_rows, differential=diff_rows, ironplc_available=ironplc_ok)
    payload = json.dumps(report, indent=2, sort_keys=True, ensure_ascii=False) + "\n"
    if args.out:
        out_p = Path(args.out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(payload, encoding="utf-8")
    else:
        sys.stdout.write(payload)

    summary = report["charter_coverage"]["summary"]
    print(
        f"assurance-oracle: pass={summary['pass']} fail={summary['fail']} "
        f"unavailable={summary['unavailable']} total={summary['total']} "
        f"ironplc_available={ironplc_ok}",
        file=sys.stderr,
    )
    return 1 if summary["fail"] > 0 else 0


if __name__ == "__main__":
    raise SystemExit(main())
