/**
 * `arev setup claude|codex|kimi|pi|qwen|jcode|agy [--apply|--undo]`: register `arev mcp` with a coding host and install
 * the `arev-review` skill. The console target registers the review plugin. All targets preview by default.
 *
 * ponytail: this host table mirrors agent-hosts profile routing and suite receipt identity. Changes to those
 * contracts need to be reflected here until setup can use agent-hosts directly.
 *
 * The receipt is what makes `--undo` safe: it keeps the bytes the config had before the write AND the bytes the write
 * produced, so undo restores only a file still holding what arev wrote and refuses to discard anything a person changed
 * afterwards. It is keyed by the config path, because `agy` is workspace-scoped and two workspaces are two
 * registrations, removed one at a time.
 */
import { createHash } from "node:crypto";
import { closeSync, copyFileSync, existsSync, fstatSync, lstatSync, mkdirSync, openSync, readFileSync, readdirSync, realpathSync, rmdirSync, statSync, unlinkSync, writeFileSync, type BigIntStats, type Stats } from "node:fs";
import { homedir } from "node:os";
import { dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import { EXIT } from "@staix/cli-output";
import { comparablePath, Refusal, reviewHome } from "./ledger.ts";
import { reviewEnv } from "./review-git.ts";

export interface SetupHost {
  /** The file that holds the host's MCP server entries. */
  config: string;
  /** How that file stores them. */
  format: "json" | "toml";
  /** The key holding the entries: `mcpServers` for most, `servers` for jcode, `mcp_servers` in TOML. */
  key: string;
  /** Where the host reads skills from. */
  skills: string;
  /** What the preview says about this host, when it needs saying. */
  note?: string;
}

const HOST_NAMES = ["claude", "codex", "kimi", "pi", "qwen", "jcode", "agy"] as const;
export type SetupHostName = typeof HOST_NAMES[number];
const SERVER = "arev", SKILL = "arev-review";

/** `$VAR` when it is set and non-empty, else `home/<fallback>`. */
const root = (env: NodeJS.ProcessEnv, home: string, name: string, fallback: string): string => {
  const value = env[name]?.trim();
  return value ? resolve(value) : join(home, fallback);
};

/**
 * The seven hosts of AC9 with the paths and formats the sibling family uses: JSON under `mcpServers` (jcode under
 * `servers`), codex's TOML under `mcp_servers`, and each host's own directory environment variable when it sets one.
 */
export function setupHosts(cwd: string, env: NodeJS.ProcessEnv = process.env, redirectManagedProfiles = true): Record<SetupHostName, SetupHost> {
  const home = resolve(env.HOME?.trim() || homedir());
  const claude = root(env, home, "CLAUDE_CONFIG_DIR", ".claude");
  const codex = root(env, home, "CODEX_HOME", ".codex");
  const kimi = root(env, home, "KIMI_CODE_HOME", ".kimi-code");
  const pi = root(env, home, "PI_CODING_AGENT_DIR", join(".pi", "agent"));
  const qwen = root(env, home, "QWEN_HOME", ".qwen");
  const jcode = root(env, home, "JCODE_HOME", ".jcode");
  const orca = comparablePath(env.ORCA_USER_DATA_PATH?.trim() || join(home, "Library", "Application Support", "orca"));
  const managedProfile = (hostRoot: string, profiles: string): boolean => {
    const parts = relative(orca, comparablePath(hostRoot)).split(sep);
    return redirectManagedProfiles && parts.length === 3 && parts[0] === profiles && !!parts[1] && parts[2] === "home";
  };
  const claudeManaged = managedProfile(claude, "claude-profiles");
  const claudeConfig = env.CLAUDE_CONFIG_DIR?.trim() && !claudeManaged
    ? join(claude, ".claude.json") : join(home, ".claude.json");
  const claudeSkills = claudeManaged ? join(home, ".claude", "skills") : join(claude, "skills");
  const codexProfile = relative(orca, comparablePath(codex));
  const codexManaged = managedProfile(codex, "codex-accounts")
    || (redirectManagedProfiles && codexProfile === join("codex-runtime-home", "home"));
  const codexSource = codexManaged ? join(home, ".codex") : codex;
  return {
    claude: { config: claudeConfig, format: "json", key: "mcpServers", skills: claudeSkills },
    codex: { config: join(codexSource, "config.toml"), format: "toml", key: "mcp_servers", skills: join(codexSource, "skills") },
    kimi: { config: join(kimi, "mcp.json"), format: "json", key: "mcpServers", skills: join(kimi, "skills") },
    pi: { config: join(pi, "mcp.json"), format: "json", key: "mcpServers", skills: join(pi, "skills"),
      note: "pi reads this server from its agent directory; confirm pi's skill directory before relying on the installed skill." },
    qwen: { config: join(qwen, "settings.json"), format: "json", key: "mcpServers", skills: join(qwen, "skills") },
    jcode: { config: join(jcode, "mcp.json"), format: "json", key: "servers", skills: join(jcode, "skills"),
      note: "jcode keys its servers under `servers`, which is the sibling family's reading of its mcp.json." },
    // Antigravity is workspace-scoped: its config lives beside the reviewed repository, not in the home directory.
    agy: { config: join(cwd, ".agents", "mcp_config.json"), format: "json", key: "mcpServers", skills: join(cwd, ".agents", "skills"),
      note: "agy's config is workspace-scoped, so this registration applies to this repository only." },
  };
}

/** The host resolves the installed launcher on PATH on each start. */
function launch(): { command: string; args: string[] } {
  return { command: SERVER, args: ["mcp"] };
}

interface ReceiptFile { name: string; sha: string }

interface Receipt {
  v: 2;
  host: string;
  /** The config file as it was, and as this install left it: undo restores only a file still holding `after`. */
  config: { path: string; before: string | null; after: string };
  /** The skill directory the install wrote, its files and their hashes, so undo takes back only what it installed. */
  skill: { dir: string; files: ReceiptFile[] };
  /** Every directory the install created, outermost first, so `--undo` can remove exactly them. */
  created: string[];
}

const sha256 = (bytes: string | Buffer): string => createHash("sha256").update(bytes).digest("hex");
const digest = (value: string): string => sha256(value).slice(0, 16);

/**
 * One receipt per host and config file. The config path is in the key because a workspace-scoped host registers into
 * the workspace: two repositories are two registrations, and one receipt for both would undo only the last one.
 */
const receiptPath = (host: string, config: string): string => join(reviewHome(), "setup", `${host}-${digest(resolve(config))}.json`);

/**
 * Run one filesystem step, turning an errno failure into a refusal that names the path and the next step. Node's own
 * message carries the operation and path, and a raw `EACCES` escaping as an internal error names neither.
 */
function attempt<T>(action: () => T, path: string, doing: string): T {
  try {
    return action();
  } catch (error) {
    if (error instanceof Refusal) throw error;
    const code = typeof error === "object" && error !== null && "code" in error ? String((error as { code?: unknown }).code) : "unknown error";
    throw new Refusal(`cannot ${doing} ${path} (${code})`,
      `check that path's permissions and that its parent is a directory, then run arev setup again`);
  }
}

/**
 * Parse a receipt that has already been read. A parse failure is the receipt's content, not its access, so it gets
 * its own refusal, and that refusal names only the path: the parser's message quotes the text, and a receipt can hold
 * a host's whole configuration.
 */
function parseReceipt<T>(text: string, path: string): T {
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new Refusal(`the arev setup receipt at ${path} is not valid JSON`,
      "restore an intact copy of the receipt, or inspect and remove the registration by hand and then remove the receipt");
  }
}

