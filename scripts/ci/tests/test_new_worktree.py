"""Unit tests for scripts/dev/new_worktree.sh (Issue #34; pure stdlib, offline).

Each test builds a throwaway git repository with a fake ``crates/`` layout and runs the
script inside it, so nothing touches the real checkout.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "scripts" / "dev" / "new_worktree.sh"
BASH = shutil.which("bash")
GIT = shutil.which("git")
CRATES = ("plc-io", "plc-render", "plc-lint", "plc-sim", "plc-ir")


def git_env(home: Path) -> dict:
    env = dict(os.environ)
    for k in list(env):
        if k.startswith("GIT_") or k in ("CARGO_TARGET_DIR", "TMPDIR"):
            env.pop(k)
    env.update(
        HOME=str(home),
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_AUTHOR_NAME="t",
        GIT_AUTHOR_EMAIL="t@example.invalid",
        GIT_COMMITTER_NAME="t",
        GIT_COMMITTER_EMAIL="t@example.invalid",
        LC_ALL="C",
    )
    return env


@unittest.skipUnless(BASH and GIT, "bash and git are required")
class NewWorktreeTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="new-worktree-")
        self.tmp = Path(self._tmp.name).resolve()
        self.repo = self.tmp / "repo"
        self.root = self.tmp / "wts"
        self.env = git_env(self.tmp)
        self.repo.mkdir()
        for crate in CRATES:
            (self.repo / "crates" / crate).mkdir(parents=True)
            (self.repo / "crates" / crate / "Cargo.toml").write_text(f'[package]\nname = "{crate}"\n', encoding="utf-8")
        self.git("init", "-q", "-b", "main")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "init")

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def git(self, *args: str) -> str:
        res = subprocess.run([GIT, *args], cwd=self.repo, env=self.env, capture_output=True, text=True, check=True)
        return res.stdout

    def run_script(self, *args: str, root: bool = True) -> subprocess.CompletedProcess:
        argv = [BASH, str(SCRIPT)]
        if root:
            argv += ["--root", str(self.root)]
        argv += list(args)
        return subprocess.run(argv, cwd=self.repo, env=self.env, capture_output=True, text=True, timeout=60)

    def assertFails(self, res: subprocess.CompletedProcess, code: int, needle: str) -> None:
        self.assertEqual(res.returncode, code, res.stdout + res.stderr)
        self.assertIn(needle, res.stderr)

    def branches(self) -> list:
        return self.git("for-each-ref", "--format=%(refname:short)", "refs/heads/").split()

    # ------------------------------------------------------------------ syntax / help

    def test_bash_syntax(self) -> None:
        res = subprocess.run([BASH, "-n", str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_help(self) -> None:
        res = self.run_script("--help", root=False)
        self.assertEqual(res.returncode, 0)
        self.assertIn("--dry-run", res.stdout)

    # ------------------------------------------------------------------ argument validation

    def test_missing_name(self) -> None:
        self.assertFails(self.run_script(), 2, "缺少 <name>")

    def test_invalid_names(self) -> None:
        for bad in ("Foo", "-x", "a/b", "a..b", "x.lock", "a b", "x" * 64, ".hidden", "trail."):
            with self.subTest(name=bad):
                res = self.run_script("--", bad)
                self.assertEqual(res.returncode, 2, res.stdout + res.stderr)
                self.assertIn("非法 name", res.stderr)

    def test_name_boundary_length(self) -> None:
        res = self.run_script("--dry-run", "x" * 63)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_invalid_issue(self) -> None:
        for bad in ("0", "-3", "abc", "12a", "0012", "1234567890"):
            with self.subTest(issue=bad):
                self.assertFails(self.run_script("--issue", bad, "ok"), 2, "非法 Issue")

    def test_option_without_value(self) -> None:
        self.assertFails(self.run_script("ok", "--crate", root=False), 2, "需要一个值")
        self.assertFails(self.run_script("--issue", "", "ok"), 2, "需要一个值")

    def test_unknown_option_and_extra_args(self) -> None:
        self.assertFails(self.run_script("--frobnicate", "ok"), 2, "未知选项")
        self.assertFails(self.run_script("a", "b"), 2, "多余参数")

    def test_unknown_lane(self) -> None:
        res = self.run_script("--crate", "plc-nope", "ok")
        self.assertFails(res, 2, "未知泳道")
        self.assertIn("plc-io", res.stderr)

    def test_special_lanes_accepted(self) -> None:
        for lane in ("tooling", "docs", "corpus", "deps"):
            with self.subTest(lane=lane):
                self.assertEqual(self.run_script("--dry-run", "--crate", lane, "ok").returncode, 0)

    def test_bad_base(self) -> None:
        self.assertFails(self.run_script("--base", "no-such-ref", "ok"), 2, "不是有效提交")

    def test_not_a_repo(self) -> None:
        outside = self.tmp / "plain"
        outside.mkdir()
        res = subprocess.run([BASH, str(SCRIPT), "ok"], cwd=outside, env=self.env, capture_output=True, text=True)
        self.assertFails(res, 2, "不在 git 仓库内")

    def test_invalid_branch_override(self) -> None:
        self.assertFails(self.run_script("--branch", "bad..branch", "ok"), 2, "非法分支名")

    # ------------------------------------------------------------------ dry-run

    def test_dry_run_changes_nothing(self) -> None:
        res = self.run_script("--dry-run", "--issue", "34", "--crate", "plc-io", "fix-x")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("agent/34-plc-io-fix-x", res.stdout)
        self.assertIn("[dry-run] git worktree add", res.stdout)
        self.assertIn("CARGO_TARGET_DIR=", res.stdout)
        self.assertFalse(self.root.exists())
        self.assertEqual(self.branches(), ["main"])
        self.assertEqual(len(self.git("worktree", "list", "--porcelain").split("worktree ")) - 1, 1)

    def test_default_root_is_sibling_of_main_repo(self) -> None:
        res = self.run_script("--dry-run", "ok", root=False)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn(str(self.tmp / "repo-worktrees" / "ok"), res.stdout)

    # ------------------------------------------------------------------ real creation

    def test_creates_isolated_worktree(self) -> None:
        res = self.run_script("--issue", "34", "--crate", "plc-io", "fix-x")
        self.assertEqual(res.returncode, 0, res.stderr)
        wt = self.root / "fix-x"
        state = self.root / ".state" / "fix-x"
        self.assertTrue((wt / "crates" / "plc-io" / "Cargo.toml").is_file())
        self.assertIn("agent/34-plc-io-fix-x", self.branches())
        for sub in ("target", "tmp", "out"):
            self.assertTrue((state / sub).is_dir(), sub)
        self.assertEqual((state / "lane").read_text(encoding="utf-8").strip(), "plc-io")
        # state lives outside the checkout: the new worktree stays clean
        status = subprocess.run([GIT, "status", "--porcelain"], cwd=wt, env=self.env, capture_output=True, text=True, check=True)
        self.assertEqual(status.stdout, "")
        probe = subprocess.run(
            [BASH, "-c", f'source "{state}/env.sh" && printf "%s\\n" "$CARGO_TARGET_DIR" "$TMPDIR" "$MAIYULAO_WT_OUT_DIR" "$MAIYULAO_WT_LANE"'],
            env=self.env,
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(probe.stdout.split("\n")[:4], [str(state / "target"), str(state / "tmp"), str(state / "out"), "plc-io"])

    def test_branch_override_and_base(self) -> None:
        self.git("branch", "feature")
        res = self.run_script("--branch", "hark/custom", "--base", "feature", "ok")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("hark/custom", self.branches())

    def test_existing_branch_refused(self) -> None:
        self.git("branch", "agent/dup")
        self.assertFails(self.run_script("dup"), 2, "已存在")

    def test_existing_path_refused(self) -> None:
        (self.root / "taken").mkdir(parents=True)
        self.assertFails(self.run_script("taken"), 2, "目标路径已存在")

    def test_lane_conflict_and_override(self) -> None:
        self.assertEqual(self.run_script("--crate", "plc-sim", "one").returncode, 0)
        res = self.run_script("--crate", "plc-sim", "two")
        self.assertFails(res, 2, "泳道 'plc-sim' 已被 worktree [one] 占用")
        self.assertFalse((self.root / "two").exists())
        # other lanes run in parallel
        self.assertEqual(self.run_script("--crate", "plc-lint", "three").returncode, 0)
        # explicit override
        self.assertEqual(self.run_script("--crate", "plc-sim", "--allow-shared-lane", "two").returncode, 0)

    def test_removed_worktree_frees_lane(self) -> None:
        self.assertEqual(self.run_script("--crate", "plc-render", "one").returncode, 0)
        self.git("worktree", "remove", str(self.root / "one"))
        res = self.run_script("--crate", "plc-render", "two")
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_works_from_inside_a_worktree(self) -> None:
        self.assertEqual(self.run_script("--crate", "plc-io", "one", root=False).returncode, 0)
        res = subprocess.run(
            [BASH, str(SCRIPT), "--dry-run", "--crate", "plc-io", "two"],
            cwd=self.tmp / "repo-worktrees" / "one",
            env=self.env,
            capture_output=True,
            text=True,
        )
        # default root resolves from the main repository, so the lane conflict is still seen
        self.assertFails(res, 2, "占用")


TEMPLATE = ROOT / ".github" / "ISSUE_TEMPLATE" / "task-boundary.yml"
REQUIRED_FIELDS = ("target_crate", "allowed_paths", "forbidden_shared_files", "acceptance_commands")


class TaskBoundaryTemplateTests(unittest.TestCase):
    def test_template_declares_required_boundary_fields(self) -> None:
        text = TEMPLATE.read_text(encoding="utf-8")
        for field in REQUIRED_FIELDS:
            self.assertIn(f"id: {field}", text, field)

    def test_template_is_valid_issue_form(self) -> None:
        try:
            import yaml  # type: ignore
        except ImportError:
            self.skipTest("PyYAML not installed")
        form = yaml.safe_load(TEMPLATE.read_text(encoding="utf-8"))
        self.assertTrue(form.get("name") and form.get("description"))
        fields = {b["id"]: b for b in form["body"] if "id" in b}
        for field in REQUIRED_FIELDS:
            self.assertIs(fields[field]["validations"]["required"], True, field)
        lanes = fields["target_crate"]["attributes"]["options"]
        for crate in ("plc-io", "plc-render", "plc-lint", "plc-sim"):
            self.assertIn(crate, lanes)
        # every real crate is offered as a lane
        real = sorted(p.name for p in (ROOT / "crates").iterdir() if (p / "Cargo.toml").is_file())
        for crate in real:
            self.assertTrue(any(opt.split("（")[0] == crate for opt in lanes), crate)


if __name__ == "__main__":
    unittest.main()
