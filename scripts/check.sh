#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
python3 scripts/bench-mcp-shim.py --self-check
scripts/check-changelog.sh --self-check
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
scripts/check-crate-edges.sh --self-check
scripts/check-vendor.sh
scripts/check-vendor-tamper.sh
scripts/check-transcripts.sh
scripts/check-vendor-mcp-stdio.sh
(cd crates/suite-cli/tests/fixtures/dotfiles-store && shasum -a 256 -c SHA256SUMS)
(
  cd contracts/structure
  find upstream -type f | LC_ALL=C sort > "$scratch/structure-files"
  cut -d ' ' -f 3- SHA256SUMS | LC_ALL=C sort | diff - "$scratch/structure-files"
  shasum -a 256 -c SHA256SUMS
)
(cd contracts/fixtures && shasum -a 256 -c SHA256SUMS)
(cd contracts/store-layout-v1 && shasum -a 256 -c SHA256SUMS)
(cd contracts/govern-apply-v1 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-hub-relay-v1 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-lean-v0.5.0 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-channels-v0.1.0 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-channels-v0.1.1 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-channels-v0.1.5 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-jobs-v0.1.0 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-jobs-v0.4.0 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-jobs-v0.5.0 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-bots-v0.2.0 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-tasks-v0.1.0 && shasum -a 256 -c SHA256SUMS)
(cd contracts/agent-tasks-v0.2.0 && shasum -a 256 -c SHA256SUMS)
# Keep rustup and Cargo on the pre-fetched toolchain while isolating the suite.
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export HOME="$scratch/home"
export AGENTHUB_HOME="$scratch/agent-hub"
export AGENT_SUITE_HOME="$scratch/agent-suite"
mkdir -p "$HOME" "$AGENTHUB_HOME" "$AGENT_SUITE_HOME"
cargo test --workspace --locked --offline -- --test-threads=2
cargo run --quiet --locked --offline --bin asuite -- help |
  awk '/^Commands:$/ { commands=1; next } commands && /^[^[:space:]]/ { commands=0; next } commands && NF { print $1 }' > "$scratch/commands"
awk -F '`' '/^\| `asuite [^ -]/ { split($2, words, " "); print words[2] }' README.md |
  diff - "$scratch/commands"
test -f .agenthub/sdlc.toml
test -f scripts/structure-budget.baseline.json
cargo run --quiet --locked --offline --bin asuite -- structure check
