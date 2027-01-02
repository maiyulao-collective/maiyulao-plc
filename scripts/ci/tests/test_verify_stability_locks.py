"""Unit tests for scripts/ci/verify_stability_locks.py (pure stdlib, offline)."""

from __future__ import annotations

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import verify_stability_locks as vsl  # noqa: E402

REAL_ROOT = Path(__file__).resolve().parents[3]

EXPECTED_CODES = [
    ("InvalidArgs", "INVALID_ARGS", 2),
    ("IoError", "IO_ERROR", 2),
    ("ParseError", "PARSE_ERROR", 2),
    ("UnsupportedConstruct", "UNSUPPORTED_CONSTRUCT", 2),
    ("DialectSemanticsDivergence", "DIALECT_SEMANTICS_DIVERGENCE", 2),
    ("LossyRefused", "LOSSY_REFUSED", 2),
    ("BudgetExceeded", "BUDGET_EXCEEDED", 2),
    ("VerifyFailed", "VERIFY_FAILED", 1),
    ("SimAssertFailed", "SIM_ASSERT_FAILED", 1),
    ("SandboxViolation", "SANDBOX_VIOLATION", 2),
    ("ToolUnavailable", "TOOL_UNAVAILABLE", 2),
]
EXPECTED_TOOLS = [
    "plc_inspect",
    "plc_lint",
    "plc_diff",
    "plc_render",
    "plc_convert",
    "plc_sim_probe",
    "plc_export_st",
    "plc_sim_run",
    "plc_decompile",
    "plc_eval",
]


class Base(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="vsl-test-")
        self.root = Path(self._tmp.name)
        (self.root / vsl.ERRORS_RS).parent.mkdir(parents=True)
        (self.root / vsl.MCP_RS).parent.mkdir(parents=True)
        self.baseline = self.root / "baseline.json"
        self.base_codes = [("InvalidArgs", "INVALID_ARGS", 2), ("VerifyFailed", "VERIFY_FAILED", 1)]
        self.base_tools = ["plc_inspect", "plc_eval"]
        self.baseline.write_text(
            vsl.dump(vsl.Snapshot([vsl.ErrorCode(*c) for c in self.base_codes], list(self.base_tools))),
            encoding="utf-8",
        )
        env = mock.patch.dict(os.environ, {}, clear=False)
        env.start()
        os.environ.pop("GITHUB_ACTIONS", None)
        self.addCleanup(env.stop)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write(self, codes, tools) -> None:
        (self.root / vsl.ERRORS_RS).write_text(vsl._fixture_errors(codes), encoding="utf-8")
        (self.root / vsl.MCP_RS).write_text(vsl._fixture_mcp(tools), encoding="utf-8")

    def check(self, strict=False, update=False):
        buf = io.StringIO()
        code = vsl.run_check(self.root, self.baseline, strict_additions=strict, update=update, out=buf)
        return code, buf.getvalue()


class RealRepositoryTests(unittest.TestCase):
    def test_sources_parse_to_documented_contract(self) -> None:
        snap = vsl.snapshot_from_sources(REAL_ROOT)
        self.assertEqual([(c.variant, c.wire, c.cli_exit_code) for c in snap.error_codes], EXPECTED_CODES)
        self.assertEqual(snap.mcp_tools, EXPECTED_TOOLS)

    def test_committed_baseline_matches_sources(self) -> None:
        self.assertTrue(vsl.DEFAULT_BASELINE.is_dir(), "baseline is sharded per module")
        base = vsl.read_baseline(vsl.DEFAULT_BASELINE)
        cur = vsl.snapshot_from_sources(REAL_ROOT)
        violations, additions = vsl.compare(base, cur)
        self.assertEqual(violations, [])
        self.assertEqual(additions, [], "baseline must be refreshed with --update-baseline")

    def test_self_test_passes(self) -> None:
        with mock.patch("sys.stdout", new=io.StringIO()):
            self.assertEqual(vsl.self_test(), 0)

    def test_committed_shards_are_one_per_module(self) -> None:
        names = sorted(p.name for p in vsl.DEFAULT_BASELINE.glob("*.json"))
        self.assertEqual(names, sorted(f"{k}.json" for k, _ in vsl.BASELINE_MODULES))
        for key, source in vsl.BASELINE_MODULES:
            data = json.loads((vsl.DEFAULT_BASELINE / f"{key}.json").read_text(encoding="utf-8"))
            self.assertEqual(data["source"], source.as_posix())
            self.assertEqual(sorted(data), sorted(["schema_version", "source", key]))
        self.assertFalse((vsl.DEFAULT_BASELINE.parent / "stability_baseline.json").exists(),
                         "the pre-split single-file baseline must not linger beside the shards")

    def test_readme_lists_every_mcp_tool(self) -> None:
        readme = (REAL_ROOT / "README.md").read_text(encoding="utf-8")
        self.assertEqual(vsl.check_readme_tools(readme, vsl.snapshot_from_sources(REAL_ROOT).mcp_tools), [])
        self.assertIn(f"## MCP 工具（{len(EXPECTED_TOOLS)} 个）", readme)

    def test_default_run_checks_readme(self) -> None:
        # run_check binds sys.stdout at import time, so the CLI output is not captured here;
        # assert the README check itself is wired into the default run instead.
        with mock.patch.object(vsl, "check_readme_tools", wraps=vsl.check_readme_tools) as spy:
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(vsl.main([]), 0)
                self.assertEqual(vsl.main(["--no-readme"]), 0)
        spy.assert_called_once()
        self.assertEqual(spy.call_args.args[1], EXPECTED_TOOLS)


