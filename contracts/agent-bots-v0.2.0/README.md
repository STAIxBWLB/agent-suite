# agent-bots v0.2.0

The four checksum files come from [agent-bots v0.2.0](https://github.com/STAIxBWLB/agent-bots/releases/tag/v0.2.0) at commit `4d7cc95637dbf863c072cd835b59fb2968c901bb`. All four archives matched their published checksums and GitHub asset digests. Each attestation verified against the [release workflow](https://github.com/STAIxBWLB/agent-bots/actions/runs/51810843466), tag and commit. Each archive contained only `abot` and `LICENSE`. Both macOS executables passed `codesign --verify --strict --check-notarization`.

[manifest.json](manifest.json) is the unchanged output of `abot manifest --json` from the macOS arm64 archive. Run `shasum -a 256 -c SHA256SUMS` here to verify the five files offline.

## Activation on macOS arm64

With an empty environment apart from a private PATH, TMPDIR, HOME, AGENTHUB_HOME and AGENT_SUITE_HOME, asuite 0.1.44 installed the verified archive using `install abot --version 0.2.0` and a local download stub. This checked explicit activation. The bundled minimum is tested separately with synthetic releases.

- With ten empty host roots and a console directory, `asuite sync --json` returned an empty array. `asuite sync --tools abot --json` proposed exactly one addition each for Claude, Codex, Copilot, Gemini, Jcode, Kimi, Kiro, OpenCode, Pi and Qwen. Neither preview created the files.
- Applying the named sync only in those temporary roots returned the same actions. Parsing each JSON or TOML file showed one server named `abot`, launched by the suite's stable `bin/asuite` with arguments `mcp-shim` and `abot`. OpenCode combined these into one command array.
- No skill, instruction block or console plugin was proposed. The console directory stayed empty and `asuite blocks --json` returned an empty array. Named undo reported ten removals.
