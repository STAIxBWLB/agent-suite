# agent-channels v0.1.0

The four published checksum files come from [agent-channels v0.1.0](https://github.com/STAIxBWLB/agent-channels/releases/tag/v0.1.0) at commit `643054d9db7f292b503c36b559369b1bdcd0329b`.

- Each archive matched its SHA-256 and GitHub build attestation for the tagged `.github/workflows/release.yml` workflow. Each contained exactly the executable `achan` and `LICENSE`.
- On macOS arm64, `achan --version` returned `achan 0.1.0`. The help listed no manifest command and `achan manifest --json` exited with status 2.
- Run `shasum -a 256 -c SHA256SUMS` here to verify the recorded files offline. The activation tests build local archives with synthetic binaries.
