"""fetch_corpus.py 离线单测（纯标准库 unittest，不联网）。

运行：python3 -m unittest discover -s corpus/tests -v
"""

from __future__ import annotations

import copy
import hashlib
import io
import json
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

CORPUS_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(CORPUS_DIR))

import fetch_corpus as fc  # noqa: E402

MANIFEST = json.loads((CORPUS_DIR / "MANIFEST.json").read_text(encoding="utf-8"))


class FakeResp(io.BytesIO):
    def __init__(self, payload: bytes, content_length=None):
        super().__init__(payload)
        self.headers = {} if content_length is None else {"Content-Length": str(content_length)}


def fake_opener(payloads):
    calls = []

    def _open(url, timeout):
        calls.append(url)
        return FakeResp(payloads[url])

    _open.calls = calls  # type: ignore[attr-defined]
    return _open


def mini_manifest(payload: bytes, *, sha=True, extract=None):
    data = copy.deepcopy(MANIFEST)
    src = next(s for s in data["sources"] if s["id"] == "agents4plc-v2")
    art = src["artifacts"][0]
    art["sha256"] = hashlib.sha256(payload).hexdigest() if sha else None
    art["pin_status"] = "pinned" if sha else "pending_pin"
    art["size_bytes"] = max(1, len(payload))
    if extract:
        art["extract"] = extract
        art["max_extracted_bytes"] = 1 << 20
        art["max_members"] = 16
    src["artifacts"] = [art]
    return data, src, art


class ManifestSchemaTests(unittest.TestCase):
    def test_repo_manifest_is_valid(self):
        self.assertEqual(fc.validate_manifest(MANIFEST), [])

    def test_all_required_sources_present_with_policy(self):
        ids = {s["id"] for s in MANIFEST["sources"]}
        self.assertTrue(set(fc.REQUIRED_SOURCE_IDS) <= ids)
        for s in MANIFEST["sources"]:
            self.assertEqual(s["license_policy"], "disk_only_test_no_embed")
            self.assertTrue(s["verified_url"].startswith("https://"))

    def test_oscat_must_declare_epl(self):
        data = copy.deepcopy(MANIFEST)
        oscat = next(s for s in data["sources"] if s["id"] == "oscat-basic")
        oscat.pop("project_license")
        self.assertTrue(any("EPL-2.0" in e for e in fc.validate_manifest(data)))

    def test_wrong_license_policy_rejected(self):
        data = copy.deepcopy(MANIFEST)
        data["sources"][0]["license_policy"] = "embed_ok"
        self.assertTrue(any("license_policy" in e for e in fc.validate_manifest(data)))

    def test_fake_sha_shape_rejected(self):
        data = copy.deepcopy(MANIFEST)
        data["sources"][0]["artifacts"][0]["sha256"] = "deadbeef"
        self.assertTrue(any("sha256" in e for e in fc.validate_manifest(data)))

    def test_null_sha_requires_pending_pin(self):
        data = copy.deepcopy(MANIFEST)
        art = data["sources"][0]["artifacts"][0]
        art["sha256"] = None
        art["pin_status"] = "pinned"
        self.assertTrue(any("pending_pin" in e for e in fc.validate_manifest(data)))

    def test_missing_sha_field_rejected(self):
        data = copy.deepcopy(MANIFEST)
        del data["sources"][0]["artifacts"][0]["sha256"]
        self.assertTrue(any("sha256" in e for e in fc.validate_manifest(data)))

    def test_unverified_license_must_be_noassertion(self):
        data = copy.deepcopy(MANIFEST)
        pw = next(s for s in data["sources"] if s["id"] == "plcworld")
        pw["license"] = "MIT"
        self.assertTrue(any("NOASSERTION" in e for e in fc.validate_manifest(data)))

    def test_http_and_foreign_host_rejected(self):
        data = copy.deepcopy(MANIFEST)
        data["sources"][0]["artifacts"][0]["url"] = "http://raw.githubusercontent.com/x"
        data["sources"][1]["artifacts"][0]["url"] = "https://evil.example.com/x/d18889e683840eb6e721c0d5538be9119aff64fd"
        errs = fc.validate_manifest(data)
        self.assertTrue(any("https" in e for e in errs))
        self.assertTrue(any("allowed_hosts" in e for e in errs))

    def test_floating_branch_rejected_for_git_pin(self):
        data = copy.deepcopy(MANIFEST)
        data["sources"][0]["artifacts"][0]["url"] = "https://raw.githubusercontent.com/eclipse-oscat/oscat-libs-archive/main/x"
        self.assertTrue(any("commit" in e for e in fc.validate_manifest(data)))

    def test_dest_traversal_and_case_collision_rejected(self):
        data = copy.deepcopy(MANIFEST)
        arts = data["sources"][0]["artifacts"]
        arts[0]["dest"] = "oscat-basic/../../etc/passwd"
        arts[1]["dest"] = arts[1]["dest"].upper().replace("OSCAT-BASIC", "oscat-basic")
        arts.append(copy.deepcopy(arts[1]))
        errs = fc.validate_manifest(data)
        self.assertTrue(any("穿越" in e for e in errs))
        self.assertTrue(any("冲突" in e for e in errs))

    def test_max_bytes_bounds(self):
        data = copy.deepcopy(MANIFEST)
        data["sources"][0]["artifacts"][0]["max_bytes"] = 0
        data["sources"][1]["artifacts"][0]["max_bytes"] = fc.HARD_MAX_BYTES + 1
        data["sources"][2]["artifacts"][0]["max_bytes"] = True
        errs = fc.validate_manifest(data)
        self.assertGreaterEqual(sum("max_bytes" in e for e in errs), 3)


