#!/usr/bin/env bash
set -euo pipefail
# Optional argument: a copy of vendor/agent-hosts to verify (tamper test).
cd "${1:-$(dirname "$0")/../vendor/agent-hosts}"

python3 - <<'PY'
from hashlib import sha256
import json
from pathlib import Path
import sys

record = json.loads(Path("VENDORED.json").read_text())
for name, digest in record["derivedFiles"].items():
    if sha256(Path(name).read_bytes()).hexdigest() != digest:
        sys.exit(f"agent-hosts derived file digest mismatch: {name}")
manifest = Path(record["manifest"])
data = manifest.read_bytes()
if sha256(data).hexdigest() != record["manifestSha256"]:
    sys.exit("agent-hosts fixture manifest digest mismatch")
root = manifest.parent
expected_root = {"VENDORED.json", root.name, *record["derivedFiles"]}
root_entries = list(Path(".").iterdir())
if {path.name for path in root_entries} != expected_root or any(path.is_symlink() for path in root_entries):
    sys.exit("agent-hosts vendor root inventory mismatch")
expected = {}
for line in data.decode().splitlines():
    digest, name = line.split("  ", 1)
    if name in expected:
        sys.exit(f"duplicate fixture in manifest: {name}")
    expected[name] = digest
actual = set()
for path in root.rglob("*"):
    if path.is_symlink():
        sys.exit(f"unexpected symlink: {path}")
    if path.is_file() and path != manifest:
        actual.add(path.relative_to(root).as_posix())
if actual != expected.keys():
    sys.exit(f"agent-hosts fixture inventory mismatch: missing {sorted(expected.keys() - actual)}, extra {sorted(actual - expected.keys())}")
for name, digest in expected.items():
    if sha256((root / name).read_bytes()).hexdigest() != digest:
        sys.exit(f"agent-hosts fixture digest mismatch: {name}")
print(f"agent-hosts {record['tag']}: verified {len(expected)} fixture files")
PY
