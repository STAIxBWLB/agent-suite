# Changelog

## Unreleased

- On macOS, a release asset that returns HTTP 404 now counts as missing with the system curl too, which reports an HTTP/2 error status with exit 56 instead of 22. `ahub`, `arev` and `vmem` installs and updates keep the JIT entry again when the release has no compiled asset for the host, instead of failing with "download failed ... curl: (56)". HTTP 401, 403 and 429 report the refusal or rate limit as before. Exit 56 without an HTTP error status still fails as a network error.

- Activating asuite now also manages its `ast` alias. `~/.local/bin/ast` links to `bin/ast` in the Suite home, a script that runs the current asuite. A catalog tool that lists `ast` keeps the name. A missing link is created and a link to the dotfiles-managed copy is repointed (listed in `repointed_links`). A regular file or other link stays and is listed in `preserved_links`, even with `--adopt`. A catalog override that lists a binary differing from `ast` only in case (such as `AST`) is now refused: rename it to the exact name the package installs, or remove the override.

- Installing, updating or rolling back asuite now repoints `~/.local/bin/asuite` to the Suite launcher when it is a symlink to the dotfiles-managed copy, so the shell runs the version Suite activates. The report lists the link as repointed, and JSON adds `repointed_links`. The dotfiles copy, other links and regular files stay unchanged.

- Raise the amem catalog minimum to 0.65.0. Run `asuite update amem` with Bun 1.5.0 or newer to upgrade an existing installation.

- Installing or updating npm tools now requires Bun 1.5.0 or newer on PATH.

- Raise the vmem minimum to 0.26.2. Its compiled executable bundles agent-mem 0.65.0. New installs of this version use the compiled executable on macOS arm64 and Linux x86_64. Other targets keep the npm entry. The console plugin still comes from npm.

- `ahub` and `arev` installs now use the Bun-compiled executable their release publishes for this host as the command entry. The release must have a `<id>-v<version>-<target>.tar.gz` asset and its `.sha256`. Suite checks the digest and runs `--version` before activating. Other binaries and the package files still come from the npm install. Suite reads the tool manifest from the npm entry, and asks the compiled executable only when that entry declares none. When the release has no asset for the version (HTTP 404) or the host has no release target, Suite keeps the JIT entry. A digest mismatch, an archive that cannot be extracted or lacks a listed binary, any other download failure, or an executable that does not run stops the install. The error names the cause and a next step, and the version in use stays active. The install receipt gains `compiled_sha256`, and older receipts still read. A version installed before its assets were published keeps its JIT entry until a newer version is installed.

- Raise the opt-in achan minimum to 0.1.1. `asuite sync --tools achan` previews its read-only MCP server and `--apply` registers it, with `mcp --workspace <path>` when `tools.achan.workspace` is set in `config.toml` and the host's launch directory otherwise. Default sync never reads the setting and leaves achan entries alone; in 0.1.29 it also registered achan when the setting was present, and entries it wrote stay until the next `asuite sync --tools achan --apply`. An invalid setting or config error makes that named sync fail before any host write, naming the file and the cause (with line and column for a TOML parse error). The console plugin stays unregistered until the console can pass `ACHAN_WORKSPACE` per plugin.

- `asuite sync --tools <id> --undo` now restores the selected tool's MCP entries after a rollback to a version that no longer declares a server. Other tools' entries stay in place.

- Add opt-in `asuite install atask` with a minimum of 0.2.0 for macOS and Linux (glibc 2.34 or newer) on arm64 and x86_64. Bulk installs skip atask. Installation leaves host settings unchanged. Default sync skips MCP entries for opt-in tools and preserves existing entries on apply. Use `asuite sync --tools atask` to preview its per-workspace MCP entry for Claude and Codex. Add `--apply` to write it. Default `--undo` still restores owned entries. Use `asuite update atask` to upgrade and `asuite rollback atask` to return to the previous installed version.

- Add opt-in `asuite install abot` for macOS and Linux (GNU) on arm64 and x86_64. Bulk installs skip abot. The minimum version is 0.1.1, with Developer ID signed and notarized binaries for both macOS targets. Suite installs only the binary and leaves MCP settings untouched. Upgrade with `asuite update abot` and return to the previous installed version with `asuite rollback abot`.

- Add opt-in `asuite install ajob` for macOS and Linux (GNU) on arm64 and x86_64. Version 0.1.0 installs only the binary and leaves jobs and schedulers untouched. Bulk installs skip ajob. Upgrade with `asuite update ajob` and return to the previous installed version with `asuite rollback ajob`.

- Add opt-in `asuite install achan` for macOS and Linux (GNU) on arm64 and x86_64. Version 0.1.0 installs only the binary. Bulk installs skip achan and existing PATH links stay intact unless explicitly adopted. Use `asuite update achan` to upgrade and `asuite rollback achan` to return to the previous installed version.

- Add `asuite gc --dry-run --estimate-size` to report logical bytes per removal candidate and in total. The scan skips symlinks and counts hard links once. In JSON, `size_estimate` uses `null` for unknown sizes. Actual disk savings can differ.

- Add `asuite status --read-only` and `asuite doctor --read-only` to report pending secrets recovery without creating a lock file or replaying a write. Both commands still attempt recovery by default.

- Add `asuite list --local` to inspect installed versions, running processes and compatibility without registry or release lookups. Each row shows `latest unknown`. With `--json`, `latest` and `target` are `null`, and `held` and `registry_fallback` are `false`.