class SafePathTests(unittest.TestCase):
    def test_rejects(self):
        for bad in ["", "/etc/passwd", "C:/x", "a/../../b", "..", "a\\b", "a\x00b", "./"]:
            with self.assertRaises(fc.CorpusError, msg=bad):
                fc.safe_relpath(bad)

    def test_accepts_and_normalizes(self):
        self.assertEqual(str(fc.safe_relpath("a/./b//c.st")), "a/b/c.st")


class ComplianceScanTests(unittest.TestCase):
    def test_detects_multiline_embed_of_corpus(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root / "crates/x/src").mkdir(parents=True)
            (root / "crates/x/src/lib.rs").write_text(
                'const A: &[u8] = include_bytes!(concat!(\n  env!("CARGO_MANIFEST_DIR"),\n  "/../../corpus/data/oscat.txt"\n));\n'
                'const B: &str = include_str!("../tests/fixtures/ok.xml");\n',
                encoding="utf-8",
            )
            hits = fc.find_corpus_embeds(root)
            self.assertEqual(hits, ["crates/x/src/lib.rs:1"])

    def test_repo_has_zero_corpus_embeds(self):
        self.assertEqual(fc.find_corpus_embeds(CORPUS_DIR.parent), [])

    def test_gitignore_guards_data(self):
        self.assertTrue(fc.gitignore_guards_data(CORPUS_DIR))
        with tempfile.TemporaryDirectory() as d:
            self.assertFalse(fc.gitignore_guards_data(Path(d)))


class DownloadTests(unittest.TestCase):
    def test_download_pinned_then_idempotent(self):
        payload = b'{"id":"M1"}\n'
        data, src, art = mini_manifest(payload)
        opener = fake_opener({art["url"]: payload})
        with tempfile.TemporaryDirectory() as d:
            dd = Path(d) / "data"
            logs = []
            self.assertEqual(fc.run_download(data, [src], dd, 5, False, False, opener, logs.append), 0)
            self.assertEqual((dd / art["dest"]).read_bytes(), payload)
            lock = json.loads((dd / "LOCK.json").read_text(encoding="utf-8"))
            self.assertEqual(lock["artifacts"][art["dest"]]["sha256"], art["sha256"])
            self.assertEqual(lock["license_policy"], "disk_only_test_no_embed")
            self.assertEqual(fc.run_download(data, [src], dd, 5, False, False, opener, logs.append), 0)
            self.assertEqual(len(opener.calls), 1)  # 第二次命中幂等跳过

    def test_sha_mismatch_discards_file(self):
        payload = b"good"
        data, src, art = mini_manifest(payload)
        opener = fake_opener({art["url"]: b"evil"})
        with tempfile.TemporaryDirectory() as d:
            dd = Path(d) / "data"
            self.assertEqual(fc.run_download(data, [src], dd, 5, False, False, opener, lambda *_: None), 1)
            self.assertFalse((dd / art["dest"]).exists())
            self.assertEqual(list((dd / ".cache").iterdir()), [])

    def test_size_cap_enforced(self):
        with tempfile.TemporaryDirectory() as d:
            dst = Path(d) / "f"
            with self.assertRaises(fc.CorpusError):
                fc.stream_to_file(FakeResp(b"x" * 11), dst, 10)
            self.assertFalse(dst.exists())
            with self.assertRaises(fc.CorpusError):
                fc.stream_to_file(FakeResp(b"x", content_length=999), dst, 10)
            self.assertEqual(fc.stream_to_file(FakeResp(b"x" * 10), dst, 10), hashlib.sha256(b"x" * 10).hexdigest())

    def test_pending_pin_requires_flag_and_records_hash(self):
        payload = b"unpinned"
        data, src, art = mini_manifest(payload, sha=False)
        opener = fake_opener({art["url"]: payload})
        with tempfile.TemporaryDirectory() as d:
            dd = Path(d) / "data"
            self.assertEqual(fc.run_download(data, [src], dd, 5, False, False, opener, lambda *_: None), 0)
            self.assertFalse((dd / art["dest"]).exists())
            self.assertEqual(fc.run_download(data, [src], dd, 5, False, True, opener, lambda *_: None), 0)
            lock = json.loads((dd / "LOCK.json").read_text(encoding="utf-8"))
            self.assertEqual(lock["artifacts"][art["dest"]]["sha256"], hashlib.sha256(payload).hexdigest())

    def test_unverified_license_skipped_without_flag(self):
        data = copy.deepcopy(MANIFEST)
        src = next(s for s in data["sources"] if s["id"] == "plcworld")
        opener = fake_opener({})
        with tempfile.TemporaryDirectory() as d:
            self.assertEqual(fc.run_download(data, [src], Path(d), 5, False, False, opener, lambda *_: None), 0)
            self.assertEqual(opener.calls, [])

    def test_invalid_manifest_refuses_download(self):
        data = copy.deepcopy(MANIFEST)
        data["policy"]["license_policy"] = "whatever"
        with tempfile.TemporaryDirectory() as d, self.assertRaises(fc.CorpusError):
            fc.run_download(data, data["sources"], Path(d), 5, False, False, fake_opener({}), lambda *_: None)


