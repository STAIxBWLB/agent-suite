#!/usr/bin/env bash
# Check workspace crate edges. With --self-check, also prove that the rules
# refuse a forbidden graph.
set -euo pipefail
cd "$(dirname "$0")/.."

check='
import json
import sys

allowed = {"suite-cli": {"suite-govern", "suite-catalog", "suite-hosts", "suite-mux", "suite-secrets", "suite-shim", "suite-supervisor"}, "suite-catalog": {"suite-shim"}, "suite-govern": set(), "suite-hosts": set(), "suite-mux": set(), "suite-secrets": set(), "suite-shim": set(), "suite-supervisor": {"suite-govern", "suite-catalog", "suite-hosts"}}
# The per-session crates must not reach the credential store or age, directly or not.
isolated = {"suite-shim", "suite-mux"}
forbidden = {"suite-secrets", "age"}
metadata = json.load(sys.stdin)
packages = {package["id"]: package for package in metadata["packages"]}
for package in packages.values():
    source = package["name"]
    if source not in allowed:
        continue
    for dependency in package["dependencies"]:
        target = dependency["name"]
        if target == "staix-cli-output" and (
            source != "suite-cli"
            or dependency.get("source") != "git+https://github.com/STAIxBWLB/cli-output.git?tag=v0.1.7"
        ):
            sys.exit("Only suite-cli may use staix-cli-output, pinned to git tag v0.1.7")
        if source == "suite-shim" and target not in {"libc", "serde", "serde_json", "tempfile"}:
            sys.exit(f"Forbidden shim dependency: {target}")
        if (target in allowed or dependency.get("path") is not None) and target not in allowed[source]:
            sys.exit(f"Forbidden workspace dependency: {source} -> {target}")
graph = {node["id"]: [dep["pkg"] for dep in node["deps"]] for node in metadata["resolve"]["nodes"]}
for root in [id for id, package in packages.items() if package["name"] in isolated]:
    seen, pending = set(), list(graph.get(root, []))
    while pending:
        current = pending.pop()
        if current in seen:
            continue
        seen.add(current)
        reached = packages[current]["name"]
        if reached in forbidden:
            sys.exit("Forbidden path: " + packages[root]["name"] + " reaches " + reached)
        pending.extend(graph.get(current, []))
'

if [[ "${1:-}" == "--self-check" ]]; then
  # suite-mux -> helper -> suite-secrets must be refused.
  fixture='{"packages":[
    {"id":"mux","name":"suite-mux","dependencies":[{"name":"helper"}]},
    {"id":"helper","name":"helper","dependencies":[{"name":"suite-secrets"}]},
    {"id":"secrets","name":"suite-secrets","dependencies":[]}],
   "resolve":{"nodes":[
    {"id":"mux","deps":[{"pkg":"helper"}]},
    {"id":"helper","deps":[{"pkg":"secrets"}]},
    {"id":"secrets","deps":[]}]}}'
  if output=$(python3 -c "$check" <<<"$fixture" 2>&1); then
    echo "self-check failed: a path from suite-mux to suite-secrets was accepted" >&2
    exit 1
  fi
  [[ "$output" == *"Forbidden path: suite-mux reaches suite-secrets"* ]] || {
    echo "self-check failed: unexpected refusal: $output" >&2
    exit 1
  }
fi

cargo metadata --locked --offline --format-version 1 | python3 -c "$check"
