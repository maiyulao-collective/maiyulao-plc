"""Unit tests for scripts/ci/verify_ci_path_filters.py (pure stdlib, offline)."""

from __future__ import annotations

import io
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import verify_ci_path_filters as vpf  # noqa: E402

REAL_ROOT = Path(__file__).resolve().parents[3]
GOOD = {
    "rust": ["crates/**", "Cargo.toml", "Cargo.lock"],
    "docs": ["docs/**", "*.md"],
    "tooling": ["scripts/**", ".github/**"],
}
FILES = ["Cargo.toml", "Cargo.lock", "README.md", "crates/plc-ir/src/lib.rs", "docs/a.md", "scripts/x.py", ".github/workflows/ci.yml"]


class RealWorkflowTests(unittest.TestCase):
    def test_real_ci_yml_is_fully_covered(self) -> None:
        self.assertEqual(vpf.check(REAL_ROOT, vpf.DEFAULT_WORKFLOW), [])

    def test_real_filters_route_paths(self) -> None:
        filters = vpf.parse_filters((REAL_ROOT / vpf.DEFAULT_WORKFLOW).read_text(encoding="utf-8"))
        self.assertIn("rust", filters)
        self.assertFalse(vpf.classify(["docs/ARCHITECTURE_SPEC_V1.md", "README.md"], filters)["rust"])
        self.assertFalse(vpf.classify(["corpus/MANIFEST.json"], filters)["rust"])
        for p in ("crates/plc-ir/src/errors.rs", "crates/plc-brand-new/Cargo.toml", "Cargo.lock", "Cargo.toml",
                  "deny.toml", ".github/workflows/ci.yml", "tests/fixtures/x.st"):
            self.assertTrue(vpf.classify([p], filters)["rust"], p)

    def test_self_test_passes(self) -> None:
        with mock.patch("sys.stdout", new=io.StringIO()):
            self.assertEqual(vpf.self_test(), 0)


class CheckTests(unittest.TestCase):
    def run_check(self, filters, files=FILES, text=None):
        with tempfile.TemporaryDirectory(prefix="vpf-test-") as tmp:
            root = Path(tmp)
            wf = root / vpf.DEFAULT_WORKFLOW
            wf.parent.mkdir(parents=True)
            wf.write_text(text if text is not None else vpf._wf(filters), encoding="utf-8")
            return vpf.check(root, vpf.DEFAULT_WORKFLOW, files=list(files))

    def test_complete_config_passes(self) -> None:
        self.assertEqual(self.run_check(GOOD), [])

    def test_missing_top_level_directory_fails(self) -> None:
        problems = self.run_check(GOOD, files=FILES + ["newdir/tool.py"])
        self.assertTrue(any("`newdir`" in p for p in problems), problems)
        self.assertTrue(any("top-level directory `newdir/`" in p for p in problems), problems)

    def test_missing_top_level_file_fails(self) -> None:
        problems = self.run_check(GOOD, files=FILES + ["LICENSE"])
        self.assertTrue(any("LICENSE" in p for p in problems), problems)

    def test_per_crate_listing_misses_new_crate(self) -> None:
        f = {**GOOD, "rust": ["crates/plc-ir/**", "Cargo.toml", "Cargo.lock"]}
        problems = self.run_check(f)
        self.assertTrue(any("crates/__ci_new_crate_probe__" in p for p in problems), problems)

    def test_existing_crate_routed_elsewhere_fails(self) -> None:
        f = {**GOOD, "rust": ["crates/plc-ir/**", "Cargo.toml", "Cargo.lock"], "misc": ["crates/**"]}
        problems = self.run_check(f, files=FILES + ["crates/plc-cli/src/main.rs"])
        self.assertTrue(any("`crates/plc-cli/` does not trigger" in p for p in problems), problems)

    def test_missing_rust_filter_fails(self) -> None:
        f = {k: v for k, v in GOOD.items() if k != "rust"}
        f["code"] = GOOD["rust"]
        self.assertEqual(self.run_check(f), ["required filter `rust` is missing"])

    def test_unexported_and_unconsumed_filter_fails(self) -> None:
        text = vpf._wf(GOOD).replace("      tooling: ${{ steps.filter.outputs.tooling }}\n", "").replace(
            "needs.changes.outputs.rust", "needs.changes.outputs.other"
        )
        problems = self.run_check(GOOD, text=text)
        self.assertTrue(any("`tooling` is not exported" in p for p in problems), problems)
        self.assertTrue(any("consumes `needs.changes.outputs.rust`" in p for p in problems), problems)

    def test_missing_block_fails(self) -> None:
        self.assertTrue(self.run_check(GOOD, text="name: CI\njobs: {}\n"))


class ParseAndGlobTests(unittest.TestCase):
    def test_parse_quotes_and_comments(self) -> None:
        text = (
            "    env:\n"
            "      PATH_FILTERS: |\n"
            "        # comment\n"
            "        rust:\n"
            "          - \"crates/**\"\n"
            "          - 'Cargo.toml'\n"
            "          - Cargo.lock  # trailing\n"
            "\n"
            "        docs:\n"
            "          - \"*.md\"\n"
            "    run: echo\n"
        )
        self.assertEqual(vpf.parse_filters(text), {"rust": ["crates/**", "Cargo.toml", "Cargo.lock"], "docs": ["*.md"]})

    def test_parse_errors(self) -> None:
        with self.assertRaises(vpf.FilterError):
            vpf.parse_filters("PATH_FILTERS: |\n  rust:\nnext: 1\n")
        with self.assertRaises(vpf.FilterError):
            vpf.parse_filters("PATH_FILTERS: |\n  rust:\n    - a\n  rust:\n    - b\n")
        with self.assertRaises(vpf.FilterError):
            vpf.parse_filters("PATH_FILTERS: |\n  what is this\n")

    def test_glob_semantics(self) -> None:
        cases = [
            ("crates/a/src/lib.rs", "crates/**", True),
            ("crates", "crates/**", False),
            ("README.md", "*.md", True),
            ("docs/x.md", "*.md", False),
            ("docs/x.md", "**/*.md", True),
            ("x.md", "**/*.md", True),
            (".gitignore", ".gitignore", True),
            ("a.b", "a?b", True),
            ("a/b", "a?b", False),
        ]
        for path, pat, want in cases:
            self.assertEqual(vpf.matches(path, pat), want, (path, pat))
        with self.assertRaises(vpf.FilterError):
            vpf.glob_regex("!crates/**")

    def test_classify_cli_writes_github_output(self) -> None:
        with tempfile.TemporaryDirectory(prefix="vpf-cli-") as tmp:
            root = Path(tmp)
            wf = root / vpf.DEFAULT_WORKFLOW
            wf.parent.mkdir(parents=True)
            wf.write_text(vpf._wf(GOOD), encoding="utf-8")
            changed = root / "changed.txt"
            changed.write_text("docs/a.md\n\nREADME.md\n", encoding="utf-8")
            out = root / "gh_output"
            with mock.patch("sys.stdout", new=io.StringIO()):
                rc = vpf.main(["--root", str(root), "--classify", "--changed-files", str(changed), "--github-output", str(out)])
            self.assertEqual(rc, 0)
            self.assertEqual(out.read_text(encoding="utf-8").split(), ["rust=false", "docs=true", "tooling=false"])
            with mock.patch("sys.stdout", new=io.StringIO()):
                vpf.main(["--root", str(root), "--classify", "--all", "--github-output", str(out)])
            self.assertEqual(out.read_text(encoding="utf-8").split()[-3:], ["rust=true", "docs=true", "tooling=true"])


if __name__ == "__main__":
    unittest.main()