class ArchiveTests(unittest.TestCase):
    def _zip(self, path: Path, members):
        with zipfile.ZipFile(path, "w") as zf:
            for name, body in members:
                zf.writestr(name, body)

    def test_zip_slip_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            z = Path(d) / "a.zip"
            self._zip(z, [("ok.xsd", "x"), ("../../evil.txt", "pwn")])
            with self.assertRaises(fc.CorpusError):
                fc.safe_extract_zip(z, Path(d) / "out", 1 << 20, 16)
            self.assertFalse((Path(d) / "evil.txt").exists())
            self.assertFalse((Path(d) / "out" / "ok.xsd").exists())  # 先整体校验再落盘

    def test_zip_absolute_and_limits(self):
        with tempfile.TemporaryDirectory() as d:
            z = Path(d) / "a.zip"
            self._zip(z, [("/abs.txt", "x")])
            with self.assertRaises(fc.CorpusError):
                fc.safe_extract_zip(z, Path(d) / "o1", 1 << 20, 16)
            self._zip(z, [("a", "x" * 100)])
            with self.assertRaises(fc.CorpusError):
                fc.safe_extract_zip(z, Path(d) / "o2", 10, 16)
            self._zip(z, [("a", "1"), ("b", "2")])
            with self.assertRaises(fc.CorpusError):
                fc.safe_extract_zip(z, Path(d) / "o3", 1 << 20, 1)
            self.assertEqual(fc.safe_extract_zip(z, Path(d) / "o4", 1 << 20, 2), 2)
            self.assertEqual((Path(d) / "o4" / "b").read_text(), "2")

    def _tar(self, path: Path, build):
        with tarfile.open(path, "w:gz") as tf:
            build(tf)

    @staticmethod
    def _add(tf, name, body=b"", kind=tarfile.REGTYPE, link=""):
        info = tarfile.TarInfo(name)
        info.type = kind
        info.linkname = link
        info.size = len(body) if kind == tarfile.REGTYPE else 0
        tf.addfile(info, io.BytesIO(body) if kind == tarfile.REGTYPE else None)

    def test_tar_slip_symlink_and_device_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            t = Path(d) / "a.tar.gz"
            for build in (
                lambda tf: self._add(tf, "../evil", b"x"),
                lambda tf: self._add(tf, "link", kind=tarfile.SYMTYPE, link="/etc/passwd"),
                lambda tf: self._add(tf, "hard", kind=tarfile.LNKTYPE, link="../x"),
                lambda tf: self._add(tf, "dev", kind=tarfile.CHRTYPE),
            ):
                self._tar(t, build)
                with self.assertRaises(fc.CorpusError):
                    fc.safe_extract_tar(t, Path(d) / "out", 1 << 20, 16)
            self.assertFalse((Path(d) / "evil").exists())

    def test_tar_ok(self):
        with tempfile.TemporaryDirectory() as d:
            t = Path(d) / "a.tar.gz"
            def build(tf):
                self._add(tf, "r/", kind=tarfile.DIRTYPE)
                self._add(tf, "r/a.st", b"PROGRAM P END_PROGRAM")

            self._tar(t, build)
            fc.safe_extract_tar(t, Path(d) / "out", 1 << 20, 16)
            self.assertEqual((Path(d) / "out/r/a.st").read_bytes(), b"PROGRAM P END_PROGRAM")


class CliTests(unittest.TestCase):
    def test_verify_manifest_exit_zero(self):
        self.assertEqual(fc.main(["--verify-manifest"]), 0)

    def test_dry_run_default_exit_zero_no_network(self):
        with tempfile.TemporaryDirectory() as d:
            dd = Path(d) / "data"
            self.assertEqual(fc.main(["--data-dir", str(dd)]), 0)
            self.assertEqual(fc.main(["--dry-run", "--only", "oscat-basic", "--data-dir", str(dd)]), 0)
            self.assertFalse(dd.exists())

    def test_unknown_only_and_bad_timeout(self):
        self.assertEqual(fc.main(["--only", "nope"]), 1)
        self.assertEqual(fc.main(["--timeout", "0"]), 2)

    def test_modes_mutually_exclusive(self):
        with self.assertRaises(SystemExit) as cm:
            fc.main(["--download", "--verify-manifest"])
        self.assertEqual(cm.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
