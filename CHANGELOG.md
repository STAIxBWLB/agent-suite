# Changelog

One section per published release, newest first. Dates and archives are on the [Releases page](https://github.com/STAIxBWLB/agent-suite/releases).

## Unreleased

## 0.1.54

- With achan 0.1.12 or later, `asuite sync --tools achan --apply` registers the Channels panel and passes the `[tools.achan]` workspace through agent-console 0.4.5 or later. Restart the console after syncing. Default sync leaves the panel alone.
- The vmem minimum is now 0.26.7. For projects with aliases, `vmem promote-from-amem` lists and links entries saved under older keys using the current project key. This requires agent-mem 0.52.0 or later. The compiled vmem executable still bundles agent-mem 0.73.0. `--all-projects` now refuses a missing memory home or one without a generation profile, and `--link-to` is refused with `PII_POLICY` when the vault's PII policy has members that vmem does not know. Scripts that relied on those calls succeeding can now fail.

## 0.1.53

- The vmem minimum is now 0.26.6. Its compiled executable bundles agent-mem 0.73.0. If any entry in a project's `machine` directory is a symbolic link, `vmem skills mine` skips all captures for that project. Replace those links with real directories before mining. The standalone amem minimum remains 0.67.0.

## 0.1.52

- When Python adds `__pycache__` directories to an installed version, `asuite doctor` lists them under `store-python-cache` if all installed files still match the receipt. Run `asuite repair <ID>` to remove those caches without stopping the tool or changing versions. Install now suggests this command when it refuses to reuse the version.

## 0.1.51

- The catalog pins `ajob` 0.5.0, the first release with a panel for the agent-hub console. Without an explicit version, ajob installs and updates now require 0.5.0 or later. `asuite sync --tools ajob --apply` registers the panel together with the read-only MCP server. Scheduled jobs stay on the version that installed them, so see [Install ajob on request](README.md#install-ajob-on-request) before you update.

## 0.1.50

- Default `asuite sync` now leaves opt-in tools' skill links alone. Use `asuite sync --tools achan --hosts <host> --apply` to link the four bundled skills and register six read-only MCP tools on a selected host. Without an explicit version, achan installs and updates now require 0.1.5 or later. Undo the sync before rolling back to a release without skills.

## 0.1.49

- `asuite doctor` and `asuite status` now identify unsafe paths for all active console panels and show how to correct them. `asuite repair <ID>` corrects unsafe ownership and write permissions using verified local copies, preserving the current and previous selections. Like GC, it keeps versions with known live processes, reports PIDs skipped for lack of permission and stops on other inspection errors. Install refusals for links and incorrect ownership now name the path and the next step.
- New installs remove group and other write permissions from staged packages before recording the checksum. Suite also checks ownership of `pkgs` and `pkgs/<tool>`, removes those write permissions and refuses symbolic links there. Existing versions keep their recorded permissions.
- When Jcode shares `mcp.json` with Kimi or Pi, `asuite sync` now refuses registrations that would hide another host's Suite entry. Preview and apply both explain how to separate the host homes or undo the conflicting registration.
- In Jcode, if Suite created the server container and you renamed it, `asuite sync --undo` keeps your name while other entries remain.

## 0.1.48

- When you edit a registered MCP entry to match the new settings, `asuite sync --apply` updates its receipt without rewriting the host file. For a tool that default sync skips, such as ajob or achan, name it with `--tools`. `asuite doctor` clears the drift warning, and undo keeps edits to other settings.
- `asuite sync --tools ajob --apply` registers the console panel of an ajob release that declares one, and writes the `[tools.ajob]` workspace to `console/workspaces/ajob.json` in the agent-hub home for it. The panel needs an agent-hub console that reads this file; restart the console after a change. Default sync leaves both alone, `--undo` removes both, and `asuite doctor` reports a file that no longer matches the setting. ajob 0.4.0 has no panel, so nothing changes for it.
- `asuite sync` previews the combined size of entries in each config file and reports leftover locks for ordinary tools. It leaves matching Jcode entries under `mcpServers` in place. A blocked sync now identifies the interrupted apply or the undo to run.
- When the configured `achan` workspace is unavailable, `asuite doctor` asks you to correct the setting before syncing.
- `asuite sync` protects interrupted operations across tools and hosts that share a config file. Preview, apply and undo identify the tool to settle first. When two operations stopped before writing, Suite names the one to cancel with `--undo`. If an entry remains registered, the command says when to repeat the undo. A host visited before another host finishes a shared file's interrupted operation may need a second sync. Undo can clear an old ajob shim registration, and a retry restores the exact bytes a previous version recorded for an indented Codex config.
- After replacing MCP entries, `asuite sync --undo` restores the original Jcode container name and the original file when Kimi and Pi share `mcp.json`. If a Jcode file contains both `servers` and `mcpServers`, Suite refuses registration, replacement and their previews. Undo refuses only when Suite has a receipt for the entry. Keep the entries in one object, remove the other and rerun the command. Without a Suite receipt, `asuite sync --undo` reports `no-receipt` and succeeds without reading the file.
- Undo restores Codex table indentation split by Suite 0.1.46 when it can verify the original bytes. It keeps comments added to the server table header and refuses inconsistent file origins in receipts before writing.

## 0.1.47

- `asuite doctor` asks only for the `workspace` key when the `[tools.ajob]` or `[tools.achan]` table is already there, and reports an invalid setting also when the active release has no MCP server. With a `catalog.toml` kept from Suite 0.1.45, doctor now reports the old ajob shim entry and the named sync that replaces it.
- A preview of `asuite sync --tools ajob` or `--tools achan` shows the refusal that `--apply` gives when the entry was edited after sync registered it, or when a lock was left next to the host file.
- `asuite sync --tools achan,ajob --apply` finishes an interrupted apply of one tool before it writes the entry of the other. While that operation cannot finish, a sync that names its tool refuses every other write to the same host file, and doctor withholds a repair that would write there. A refused retry also names the workspace setting among the options to restore.
- The configuration lines in `asuite doctor` keep their line breaks in a narrow terminal. Doctor no longer reports a stale snapshot for ajob or achan, which do not use one.
- `asuite sync --undo` gives back the host file from before the first registration, also after Suite replaced the entry or registered several tools in one file. A file or an MCP server table that Suite created goes away with its last entry; what others added stays. Registrations made by an older Suite undo as before.

## 0.1.46

- Raise the opt-in ajob minimum to 0.4.0. Run `asuite sync --tools ajob` to preview its read-only MCP server. Set `workspace` in the `[tools.ajob]` table of `<suite home>/config.toml` to name the job workspace, a directory you can read and search; without it the server uses the directory the host starts it in. Default sync skips ajob. If Suite 0.1.45 registered ajob, run `asuite sync --tools ajob --apply` to replace that entry. Undo the registration before rolling back to ajob 0.1.0-0.3.0, in each Antigravity project too. Remove the `[tools.ajob]` table before rolling back Suite, because an older asuite refuses it.
- Report a TOML syntax or type error in `<suite home>/config.toml` by line, column and cause, without quoting the source line or the value.

## 0.1.45

- Raise the opt-in abot minimum to 0.2.0. Run `asuite sync --tools abot` to preview its read-only MCP server. Default sync skips abot.

## 0.1.44

- Raise the ahub minimum to 0.71.0, so an install that falls back to the catalog minimum gets a compiled hub that accepts a `[lean]` table in `.agenthub/sdlc.toml`. Remove that table before rolling back below 0.65.0.
- Add `asuite status --summary [--json]`, a read-only view with one row per tool. Each tool is `drift`, `unknown`, `aligned` or `unobserved`, based on its current version and the versions its processes run. The existing `asuite status` output is unchanged.

## 0.1.43

- Set the adec minimum to 0.5.0. On macOS arm64 and Linux x86_64, `asuite install adec` now selects the compiled executable. The console plugin still loads from the npm package installed beside it. Other targets keep the npm entry.

## 0.1.42

- Default `asuite sync` no longer registers the arev MCP server. Agents use the `arev` command, and the `arev-review` skill and console plugin still sync by default. `asuite install --all` still includes arev. To register the server, run `asuite sync --tools arev --apply`. Existing registrations stay in place; `asuite sync --tools arev --undo` removes them together with the skill and console plugin, and a default `asuite sync --apply` then puts those two back.
- Catalog entries accept `mcp_in_all` (default `true`). Set it to `false` to leave a tool's MCP entry out of default sync. An older asuite refuses a catalog override that has this field.

## 0.1.41

- Set the askill minimum to 0.3.0. On macOS arm64 and Linux x86_64, `asuite install askill` now selects the compiled executable, which reads its skills from the npm package installed beside it. Other targets keep the npm entry.

## 0.1.40

- Raise the amem minimum to 0.67.0. Before adding one of its new settings keys (`ui.*`, `skills.*` or `mcp.max_sessions`), update every amem and vmem install that shares the memory home. Remove those keys before rolling back to 0.66.0.
- Raise the vmem minimum to 0.26.4. Its compiled executable bundles agent-mem 0.67.0 and no longer refuses reads when `settings.json` holds a key added in that version.
- `asuite sync` and undo keep recognising the skill links they installed after macOS gives the volume a new device number, for example after a restart. Untouched links were refused with `managed-entry-changed`. A link that was replaced is still refused.

## 0.1.39

- Raise the amem minimum to 0.66.0. On macOS arm64 and Linux x86_64, `asuite update amem` installs the compiled MCP server alongside the matching npm package. Other targets keep the npm entry.
- Raise the ares minimum to 0.11.0. On macOS arm64 and Linux x86_64, `asuite install ares` now selects the compiled executable. Use `asuite sync` to manage host entries.
- Raise the vmem minimum to 0.26.3. Its compiled executable now bundles agent-mem 0.66.0.

## 0.1.38

- Raise the amem catalog minimum to 0.65.0. Run `asuite update amem` with Bun 1.5.0 or newer to upgrade an existing installation.
- Raise the vmem minimum to 0.26.2. Its compiled executable bundles agent-mem 0.65.0. New installs of this version use the compiled executable on macOS arm64 and Linux x86_64. Other targets keep the npm entry. The console plugin still comes from npm.
- Publish the [store layout v1 contract](contracts/store-layout-v1/) for tools that inspect their own Suite install, with a receipt schema and two fixture stores.

## 0.1.37

- Raise the vmem minimum to 0.26.1. Its compiled executable bundles agent-mem 0.64.1. New installs of this version use the compiled executable on macOS arm64 and Linux x86_64. Other targets keep the npm entry. The console plugin still comes from npm.

## 0.1.36

- On macOS, a release asset that returns HTTP 404 now counts as missing with the system curl too, which reports an HTTP/2 error status with exit 56 instead of 22. `ahub`, `arev` and `vmem` installs and updates keep the JIT entry again when the release has no compiled asset for the host, instead of failing with "download failed ... curl: (56)". HTTP 401, 403 and 429 report the refusal or rate limit as before. Exit 56 without an HTTP error status still fails as a network error.

## 0.1.35

- Activating asuite now also manages its `ast` alias. `~/.local/bin/ast` links to `bin/ast` in the Suite home, a script that runs the current asuite. A catalog tool that lists `ast` keeps the name. A missing link is created and a link to the dotfiles-managed copy is repointed (listed in `repointed_links`). A regular file or other link stays and is listed in `preserved_links`, even with `--adopt`. A catalog override that lists a binary differing from `ast` only in case (such as `AST`) is now refused: rename it to the exact name the package installs, or remove the override.

## 0.1.34

- Installing, updating or rolling back asuite now repoints `~/.local/bin/asuite` to the Suite launcher when it is a symlink to the dotfiles-managed copy, so the shell runs the version Suite activates. The report lists the link as repointed, and JSON adds `repointed_links`. The dotfiles copy, other links and regular files stay unchanged.

## 0.1.33

- Raise the amem catalog minimum to 0.63.0. Run `asuite update amem` with Bun 1.5.0 or newer to upgrade an existing installation.
- Raise the vmem minimum to 0.26.0. New installs of this version use the compiled executable on macOS arm64 and Linux x86_64. Other targets keep the npm entry. The console plugin still comes from npm.

## 0.1.32

- Installing or updating npm tools now requires Bun 1.5.0 or newer on PATH.

## 0.1.31

- `ahub` and `arev` installs now use the Bun-compiled executable their release publishes for this host as the command entry. The release must have a `<id>-v<version>-<target>.tar.gz` asset and its `.sha256`. Suite checks the digest and runs `--version` before activating. Other binaries and the package files still come from the npm install. Suite reads the tool manifest from the npm entry, and asks the compiled executable only when that entry declares none. When the release has no asset for the version (HTTP 404) or the host has no release target, Suite keeps the JIT entry. A digest mismatch, an archive that cannot be extracted or lacks a listed binary, any other download failure, or an executable that does not run stops the install. The error names the cause and a next step, and the version in use stays active. The install receipt gains `compiled_sha256`, and older receipts still read. A version installed before its assets were published keeps its JIT entry until a newer version is installed.

## 0.1.30

- `asuite sync --tools achan` previews its read-only MCP server and `--apply` registers it, with `mcp --workspace <path>` when `tools.achan.workspace` is set in `config.toml` and the host's launch directory otherwise. Default sync never reads the setting and leaves achan entries alone; in 0.1.29 it also registered achan when the setting was present, and entries it wrote stay until the next `asuite sync --tools achan --apply`. An invalid setting or config error makes that named sync fail before any host write, naming the file and the cause (with line and column for a TOML parse error). The console plugin stays unregistered until the console can pass `ACHAN_WORKSPACE` per plugin.

## 0.1.29

- Raise the opt-in achan minimum to 0.1.1. Set `tools.achan.workspace` in `config.toml` to register its read-only MCP server during default sync, or use `asuite sync --tools achan` for the host's launch directory when the setting is absent. The console plugin stays unregistered until the console can pass `ACHAN_WORKSPACE` per plugin.

## 0.1.28

- `asuite sync --tools <id> --undo` now restores the selected tool's MCP entries after a rollback to a version that no longer declares a server. Other tools' entries stay in place.
- Add opt-in `asuite install atask` with a minimum of 0.2.0 for macOS and Linux (glibc 2.34 or newer) on arm64 and x86_64. Bulk installs skip atask. Installation leaves host settings unchanged. Default sync skips MCP entries for opt-in tools and preserves existing entries on apply. Use `asuite sync --tools atask` to preview its per-workspace MCP entry for Claude and Codex. Add `--apply` to write it. Default `--undo` still restores owned entries. Use `asuite update atask` to upgrade and `asuite rollback atask` to return to the previous installed version.
- Raise the opt-in abot minimum to 0.1.1, with Developer ID signed and notarized binaries for both macOS targets.

## 0.1.27

- Add opt-in `asuite install abot` for macOS and Linux (GNU) on arm64 and x86_64. Bulk installs skip abot. Version 0.1.0 installs only the binary and leaves MCP settings untouched. Upgrade with `asuite update abot` and return to the previous installed version with `asuite rollback abot`.
- Add opt-in `asuite install ajob` for macOS and Linux (GNU) on arm64 and x86_64. Version 0.1.0 installs only the binary and leaves jobs and schedulers untouched. Bulk installs skip ajob. Upgrade with `asuite update ajob` and return to the previous installed version with `asuite rollback ajob`.
- Add opt-in `asuite install achan` for macOS and Linux (GNU) on arm64 and x86_64. Version 0.1.0 installs only the binary. Bulk installs skip achan and existing PATH links stay intact unless explicitly adopted. Use `asuite update achan` to upgrade and `asuite rollback achan` to return to the previous installed version.

## 0.1.26

- Add `asuite gc --dry-run --estimate-size` to report logical bytes per removal candidate and in total. The scan skips symlinks and counts hard links once. In JSON, `size_estimate` uses `null` for unknown sizes. Actual disk savings can differ.
- Add `asuite status --read-only` and `asuite doctor --read-only` to report pending secrets recovery without creating a lock file or replaying a write. Both commands still attempt recovery by default.
- Add `asuite list --local` to inspect installed versions, running processes and compatibility without registry or release lookups. Each row shows `latest unknown`. With `--json`, `latest` and `target` are `null`, and `held` and `registry_fallback` are `false`.
- Add `asuite install alean` for macOS arm64 and Linux x64 and arm64. Bulk installs skip alean. Existing PATH links require explicit adoption, and Claude sync skips the plugin's instruction block.

## 0.1.25

- `asuite mcp-shim ahub` now runs a native agent-hub relay instead of refusing. `--contract` prints the relay contract version. `asuite sync` still writes no ahub host entry.
- The MCP shim holds snapshot results as shared compact JSON and parses only the result a request needs. The snapshot file format is unchanged.

## 0.1.24

- Raise the adec minimum to 0.4.0. Providers configured with `sha256` need `adec calibrate --confirm` to refit after upgrade. Older adec versions reject `adapterSha256` in `config.json` on downgrade.

## 0.1.23

- Raise the catalog minimum for amem to 0.57.0, the first release that declares a shared MCP backend. The family transcript tests now cover amem over the versioned socket. `asuite list` shows the new minimum. Run `asuite update amem` to update an older active version.

## 0.1.22

- Keep collecting Claude and Codex usage when transcripts contain unrelated record types or a Codex thread references a missing rollout. `asuite govern status` reports ignored record counts and missing rollouts. Malformed usage records still fail the whole source pass.

## 0.1.21

- Raise the catalog minimum for amem from 0.49.0 to 0.56.0, the first release that reads the `AMEM_ORIGIN_HOST=claude` marker. `asuite install` and `asuite update amem` now select 0.56.0 or later, also when the registry lookup fails and the minimum is the fallback. An installed older amem stays active until `asuite update amem` runs; `asuite list` shows the new minimum.

## 0.1.20

- Add `asuite govern plan <kind> --cwd <dir> --apply -- <original args...>` for third-party launchers. It prints one versioned JSON object (`contract: 1`) with the enforced `env` and `args`, the applied `account` label and `off`. The schema, examples and SHA-256 manifest are in `contracts/govern-apply-v1/`.
- The Claude Code MCP entry for amem now sets `AMEM_ORIGIN_HOST=claude`. amem 0.56.0 or later uses the marker to attribute notes written over MCP to the Claude session. Earlier versions, including the catalog minimum 0.49.0, ignore it: run `asuite update amem` to get attribution. An existing entry without the marker reports as `host-entry-drift` in `asuite doctor`, with the `asuite sync` command that repairs it. Other hosts get no marker.

## 0.1.19

- Add `asuite sync --hosts hooks` to install Claude Code session hooks: a `PostToolUse` hook that shortens long, successful Bash output and keeps the full output in `govern/out`, and a `UserPromptSubmit` hook that shows one notice when a session grows large or resumes after idling. Levers default to `shadow`, and no Codex hooks are installed.
- Add `asuite govern plan` and `asuite govern off`, and install fail-open launchers for claude, codex, kimi, qwen and pi with `asuite sync --hosts launchers`. Levers default to `shadow`. A launcher keeps explicit options, existing account homes and resumed sessions, and starts the original command unchanged if planning fails or exceeds 300 ms.
- Manage the arev console plugin through the suite catalog. Takeover of a console slot set up by arev asks for `arev setup console --undo` first.
- Add `asuite govern status` and `asuite govern report`, which collect quota, usage, credit and gateway health observations into the suite ledger and report quota pace, cost, context size and session depth.
- Register per-credit caps and request a paid launch through `asuite secrets exec --overflow-credit` when subscription quota is exhausted. Credits default to a monthly cap of zero.
- `asuite govern report` keeps counting stored calls of sources that are not `ok` and marks those rows. The append-only cursor fingerprint now also covers the first line, and redeclaring a collected label with another kind is refused. A govern ledger written by a pre-release `main` build must be recreated: delete `govern/ledger.db` in the suite home.

## 0.1.18

- Pin amem (`@staix/agent-mem`) to 0.49.0 and hand its skills over with `amem skills remove <host> --apply`, the skills-only command that leaves amem hooks in place.
- Accept the `mcp.skills` field in tool manifests, which amem sets when it serves skills over MCP.
- Pin ahub (`@staix/agent-hub`) to 0.54.0 and adec (`@staix/agent-decide`) to 0.3.1.

## 0.1.17

- `asuite adopt` counts a tool as already adopted only when its PATH links resolve to the suite launchers. A conflict names the off-suite links and the `asuite install --adopt` command that repoints them, and a conflicts-only run says so.
- `asuite gc` names an unset `HOME` or invalid `AGENTHUB_HOME` and how to fix it.

## 0.1.16

- `asuite adopt` reports each tool as adopted, already adopted or in conflict, and a conflict no longer stops the other tools. A tool already active in the suite with PATH links at the suite launchers counts as adopted.
- Pin adec (`@staix/agent-decide`) to at least 0.3.0.

## 0.1.15

- Add `asuite adopt` to preview, then with `--apply` copy the current and previous versions from the dotfiles tool store and repoint launchers. It leaves the dotfiles store intact and lists hand-written service units with the command to unload each.
- Add `asuite service` to preview, enable, disable and restart one user launchd or systemd unit that keeps declared services running. Writes need `--apply` and keep a receipt that restores the before image.
- Name the tool, version, executable and cause when installation rejects a tool manifest.
- Validate both skill entry formats in the tool manifest schema.

## 0.1.14

- Accept `{name, path}` skill entries in tool manifests, as amem 0.49.0 and 0.50.0 print them.
- Hide known home paths in empty-host URLs and redact quoted or escaped host options, including shell line continuations, in `asuite ps`.
- Sync Kiro CLI MCP entries using the agent-hosts v0.7.0 contract.
- Add `asuite structure check` to report file size and growth against a project's structure budget. It is read-only and accepts `--json` and `--project <dir>`.
- Raise the adec (`@staix/agent-decide`) minimum to 0.2.0.
- `asuite install --adopt` refuses a PATH entry that is a regular file or other non-symlink, and names the entry and how to clear it. With `--all`, the remaining tools still activate and the command exits nonzero.
- `asuite status` and `asuite doctor` check that a host entry repair can run before they suggest it. An unsafe launcher gets an inspection command, and an orphaned undo gets the host-wide undo command.
- `asuite secrets doctor` holds the store lock while it scans for leftover generations and reports a skipped scan when it cannot take the lock.

## 0.1.13

- A backend request that reuses an outstanding host request id no longer clears that host call, so a later disconnect still fails it with the retry error.
- Shared snapshot capture rejects a reply that carries neither `result` nor `error`.
- When a registry lookup fails and the catalog minimum is used, the hint and JSON name the cause without echoing URLs or subprocess output.
- `asuite secrets doctor` reports leftover staging and says when it finished a recovery. Errors about a pending write point to it.

## 0.1.12

- Use catalog pins as minimum versions. Implicit install and update follow registry releases, and list shows holds against the resolved target.

## 0.1.11

- Recover interrupted `asuite secrets` writes and undos that span several files. Missing or unsafe staging is reported without printing values.
- `asuite secrets` validates expiry dates in a bundle before writing, names a rejected bundle member by position and reason, and aborts an import whose destination path is unsafe.
- A shared MCP session without a recorded socket handshake skips the cached requests it cannot verify. Shared capture rejects malformed replies and names a failure to keep its log.

## 0.1.10

- Add `asuite secrets` to store run-time credentials and pass them to commands: `list`, `path`, `check`, `get`, `exec`, `doctor`, `set`, `rm`, `undo`, `import`, `export` and `restore`. Values are read from standard input only, writes need `--apply`, and `export` writes an age-encrypted bundle. `asuite status` and `asuite doctor` include a secrets summary.

## 0.1.9

- Snapshots of shared MCP tools also record the handshake over the socket transport, so a shared session no longer marks a matching snapshot stale. If that capture fails, the snapshot is kept without it, and the warning names the failing call and a private log.

## 0.1.8

- Link manifest-declared vmem skills on the nine supported skill hosts and show aligned suite-owned links in status.
- For a vmem marker copy, show the host-specific owner undo and the suite sync follow-up. The handover requires a vmem release that supports suite-managed skill undo.
- Skip skill links under a symlinked skill root, naming the link target, instead of refusing the sync.

## 0.1.7

- `asuite sync` no longer writes ahub MCP entries or Claude ahub skill links, which the hub manages. Entries it wrote earlier can still be undone.
- Add adec (`@staix/agent-decide`) to the catalog at 0.1.0, with its MCP server and console plugin.
- Group `asuite sync` output by host, with refusals and skips listed by reason and a summary line. `--verbose` also lists unchanged targets. `--json` is unchanged.
- Antigravity MCP entries now set `cwd` to the workspace. Older entries without it are reported as drift.

## 0.1.6

- `asuite status` and `asuite doctor` report `host-entry-stale` when a host entry differs from what sync writes for the installed manifest, such as outdated tool grants, and separate interrupted operations from drift. An unreadable install receipt is reported instead of falling back to the catalog.
- Pin arev (`@staix/agent-review`) to 0.16.0.

## 0.1.5

- `asuite doctor` suggests the hub's preview command for pruning old hub releases, with the ahub install step first when the active version is absent or older than 0.51.0.
- Pin amem 0.47.0, ares 0.9.0 and arev 0.15.0.

## 0.1.4

- Implicit install and update no longer downgrade a tool whose active version is newer than the catalog pin. `asuite list` shows pins and holds. An explicit version can still activate an older release.
- `asuite install --adopt` adopts PATH links for held tools, and `--json` keeps the activation shape when every selected tool is held.
- Manage arev's MCP entry through the shim.
- `asuite ps` reads exact process arguments on macOS, and redacts account names, URL credentials and more private addresses.
- A shared MCP backend that cannot be executed is reported with the launcher path to check.
- Pin ahub 0.51.0, amem 0.46.0, vmem 0.19.2, vmem-ui 0.3.0, acon 0.4.0, ares 0.8.0, arev 0.14.0 and ahwp 2.3.0.

## 0.1.3

- Share one version-bound MCP backend between sessions over a private Unix socket for tools whose manifest opts in. The socket checks the peer user, and a session falls back to its own stdio backend when sharing is unavailable. Existing sessions keep their backend and version across an update.
- `asuite sync` skips hosts that are not installed and skill directories another tool owns. `--undo` also reaches entries of deactivated tools and renamed servers, and interrupted console operations can be finished or undone.
- `asuite ps --json` redacts origins, private addresses, host options and home paths.
- Pin amem 0.45.0, vmem 0.18.0 and ares 0.7.0, the versions that provide instruction blocks for `asuite blocks`.

## 0.1.2

- Add read-only `asuite status` and `asuite ps`, and extend `asuite doctor` to store and host health with repair commands.
- Add askill (`@staix/agent-skills`) to the catalog.
- Adopt the agent-hosts v0.6.0 contract, in which another tool's undo refuses a host entry that Suite manages.

## 0.1.1

- Adopt the agent-hosts v0.5.0 path contracts. Kimi path overrides must be absolute, and Antigravity, Kimi and Jcode gain user and project skill roots.

## 0.1.0

- Add `asuite install`, `update`, `rollback`, `list` and `gc` for a versioned tool store. Release archives are checked with SHA-256, PATH entries of other tools are kept unless adopted, and versions in use are never collected.
- Add `asuite sync` to preview, apply and undo MCP entries, console plugin manifests and skill links on agent hosts, with receipts that restore the original files.
- Add `asuite blocks` to print the instruction blocks that active tools ship.
- Add `asuite mcp-shim`, a version-bound MCP session that answers the handshake from a snapshot and starts the tool on first use, and `asuite doctor` to report stale snapshots.
