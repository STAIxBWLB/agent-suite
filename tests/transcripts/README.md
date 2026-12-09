# MCP transcript fixtures

The v1 directory vendors protocol transcripts from STAIxBWLB/mcp-stdio tag v1.4.1, commit 1f436dbf3b1e26950396965f549654c11a03d767. VENDORED.json records the source and fixture list. SHA256SUMS records the fixture and license digests. Run scripts/check-transcripts.sh from the repository root to verify the inventory and hashes offline.

Each JSONL line is a TranscriptCase. Its id identifies the case, input is the newline-delimited client stream, output is the expected server stream, and optional packageOutput records a consumer-specific expected stream. Some cases also carry tool schemas and fixture metadata used to construct the test backend. The line contents are copied byte-for-byte from upstream.

The consumer transcript pairs are agent-mem-protocol.jsonl and agent-mem.jsonl for amem, vault-mem-protocol.jsonl and vault-mem.jsonl for vmem, agent-research-protocol.jsonl and agent-research.jsonl for ares, agent-review-protocol.jsonl and agent-review.jsonl for arev, and agent-decide-protocol.jsonl and agent-decide.jsonl for adec. The generic 2026-07-28.jsonl file exercises stateless discovery, request metadata, and echo calls. The two Python backends are local test support.

These fixtures test protocol framing, initialize and stateless handshakes, tools/list, and benign fixture-server calls.

The offline family tests also replay each opted-in package's transcripts through a versioned Unix socket. They stage the exact release manifest from contracts/fixtures and use a local replay server. The server checks the hello version and environment allowlist. The test requires a socket session for each opted-in package and checks that none of its cases fall back to stdio.

## Offline benchmark fixture

After building the CLI and fixture example, the example stages a local package tree and its install receipt. The real CLI install activates it and captures the snapshot from the inert backend. The benchmark then confirms the initialize handshake returns from the lazy snapshot without starting that backend. On Linux the benchmark reads the shim process's RSS high-water mark after the initialize response. On macOS it reads the child's peak RSS after exit.

```sh
cargo build --release --locked --offline -p suite-cli --bin asuite --example shim-bench-fixture
scratch="$(mktemp -d)"
export HOME="$scratch/home" AGENT_SUITE_HOME="$scratch/suite" AGENTHUB_HOME="$scratch/hub"
mkdir -p "$HOME" "$AGENTHUB_HOME"
target/release/examples/shim-bench-fixture "$AGENT_SUITE_HOME"
target/release/asuite install bench --version 1.0.0
export ASUITE_BENCH_BACKEND_MARKER="$scratch/backend-started"
python3 scripts/bench-mcp-shim.py target/release/asuite bench --output mcp-shim-benchmark.json
```
