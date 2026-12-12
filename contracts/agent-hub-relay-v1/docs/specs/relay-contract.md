# MCP relay contract

**Contract version:** 1

The relay bridges host stdio and the project Unix socket using UTF-8, newline-delimited JSON. This contract describes the bundled Bun relay and any native relay that advertises version 1. The endpoint applies its own admission and MCP rules as described in [Per-project MCP endpoint](mcp-endpoint.md).

## Launcher negotiation

The Claude plugin looks up `asuite` on its inherited PATH. It checks that executable with `mcp-shim ahub --contract`, a 500 ms limit, and stdio isolated from the MCP host. The command advertises version 1 by exiting successfully with only `1` on stdout. On a match, the launcher replaces itself with the same executable and arguments `mcp-shim ahub`, preserving stdio, the environment and the process identity. A missing executable, failed probe, version mismatch or exec error selects the bundled `server.js` with the usual Bun invocation. No shell interprets the probe output.

## Relay inputs

The relay reads its inputs from the process environment and the working directory before it reads stdio. An absent variable takes its default; an empty `AGENTHUB_PROJECT_DIR` or `AGENTHUB_STATE_DIR` is ignored.

| Input | Source | Default |
| --- | --- | --- |
| working directory | the process's own | required |
| project root | `AGENTHUB_PROJECT_DIR`, absolute | the nearest ancestor of the working directory that holds `.agenthub/config.json`, stopping at the git root, or the filesystem root outside a repository |
| state directory | `AGENTHUB_STATE_DIR`, absolute | `<project root>/.agenthub/state` |
| peer | `AGENTHUB_PEER_ID`, matching `^[a-z][a-z0-9-]{0,31}$` | `claude` in channel mode; no peer identity in tools mode. A value that does not match, or an absent one in tools mode, falls back to the legacy bridge |
| mode | `AGENTHUB_MODE`, exact value `tools` selects tools mode | channel |
| channel requested | `AGENTHUB_CHANNEL`, exact value `1` | false |
| launch id | `AGENTHUB_LAUNCH_ID`, 1 to 128 characters | absent |
| permission tool | `AGENTHUB_PERMISSION_TOOL`, exact value `1`, tools mode only | false |
| delivery only | `AGENTHUB_DELIVERY_ONLY`, exact value `true` | false |
| home | `CLAUDE_CONFIG_DIR` when absolute | the process user's home directory plus `.claude` |
| native session | `CLAUDE_CODE_SESSION_ID` when UUID-shaped | absent |
| control token | the trimmed `control-token` file in the state directory | required; without one the relay cannot connect, and falls back to the legacy bridge |

The project and its state directory resolve together:

- In tools mode with both variables set, they are used as given.
- Otherwise the state directory is accepted only when the project root it records equals the resolved root, or when it records none and `AGENTHUB_PROJECT_DIR` names that root. A state directory that records another project is not this process's: a process with no project of its own joins that hub as a session, and a process with one keeps its own project's hub.
- With neither variable set the state directory is `<project root>/.agenthub/state`. A relay that resolves no project has no hub, and falls back to the legacy bridge.

The relay reports `cwd` as the working directory and `pid` and `ppid` as its own process and its parent. `home` is the absolute path above; the hub maps it to an account label and keeps no path.

The session label is resolved with the project. `session` is present when the relay joined as a session rather than as its own project's peer, and its label may be empty: that empty origin label is the case where the hub mints the `<peer>~<id>` id. A relay with its own project sends no `session`.

## Startup and hello

