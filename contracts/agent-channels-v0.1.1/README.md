# agent-channels v0.1.1

The four checksum files come from [agent-channels v0.1.1](https://github.com/STAIxBWLB/agent-channels/releases/tag/v0.1.1) at commit `48b74d906d8f99c21346d504533e2bd6d4da9723`. Each archive matched both its published SHA-256 and the digest in the release metadata. GitHub attestation verification for each archive required the commit above, `refs/tags/v0.1.1` and the [release workflow](https://github.com/STAIxBWLB/agent-channels/actions/runs/50050044046).

| Target | Published archive SHA-256 | Native release check | Suite capability check |
| --- | --- | --- | --- |
| aarch64-apple-darwin | [4cff6802](achan-v0.1.1-aarch64-apple-darwin.sha256) | [Passed](https://github.com/STAIxBWLB/agent-channels/actions/runs/50050044046/job/154297163870) | Manifest and MCP executed |
| x86_64-apple-darwin | [19b79c2f](achan-v0.1.1-x86_64-apple-darwin.sha256) | [Passed](https://github.com/STAIxBWLB/agent-channels/actions/runs/50050044046/job/154297163974) | Static inspection |
| aarch64-unknown-linux-gnu | [6b414239](achan-v0.1.1-aarch64-unknown-linux-gnu.sha256) | [Passed](https://github.com/STAIxBWLB/agent-channels/actions/runs/50050044046/job/154297163916) | Static inspection |
| x86_64-unknown-linux-gnu | [a7826793](achan-v0.1.1-x86_64-unknown-linux-gnu.sha256) | [Passed](https://github.com/STAIxBWLB/agent-channels/actions/runs/50050044046/job/154297164218) | Manifest and MCP executed |

The producer's [offline smoke test](https://github.com/STAIxBWLB/agent-channels/blob/v0.1.1/scripts/smoke.sh) checked the native architecture, version and PDF inspection on each target. Both downloaded macOS executables also passed `codesign --verify --strict --check-notarization`.

Each archive contained exactly `achan`, `LICENSE` and `console/plugin.ts`. Each executable matched its target architecture and contained the three tool names, the plugin path and `--workspace`. The four API 1 plugins had the same SHA-256, `87a01155767c10665266cd169a096c096f6c140c3a04aea1738a848d1151010c`. The plugin reads `ACHAN_WORKSPACE` and runs `../achan`. Suite leaves it unregistered because the console manifest cannot provide per-plugin environment variables.

In isolated homes on macOS arm64 and Linux x86_64, `achan --version` returned `achan 0.1.1` and `achan manifest --json` produced the same bytes as [manifest.json](manifest.json). Both `achan mcp` and `achan mcp --workspace <directory>` accepted initialization and listed only `achan_status`, `achan_pending` and `achan_inspect`, all with `readOnlyHint: true`. The static checks on the other two targets did not exercise their MCP processes.

Run `shasum -a 256 -c SHA256SUMS` here to check the recorded files offline. Activation tests use synthetic executables and this release's manifest.
