"""Static checks over .github/workflows/*.yml (docs/OBSERVABILITY_AND_CI_SPEC_V1.md §3.2-7, §5 CI-1 #6).

* every third-party action is pinned to a full 40-hex commit SHA with a `# vX.Y.Z` comment;
* every workflow declares top-level least-privilege `permissions`;
* YAML syntax is valid (uses PyYAML when available, otherwise that one test is skipped);
* the CI-1 jobs / triggers required by the spec exist.
"""

from __future__ import annotations

import json
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = sorted((ROOT / ".github" / "workflows").glob("*.yml"))
USES_RE = re.compile(r"^\s*(?:-\s+)?uses:\s*(\S+)(.*)$")
PINNED_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_./-]+)?@[0-9a-f]{40}$")
COMMENT_RE = re.compile(r"^\s*#\s*v\d+\.\d+\.\d+\s*$")


def text(name: str) -> str:
    return (ROOT / ".github" / "workflows" / name).read_text(encoding="utf-8")


class PinningTests(unittest.TestCase):
    def test_workflows_exist(self) -> None:
        names = {p.name for p in WORKFLOWS}
        self.assertTrue({"ci.yml", "corpus-gates.yml", "security.yml", "release.yml"} <= names, names)

    def test_every_action_is_sha_pinned(self) -> None:
        seen = 0
        for wf in WORKFLOWS:
            for n, line in enumerate(wf.read_text(encoding="utf-8").splitlines(), 1):
                m = USES_RE.match(line)
                if not m:
                    continue
                ref, rest = m.group(1).strip("'\""), m.group(2)
                if ref.startswith("./"):
                    continue
                seen += 1
                self.assertRegex(ref, PINNED_RE, f"{wf.name}:{n} `{ref}` is not pinned to a 40-hex commit SHA")
                self.assertRegex(rest, COMMENT_RE, f"{wf.name}:{n} missing trailing `# vX.Y.Z` comment")
        self.assertGreater(seen, 0)

    def test_same_action_same_sha_everywhere(self) -> None:
        pins = {}
        for wf in WORKFLOWS:
            for line in wf.read_text(encoding="utf-8").splitlines():
                m = USES_RE.match(line)
                if m and "@" in m.group(1):
                    action, sha = m.group(1).split("@", 1)
                    pins.setdefault(action, set()).add(sha)
        drift = {a: s for a, s in pins.items() if len(s) > 1}
        self.assertEqual(drift, {}, "one SHA per action keeps upgrades auditable")

    def test_top_level_permissions(self) -> None:
        for wf in WORKFLOWS:
            body = wf.read_text(encoding="utf-8")
            self.assertRegex(body, r"(?m)^permissions:", f"{wf.name} lacks top-level permissions")
            self.assertNotRegex(body, r"(?m)^permissions:\s*write-all", wf.name)
            self.assertNotRegex(body, r"(?m)^  (contents|id-token|attestations):\s*write", f"{wf.name}: write scopes belong on jobs")

    def test_no_pull_request_target(self) -> None:
        for wf in WORKFLOWS:
            self.assertNotIn("pull_request_target", wf.read_text(encoding="utf-8"), wf.name)


class YamlSyntaxTests(unittest.TestCase):
    def test_yaml_parses(self) -> None:
        try:
            import yaml  # type: ignore
        except ImportError:
            self.skipTest("PyYAML not installed; syntax is validated where available")
        for wf in WORKFLOWS:
            data = yaml.safe_load(wf.read_text(encoding="utf-8"))
            self.assertIsInstance(data, dict, wf.name)
            on = data.get("on", data.get(True))
            self.assertTrue(on, f"{wf.name} has no triggers")
            self.assertIn("jobs", data, wf.name)
            for job_id, job in data["jobs"].items():
                self.assertIn("runs-on", job, f"{wf.name}:{job_id}")
                self.assertIn("timeout-minutes", job, f"{wf.name}:{job_id} needs a timeout")
            json.dumps(data, default=str)


