"""stress_benchmark.py `L4_export_project`（TwinCAT 按工程聚合，Issue #23）离线单测。

用 Python 写的假 ``ironplcc`` 模拟多文件编译单元：文件里含 ``BAD`` 时在该文件的行号上报
``P2008``，含 ``OOP`` 时报上游 ``P9999``，全部文件都不含 ``PROGRAM`` 时 ``compile`` 报
``P4020``。覆盖：工程根判定（``.plcproj`` 优先，其次 ``DUTs``/``GVLs``/``POUs`` 目录）、
单文件工程不聚合、``DUT -> GVL -> POU`` 编译顺序、坏文件按首个诊断隔离（带导出行号）后
其余文件重编、导入/导出失败的文件编译前隔离、隔离上限，以及报表与逐文件漏斗分离。

运行：python3 -m unittest discover -s corpus/tests -v
"""

from __future__ import annotations

import json
import os
import stat
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

CORPUS_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(CORPUS_DIR))

import stress_benchmark as sb  # noqa: E402

POSIX = os.name == "posix"

FAKE_IRONPLCC = r'''
import pathlib, sys
args = sys.argv[1:]
cmd = args[0]
files, out, i = [], None, 1
while i < len(args):
    if args[i] in ("--output", "--profile"):
        if args[i] == "--output":
            out = args[i + 1]
        i += 2
        continue
    files.append(args[i]); i += 1
pathlib.Path(sys.argv[0]).with_name("calls.log").open("a").write(cmd + " " + " ".join(pathlib.Path(f).name for f in files) + "\n")
for f in files:
    for n, line in enumerate(pathlib.Path(f).read_text().splitlines(), start=1):
        for token, code in (("BAD", "P2008"), ("OOP", "P9999")):
            if token in line:
                print(f"error[{code}]: problem\n   \u250c\u2500 {f}:{n}:5\n", file=sys.stderr)
                sys.exit(1)
if not any("PROGRAM" in pathlib.Path(f).read_text() for f in files):
    if cmd == "compile":
        print("error[P4020]: no PROGRAM", file=sys.stderr); sys.exit(1)
    sys.exit(0)
pathlib.Path(out).write_bytes(b"iplc")
'''


def _exe(path: Path, body: str) -> Path:
    path.write_text(f"#!{sys.executable}\n" + textwrap.dedent(body), encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IEXEC)
    return path