/** Read the entry receipt using the same path identity as agent-hosts. */
function assertSuiteOwnership(host: SetupHostName, config: string, env: NodeJS.ProcessEnv): void {
  const home = resolve(env.HOME?.trim() || homedir());
  const suite = env.AGENT_SUITE_HOME?.trim();
  const hub = env.AGENTHUB_HOME?.trim();
  const root = suite || join(hub || join(home, ".agenthub"), "suite");
  if (!isAbsolute(root)) {
    throw new Refusal("the suite receipt directory is relative",
      `unset ${suite ? "AGENT_SUITE_HOME" : "AGENTHUB_HOME"} or set it to an absolute path`);
  }
  const file = comparablePath(config);
  const key = sha256(JSON.stringify([file, SERVER]));
  const path = join(comparablePath(root), "receipts", `entry-${key}.json`);
  const text = attempt(() => {
    try { return readFileSync(path, "utf8"); }
    catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return null;
      throw error;
    }
  }, path, "read the suite receipt at");
  if (text === null) return;
  let receipt;
  try {
    receipt = JSON.parse(text);
  } catch {
    throw new Refusal(`the suite receipt at ${path} is not valid JSON`, "run asuite sync");
  }
  if (receipt?.version !== 1 || receipt.host !== host || receipt.file !== file || receipt.name !== SERVER) {
    throw new Refusal(`the suite receipt at ${path} does not match the entry`, "run asuite sync");
  }
  if (receipt.owner === "asuite") {
    throw new Refusal(`${config}: suite-managed entry`, "run asuite sync");
  }
}