- Pin the resolved project before reading stdio. Read `status.json` in its state directory. When the relay resolved a project root, a descriptor whose `cwd` is not that root is not this relay's, and it falls back to the legacy bridge; a session relay, whose resolved root is empty, skips that check. A served endpoint requires `mcpServing: true` and an absolute `mcpSocket` ending in `run/<projectId>/mcp.sock`. The socket and its parent must belong to the current uid and have modes 0600 and 0700 respectively. Read the trimmed token from `control-token` in that state directory.
- Send a hello with `v: 1`, `relay: true`, `mode` (`channel` or `tools`), `peer`, `pid`, `ppid`, `cwd`, `home`, `token`, `projectId`, `instanceId`, `projectRoot`, `channelRequested`, `standby` and `reconnect`. The project ID and root stay pinned. The instance ID comes from the current descriptor. `home` is the absolute Claude configuration directory or the user's `.claude` directory. `channelRequested` reflects the inherited channel marker. `standby` and `reconnect` start false.
- Include `session` when a session label was resolved, including an empty origin label. Include `claudeSessionId` for a UUID-shaped native session ID and `launchId` for a nonempty launch ID of at most 128 characters. Send `permissionTool: true` only when requested in tools mode and `deliveryOnly: true` only when requested.
- Follow the hello immediately with an internal JSON-RPC `ping` using an `ahub-relay-` prefixed UUID. A matching successful response with a result establishes readiness and stays internal. If startup cannot resolve or reach a served endpoint, the probe is refused, or readiness takes over three seconds, fall back to the legacy bridge with stdin untouched: replace the relay with the `bun` on `PATH` and the arguments `run`, `<CLAUDE_PLUGIN_ROOT>/server.js`, keeping the working directory, the environment and stdio. `server.js` is the bundle of this same relay, not the bridge: it repeats project resolution, endpoint discovery, the hello and readiness within another three seconds, so the endpoint sees a second hello. It loads the legacy bridge in its own process only after that, which makes the combined startup bound six seconds from the first resolution and leaves the bridge owning stdio. The bundled Bun relay, reached directly, skips that repeated startup and loads the bridge itself. `CLAUDE_PLUGIN_ROOT` is the plugin root Claude Code provides to the plugin's MCP server, and the launcher's exec preserves it. A relay that finds it unset or not absolute, or that entry not a readable file, writes `[agent-hub] legacy bridge unavailable: CLAUDE_PLUGIN_ROOT is not set or server.js is unreadable` to stderr and exits 1 without reading stdin.

## Reconnect and refusal

- Once serving, keep ownership of stdio. Re-read the descriptor and token on reconnect, and refuse a descriptor for a different project ID or root. Retry after 1 second, doubling to a 30-second cap. Reset after a served connection. Code 4426 uses a five-minute retry, and code 4000 sets standby on subsequent hellos.
- Forward host `initialize` as received. A successful reply marks the host initialized and makes subsequent hellos say `reconnect: true`. Reconnect sends hello and internal ping, with no synthesized `initialize`. After readiness on a different instance ID, emit one `notifications/tools/list_changed` for an initialized host. A reconnect to the same instance emits no relay-generated notification.
- Never replay an outstanding request on a lost socket. Reply with JSON-RPC error -32000 using the rendered text when a terminal close is known, or report that the outcome may be unknown. A new tool call arriving during an ordinary reconnect can wait up to 30 seconds for readiness. Send held calls in arrival order. Standby, terminal closes and wire mismatches do not hold new calls.
- An endpoint line with `id: null` and error code -32000 is a refusal. Consume it and close the connection. With no terminal code, it follows the startup fallback or post-start retry policy. After startup, codes 4401, 4403, 4404, 4405, 4409 and 4430 stop reconnecting and use the shared [connection-policy text](../../src/adapters/claude-connection-policy.ts): the rendered text, as tool content for an unsent tool call and as the -32000 message otherwise. A silent close has no refusal text.

## Connection policy

