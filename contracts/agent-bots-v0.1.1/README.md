# agent-bots v0.1.1

The four checksum files come from [agent-bots v0.1.1](https://github.com/STAIxBWLB/agent-bots/releases/tag/v0.1.1) at commit `7f9c5fd9f82e6d36f986c352157a43463464281c`.

- All four archive digests matched the published checksums, the release asset metadata and the table in [#183](https://github.com/STAIxBWLB/agent-suite/issues/183). Each GitHub build attestation verified against the tagged [release workflow](https://github.com/STAIxBWLB/agent-bots/actions/runs/49809085988) and the commit above. Each archive contained only `abot` and `LICENSE`.
- Both macOS binaries have timestamped Developer ID Application signatures and passed `codesign --verify --strict --check-notarization`. The separate `spctl --assess --type execute` check rejected the standalone executables because they are not app bundles.
- On macOS arm64, `abot --version` returned `abot 0.1.1`. Both `abot manifest --json` and `abot --help` exited with status 2 and printed usage to stderr. The usage lists `mcp` and omits `manifest`.
- Run `shasum -a 256 -c SHA256SUMS` here to verify the recorded files offline. Activation tests use synthetic executables.