/** One line per change `--apply` would make, plus what it cannot promise. */
export function setupPreview(host: SetupHostName, hosts: Record<SetupHostName, SetupHost>): string[] {
  const target = hosts[host], { command, args } = launch();
  const lines = [
    `${host}: register \`${SERVER}\` in ${target.config} (${target.format} key \`${target.key}\`)`,
    `${host}: command ${command} ${args.join(" ")}`,
    `${host}: install the ${SKILL} skill in ${target.skills}`,
  ];
  if (target.note) lines.push(`${host}: ${target.note}`);
  return lines;
}

/** Set one server entry, refusing a file that is not the plain object the host expects. */
function withServer(text: string | null, host: SetupHost): string {
  const { command, args } = launch();
  if (host.format === "toml") {
    const block = `[${host.key}.${SERVER}]\ncommand = ${JSON.stringify(command)}\nargs = [${args.map(arg => JSON.stringify(arg)).join(", ")}]\n`;
    const current = text ?? "";
    if (current.includes(`[${host.key}.${SERVER}]`)) {
      throw new Refusal(`${host.config} already has an [${host.key}.${SERVER}] entry`, "remove that section and run arev setup again, or edit it by hand");
    }
    return `${current}${current === "" || current.endsWith("\n") ? "" : "\n"}\n${block}`;
  }
  let document: Record<string, unknown> = {};
  if (text !== null && text.trim() !== "") {
    let parsed: unknown;
    try {
      parsed = JSON.parse(text);
    } catch {
      throw new Refusal(`${host.config} is not valid JSON`, "fix that file and run arev setup again; this command never rewrites a file it cannot read");
    }
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Refusal(`${host.config} does not hold a JSON object`, "fix that file and run arev setup again");
    }
    document = parsed as Record<string, unknown>;
  }
  const servers = document[host.key];
  if (servers !== undefined && (!servers || typeof servers !== "object" || Array.isArray(servers))) {
    throw new Refusal(`${host.config} has a non-object \`${host.key}\``, "fix that file and run arev setup again");
  }
  // An `arev` entry with no receipt behind it was not written here: adopting it would let a later `--undo` delete or
  // restore bytes this command never owned.
  if (servers !== undefined && Object.hasOwn(servers as Record<string, unknown>, SERVER)) {
    throw new Refusal(`${host.config} already has an \`${SERVER}\` entry that arev setup did not write`,
      `remove that entry and run arev setup again, or keep it and register arev by hand`);
  }
  const next = { ...(servers as Record<string, unknown> | undefined), [SERVER]: { command, args } };
  return `${JSON.stringify({ ...document, [host.key]: next }, null, 2)}\n`;
}

const readOrNull = (path: string): string | null => (existsSync(path) ? readFileSync(path, "utf8") : null);
const fileSha = (path: string): string | undefined => {
  try {
    return sha256(readFileSync(path));
  } catch {
    return undefined;
  }
};

/** Every directory between the nearest existing ancestor and `path` that does not exist yet, outermost first. */
function missingDirectories(path: string): string[] {
  const missing: string[] = [];
  for (let dir = path; dirname(dir) !== dir; dir = dirname(dir)) {
    if (existsSync(dir)) break;
    missing.unshift(dir);
  }
  return missing;
}

