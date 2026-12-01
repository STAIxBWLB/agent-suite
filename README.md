# agent-suite (`asuite`)

One Rust binary that installs the agent tool family, wires it into coding hosts and runs its local MCP layer: `ahub`, `amem`, `vmem`, `vmem-ui`, `acon`, `ares`, `arev`, `adec`, `atex`, `ahwp`, `asrv`, `askill` and the `ahub-*` companions.

The plan of record and delivery phases are in issue #1. The initial CLI is under development in issue #2.

## Commands

| Command | Purpose |
| --- | --- |
| `asuite install` | Install and activate one or more tools. |
| `asuite update` | Update selected tools or all active tools. |
| `asuite rollback` | Activate a tool's previous version. |
| `asuite list` | Inspect installed and active versions, live processes, and compatibility. |
| `asuite gc` | Remove inactive versions after checking running processes. |
| `asuite sync` | Preview, apply, or undo host integration. |
| `asuite blocks` | Print instruction blocks shipped by active tools. |
| `asuite help` | Show usage. |
| `asuite version` | Print the installed CLI version. |

## Store

Set `AGENT_SUITE_HOME` to choose the store directory. It defaults to `$AGENTHUB_HOME/suite`, or `~/.agenthub/suite` when `AGENTHUB_HOME` is unset. A `catalog.toml` in that directory overrides the embedded [catalog](catalog/v1.toml). The store directory must be owned by the invoking user and have mode `0700`.

Npm installs require Bun 1.4.4 or newer. Release installs use the SHA-256 file published with the archive to check integrity. GitHub build provenance is available for agent-suite release archives.

Install and update honor catalog pins. Set `--version` on install to select an exact version. Updates and rollbacks move the version used by new launches. Running launches retain their selected version. Garbage collection preserves the active and previous versions and versions held by processes of the invoking user. The GC report includes the inspected UID and any own-UID PIDs skipped because inspection was denied.

## Host sync

`asuite sync` previews host integration. Use `--apply` to apply it and `--undo` to restore owned entries. Use `--hosts` and `--tools` to select specific targets, and `--workspace` for an Antigravity project. Select `console` to preview or apply only console plugin manifests. The bundled catalog prefers the vault-mem-ui plugin when both vault providers are active. Activation reports console drift, and an explicit console sync can repair it.

The tool manifest can declare packaged skill directories in `skills` and a package-relative text file in `instructionBlock`. Owned skill links follow the active package through `current`. If a release removes or moves a skill, undo sync with a version that still declares it active, then activate the desired version and sync again. `asuite blocks --json` returns the tool ID and text for each active package that declares a block.

## Release dry run

A tag such as `v0.1.0-rc.1` builds, checksums and attests the four release archives in GitHub Actions. The release workflow retains prerelease archives as Actions artifacts. Both macOS targets require the release signing credentials and `APPLE_TEAM_ID` for Developer ID signing, hardened runtime and notarization.

## Boundaries

- Machine and OS setup stays in `STAIxBWLB/dotfiles`, which installs only `asuite`.
- The shared skill catalog belongs to `askill`.
- Each tool keeps its own domain logic and describes itself through `manifest --json`.

## License

MIT, STAIx Inc.

## AGENTS.md background

- 2026-11-29: Issue #2 records the GC policy for permission-denied processes and process listing failures.
- 2026-12-01: Issue #3 documents post-activation refresh of owned console manifests.
