"""run_gates.py 离线单测（纯标准库 unittest，不联网、不需要 cargo 产物）。

用假的 ``maiyulao-plc`` / ``ironplcc`` / ``ironplcvm`` 脚本（Python 写的可执行文件）
驱动真实的子进程路径：超时、panic、结构化拒收、账本守恒、往返比对、L4 可用性与
L5 反编译回放（有无 js-vm 两种口径）、报告确定性。

运行：python3 -m unittest discover -s corpus/tests -v
"""

from __future__ import annotations

import io
import json
import os
import stat
import sys
import tempfile
import textwrap
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

CORPUS_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(CORPUS_DIR))

import run_gates as rg  # noqa: E402

POSIX = os.name == "posix"

# 假 CLI：按输入文件内容里的标记决定行为。
FAKE_CLI = r'''
import json, sys, time, pathlib
argv = sys.argv[1:]
if argv == ["--version"]:
    print("maiyulao-plc 0.0.0-fake"); sys.exit(0)
cmd = argv[0]
src = pathlib.Path(argv[1])
JS_VM = pathlib.Path(sys.argv[0]).with_name("JSVM").exists()
FP = "ab" * 32
text = src.read_text(encoding="utf-8", errors="replace")
def summary(t):
    s = {"name": "p", "source_format": "Fake", "global_tag_count": 1, "pou_count": 1,
         "pous": [{"name": "Main", "kind": "Program", "language": "St", "var_count": 1,
                   "canonical_text": "LOSSY" if "LOSSY" in t and "ROUNDTRIPPED" in t else "x := 1;"}],
         "warning_count": 0, "warnings": []}
    if "LEDGER_OK" in t:
        s["ledger"] = {"exact_preserved": 3, "unknown_bagged": 1, "degraded_or_dropped": [{"k": "a"}], "source_items_total": 5}
    if "LEDGER_BAD" in t:
        s["ledger"] = {"exact_preserved": 3, "unknown_bagged": 1, "degraded_or_dropped": [], "source_items_total": 5}
    return s
if "PANIC" in text:
    sys.stderr.write("thread 'main' panicked at crates/x.rs:1:1:\nboom\n"); sys.exit(101)
if "SLEEP" in text:
    time.sleep(30)
if "OOM" in text:
    sys.stderr.write("memory allocation of 99999999999 bytes failed\n"); sys.exit(134)
if "REJECT" in text:
    sys.stderr.write("error: failed to load %s: parse error\n" % src); sys.exit(2)
if cmd == "inspect":
    print(json.dumps(summary(text))); sys.exit(0)
if cmd == "eval":
    if not JS_VM:
        sys.stderr.write("error: failed to evaluate %s: TOOL_UNAVAILABLE: plc_eval needs the JS VM\n" % src); sys.exit(2)
    if "EVAL_CRASH" in text:
        sys.stderr.write("thread 'main' panicked at crates/plc-vm/src/engine.rs:1:1:\nboom\n"); sys.exit(101)
    if text.startswith("return 1;"):
        print(json.dumps({"value": 1, "logs": [], "return_bytes": 1, "projects": []})); sys.exit(0)
    fp = "cd" * 32 if "MISMATCH" in text else FP
    print(json.dumps({"value": {"id": 1}, "logs": [], "return_bytes": 9,
                      "projects": [{"id": 1, "name": "p", "dialect": "iec_strict", "semantic_fingerprint": fp, "freeze_error": None}]}))
    sys.exit(0)
if cmd == "decompile":
    if "DECOMPILE_FAIL" in text:
        sys.stderr.write("error: failed to decompile %s: BUDGET_EXCEEDED: decompile\n" % src); sys.exit(2)
    code = "const p = new plc.Project({ name: 'p' });\n" + ("// MISMATCH\n" if "MISMATCH" in text else "") + ("// EVAL_CRASH\n" if "EVAL_CRASH" in text else "") + "return { id: p.id };\n"
    pathlib.Path(argv[argv.index("-o") + 1]).write_text(code, encoding="utf-8")
    unsupported = [{"code": "UNSUPPORTED_CONSTRUCT", "path": "project", "reason": "x"}] if "MISMATCH" in text else []
    print(json.dumps({"snapshot_version": "maiyulao-plc/decompile/v1", "dialect": "iec_strict",
                      "meta": {"semantic_fingerprint": FP}, "pous": [], "tags": [], "code": code,
                      "loss_report": {"fingerprint_exact": not unsupported, "unsupported": unsupported, "not_preserved": []}}))
    sys.exit(0)
out = pathlib.Path(argv[argv.index("-o") + 1])
if cmd == "convert":
    out.write_text(text + "\nROUNDTRIPPED\n", encoding="utf-8"); print("{}"); sys.exit(0)
if cmd == "export-st":
    out.write_text("PROGRAM Main\nVAR x : INT; END_VAR\nx := 1;\nEND_PROGRAM\n" + ("BADST" if "EXPORT_BAD" in text else ""), encoding="utf-8")
    print("{}"); sys.exit(0)
sys.exit(2)
'''

