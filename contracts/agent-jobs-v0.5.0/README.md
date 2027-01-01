# agent-jobs v0.5.0

The four checksum files come from [agent-jobs v0.5.0](https://github.com/STAIxBWLB/agent-jobs/releases/tag/v0.5.0) at commit `64fc5fb8d74842eaedef332998feb3cc65859e13`. Each archive matched both its published SHA-256 and the digest in the release metadata. GitHub attestation verification for each archive required the commit above, `refs/tags/v0.5.0` and the release workflow. All four attestations identify the [release workflow run](https://github.com/STAIxBWLB/agent-jobs/actions/runs/53185566599).

| Target | Published archive SHA-256 | Native release check | Suite capability check |
| --- | --- | --- | --- |
| aarch64-apple-darwin | [a25db4c7](ajob-v0.5.0-aarch64-apple-darwin.sha256) | [Passed](https://github.com/STAIxBWLB/agent-jobs/actions/runs/53185566599/job/164700168363) | Manifest and MCP executed |
| x86_64-apple-darwin | [ff880374](ajob-v0.5.0-x86_64-apple-darwin.sha256) | [Passed](https://github.com/STAIxBWLB/agent-jobs/actions/runs/53185566599/job/164700168366) | Static inspection |
| aarch64-unknown-linux-gnu | [aa261427](ajob-v0.5.0-aarch64-unknown-linux-gnu.sha256) | [Passed](https://github.com/STAIxBWLB/agent-jobs/actions/runs/53185566599/job/164700168332) | Static inspection |
| x86_64-unknown-linux-gnu | [e670c13a](ajob-v0.5.0-x86_64-unknown-linux-gnu.sha256) | [Passed](https://github.com/STAIxBWLB/agent-jobs/actions/runs/53185566599/job/164700168317) | Static inspection |

The producer's [smoke test](https://github.com/STAIxBWLB/agent-jobs/blob/v0.5.0/scripts/smoke.sh) ran the native executable on each target. It checks the version, the manifest, a simulated install, run and rollback, and an `ajob mcp` session that calls `ajob_receipts`. Both downloaded macOS executables also passed `codesign --verify --strict --check-notarization`.

Each archive contained exactly `ajob`, `LICENSE` and `console/plugin.ts`, without symbolic links. Each executable matched its target architecture. The API 1 plugin had SHA-256 `cf0dd9c661173c1c03ff89756d81b039c375f5d5da08bf9f6ee60c55abdeca19` on every target. Suite did not load it in a console.

In an isolated home on macOS arm64, `ajob --version` returned `ajob 0.5.0` and `ajob manifest --json` produced [manifest.json](manifest.json) byte for byte. Both `ajob mcp`, started in a workspace, and `ajob mcp --workspace <directory>` accepted initialization and answered a call of `ajob_status`. Their `tools/list` responses contained only `ajob_status`, `ajob_next` and `ajob_receipts`, each with `readOnlyHint: true`. The same executable passed the producer's smoke test again. Its scheduler was simulated. Suite did not execute the other three binaries.

Run `shasum -a 256 -c SHA256SUMS` here to check the recorded files offline. Activation tests use synthetic executables with the published manifests. The tests for a release without a plugin use [v0.4.0](../agent-jobs-v0.4.0/manifest.json).
