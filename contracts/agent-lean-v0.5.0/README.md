# agent-lean v0.5.0

Source [STAIxBWLB/agent-lean v0.5.0](https://github.com/STAIxBWLB/agent-lean/releases/tag/v0.5.0), commit `8721eaad19d1af099723adea1fd40fc4c7a126f2`.

- `LICENSE` and `plugin/bin/alean` come from the tagged source tree. The launcher is a test fixture only.
- The three published `.sha256` files name the release archives. Each archive passed its checksum and GitHub build attestation check for the tagged release workflow. All contained exactly `LICENSE`, `alean` and the same `alean-block.md`.
- `manifest.json` captures `alean manifest --json` on macOS arm64. The archived block matched `alean block` byte for byte.

Run `shasum -a 256 -c SHA256SUMS` here to check the vendored files offline. The tests generate local archives with synthetic binaries.
