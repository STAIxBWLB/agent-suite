# agent-channels v0.1.5

The four checksum files come from [agent-channels v0.1.5](https://github.com/STAIxBWLB/agent-channels/releases/tag/v0.1.5) at commit `5adee1974620c11da09e495c8de0279f3c02d79f`. Each archive matched both the published SHA-256 and the release metadata. GitHub attestation verification checked the source commit and `refs/tags/v0.1.5` for each archive. All four attestations identify the [release workflow run](https://github.com/STAIxBWLB/agent-channels/actions/runs/52117241305).

| Target | Published archive SHA-256 | Native release smoke test | Suite capability check |
| --- | --- | --- | --- |
| aarch64-apple-darwin | [a079aa48](achan-v0.1.5-aarch64-apple-darwin.sha256) | [Passed](https://github.com/STAIxBWLB/agent-channels/actions/runs/52117241305/job/161156808995) | Manifest and MCP executed |
| x86_64-apple-darwin | [f0b8ca7b](achan-v0.1.5-x86_64-apple-darwin.sha256) | [Passed](https://github.com/STAIxBWLB/agent-channels/actions/runs/52117241305/job/161156808932) | Static inspection |
| aarch64-unknown-linux-gnu | [104bc5b3](achan-v0.1.5-aarch64-unknown-linux-gnu.sha256) | [Passed](https://github.com/STAIxBWLB/agent-channels/actions/runs/52117241305/job/161156808974) | Static inspection |
| x86_64-unknown-linux-gnu | [e6dc3d5e](achan-v0.1.5-x86_64-unknown-linux-gnu.sha256) | [Passed](https://github.com/STAIxBWLB/agent-channels/actions/runs/52117241305/job/161156809005) | Static inspection |

Each executable matched the target architecture. Both macOS executables passed `codesign --verify --strict --check-notarization`. The archives contained the same paths under `adapters/`, `scripts/`, `console/` and `skills/`, plus `achan` and `LICENSE`. The API 1 plugin at `console/plugin.ts` had SHA-256 `146b9e865a6da2f05347355ade2f856aff660acb9c48794bbbe7a749ee626e00` on every target.

All four archives carried identical trees for `achan-fetch`, `achan-file`, `achan-send` and `achan-triage`. Each included its own `SKILL.md` and all referenced files under its own `references/` and `scripts/` directories, including the four provider guides for fetch and send. No archive contained symlinks. The parent traversal in `achan-fetch/scripts/run.sh` starts at the Python interpreter's directory.

In an isolated home on macOS arm64, `achan --version` returned `achan 0.1.5` and `achan manifest --json` produced [manifest.json](manifest.json) byte for byte. Both `achan mcp` and `achan mcp --workspace <directory>` accepted initialization. Their `tools/list` responses contained only `achan_status`, `achan_pending`, `achan_inspect`, `achan_doctor`, `achan_item_check` and `achan_item_plan`, each with `readOnlyHint: true`. Suite did not execute the other three binaries or contact providers.

A fresh offline install on macOS arm64 used the verified release archive and checksum in an isolated Suite home. A Codex-only sync registered six tools and linked four skills. All 25 files reached through the links matched the archive and `asuite status` reported all four links as `aligned`. A repeat made no changes. Default sync preserved the links and left the other host untouched. Named undo restored the original config bytes and removed the links.

Run `shasum -a 256 -c SHA256SUMS` here for offline verification. Activation tests use synthetic archives with the published manifests. The upgrade test starts with [v0.1.1](../agent-channels-v0.1.1/manifest.json), which has three tools and no skills.
