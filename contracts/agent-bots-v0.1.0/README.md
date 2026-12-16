# agent-bots v0.1.0

The four checksum files come from [agent-bots v0.1.0](https://github.com/STAIxBWLB/agent-bots/releases/tag/v0.1.0) at commit `953990a08399a15a715411ddc1ca8bfeeee46e08`.

- All four archive digests matched the published checksums and the table in [#183](https://github.com/STAIxBWLB/agent-suite/issues/183). Each GitHub build attestation verified against the tagged `.github/workflows/release.yml` workflow. Each archive contained only the executable `abot` and `LICENSE`.
- On macOS, `codesign` and `otool -l` showed an ad-hoc linker signature on arm64 and no signature on x86_64.
- On macOS arm64, `abot --version` returned `abot 0.1.0`. Both `abot manifest --json` and `abot --help` exited with status 2 and printed usage to stderr. The usage lists `mcp` and omits `manifest`.
- Run `shasum -a 256 -c SHA256SUMS` here to verify the recorded files offline. Activation tests use synthetic executables.
