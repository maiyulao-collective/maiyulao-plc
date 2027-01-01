#!/usr/bin/env python3
"""Large-scale multi-format PLC stress test, funnel evaluator, and dual report generator.

Implements the merged AGY + Hark evaluation standard (`docs/TESTING_METHODOLOGY_V1.md`):
- **Separated L4 pipelines** (never mixed!):
  - `L4_raw`: original `.st` / `.scl` / `.st_archive` fed verbatim to `ironplcc` (reference baseline only).
  - `L4_export_file`: `import -> export-st -> ironplcc (+ ironplcvm)` for ALL imported files (product metric).
  - Enforces `export_never_worse_than_raw`: flags any `.st`/`.scl` file where `L4_raw` reaches a
    deeper stage than `L4_export_file`.
- **Single deepest-stage funnel state per file** (`rejected`, `imported`, `exported`,
  `parse_fail`, `semantic_fail`, `checked_no_program_unexpected`, `checked_no_program_expected`,
  `executed`) + **ONE first blocking error code per file** (separate from raw diagnostic counts).
- **Version-pinned `upstream_limit` bucket** (`ironplc` v0.267.0 `P9999`/`P4070`,
  `qa-agent-vm` 100 KB `TS_PROGRAM` cap) — neither counted as `pass` nor product `fail`.
- **Per-file baseline ratchet matrix** (`--save-matrix` / `--compare-matrix`).
- **Performance thresholds** (warn/fail flags for `wall`, `p95`, `max`, `peak_child_rss`, `timeouts`).

Outputs (`--out-dir`):
- `stress-report.json`
- `quality-report.md`
- `performance-report.md`
- optional `--save-matrix` per-file ratchet JSON
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import os
import re
import resource
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple

ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")
IRONPLC_CODE_RE = re.compile(r"error\[(P\d{4})\]")
NO_PROGRAM_CODE = "P4020"
TOOL_UNAVAILABLE = "TOOL_UNAVAILABLE"

# Pinned upstream tool limits (never counted as pass or silently ignored).
UPSTREAM_LIMIT_CODES = frozenset({"P9999", "P4070"})
UPSTREAM_LIMIT_L5_SUBSTR = "TS_PROGRAM source exceeds 100000 bytes"

# Parse/syntax family codes in IronPLC v0.267.0.
PARSE_ERROR_CODES = frozenset({"P0001", "P0002", "P0003", "P0004", "P0005", "P0006", "P0007", "P0008", "P0009"})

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

RAW_ST_FORMATS = frozenset({"st", "scl", "st_archive"})
LEDGER_KEYS = ("exact_preserved", "unknown_bagged", "degraded_or_dropped", "source_items_total")

# Monotonic rank for deepest-stage ratchet comparison.
STAGE_RANK: Dict[str, int] = {
    "crash": 0,
    "rejected": 1,
    "imported": 2,
    "exported": 3,
    "parse_fail": 4,
    "semantic_fail": 5,
    "upstream_limit": 5,
    "checked_no_program_unexpected": 6,
    "checked_no_program_expected": 7,
    "compiled_vm_unavailable": 8,
    "executed": 9,
}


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


def _child_env() -> Dict[str, str]:
    env = dict(os.environ)
    env["RUST_BACKTRACE"] = "0"
    env["NO_COLOR"] = "1"
    env["CLICOLOR"] = "0"
    env.setdefault("LC_ALL", "C.UTF-8")
    return env


def _mem_limit(max_mem_mb: int) -> Callable[[], None]:
    def _preexec() -> None:
        if max_mem_mb > 0:
            lim = max_mem_mb * 1024 * 1024
            try:
                resource.setrlimit(resource.RLIMIT_AS, (lim, lim))
            except (ValueError, OSError):
                pass

    return _preexec


CmdResult = Tuple[Optional[int], str, str, bool, float]


def run_cmd(
    argv: Sequence[str],
    timeout_s: float,
    max_mem_mb: int = 2048,
) -> CmdResult:
    t0 = time.perf_counter()
    try:
        proc = subprocess.Popen(
            list(argv),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            stdin=subprocess.DEVNULL,
            env=_child_env(),
            start_new_session=True,
            preexec_fn=_mem_limit(max_mem_mb),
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


class ResidentEval:
    """One long-lived `maiyulao-plc eval --batch -` worker (issue #25).

    Streams one script path per line and reads back exactly one JSON record per
    script, so the L5 gate pays the process / JS-VM cold start once per worker
    instead of once per file. The CLI gives every script a fresh VM host,
    FuelBudget and trace. `eval()` returns the same `(rc, stdout, stderr,
    timed_out, ms)` tuple as `run_cmd([cli, "eval", script])`, so L5
    classification is unchanged. A timeout or crash kills the worker; the next
    call starts a new one (the failing file is still classified).
    """

    def __init__(self, cli: Path, max_mem_mb: int = 2048) -> None:
        self.cli = cli
        self.max_mem_mb = max_mem_mb
        self.proc: Optional[subprocess.Popen] = None
        self.err_file: Any = None
        self.buf = b""
        self.spawned = 0

    def _spawn(self) -> None:
        self.err_file = tempfile.TemporaryFile()
        self.buf = b""
        self.proc = subprocess.Popen(
            [str(self.cli), "eval", "--batch", "-"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.err_file,
            env=_child_env(),
            start_new_session=True,
            preexec_fn=_mem_limit(self.max_mem_mb),
            bufsize=0,
        )
        self.spawned += 1

    def _stderr_tail(self, limit: int = 4096) -> str:
        if self.err_file is None:
            return ""
        try:
            self.err_file.seek(0, os.SEEK_END)
            size = self.err_file.tell()
            self.err_file.seek(max(0, size - limit))
            return self.err_file.read().decode("utf-8", "replace")
        except (OSError, ValueError):
            return ""

    def _close_err(self) -> None:
        err, self.err_file = self.err_file, None
        if err is not None:
            err.close()

    def _kill(self) -> Optional[int]:
        proc, self.proc = self.proc, None
        self._close_err()
        if proc is None:
            return None
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            proc.kill()
        for pipe in (proc.stdin, proc.stdout):
            try:
                if pipe:
                    pipe.close()
            except OSError:
                pass
        return proc.wait()

    def _read_line(self, deadline: float) -> Tuple[Optional[bytes], bool]:
        assert self.proc is not None and self.proc.stdout is not None
        fd = self.proc.stdout.fileno()
        while b"\n" not in self.buf:
            left = deadline - time.perf_counter()
            if left <= 0:
                return None, True
            ready, _w, _x = select.select([fd], [], [], left)
            if not ready:
                continue
            chunk = os.read(fd, 65536)
            if not chunk:
                return None, False
            self.buf += chunk
        line, _sep, self.buf = self.buf.partition(b"\n")
        return line, False

    def eval(self, script: Path, timeout_s: float) -> CmdResult:
        t0 = time.perf_counter()
        if self.proc is None or self.proc.poll() is not None:
            self._kill()
            try:
                self._spawn()
            except OSError as exc:
                return None, "", f"{type(exc).__name__}: {exc}", False, (time.perf_counter() - t0) * 1000.0
        assert self.proc is not None and self.proc.stdin is not None
        try:
            self.proc.stdin.write((str(script) + "\n").encode("utf-8"))
            self.proc.stdin.flush()
            line, timed_out = self._read_line(t0 + timeout_s)
        except (BrokenPipeError, OSError):
            line, timed_out = None, False
        ms = (time.perf_counter() - t0) * 1000.0
        if line is None:
            tail = self._stderr_tail()
            rc = self._kill()
            return rc, "", tail, timed_out, ms
        try:
            rec = json.loads(line.decode("utf-8", "replace"))
            if rec.get("script") != str(script):
                raise ValueError("batch record for another script")
        except (ValueError, AttributeError) as exc:
            tail = self._stderr_tail()
            self._kill()
            return 2, "", f"invalid batch record ({exc}): {short_diag(line.decode('utf-8', 'replace'))} {tail}", False, ms
        rc = int(rec.get("exit_code", 2))
        if rc == 0:
            return 0, json.dumps(rec.get("report")), "", False, ms
        code = rec.get("error_code") or ""
        return rc, "", f"{code}: {rec.get('message', '')}".strip(), False, ms

    def close(self, timeout_s: float = 10.0) -> None:
        proc = self.proc
        if proc is None:
            return
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=timeout_s)
            self.proc = None
        except (subprocess.TimeoutExpired, OSError):
            self._kill()
        if proc.stdout:
            proc.stdout.close()
        self._close_err()


class ResidentEvalPool:
    """One `ResidentEval` per worker thread; `close()` reaps them all (so
    `RUSAGE_CHILDREN` peak RSS includes the resident workers)."""

    def __init__(self, cli: Path, max_mem_mb: int = 2048) -> None:
        self.cli = cli
        self.max_mem_mb = max_mem_mb
        self._local = threading.local()
        self._lock = threading.Lock()
        self._all: List[ResidentEval] = []

    def eval(self, script: Path, timeout_s: float) -> CmdResult:
        worker = getattr(self._local, "worker", None)
        if worker is None:
            worker = ResidentEval(self.cli, self.max_mem_mb)
            self._local.worker = worker
            with self._lock:
                self._all.append(worker)
        return worker.eval(script, timeout_s)

    def close(self) -> None:
        with self._lock:
            workers, self._all = self._all, []
        for w in workers:
            w.close()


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


def has_program_pou(summary: Optional[Dict[str, Any]]) -> bool:
    if not isinstance(summary, dict):
        return False
    return any(isinstance(p, dict) and p.get("kind") == "Program" for p in (summary.get("pous") or []))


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
    staged = work / "raw_source.st"
    if is_utf8:
        staged.write_bytes(raw)
    else:
        staged.write_text(raw.decode("latin-1"), encoding="utf-8")
    return staged


def run_ironplc_pipeline(
    st_path: Path,
    work: Path,
    prefix: str,
    ironplcc: Path,
    ironplcvm: Optional[Path],
    profile: str,
    timeout_s: float,
    expect_program: bool,
) -> Tuple[Dict[str, Any], float]:
    """Run compile (+ optional check/run) and return (funnel_record, elapsed_ms)."""
    t_ms = 0.0
    iplc = work / f"{prefix}.iplc"
    rc_c, o_c, e_c, to_c, ms_c = run_cmd(
        [str(ironplcc), "compile", str(st_path), "--output", str(iplc), "--profile", profile],
        timeout_s,
    )
    t_ms += ms_c
    diag = ANSI_RE.sub("", e_c or o_c)
    if to_c:
        return {"stage": "parse_fail", "status": "fail", "outcome": "timeout", "first_code": "timeout", "all_codes": []}, t_ms
    if rc_c != 0 or not iplc.is_file():
        if NO_PROGRAM_CODE in diag:
            rc_k, o_k, e_k, to_k, ms_k = run_cmd(
                [str(ironplcc), "check", str(st_path), "--profile", profile],
                timeout_s,
            )
            t_ms += ms_k
            if to_k:
                return {"stage": "parse_fail", "status": "fail", "outcome": "timeout", "first_code": "timeout", "all_codes": []}, t_ms
            if rc_k == 0:
                stage = "checked_no_program_unexpected" if expect_program else "checked_no_program_expected"
                return {
                    "stage": stage,
                    "status": "checked_no_program",
                    "expected_no_entry": not expect_program,
                    "first_code": "",
                    "all_codes": [],
                }, t_ms
            diag = ANSI_RE.sub("", e_k or o_k)
        ordered_codes = IRONPLC_CODE_RE.findall(diag)
        first_code = ordered_codes[0] if ordered_codes else "unknown_compile_error"
        unique_codes = sorted(set(ordered_codes))
        if first_code in UPSTREAM_LIMIT_CODES:
            return {
                "stage": "upstream_limit",
                "status": "upstream_limit",
                "first_code": first_code,
                "all_codes": unique_codes[:8],
                "detail": short_diag(diag),
            }, t_ms
        stage = "parse_fail" if first_code in PARSE_ERROR_CODES else "semantic_fail"
        return {
            "stage": stage,
            "status": "fail",
            "first_code": first_code,
            "all_codes": unique_codes[:8],
            "detail": short_diag(diag),
        }, t_ms

    if ironplcvm is None:
        return {"stage": "compiled_vm_unavailable", "status": "compiled_vm_unavailable", "first_code": "", "all_codes": []}, t_ms

    rc_v, _o_v, e_v, to_v, ms_v = run_cmd([str(ironplcvm), "run", str(iplc), "--scans", "1"], timeout_s)
    t_ms += ms_v
    if to_v:
        return {"stage": "semantic_fail", "status": "fail", "outcome": "timeout", "first_code": "vm_timeout", "all_codes": []}, t_ms
    if rc_v == 0:
        return {"stage": "executed", "status": "pass", "first_code": "", "all_codes": []}, t_ms
    return {
        "stage": "semantic_fail",
        "status": "fail",
        "outcome": "runtime_error",
        "first_code": "vm_runtime_error",
        "all_codes": [],
        "detail": short_diag(e_v),
    }, t_ms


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
    l5_eval: Optional[Callable[[Path, float], CmdResult]] = None,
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
            "timeouts": 0,
        }

        # L1: inspect
        rc, out, err, timed_out, ms = run_cmd([str(cli), "inspect", str(p)], timeout_s)
        res["timings_ms"]["L1_inspect"] = round(ms, 2)
        if timed_out:
            res["timeouts"] += 1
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
                    "has_program": has_program_pou(summary),
                    "warning_count": summary.get("warning_count", 0),
                }
            except ValueError:
                res["L1"] = {"status": "fail", "outcome": "invalid_json", "detail": short_diag(out)}
        else:
            res["L1"] = {"status": "pass", "outcome": "rejected", "detail": short_diag(err)}

        imported = res["L1"].get("outcome") == "imported"
        expect_prog = bool(res["L1"].get("has_program", False))

        # L2: ledger conservation
        if not imported or summary is None:
            res["L2"] = {"status": "skipped"}
        else:
            ok = check_ledger_obj(summary)
            res["L2"] = {"status": "unsupported_by_cli" if ok is None else ("pass" if ok else "fail")}

        # L3: XML roundtrip
        if not imported or p.suffix.lower() != ".xml":
            res["L3"] = {"status": "skipped"}
        else:
            rt = work / "roundtrip.xml"
            rc3, _o3, e3, to3, ms3 = run_cmd([str(cli), "convert", str(p), "-o", str(rt), "--to", "plcopen"], timeout_s)
            if to3:
                res["timeouts"] += 1
            ms3_total = ms3
            cr3 = classify_crash(rc3, e3, to3)
            if cr3 or rc3 != 0 or not rt.is_file():
                res["L3"] = {"status": "fail", "outcome": cr3 or "export_error", "detail": short_diag(e3)}
            else:
                rc3b, o3b, e3b, to3b, ms3b = run_cmd([str(cli), "inspect", str(rt)], timeout_s)
                if to3b:
                    res["timeouts"] += 1
                ms3_total += ms3b
                cr3b = classify_crash(rc3b, e3b, to3b)
                if cr3b or rc3b != 0:
                    res["L3"] = {"status": "fail", "outcome": cr3b or "reimport_error", "detail": short_diag(e3b)}
                else:
                    try:
                        s2 = json.loads(o3b)
                        res["L3"] = {"status": "pass"} if pou_projection(summary) == pou_projection(s2) else {"status": "fail", "outcome": "mismatch"}
                    except ValueError:
                        res["L3"] = {"status": "fail", "outcome": "invalid_json"}
            res["timings_ms"]["L3_roundtrip"] = round(ms3_total, 2)

        # L4-raw: reference baseline for original ST/SCL/ST-archive files ONLY.
        if ironplcc is None:
            res["L4_raw"] = {"status": "unavailable", "stage": "unavailable"}
        elif fmt not in RAW_ST_FORMATS:
            res["L4_raw"] = {"status": "skipped", "stage": "skipped"}
        else:
            raw_st = stage_st_for_ironplc(p, work)
            rec_r, ms_r = run_ironplc_pipeline(raw_st, work, "raw", ironplcc, ironplcvm, ironplc_profile, timeout_s, expect_prog)
            res["L4_raw"] = rec_r
            res["timings_ms"]["L4_raw"] = round(ms_r, 2)
            if rec_r.get("outcome") == "timeout":
                res["timeouts"] += 1

        # L4-export/file: product metric across ALL imported files (including ST/SCL!).
        if ironplcc is None:
            res["L4_export"] = {"status": "unavailable", "stage": "unavailable"}
        elif not imported:
            res["L4_export"] = {"status": "skipped", "stage": "rejected" if res["L1"].get("outcome") == "rejected" else "crash"}
        else:
            exp_st = work / "export.st"
            rc4e, _o4e, e4e, to4e, ms4e = run_cmd([str(cli), "export-st", str(p), "-o", str(exp_st)], timeout_s)
            if to4e:
                res["timeouts"] += 1
            cr4e = classify_crash(rc4e, e4e, to4e)
            if cr4e or rc4e != 0 or not exp_st.is_file():
                res["L4_export"] = {
                    "stage": "imported",
                    "status": "fail",
                    "first_code": cr4e or "export_error",
                    "all_codes": [],
                    "detail": short_diag(e4e),
                }
                res["timings_ms"]["L4_export"] = round(ms4e, 2)
            else:
                rec_e, ms_e = run_ironplc_pipeline(exp_st, work, "exp", ironplcc, ironplcvm, ironplc_profile, timeout_s, expect_prog)
                res["L4_export"] = rec_e
                res["timings_ms"]["L4_export"] = round(ms4e + ms_e, 2)
                if rec_e.get("outcome") == "timeout":
                    res["timeouts"] += 1

        # Enforce Hark invariant: export must not regress behind raw on ST/SCL.
        if fmt in RAW_ST_FORMATS and imported and ironplcc is not None:
            raw_rank = STAGE_RANK.get(res["L4_raw"].get("stage", ""), -1)
            exp_rank = STAGE_RANK.get(res["L4_export"].get("stage", ""), -1)
            res["export_regressed_vs_raw"] = raw_rank >= STAGE_RANK["checked_no_program_expected"] and exp_rank < raw_rank
        else:
            res["export_regressed_vs_raw"] = False

        # Single deepest funnel stage per file.
        if res["L1"]["status"] == "fail":
            res["funnel_stage"] = "crash"
        elif not imported:
            res["funnel_stage"] = "rejected"
        elif ironplcc is not None:
            res["funnel_stage"] = res["L4_export"].get("stage", "imported")
        else:
            res["funnel_stage"] = "imported"

        # L5: decompile -> js-vm eval fingerprint roundtrip (self-consistency).
        if not imported:
            res["L5"] = {"status": "skipped"}
        else:
            code_js = work / "decompiled.js"
            rc5d, o5d, e5d, to5d, ms5d = run_cmd([str(cli), "decompile", str(p), "-o", str(code_js)], timeout_s)
            if to5d:
                res["timeouts"] += 1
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
                        if l5_eval is not None:
                            rc5e, o5e, e5e, to5e, ms5e = l5_eval(code_js, timeout_s)
                        else:
                            rc5e, o5e, e5e, to5e, ms5e = run_cmd([str(cli), "eval", str(code_js)], timeout_s)
                        if to5e:
                            res["timeouts"] += 1
                        t_l5 += ms5e
                        cr5e = classify_crash(rc5e, e5e, to5e)
                        if cr5e or rc5e != 0:
                            if UPSTREAM_LIMIT_L5_SUBSTR in e5e:
                                res["L5"] = {"status": "upstream_limit", "stage": "eval", "outcome": "js_vm_100kb_cap", "unsupported_count": unsupported_n}
                            else:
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
) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    gates = ("L1", "L2", "L3", "L4_raw", "L4_export", "L5")
    overall: Dict[str, Dict[str, int]] = {g: {} for g in gates}
    funnel: Counter[str] = Counter()
    by_format: Dict[str, Dict[str, Any]] = {}
    first_codes: Counter[str] = Counter()
    diag_codes: Counter[str] = Counter()
    code_samples: Dict[str, Dict[str, Any]] = {}
    upstream_items: List[Dict[str, str]] = []
    export_regressions: List[Dict[str, str]] = []
    l1_crashes: List[Dict[str, Any]] = []
    timings: Dict[str, List[float]] = defaultdict(list)
    total_timeouts = 0

    for r in results:
        fmt = r["format"]
        total_timeouts += int(r.get("timeouts", 0))
        funnel[r["funnel_stage"]] += 1
        fb = by_format.setdefault(fmt, {"files": 0, "bytes": 0, "funnel": Counter(), **{g: Counter() for g in gates}})
        fb["files"] += 1
        fb["bytes"] += r["size_bytes"]
        fb["funnel"][r["funnel_stage"]] += 1

        for g in gates:
            st = r[g]["status"]
            overall[g][st] = overall[g].get(st, 0) + 1
            fb[g][st] += 1

        if r["L1"]["status"] == "fail":
            l1_crashes.append({"id": r["id"], "outcome": r["L1"].get("outcome"), "detail": r["L1"].get("detail", "")})

        le = r["L4_export"]
        if le["status"] == "fail":
            fc = le.get("first_code") or "fail"
            first_codes[fc] += 1
            if fc not in code_samples:
                code_samples[fc] = {"id": r["id"], "format": fmt, "detail": le.get("detail", "")}
            for c in le.get("all_codes") or []:
                diag_codes[c] += 1
        elif le["status"] == "upstream_limit":
            upstream_items.append({"id": r["id"], "gate": "L4_export", "code": le.get("first_code", "")})

        if r["L5"]["status"] == "upstream_limit":
            upstream_items.append({"id": r["id"], "gate": "L5", "code": r["L5"].get("outcome", "")})

        if r.get("export_regressed_vs_raw"):
            export_regressions.append({
                "id": r["id"],
                "raw_stage": r["L4_raw"].get("stage", ""),
                "export_stage": r["L4_export"].get("stage", ""),
                "export_code": r["L4_export"].get("first_code", ""),
            })

        for stage, val in r["timings_ms"].items():
            timings[stage].append(val)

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
    report = {
        "schema_version": 2,
        "meta": {
            **meta,
            "total_files": len(results),
            "total_bytes": total_bytes,
            "total_timeouts": total_timeouts,
            "wall_time_s": round(wall_s, 2),
            "throughput_files_per_s": round(len(results) / wall_s, 2) if wall_s > 0 else 0.0,
            "throughput_mb_per_s": round((total_bytes / 1024 / 1024) / wall_s, 2) if wall_s > 0 else 0.0,
            "peak_child_rss_mb": round(peak_rss_kib / 1024.0, 2),
        },
        "summary": {g: dict(sorted(v.items())) for g, v in overall.items()},
        "funnel": dict(sorted(funnel.items())),
        "l1_crash_count": len(l1_crashes),
        "l1_crashes": l1_crashes[:50],
        "export_regressed_vs_raw_count": len(export_regressions),
        "export_regressed_vs_raw": export_regressions[:30],
        "upstream_limit_count": len(upstream_items),
        "upstream_limit_samples": upstream_items[:40],
        "l4_export_first_blocking_codes": first_codes.most_common(20),
        "l4_export_diag_code_occurrences": diag_codes.most_common(15),
        "l4_export_code_samples": code_samples,
        "by_format": {
            k: {
                "files": v["files"],
                "bytes": v["bytes"],
                "funnel": dict(sorted(v["funnel"].items())),
                **{g: dict(sorted(v[g].items())) for g in gates},
            }
            for k, v in sorted(by_format.items())
        },
        "performance": {
            "stages": perf_stages,
            "slowest_20": slowest,
        },
    }

    matrix = {
        "schema_version": 1,
        "corpus_ref": meta["corpus_ref"],
        "ironplc_version": meta["ironplc_version"],
        "files": {
            r["id"]: {
                "funnel_stage": r["funnel_stage"],
                "L3": r["L3"]["status"],
                "L5": r["L5"]["status"],
            }
            for r in sorted(results, key=lambda x: x["id"])
        },
    }
    return report, matrix


def compare_matrix(old_path: Path, new_matrix: Dict[str, Any]) -> List[str]:
    old = json.loads(old_path.read_text(encoding="utf-8"))
    old_files = old.get("files", {})
    new_files = new_matrix.get("files", {})
    regressions: List[str] = []
    for fid, ov in sorted(old_files.items()):
        nv = new_files.get(fid)
        if not nv:
            regressions.append(f"{fid}: missing from new run")
            continue
        if STAGE_RANK.get(nv["funnel_stage"], -1) < STAGE_RANK.get(ov["funnel_stage"], -1):
            regressions.append(f"{fid}: funnel {ov['funnel_stage']} -> {nv['funnel_stage']}")
        if ov["L3"] == "pass" and nv["L3"] != "pass":
            regressions.append(f"{fid}: L3 pass -> {nv['L3']}")
        if ov["L5"] == "pass" and nv["L5"] != "pass":
            regressions.append(f"{fid}: L5 pass -> {nv['L5']}")
    return regressions


def write_markdown_reports(report: Dict[str, Any], out_dir: Path) -> None:
    m = report["meta"]
    s = report["summary"]

    q_lines = [
        "# Quality Report v2 — maiyulao-plc Scale Stress Test",
        "",
        f"- **Corpus**: `{m['corpus_label']}` (pinned `{m['corpus_ref']}`)",
        f"- **Files tested**: **{m['total_files']}** ({m['total_bytes'] / 1024 / 1024:.2f} MiB)",
        f"- **Toolchain**: `{m['cli_label']}` | `js-vm`: `{m['js_vm']}` | `ironplcc`: `{m['ironplc_version']}`",
        f"- **G0 Hard Safety**: **{report['l1_crash_count']} crashes**, **{m['total_timeouts']} timeouts**, **`export_regressed_vs_raw` = {report['export_regressed_vs_raw_count']}**",
        f"- **Upstream Limits (pinned, neither pass nor product fail)**: **{report['upstream_limit_count']}** items",
        "",
        "## Single Deepest-Stage Funnel (per file, sum = total files)",
        "",
        "| Stage | Files |",
        "|---|---:|",
    ]
    for st, cnt in report["funnel"].items():
        q_lines.append(f"| `{st}` | {cnt} |")

    q_lines.extend([
        "",
        "## Separated Gate Summary (`L4_raw` reference vs `L4_export` product)",
        "",
        "| Gate | Role | Status Breakdown |",
        "|---|---|---|",
        f"| **L1** | hard safety | {', '.join(f'`{k}={v}`' for k, v in s['L1'].items())} |",
        f"| **L2** | ledger conservation | {', '.join(f'`{k}={v}`' for k, v in s['L2'].items())} |",
        f"| **L3** | XML roundtrip | {', '.join(f'`{k}={v}`' for k, v in s['L3'].items())} |",
        f"| **L4_raw** | reference only (raw ST/SCL) | {', '.join(f'`{k}={v}`' for k, v in s['L4_raw'].items())} |",
        f"| **L4_export** | **product metric** (all imported -> export-st) | {', '.join(f'`{k}={v}`' for k, v in s['L4_export'].items())} |",
        f"| **L5** | self-consistency (decompile -> js-vm) | {', '.join(f'`{k}={v}`' for k, v in s['L5'].items())} |",
        "",
        "## By Format Breakdown",
        "",
        "| Format | Files | L3 (pass/fail) | L4_raw (pass/chk/fail/up) | L4_export (pass/chk/fail/up) | L5 (pass/fail/up) |",
        "|---|---:|---:|---:|---:|---:|",
    ])
    for fmt, b in report["by_format"].items():
        q_lines.append(
            f"| `{fmt}` | {b['files']} "
            f"| {b['L3'].get('pass',0)}/{b['L3'].get('fail',0)} "
            f"| {b['L4_raw'].get('pass',0)}/{b['L4_raw'].get('checked_no_program',0)}/{b['L4_raw'].get('fail',0)}/{b['L4_raw'].get('upstream_limit',0)} "
            f"| {b['L4_export'].get('pass',0)}/{b['L4_export'].get('checked_no_program',0)}/{b['L4_export'].get('fail',0)}/{b['L4_export'].get('upstream_limit',0)} "
            f"| {b['L5'].get('pass',0)}/{b['L5'].get('fail',0)}/{b['L5'].get('upstream_limit',0)} |"
        )

    if report["export_regressed_vs_raw"]:
        q_lines.extend(["", "## Export Regressed Behind Raw (`export < raw`, Top 20)", ""])
        for row in report["export_regressed_vs_raw"][:20]:
            q_lines.append(f"- `{row['id']}`: raw=`{row['raw_stage']}` -> export=`{row['export_stage']}` (`{row['export_code']}`)")

    if report["l4_export_first_blocking_codes"]:
        q_lines.extend([
            "",
            "## L4_export First Blocking Error Per File (sum = failed files)",
            "",
            "| First Code | Files | Example | Detail |",
            "|---|---:|---|---|",
        ])
        for code, cnt in report["l4_export_first_blocking_codes"][:15]:
            smp = report["l4_export_code_samples"].get(code, {})
            det = smp.get("detail", "").replace("|", "/").replace("\n", " ")[:130]
            q_lines.append(f"| `{code}` | {cnt} | `{smp.get('id', '')}` | {det} |")

    (out_dir / "quality-report.md").write_text("\n".join(q_lines) + "\n", encoding="utf-8")

    p_lines = [
        "# Performance Report v2 — maiyulao-plc Scale Stress Test",
        "",
        f"- **Corpus**: `{m['corpus_label']}` ({m['total_files']} files, {m['total_bytes'] / 1024 / 1024:.2f} MiB)",
        f"- **Workers**: `{m['workers']}`",
        f"- **Total Wall Time**: **{m['wall_time_s']} s**",
        f"- **End-to-End Throughput**: **{m['throughput_files_per_s']} files/s** ({m['throughput_mb_per_s']} MiB/s)",
        f"- **Peak Child RSS**: **{m['peak_child_rss_mb']} MiB** (blocking threshold: 256 MiB)",
        f"- **Timeouts**: **{m['total_timeouts']}** (blocking threshold: > 0)",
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
    p_lines.extend(["", "## Slowest 20 Files", "", "| File | Format | Size (KiB) | Total (ms) | Breakdown |", "|---|---|---:|---:|---|"])
    for row in report["performance"]["slowest_20"]:
        bd = ", ".join(f"{k}={v}ms" for k, v in sorted(row["timings_ms"].items()))
        p_lines.append(f"| `{row['id']}` | `{row['format']}` | {row['size_bytes'] / 1024:.1f} | {row['total_ms']} | {bd} |")
    (out_dir / "performance-report.md").write_text("\n".join(p_lines) + "\n", encoding="utf-8")


def main() -> int:
    ap = argparse.ArgumentParser(description="Scale stress benchmark v2 for maiyulao-plc.")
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
    ap.add_argument("--save-matrix", type=Path, default=None)
    ap.add_argument("--compare-matrix", type=Path, default=None)
    ap.add_argument("--fail-on-l1-crash", action="store_true")
    ap.add_argument("--max-rss-mb", type=float, default=256.0)
    ap.add_argument(
        "--l5-eval-mode",
        choices=("batch", "process"),
        default="batch",
        help="L5 eval: one resident `eval --batch -` worker per thread (default) or one process per file",
    )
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
        print(f"[stress] starting v2: files={len(entries)}, workers={args.workers}, js_vm={js_vm}, l5_eval_mode={args.l5_eval_mode}, ironplcc={ironplc_ver}", flush=True)
        t_start = time.perf_counter()
        counter = [0]
        lock = threading.Lock()
        pool = ResidentEvalPool(cli) if js_vm and args.l5_eval_mode == "batch" else None
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
                results = list(
                    ex.map(
                        lambda e: evaluate_one(
                            e, cli, ironplcc, ironplcvm, args.ironplc_profile,
                            js_vm, args.timeout, tmp_root, counter, lock, len(entries),
                            pool.eval if pool else None,
                        ),
                        entries,
                    )
                )
        finally:
            if pool:
                pool.close()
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
        "l5_eval_mode": args.l5_eval_mode if js_vm else "unavailable",
    }
    report, matrix = aggregate(results, wall_s, peak_rss_kib, meta)
    (args.out_dir / "stress-report.json").write_text(json.dumps(report, sort_keys=True, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    write_markdown_reports(report, args.out_dir)
    if args.save_matrix:
        args.save_matrix.parent.mkdir(parents=True, exist_ok=True)
        args.save_matrix.write_text(json.dumps(matrix, sort_keys=True, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    exit_code = 0
    if args.compare_matrix:
        regs = compare_matrix(args.compare_matrix, matrix)
        if regs:
            print(f"[stress] RATCHET REGRESSIONS ({len(regs)}):", file=sys.stderr)
            for line in regs[:30]:
                print(f"  - {line}", file=sys.stderr)
            exit_code = 1

    if report["meta"]["peak_child_rss_mb"] > args.max_rss_mb:
        print(f"[stress] RSS threshold exceeded: {report['meta']['peak_child_rss_mb']} > {args.max_rss_mb} MiB", file=sys.stderr)
        exit_code = 1
    if args.fail_on_l1_crash and (report["l1_crash_count"] > 0 or report["meta"]["total_timeouts"] > 0):
        exit_code = 1

    print(
        f"[stress] DONE v2 in {wall_s:.2f}s ({report['meta']['throughput_files_per_s']} files/s): "
        f"L1 crashes={report['l1_crash_count']}, timeouts={report['meta']['total_timeouts']}, "
        f"export_regressed_vs_raw={report['export_regressed_vs_raw_count']}, "
        f"funnel={report['funnel']}, L3={report['summary']['L3']}, L5={report['summary']['L5']}",
        flush=True,
    )
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())

