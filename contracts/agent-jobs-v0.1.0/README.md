# agent-jobs v0.1.0

The four published checksum files come from [agent-jobs v0.1.0](https://github.com/STAIxBWLB/agent-jobs/releases/tag/v0.1.0) at commit `1c16f9999fc7852b023d8dd12af52b627c30e86a`.

- Each archive matched its SHA-256 and GitHub build attestation for the tagged `.github/workflows/release.yml` workflow. Each contained exactly the executable `ajob` and `LICENSE`.
- On macOS arm64, `ajob manifest --json` exited with status 2 and `ajob --help` listed no manifest command. A separate `ajob --version` check returned `ajob 0.1.0`.
- Run `shasum -a 256 -c SHA256SUMS` here to verify the recorded files offline. The activation tests package synthetic binaries and record their arguments.
