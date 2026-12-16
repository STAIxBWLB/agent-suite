# agent-tasks v0.1.0

The four checksum files and `manifest.json` come from [agent-tasks v0.1.0](https://github.com/STAIxBWLB/agent-tasks/releases/tag/v0.1.0) at commit `b47ab4dc6cf361a780c02eaea4fbc6f180200ed3`.

- Each archive matched its SHA-256 and GitHub build attestation for the tagged `.github/workflows/release.yml` workflow. Each contained only the executable `atask` and `LICENSE`.
- On macOS arm64, `atask --version` returned `atask 0.1.0` and `atask manifest --json` matched the published `manifest.json` byte for byte. The manifest declares the name and version only.
- Run `shasum -a 256 -c SHA256SUMS` here to verify the recorded files offline. The activation tests use synthetic executables and the published manifest for 0.1.0.