- Add `asuite install alean` for macOS arm64 and Linux x64 and arm64. Bulk installs skip alean. Existing PATH links require explicit adoption, and Claude sync skips the plugin's instruction block.

- Raise the adec minimum to 0.4.0. Providers configured with `sha256` need `adec calibrate --confirm` to refit after upgrade. Older adec versions reject `adapterSha256` in `config.json` on downgrade.

- Keep collecting Claude and Codex usage when transcripts contain unrelated record types or a Codex thread references a missing rollout. `asuite govern status` reports ignored record counts and missing rollouts. Malformed usage records still fail the whole source pass.

- Raise the catalog minimum for amem to 0.57.0, the first release that declares a shared MCP backend. The family transcript tests now cover amem over the versioned socket. `asuite list` shows the new minimum. Run `asuite update amem` to update an older active version.

- Raise the catalog minimum for amem from 0.49.0 to 0.56.0, the first release that reads the `AMEM_ORIGIN_HOST=claude` marker. `asuite install` and `asuite update amem` now select 0.56.0 or later, also when the registry lookup fails and the minimum is the fallback. An installed older amem stays active until `asuite update amem` runs; `asuite list` shows the new minimum.

- Add `asuite govern plan <kind> --cwd <dir> --apply -- <original args...>` for third-party launchers. It prints one versioned JSON object (`contract: 1`) with the enforced `env` and `args`, the applied `account` label and `off`. The schema, examples and SHA-256 manifest are in `contracts/govern-apply-v1/`.

- The Claude Code MCP entry for amem now sets `AMEM_ORIGIN_HOST=claude`. amem 0.56.0 or later uses the marker to attribute notes written over MCP to the Claude session. Earlier versions ignore it: run `asuite update amem` to get attribution. An existing entry without the marker reports as `host-entry-drift` in `asuite doctor`, with the `asuite sync` command that repairs it. Other hosts get no marker.

- Add `asuite sync --hosts hooks` to install Claude Code session hooks: a `PostToolUse` hook that shortens long, successful Bash output and keeps the full output in `govern/out`, and a `UserPromptSubmit` hook that shows one notice when a session grows large or resumes after idling. Levers default to `shadow`, and no Codex hooks are installed.

- Add `asuite govern plan` and `asuite govern off`, and install fail-open launchers for claude, codex, kimi, qwen and pi with `asuite sync --hosts launchers`. Levers default to `shadow`. A launcher keeps explicit options, existing account homes and resumed sessions, and starts the original command unchanged if planning fails or exceeds 300 ms.

- Manage the arev console plugin through the suite catalog. Takeover of a console slot set up by arev asks for `arev setup console --undo` first.

- Add `asuite govern status` and `asuite govern report`, which collect quota, usage, credit and gateway health observations into the suite ledger and report quota pace, cost, context size and session depth.

- Register per-credit caps and request a paid launch through `asuite secrets exec --overflow-credit` when subscription quota is exhausted. Credits default to a monthly cap of zero.

- `asuite govern report` keeps counting stored calls of sources that are not `ok` and marks those rows. The append-only cursor fingerprint now also covers the first line, and redeclaring a collected label with another kind is refused. A govern ledger written by a pre-release `main` build must be recreated: delete `govern/ledger.db` in the suite home.

- Pin amem (`@staix/agent-mem`) to 0.49.0 and hand its skills over with `amem skills remove <host> --apply`, the skills-only command that leaves amem hooks in place.

- Accept the `mcp.skills` field in tool manifests, which amem sets when it serves skills over MCP.

- Pin ahub (`@staix/agent-hub`) to 0.54.0 and adec (`@staix/agent-decide`) to 0.3.1.

- `asuite adopt` counts a tool as already adopted only when its PATH links resolve to the suite launchers. A conflict names the off-suite links and the `asuite install --adopt` command that repoints them, and a conflicts-only run says so.

- `asuite gc` names an unset `HOME` or invalid `AGENTHUB_HOME` and how to fix it.

- `asuite adopt` reports each tool as adopted, already adopted or in conflict, and a conflict no longer stops the other tools. A tool already active in the suite with PATH links at the suite launchers counts as adopted.

- Pin adec (`@staix/agent-decide`) to at least 0.3.0.

- Add `asuite adopt` to preview, then with `--apply` copy the current and previous versions from the dotfiles tool store and repoint launchers. It leaves the dotfiles store intact and lists hand-written service units with the command to unload each.

- Add `asuite service` to preview, enable, disable and restart one user launchd or systemd unit that keeps declared services running. Writes need `--apply` and keep a receipt that restores the before image.

- Name the tool, version, executable and cause when installation rejects a tool manifest.

- Validate both skill entry formats in the tool manifest schema.

- Accept `{name, path}` skill entries in tool manifests, as amem 0.49.0 and 0.50.0 print them.

- Hide known home paths in empty-host URLs and redact quoted or escaped host options, including shell line continuations, in `asuite ps`.

- Sync Kiro CLI MCP entries using the agent-hosts v0.7.0 contract.

- Use catalog pins as minimum versions. Implicit install and update follow registry releases, and list shows holds against the resolved target.

- Link manifest-declared vmem skills on the nine supported skill hosts and show aligned suite-owned links in status.
- For a vmem marker copy, show the host-specific owner undo and the suite sync follow-up. The handover requires a vmem release that supports suite-managed skill undo.