class ReadmeCheckTests(unittest.TestCase):
    TOOLS = ["plc_inspect", "plc_eval"]

    def problems(self, text: str):
        return vsl.check_readme_tools(text, self.TOOLS)

    def test_in_sync(self) -> None:
        text = "# x\n\n## MCP 工具（2 个）\n\n`plc_inspect`、`plc_eval`——说明。\n\n`plc_eval` 需 `js-vm`。\n\n## 下一节\n`other`\n"
        self.assertEqual(self.problems(text), [])

    def test_ascii_parens_accepted(self) -> None:
        self.assertEqual(self.problems("## MCP 工具 (2 个)\n`plc_inspect` `plc_eval`\n"), [])

    def test_count_drift(self) -> None:
        out = self.problems("## MCP 工具（8 个）\n\n`plc_inspect`、`plc_eval`\n")
        self.assertEqual(out, ["README.md says 8 MCP tools but crates/plc-cli/src/mcp.rs exposes 2"])

    def test_missing_extra_and_duplicate_tools(self) -> None:
        out = self.problems("## MCP 工具（2 个）\n\n`plc_inspect`、`plc_inspect`、`plc_gone`\n")
        self.assertTrue(any("more than once" in p for p in out), out)
        self.assertTrue(any("does not list MCP tool(s) ['plc_eval']" in p for p in out), out)
        self.assertTrue(any("unknown MCP tool(s) ['plc_gone']" in p for p in out), out)

    def test_only_first_paragraph_counts(self) -> None:
        out = self.problems("## MCP 工具（2 个）\n\n`plc_inspect`\n\n`plc_eval` 在第二段不算。\n")
        self.assertTrue(any("does not list MCP tool(s) ['plc_eval']" in p for p in out), out)

    def test_missing_section(self) -> None:
        self.assertEqual(len(self.problems("# README\n")), 1)


