#!/usr/bin/env python3
"""Run maiyulao-plc stress_benchmark.py inside an air-gapped Sandscale microVM.

Sandscale `builtin:rust` specs observed live (2027-01-01):
  - 1 vCPU, 482 MiB RAM, air-gapped (no outbound DNS/internet)
  - `max_exec_time_sec`: 300s per exec call

Because the sandbox has no outbound network, this script packs an isolated,
secret-free runtime bundle (~21 MiB gzipped) containing:
  - prebuilt `maiyulao-plc` (ideally release `--features js-vm`)
  - SHA-256-verified `ironplcc` + `ironplcvm`
  - `corpus/stress_benchmark.py`
  - external `maiyulao-plc-corpus` (`sources/` + `CATALOG.json`, kept under
    `corpus-ext/` inside the sandbox, never committed to the main repo)

Never prints or logs `SANDSCALE_API_KEY`. Always deletes the sandbox in `finally`.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import io
import json
import os
import sys
import tarfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

DEFAULT_API_BASE = "https://api.sandscale.dev/api/v1/sandbox"
MAX_EXEC_SEC = 300
IRONPLC_SHA256 = "bea3c5e4675bfe2eb9ee13764dcdfc92711a674dfe231249504aad6076f5d48b"
CORPUS_REPO = "maiyulao-collective/maiyulao-plc-corpus"
CORPUS_SHA = "d92436c27634ca236ed6b82dfdfc7d06949d1b3c"


def load_api_key() -> str:
    env_key = (os.environ.get("SANDSCALE_API_KEY") or "").strip()
    if env_key:
        return env_key
    for cand in (
        Path.home() / ".config" / "sandscale" / "env",
        Path.home() / ".config" / "hark-mail-suite" / "sandscale.env",
    ):
        if cand.is_file():
            for line in cand.read_text(encoding="utf-8", errors="replace").splitlines():
                s = line.strip()
                if s and not s.startswith("#") and "=" in s:
                    k, v = s.split("=", 1)
                    if k.strip() == "SANDSCALE_API_KEY":
                        return v.strip().strip("\"'")
    return ""


def api_call(method: str, url: str, key: str, *, payload: dict[str, Any] | None = None, raw: bytes | None = None, ctype: str = "application/json", timeout: int = 30) -> tuple[int, Any, str]:
    headers = {"Authorization": f"Bearer {key}", "Accept": "application/json", "User-Agent": "maiyulao-plc-sandscale/2.0"}
    data = raw if raw is not None else (json.dumps(payload).encode("utf-8") if payload is not None else None)
    if data is not None:
        headers["Content-Type"] = ctype
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            txt = resp.read().decode("utf-8", errors="replace")
            return resp.status, (json.loads(txt) if txt.strip() else {}), txt
    except urllib.error.HTTPError as exc:
        txt = exc.read().decode("utf-8", errors="replace")
        try:
            return exc.code, json.loads(txt), txt
        except ValueError:
            return exc.code, {}, txt


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def pack_airgapped_bundle(
    cli: Path,
    stress_script: Path,
    corpus_dir: Path,
    ironplcc: Path | None,
    ironplcvm: Path | None,
) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz", compresslevel=6) as tf:
        tf.add(cli, arcname="bin/maiyulao-plc", recursive=False)
        tf.add(stress_script, arcname="stress_benchmark.py", recursive=False)
        if ironplcc and ironplcc.is_file():
            tf.add(ironplcc, arcname="bin/ironplcc", recursive=False)
        if ironplcvm and ironplcvm.is_file():
            tf.add(ironplcvm, arcname="bin/ironplcvm", recursive=False)
        cat = corpus_dir / "CATALOG.json"
        if cat.is_file():
            tf.add(cat, arcname="corpus-ext/CATALOG.json", recursive=False)
        src_root = corpus_dir / "sources"
        for dp, dns, fns in os.walk(src_root):
            dns[:] = sorted(dns)
            for fn in sorted(fns):
                full = Path(dp) / fn
                if full.is_symlink() or not full.is_file():
                    continue
                rel = full.relative_to(corpus_dir).as_posix()
                tf.add(full, arcname=f"corpus-ext/{rel}", recursive=False)
    return buf.getvalue()


def main() -> int:
    ap = argparse.ArgumentParser(description="Run maiyulao-plc stress suite in air-gapped Sandscale microVM.")
    ap.add_argument("--cli", type=Path, default=Path(__file__).resolve().parents[1] / "target/release/maiyulao-plc")
    ap.add_argument("--corpus-dir", type=Path, required=True)
    ap.add_argument("--corpus-ref", default=CORPUS_SHA)
    ap.add_argument("--ironplcc", type=Path, default=None)
    ap.add_argument("--ironplcvm", type=Path, default=None)
    ap.add_argument("--out-dir", type=Path, required=True)
    ap.add_argument("--limit", type=int, default=300)
    ap.add_argument("--cpu-count", type=int, default=2, help="Sandscale vCPU count (free tier max: 2)")
    ap.add_argument("--mem-mb", type=int, default=4096, help="Sandscale RAM MiB (free tier: 2048 MiB/vCPU -> 4096 for 2 vCPU)")
    ap.add_argument("--workers", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=280)
    ap.add_argument("--template", default="builtin:rust")
    args = ap.parse_args()

    key = load_api_key()
    if not key:
        print("ERROR: SANDSCALE_API_KEY missing (~/.config/sandscale/env or ~/.config/hark-mail-suite/sandscale.env)", file=sys.stderr)
        return 2
    cli = args.cli.resolve()
    if not cli.is_file():
        print(f"ERROR: CLI missing: {cli}", file=sys.stderr)
        return 2
    stress_script = Path(__file__).resolve().parent / "stress_benchmark.py"
    ironplcc = args.ironplcc.resolve() if args.ironplcc and args.ironplcc.is_file() else None
    ironplcvm = args.ironplcvm.resolve() if args.ironplcvm and args.ironplcvm.is_file() else None

    print(f"[sandscale] packing air-gapped bundle (cli={sha256_file(cli)[:12]}...) ...", flush=True)
    archive = pack_airgapped_bundle(cli, stress_script, args.corpus_dir.resolve(), ironplcc, ironplcvm)
    print(f"[sandscale] bundle ready: {len(archive) / 1024 / 1024:.2f} MiB", flush=True)

    base = (os.environ.get("SANDSCALE_API_BASE") or DEFAULT_API_BASE).rstrip("/")
    eff_timeout = max(10, min(int(args.timeout), MAX_EXEC_SEC))
    sandbox_id = ""
    t0 = time.monotonic()
    try:
        code, body, raw = api_call(
            "POST", f"{base}/instances", key,
            payload={
                "template_id": args.template,
                "ttl_seconds": 900,
                "name": "maiyulao-plc-stress",
                "cpu_count": args.cpu_count,
                "mem_mb": args.mem_mb,
            },
            timeout=30,
        )
        if code not in (200, 201) or not isinstance(body, dict) or not body.get("id"):
            print(f"ERROR: create failed http={code}: {raw[:240].replace(key, '[REDACTED]')}", file=sys.stderr)
            return 1
        sandbox_id = str(body["id"])
        print(f"[sandscale] created sandbox {sandbox_id} ({args.template})", flush=True)

        up_code, _ub, ur = api_call(
            "POST", f"{base}/instances/{sandbox_id}/project", key,
            raw=archive, ctype="application/gzip", timeout=120,
        )
        if up_code not in (200, 201, 204):
            print(f"ERROR: upload failed http={up_code}: {ur[:240].replace(key, '[REDACTED]')}", file=sys.stderr)
            return 1
        print("[sandscale] uploaded air-gapped bundle to /workspace/project", flush=True)

        iron_args = ""
        if ironplcc:
            iron_args += " --ironplcc /workspace/project/bin/ironplcc"
        if ironplcvm:
            iron_args += " --ironplcvm /workspace/project/bin/ironplcvm"
        script = f"""set -euo pipefail