class ReleaseSizeCapTests(unittest.TestCase):
    """体积阈值必须基于实测值并留足余量：既不能必红，也不能松到形同虚设。"""

    # 实测字节数（run 53093273022 @ d97c260，x86_64-unknown-linux-gnu release）。
    MEASURED_BYTES = {
        "SIZE_CAP_DEFAULT_MIB": 19_300_136,
        "SIZE_CAP_JS_VM_MIB": 32_842_720,
    }

    def _cap_mib(self, ci: str, name: str) -> int:
        m = re.search(rf'(?m)^\s+{name}:\s*"(\d+)"\s*$', ci)
        self.assertIsNotNone(m, f"{name} missing or not a quoted integer")
        return int(m.group(1))

    def test_caps_have_headroom_but_still_bite(self) -> None:
        ci = text("ci.yml")
        for name, measured in self.MEASURED_BYTES.items():
            cap = self._cap_mib(ci, name) * 1024 * 1024
            with self.subTest(cap=name):
                self.assertGreaterEqual(cap, int(measured * 1.2), "cap too tight: <20% headroom")
                self.assertLessEqual(cap, measured * 2, "cap too loose: >2x measured size")

    def test_headroom_rule_rejects_bad_caps(self) -> None:
        measured = self.MEASURED_BYTES["SIZE_CAP_JS_VM_MIB"]
        for mib, ok in ((32, False), (40, True), (160, False)):
            cap = mib * 1024 * 1024
            self.assertEqual(int(measured * 1.2) <= cap <= measured * 2, ok, mib)


class SpecShapeTests(unittest.TestCase):
    def test_ci_jobs_and_concurrency(self) -> None:
        ci = text("ci.yml")
        for job in ("static-gates", "changes", "rust-tests", "release-build", "ci-summary"):
            self.assertRegex(ci, rf"(?m)^  {job}:$", job)
        self.assertIn("cancel-in-progress: ${{ github.event_name == 'pull_request' }}", ci)
        self.assertIn("cargo nextest run", ci)
        self.assertIn("cargo test --workspace --doc", ci)
        self.assertIn("--features js-vm", ci)
        self.assertIn("SIZE_CAP_DEFAULT_MIB", ci)
        self.assertRegex(ci, r"ci-summary:\n    name: ci-summary\n    if: always\(\)")
        for cmd in (
            "verify_architecture_gates.py --self-test",
            "verify_architecture_gates.py --strict-ratchet",
            "verify_stability_locks.py --self-test",
            "verify_ci_path_filters.py --self-test",
            "unittest discover -s scripts/ci/tests",
            "unittest discover -s corpus/tests",
            "fetch_corpus.py --verify-manifest",
        ):
            self.assertIn(cmd, ci)

    def test_security_workflow(self) -> None:
        sec = text("security.yml")
        self.assertIn("cargo deny --locked check licenses bans sources advisories", sec)
        self.assertIn("cargo audit", sec)
        self.assertIn("cron:", sec)
        for p in ('"Cargo.toml"', '"Cargo.lock"', '"deny.toml"', '".github/workflows/security.yml"'):
            self.assertIn(p, sec)

    def test_corpus_gates_keeps_pinned_ironplc_and_baseline(self) -> None:
        cg = text("corpus-gates.yml")
        self.assertIn('IRONPLC_VERSION: "0.267.0"', cg)
        self.assertIn("IRONPLC_SHA256: bea3c5e4675bfe2eb9ee13764dcdfc92711a674dfe231249504aad6076f5d48b", cg)
        self.assertIn("sha256sum -c -", cg)
        self.assertIn('--data-dir "$RUNNER_TEMP/corpus-data"', cg)
        self.assertIn("corpus/baseline.json", cg)
        self.assertIn("MSRV", cg)

    def test_release_workflow(self) -> None:
        rel = text("release.yml")
        self.assertIn('tags: ["v*"]', rel)
        self.assertRegex(rel, r"dry_run:\n(?:.*\n)*?\s+default: true")
        for target in ("x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc"):
            self.assertIn(target, rel)
        self.assertIn("--features js-vm", rel)
        self.assertIn("SHA256SUMS.txt", rel)
        self.assertIn("actions/attest-build-provenance@", rel)
        self.assertIn("permissions: {}", rel)
        self.assertRegex(rel, r"id-token: write\n\s+attestations: write")


class CorpusBaselineTests(unittest.TestCase):
    def test_baseline_shape(self) -> None:
        data = json.loads((ROOT / "corpus" / "baseline.json").read_text(encoding="utf-8"))
        self.assertEqual(data["schema_version"], 1)
        self.assertEqual(sorted(data["pass"]), ["L1", "L2", "L3", "L4", "L5"])
        for gate, n in data["pass"].items():
            self.assertIsInstance(n, int, gate)
            self.assertGreaterEqual(n, 0, gate)
            self.assertLessEqual(n, data["files_selected"], gate)
            self.assertEqual(data["summary"][gate].get("pass", 0), n, gate)
            self.assertEqual(sum(data["summary"][gate].values()), data["files_selected"], gate)
        self.assertRegex(data["source"]["commit"], r"^[0-9a-f]{40}$")


if __name__ == "__main__":
    unittest.main()