class ShardedBaselineTests(Base):
    def setUp(self) -> None:
        super().setUp()
        self.shards = self.root / "stability_baseline"
        self.shards.mkdir()
        vsl.write_baseline(self.shards, vsl.read_baseline(self.baseline))
        self.write(self.base_codes, self.base_tools)

    def run_dir(self, update=False, readme=None):
        buf = io.StringIO()
        code = vsl.run_check(self.root, self.shards, strict_additions=False, update=update, out=buf,
                             readme_path=readme)
        return code, buf.getvalue()

    def test_round_trip_and_layout(self) -> None:
        self.assertEqual(sorted(p.name for p in self.shards.iterdir()), ["error_codes.json", "mcp_tools.json"])
        self.assertEqual(vsl.read_baseline(self.shards).to_json(), vsl.read_baseline(self.baseline).to_json())
        self.assertEqual(self.run_dir()[0], 0)

    def test_update_appends_only_to_touched_shard(self) -> None:
        before_codes = (self.shards / "error_codes.json").read_text(encoding="utf-8")
        self.write(self.base_codes, self.base_tools + ["plc_new"])
        self.assertEqual(self.run_dir(update=True)[0], 0)
        self.assertEqual((self.shards / "error_codes.json").read_text(encoding="utf-8"), before_codes)
        tools = json.loads((self.shards / "mcp_tools.json").read_text(encoding="utf-8"))["mcp_tools"]
        self.assertEqual(tools, self.base_tools + ["plc_new"])

    def test_missing_shard_is_error(self) -> None:
        (self.shards / "error_codes.json").unlink()
        code, out = self.run_dir()
        self.assertEqual(code, 2)
        self.assertIn("error_codes.json", out)

    def test_unknown_shard_is_error(self) -> None:
        (self.shards / "extra.json").write_text("{}", encoding="utf-8")
        code, out = self.run_dir()
        self.assertEqual(code, 2)
        self.assertIn("unexpected baseline shard", out)

    def test_wrong_source_or_key_is_error(self) -> None:
        path = self.shards / "mcp_tools.json"
        data = json.loads(path.read_text(encoding="utf-8"))
        path.write_text(json.dumps({**data, "source": "crates/x.rs"}), encoding="utf-8")
        self.assertEqual(self.run_dir()[0], 2)
        path.write_text(json.dumps({**data, "error_codes": []}), encoding="utf-8")
        self.assertEqual(self.run_dir()[0], 2)

    def test_readme_drift_is_violation(self) -> None:
        readme = self.root / "README.md"
        readme.write_text("## MCP 工具（1 个）\n\n`plc_inspect`\n", encoding="utf-8")
        code, out = self.run_dir(readme=readme)
        self.assertEqual(code, 1)
        self.assertIn("VIOLATION: README.md says 1 MCP tools", out)
        readme.write_text("## MCP 工具（2 个）\n\n`plc_inspect`、`plc_eval`\n", encoding="utf-8")
        self.assertEqual(self.run_dir(readme=readme)[0], 0)

    def test_missing_readme_is_error(self) -> None:
        self.assertEqual(self.run_dir(readme=self.root / "README.md")[0], 2)


class AppendOnlyTests(Base):
    def test_unchanged_passes(self) -> None:
        self.write(self.base_codes, self.base_tools)
        self.assertEqual(self.check()[0], 0)

    def test_removed_code_fails(self) -> None:
        self.write(self.base_codes[:1], self.base_tools)
        code, out = self.check()
        self.assertEqual(code, 1)
        self.assertIn("`VERIFY_FAILED` (VerifyFailed) was removed", out)

    def test_renamed_wire_fails(self) -> None:
        self.write([self.base_codes[0], ("VerifyFailed", "VERIFICATION_FAILED", 1)], self.base_tools)
        code, out = self.check()
        self.assertEqual(code, 1)
        self.assertIn("wire name renamed `VERIFY_FAILED` -> `VERIFICATION_FAILED`", out)
        self.assertNotIn("new error code `VERIFICATION_FAILED`", out)

    def test_renamed_variant_fails(self) -> None:
        self.write([self.base_codes[0], ("Verify", "VERIFY_FAILED", 1)], self.base_tools)
        code, out = self.check()
        self.assertEqual(code, 1)
        self.assertIn("Rust variant renamed VerifyFailed -> Verify", out)

    def test_changed_exit_code_fails(self) -> None:
        self.write([("InvalidArgs", "INVALID_ARGS", 1), self.base_codes[1]], self.base_tools)
        code, out = self.check()
        self.assertEqual(code, 1)
        self.assertIn("cli_exit_code changed 2 -> 1", out)

    def test_removed_tool_fails(self) -> None:
        self.write(self.base_codes, ["plc_inspect"])
        code, out = self.check()
        self.assertEqual(code, 1)
        self.assertIn("MCP tool `plc_eval` was removed or renamed", out)

    def test_additions_pass_with_note(self) -> None:
        self.write(self.base_codes + [("NewThing", "NEW_THING", 2)], self.base_tools + ["plc_new"])
        code, out = self.check()
        self.assertEqual(code, 0)
        self.assertIn("new error code `NEW_THING`", out)
        self.assertIn("new MCP tool `plc_new`", out)

    def test_additions_warn_under_github_actions(self) -> None:
        self.write(self.base_codes + [("NewThing", "NEW_THING", 2)], self.base_tools)
        os.environ["GITHUB_ACTIONS"] = "true"
        code, out = self.check()
        self.assertEqual(code, 0)
        self.assertIn("::warning::new error code `NEW_THING`", out)

    def test_strict_additions_fail(self) -> None:
        self.write(self.base_codes, self.base_tools + ["plc_new"])
        self.assertEqual(self.check(strict=True)[0], 1)

    def test_update_is_append_only_and_refuses_on_violation(self) -> None:
        self.write(self.base_codes[:1] + [("NewThing", "NEW_THING", 2)], self.base_tools)
        before = self.baseline.read_text(encoding="utf-8")
        self.assertEqual(self.check(update=True)[0], 1)
        self.assertEqual(self.baseline.read_text(encoding="utf-8"), before)
        self.write(self.base_codes + [("NewThing", "NEW_THING", 2)], self.base_tools + ["plc_new"])
        self.assertEqual(self.check(update=True)[0], 0)
        data = json.loads(self.baseline.read_text(encoding="utf-8"))
        self.assertEqual([c["wire"] for c in data["error_codes"]], ["INVALID_ARGS", "VERIFY_FAILED", "NEW_THING"])
        self.assertEqual(data["mcp_tools"], ["plc_inspect", "plc_eval", "plc_new"])
        self.assertEqual(self.check(strict=True)[0], 0)