/**
 * Take back exactly this invocation's writes. Returns the paths it could not restore or remove, so the refusal names
 * what a person has to clean up: a rollback that fails silently is worse than the failure it answers.
 */
function rollback(target: SetupHost, before: string | null, installed: readonly string[], created: readonly string[]): string[] {
  const left: string[] = [];
  try {
    if (before === null) {
      if (existsSync(target.config)) unlinkSync(target.config);
    } else {
      writeFileSync(target.config, before);
    }
  } catch {
    left.push(target.config);
  }
  for (const path of installed) {
    try {
      unlinkSync(path);
    } catch {
      if (existsSync(path)) left.push(path);
    }
  }
  for (const dir of [...created].reverse()) {
    try { rmdirSync(dir); } catch { /* A directory that still holds other files stays. */ }
  }
  return left;
}

/**
 * `dev` and `ino` are decimal strings read from a bigint stat: an inode above 2^53 - 1 rounds as a number, and two
 * different inodes could then look the same to the check that decides what `--undo` and rollback remove. Bun returns
 * bigint stat values as signed 64-bit integers, so a value of 2^63 or more is negative: still exact and distinct, and
 * stored and compared in that same signed form.
 */
interface ConsolePath { path: string; dev: string; ino: string }
type ConsoleReceipt = Pick<Receipt, "v" | "host" | "config"> & { created: ConsolePath[] };

const consolePath = (path: string, { dev, ino }: { dev: bigint; ino: bigint }): ConsolePath => ({ path, dev: String(dev), ino: String(ino) });
const DECIMAL = /^(?:0|-?[1-9][0-9]*)$/;
const sameConsolePath = ({ path, dev, ino }: ConsolePath): boolean => {
  const entry = consoleEntry(path, true);
  return entry !== undefined && String(entry.dev) === dev && String(entry.ino) === ino;
};

function removeConsoleDirectories(created: ConsolePath[]): void {
  for (const dir of [...created].reverse()) {
    try {
      if (sameConsolePath(dir)) rmdirSync(dir.path);
    } catch { /* A nonempty or inaccessible directory stays. */ }
  }
}

const TARGET_NAMES = [...HOST_NAMES, "console"] as const;

function consoleEntry(path: string): Stats | undefined;
function consoleEntry(path: string, bigint: true): BigIntStats | undefined;
function consoleEntry(path: string, bigint = false): Stats | BigIntStats | undefined {
  return attempt(() => {
    try { return bigint ? lstatSync(path, { bigint: true }) : lstatSync(path); }
    catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
      throw error;
    }
  }, path, "inspect");
}

function consoleDirectory(path: string, secure = false): void {
  const entry = consoleEntry(path);
  if (!entry) return;
  if (!entry.isDirectory()) {
    throw new Refusal(`${path} must be a real directory, not a symlink or another file type`,
      "replace the path with a real directory, or point AGENTHUB_HOME to a home with a real directory there");
  }
  if (secure && (entry.mode & 0o022) !== 0) {
    const quoted = "'" + path.replaceAll("'", "'\"'\"'") + "'";
    throw new Refusal(`${path} is group- or world-writable`, `run chmod 700 ${quoted}, then retry arev setup console`);
  }
  if (secure && typeof process.getuid === "function" && entry.uid !== process.getuid()) {
    throw new Refusal(`${path} is owned by another user`, "point AGENTHUB_HOME to a home whose console plugin directory belongs to the current user, then retry");
  }
}

