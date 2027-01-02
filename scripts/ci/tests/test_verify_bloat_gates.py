"""Unit tests for scripts/ci/verify_bloat_gates.py (G9-G12) and gc-audit.yml (pure stdlib, offline)."""

from __future__ import annotations

import contextlib
import io
import json
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import verify_bloat_gates as vbg  # noqa: E402

REAL_ROOT = Path(__file__).resolve().parents[3]
LIMITS = {"new_prod_file_max_lines": 1200, "new_inline_test_max_lines": 400}
CARD = "\n".join(f"- **{words[0]}**：x" for _, words in vbg.CARD_FIELDS)


def quiet(fn, *args, **kwargs):
    with contextlib.redirect_stdout(io.StringIO()):
        return fn(*args, **kwargs)


class MeasureTests(unittest.TestCase):
    def test_strips_cfg_test_mod_exactly(self) -> None:
        src = "pub fn a() {}\npub fn b() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert!(true); }\n}\n"
        s = vbg.measure_source("crates/x/src/a.rs", src)
        self.assertEqual((s.total_lines, s.prod_lines, s.inline_test_lines), (7, 2, 5))
        self.assertEqual([(b.start, b.end) for b in s.blocks], [(3, 7)])

    def test_braces_in_strings_and_comments_do_not_confuse(self) -> None:
        src = (
            'pub const A: &str = "#[cfg(test)] mod x {";\n'
            "// #[cfg(test)] mod y {\n"
            "#[cfg(test)]\nmod tests {\n    const B: &str = \"}}}\";\n    const C: char = '}';\n}\n"
            "pub fn after() {}\n"
        )
        s = vbg.measure_source("crates/x/src/a.rs", src)
        self.assertEqual(s.inline_test_lines, 5)
        self.assertEqual(s.prod_lines, 3)

    def test_raw_string_with_brace(self) -> None:
        src = '#[cfg(test)]\nmod tests {\n    const R: &str = r#"{ "#;\n}\nfn prod() {}\n'
        s = vbg.measure_source("crates/x/src/a.rs", src)
        self.assertEqual((s.inline_test_lines, s.prod_lines), (4, 1))

    def test_out_of_line_mod_and_cfg_test_fns(self) -> None:
        src = "fn a() {}\n#[cfg(test)]\nmod sim_tests;\nimpl X {\n    #[cfg(test)]\n    pub fn stats(&self) -> u8 {\n        1\n    }\n}\n"
        s = vbg.measure_source("crates/x/src/a.rs", src)
        self.assertEqual(s.inline_test_lines, 2 + 4)
        self.assertEqual(s.prod_lines, 9 - 6)

    def test_not_cfg_test(self) -> None:
        for attr in ('#[cfg(feature = "test")]', "#[cfg(not(test))]", "#[test_case]"):
            s = vbg.measure_source("crates/x/src/a.rs", f"{attr}\nmod m {{\n}}\n")
            self.assertEqual(s.inline_test_lines, 0, attr)

    def test_no_trailing_newline(self) -> None:
        self.assertEqual(vbg.physical_lines("a\nb"), 2)
        self.assertEqual(vbg.physical_lines("a\nb\n"), 2)
        self.assertEqual(vbg.physical_lines(""), 0)


