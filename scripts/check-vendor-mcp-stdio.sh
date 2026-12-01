#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

python3 - <<'PY'
from hashlib import sha256
import json
from pathlib import Path
import sys

root = Path("vendor/mcp-stdio")
tag = "v1.2.0"
commit = "c0383627977a31b9dac21785c0883f8a093eb996"
fixtures = ["fixtures/v1/socket/hello.jsonl", "fixtures/v1/socket/two-sessions.json"]


def fail(cause):
    sys.exit(
        f"{cause}. Re-copy the files from STAIxBWLB/mcp-stdio {tag} ({commit}), "
        "then regenerate SHA256SUMS and manifestSha256 in VENDORED.json."
    )


def read(name):
    path = root / name
    try:
        return path.read_bytes()
    except OSError as error:
        fail(f"Cannot read {path}: {error.strerror}")


entries = list(root.rglob("*"))
symlink = next((path for path in [root, *entries] if path.is_symlink()), None)
if symlink:
    fail(f"MCP socket fixture tree contains a symlink: {symlink}")

try:
    metadata = json.loads(read("VENDORED.json"))
except ValueError as error:
    fail(f"Invalid {root / 'VENDORED.json'}: {error}")
if not isinstance(metadata, dict):
    fail("MCP socket fixture source metadata is not an object in VENDORED.json")
recorded_digest = metadata.pop("manifestSha256", None)
if metadata != {
    "repository": "STAIxBWLB/mcp-stdio",
    "tag": tag,
    "commit": commit,
    "manifest": "SHA256SUMS",
    "fixtures": fixtures,
    "license": "LICENSE",
}:
    fail("MCP socket fixture source metadata mismatch in VENDORED.json")

manifest = read("SHA256SUMS")
if recorded_digest != sha256(manifest).hexdigest():
    fail("MCP socket fixture manifest digest mismatch: SHA256SUMS differs from manifestSha256")

files = {"LICENSE", *fixtures}
expected_paths = files | {"SHA256SUMS", "VENDORED.json"}
actual_paths = {path.relative_to(root).as_posix() for path in entries if path.is_file()}
missing = expected_paths - actual_paths
extra = actual_paths - expected_paths
if missing or extra:
    fail(f"MCP socket fixture inventory mismatch: missing {sorted(missing)}, extra {sorted(extra)}")

expected = {
    name: f"{sha256(read(name)).hexdigest()}  {name}".encode()
    for name in sorted(files)
}
if manifest != b"\n".join(expected.values()) + b"\n":
    lines = set(manifest.splitlines())
    changed = [name for name, line in expected.items() if line not in lines]
    cause = f"fixture digest mismatch for {', '.join(changed)}" if changed else "unexpected entries or format in SHA256SUMS"
    fail(f"MCP socket fixture verification failed: {cause}")
print(f"mcp-stdio {tag}: verified {len(fixtures)} socket fixtures and license")
PY