function setupConsole(mode: "preview" | "apply" | "undo"): number {
  const home = reviewHome();
  const consoleDir = join(home, "console"), plugins = join(consoleDir, "plugins");
  const manifest = join(plugins, "arev.json"), receipt = receiptPath("console", manifest);
  if (mode === "preview") {
    console.log(`console: register the hash-pinned review plugin in ${manifest}`);
    console.log(`console: store an undo receipt in ${receipt}`);
    console.log("Preview only. Run arev setup console --apply to write these changes.");
    return EXIT.ok;
  }

  const setupDir = dirname(receipt);
  consoleDirectory(consoleDir);
  consoleDirectory(plugins, true);
  consoleDirectory(setupDir);

  const removable = new Set<string>();
  for (const leaf of [plugins, setupDir]) {
    for (let dir = leaf; dirname(dir) !== dir; dir = dirname(dir)) removable.add(dir);
  }
  const manifestEntry = consoleEntry(manifest), receiptEntry = consoleEntry(receipt);
  if (mode === "undo") {
    if (!receiptEntry?.isFile()) {
      throw new Refusal(`there is no regular arev setup receipt at ${receipt}`,
        "run arev setup console --apply first, or manage the manifest by hand");
    }
    const saved = parseReceipt<ConsoleReceipt>(attempt(() => readFileSync(receipt, "utf8"), receipt, "read the receipt in"), receipt);
    if (saved?.v !== 2 || saved.host !== "console" || saved.config?.path !== manifest || saved.config.before !== null ||
        typeof saved.config.after !== "string" || !Array.isArray(saved.created) || saved.created.some(dir =>
          !dir || !removable.has(dir.path) || typeof dir.dev !== "string" || !DECIMAL.test(dir.dev) ||
          typeof dir.ino !== "string" || !DECIMAL.test(dir.ino))) {
      throw new Refusal(`the arev setup receipt at ${receipt} does not match this registration`,
        "inspect the receipt and manifest before removing the registration by hand");
    }
    if (manifestEntry && (!manifestEntry.isFile() || (manifestEntry.mode & 0o022) !== 0 ||
        !attempt(() => readFileSync(manifest).equals(Buffer.from(saved.config.after)), manifest, "read"))) {
      throw new Refusal(`${manifest} changed since arev setup wrote it`,
        "restore arev's original manifest and permissions, or remove the changed manifest by hand");
    }
    if (manifestEntry) attempt(() => unlinkSync(manifest), manifest, "remove");
    attempt(() => unlinkSync(receipt), receipt, "remove the receipt at");
    removeConsoleDirectories(saved.created);
    console.log(`arev setup console: undone; removed the registration at ${manifest}`);
    return EXIT.ok;
  }

  if (manifestEntry || receiptEntry) {
    throw new Refusal(`${manifestEntry ? manifest : receipt} already exists, and arev setup will not overwrite it`,
      receiptEntry ? "to register a new version after an upgrade, run arev setup console --undo and then arev setup console --apply; otherwise inspect the existing receipt"
        : "move the existing manifest aside or keep managing it by hand");
  }
  const source = join(import.meta.dir, "ui", "plugin.ts");
  const module = attempt(() => realpathSync(source), source, "resolve the installed plugin at");
  const sha = attempt(() => sha256(readFileSync(module)), module, "hash the installed plugin at");
  const after = `${JSON.stringify({ api: 1, tool: SERVER, module, sha256: sha }, null, 2)}\n`;
  const created: ConsolePath[] = [], written: ConsolePath[] = [];
  const writeExclusive = (path: string, bytes: string) => attempt(() => {
    const fd = openSync(path, "wx", 0o600);
    try {
      written.push(consolePath(path, fstatSync(fd, { bigint: true })));
      writeFileSync(fd, bytes);
    } finally { closeSync(fd); }
  }, path, "write");
  try {
    for (const dir of new Set([...missingDirectories(plugins), ...missingDirectories(setupDir)])) {
      attempt(() => {
        mkdirSync(dir, { mode: 0o700 });
        created.push(consolePath(dir, lstatSync(dir, { bigint: true })));
      }, dir, "create");
    }
    writeExclusive(manifest, after);
    const saved: ConsoleReceipt = { v: 2, host: "console", config: { path: manifest, before: null, after }, created };
    writeExclusive(receipt, `${JSON.stringify(saved, null, 2)}\n`);
  } catch (error) {
    const left: string[] = [];
    for (const entry of written.reverse()) {
      try { if (sameConsolePath(entry)) unlinkSync(entry.path); }
      catch (cause) { if ((cause as NodeJS.ErrnoException).code !== "ENOENT") left.push(entry.path); }
    }
    removeConsoleDirectories(created);
    if (left.length > 0) {
      throw new Refusal(`arev setup did not finish, and could not take back ${left.join(", ")}`,
        "inspect those paths before running arev setup console again");
    }
    throw error;
  }
  console.log(`arev setup console: applied; ${manifest} registers the review plugin`);
  console.log("Run arev setup console --undo to remove the registration.");
  return EXIT.ok;
}