class RatchetTests(unittest.TestCase):
    def _tree(self, files: dict[str, str], contracts: str | None) -> Path:
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp, True)
        for rel, text in files.items():
            p = tmp / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text, encoding="utf-8")
        if contracts is not None:
            (tmp / "docs").mkdir(exist_ok=True)
            (tmp / "docs" / "CRATE_CONTRACTS.md").write_text(contracts, encoding="utf-8")
        return tmp

    def _base(self, g9=None, g12=None) -> dict:
        return {"schema_version": 1, "limits": LIMITS,
                "g9_frozen_prod_lines": g9 or {}, "g12_frozen_inline_test_lines": g12 or {}}

    def test_boundaries(self) -> None:
        contracts = "## plc-a\n" + CARD + "\n"
        for prod, test, ok in ((1200, 400, True), (1201, 0, False), (10, 401, False), (0, 0, True)):
            with self.subTest(prod=prod, test=test):
                root = self._tree({"crates/plc-a/Cargo.toml": "", "crates/plc-a/src/lib.rs": vbg._rs(prod, test)},
                                  contracts)
                self.assertEqual(vbg.run_tree(root, self._base(), True, quiet=True), 0 if ok else 1)

    def test_frozen_grow_shrink_delete(self) -> None:
        contracts = "## plc-a\n" + CARD + "\n"
        big = "crates/plc-a/src/big.rs"
        base = self._base({big: 1300})
        for prod, normal, strict in ((1300, 0, 0), (1301, 1, 1), (1299, 0, 1), (1100, 0, 1)):
            with self.subTest(prod=prod):
                root = self._tree({"crates/plc-a/Cargo.toml": "", big: vbg._rs(prod)}, contracts)
                self.assertEqual(vbg.run_tree(root, base, False, quiet=True), normal)
                self.assertEqual(vbg.run_tree(root, base, True, quiet=True), strict)

    def test_test_files_are_exempt(self) -> None:
        root = self._tree({"crates/plc-a/Cargo.toml": "",
                           "crates/plc-a/tests/e2e.rs": vbg._rs(3000),
                           "crates/plc-a/src/x_tests.rs": vbg._rs(3000),
                           "crates/plc-a/src/tests.rs": vbg._rs(3000)},
                          "## plc-a\n" + CARD + "\n")
        self.assertEqual(vbg.run_tree(root, self._base(), True, quiet=True), 0)

    def test_contract_cards(self) -> None:
        files = {"crates/plc-a/Cargo.toml": "", "crates/plc-b/Cargo.toml": ""}
        self.assertEqual(vbg.run_tree(self._tree(files, "## plc-a\n" + CARD), self._base(), False, quiet=True), 1)
        self.assertEqual(vbg.run_tree(self._tree(files, None), self._base(), False, quiet=True), 1)
        both = "## plc-a\n" + CARD + "\n## `plc-b` — sim\n" + CARD + "\n"
        self.assertEqual(vbg.run_tree(self._tree(files, both), self._base(), True, quiet=True), 0)
        for _, words in vbg.CARD_FIELDS:
            with self.subTest(field=words[0]):
                broken = both.replace(words[0], "??")
                self.assertEqual(vbg.run_tree(self._tree(files, broken), self._base(), False, quiet=True), 1)

    def test_summary_json(self) -> None:
        root = self._tree({"crates/plc-a/Cargo.toml": "", "crates/plc-a/src/lib.rs": vbg._rs(5, 5)},
                          "## plc-a\n" + CARD + "\n")
        out = root / "o" / "s.json"
        self.assertEqual(vbg.run_tree(root, self._base(), True, quiet=True, summary_path=out), 0)
        data = json.loads(out.read_text(encoding="utf-8"))
        self.assertTrue(data["ok"])
        self.assertEqual(data["largest_production_files"][0]["prod_lines"], 5)


class ShardedBaselineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.global_path = self.tmp / "bloat_baseline.json"
        self.shards = self.tmp / "bloat_baseline"
        self.shards.mkdir()
        self.put_global({"schema_version": 1, "limits": LIMITS, "jscpd": {"max_clones": 4, "max_percentage": 0.3},
                         "machete": {"version": "0.10.1"}})

    def put_global(self, data: dict) -> None:
        self.global_path.write_text(json.dumps(data), encoding="utf-8")

    def shard(self, crate: str, **kw: object) -> None:
        (self.shards / f"{crate}.json").write_text(json.dumps({"schema_version": 1, "crate": crate, **kw}),
                                                   encoding="utf-8")

    def load(self) -> dict:
        return vbg.load_baseline(self.global_path)

    def test_aggregates_shards_into_flat_shape(self) -> None:
        self.shard("plc-a", g9_frozen_prod_lines={"crates/plc-a/src/big.rs": 1300},
                   g12_frozen_inline_test_lines={"crates/plc-a/src/big.rs": 450}, machete_known_unused=["thiserror"])
        self.shard("plc-b", g12_frozen_inline_test_lines={"crates/plc-b/src/lib.rs": 401})
        self.shard("plc-c")  # an empty shard is allowed
        base = self.load()
        self.assertEqual(base["g9_frozen_prod_lines"], {"crates/plc-a/src/big.rs": 1300})
        self.assertEqual(base["g12_frozen_inline_test_lines"],
                         {"crates/plc-a/src/big.rs": 450, "crates/plc-b/src/lib.rs": 401})
        self.assertEqual(base["machete"], {"version": "0.10.1", "known_unused": {"plc-a": ["thiserror"]}})
        self.assertEqual(base["crate_shards"], ["plc-a", "plc-b", "plc-c"])
        self.assertEqual(base["limits"], LIMITS)

    def test_aggregated_baseline_drives_the_gates(self) -> None:
        big = "crates/plc-a/src/big.rs"
        self.shard("plc-a", g9_frozen_prod_lines={big: 1300})
        root = self.tmp / "repo"
        for rel, text in {"crates/plc-a/Cargo.toml": "", big: vbg._rs(1300),
                          "docs/CRATE_CONTRACTS.md": "## plc-a\n" + CARD + "\n"}.items():
            (root / rel).parent.mkdir(parents=True, exist_ok=True)
            (root / rel).write_text(text, encoding="utf-8")
        self.assertEqual(vbg.run_tree(root, self.load(), True, quiet=True), 0)
        (root / big).write_text(vbg._rs(1301), encoding="utf-8")
        self.assertEqual(vbg.run_tree(root, self.load(), False, quiet=True), 1)
        (root / big).write_text(vbg._rs(1299), encoding="utf-8")
        findings = vbg.gate_g9(vbg.measure_tree(root), self.load())
        self.assertEqual([f.kind for f in findings], ["stale"])
        self.assertIn("scripts/ci/bloat_baseline/plc-a.json", findings[0].detail)

    def test_rejects_broken_shards(self) -> None:
        bad = {
            "cross-crate path": dict(g9_frozen_prod_lines={"crates/plc-b/src/x.rs": 1300}),
            "path outside crates": dict(g12_frozen_inline_test_lines={"scripts/x.rs": 500}),
            "non-integer value": dict(g9_frozen_prod_lines={"crates/plc-a/src/x.rs": "1300"}),
            "bool value": dict(g9_frozen_prod_lines={"crates/plc-a/src/x.rs": True}),
            "map not object": dict(g9_frozen_prod_lines=[]),
            "unknown key": dict(jscpd={}),
            "machete not list": dict(machete_known_unused="thiserror"),
            "machete duplicate": dict(machete_known_unused=["a", "a"]),
        }
        for name, kw in bad.items():
            with self.subTest(name=name):
                self.shard("plc-a", **kw)
                with self.assertRaises(vbg.BaselineError):
                    self.load()

    def test_rejects_crate_name_mismatch_and_schema(self) -> None:
        (self.shards / "plc-a.json").write_text(json.dumps({"schema_version": 1, "crate": "plc-b"}), encoding="utf-8")
        with self.assertRaises(vbg.BaselineError):
            self.load()
        (self.shards / "plc-a.json").write_text(json.dumps({"schema_version": 2, "crate": "plc-a"}), encoding="utf-8")
        with self.assertRaises(vbg.BaselineError):
            self.load()
        (self.shards / "plc-a.json").write_text("{not json", encoding="utf-8")
        with self.assertRaises(vbg.BaselineError):
            self.load()

    def test_rejects_per_crate_keys_in_global(self) -> None:
        for extra in ({"g9_frozen_prod_lines": {}}, {"g12_frozen_inline_test_lines": {}},
                      {"machete": {"version": "x", "known_unused": {}}}):
            with self.subTest(extra=extra):
                self.put_global({"schema_version": 1, "limits": LIMITS, **extra})
                with self.assertRaises(vbg.BaselineError):
                    self.load()

    def test_missing_shard_dir_is_error(self) -> None:
        shutil.rmtree(self.shards)
        with self.assertRaises(vbg.BaselineError):
            self.load()

    def test_cli_reports_broken_baseline_with_exit_2(self) -> None:
        self.shard("plc-a", g9_frozen_prod_lines={"crates/plc-b/src/x.rs": 1})
        with mock.patch.object(vbg, "BASELINE_PATH", self.global_path):
            self.assertEqual(quiet(vbg.main, []), 2)