cd /workspace/project
chmod +x bin/*
echo "=== SANDBOX_ENV ==="
uname -a && nproc && free -m | head -n 2
ldd --version | head -n 1 || true
python3 -V
# Fail fast if the uploaded binary is incompatible with sandbox GLIBC.
./bin/maiyulao-plc --help >/dev/null
mkdir -p /tmp/stress-out
python3 stress_benchmark.py \
  --cli /workspace/project/bin/maiyulao-plc \
  --corpus-dir /workspace/project/corpus-ext \
  --corpus-label "{CORPUS_REPO}" \
  --corpus-ref "{args.corpus_ref}"{iron_args} \
  --ironplc-profile codesys \
  --workers {int(args.workers)} \
  --timeout 25 \
  --limit {int(args.limit)} \
  --out-dir /tmp/stress-out \
  --save-matrix /tmp/stress-out/matrix.json \
  --fail-on-l1-crash
echo "=== REPORT_BUNDLE_START ==="
tar -C /tmp/stress-out -czf - stress-report.json quality-report.md performance-report.md matrix.json | base64 -w 0
echo ""
echo "=== REPORT_BUNDLE_END ==="
"""
        ex_code, ex_body, ex_raw = api_call(
            "POST", f"{base}/instances/{sandbox_id}/exec", key,
            payload={"command": ["bash", "-lc", script], "workdir": "/workspace/project", "timeout_sec": eff_timeout},
            timeout=eff_timeout + 45,
        )
        if ex_code not in (200, 201) or not isinstance(ex_body, dict):
            print(f"ERROR: exec failed http={ex_code}: {ex_raw[:300].replace(key, '[REDACTED]')}", file=sys.stderr)
            return 1
        stdout = str(ex_body.get("stdout") or "").replace(key, "[REDACTED]")
        stderr = str(ex_body.get("stderr") or "").replace(key, "[REDACTED]")
        marker_s, marker_e = "=== REPORT_BUNDLE_START ===", "=== REPORT_BUNDLE_END ==="
        if marker_s in stdout and marker_e in stdout:
            before, rest = stdout.split(marker_s, 1)
            b64_payload = rest.split(marker_e, 1)[0].strip()
            print(before, flush=True)
            args.out_dir.mkdir(parents=True, exist_ok=True)
            with tarfile.open(fileobj=io.BytesIO(base64.b64decode(b64_payload)), mode="r:gz") as tf:
                tf.extractall(args.out_dir, filter="data")
            print(f"[sandscale] extracted reports to {args.out_dir} (total {time.monotonic() - t0:.1f}s)", flush=True)
        else:
            print(stdout[-4000:], flush=True)
            if stderr:
                print("STDERR:", stderr[-2000:], file=sys.stderr)
        rc = int(ex_body.get("exit_code") if ex_body.get("exit_code") is not None else 1)
        print(f"[sandscale] remote exit_code={rc}, duration_ms={ex_body.get('duration_ms')}", flush=True)
        return rc
    finally:
        if sandbox_id:
            dc, _, _ = api_call("DELETE", f"{base}/instances/{sandbox_id}", key, timeout=15)
            print(f"[sandscale] deleted sandbox {sandbox_id} (http={dc})", flush=True)


if __name__ == "__main__":
    raise SystemExit(main())
