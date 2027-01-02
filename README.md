# agent-suite (`asuite`)

`asuite` installs and manages the agent tool family and connects supported tools to coding hosts. The [catalog](catalog/v1.toml) lists the available IDs. The `ahub-*` companion plugins use their own installers.

## Install

### Standalone bootstrap

Download the `.tar.gz` and matching `.sha256` from the [latest release](https://github.com/STAIxBWLB/agent-suite/releases/latest) into an empty directory. Pick the same tag and target for both files. Use `aarch64` for Arm64 or `x86_64` for Intel/AMD, followed by `-apple-darwin` on macOS or `-unknown-linux-gnu` on Linux.

Run this in that directory with `shasum` available. It stops on a checksum failure and leaves an existing executable or symlink in place.

```sh
sh <<'SH'
  set -eu
  set -- asuite-v*.tar.gz
  if [ "$#" -ne 1 ] || [ ! -f "$1" ]; then
    echo "Download exactly one asuite-v*.tar.gz archive and its .sha256 file into this directory" >&2
    exit 1
  fi
  stem=${1%.tar.gz}
  shasum -a 256 -c "$stem.sha256" || exit 1
  tar -xzf "$1" asuite
  mkdir -p "$HOME/.local/bin"
  dest="$HOME/.local/bin/asuite"
  if [ -e "$dest" ] || [ -L "$dest" ]; then
    echo "Check the existing $dest before installing" >&2
    exit 1
  fi
  install -m 755 asuite "$dest"
  export PATH="$HOME/.local/bin:$PATH"
  asuite version
SH
```

Add `$HOME/.local/bin` to `PATH` in your shell profile. In the current shell, run `export PATH="$HOME/.local/bin:$PATH"`.

### Install with asuite

If `asuite version` already works, skip the bootstrap. Choose a tool ID from `asuite list`. For example, to install the review CLI with Bun 1.5.0 or later on PATH, run

```sh
asuite list
asuite install arev --dry-run
asuite install arev
command -v arev
arev --help
```

Run `asuite update arev` for subsequent updates.

For a standalone review CLI instead, run `bun add -g @staix/agent-review` and `arev --help`. Use one package manager for each command. Other standalone packages and releases are listed in their own READMEs.

Installing a command and registering it with a host are separate steps. For example, `asuite sync --tools arev --hosts codex` previews registration. Add `--apply` only after reviewing the changes. See [Host sync](#host-sync) for ownership and undo.

### Install alean on request

The bundled catalog skips `alean` in `asuite install --all`. Catalog overrides can set `include_in_all` per tool. Omitted values default to `true`. To keep a tool in bulk installs and leave only its MCP entry out of default sync, set `mcp_in_all = false` instead. The first supported [agent-lean release](https://github.com/STAIxBWLB/agent-lean/releases/tag/v0.5.0) is 0.5.0 for macOS arm64 and Linux x64 or arm64. There is no macOS x64 archive for that release.

```sh
asuite install alean --version 0.5.0 --dry-run
asuite install alean
asuite list --local
command -v alean
alean version
```

Without `--version`, Suite selects the latest release at or above 0.5.0. Run `asuite update alean` for upgrades. An unqualified `asuite update` includes alean once active. Preview `asuite rollback alean --dry-run` and run `asuite rollback alean` to switch new invocations to the previous installed version. Running commands keep their original version.

An existing standalone symlink in `~/.local/bin/alean` stays in place. Compare the PATH version above with the Suite launcher and any standalone binary before switching.

```sh
suite=${AGENT_SUITE_HOME:-${AGENTHUB_HOME:-$HOME/.agenthub}/suite}
"$suite/bin/alean" version
case ${XDG_DATA_HOME:-} in /*) data=$XDG_DATA_HOME ;; *) data=$HOME/.local/share ;; esac
standalone=$data/alean/bin/alean
if [ -x "$standalone" ]; then "$standalone" version; fi
```

To take over that symlink, use the exact command printed by the install, for example `asuite install alean --version 0.5.0 --adopt`. This leaves the standalone data directory and optional engine untouched. Suite does not download the engine or enable a service, MCP server or hook.

The [v0.5.0 Claude plugin launcher](contracts/agent-lean-v0.5.0/) checks the data directory first, then PATH. A standalone copy can still supply an older version after adoption. To give the plugin the version Suite activates, link the data-directory path to the Suite launcher by hand. Suite never makes this change itself. The optional engine stays in the data directory, and alean still finds it there.

```sh
suite=${AGENT_SUITE_HOME:-${AGENTHUB_HOME:-$HOME/.agenthub}/suite}
case ${XDG_DATA_HOME:-} in /*) data=$XDG_DATA_HOME ;; *) data=$HOME/.local/share ;; esac
data=$data/alean/bin
if [ ! -L "$data/alean" ] && [ ! -e "$data/alean.pre-suite" ]; then
  mv "$data/alean" "$data/alean.pre-suite" &&
    { ln -s "$suite/bin/alean" "$data/alean" || mv "$data/alean.pre-suite" "$data/alean"; }
fi
[ "$(readlink "$data/alean")" = "$suite/bin/alean" ] && "$data/alean" version
```

Use the same `AGENT_SUITE_HOME` and `AGENTHUB_HOME` as the install. Skip the migration when the Suite home lies inside a Git repository: the plugin launcher refuses a binary reached through the repository it runs in, and the session would lose its rules. The last line fails when the data path links anywhere else. `alean engine status` still reports the optional engine. The launcher ignores a relative `XDG_DATA_HOME`, and so does the block. Running the block again changes nothing once the link exists. If the link cannot be made, the block puts the binary back and exits non-zero. To undo, run the first three lines of the block, then the following. Do this before you use the standalone installer again.

```sh
if [ -f "$data/alean.pre-suite" ] && { [ -L "$data/alean" ] || [ ! -e "$data/alean" ]; }; then
  rm -f "$data/alean" && mv "$data/alean.pre-suite" "$data/alean"
fi
```

The plugin supplies session rules. `asuite blocks --json` displays the packaged block when declared. When the Claude config directory exists, `asuite sync --hosts claude --tools alean` reports the block as skipped because Suite cannot verify whether the plugin already delivers it.

### Install achan on request

Run `asuite install achan` to install the agent-channels CLI. The bundled catalog skips it in `asuite install --all`. The [0.1.5 release](https://github.com/STAIxBWLB/agent-channels/releases/tag/v0.1.5) supports arm64 and x86_64 on macOS 13 or later and Linux with glibc 2.17 or later. Installation leaves host settings unchanged.

```sh
asuite install achan --version 0.1.5 --dry-run
asuite install achan --version 0.1.5
asuite list --local
command -v achan
achan --version
```

An existing `~/.local/bin/achan` stays in place. For a standalone symlink, review its target before using the version-specific `--adopt` command printed by the installer. Suite refuses to adopt a regular file.

Without `--version`, Suite selects the latest release at or above 0.1.5. Run `asuite update achan` to upgrade. Once active, achan also participates in `asuite update`. Before rolling back to a release without skills, run `asuite sync --tools achan --undo` while the current release is still active. Undo reads the active manifest to find the skill links. Preview with `asuite rollback achan --dry-run` and run `asuite rollback achan` to switch new commands to the previous installed version. Running commands keep their original version.

The [0.1.5 manifest](contracts/agent-channels-v0.1.5/manifest.json) declares six read-only MCP tools, `achan_status`, `achan_pending`, `achan_inspect`, `achan_doctor`, `achan_item_check` and `achan_item_plan`. No MCP tool can send, approve or write.

Name achan to register its server and link `achan-fetch`, `achan-file`, `achan-send` and `achan-triage` on the selected hosts. For example, to sync only Codex, preview with `asuite sync --tools achan --hosts codex` and repeat with `--apply`. Omit `--hosts` to select all installed hosts. Default sync ignores the achan workspace setting and preserves existing links and entries, including entries written by Suite 0.1.29.

Keep the legacy catalog skills `io-gws`, `io-mso`, `io-telegram`, `io-kakao`, `inbox-intake` and `inbox-process` on each host until achan is active there and `asuite status` shows all four achan skill links as `aligned`. Check every agent host in use before retiring the legacy skills. Suite leaves them in place.

- **Use one workspace across hosts.** Add the following table by hand to `<suite home>/config.toml`. Replace the example with an absolute path to an existing directory. Keep any `version = 1` and `[[services]]` declarations. Suite only reads this file.

  ```toml
  [tools.achan]
  workspace = "/absolute/path/to/workspace"
  ```

  Hosts run the stable `<suite home>/bin/achan mcp --workspace <path>` launcher.

- **Use the host's launch directory.** Leave the setting out. Hosts run `<suite home>/bin/achan mcp`.

After changing or removing the setting, repeat the named preview and apply commands. Suite updates only its own entries and reports any foreign entry it skips. An invalid setting stops named sync before it writes any host file. To restore the previous host settings, run `asuite sync --tools achan --undo`.

The Channels panel needs [achan 0.1.12](https://github.com/STAIxBWLB/agent-channels/releases/tag/v0.1.12) or later to read the workspace passed by agent-console 0.4.5 or later. If you installed an older achan, run `asuite update achan` first. With the console installed, preview with `asuite sync --tools achan` and repeat with `--apply` to register the panel alongside the MCP entries and skills. Add `--hosts console` to target just the panel. Restart the console after a change.

- Suite writes the `[tools.achan]` workspace to `console/workspaces/achan.json` in the agent-hub home (`~/.agenthub` or `$AGENTHUB_HOME`). If you remove the setting, the next named apply removes the file and keeps the panel registered. The panel falls back to `ACHAN_WORKSPACE` when the console passes no workspace.
- Suite skips a workspace file you wrote by hand and refuses to overwrite a file you edited after Suite wrote it. Default sync leaves the panel and workspace file alone.
- After a rollback to achan before 0.1.12, the console still loads the newer panel. Run `asuite sync --hosts console --tools achan --undo` to remove the registration and Suite's workspace file, then restart the console.

### Install ajob on request

The [agent-jobs 0.5.0 release](https://github.com/STAIxBWLB/agent-jobs/releases/tag/v0.5.0) supports arm64 and x86_64 on macOS and Linux (GNU). The bundled catalog excludes `ajob` from `asuite install --all`.

```sh
asuite install ajob --version 0.5.0 --dry-run
asuite install ajob --version 0.5.0
asuite list --local
command -v ajob
ajob --version
```

Installation runs no job command, registers no scheduler or service, and leaves job workspaces and host settings untouched. Suite never installs, starts or removes a schedule.

An existing `~/.local/bin/ajob` stays in place. To switch a standalone symlink to Suite, check its target before running the version-specific `--adopt` command printed by the installer. The JSON report includes that command in `ajob_takeover`. Suite refuses to adopt a regular file.

Without `--version`, `asuite install ajob` selects the latest release at or above 0.5.0. Upgrade with `asuite update ajob`. Once active, ajob also participates in `asuite update`. Versions 0.1.0 to 0.3.0 have no manifest and no MCP server. Before rolling back to one of them, undo the registration with `asuite sync --tools ajob --undo`. Antigravity registers ajob per host project, so also run `asuite sync --hosts agy --tools ajob --workspace <project> --undo` for each project you registered. That `<project>` is the Antigravity project, not the job workspace in `[tools.ajob]`. Preview a rollback with `asuite rollback ajob --dry-run`, then use `asuite rollback ajob` to switch new invocations to the previous installed version. Running processes keep their original version.

Scheduled jobs also keep the version that installed them, because each timer names the path of that binary. After an update or a rollback, the active `ajob` reports their registrations as drift and installs no further jobs in that workspace. To move them, remove the registrations with `ajob rollback` before the update and run `ajob install` after it. Preview both commands first. Do not run `asuite gc` while a timer still uses an older version: it does not check timers and can remove that binary.

The [0.5.0 manifest](contracts/agent-jobs-v0.5.0/manifest.json) declares three read-only MCP tools, `ajob_status`, `ajob_next` and `ajob_receipts`. Suite registers ajob only when you name it. Preview with `asuite sync --tools ajob` and register with `asuite sync --tools ajob --apply`. Default sync ignores the workspace setting and preserves existing ajob entries.

The server reads one job workspace. Choose how it finds it:

- **Name the workspace.** Add this table to `<suite home>/config.toml`, with the absolute path of an existing directory:

  ```toml
  [tools.ajob]
  workspace = "/absolute/path/to/workspace"
  ```

  Hosts run the stable `<suite home>/bin/ajob mcp --workspace <path>` launcher. You need read and search permission on the directory. ajob refuses a workspace that is itself a symbolic link, so name the directory the link leads to. A parent directory can be a link.

- **Use the host's launch directory.** Leave the setting out. Hosts run `<suite home>/bin/ajob mcp`.

After changing or removing the setting, repeat the named preview and apply commands. Suite updates only its own entries and reports any foreign entry it skips. An invalid setting stops named sync before it writes any host file. To restore the previous host settings, run `asuite sync --tools ajob --undo`. `asuite doctor` prints what to add when the setting is missing.

ajob 0.5.0 includes a panel for the agent-hub console that lists the jobs of the workspace; earlier releases have none. When the active release declares a panel and the console is installed, the same named sync also registers the panel and writes the workspace setting to `console/workspaces/ajob.json` in the agent-hub home (`~/.agenthub` or `$AGENTHUB_HOME`), where the console reads it. Restart the console after a change.

- The file follows the setting. If you remove the setting, the next named apply removes the file and keeps the panel registered. `asuite status` and `asuite doctor` report a file that no longer matches.
- Suite skips a workspace file that it did not write, and refuses to replace one that was edited since. To let Suite write it again, delete the file and repeat the named apply. It also refuses a `console/workspaces` directory that others own or can write to, because the console ignores it.
- Suite refuses panel registration if the console cannot safely load the module, including when the package contains a file or directory others can write to. The message names the path, and that sync leaves the `ajob` entries of the other hosts alone, too. A sync that names only other hosts still writes them.
- `asuite sync --tools ajob --undo` removes the registration and the file. `asuite update` and `asuite rollback` do not change the file. After a rollback to a release without a panel, the console still loads the newer one until you run that undo; Suite warns about it.
- A console release that does not read `console/workspaces` loads the panel without a workspace.

### Install abot on request

Run `asuite install abot` to install the agent-bots CLI. The bundled catalog skips `abot` in `asuite install --all`. The [0.2.0 release](https://github.com/STAIxBWLB/agent-bots/releases/tag/v0.2.0) supports arm64 and x86_64 on macOS and Linux (GNU). Both macOS binaries are Developer ID signed and notarized.

```sh
asuite install abot --version 0.2.0 --dry-run
asuite install abot --version 0.2.0
asuite list --local
command -v abot
abot --version
```

Installation leaves host settings unchanged. The [0.2.0 manifest](contracts/agent-bots-v0.2.0/manifest.json) declares `abot_list`, `abot_show`, `abot_runs` and `abot_logs` as read-only MCP tools. Default sync skips abot. Run `asuite sync --tools abot` to preview one server per selected host, then add `--apply` to register it through `asuite mcp-shim abot`. This adds no skills, instruction block, console plugin or service. Use `asuite sync --tools abot --undo` to remove the entries.

An existing `~/.local/bin/abot` stays in place. For a standalone symlink, check its target before running the version-specific `--adopt` command in the install report (`abot_takeover` in JSON). Suite refuses to adopt a regular file.

Without `--version`, Suite selects the latest release at or above 0.2.0. Run `asuite update abot` to upgrade. Once active, abot also participates in `asuite update`. Preview a rollback with `asuite rollback abot --dry-run`, then run `asuite rollback abot` to switch new invocations to the previous installed version. Running processes keep their original version.

### Install atask on request

Run `asuite install atask` to install the agent-tasks CLI for use in a task workspace. The bundled catalog skips `atask` in `asuite install --all`. The [0.2.0 release](https://github.com/STAIxBWLB/agent-tasks/releases/tag/v0.2.0) supports arm64 and x86_64 on macOS and Linux. Linux requires glibc 2.34 or newer.

```sh
asuite install atask --version 0.2.0 --dry-run
asuite install atask --version 0.2.0
asuite list --local
command -v atask
atask --version
```

Installation leaves host settings unchanged. The [0.2.0 manifest](contracts/agent-tasks-v0.2.0/manifest.json) declares a non-shared `atask mcp` server for each workspace, with 13 tools and their read-only flags. The server uses its launch directory as the task workspace. Default sync skips this entry. Run `asuite sync --tools atask` to preview registration on installed hosts such as Claude and Codex. Add `--apply` to write the entries. This release declares no skills, instruction block or console plugin.

An existing `~/.local/bin/atask` stays in place. For a standalone symlink, check its target before running the version-specific `--adopt` command in the install report (`atask_takeover` in JSON). Suite refuses to adopt a regular file.

Without `--version`, Suite selects the latest release at or above 0.2.0. Upgrade with `asuite update atask`. Once active, atask also participates in `asuite update`. Preview a rollback with `asuite rollback atask --dry-run`, then run `asuite rollback atask` to switch new invocations to the previous installed version. Running processes keep their original version.

### Switch the standalone bootstrap to Suite management

An existing regular file in `$HOME/.local/bin/asuite` stays in place during `asuite install asuite`. The store can then show a newer version while your shell still runs the old one. Use this once **only for the standalone file installed above**. If a package manager owns your CLI, use that manager instead. If the launcher is already a Suite link, use `asuite update asuite`.

When `$HOME/.local/bin/asuite` is a symlink to the copy that `dot ai suite install` keeps in `$HOME/.local/share/dotfiles/asuite/bin/asuite`, `asuite install asuite`, `asuite update asuite` and `asuite rollback asuite` repoint it to the Suite launcher, and the report names the link. The dotfiles copy stays in place for `dot` to use. A link to any other target or a regular file is left alone.

Activating asuite also manages the short alias `ast`. It writes `bin/ast` in the Suite home as a short script that runs `bin/asuite`, so any launcher version serves it, and links `$HOME/.local/bin/ast` to that path. A catalog tool that lists `ast` as a binary keeps the name, and activation then leaves the alias alone; the catalog refuses a binary that differs from `ast` only in case. A foreign or unreadable `bin/ast` in the Suite home is kept and listed as preserved. When the Suite bin is the PATH directory (a Suite home of `$HOME/.local`), activation does not manage the alias and leaves `ast` there untouched. A missing `ast` link is created, and one to the dotfiles copy is repointed the same way. A regular file or a link to any other target stays and is listed as preserved, even with `--adopt`.

Preview `asuite install asuite --dry-run` first. If the preview holds a newer version, keep the current executable and check the release before continuing. The following example backs up the standalone file, uses it to create a managed launcher, and restores the file if no launcher appears.

```sh
sh <<'SH'
set -eu
cli="$HOME/.local/bin/asuite"
if [ -L "$cli" ] || [ ! -f "$cli" ] || [ ! -x "$cli" ]; then
  echo "Expected a standalone executable at $cli. Check command -v asuite and the installer that owns it." >&2
  exit 1
fi
backup=$(mktemp -d "$HOME/.local/bin/asuite-backup.XXXXXXXX")
echo "Keeping the original at $backup/asuite"
mv "$cli" "$backup/asuite"
if ! "$backup/asuite" install asuite || [ ! -L "$cli" ] || [ ! -x "$cli" ]; then
  if [ ! -e "$cli" ] && [ ! -L "$cli" ]; then
    mv "$backup/asuite" "$cli"
    echo "No launcher was created. Restored the standalone executable at $cli." >&2
    rmdir "$backup"
  else
    echo "Install failed or the launcher is unusable. Inspect $cli and $backup/asuite before retrying." >&2
  fi
  exit 1
fi
SH
```

If interrupted, wait for the installer to stop. If `$HOME/.local/bin/asuite` is still absent (including any symlink), use the exact backup file path printed above in `mv -n "/path/to/asuite-backup.XXXXXXXX/asuite" "$HOME/.local/bin/asuite"`. If the destination exists, inspect it and keep the backup.

Check `command -v asuite`, `asuite version` and `asuite list`. The running CLI version must match the active `asuite` version. If it differs, check your PATH and the saved backup before continuing.

## Commands

| Command | Purpose |
| --- | --- |
| `asuite install` | Install and activate one or more tools. |
| `asuite update` | Update selected tools or all active tools. |
| `asuite rollback` | Activate a tool's previous version. |
| `asuite list [--local] [--json]` | Inspect installed and active versions, live processes, and compatibility. Use `--local` to skip all registry and release lookups. |
| `asuite gc [--dry-run [--estimate-size]] [--json]` | Remove inactive versions after checking running processes, or preview candidates and optionally estimate their logical size. |
| `asuite repair <ID> [--json]` | Remove added Python caches and repair unsafe ownership and write permissions offline. |
| `asuite sync` | Preview, apply, or undo host integration. |
| `asuite blocks` | Print instruction blocks shipped by active tools. |
| `asuite mcp-shim` | Run a version-bound MCP session on stdio. |
| `asuite status [--read-only] [--summary]` | Report installed and running versions and host alignment, or summarize runtime versions by tool. |
| `asuite ps` | List family processes by layer, with counts, RSS and endpoints. |
| `asuite doctor [--read-only]` | Diagnose store and host health and print repair commands. |
| `asuite secrets` | Store run-time credentials and pass them to commands. |
| `asuite structure check` | Check Git-tracked file sizes and growth against the project budget. |
| `asuite service` | Preview or apply the user service that keeps declared services running. |
| `asuite adopt` | Preview migration from the dotfiles tool store. Use `--apply` to copy versions and repoint launchers. Conflicts leave exit status 0 and appear in the JSON `conflicts` array. |
| `asuite govern` | Show quota and credits with `status [--json]`. Summarize token use and cost with `report [--since DATE] [--format md\|json]`. Propose launch settings with `plan` and disable the governor with `off`. |
| `asuite help` | Show usage. |
| `asuite version` | Print the installed CLI version. |

## Local inventory

Run `asuite list --local` to check installed versions, current and previous selections, running versions and compatibility offline. Process inspection still runs and reports any warnings. The catalog minimum stays visible. Each row shows `latest unknown`, and `asuite list --local --json` returns `null` for both `latest` and `target`. A skipped lookup sets `held` and `registry_fallback` to `false`. Run `asuite list` to check remote versions.

## Usage governor

The suite user service reads declared sources every five minutes and writes the local SQLite ledger under `govern/ledger.db` in the suite home. Configure inputs in `govern/sources.toml` in that same home. For example:

```toml
[[source]]
kind = "codex-threads"
label = "codex-work"
account = "work"
repo = "default"
path = "/absolute/codex/state_5.sqlite"
```

Use a distinct label for each source. Account and repo default to `default`. Labels use lowercase letters, digits and hyphens and start with a letter. The declared account and repo apply to every row in that source. Use separate source declarations where the attribution differs. Input paths stay local to the configuration.

| Kind | Input |
| --- | --- |
| `claude-projects` | Directory tree of Claude Code transcripts for one account and repo. |
| `claude-transcript` | One Claude Code JSONL transcript. |
| `codex-threads` | Codex thread SQLite database. Reads recorded rollout paths inside its Codex home. |
| `codex-rollout` | One Codex JSONL rollout. Avoid declaring it again through the thread database. |
| `kimi-sessions` | Kimi sessions tree containing per-agent `wire.jsonl` files. |
| `kimi-wire` | One Kimi JSONL wire stream, protocol 1.5. |
| `gateway-history` | OmniRoute SQLite database with a `usage_history` table. |
| `claude-quota` | A Claude status-line quota tee JSON file for the declared account. |
| `ahub-budget` | JSON from `ahub budget --json`. Set `budget_key` to the key in its `budget` map that corresponds to the declared account. |
| `credits` | JSON array of `balance`, optional `cap`, and RFC 3339 `expires` fields. Credit amounts are in USD. |
| `health` | JSON array of `alias`, `reachable` and optional `answers` fields, supplied by a gateway health check. |

The budget, credits and health inputs are snapshots. Publish replacement snapshots atomically. Costs come from recorded values or the optional `usd_per_million` source setting, in the order uncached input, cache read, cache write, output. Use `model_usd_per_million` to give Claude transcript models individual rates. The report shows priced call counts alongside cost totals.

`asuite govern status` shows current windows, pace and expiry. Claude transcript readers count completed assistant calls and Codex rollout readers count token-count events. Other records, including Claude session cost totals and Codex duplicate usage records, are skipped. Status lists the ignored types per source (up to 64 names and an `<other>` bucket) as new records are collected. An ignored Codex `event_msg` uses its payload type name in the same list. It also shows missing rollout files from the last successful Codex thread scan. Malformed usage records still fail the collection pass. `asuite govern report` defaults to the last seven days. Pass `--since` with a UTC date or RFC 3339 timestamp to select another start. A source that fails validation, is no longer declared, or fails a pass appears as `unknown` with a cause. `status` excludes its quota, credits and health until collection succeeds. `report` keeps counting its stored calls and marks those rows with `Source ok` set to `false`. An append-only source whose first line or tail before the cursor changes in place becomes `unknown`. Declaring a label that has already collected with another kind is refused with the cause `source kind changed`: use a new label for the new kind.

### Launch governor

`asuite govern plan <claude|codex|kimi|qwen|pi> --cwd <dir> [--json]` shows the proposed account label and tool settings for a new session. Copy [the default policy](crates/suite-govern/default-policy.toml) to `<suite home>/govern/policy.toml` to configure the governor. Every lever defaults to `shadow`. Managed launches record the proposal in `govern/shadow.jsonl`. Use `enforce` for the levers you want to apply, or `off` for individual levers. `asuite govern off` sets `disabled = true` in the policy. Set it to `false` to resume.

Third-party launchers can call `asuite govern plan <kind> --cwd <dir> --apply [--json] -- <original args...>` to get one JSON object. `--apply` always emits JSON, records the launch proposal in the shadow log when enabled, and prepares any enforced MCP profile. It does not start the agent. Keep the original arguments and apply only the returned additions. Place the returned options before any positional command or `--` delimiter.

- `contract` is the integer wire version. Check that it is `1` before applying the result.
- `env` and `args` contain enforced overrides after checking the caller's environment and arguments. Invoke the planner with the same environment and original arguments as the intended launch.
- `account` is the applied account label, or `null` when the account lever supplied no home override.
- `off` is `true` when the governor is disabled. The response then has empty `env` and `args` and a null account.

Vendor the [v1 schema, examples, and SHA-256 manifest](contracts/govern-apply-v1/) from the exact release tag.

Declare existing account homes and match their labels to ledger sources. An account needs a current quota pace and explicit permission for the repository. `allow = ["*"]` permits all declared repositories. The most specific canonical path in `[[repo]]` selects the repository. Account homes and governor state directories must be separate.

```toml
account_mode = "shadow"
model_mode = "shadow"
context_mode = "shadow"
subagent_mode = "shadow"
profile_mode = "shadow"
adec = false

[tool.claude]
model = "sonnet"
effort = "high"
compact_tokens = 100000
subagent_model = "haiku"
mcp_profile = "minimal"

[mcp.minimal]

[[account]]
label = "work"
tool = "claude"
home = "/absolute/account/home"
allow = ["example"]

[[repo]]
id = "example"
paths = ["/absolute/checkout"]
```

Claude and Codex support model, effort and compaction overrides. Claude also supports a subagent model and a generated strict MCP configuration from `[mcp.<profile>]`. A skill profile is included in the proposal as a label. The launcher honors explicit options, existing tool home variables and session resume commands. With `adec = true`, a compatible installed adec may propose an eligible account using labels and quota measurements. The local planner chooses the lowest pace if adec is unavailable or fails.

With the asuite user bin directory ahead of the original tools on PATH, preview with `asuite sync --hosts launchers --tools claude,codex` and add `--apply` to install. The launcher has a 300 ms planner deadline and starts the original command unchanged if planning fails. Use `asuite sync --hosts launchers --tools claude,codex --undo` to restore command resolution.

### Session hooks

`asuite sync --hosts hooks` previews two Claude Code hook groups in the user settings (`$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`). Add `--apply` to write them, or `--undo` to restore the settings from the receipt. Both hooks run the stable launcher `<suite home>/bin/asuite govern hook`. Each hook leaves the session unchanged if it fails.

- `output_mode`: a `PostToolUse` hook shortens long Bash output from known test runners, package managers, builds and unlimited `git log`. It drops routine progress lines only, keeps every failure, error and exit line and the last 20 lines, and names the `0600` file under `govern/out` holding the full output. Claude Code runs this hook only for commands that exit 0, so failing commands reach Claude unchanged.
- `notice_mode`: a `UserPromptSubmit` hook shows the person one message when the session crosses `notice_tokens` (default 200000) or `notice_calls` (default 300). The message suggests `/compact` or a new session and appears again only after the session drops below the threshold and crosses it once more.
- `idle_mode`: the same hook shows one message on the first prompt after more than `idle_secs` (default 3600) idle while the session is above the threshold.

The levers default to `shadow`. In shadow mode, the hooks append sizes and counts to `govern/hooks.jsonl` and leave the session unchanged. Notices are shown only to the person, are not added to Claude's context, and never stop or rewrite a session. Codex hooks cannot replace tool output, so the suite installs no Codex hooks.

## Store

Set `AGENT_SUITE_HOME` to choose the store directory. It defaults to `$AGENTHUB_HOME/suite`, or `~/.agenthub/suite` when `AGENTHUB_HOME` is unset. A `catalog.toml` in that directory overrides the embedded [catalog](catalog/v1.toml). The store directory must be owned by the invoking user and have mode `0700`.

Npm installs require Bun 1.5.0 or newer. Release installs use the SHA-256 file published with the archive to check integrity. GitHub build provenance is available for agent-suite release archives.

An npm tool with a `compiled` catalog entry (ahub, amem, vmem, ares, arev, adec and askill in the embedded catalog) can also run a compiled executable. After `bun install`, the install fetches `<id>-v<version>-<target>.tar.gz` and its `.sha256` file from release `v<version>` of the entry's `source` repository, the same assets a release tool uses. It checks the digest, extracts the archive into `compiled/` in the version directory, and requires each listed binary to exit 0 on `--version`. Those binaries then launch the compiled executable. Other binaries and the package files stay on the npm install. If either asset returns HTTP 404, or the host has no release target, the install keeps the JIT entries. Any other download failure, a digest mismatch, an unsafe archive or a failing `--version` stops the install. The `binaries` paths in `<store>/pkgs/<id>/<version>/.suite.json` show which entry a version uses, and `compiled_sha256` is present only for compiled entries. An installed version keeps its entry, so assets published after it was installed apply from the next version.

The ahub minimum is 0.71.0, which has compiled assets for macOS arm64 and Linux x86_64. A repository with a `[lean]` table in `.agenthub/sdlc.toml` needs hub 0.65.0 or later. Remove the whole table before rolling back below that, because an older hub does not start with it.

The amem minimum is 0.67.0. On macOS arm64 and Linux x86_64, the executable runs `mcp` and `--version` natively and delegates other commands to the matching npm package. Keep Bun 1.5.0 or newer installed. After `asuite update amem`, restart older MCP servers and hooks so they read the new settings. For Claude, preview hook setup with `amem setup claude` and run `amem setup claude --apply` to install hooks while preserving the Suite MCP shim.

Before adding an amem 0.67.0 settings key (`ui.*`, `skills.*` or `mcp.max_sessions`), update every amem and vmem install that shares the memory home and restart its sessions. amem 0.66.0 rejects a `settings.json` that holds one, so remove those keys before rolling back. Run the amem matcher purge with 0.67.0, because 0.66.0 refuses capture databases that 0.67.0 has marked.

The vmem minimum is 0.26.7. Its compiled executable bundles agent-mem 0.73.0.

Tools that inspect their own Suite install can vendor the supported [store layout v1 contract](contracts/store-layout-v1/) from an exact agent-suite release tag.

Implicit installs and updates select the newest registry or release version at or above the catalog minimum. If lookup fails, the report names the minimum used as a fallback. Implicit operations keep newer active versions. Set `--version` on install to select an exact version, including a version below the minimum. Updates and rollbacks move the version used by new launches. Running launches retain their selected version. Garbage collection preserves the active and previous versions and versions held by processes of the invoking user. The GC report includes the inspected UID and any own-UID PIDs skipped because inspection was denied.

Use `asuite gc --dry-run` to list removal candidates without deleting anything. Add `--estimate-size` to count logical bytes in regular files, including install receipts. Only this option adds a size scan, and it requires `--dry-run`. The scan skips symlinks. It counts hard links once per candidate and once across all candidates, so the total can be smaller than the sum of the rows. Sparse files and links to files retained elsewhere make actual disk savings uncertain.

If a panel cannot load, follow the repair printed by `asuite doctor` or `asuite status` and check again. Suite flags entries owned by anyone other than you or root. For files and directories it also checks group and other write permissions. For symbolic links it checks only the link owner.

Run `asuite doctor` to check installed versions against their receipts. If Python wrote bytecode next to an installed module, the finding tells you how to proceed.

- `store-python-cache` lists the added `__pycache__` directories. Each contains only regular `.pyc` files, and the rest of the tree matches the receipt. Run `asuite repair <ID>` before reinstalling. Doctor and install leave the caches in place.
- `store-integrity` means the mismatch cannot be explained by added caches alone. Repair leaves the version untouched. Inspect it before restoring it. This includes a changed package file, a link or foreign file in an added cache, or new bytecode in a cache the package shipped.

`asuite repair <ID>` checks every local version and preserves the current and previous selections. It removes the identified caches in place, even while the version is running, then verifies the full checksum again. The report lists the directories removed relative to each version (`removed_caches` in JSON). Python can recreate them on a later import.

Modes inside a version contribute to its checksum. Changing them by hand can invalidate the installation. If a verified version needs permission repairs, Suite atomically replaces it with a copy you own, with group and other write access removed. A running process blocks this replacement. Any caches already removed still appear in the report.

Like GC, repair skips and reports your processes when the operating system denies access to them. A skipped process could still hold an open file. Failure to list processes or any other inspection error prevents all swaps. The command reports each result and exits with an error if any version was refused. JSON output includes `permission_denied_pids` and `versions`. After repair, repeat the named sync if registration was refused.

With `--dry-run --estimate-size --json`, `size_estimate.logical_bytes` gives the total and `size_estimate.candidates` lists each tool's `id`, `version` and `logical_bytes`. If a scan fails, that candidate includes an `error` and both its size and the total are `unknown` (`null` in JSON). Other candidates keep their estimates.

## Host sync

`asuite sync` previews host integration. Use `--apply` to apply it and `--undo` to restore owned entries. Default sync (`--tools all`) skips MCP entries and skill links for opt-in tools (`include_in_all = false`), including [achan](#install-achan-on-request) and [ajob](#install-ajob-on-request) with or without a configured workspace. The separate `mcp_in_all = false` setting skips only the MCP entry. This lets arev sync its skill and console plugin by default while agents use the `arev` command. Name a tool with `--tools` to sync it. A later default `--apply` preserves those entries and links. A default `--undo` restores owned entries and removes owned skill links, including those of opt-in tools.

Use `asuite sync --tools <id> --undo` to undo a single tool's integration. For example, `asuite sync --tools atask --undo` restores the host settings that preceded the atask registration. Suite uses the launcher recorded when it applied each MCP entry, so it can restore the previous settings even after a rollback to a version without an MCP server. Entries owned by other tools stay in place.

Host MCP entries start `asuite mcp-shim <tool>` by default. The bundled ahub tool adds no MCP host entry. The agent-hub Claude plugin supplies ahub skills in Claude. The suite still links them for Gemini and OpenCode and can undo MCP entries it owned under an older catalog. Use `--direct` to keep the stable tool launcher. Use `--hosts` and `--tools` to select specific targets, and `--workspace` for an Antigravity project. Select `console` to preview or apply only console plugin manifests. A default run (`--hosts` omitted or `all`) skips a host whose configuration root does not exist and reports it as `skipped` (`host-not-installed`); naming the host in `--hosts` creates its root with `--apply`. An `--undo` never creates a root: a default `--undo` skips such a host unless an owned receipt targets one of the host's files outside the missing root, and names the explicit step when the host keeps skills outside it. An explicit `--hosts X --undo` reports the host's MCP entries as `host-not-installed` and still undoes skills outside the root. With `--tools all`, `--undo` also restores owned MCP entries of deactivated tools and renamed servers; console manifests of a deactivated tool are not walked, so undo them before deactivating it. When a host's skill root, or a directory above it under `$HOME`, is a symlink to another manager's tree, its skill rows are `skipped` (`skill-root-linked`) in preview, apply and undo: asuite writes nothing through the link and leaves it alone, while a symlinked config file stays an `unsafe-path` refusal. Human output groups rows by host: a header names the host's config file (with `$HOME` as `~`) and its unchanged count, then lists MCP, skill and console changes in the mode's tense (`will add` in a preview, `added` after `--apply`, `restored` after `--undo`). Unchanged rows are hidden unless you pass `--verbose`. Refusals and skips follow in one section per reason, and a summary line counts each kind. `--json` output is unaffected. The bundled catalog prefers the vault-mem-ui plugin when both vault providers are active. Activation reports console drift, and an explicit console sync can repair it.

When a vmem release declares its packaged skills, suite sync can link them on the same nine skill hosts as vmem setup: Claude, Codex, Kimi, Pi, Qwen, jcode, OpenCode, Gemini, and Antigravity. Antigravity still requires `--workspace` for suite sync. `asuite status` lists aligned suite-owned links for manifest-declared skills. A vmem release without manifest-declared skills has no catalog fallback.

The shim binds the active tool version when the session starts. If the tool's handshake is stable, the shim answers from its versioned snapshot and starts the backend on the first request it cannot answer. Hosts are answered from the stdio handshake; a tool with a shared backend also records its socket handshake, which verifies shared sessions. Use `asuite doctor` to find stale snapshots and `asuite sync --tools <tool> --apply` to recapture an active one. Set `idle_stop = true` in a tool's catalog entry only after verifying that its calls survive backend restarts.

The tool manifest can declare packaged skill directories in `skills` and a package-relative text file in `instructionBlock`. Owned skill links follow the active package through `current`. If a release removes or moves a skill, undo sync with a version that still declares it active, then activate the desired version and sync again. `asuite blocks --json` returns the tool ID and text for each active package that declares a block.

## Diagnostics

`asuite status --json` reports installed and running versions alongside host and console alignment. `asuite ps --json` groups family processes by layer with RSS and observed endpoints, including npm tools running under their interpreter. It reports the six process layers measured in issue #1 plus shims and consoles. `asuite doctor --json` adds store, receipt, and snapshot checks, plus the hub release count and size. By default, `status` and `doctor` attempt to finish interrupted secrets writes under the store lock and report successful recovery. Review any suggested repair command before running it.

`asuite status --summary [--json]` prints one row per tool and lists each running version once. It never recovers a write, reads secrets or waits for a lock, with or without `--read-only`. To tell a live process from an exited one it briefly tries a shared lock on each lease file, as every process inspection does. The first matching state applies:

| State | Meaning |
| --- | --- |
| `drift` | An observed process runs a version other than the current one. |
| `unknown` | Process inspection was incomplete, or processes run while the current version is unknown. |
| `aligned` | Every observed process runs the current version. |
| `unobserved` | Inspection was complete and found no process. |

A process that denies inspection could belong to any tool, so one such process makes every tool without drift `unknown`. The summary prints finding codes only. Run `asuite status` for details and repair commands.

When the installed `<suite home>/bin/asuite` launcher starts the current asuite version, it first takes the store lock for a moment and records a version lease, also for these read-only commands. The lease keeps garbage collection from deleting the version in use. The read-only guarantees here apply to the command after that start.

Use `asuite status --read-only` or `asuite doctor --read-only` to inspect a store without creating files, taking the secrets lock or replaying an interrupted write. Both commands report pending recovery in text. With `--json`, `secrets.pending_recovery` is `true` when the pending marker is detected and `secrets.recovered` stays `false`. While recovery is pending, the commands skip the secrets inventory to avoid mixing generations. An `entries` count of zero then means the inventory was skipped.

A concurrent writer can change the store during a read-only check. The check skips the search for abandoned staging directories because it cannot distinguish them from an active write without the lock. Omit `--read-only` to keep the usual recovery behavior, or run `asuite secrets doctor` to attempt recovery directly.

## Secrets

`asuite secrets` keeps run-time credentials for agents, jobs, scripts and sites in `<suite home>/secrets/`: one `0600` file per id under `store/`, metadata in `index.toml`, and one previous generation under `prev/`. An id is one to four `/`-separated segments of `[a-z0-9][a-z0-9._-]*`, such as `services/cloudflare.env`. A kind is `env` (dotenv), `value` (one value; a trailing newline is ignored) or `file` (opaque bytes). Every command refuses a symlink, a foreign owner, group or world access, or an access control list that allows access (on macOS and Linux) on the store and the secret, naming the path.

- Read: `list [--json]` shows ids, kinds, sizes, dates and expiry; `path <id>` prints the file path; `check <id>...` sets only the exit status; `get <id> [--key NAME]` prints the value.
- Run: `exec [--env VAR=<id>[#KEY]]... [--env-file <id>]... -- <command> [args]` resolves every reference first, starts nothing when one is missing, and then replaces itself with the command. Use it for scheduled jobs and agent-run commands.
- Write: `set <id> --kind K [--description T] [--expires DATE]` reads the value from standard input, never from an argument. `rm <id>` moves the value to `prev/`; `undo <id>` swaps the two generations. A new write previews by default and requires `--apply` to change files under the store lock. It appends a receipt to `receipts.jsonl` that names the command, the ids and their sizes.
- Import: `import <dir> [--take GLOB]... [--skip GLOB]...` proposes an id and kind for each file, classifying by name and extension only, and names the reason for each skipped file. `--apply` copies the taken files; the source is never changed.
- Transfer: `export --to FILE --recipient R... [--identity PATH] [--apply]` previews, and with `--apply` writes, one age-encrypted bundle of `store/` and `index.toml` to X25519 recipients, comparing a decrypted copy first when `--identity` is given. The bundle path cannot be in the store or be the identity file. `restore FILE --identity PATH` previews ids as added, replaced or unchanged, and `--apply` writes them; an id the bundle lacks stays.
- `doctor [--json]` reports modes, symlinks, files without an index entry, entries without a file, expired entries and files whose names do not look like credentials, each with a repair command. `asuite status` and `asuite doctor` include its summary line.

No value reaches an error, a receipt, a log or a JSON field, and no MCP tool serves secrets.

An interrupted secrets write is completed under the store lock before the next locked operation reads or writes the store. `asuite secrets doctor` also attempts recovery and reports an unsafe or incomplete staged transaction for inspection.

### Capped API credits

Register an API key with `asuite secrets set ID --kind value --provider openai --credit-account LABEL --monthly-cap-usd 50 --expires YYYY-MM-DD --apply`, supplying its value on stdin. Providers are `openai` and `anthropic`. Each grant needs its own ledger account label, a `credits` balance source and a spend source attributed to that label. The monthly cap defaults to zero. Set credit metadata again when replacing a key. Inspect the provider, account, cap and expiry with `asuite secrets list --json`.

To request a paid launch, set `overflow_mode = "enforce"` in `govern/policy.toml` and run `asuite secrets exec --overflow-credit ID -- COMMAND [ARGS]` from a declared repository. The command refreshes the configured ledger sources. Every subscription account allowed for the provider's tool in that repository must have a current exhausted window. For an `ahub-budget` source, set `budget_key` to `codex` or `claude` and `account` to the subscription account label.

Admission requires a positive unexpired balance and priced usage below the cap in the current UTC month, including stored calls from retired sources. A lower cap in the credit snapshot also applies. On admission the child receives `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`. When overflow is disabled, evidence is missing or the cap is reached, the explicit overflow command exits before starting the child. The cap governs launches using observed spend. Charges incurred by running or concurrent commands can arrive after admission.

## User service

`asuite service enable|disable|restart` previews by default and changes files or the service manager only with `--apply`. It writes one LaunchAgent (`~/Library/LaunchAgents/ai.staix.agent-suite.plist`) or one `systemd --user` unit (`agent-suite.service`) that runs the stable launcher `<suite home>/bin/asuite service run`, records a receipt in `<suite home>/receipts`, and refuses a symlinked unit, a unit it did not write, or one changed since it wrote it. The unit's `PATH` is the `PATH` of the shell that ran `enable`, so tool launchers find their runtimes; rerun `enable --apply` after changing it. `asuite service status` is read-only. It reports whether the unit is enabled, interrupted (rerun the same command to finish it) or foreign, and names each captured environment value that changed since enable.

Services are declared by hand in `<suite home>/config.toml`; asuite never writes it:

```toml
version = 1

[[services]]
name = "console"
tool = "acon"
args = ["serve", "--host", "{host}", "--port", "{port}"]
address = "127.0.0.1:4317"
```

`{address}`, `{host}` and `{port}` in `args` are replaced from `address`. The runner starts each service from the suite home, appends its output to `<suite home>/logs/service-<name>.log`, restarts it after an exit with a backoff from 1 s doubling to 60 s (reset after 60 s of uptime), and stops the services on SIGTERM.

## Local inventory benchmark

Run the release CLI against isolated synthetic stores on macOS or Linux with `/usr/bin/curl` available.

```sh
CARGO_BUILD_JOBS=2 cargo test --release --locked --offline -p suite-cli --test local_inventory benchmark_local_inventory -- --ignored --nocapture --test-threads=2
```

The benchmark alternates the two JSON commands with 1 or 13 active tools. The fixture substitutes both lookup clients and uses real loopback HTTP requests. Each cold run starts with an empty fixture cache. Warm runs reuse cached versions and attempt revalidation even when the port refuses connections. This exercises the fixture cache only. It does not flush the OS cache or change Bun's per-lookup cache.

The benchmark enables an internal diagnostic with `ASUITE_LIST_PROFILE=1`. Each `asuite list` invocation writes one line to stderr in the format `asuite-list-profile <inspection_us> <registry_us>`. The two integers measure process inspection and registry resolution in microseconds. With `--local`, the second value is `0`. The diagnostic leaves stdout unchanged.

Each mode gets 3 warmups and 30 measured runs per condition. The output reports attempted and failed requests, nearest-rank p50 and p95 in microseconds for wall time, process inspection and registry resolution, and maximum RSS in bytes from `wait4`. The targets are at least 30% lower local p95 and at most 10% higher peak RSS in each condition.

On macOS arm64, the 240 measured local runs made zero requests. The 240 default runs attempted 1,680 requests, including 840 refused connections. Local selections, live versions, compatibility and warnings matched in every pair. Peak RSS grew by at most 0.46%, within budget in all eight conditions. Local p95 ranged from 6.86% lower to 3.33% higher, missing the latency target in all eight. Process inspection dominated the run time, with a median of 373 to 468 ms across modes and conditions. Median default lookup time was 13 to 32 ms.

## Release dry run

A tag such as `v0.1.0-rc.1` builds, checksums and attests the four release archives in GitHub Actions. The release workflow retains prerelease archives as Actions artifacts. Both macOS targets require the release signing credentials and `APPLE_TEAM_ID` for Developer ID signing, hardened runtime and notarization.

## Boundaries

- Machine and OS setup stays in `STAIxBWLB/dotfiles`, which installs only `asuite`.
- `dot secrets` holds the bootstrap set (SSH key, shell secrets, the age identity); `asuite secrets` holds run-time credentials.
- The shared skill catalog belongs to `askill`.
- Each tool keeps its own domain logic and describes itself through `manifest --json`.

## License

MIT, STAIx Inc.

## AGENTS.md background

- 2026-11-29: Issue #2 records the GC policy for permission-denied processes and process listing failures.
- 2026-12-01: Issue #3 documents post-activation refresh of owned console manifests.