class ToolReportTests(unittest.TestCase):
    def test_jscpd(self) -> None:
        base = {"jscpd": {"max_clones": 4, "max_percentage": 0.30}}
        rep = lambda c, p: {"statistics": {"total": {"clones": c, "percentage": p, "duplicatedLines": 1}}}  # noqa: E731
        cases = ((4, 0.26, False, 0), (4, 0.30, True, 0), (5, 0.1, False, 1), (4, 0.301, False, 1),
                 (3, 0.2, False, 0), (3, 0.2, True, 1))
        for c, p, strict, want in cases:
            with self.subTest(c=c, p=p, strict=strict):
                findings, summary = vbg.gate_g10(rep(c, p), base, strict)
                self.assertEqual(vbg.evaluate(findings, strict, quiet=True), want)
                self.assertEqual(summary["clones"], c)

    def test_machete(self) -> None:
        base = {"machete": {"known_unused": {"plc-lint": ["thiserror"]}}}
        self.assertEqual(vbg.evaluate(vbg.gate_machete({}, base)[0], False, quiet=True), 0)
        self.assertEqual(vbg.evaluate(vbg.gate_machete({}, base)[0], True, quiet=True), 1)
        new = {"crates": [{"package_name": "plc-io", "manifest_path": "x", "unused": ["serde"], "ignored_used": []}]}
        self.assertEqual(vbg.evaluate(vbg.gate_machete(new, base)[0], False, quiet=True), 1)

    def test_machete_report_parsing(self) -> None:
        self.assertEqual(vbg.parse_machete_report("{}\n"), {})
        pretty = json.dumps({"crates": [{"package_name": "plc-lint", "unused": ["thiserror"]}]}, indent=2)
        self.assertEqual(vbg.parse_machete_report(pretty)["crates"][0]["unused"], ["thiserror"])
        self.assertEqual(vbg.parse_machete_report("Analyzing dependencies...\n" + pretty)["crates"][0]["package_name"],
                         "plc-lint")
        for bad in ("", "\n", "error: unexpected argument", "[]", '{"crates": {}}', "{} trailing"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                vbg.parse_machete_report(bad)

    def test_check_machete_cli_rejects_empty_report(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            empty = Path(td) / "machete-raw.json"
            empty.write_text("", encoding="utf-8")
            self.assertEqual(quiet(vbg.main, ["--check-machete", str(empty)]), 2)
            ok = Path(td) / "ok.json"
            ok.write_text(json.dumps({"crates": [{"package_name": "plc-lint", "unused": ["thiserror"]}]}), encoding="utf-8")
            self.assertEqual(quiet(vbg.main, ["--strict-ratchet", "--check-machete", str(ok)]), 0)


class RealRepoTests(unittest.TestCase):
    def test_self_test_passes(self) -> None:
        self.assertEqual(quiet(vbg.self_test), 0)

    def test_head_passes_strict_ratchet(self) -> None:
        self.assertEqual(vbg.run_tree(REAL_ROOT, vbg.load_baseline(), True, quiet=True), 0)

    def test_baseline_matches_measurement(self) -> None:
        base = vbg.load_baseline()
        measured = vbg.measured_baseline(vbg.measure_tree(REAL_ROOT), base["limits"])
        self.assertEqual(measured["g9_frozen_prod_lines"], base["g9_frozen_prod_lines"])
        self.assertEqual(measured["g12_frozen_inline_test_lines"], base["g12_frozen_inline_test_lines"])
        self.assertEqual(base["limits"], LIMITS)
        self.assertLessEqual(base["jscpd"]["max_clones"], 4)
        self.assertLessEqual(base["jscpd"]["max_percentage"], 0.30)

    def test_baseline_is_sharded_per_crate(self) -> None:
        base = vbg.load_baseline()
        self.assertTrue(vbg.SHARDS_DIR.is_dir())
        self.assertEqual(vbg.SHARDS_DIR, vbg.BASELINE_PATH.with_suffix(""))
        self.assertLessEqual(set(base["crate_shards"]), set(vbg.crate_names(REAL_ROOT)))
        raw = json.loads(vbg.BASELINE_PATH.read_text(encoding="utf-8"))
        for key in vbg.SHARD_MAPS:
            self.assertNotIn(key, raw)
        self.assertNotIn("known_unused", raw["machete"])
        self.assertEqual(base["machete"]["known_unused"], {"plc-lint": ["thiserror"]})

    def test_every_crate_has_a_card(self) -> None:
        cards = vbg.contract_cards((REAL_ROOT / "docs" / "CRATE_CONTRACTS.md").read_text(encoding="utf-8"))
        self.assertEqual(sorted(set(vbg.crate_names(REAL_ROOT)) - set(cards)), [])
        self.assertEqual(len(vbg.crate_names(REAL_ROOT)), 7)


class WorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        self.wf = (REAL_ROOT / ".github" / "workflows" / "gc-audit.yml").read_text(encoding="utf-8")

    def test_triggers_and_permissions(self) -> None:
        self.assertRegex(self.wf, r"(?m)^permissions:\n  contents: read$")
        self.assertIn("cron:", self.wf)
        self.assertIn("workflow_dispatch:", self.wf)
        self.assertRegex(self.wf, r'pull_request:\n    paths:\n(?:      - ".*"\n)*?      - "crates/\*\*"')
        self.assertNotIn("pull_request_target", self.wf)

    def test_steps_capture_exit_codes_under_bash_e(self) -> None:
        # GitHub runs `run:` with `bash -e {0}`; `set +e`-less `cmd; rc=$?` never reaches rc=$? on failure.
        self.assertNotRegex(self.wf, r"(?m)^\s*rc=\$\?\s*$")
        self.assertRegex(self.wf, r"cargo machete --json > gc-audit/machete-raw\.json \|\| rc=\$\?")
        self.assertRegex(self.wf, r"(?m)^\s*rc=0\s*$")

    def test_runs_every_gate(self) -> None:
        for needle in ("verify_bloat_gates.py --self-test", "verify_bloat_gates.py --strict-ratchet",
                       "--check-jscpd", "--check-machete", "cargo machete --json",
                       "--min-lines 15 --min-tokens 80", '"**/tests/**,**/*_tests.rs', "actions/upload-artifact@"):
            self.assertIn(needle, self.wf)
        self.assertRegex(self.wf, r'JSCPD_VERSION: "\d+\.\d+\.\d+"')
        self.assertRegex(self.wf, r'CARGO_MACHETE_VERSION: "\d+\.\d+\.\d+"')

    def test_actions_reuse_repo_pins(self) -> None:
        pins = set(re.findall(r"uses:\s*(\S+@[0-9a-f]{40})", self.wf))
        others = set()
        for p in (REAL_ROOT / ".github" / "workflows").glob("*.yml"):
            if p.name != "gc-audit.yml":
                others |= set(re.findall(r"uses:\s*(\S+@[0-9a-f]{40})", p.read_text(encoding="utf-8")))
        self.assertTrue(pins)
        self.assertEqual(pins - others, set(), "new Action pins must be verified against upstream tags")


class AgentsIndexTests(unittest.TestCase):
    def test_helper_index(self) -> None:
        text = (REAL_ROOT / "AGENTS.md").read_text(encoding="utf-8")
        m = re.search(r"(?ms)^## 已有权威轮子清单（新增同类函数前必查）\n(.*?)(?=^## |\Z)", text)
        self.assertIsNotNone(m, "AGENTS.md lacks the helper index section")
        body = m.group(1) if m else ""
        self.assertLessEqual(len(body.strip().splitlines()) + 1, 30)
        for name in ("XmlOut", "check_xml_tag_limits", "MemoryArena", "lower_to_exec", "freeze", "SemIrCache",
                     "LossyLedger", "check_save_path", "vendor_export", "decompile",
                     "verify_architecture_gates.py", "verify_stability_locks.py", "verify_bloat_gates.py"):
            self.assertIn(name, body, name)


if __name__ == "__main__":
    unittest.main()
