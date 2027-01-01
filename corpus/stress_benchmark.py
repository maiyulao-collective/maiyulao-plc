#!/usr/bin/env python3
"""Large-scale multi-format PLC stress test, quality report, and performance benchmark.

Runs the compiled `maiyulao-plc` binary (ideally built with `--features js-vm`)
plus optional pinned `ironplcc` / `ironplcvm` across an external PLC corpus
directory (e.g. `maiyulao-plc-corpus` checked out outside the repository).

Collects:
- L1: inspect crash/panic/timeout/OOM safety + import vs structured rejection
- L2: LossyLedger three-bucket conservation
- L3: PLCopen XML roundtrip projection equivalence (`.xml` sources)
- L4: ST export (`export-st`) + real `ironplcc` compile/check + `ironplcvm` run
- L5: `decompile` -> `eval` (js-vm) semantic fingerprint roundtrip
- Performance: per-stage wall-clock latency (p50/p95/p99/max ms), throughput,
  and peak child RSS (KiB via `resource.getrusage(RUSAGE_CHILDREN)`).

Outputs (in `--out-dir`):
- `stress-report.json` (full per-source/per-format aggregates + failure samples)
- `quality-report.md` (human-readable pass rates & failure taxonomy)
- `performance-report.md` (latency percentiles, throughput, slowest outliers)
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import os
import re
import resource
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")
IRONPLC_CODE_RE = re.compile(r"error\[(P\d{4})\]")
NO_PROGRAM_CODE = "P4020"
TOOL_UNAVAILABLE = "TOOL_UNAVAILABLE"

EXT_TO_FORMAT: Dict[str, str] = {
    ".st": "st",
    ".scl": "scl",
    ".il": "il",
    ".sfc": "sfc",
    ".ld": "ld",
    ".fbd": "fbd",
    ".awl": "siemens_awl",
    ".stl": "siemens_stl",
    ".exp": "codesys_exp",
    ".tcpou": "twincat_tcpou",
    ".tcgvl": "twincat_tcgvl",
    ".tcdut": "twincat_tcdut",
    ".l5x": "rockwell_l5x",
    ".xml": "xml",
    ".txt": "st_archive",
    ".json": "ir_json",
}

ST_DIRECT_FORMATS = frozenset({"st", "scl", "st_archive"})
LEDGER_KEYS = ("exact_preserved", "unknown_bagged", "degraded_or_dropped", "source_items_total")


def percentile(values: Sequence[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    k = (len(ordered) - 1) * (pct / 100.0)
    f = math.floor(k)
    c = math.ceil(k)
    if f == c:
        return round(ordered[int(k)], 2)
    return round(ordered[f] + (ordered[c] - ordered[f]) * (k - f), 2)


def run_cmd(
    argv: Sequence[str],
    timeout_s: float,
    max_mem_mb: int = 2048,
) -> Tuple[Optional[int], str, str, bool, float]:
    """Run subprocess with timeout, process-group kill, and wall-clock duration (ms)."""
    env = dict(os.environ)
    env["RUST_BACKTRACE"] = "0"
    env["NO_COLOR"] = "1"
    env["CLICOLOR"] = "0"
    env.setdefault("LC_ALL", "C.UTF-8")

    def _preexec() -> None:
        if max_mem_mb > 0:
            lim = max_mem_mb * 1024 * 1024
            try:
                resource.setrlimit(resource.RLIMIT_AS, (lim, lim))
            except (ValueError, OSError):
                pass

    t0 = time.perf_counter()
    try:
        proc = subprocess.Popen(
            list(argv),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            stdin=subprocess.DEVNULL,
            env=env,
            start_new_session=True,
            preexec_fn=_preexec,
        )
    except OSError as exc:
        return None, "", f"{type(exc).__name__}: {exc}", False, (time.perf_counter() - t0) * 1000.0
    try:
        out, err = proc.communicate(timeout=timeout_s)
        timed_out = False
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            proc.kill()
        out, err = proc.communicate()
        timed_out = True
    ms = (time.perf_counter() - t0) * 1000.0
    return proc.returncode, out.decode("utf-8", "replace"), err.decode("utf-8", "replace"), timed_out, ms


def classify_crash(rc: Optional[int], err: str, timed_out: bool) -> Optional[str]:
    if timed_out:
        return "timeout"
    if rc is None:
        return "spawn_error"
    if "memory allocation of" in err or "out of memory" in err.lower():
        return "oom"
    if rc == 101 or "panicked at" in err:
        return "panic"
    if rc < 0:
        return "signal"
    if rc not in (0, 1, 2):
        return f"exit_{rc}"
    return None


def short_diag(text: str, limit: int = 240) -> str:
    clean = ANSI_RE.sub("", text).strip().replace("\n", " | ")
    return clean[:limit] + (f"...(+{len(clean) - limit})" if len(clean) > limit else "")


def check_ledger_obj(obj: Any) -> Optional[bool]:
    if not isinstance(obj, dict):
        return None
    led = obj.get("ledger")
    if isinstance(led, dict) and all(k in led for k in LEDGER_KEYS):
        dd = led["degraded_or_dropped"]
        dropped = len(dd) if isinstance(dd, list) else dd
        vals = (led["exact_preserved"], led["unknown_bagged"], dropped, led["source_items_total"])
        if all(isinstance(v, int) and not isinstance(v, bool) and v >= 0 for v in vals):
            return vals[0] + vals[1] + vals[2] == vals[3]
        return False
    return None


def pou_projection(summary: Any) -> Tuple[Any, List[Dict[str, Any]]]:
    if not isinstance(summary, dict):
        return None, []
    pous = []
    for p in summary.get("pous") or []:
        if isinstance(p, dict):
            pous.append(
                {
                    "name": p.get("name"),
                    "kind": p.get("kind"),
                    "language": p.get("language"),
                    "var_count": p.get("var_count"),
                    "canonical_text": p.get("canonical_text"),
                }
            )
    pous.sort(key=lambda d: json.dumps(d, sort_keys=True, ensure_ascii=False))
    return summary.get("global_tag_count"), pous


def collect_corpus_files(corpus_dir: Path, limit: int = 0) -> List[Dict[str, Any]]:
    catalog = corpus_dir / "CATALOG.json"
    entries: List[Dict[str, Any]] = []
    if catalog.is_file():
        data = json.loads(catalog.read_text(encoding="utf-8"))
        for f in data.get("files", []):
            fmt = f.get("format", "")
            if fmt == "benchmark_jsonl":
                continue
            p = corpus_dir / f["path"]
            if p.is_file():
                entries.append(
                    {
                        "id": f["path"],
                        "path": p,
                        "format": fmt,
                        "source_id": f.get("source_id", "unknown"),
                        "size_bytes": p.stat().st_size,
                    }
                )
    else:
        for dp, dns, fns in os.walk(corpus_dir):
            dns[:] = sorted(d for d in dns if not d.startswith("."))
            for fn in sorted(fns):
                p = Path(dp) / fn
                fmt = EXT_TO_FORMAT.get(p.suffix.lower())
                if not fmt or not p.is_file():
                    continue
                rel = p.relative_to(corpus_dir).as_posix()
                entries.append(
                    {
                        "id": rel,
                        "path": p,
                        "format": fmt,
                        "source_id": rel.split("/")[0],
                        "size_bytes": p.stat().st_size,
                    }
                )
    entries.sort(key=lambda e: e["id"])
    if limit > 0:
        entries = entries[:limit]
    return entries


def stage_st_for_ironplc(src: Path, work: Path) -> Path:
    raw = src.read_bytes()
    try:
        raw.decode("utf-8")
        is_utf8 = True
    except UnicodeDecodeError:
        is_utf8 = False
    if src.suffix.lower() == ".st" and is_utf8:
        return src
    staged = work / "source.st"
    if is_utf8:
        staged.write_bytes(raw)
    else:
        staged.write_text(raw.decode("latin-1"), encoding="utf-8")
    return staged


def evaluate_one(
    entry: Dict[str, Any],
    cli: Path,
    ironplcc: Optional[Path],
    ironplcvm: Optional[Path],
    ironplc_profile: str,
    js_vm: bool,
    timeout_s: float,
    tmp_root: Path,
    counter: List[int],
    counter_lock: threading.Lock,
    total: int,
) -> Dict[str, Any]:
    with tempfile.TemporaryDirectory(dir=str(tmp_root)) as td:
        work = Path(td)
        p: Path = entry["path"]
        fmt: str = entry["format"]
        res: Dict[str, Any] = {
            "id": entry["id"],
            "source_id": entry["source_id"],
            "format": fmt,
            "size_bytes": entry["size_bytes"],
            "timings_ms": {},
        }

        # L1: inspect
        rc, out, err, timed_out, ms = run_cmd([str(cli), "inspect", str(p)], timeout_s)
        res["timings_ms"]["L1_inspect"] = round(ms, 2)
        crash = classify_crash(rc, err, timed_out)
        summary: Optional[Dict[str, Any]] = None
        if crash:
            res["L1"] = {"status": "fail", "outcome": crash, "detail": short_diag(err)}
        elif rc == 0:
            try:
                summary = json.loads(out)
                res["L1"] = {
                    "status": "pass",
                    "outcome": "imported",
                    "pou_count": summary.get("pou_count", 0),
                    "warning_count": summary.get("warning_count", 0),
                }
            except ValueError:
                res["L1"] = {"status": "fail", "outcome": "invalid_json", "detail": short_diag(out)}
        else:
            res["L1"] = {"status": "pass", "outcome": "rejected", "detail": short_diag(err)}

        imported = res["L1"].get("outcome") == "imported"

        # L2: ledger conservation
        if not imported or summary is None:
            res["L2"] = {"status": "skipped"}
        else:
            ok = check_ledger_obj(summary)
            if ok is None:
                res["L2"] = {"status": "unsupported_by_cli"}
            else:
                res["L2"] = {"status": "pass" if ok else "fail"}

        # L3: XML roundtrip (only PLCopen/SimaticML/TwinCAT .xml)
        if not imported or p.suffix.lower() != ".xml":
            res["L3"] = {"status": "skipped"}
        else:
            rt = work / "roundtrip.xml"
            rc3, _o3, e3, to3, ms3 = run_cmd([str(cli), "convert", str(p), "-o", str(rt), "--to", "plcopen"], timeout_s)
            cr3 = classify_crash(rc3, e3, to3)
            ms3_total = ms3
            if cr3 or rc3 != 0 or not rt.is_file():
                res["L3"] = {"status": "fail", "outcome": cr3 or "export_error", "detail": short_diag(e3)}
            else:
                rc3b, o3b, e3b, to3b, ms3b = run_cmd([str(cli), "inspect", str(rt)], timeout_s)
                ms3_total += ms3b
                cr3b = classify_crash(rc3b, e3b, to3b)
                if cr3b or rc3b != 0:
                    res["L3"] = {"status": "fail", "outcome": cr3b or "reimport_error", "detail": short_diag(e3b)}
                else:
                    try:
                        s2 = json.loads(o3b)
                        if pou_projection(summary) == pou_projection(s2):
                            res["L3"] = {"status": "pass"}
                        else:
                            res["L3"] = {"status": "fail", "outcome": "mismatch"}
                    except ValueError:
                        res["L3"] = {"status": "fail", "outcome": "invalid_json"}
            res["timings_ms"]["L3_roundtrip"] = round(ms3_total, 2)

        # L4: export-st + ironplcc compile/check + optional ironplcvm run
        if ironplcc is None:
            res["L4"] = {"status": "unavailable"}
        elif not imported and fmt not in ST_DIRECT_FORMATS:
            res["L4"] = {"status": "skipped"}
        else:
            t_l4 = 0.0
            exp_ok = True
            if fmt in ST_DIRECT_FORMATS:
                st_path = stage_st_for_ironplc(p, work)
                st_origin = "original"
            else:
                st_path = work / "export.st"
                rc4e, _o4e, e4e, to4e, ms4e = run_cmd([str(cli), "export-st", str(p), "-o", str(st_path)], timeout_s)
                t_l4 += ms4e
                cr4e = classify_crash(rc4e, e4e, to4e)
                st_origin = "export-st"
                if cr4e or rc4e != 0 or not st_path.is_file():
                    res["L4"] = {"status": "fail", "stage": "export_st", "outcome": cr4e or "export_error", "detail": short_diag(e4e)}
                    exp_ok = False
            if exp_ok:
                iplc = work / "out.iplc"
                cc_argv = [str(ironplcc), "compile", str(st_path), "--output", str(iplc), "--profile", ironplc_profile]
                rc4c, o4c, e4c, to4c, ms4c = run_cmd(cc_argv, timeout_s)
                t_l4 += ms4c
                diag = ANSI_RE.sub("", e4c or o4c)
                if to4c:
                    res["L4"] = {"status": "fail", "stage": "compile", "outcome": "timeout", "origin": st_origin}
                elif rc4c != 0 or not iplc.is_file():
                    if NO_PROGRAM_CODE in diag:
                        chk_argv = [str(ironplcc), "check", str(st_path), "--profile", ironplc_profile]
                        rc4k, o4k, e4k, to4k, ms4k = run_cmd(chk_argv, timeout_s)
                        t_l4 += ms4k
                        if to4k:
                            res["L4"] = {"status": "fail", "stage": "check", "outcome": "timeout", "origin": st_origin}
                        elif rc4k == 0:
                            res["L4"] = {"status": "checked_no_program", "origin": st_origin}
                        else:
                            cdiag = ANSI_RE.sub("", e4k or o4k)
                            codes = sorted(set(IRONPLC_CODE_RE.findall(cdiag)))
                            res["L4"] = {"status": "fail", "stage": "check", "outcome": "check_error", "origin": st_origin, "codes": codes[:5], "detail": short_diag(cdiag)}
                    else:
                        codes = sorted(set(IRONPLC_CODE_RE.findall(diag)))
                        res["L4"] = {"status": "fail", "stage": "compile", "outcome": "compile_error", "origin": st_origin, "codes": codes[:5], "detail": short_diag(diag)}
                elif ironplcvm is None:
                    res["L4"] = {"status": "compiled_vm_unavailable", "origin": st_origin}
                else:
                    rc4v, _o4v, e4v, to4v, ms4v = run_cmd([str(ironplcvm), "run", str(iplc), "--scans", "1"], timeout_s)
                    t_l4 += ms4v
                    if to4v:
                        res["L4"] = {"status": "fail", "stage": "run", "outcome": "timeout", "origin": st_origin}
                    elif rc4v == 0:
                        res["L4"] = {"status": "pass", "origin": st_origin}
                    else:
                        res["L4"] = {"status": "fail", "stage": "run", "outcome": "runtime_error", "origin": st_origin, "detail": short_diag(e4v)}
            res["timings_ms"]["L4_ironplc"] = round(t_l4, 2)

        # L5: decompile -> eval (js-vm) fingerprint roundtrip
        if not imported:
            res["L5"] = {"status": "skipped"}
        else:
            code_js = work / "decompiled.js"
            rc5d, o5d, e5d, to5d, ms5d = run_cmd([str(cli), "decompile", str(p), "-o", str(code_js)], timeout_s)
            t_l5 = ms5d
            cr5d = classify_crash(rc5d, e5d, to5d)
            if cr5d or rc5d != 0 or not code_js.is_file():
                res["L5"] = {"status": "fail", "stage": "decompile", "outcome": cr5d or "decompile_error", "detail": short_diag(e5d)}
            else:
                try:
                    drep = json.loads(o5d)
                    expected = drep["meta"]["semantic_fingerprint"]
                    unsupported_n = len(drep.get("loss_report", {}).get("unsupported") or [])
                except (ValueError, KeyError, TypeError):
                    res["L5"] = {"status": "fail", "stage": "decompile", "outcome": "invalid_json"}
                    expected = None
                    unsupported_n = 0
                if expected is not None:
                    if not js_vm:
                        res["L5"] = {"status": "decompiled_no_js_vm", "unsupported_count": unsupported_n}
                    else:
                        rc5e, o5e, e5e, to5e, ms5e = run_cmd([str(cli), "eval", str(code_js)], timeout_s)
                        t_l5 += ms5e
                        cr5e = classify_crash(rc5e, e5e, to5e)
                        if cr5e or rc5e != 0:
                            res["L5"] = {"status": "fail", "stage": "eval", "outcome": cr5e or "eval_error", "unsupported_count": unsupported_n, "detail": short_diag(e5e)}
                        else:
                            try:
                                projects = json.loads(o5e).get("projects") or []
                                got = projects[0].get("semantic_fingerprint") if projects else None
                                ferr = projects[0].get("freeze_error") if projects else "no project emitted"
                                if got == expected:
                                    res["L5"] = {"status": "pass", "unsupported_count": unsupported_n}
                                else:
                                    res["L5"] = {"status": "fail", "stage": "compare", "outcome": "fingerprint_mismatch", "unsupported_count": unsupported_n, "detail": short_diag(str(ferr or ""))}
                            except (ValueError, KeyError, TypeError, IndexError):
                                res["L5"] = {"status": "fail", "stage": "eval", "outcome": "invalid_json"}
            res["timings_ms"]["L5_decompile_eval"] = round(t_l5, 2)

        with counter_lock:
            counter[0] += 1
            n = counter[0]
            if n % 200 == 0 or n == total:
                print(f"[stress] progress {n}/{total} ({100.0 * n / total:.1f}%)", flush=True)
        return res


def probe_js_vm(cli: Path, tmp_root: Path) -> bool:
    script = tmp_root / "probe.js"
    script.write_text("return 1;\n", encoding="utf-8")
    rc, _o, err, _to, _ms = run_cmd([str(cli), "eval", str(script)], 15.0)
    return rc == 0 and TOOL_UNAVAILABLE not in err


def aggregate(
    results: List[Dict[str, Any]],
    wall_s: float,
    peak_rss_kib: int,
    meta: Dict[str, Any],
) -> Dict[str, Any]:
    gates = ("L1", "L2", "L3", "L4", "L5")
    overall: Dict[str, Dict[str, int]] = {g: {} for g in gates}
    by_format: Dict[str, Dict[str, Any]] = {}
    by_source: Dict[str, Dict[str, Any]] = {}
    l1_reject_reasons: Counter[str] = Counter()
    l1_crashes: List[Dict[str, Any]] = []
    l4_error_codes: Counter[str] = Counter()
    l4_samples: Dict[str, Dict[str, Any]] = {}
    l5_fail_reasons: Counter[str] = Counter()
    l5_samples: Dict[str, Dict[str, Any]] = {}
    timings: Dict[str, List[float]] = defaultdict(list)

    for r in results:
        fmt = r["format"]
        src = r["source_id"]
        f_bucket = by_format.setdefault(fmt, {"files": 0, "bytes": 0, **{g: Counter() for g in gates}})
        s_bucket = by_source.setdefault(src, {"files": 0, "bytes": 0, **{g: Counter() for g in gates}})
        f_bucket["files"] += 1
        f_bucket["bytes"] += r["size_bytes"]
        s_bucket["files"] += 1
        s_bucket["bytes"] += r["size_bytes"]

        for g in gates:
            st = r[g]["status"]
            overall[g][st] = overall[g].get(st, 0) + 1
            f_bucket[g][st] += 1
            s_bucket[g][st] += 1

        if r["L1"]["status"] == "fail":
            l1_crashes.append({"id": r["id"], "outcome": r["L1"].get("outcome"), "detail": r["L1"].get("detail", "")})
        elif r["L1"].get("outcome") == "rejected":
            det = r["L1"].get("detail", "")
            tag = det.split(":", 1)[0][:48] if det else "unknown"
            l1_reject_reasons[tag] += 1

        if r["L4"]["status"] == "fail":
            codes = r["L4"].get("codes") or [r["L4"].get("outcome", "fail")]
            for c in codes:
                l4_error_codes[c] += 1
                if c not in l4_samples:
                    l4_samples[c] = {"id": r["id"], "format": fmt, "origin": r["L4"].get("origin", ""), "detail": r["L4"].get("detail", "")}

        if r["L5"]["status"] == "fail":
            key = f"{r['L5'].get('stage', '?')}:{r['L5'].get('outcome', '?')}"
            l5_fail_reasons[key] += 1
            if key not in l5_samples:
                l5_samples[key] = {"id": r["id"], "format": fmt, "detail": r["L5"].get("detail", "")}

        for stage, val in r["timings_ms"].items():
            timings[stage].append(val)

    def _serialize_buckets(d: Dict[str, Dict[str, Any]]) -> Dict[str, Any]:
        out: Dict[str, Any] = {}
        for k in sorted(d):
            v = d[k]
            out[k] = {
                "files": v["files"],
                "bytes": v["bytes"],
                **{g: dict(sorted(v[g].items())) for g in gates},
            }
        return out

    perf_stages: Dict[str, Dict[str, float]] = {}
    for stage, vals in sorted(timings.items()):
        perf_stages[stage] = {
            "count": len(vals),
            "sum_ms": round(sum(vals), 1),
            "mean_ms": round(sum(vals) / len(vals), 2) if vals else 0.0,
            "p50_ms": percentile(vals, 50),
            "p95_ms": percentile(vals, 95),
            "p99_ms": percentile(vals, 99),
            "max_ms": round(max(vals), 2) if vals else 0.0,
        }

    slowest = sorted(
        (
            {
                "id": r["id"],
                "format": r["format"],
                "size_bytes": r["size_bytes"],
                "total_ms": round(sum(r["timings_ms"].values()), 2),
                "timings_ms": r["timings_ms"],
            }
            for r in results
        ),
        key=lambda x: -x["total_ms"],
    )[:20]

    total_bytes = sum(r["size_bytes"] for r in results)
    return {
        "schema_version": 1,
        "meta": {
            **meta,
            "total_files": len(results),
            "total_bytes": total_bytes,
            "wall_time_s": round(wall_s, 2),
            "throughput_files_per_s": round(len(results) / wall_s, 2) if wall_s > 0 else 0.0,
            "throughput_mb_per_s": round((total_bytes / 1024 / 1024) / wall_s, 2) if wall_s > 0 else 0.0,
            "peak_child_rss_mb": round(peak_rss_kib / 1024.0, 2),
        },
        "summary": {g: dict(sorted(v.items())) for g, v in overall.items()},
        "l1_crashes": l1_crashes[:50],
        "l1_crash_count": len(l1_crashes),
        "l1_imported": sum(1 for r in results if r["L1"].get("outcome") == "imported"),
        "l1_rejected": sum(1 for r in results if r["L1"].get("outcome") == "rejected"),
        "l1_top_reject_reasons": l1_reject_reasons.most_common(15),
        "l4_top_error_codes": l4_error_codes.most_common(20),
        "l4_error_samples": l4_samples,
        "l5_top_failures": l5_fail_reasons.most_common(15),
        "l5_failure_samples": l5_samples,
        "by_format": _serialize_buckets(by_format),
        "by_source": _serialize_buckets(by_source),
        "performance": {
            "stages": perf_stages,
            "slowest_20": slowest,
        },
    }


def write_markdown_reports(report: Dict[str, Any], out_dir: Path) -> None:
    m = report["meta"]
    s = report["summary"]

    q_lines = [
        "# Quality Report — maiyulao-plc Scale Stress Test",
        "",
        f"- **Corpus**: `{m['corpus_label']}` (pinned `{m['corpus_ref']}`)",
        f"- **Files tested**: **{m['total_files']}** ({m['total_bytes'] / 1024 / 1024:.2f} MiB)",
        f"- **CLI**: `{m['cli_label']}` | `js-vm`: `{m['js_vm']}` | `ironplcc`: `{m['ironplc_version']}`",
        f"- **L1 Hard Safety**: **{report['l1_crash_count']} crashes/panics/timeouts** ({report['l1_imported']} imported, {report['l1_rejected']} cleanly rejected)",
        "",
        "## Overall L1–L5 Summary",
        "",
        "| Gate | Status Breakdown |",
        "|---|---|",
    ]
    for g in ("L1", "L2", "L3", "L4", "L5"):
        desc = ", ".join(f"`{k}={v}`" for k, v in s[g].items()) or "—"
        q_lines.append(f"| **{g}** | {desc} |")

    q_lines.extend([
        "",
        "## By Format Breakdown",
        "",
        "| Format | Files | L1 (pass/fail) | L2 (pass/fail) | L3 (pass/fail) | L4 (pass/chk/fail) | L5 (pass/fail/no_vm) |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ])
    for fmt, b in report["by_format"].items():
        q_lines.append(
            f"| `{fmt}` | {b['files']} "
            f"| {b['L1'].get('pass',0)}/{b['L1'].get('fail',0)} "
            f"| {b['L2'].get('pass',0)}/{b['L2'].get('fail',0)} "
            f"| {b['L3'].get('pass',0)}/{b['L3'].get('fail',0)} "
            f"| {b['L4'].get('pass',0)}/{b['L4'].get('checked_no_program',0)}/{b['L4'].get('fail',0)} "
            f"| {b['L5'].get('pass',0)}/{b['L5'].get('fail',0)}/{b['L5'].get('decompiled_no_js_vm',0)} |"
        )

    if report["l1_crashes"]:
        q_lines.extend(["", "## L1 Crashes / Panics / Timeouts (Top 20)", ""])
        for c in report["l1_crashes"][:20]:
            q_lines.append(f"- `{c['id']}` (`{c['outcome']}`): {c['detail']}")

    if report["l4_top_error_codes"]:
        q_lines.extend([
            "",
            "## L4 IronPLC Failure Taxonomy (Top 15)",
            "",
            "| Code / Outcome | Count | Example File | Detail |",
            "|---|---:|---|---|",
        ])
        for code, cnt in report["l4_top_error_codes"][:15]:
            smp = report["l4_error_samples"].get(code, {})
            det = smp.get("detail", "").replace("|", "/").replace("\n", " ")[:140]
            q_lines.append(f"| `{code}` | {cnt} | `{smp.get('id', '')}` | {det} |")

    if report["l5_top_failures"]:
        q_lines.extend([
            "",
            "## L5 Decompile -> JS VM Failure Taxonomy",
            "",
            "| Stage:Outcome | Count | Example File | Detail |",
            "|---|---:|---|---|",
        ])
        for key, cnt in report["l5_top_failures"][:15]:
            smp = report["l5_failure_samples"].get(key, {})
            det = smp.get("detail", "").replace("|", "/").replace("\n", " ")[:140]
            q_lines.append(f"| `{key}` | {cnt} | `{smp.get('id', '')}` | {det} |")

    (out_dir / "quality-report.md").write_text("\n".join(q_lines) + "\n", encoding="utf-8")

    p_lines = [
        "# Performance Report — maiyulao-plc Scale Stress Test",
        "",
        f"- **Corpus**: `{m['corpus_label']}` ({m['total_files']} files, {m['total_bytes'] / 1024 / 1024:.2f} MiB)",
        f"- **Workers**: `{m['workers']}`",
        f"- **Total Wall Time**: **{m['wall_time_s']} s**",
        f"- **End-to-End Throughput**: **{m['throughput_files_per_s']} files/s** ({m['throughput_mb_per_s']} MiB/s)",
        f"- **Peak Child RSS**: **{m['peak_child_rss_mb']} MiB**",
        "",
        "## Per-Stage Latency (ms)",
        "",
        "| Stage | Runs | Total (s) | Mean (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for st, row in report["performance"]["stages"].items():
        p_lines.append(
            f"| `{st}` | {row['count']} | {row['sum_ms'] / 1000.0:.2f} | {row['mean_ms']} | {row['p50_ms']} | {row['p95_ms']} | {row['p99_ms']} | {row['max_ms']} |"
        )

    p_lines.extend([
        "",
        "## Slowest 20 Files",
        "",
        "| File | Format | Size (KiB) | Total (ms) | Breakdown |",
        "|---|---|---:|---:|---|",
    ])
    for row in report["performance"]["slowest_20"]:
        bd = ", ".join(f"{k}={v}ms" for k, v in sorted(row["timings_ms"].items()))
        p_lines.append(
            f"| `{row['id']}` | `{row['format']}` | {row['size_bytes'] / 1024:.1f} | {row['total_ms']} | {bd} |"
        )

    (out_dir / "performance-report.md").write_text("\n".join(p_lines) + "\n", encoding="utf-8")


def main() -> int:
    ap = argparse.ArgumentParser(description="Scale stress benchmark for maiyulao-plc.")
    ap.add_argument("--cli", type=Path, required=True)
    ap.add_argument("--corpus-dir", type=Path, required=True)
    ap.add_argument("--corpus-label", default="maiyulao-plc-corpus")
    ap.add_argument("--corpus-ref", default="unknown")
    ap.add_argument("--ironplcc", type=Path, default=None)
    ap.add_argument("--ironplcvm", type=Path, default=None)
    ap.add_argument("--ironplc-profile", default="codesys")
    ap.add_argument("--workers", type=int, default=max(2, min(8, os.cpu_count() or 4)))
    ap.add_argument("--timeout", type=float, default=30.0)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--out-dir", type=Path, required=True)
    ap.add_argument("--fail-on-l1-crash", action="store_true")
    args = ap.parse_args()

    cli = args.cli.resolve()
    if not cli.is_file() or not os.access(cli, os.X_OK):
        print(f"ERROR: CLI not executable: {cli}", file=sys.stderr)
        return 2
    ironplcc = args.ironplcc or (Path(os.environ["IRONPLCC_BIN"]) if os.environ.get("IRONPLCC_BIN") else None)
    ironplcvm = args.ironplcvm or (Path(os.environ["IRONPLCVM_BIN"]) if os.environ.get("IRONPLCVM_BIN") else None)
    if ironplcc and not (ironplcc.is_file() and os.access(ironplcc, os.X_OK)):
        ironplcc = None
    if ironplcvm and not (ironplcvm.is_file() and os.access(ironplcvm, os.X_OK)):
        ironplcvm = None

    entries = collect_corpus_files(args.corpus_dir.resolve(), limit=args.limit)
    if not entries:
        print(f"ERROR: no PLC files found under {args.corpus_dir}", file=sys.stderr)
        return 2

    ironplc_ver = "unavailable"
    if ironplcc:
        rc, o, _e, _to, _ms = run_cmd([str(ironplcc), "version"], 10.0)
        if rc == 0 and o.strip():
            ironplc_ver = o.strip().splitlines()[0]

    args.out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="plc-stress-") as td:
        tmp_root = Path(td)
        js_vm = probe_js_vm(cli, tmp_root)
        print(
            f"[stress] starting: files={len(entries)}, workers={args.workers}, js_vm={js_vm}, ironplcc={ironplc_ver}",
            flush=True,
        )
        t_start = time.perf_counter()
        counter = [0]
        lock = threading.Lock()
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
            results = list(
                ex.map(
                    lambda e: evaluate_one(
                        e,
                        cli,
                        ironplcc,
                        ironplcvm,
                        args.ironplc_profile,
                        js_vm,
                        args.timeout,
                        tmp_root,
                        counter,
                        lock,
                        len(entries),
                    ),
                    entries,
                )
            )
        wall_s = time.perf_counter() - t_start

    peak_rss_kib = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    meta = {
        "corpus_label": args.corpus_label,
        "corpus_ref": args.corpus_ref,
        "cli_label": cli.name,
        "js_vm": js_vm,
        "ironplc_version": ironplc_ver,
        "workers": max(1, args.workers),
        "timeout_s": args.timeout,
        "ironplc_profile": args.ironplc_profile,
    }
    report = aggregate(results, wall_s, peak_rss_kib, meta)
    (args.out_dir / "stress-report.json").write_text(
        json.dumps(report, sort_keys=True, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    write_markdown_reports(report, args.out_dir)
    print(
        f"[stress] DONE in {wall_s:.2f}s ({report['meta']['throughput_files_per_s']} files/s): "
        f"L1 crashes={report['l1_crash_count']}, summary={report['summary']}",
        flush=True,
    )
    if args.fail_on_l1_crash and report["l1_crash_count"] > 0:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
