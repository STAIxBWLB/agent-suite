#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

python3 - <<'PY'
from hashlib import sha256
import json
from pathlib import Path
import sys

root = Path("vendor/mcp-stdio")
entries = list(root.rglob("*"))
if root.is_symlink() or any(path.is_symlink() for path in entries):
    sys.exit("MCP socket fixture tree contains a symlink")
record = json.loads((root / "VENDORED.json").read_text())
fixtures = ["fixtures/v1/socket/hello.jsonl", "fixtures/v1/socket/two-sessions.json"]
manifest = (root / "SHA256SUMS").read_bytes()
if record != {
    "repository": "STAIxBWLB/mcp-stdio",
    "tag": "v1.2.0",
    "commit": "c0383627977a31b9dac21785c0883f8a093eb996",
    "manifest": "SHA256SUMS",
    "manifestSha256": sha256(manifest).hexdigest(),
    "fixtures": fixtures,
    "license": "LICENSE",
}:
    sys.exit("MCP socket fixture source metadata or manifest digest mismatch")

files = {"LICENSE", *fixtures}
if {p.relative_to(root).as_posix() for p in entries if p.is_file()} != files | {
    "SHA256SUMS", "VENDORED.json",
}:
    sys.exit("MCP socket fixture file inventory mismatch")

expected = "".join(
    f"{sha256((root / name).read_bytes()).hexdigest()}  {name}\n"
    for name in sorted(files)
)
if manifest.decode() != expected:
    sys.exit("MCP socket fixture digest or manifest inventory mismatch")
print(f"mcp-stdio {record['tag']}: verified {len(fixtures)} socket fixtures and license")
PY