After startup, codes 4401, 4403, 4404, 4405, 4409 and 4430 stop reconnecting, and each code carries two texts. The **terminal reason** is the code's own sentence: write `[agent-hub] stopped reconnecting: <reason>` to stderr. The **rendered text** is what a request the relay cannot run receives after that close: the content of an unsent tool call, and the JSON-RPC -32000 message of any other request that gets no answer, including one already sent when the close arrived. For 4401, 4403, 4404, 4409 and 4430 the rendered text is the terminal reason; 4405 replaces it with the detach sentence that tells the host to stop. `isError` is `true` on that tool result only for 4405, the person detach; every other code's tool content is a normal result. The detach text names `ahub claude` for every peer id, including a non-Claude one such as the fixture's `codex`: the relay is itself a Claude Code session, so that is the launcher for this relay, not the named peer's native launcher. Replace `<peer>` with the relay's own peer id; no other text carries a placeholder. Both maps are published as a vendorable fixture whose digest is below.

| Code | Terminal reason (stderr) | Rendered text (tool content and -32000) |
| --- | --- | --- |
| 4401 | the hub refused the control token | the hub refused the control token |
| 4403 | the hub refused "<peer>": the id is reserved or malformed, or this process is not an owned launch of that peer (start it with ahub jcode) | the hub refused "<peer>": the id is reserved or malformed, or this process is not an owned launch of that peer (start it with ahub jcode) |
| 4404 | the hub belongs to a different project or instance; restart this session from the intended project | the hub belongs to a different project or instance; restart this session from the intended project |
| 4405 | detached by the person | detached by the person; this session no longer acts as <peer>. Stop here and tell the person. If they want this session back, start a fresh ahub claude. |
| 4409 | the peer id "<peer>" is taken by a hub-managed adapter | the peer id "<peer>" is taken by a hub-managed adapter |
| 4430 | this Claude launch ended; start a new session with ahub claude, or use a plain session with hub_inbox | this Claude launch ended; start a new session with ahub claude, or use a plain session with hub_inbox |

| Fixture | SHA-256 |
| --- | --- |
| [connection-policy.json](../../test/fixtures/relay/connection-policy.json) | `1259ba28a749be8569662a0f50abd1b24a091a407df931c0d7605e46883757e9` |

## Replay fixtures

Each line starts with its direction and a space. `host>` writes to relay stdin, `endpoint<` checks a relay-to-endpoint line, `endpoint>` writes a socket response, and `host<` checks relay stdout. `stderr<` checks the relay diagnostic stream. `control drop` closes the active socket, and `control replace` changes the advertised instance before closing it.

Replay substitutes `{{PID}}`, `{{PPID}}`, `{{PROJECT}}`, `{{HOME}}`, `{{TOKEN}}` and `{{READY_ID}}` with fixture process and socket values. The readiness ID is captured once and reused through reconnect. All wire lines are checked byte for byte after substitution, excluding their framing newline. Only the terminal-close fixture asserts stderr, since the legacy bridge has its own startup diagnostics. The absent-endpoint fixture starts without a served socket and checks the legacy bridge's response; a native relay starts that same `server.js`, which loads the bridge, so one transcript is the fixture for both.

| Fixture | SHA-256 |
| --- | --- |
| [absent-endpoint.txt](../../test/fixtures/relay/absent-endpoint.txt) | `21cb62b606c2f36c25363c5d0032f9696e327c0a8798e308dbe755721bcc0f21` |
| [daemon-replacement.txt](../../test/fixtures/relay/daemon-replacement.txt) | `ec85347223fc95eb018e8f2febb7aabf8ea938774fd7e7a794d6f3570811e4ef` |
| [normal.txt](../../test/fixtures/relay/normal.txt) | `1f7968827e6bda4a228947adaaa21b6c2d0edae6472601701e132a90b2ff45a7` |
| [reconnect.txt](../../test/fixtures/relay/reconnect.txt) | `eb51cc287e1401e82d111db3993090c7ec4ee1b917340874eff06bdbaf8edb7e` |
| [refusal.txt](../../test/fixtures/relay/refusal.txt) | `87be356212bd7577e898749e3d78f94afd3834a14151ea740cd56252a5002a43` |
| [terminal-close.txt](../../test/fixtures/relay/terminal-close.txt) | `838d5ffda65478bc6d51ffb02610300b3378bbaa1af34f736ce6d3b90c4fc5e6` |
