"""stress_benchmark.py 常驻 L5 eval worker（`eval --batch -`，Issue #25）离线单测。

用 Python 写的假 ``maiyulao-plc`` 模拟批处理协议（每行一个脚本路径 → 每行一条 JSON
记录），覆盖：成功、脚本级失败（含 100 KB 上游上限文案透传）、超时与崩溃后自动重启、
按线程复用、回收后计入子进程，以及与单进程 ``run_cmd`` 口径一致的返回元组。

运行：python3 -m unittest discover -s corpus/tests -v
"""

from __future__ import annotations

import json
import os
import stat
import sys
import tempfile
import textwrap
import threading
import unittest
from pathlib import Path

CORPUS_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(CORPUS_DIR))

import stress_benchmark as sb  # noqa: E402

POSIX = os.name == "posix"

FAKE_BATCH_CLI = r'''
import json, os, sys, time, pathlib
assert sys.argv[1:] == ["eval", "--batch", "-"], sys.argv
pathlib.Path(sys.argv[0]).with_name("spawns").open("a").write(f"{os.getpid()}\n")
seq = 0
for line in sys.stdin:
    path = line.strip()
    if not path:
        continue
    seq += 1
    text = pathlib.Path(path).read_text()
    if "HANG" in text:
        time.sleep(60)
    if "CRASH" in text:
        sys.stderr.write("thread 'main' panicked at src/x.rs:1:1\n"); sys.stderr.flush()
        os._exit(101)
    if "BIG" in text:
        rec = {"seq": seq, "script": path, "exit_code": 2, "error_code": "INVALID_ARGS",
               "message": "failed to evaluate: JS VM: TS_PROGRAM source exceeds 100000 bytes"}
    elif "WRONG" in text:
        rec = {"seq": seq, "script": "/elsewhere.js", "exit_code": 0, "report": {}}
    else:
        rec = {"seq": seq, "script": path, "exit_code": 0,
               "report": {"value": seq, "projects": [{"id": 1, "semantic_fingerprint": text.strip()}]}}
    sys.stdout.write(json.dumps(rec) + "\n"); sys.stdout.flush()
'''


@unittest.skipUnless(POSIX, "needs POSIX select/process groups")
class ResidentEvalTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.dir = Path(self._td.name)
        self.cli = self.dir / "maiyulao-plc"
        self.cli.write_text(f"#!{sys.executable}\n" + textwrap.dedent(FAKE_BATCH_CLI), encoding="utf-8")
        self.cli.chmod(self.cli.stat().st_mode | stat.S_IEXEC)

    def tearDown(self) -> None:
        self._td.cleanup()

    def script(self, name: str, body: str) -> Path:
        p = self.dir / name
        p.write_text(body, encoding="utf-8")
        return p

    def spawns(self) -> int:
        f = self.dir / "spawns"
        return len(f.read_text().split()) if f.exists() else 0

    def test_reuses_one_process_and_matches_run_cmd_tuple(self) -> None:
        w = sb.ResidentEval(self.cli, max_mem_mb=0)
        try:
            a = self.script("a.js", "fp-a")
            b = self.script("b.js", "fp-b")
            for i, (p, fp) in enumerate([(a, "fp-a"), (b, "fp-b"), (a, "fp-a")], start=1):
                rc, out, err, to, ms = w.eval(p, 10.0)
                self.assertEqual((rc, err, to), (0, "", False))
                self.assertGreaterEqual(ms, 0.0)
                rep = json.loads(out)
                self.assertEqual(rep["projects"][0]["semantic_fingerprint"], fp)
                self.assertEqual(rep["value"], i)
            self.assertEqual(self.spawns(), 1)
        finally:
            w.close()
        self.assertIsNone(w.proc)

    def test_script_failure_keeps_worker_and_passes_upstream_limit_text(self) -> None:
        w = sb.ResidentEval(self.cli, max_mem_mb=0)
        try:
            rc, out, err, to, _ms = w.eval(self.script("big.js", "BIG"), 10.0)
            self.assertEqual((rc, out, to), (2, "", False))
            self.assertIn(sb.UPSTREAM_LIMIT_L5_SUBSTR, err)
            self.assertIsNone(sb.classify_crash(rc, err, to))
            rc, _o, _e, _to, _ms = w.eval(self.script("ok.js", "fp"), 10.0)
            self.assertEqual(rc, 0)
            self.assertEqual(self.spawns(), 1)
        finally:
            w.close()

    def test_timeout_and_crash_restart_the_worker(self) -> None:
        w = sb.ResidentEval(self.cli, max_mem_mb=0)
        try:
            rc, out, err, to, _ms = w.eval(self.script("hang.js", "HANG"), 0.5)
            self.assertTrue(to)
            self.assertEqual(sb.classify_crash(rc, err, to), "timeout")
            self.assertIsNone(w.proc)
            rc, out, err, to, _ms = w.eval(self.script("crash.js", "CRASH"), 10.0)
            self.assertFalse(to)
            self.assertEqual(sb.classify_crash(rc, err, to), "panic")
            rc, out, _e, _to, _ms = w.eval(self.script("ok.js", "fp"), 10.0)
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(out)["value"], 1, "a restarted worker starts a new batch")
            self.assertEqual(self.spawns(), 3)
        finally:
            w.close()

    def test_record_for_another_script_is_rejected(self) -> None:
        w = sb.ResidentEval(self.cli, max_mem_mb=0)
        try:
            rc, out, err, _to, _ms = w.eval(self.script("w.js", "WRONG"), 10.0)
            self.assertEqual((rc, out), (2, ""))
            self.assertIn("invalid batch record", err)
            self.assertIsNone(w.proc)
        finally:
            w.close()

    def test_pool_gives_each_thread_its_own_worker(self) -> None:
        pool = sb.ResidentEvalPool(self.cli, max_mem_mb=0)
        p = self.script("a.js", "fp")
        results = []
        lock = threading.Lock()

        def job() -> None:
            for _ in range(3):
                r = pool.eval(p, 10.0)
                with lock:
                    results.append(r[0])

        threads = [threading.Thread(target=job) for _ in range(2)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        pool.close()
        self.assertEqual(results, [0] * 6)
        self.assertEqual(self.spawns(), 2)


if __name__ == "__main__":
    unittest.main()