class ParserTests(unittest.TestCase):
    def test_all_length_mismatch_is_error(self) -> None:
        src = vsl._fixture_errors([("A", "A", 2), ("B", "B", 2)]).replace("[PlcErrorCode; 2]", "[PlcErrorCode; 3]")
        with self.assertRaises(vsl.LockError):
            vsl.parse_error_codes(src)

    def test_variant_missing_from_all_is_error(self) -> None:
        src = vsl._fixture_errors([("A", "A", 2), ("B", "B", 2)]).replace("        Self::B,\n", "", 1)
        with self.assertRaises(vsl.LockError):
            vsl.parse_error_codes(src)

    def test_missing_wire_is_error(self) -> None:
        src = vsl._fixture_errors([("A", "A", 2), ("B", "B", 2)]).replace('Self::B => "B",', "")
        with self.assertRaises(vsl.LockError):
            vsl.parse_error_codes(src)

    def test_duplicate_wire_is_error(self) -> None:
        with self.assertRaises(vsl.LockError):
            vsl.parse_error_codes(vsl._fixture_errors([("A", "X", 2), ("B", "X", 2)]))

    def test_exit_code_without_wildcard(self) -> None:
        src = vsl._fixture_errors([("A", "A", 1), ("B", "B", 2)]).replace("_ => 2,", "Self::B => 2,")
        codes = vsl.parse_error_codes(src)
        self.assertEqual([c.cli_exit_code for c in codes], [1, 2])

    def test_uncovered_exit_code_is_error(self) -> None:
        src = vsl._fixture_errors([("A", "A", 1), ("B", "B", 2)]).replace("_ => 2,", "")
        with self.assertRaises(vsl.LockError):
            vsl.parse_error_codes(src)

    def test_tool_without_name_defaults_to_fn_name(self) -> None:
        src = '#[tool_router]\nimpl S {\n    #[tool(description = "x (y)")]\n    async fn plc_x(&self) {}\n    #[tool]\n    fn plc_y(&self) {}\n}\n'
        self.assertEqual(vsl.parse_mcp_tools(src), ["plc_x", "plc_y"])

    def test_commented_tools_are_ignored(self) -> None:
        src = '// #[tool(name = "a")]\n/* #[tool(name = "b")] */\n#[tool(name = "c")]\nfn c() {}\n'
        self.assertEqual(vsl.parse_mcp_tools(src), ["c"])

    def test_duplicate_tools_are_error(self) -> None:
        with self.assertRaises(vsl.LockError):
            vsl.parse_mcp_tools('#[tool(name = "a")]\nfn a() {}\n#[tool(name = "a")]\nfn b() {}\n')

    def test_malformed_baseline(self) -> None:
        with self.assertRaises(vsl.LockError):
            vsl.snapshot_from_json({"schema_version": 99})
        with self.assertRaises(vsl.LockError):
            vsl.snapshot_from_json({"schema_version": 1, "error_codes": [{"wire": "X"}], "mcp_tools": []})


if __name__ == "__main__":
    unittest.main()
