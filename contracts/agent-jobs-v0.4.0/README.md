# agent-jobs v0.4.0

The four checksum files come from [agent-jobs v0.4.0](https://github.com/STAIxBWLB/agent-jobs/releases/tag/v0.4.0) at commit `c161370b1872d58e26489b664da7162a43b8dfd9`. Each archive matched both its published SHA-256 and the digest in the release metadata. GitHub attestation verification for each archive required the commit above, `refs/tags/v0.4.0` and the [release workflow](https://github.com/STAIxBWLB/agent-jobs/actions/runs/51897289529).

| Target | Published archive SHA-256 | Native release check | Suite capability check |
| --- | --- | --- | --- |
| aarch64-apple-darwin | [cc0b6573](ajob-v0.4.0-aarch64-apple-darwin.sha256) | [Passed](https://github.com/STAIxBWLB/agent-jobs/actions/runs/51897289529/job/160453806906) | Manifest and MCP executed |
| x86_64-apple-darwin | [fa204a85](ajob-v0.4.0-x86_64-apple-darwin.sha256) | [Passed](https://github.com/STAIxBWLB/agent-jobs/actions/runs/51897289529/job/160453806934) | Static inspection |
| aarch64-unknown-linux-gnu | [cc6e227e](ajob-v0.4.0-aarch64-unknown-linux-gnu.sha256) | [Passed](https://github.com/STAIxBWLB/agent-jobs/actions/runs/51897289529/job/160453806907) | Static inspection |
| x86_64-unknown-linux-gnu | [eb2124c5](ajob-v0.4.0-x86_64-unknown-linux-gnu.sha256) | [Passed](https://github.com/STAIxBWLB/agent-jobs/actions/runs/51897289529/job/160453806926) | Manifest and MCP executed |

The producer's [smoke test](https://github.com/STAIxBWLB/agent-jobs/blob/v0.4.0/scripts/smoke.sh) ran the native executable on each target. It checked the version, the manifest, a simulated install, run and rollback, and an `ajob mcp` session that called `ajob_receipts`. The Linux runs were offline, on glibc 2.17. Both downloaded macOS executables also passed `codesign --verify --strict --check-notarization`.

Each archive contained exactly `ajob` and `LICENSE`. Each executable matched its target architecture.

In isolated homes on macOS arm64 and Linux x86_64, `ajob --version` returned `ajob 0.4.0` and `ajob manifest --json` produced the same bytes as [manifest.json](manifest.json). Both `ajob mcp`, started in a workspace, and `ajob mcp --workspace <directory>`, started outside it, accepted initialization and listed only `ajob_status`, `ajob_next` and `ajob_receipts`, all with `readOnlyHint: true`. In both modes `ajob_next` answered for a job of that workspace, and the session left no new file. The Suite check did not run the executables of the other two targets.

Run `shasum -a 256 -c SHA256SUMS` here to check the recorded files offline. Activation tests use synthetic executables and this release's manifest.