@unittest.skipUnless(POSIX, "needs POSIX executables")
class ProjectAggregationTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.root = Path(self._td.name)
        self.cc = _exe(self.root / "ironplcc", FAKE_IRONPLCC)
        self.corpus = self.root / "corpus"
        self.exports = self.root / "exports"
        self.exports.mkdir()
        self.tmp = self.root / "tmp"
        self.tmp.mkdir()

    def tearDown(self) -> None:
        self._td.cleanup()

    def put(self, rel: str, text: str = "x") -> Path:
        p = self.corpus / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text, encoding="utf-8")
        return p

    def entry(self, rel: str) -> dict:
        p = self.corpus / rel
        return {"id": rel, "path": p, "format": sb.EXT_TO_FORMAT[p.suffix.lower()], "source_id": rel.split("/")[0], "size_bytes": 1}

    def result(self, e: dict, exported: str | None, has_program: bool = False) -> dict:
        res = {"id": e["id"], "format": e["format"], "funnel_stage": "imported",
               "L1": {"status": "pass", "outcome": "imported", "has_program": has_program},
               "L4_export": {"stage": "semantic_fail", "status": "fail", "first_code": "P2008"}}
        if exported is None:
            res["L4_export"] = {"stage": "imported", "status": "fail", "first_code": "export_error"}
        else:
            kept = self.exports / f"{sb.entry_index(e)}.st"
            kept.write_text(exported, encoding="utf-8")
            res[sb.PROJECT_EXPORT_KEY] = str(kept)
        return res

    def calls(self) -> list[str]:
        log = self.root / "calls.log"
        return log.read_text().splitlines() if log.exists() else []

    def test_project_root_prefers_plcproj_then_twincat_folders(self) -> None:
        a = self.put("src/Sol/Proj/POUs/Sub/A.TcPOU")
        self.put("src/Sol/Proj/DUTs/B.TcDUT")
        self.assertEqual(sb.twincat_project_root(a, self.corpus), self.corpus / "src/Sol/Proj")
        self.put("src/Sol/Proj.plcproj")
        self.assertEqual(sb.twincat_project_root(a, self.corpus), self.corpus / "src/Sol")
        lone = self.put("other/dir/C.TcPOU")
        self.assertEqual(sb.twincat_project_root(lone, self.corpus), self.corpus / "other/dir")

    def test_grouping_orders_dut_gvl_pou_and_skips_single_file_trees(self) -> None:
        for rel in ("p/POUs/MAIN.TcPOU", "p/GVLs/G.TcGVL", "p/DUTs/T.TcDUT", "solo/X.TcPOU", "p/POUs/a.st"):
            self.put(rel)
        entries = [self.entry(r) for r in ("p/POUs/MAIN.TcPOU", "p/GVLs/G.TcGVL", "p/DUTs/T.TcDUT", "solo/X.TcPOU", "p/POUs/a.st")]
        groups = sb.group_twincat_projects(entries, self.corpus)
        self.assertEqual(list(groups), ["p"])
        self.assertEqual([e["id"] for e in groups["p"]], ["p/DUTs/T.TcDUT", "p/GVLs/G.TcGVL", "p/POUs/MAIN.TcPOU"])

    def _project(self, max_isolations: int = 8):
        rels = ["p/DUTs/T.TcDUT", "p/GVLs/G.TcGVL", "p/POUs/Broken.TcPOU", "p/POUs/MAIN.TcPOU", "p/POUs/NoExport.TcPOU"]
        for r in rels:
            self.put(r)
        entries = [self.entry(r) for r in rels]
        by_id = {
            "p/DUTs/T.TcDUT": self.result(entries[0], "TYPE T : INT; END_TYPE\n"),
            "p/GVLs/G.TcGVL": self.result(entries[1], "VAR_GLOBAL g : T; END_VAR\n"),
            "p/POUs/Broken.TcPOU": self.result(entries[2], "FUNCTION_BLOCK FB\nVAR\n  x : BAD;\nEND_VAR\nEND_FUNCTION_BLOCK\n"),
            "p/POUs/MAIN.TcPOU": self.result(entries[3], "PROGRAM MAIN\nEND_PROGRAM\n", has_program=True),
            "p/POUs/NoExport.TcPOU": self.result(entries[4], None),
        }
        groups = sb.group_twincat_projects(entries, self.corpus)
        return sb.evaluate_project("p", groups["p"], by_id, self.cc, None, "codesys", 20.0, self.tmp, max_isolations), by_id

    def test_bad_file_is_isolated_with_line_and_rest_recompiles(self) -> None:
        proj, by_id = self._project()
        recs = proj["file_records"]
        self.assertEqual(recs["p/POUs/Broken.TcPOU"]["role"], "isolated_by_diagnostic")
        self.assertEqual(recs["p/POUs/Broken.TcPOU"]["first_code"], "P2008")
        self.assertEqual(recs["p/POUs/Broken.TcPOU"]["export_line"], 3)
        self.assertEqual(recs["p/POUs/NoExport.TcPOU"]["role"], "isolated_before_compile")
        for fid in ("p/DUTs/T.TcDUT", "p/GVLs/G.TcGVL", "p/POUs/MAIN.TcPOU"):
            self.assertEqual(recs[fid], {"stage": "compiled_vm_unavailable", "role": "compiled", "first_code": ""})
        self.assertEqual((proj["stage"], proj["isolations"], proj["compiled_files"], proj["isolated_files"]),
                         ("compiled_vm_unavailable", 1, 3, 2))
        self.assertNotIn("blame", proj)
        calls = self.calls()
        self.assertEqual(calls[0], "compile 0_0000.st 1_0001.st 2_0002.st 2_0003.st", "DUT -> GVL -> POU order")
        self.assertEqual(calls[1], "compile 0_0000.st 1_0001.st 2_0003.st")
        # The per-file results are read, never rewritten.
        self.assertEqual(by_id["p/POUs/MAIN.TcPOU"]["L4_export"]["stage"], "semantic_fail")

    def test_isolation_cap_keeps_the_blame_on_the_project(self) -> None:
        proj, _ = self._project(max_isolations=0)
        self.assertEqual((proj["stage"], proj["first_code"], proj["isolations"]), ("semantic_fail", "P2008", 0))
        self.assertEqual(proj["blame"], {"id": "p/POUs/Broken.TcPOU", "export_line": 3})
        self.assertEqual(proj["file_records"]["p/POUs/MAIN.TcPOU"]["role"], "compiled")

    def test_upstream_limit_file_is_isolated_not_failed(self) -> None:
        rels = ["q/POUs/A.TcPOU", "q/POUs/MAIN.TcPOU"]
        for r in rels:
            self.put(r)
        entries = [self.entry(r) for r in rels]
        by_id = {
            rels[0]: self.result(entries[0], "FUNCTION_BLOCK A\nOOP\nEND_FUNCTION_BLOCK\n"),
            rels[1]: self.result(entries[1], "PROGRAM MAIN\nEND_PROGRAM\n", has_program=True),
        }
        proj = sb.evaluate_project("q", entries, by_id, self.cc, None, "codesys", 20.0, self.tmp, 8)
        self.assertEqual(proj["file_records"][rels[0]]["stage"], "upstream_limit")
        self.assertEqual(proj["stage"], "compiled_vm_unavailable")

    def test_report_is_separate_from_the_per_file_funnel(self) -> None:
        proj, by_id = self._project()
        rep = sb.aggregate_projects([proj], list(by_id.values()), 1.5)
        self.assertEqual(rep["projects"], 1)
        self.assertEqual(rep["files"], 5)
        self.assertEqual(rep["project_stages"], {"compiled_vm_unavailable": 1})
        self.assertEqual(rep["file_stages"], {"compiled_vm_unavailable": 3, "imported": 1, "semantic_fail": 1})
        self.assertEqual(rep["file_vs_per_file_stage"], {"deeper": 3, "same": 2})
        self.assertEqual(rep["isolation_codes"], [("P2008", 1)])
        json.dumps(rep)
        md = "\n".join(sb.project_report_lines(rep))
        self.assertIn("NOT merged into the per-file funnel", md)
        self.assertIn("`compiled_vm_unavailable` | 1 | 3", md)
        self.assertIn("`disabled`", "\n".join(sb.project_report_lines({"status": "disabled"})))

    def test_blame_picks_first_location_after_first_error(self) -> None:
        diag = "warning x.st:1:1\nerror[P2008]: y\n  \u250c\u2500 /t/2_0001.st:7:3\nnote /t/0_0000.st:2:1\n"
        self.assertEqual(sb.blame_diagnostic(diag, {"0_0000.st": "a", "2_0001.st": "b"}), ("2_0001.st", 7))
        self.assertIsNone(sb.blame_diagnostic("error[P0001]: no location", {"0_0000.st": "a"}))


if __name__ == "__main__":
    unittest.main()
