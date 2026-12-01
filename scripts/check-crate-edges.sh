#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
cargo metadata --locked --offline --no-deps --format-version 1 |
  python3 -c '
import json
import sys

allowed = {"suite-cli": {"suite-catalog", "suite-hosts", "suite-mux", "suite-shim", "suite-supervisor"}, "suite-catalog": {"suite-shim"}, "suite-hosts": set(), "suite-mux": set(), "suite-shim": set(), "suite-supervisor": {"suite-catalog", "suite-hosts"}}
packages = json.load(sys.stdin)["packages"]
for package in packages:
    source = package["name"]
    for dependency in package["dependencies"]:
        target = dependency["name"]
        if source == "suite-shim" and target not in {"libc", "serde", "serde_json", "tempfile"}:
            sys.exit(f"Forbidden shim dependency: {target}")
        if (target in allowed or dependency.get("path") is not None) and target not in allowed[source]:
            sys.exit(f"Forbidden workspace dependency: {source} -> {target}")
'
