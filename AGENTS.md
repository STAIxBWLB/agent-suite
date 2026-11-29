# agent-suite

## Workflow

- Plan of record: issue #1. Implement only a phase spec (`U1` to `U5`) the owner has started, on a branch `<type>/<N>-<slug>` inside `.worktrees/`, with a draft PR.
- When code must differ from the spec, change the spec issue first.
- Conventional English commits that reference the issue. Add no `Co-authored-by` trailer unless asked.
- Keep internal hostnames, private addresses, account and tunnel ids, person names and credentials out of code, fixtures, commits, issues and PRs.
- Keep an unimplemented phase out of `README.md` command tables and the CLI definitions.

## Verification

- From `U1` on, run `CARGO_BUILD_JOBS=2 scripts/check.sh` before reporting completion and report its output.
- On a workstation use `CARGO_BUILD_JOBS=2` and `-- --test-threads=2`. Never copy `target/` between worktrees.
- Tests run offline against temporary `HOME`, `AGENTHUB_HOME` and `AGENT_SUITE_HOME` directories and local fixtures. Never touch a real host config or the real suite home in a test.

## Invariants

- A write to a host config, console plugin manifest or service unit previews by default and changes files only with `--apply`. It preserves foreign keys and formatting, refuses a symlinked config file and records a receipt that restores the before image.
- A running process keeps the version it started with. Activation moves `current` for new processes only and stops nothing.
- A host MCP entry names the stable launcher, never a versioned path.
- Never delete a version directory a live process uses. For GC, skip and report own-UID processes whose inspection is permission-denied. If listing processes fails or inspection fails for another reason, delete nothing and name the failure. See issue #2, GC.
- `suite-shim` links no async runtime, HTTP client, archive code or SQLite.
- A socket lives in a `0700` directory with mode `0600`, and the server checks the peer user id before it reads a frame.
- A contract owned by another repository (CLI output, host entries and receipts, MCP transcripts) is vendored from an exact tag with a digest manifest. Do not re-implement it from memory.
- Pins, ranges and tool grant lists are data (`catalog/v1.toml`, a tool's `manifest --json`), not constants.

## Things agents get wrong

- Removing a lock file for a dead holder with a check followed by `unlink`. Use a kernel-released lock on a descriptor, or fail closed and name the stale lock (observed 2026-10-27, `agent-hub` PR #907; recheck when editing lock helpers).
- Writing `close`, `fix` or `resolve` in any form directly before `#N` or `owner/repo#N` when the merge should not close that issue, negations included (observed 2026-10-24, `agent-mem` PR #36; recheck when changing closing-reference gates).
- Resolving `current` to a versioned path when writing a host MCP entry. It pins sessions to an old version across updates (observed 2026-11-29: `ares mcp` ran `0.3.1` while `0.6.0` was current; recheck when editing `suite-hosts`).
