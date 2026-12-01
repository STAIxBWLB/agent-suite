#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
cargo metadata --locked --offline --no-deps --format-version 1 |
  python3 -c '
import json
import sys

allowed = {"suite-cli": {"suite-catalog", "suite-hosts"}, "suite-catalog": set(), "suite-hosts": set()}
packages = json.load(sys.stdin)["packages"]
for package in packages:
    source = package["name"]
    for dependency in package["dependencies"]:
        target = dependency["name"]
        if (target in allowed or dependency.get("path") is not None) and target not in allowed[source]:
            sys.exit(f"Forbidden workspace dependency: {source} -> {target}")
'
