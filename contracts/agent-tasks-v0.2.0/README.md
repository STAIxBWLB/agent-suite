# agent-tasks v0.2.0

The four checksum files and `manifest.json` come from [agent-tasks v0.2.0](https://github.com/STAIxBWLB/agent-tasks/releases/tag/v0.2.0) at commit `8dbc94698de28005296babc5bcb28ccacc05b8a9`.

- Each archive matched its SHA-256 and GitHub build attestation for the tagged `.github/workflows/release.yml` workflow. Each contained only the executable `atask` and `LICENSE`.
- On macOS arm64, `atask --version` returned `atask 0.2.0`. The JSON from `atask manifest --json` matched the published asset after parsing. It declares a non-shared MCP server and 13 tools with read-only flags.
- Run `shasum -a 256 -c SHA256SUMS` here to verify the recorded files offline. Activation tests use synthetic executables and the published manifests from this release and [v0.1.0](../agent-tasks-v0.1.0/).
