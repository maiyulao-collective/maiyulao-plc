#!/usr/bin/env python3
"""Unit tests for scripts/oracle/plc_assurance_oracle.py (no fake-green)."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ORACLE = Path(__file__).resolve().parents[1] / "plc_assurance_oracle.py"
sys.path.insert(0, str(ORACLE.parent))
import plc_assurance_oracle as mod  # noqa: E402


def _make_exec(path: Path, body: str) -> str:
    path.write_text("#!/usr/bin/env python3\n" + body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return str(path)


class OracleUnitTests(unittest.TestCase):
    def test_self_test(self) -> None:
        self.assertEqual(mod.self_test(), 0)

    def test_unavailable_ironplc_never_fakes_pass(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ok, rows = mod.run_differential_suite(Path("/bin/true"), Path(td), None, None)
            self.assertFalse(ok)
            self.assertTrue(rows)
            self.assertTrue(all(r["status"] == "unavailable" and r["verified_by"] == [] for r in rows))
            report = mod.build_report(metamorphic=[], differential=rows, ironplc_available=False)
            self.assertFalse(report["vendor_ide_tested"])
            self.assertEqual(report["charter_coverage"]["summary"]["pass"], 0)
            self.assertEqual(report["charter_coverage"]["summary"]["unavailable"], len(rows))

    def test_differential_detects_real_mismatch_and_match(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            fake_cli = _make_exec(
                d / "fake_cli",
                "import json, sys\n"
                "if sys.argv[1] == 'sim-run':\n"
                "    print(json.dumps({'traces': [{'state': {'Motor_Run': True}}, {'state': {'Motor_Run': True}}, {'state': {'Motor_Run': False}}, {'state': {'Motor_Run': False}}]}))\n"
                "    sys.exit(0)\n"
                "if sys.argv[1] == 'export-st':\n"
                "    out = sys.argv[sys.argv.index('-o') + 1]\n"
                "    open(out, 'w').write('PROGRAM Main END_PROGRAM\\n')\n"
                "    sys.exit(0)\n"
                "sys.exit(2)\n",
            )
            fake_cc = _make_exec(
                d / "fake_cc",
                "import sys\n"
                "out = sys.argv[sys.argv.index('--output') + 1]\n"
                "open(out, 'w').write('fake_iplc')\n",
            )
            # Case A: VM disagrees on scan 2 (FALSE != TRUE) -> MUST report fail!
            fake_vm_bad = _make_exec(
                d / "fake_vm_bad",
                "import sys\n"
                "scans = int(sys.argv[sys.argv.index('--scans') + 1])\n"
                "dump = sys.argv[sys.argv.index('--dump-vars') + 1]\n"
                "mr = 'TRUE' if scans == 1 else 'FALSE'\n"
                "open(dump, 'w').write(f'Inst0.Motor_Run: {mr}\\nInst0.Q_SR: TRUE\\nInst0.Q_RS: FALSE\\nInst0.CV_Out: 2\\nInst0.Q_Out: TRUE\\n')\n",
            )
            ok, rows_bad = mod.run_differential_suite(Path(fake_cli), d / "bad", fake_cc, fake_vm_bad)
            self.assertTrue(ok)
            by_id = {r["id"]: r for r in rows_bad}
            self.assertEqual(by_id["DIFF1_seal_in_motor"]["status"], "fail")
            self.assertIn("scan 2", by_id["DIFF1_seal_in_motor"]["detail"])
            self.assertEqual(by_id["DIFF4_ton_zero_pt"]["status"], "fail")  # scan 3 wanted FALSE

            # Case B: VM agrees across all scans -> PASS!
            fake_vm_ok = _make_exec(
                d / "fake_vm_ok",
                "import sys\n"
                "scans = int(sys.argv[sys.argv.index('--scans') + 1])\n"
                "dump = sys.argv[sys.argv.index('--dump-vars') + 1]\n"
                "mr = 'TRUE' if scans in (1, 2) else 'FALSE'\n"
                "q0 = 'TRUE' if scans in (1, 2, 5) else 'FALSE'\n"
                "open(dump, 'w').write(f'Inst0.Motor_Run: {mr}\\nInst0.Q_SR: TRUE\\nInst0.Q_RS: FALSE\\nInst0.CV_Out: 2\\nInst0.Q_Out: {q0}\\n')\n",
            )
            ok2, rows_ok = mod.run_differential_suite(Path(fake_cli), d / "good", fake_cc, fake_vm_ok)
            self.assertTrue(ok2)
            self.assertTrue(all(r["status"] == "pass" for r in rows_ok), rows_ok)

    def test_require_ironplc_exits_2_when_missing(self) -> None:
        env = dict(os.environ, PATH="/usr/bin:/bin")
        env.pop("IRONPLCC_BIN", None)
        env.pop("IRONPLCVM_BIN", None)
        with tempfile.TemporaryDirectory() as td:
            fake_cli = _make_exec(Path(td) / "cli", "import sys; sys.exit(0)\n")
            res = subprocess.run(
                [sys.executable, str(ORACLE), "--cli", fake_cli, "--require-ironplc"],
                env=env,
                text=True,
                capture_output=True,
            )
            self.assertEqual(res.returncode, 2)


if __name__ == "__main__":
    unittest.main()