export function setupCommand(cwd: string, args: readonly string[]): number {
  const host = args.find(argument => !argument.startsWith("-"));
  const flags = args.filter(argument => argument.startsWith("-"));
  const unknown = flags.filter(flag => flag !== "--apply" && flag !== "--undo");
  try {
    if (unknown.length || flags.length !== new Set(flags).size || (flags.includes("--apply") && flags.includes("--undo"))) {
      throw new Refusal("setup takes a target and at most one of --apply or --undo", "run arev setup claude|codex|kimi|pi|qwen|jcode|agy|console [--apply|--undo]");
    }
    if (host === undefined) {
      throw new Refusal(`setup needs a target: ${TARGET_NAMES.join(", ")}`, "run arev setup <host|console> to preview, then add --apply");
    }
    if (host === "console") return setupConsole(flags.includes("--undo") ? "undo" : flags.includes("--apply") ? "apply" : "preview");
    if (!HOST_NAMES.includes(host as SetupHostName)) {
      throw new Refusal(`setup does not know a target named ${host}`, `pass one of ${TARGET_NAMES.join(", ")}`);
    }
    const env = reviewEnv();
    const name = host as SetupHostName, hosts = setupHosts(cwd, env), target = hosts[name];
    let receipt = receiptPath(name, target.config);

    if (flags.includes("--undo")) {
      let stored = readOrNull(receipt);
      if (stored === null) {
        const legacy = receiptPath(name, setupHosts(cwd, env, false)[name].config);
        if (legacy !== receipt) {
          receipt = legacy;
          stored = readOrNull(legacy);
        }
      }
      if (stored === null) {
        throw new Refusal(`there is no arev setup receipt for ${name} at ${target.config}`,
          `run arev setup ${name} --apply first, or edit ${target.config} by hand`);
      }
      const saved = parseReceipt<Receipt>(stored, receipt);
      assertSuiteOwnership(name, saved.config.path, env);
      const current = readOrNull(saved.config.path);
      // Undo puts `before` back only over the bytes this install wrote: anything else is somebody's later work.
      if (current !== saved.config.after && current !== saved.config.before) {
        throw new Refusal(`${saved.config.path} changed since arev setup wrote it, so undo would discard those changes`,
          `put arev's own version back first, or remove the ${SERVER} entry by hand, then run arev setup ${name} --undo`);
      }
      for (const file of saved.skill.files) {
        const path = join(saved.skill.dir, file.name), sha = fileSha(path);
        if (sha !== undefined && sha !== file.sha) {
          throw new Refusal(`${path} changed since arev setup installed it, so undo would discard those changes`,
            `put the installed skill back first, or delete ${saved.skill.dir} by hand, then run arev setup ${name} --undo`);
        }
      }
      if (current === saved.config.after) {
        if (saved.config.before === null) attempt(() => unlinkSync(saved.config.path), saved.config.path, "remove");
        else attempt(() => writeFileSync(saved.config.path, saved.config.before ?? ""), saved.config.path, "restore");
      }
      for (const file of saved.skill.files) {
        const path = join(saved.skill.dir, file.name);
        attempt(() => {
          try { unlinkSync(path); }
          catch (error) {
            if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
          }
        }, path, "remove the installed skill file");
      }
      for (const dir of [...saved.created].reverse()) {
        try { rmdirSync(dir); } catch { /* A directory that gained other files is left alone. */ }
      }
      attempt(() => unlinkSync(receipt), receipt, "remove the arev setup receipt in");
      console.log(`arev setup ${name}: undone; ${saved.config.path} has its earlier bytes back`);
      return EXIT.ok;
    }

    assertSuiteOwnership(name, target.config, env);
    const lines = setupPreview(name, hosts);
    if (!flags.includes("--apply")) {
      for (const line of lines) console.log(line);
      console.log(`Preview only. Run arev setup ${name} --apply to write these changes.`);
      return EXIT.ok;
    }

    const before = readOrNull(target.config);
    // A receipt already here means an earlier apply. Re-applying would record the applied bytes as the original, and the
    // later undo would restore the registration instead of removing it.
    const existing = readOrNull(receipt);
    if (existing !== null) {
      const applied = parseReceipt<Receipt>(existing, receipt);
      if (readOrNull(target.config) === applied.config.after) {
        throw new Refusal(`${target.config} already registers ${SERVER} through arev setup`,
          `run arev setup ${name} --undo to take it back out, or edit the entry by hand`);
      }
      throw new Refusal(`${target.config} changed since arev setup wrote it, so arev will not register over those changes`,
        `edit the ${SERVER} entry in ${target.config} by hand, or put arev's own version back and run arev setup ${name} --undo`);
    }
    const after = withServer(before, target);
    // Everything that can refuse is decided before the first byte: a destination collision discovered halfway would
    // already have replaced somebody's file, and the undo that followed would delete it.
    const receiptDirectory = dirname(receipt);
    if (existsSync(receiptDirectory) && !statSync(receiptDirectory).isDirectory()) {
      throw new Refusal(`${receiptDirectory} is not a directory, so no receipt can be written there`,
        `move that file out of the way and run arev setup ${name} --apply again`);
    }
    const skillSource = join(dirname(import.meta.dir), "skills", SKILL);
    if (!existsSync(skillSource)) {
      throw new Refusal(`the ${SKILL} skill is missing from this install`, "reinstall the package so skills/arev-review ships with it");
    }
    const names = attempt(() => readdirSync(skillSource), skillSource, "read the skill directory in");
    const skillTarget = join(target.skills, SKILL);
    const clash = names.map(file => join(skillTarget, file)).find(path => existsSync(path));
    if (clash !== undefined) {
      throw new Refusal(`${clash} already exists, and arev setup never overwrites a file it did not write`,
        `move ${skillTarget} out of the way or delete it, then run arev setup ${name} --apply again`);
    }

    const created = [...missingDirectories(dirname(target.config)), ...missingDirectories(skillTarget)];
    // The skill hashes describe the bytes being installed, so the receipt is complete before the first write.
    const files = names.map(file => ({
      name: file,
      sha: attempt(() => sha256(readFileSync(join(skillSource, file))), join(skillSource, file), "read"),
    }));
    const saved: Receipt = { v: 2, host: name, config: { path: target.config, before, after },
      skill: { dir: skillTarget, files }, created };
    const installed: string[] = [];
    assertSuiteOwnership(name, target.config, env);
    try {
      attempt(() => {
        mkdirSync(dirname(target.config), { recursive: true });
        writeFileSync(target.config, after);
      }, target.config, "write");
      attempt(() => mkdirSync(skillTarget, { recursive: true }), skillTarget, "create");
      for (const file of names) {
        const path = join(skillTarget, file);
        attempt(() => copyFileSync(join(skillSource, file), path), path, "write");
        installed.push(path);
      }
      // The receipt is this invocation's only record, so it is written inside the rollback: a failure here takes the
      // registration back rather than leaving a registered host with nothing to undo.
      attempt(() => {
        mkdirSync(receiptDirectory, { recursive: true });
        writeFileSync(receipt, `${JSON.stringify(saved, null, 2)}\n`, { mode: 0o600 });
      }, receipt, "write the arev setup receipt to");
    } catch (error) {
      const left = rollback(target, before, installed, created);
      if (left.length > 0) {
        throw new Refusal(`arev setup did not finish, and could not take back ${left.join(", ")}`,
          `remove those paths by hand, then run arev setup ${name} --apply again`);
      }
      throw error;
    }

    console.log(`arev setup ${name}: applied; ${target.config} registers \`${SERVER}\`, skill in ${skillTarget}`);
    console.log(`arev setup ${name} --undo restores ${target.config} as it was`);
    return EXIT.ok;
  } catch (error) {
    if (error instanceof Refusal) {
      console.error(`arev: ${error.message}`);
      console.error(`next: ${error.next}`);
      return EXIT.fail;
    }
    throw error;
  }
}
