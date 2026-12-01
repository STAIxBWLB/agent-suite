#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root"

python3 - <<'PY'
from hashlib import sha256
import json
from pathlib import Path
import sys

root = Path("tests/transcripts")
record = json.loads((root / "VENDORED.json").read_text())
expected = set(record["fixtures"])
if record != {
    "repository": "STAIxBWLB/mcp-stdio",
    "tag": "v0.6.0",
    "commit": "fa753baa56365b7790c68d3e39a2c16c454d5be2",
    "manifest": "SHA256SUMS",
    "fixtureRoot": "v1",
    "fixtures": sorted(expected),
    "license": "LICENSE",
    "supportFiles": ["benchmark-backend.py", "replay-backend.py"],
}:
    sys.exit("unexpected MCP transcript source metadata")

manifest = {}
for line in (root / record["manifest"]).read_text().splitlines():
    digest, name = line.split("  ", 1)
    if name in manifest:
        sys.exit(f"duplicate transcript manifest path: {name}")
    manifest[name] = digest
expected_paths = {
    "LICENSE",
    *record["supportFiles"],
    *(f"{record['fixtureRoot']}/{name}" for name in expected),
}
if manifest.keys() != expected_paths:
    sys.exit("MCP transcript manifest inventory mismatch")
actual_paths = {
    path.relative_to(root).as_posix()
    for path in root.rglob("*")
    if path.is_file() and path.name not in {"README.md", "VENDORED.json", "SHA256SUMS"}
}
if actual_paths != expected_paths:
    sys.exit("MCP transcript file inventory mismatch")
for name, digest in manifest.items():
    if sha256((root / name).read_bytes()).hexdigest() != digest:
        sys.exit(f"MCP transcript digest mismatch: {name}")

print(f"mcp-stdio {record['tag']}: verified {len(expected)} transcripts and license")
PY