FAKE_IRONPLCC = r'''
import sys, pathlib
a = sys.argv[1:]
if a == ["version"]:
    print("ironplcc version 0.267.0-fake"); sys.exit(0)
src = pathlib.Path(a[1]).read_text(encoding="utf-8")
if a[0] == "check":
    sys.exit(1 if "BADST" in src else 0)
if "BADST" in src:
    sys.stderr.write("error[P0002]: Syntax error in %s\n" % a[1]); sys.exit(1)
if "NOPROGRAM" in src:
    sys.stderr.write("error[P4020]: Source does not contain a PROGRAM declaration\n"); sys.exit(1)
pathlib.Path(a[a.index("--output") + 1]).write_bytes(b"IPLC")
sys.exit(0)
'''

FAKE_IRONPLCVM = r'''
import sys
a = sys.argv[1:]
if a == ["version"]:
    print("ironplcvm version 0.267.0-fake"); sys.exit(0)
assert a[0] == "run" and "--scans" in a
sys.exit(0)
'''


def _write_exe(path: Path, body: str) -> Path:
    path.write_text(f"#!{sys.executable}\n" + textwrap.dedent(body), encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


@unittest.skipUnless(POSIX, "假可执行脚本依赖 POSIX shebang")
class GatesHarness(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        bins = self.root / "bin"
        bins.mkdir()
        self.cli = _write_exe(bins / "maiyulao-plc", FAKE_CLI)
        self.cc = _write_exe(bins / "ironplcc", FAKE_IRONPLCC)
        self.vm = _write_exe(bins / "ironplcvm", FAKE_IRONPLCVM)
        self.fixtures = self.root / "fixtures"
        self.fixtures.mkdir()
        self.corpus = self.root / "data"  # 默认不存在

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def add(self, name: str, text: str, root: Path = None) -> Path:
        p = (root or self.fixtures) / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text, encoding="utf-8")
        return p

    def run_main(self, *extra: str, iron: bool = True, vm: bool = True):
        args = [
            "--cli", str(self.cli),
            "--fixtures-dir", str(self.fixtures),
            "--corpus-dir", str(self.corpus),
            "--timeout", "5",
            "--max-memory-mb", "0",
        ]
        if iron:
            args += ["--ironplcc", str(self.cc)]
            args += ["--ironplcvm", str(self.vm) if vm else str(self.root / "missing-vm")]
        else:
            args += ["--no-ironplc"]
        args += list(extra)
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = rg.main(args)
        text = out.getvalue()
        report = json.loads(text) if text.strip() else None
        return code, report, text, err.getvalue()

    def file(self, report, fid):
        return next(f for f in report["files"] if f["id"] == fid)

    # ---------------------------------------------------------------- schema

    def test_report_schema_and_per_file_gates(self) -> None:
        self.add("a.st", "PROGRAM Main END_PROGRAM")
        self.add("b.xml", "<project/>")
        self.add("x.scenario.json", "{}")  # 场景脚本不是工程，排除
        code, rep, _, _ = self.run_main()
        self.assertEqual(code, rg.EXIT_OK)
        for key in ("schema_version", "report_kind", "spec_ref", "config", "tools", "gates",
                    "inputs", "files", "summary", "failures", "exit_code"):
            self.assertIn(key, rep)
        self.assertEqual(rep["schema_version"], rg.REPORT_SCHEMA_VERSION)
        self.assertEqual(rep["report_kind"], "maiyulao-plc-corpus-gates")
        self.assertEqual([f["id"] for f in rep["files"]], ["fixtures/a.st", "fixtures/b.xml"])
        for f in rep["files"]:
            self.assertEqual(set(f), {"id", "format", "L1", "L2", "L3", "L4", "L5"})
            for g in rg.GATES:
                self.assertIn("status", f[g])
        self.assertEqual(set(rep["summary"]), set(rg.GATES))
        self.assertEqual(rep["inputs"]["skipped_unsupported_by_suffix"], {".json": 1})
        corpus_root = next(r for r in rep["inputs"]["roots"] if r["label"] == "corpus")
        self.assertFalse(corpus_root["present"])  # 未下载语料 → 如实跳过，不报红
        self.assertEqual(rep["tools"]["ironplcc"]["version"], "ironplcc version 0.267.0-fake")

    # ------------------------------------------------------------------- L5

    def enable_js_vm(self) -> None:
        (self.cli.parent / "JSVM").write_text("", encoding="utf-8")

    def test_l5_without_js_vm_reports_decompiled_no_js_vm_never_pass(self) -> None:
        self.add("a.st", "x")
        self.add("b.xml", "<project/>")
        self.add("c.st", "REJECT")
        code, rep, _, _ = self.run_main("--strict")
        self.assertEqual(code, rg.EXIT_OK)
        g = rep["gates"]["L5"]
        self.assertTrue(g["available"])
        self.assertFalse(g["js_vm"])
        self.assertEqual(g["probe"], {"js_vm": False, "probe": "tool_unavailable"})
        for fid in ("fixtures/a.st", "fixtures/b.xml"):
            l5 = self.file(rep, fid)["L5"]
            self.assertEqual(l5["status"], "decompiled_no_js_vm")
            self.assertFalse(l5["replayed"])
            self.assertEqual(l5["fingerprint"], "ab" * 32)
            self.assertTrue(l5["fingerprint_exact_claimed"])
            self.assertEqual(l5["method"], "decompile_eval_fingerprint")
        self.assertEqual(self.file(rep, "fixtures/c.st")["L5"]["status"], "skipped")
        self.assertEqual(rep["summary"]["L5"], {"decompiled_no_js_vm": 2, "skipped": 1})
        self.assertNotIn("pass", rep["summary"]["L5"])

    def test_l5_full_roundtrip_with_js_vm(self) -> None:
        self.enable_js_vm()
        self.add("a.st", "x")
        self.add("m.st", "MISMATCH")
        self.add("d.st", "DECOMPILE_FAIL")
        self.add("e.st", "EVAL_CRASH")
        code, rep, _, _ = self.run_main()
        self.assertEqual(code, rg.EXIT_OK)  # L5 不是默认硬门禁
        self.assertTrue(rep["gates"]["L5"]["js_vm"])
        ok = self.file(rep, "fixtures/a.st")["L5"]
        self.assertEqual(ok["status"], "pass")
        self.assertTrue(ok["replayed"])
        self.assertEqual(ok["replayed_fingerprint"], ok["fingerprint"])
        mm = self.file(rep, "fixtures/m.st")["L5"]
        self.assertEqual((mm["status"], mm["stage"], mm["outcome"]), ("fail", "compare", "fingerprint_mismatch"))
        self.assertFalse(mm["fingerprint_exact_claimed"])
        self.assertEqual(mm["unsupported_count"], 1)
        df = self.file(rep, "fixtures/d.st")["L5"]
        self.assertEqual((df["status"], df["stage"], df["exit_code"]), ("fail", "decompile", 2))
        self.assertIn("BUDGET_EXCEEDED", df["detail"])
        self.assertNotIn(str(self.root), df["detail"])
        ec = self.file(rep, "fixtures/e.st")["L5"]
        self.assertEqual((ec["status"], ec["stage"], ec["outcome"]), ("fail", "eval", "panic"))
        self.assertEqual(rep["summary"]["L5"], {"fail": 3, "pass": 1})
        # --strict 把 L5 失败计入退出码。
        code, rep, _, _ = self.run_main("--strict")
        self.assertEqual(code, rg.EXIT_GATE_FAILED)
        self.assertIn({"file": "fixtures/m.st", "gate": "L5", "outcome": "fingerprint_mismatch"}, rep["failures"])
        self.assertIn("L5", rep["config"]["hard_gates"])

    # ------------------------------------------------------------------- L4

    def test_l4_honest_unavailable_without_ironplcc(self) -> None:
        self.add("a.st", "x")
        code, rep, _, _ = self.run_main(iron=False)
        self.assertEqual(code, rg.EXIT_OK)
        l4 = self.file(rep, "fixtures/a.st")["L4"]
        self.assertEqual(l4["status"], "unavailable")
        self.assertIs(l4["available"], False)
        self.assertNotIn("compiled", l4)
        self.assertFalse(rep["gates"]["L4"]["available"])
        self.assertFalse(rep["tools"]["ironplcc"]["available"])

    def test_l4_missing_explicit_path_is_unavailable(self) -> None:
        self.add("a.st", "x")
        out = io.StringIO()
        with redirect_stdout(out), redirect_stderr(io.StringIO()):
            rg.main(["--cli", str(self.cli), "--fixtures-dir", str(self.fixtures),
                     "--corpus-dir", str(self.corpus), "--ironplcc", str(self.root / "nope"),
                     "--max-memory-mb", "0"])
        l4 = json.loads(out.getvalue())["files"][0]["L4"]
        self.assertEqual((l4["status"], l4["available"]), ("unavailable", False))

    def test_l4_compiles_and_runs_with_both_tools(self) -> None:
        self.add("a.st", "PROGRAM Main END_PROGRAM")
        self.add("b.xml", "<project/>")
        _, rep, _, _ = self.run_main("--scans", "3")
        a = self.file(rep, "fixtures/a.st")["L4"]
        self.assertEqual((a["status"], a["compiled"], a["ran"], a["scans"]), ("pass", True, True, 3))
        b = self.file(rep, "fixtures/b.xml")["L4"]
        self.assertEqual(b["st_source"], "maiyulao-plc export-st")
        self.assertEqual(b["status"], "pass")

    def test_l4_vm_missing_reports_compile_only(self) -> None:
        self.add("a.st", "x")
        _, rep, _, _ = self.run_main(vm=False)
        l4 = self.file(rep, "fixtures/a.st")["L4"]
        self.assertEqual(l4["status"], "compiled_vm_unavailable")
        self.assertIsNone(l4["ran"])
        self.assertFalse(l4["vm_available"])

    def test_l4_compile_error_and_no_program_fallback(self) -> None:
        self.add("bad.st", "BADST")
        self.add("lib.st", "NOPROGRAM")
        self.add("exp.xml", "EXPORT_BAD")
        code, rep, _, _ = self.run_main()
        self.assertEqual(code, rg.EXIT_OK)  # 非 strict：L4 失败只计分
        bad = self.file(rep, "fixtures/bad.st")["L4"]
        self.assertEqual((bad["status"], bad["outcome"]), ("fail", "compile_error"))
        lib = self.file(rep, "fixtures/lib.st")["L4"]
        self.assertEqual(lib["status"], "checked_no_program")
        self.assertIs(lib["compiled"], False)
        self.assertIsNone(lib["ran"])
        self.assertEqual(self.file(rep, "fixtures/exp.xml")["L4"]["status"], "fail")
        code, rep, _, _ = self.run_main("--strict")
        self.assertEqual(code, rg.EXIT_GATE_FAILED)
        self.assertIn({"file": "fixtures/bad.st", "gate": "L4", "outcome": "compile_error"}, rep["failures"])

    def test_l4_stages_non_utf8_txt_as_st(self) -> None:
        p = self.fixtures / "OSCAT.TXT"
        original = "PROGRAM Main (* caf\xe9 *) END_PROGRAM".encode("latin-1")
        p.write_bytes(original)
        _, rep, _, _ = self.run_main()
        f = self.file(rep, "fixtures/OSCAT.TXT")
        self.assertEqual(f["format"], "st-text-export")
        self.assertEqual(f["L4"]["st_staging"], "transcoded_iso-8859-1_to_utf-8")
        self.assertEqual(f["L4"]["status"], "pass")
        self.assertEqual(p.read_bytes(), original)  # 原件未动

    # ------------------------------------------------------------------- L1

    def test_l1_timeout_is_hard_failure_and_killed(self) -> None:
        self.add("slow.st", "SLEEP")
        self.add("ok.st", "x")
        t0 = time.monotonic()
        code, rep, _, _ = self.run_main("--timeout", "1", iron=False)
        self.assertLess(time.monotonic() - t0, 20)  # 没有等满 sleep(30)
        self.assertEqual(code, rg.EXIT_GATE_FAILED)
        l1 = self.file(rep, "fixtures/slow.st")["L1"]
        self.assertEqual((l1["status"], l1["outcome"], l1["timeout_s"]), ("fail", "timeout", 1.0))
        self.assertEqual(self.file(rep, "fixtures/slow.st")["L2"]["status"], "skipped")
        self.assertEqual(self.file(rep, "fixtures/ok.st")["L1"]["status"], "pass")
        self.assertEqual(rep["failures"], [{"file": "fixtures/slow.st", "gate": "L1", "outcome": "timeout"}])

    def test_l1_panic_and_oom_fail_but_structured_reject_passes(self) -> None:
        self.add("p.st", "PANIC")
        self.add("m.st", "OOM")
        self.add("r.st", "REJECT")
        code, rep, _, _ = self.run_main(iron=False)
        self.assertEqual(code, rg.EXIT_GATE_FAILED)
        self.assertEqual(self.file(rep, "fixtures/p.st")["L1"]["outcome"], "panic")
        self.assertEqual(self.file(rep, "fixtures/m.st")["L1"]["outcome"], "oom")
        r = self.file(rep, "fixtures/r.st")["L1"]
        self.assertEqual((r["status"], r["outcome"], r["exit_code"]), ("pass", "rejected", 2))
        self.assertIn("<input:fixtures/r.st>", r["detail"])  # 绝对路径被清洗

    def test_runner_real_timeout_kills(self) -> None:
        runner = rg.make_runner(0)
        t0 = time.monotonic()
        res = runner([sys.executable, "-c", "import time; time.sleep(30)"], 0.5)
        self.assertTrue(res.timed_out)
        self.assertLess(time.monotonic() - t0, 10)
        self.assertEqual(rg.classify_crash(res), "timeout")
        res = runner([str(self.root / "does-not-exist")], 1)
        self.assertFalse(res.started)
        self.assertEqual(rg.classify_crash(res), "spawn_error")

    # ------------------------------------------------------------------- L2

    def test_l2_ledger_statuses(self) -> None:
        self.add("ok.st", "LEDGER_OK")
        self.add("bad.st", "LEDGER_BAD")
        self.add("none.st", "x")
        _, rep, _, _ = self.run_main(iron=False)
        ok = self.file(rep, "fixtures/ok.st")["L2"]
        self.assertEqual(ok["status"], "pass")
        self.assertEqual(ok["ledgers"][0]["degraded_or_dropped"], 1)
        self.assertEqual(self.file(rep, "fixtures/bad.st")["L2"]["status"], "fail")
        self.assertEqual(self.file(rep, "fixtures/none.st")["L2"]["status"], "unsupported_by_cli")

    def test_check_ledger_edges(self) -> None:
        self.assertTrue(rg.check_ledger({"exact_preserved": 0, "unknown_bagged": 0, "degraded_or_dropped": [], "source_items_total": 0})[0])
        self.assertTrue(rg.check_ledger({"exact_preserved": 1, "unknown_bagged": 0, "degraded_or_dropped": 2, "source_items_total": 3})[0])
        self.assertFalse(rg.check_ledger({"exact_preserved": True, "unknown_bagged": 0, "degraded_or_dropped": [], "source_items_total": 1})[0])
        self.assertFalse(rg.check_ledger({"exact_preserved": -1, "unknown_bagged": 1, "degraded_or_dropped": [], "source_items_total": 0})[0])
        self.assertFalse(rg.check_ledger({"exact_preserved": 1, "unknown_bagged": 0, "degraded_or_dropped": None, "source_items_total": 1})[0])

    # ------------------------------------------------------------------- L3

    def test_l3_roundtrip_pass_mismatch_and_skip(self) -> None:
        self.add("same.xml", "<project/>")
        self.add("lossy.xml", "<project>LOSSY</project>")
        self.add("a.st", "x")
        code, rep, _, _ = self.run_main(iron=False)
        self.assertEqual(code, rg.EXIT_OK)
        same = self.file(rep, "fixtures/same.xml")["L3"]
        self.assertEqual((same["status"], same["method"], same["fingerprint_available"]), ("pass", "inspect_projection", False))
        lossy = self.file(rep, "fixtures/lossy.xml")["L3"]
        self.assertEqual((lossy["status"], lossy["outcome"]), ("fail", "mismatch"))
        self.assertEqual(lossy["diffs"], ["pou Main: canonical_text differs"])
        self.assertEqual(self.file(rep, "fixtures/a.st")["L3"]["status"], "skipped")
        code, _, _, _ = self.run_main("--strict", iron=False)
        self.assertEqual(code, rg.EXIT_GATE_FAILED)

    # ------------------------------------------------------- determinism / IO

    def test_output_is_deterministic_and_path_free(self) -> None:
        self.add("b.xml", "<project/>")
        self.add("a.st", "REJECT")
        self.add("sub/c.st", "x")
        _, _, t1, _ = self.run_main()
        _, _, t2, _ = self.run_main()
        self.assertEqual(t1, t2)
        self.assertNotIn(str(self.root), t1)
        self.assertNotIn(tempfile.gettempdir() + "/plc-gates-", t1)
        rep = json.loads(t1)
        self.assertEqual(t1, rg.dumps_report(rep))  # sort_keys + 固定缩进
        self.assertEqual([f["id"] for f in rep["files"]], ["fixtures/a.st", "fixtures/b.xml", "fixtures/sub/c.st"])

    def test_out_file_and_summary_line(self) -> None:
        self.add("a.st", "x")
        out = self.root / "reports" / "r.json"
        code, rep, stdout, stderr = self.run_main("--out", str(out))
        self.assertEqual(code, rg.EXIT_OK)
        self.assertIsNone(rep)
        self.assertEqual(stdout, "")
        self.assertIn("corpus gates:", stderr)
        self.assertEqual(json.loads(out.read_text(encoding="utf-8"))["exit_code"], 0)

    def test_lock_json_index_and_corpus_root(self) -> None:
        self.corpus.mkdir()
        self.add("src1/a.st", "x", root=self.corpus)
        self.add("src1/pkg.zip.d/inner/b.xml", "<project/>", root=self.corpus)
        self.add("src1/stray.st", "x", root=self.corpus)  # 不在 LOCK 里 → 不枚举
        (self.corpus / "LOCK.json").write_text(json.dumps({"artifacts": {
            "src1/a.st": {"extracted": None},
            "src1/pkg.zip": {"extracted": {"dir": "src1/pkg.zip.d", "members": 1}},
            "../escape": {"extracted": {"dir": "../../etc"}},
        }}), encoding="utf-8")
        _, rep, _, _ = self.run_main("--no-fixtures", iron=False)
        self.assertEqual([f["id"] for f in rep["files"]], ["corpus/src1/a.st", "corpus/src1/pkg.zip.d/inner/b.xml"])
        root = rep["inputs"]["roots"][0]
        self.assertEqual((root["label"], root["indexed_by"], root["present"]), ("corpus", "LOCK.json", True))

    def test_max_files(self) -> None:
        for n in "abc":
            self.add(f"{n}.st", "x")
        _, rep, _, _ = self.run_main("--max-files", "2", iron=False)
        self.assertEqual(len(rep["files"]), 2)
        self.assertTrue(rep["inputs"]["truncated_by_max_files"])

    def test_empty_inputs_is_ok(self) -> None:
        code, rep, _, _ = self.run_main(iron=False)
        self.assertEqual(code, rg.EXIT_OK)
        self.assertEqual(rep["files"], [])
        self.assertEqual(rep["summary"], {g: {} for g in rg.GATES})

    # ------------------------------------------------------------ exit codes

    def test_usage_errors_exit_2(self) -> None:
        err = io.StringIO()
        with redirect_stderr(err), redirect_stdout(io.StringIO()):
            self.assertEqual(rg.main(["--cli", str(self.root / "missing")]), rg.EXIT_USAGE)
            self.assertEqual(rg.main(["--cli", str(self.cli), "--timeout", "0"]), rg.EXIT_USAGE)
            self.assertEqual(rg.main(["--cli", str(self.cli), "--scans", "0"]), rg.EXIT_USAGE)
            self.assertEqual(rg.main(["--bogus-flag"]), rg.EXIT_USAGE)


class PureHelpers(unittest.TestCase):
    def test_classify_suffixes(self) -> None:
        self.assertEqual(rg.classify(Path("x/OSCAT_BASIC_335.TXT")), "st-text-export")
        self.assertEqual(rg.classify(Path("motor.L5X")), "l5x")
        self.assertEqual(rg.classify(Path("a.TcGVL")), "twincat-xml")
        self.assertIsNone(rg.classify(Path("LOCK.json")))
        self.assertIsNone(rg.classify(Path("m.scenario.json")))
        self.assertIsNone(rg.classify(Path("medium.jsonl")))
        self.assertIsNone(rg.classify(Path("README")))

    def test_classify_crash(self) -> None:
        P = rg.ProcResult
        self.assertIsNone(rg.classify_crash(P(True, 0, "", "")))
        self.assertIsNone(rg.classify_crash(P(True, 2, "", "error: x")))
        self.assertEqual(rg.classify_crash(P(True, 101, "", "")), "panic")
        self.assertEqual(rg.classify_crash(P(True, -9, "", "")), "signal")
        self.assertEqual(rg.classify_crash(P(True, -6, "", "memory allocation of 8 bytes failed")), "oom")
        self.assertEqual(rg.classify_crash(P(True, 7, "", "")), "unexpected_exit")
        self.assertEqual(rg.classify_crash(P(True, None, "", "", timed_out=True)), "timeout")

    def test_scrubber_strips_ansi_paths_and_truncates(self) -> None:
        s = rg.Scrubber()
        s.add(Path("/abs/work"), "<tmp>")
        self.assertEqual(s("\x1b[1m\x1b[38;5;9merror\x1b[0m at /abs/work/x.st"), "error at <tmp>/x.st")
        long = s("a" * (rg.DETAIL_MAX_CHARS + 5))
        self.assertTrue(long.endswith("…(+5 chars)"))

    def test_projection_order_independent(self) -> None:
        a = {"global_tag_count": 0, "pous": [{"name": "B", "kind": "k", "language": "l", "var_count": 0, "canonical_text": ""},
                                              {"name": "A", "kind": "k", "language": "l", "var_count": 0, "canonical_text": ""}]}
        b = {"global_tag_count": 0, "pous": list(reversed(a["pous"]))}
        self.assertEqual(rg.diff_projection(rg.pou_projection(a), rg.pou_projection(b)), [])
        c = {"global_tag_count": 1, "pous": a["pous"][:1]}
        self.assertEqual(rg.diff_projection(rg.pou_projection(a), rg.pou_projection(c)),
                         ["global_tag_count 0 -> 1", "pou A: dropped"])


if __name__ == "__main__":
    unittest.main()
