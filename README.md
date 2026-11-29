# agent-suite (`asuite`)

One Rust binary that installs the agent tool family, wires it into coding hosts and runs its local MCP layer: `ahub`, `amem`, `vmem`, `vmem-ui`, `acon`, `ares`, `arev`, `adec`, `atex`, `ahwp`, `asrv`, `askill` and the `ahub-*` companions.

Status: planned (`0.0.0`), no code yet. The plan of record, the ownership boundaries and the delivery phases (`U1` to `U5`) are in issue #1.

## What it will do

- **Install**: staged, versioned installs of family npm packages and native binaries, with drain-aware activation, rollback and process-aware cleanup. Versions coexist; a running session keeps the version it started with.
- **Sync** (`asuite sync`): preview-first, receipt-backed MCP entries, console plugin manifests and package-shipped skill links across the hosts `@staix/agent-hosts` defines. Host entries name one stable command, so an update rewrites no host config.
- **Shim** (`asuite mcp-shim <tool>`): a small native process per session that answers the MCP handshake and starts the tool's server only when a tool is called, then shares one server per tool and version between sessions.
- **Observe**: `asuite status`, `ps` and `doctor` for versions, skew and memory across the family.

## Boundaries

- Machine and OS setup stays in `STAIxBWLB/dotfiles`, which installs only `asuite`.
- The shared skill catalog belongs to `askill`.
- Each tool keeps its own domain logic and describes itself through `manifest --json`.

## License

MIT, STAIx Inc.
