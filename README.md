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
| `asuite help` | Show usage. |
| `asuite version` | Print the installed CLI version. |

## Boundaries

- Machine and OS setup stays in `STAIxBWLB/dotfiles`, which installs only `asuite`.
- The shared skill catalog belongs to `askill`.
- Each tool keeps its own domain logic and describes itself through `manifest --json`.

## License

MIT, STAIx Inc.
