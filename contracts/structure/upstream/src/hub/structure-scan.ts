import { lstatSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { hubGitEnv, hubGitSync } from "./git.ts";
import type { StructureBaseline, StructureFile, StructureRules } from "./structure-budget.ts";

const typescript = new Bun.Transpiler({ loader: "ts" });
const jsx = new Bun.Transpiler({ loader: "tsx" });

// Bun's printer removes types and puts top-level declarations at column zero.
// The parser supplies the module's exported names without evaluating any initializer.
function structureNames(source: string, path: string): Pick<StructureFile, "declared" | "exported"> {
  const transpiler = /[jt]sx$/.test(path) ? jsx : typescript;
  const printed = transpiler.transformSync(source);
  const declared = new Set<string>(), exported = new Set<string>();
  const publicNames = new Set(transpiler.scan(printed).exports);
  const declaration = /^(export (?:default )?)?(?:(?:async )?function\s*\*?\s*|class\s+)([\p{ID_Start}_$][\p{ID_Continue}$]*)/u;
  const callable = /^(export )?const ([\p{ID_Start}_$][\p{ID_Continue}$]*) = (?:async )?(?:function(?:\s|\*|\()|[\p{ID_Start}_$][\p{ID_Continue}$]* =>|\([^;\n]*\) =>)/u;
  for (const line of printed.split("\n")) {
    const match = declaration.exec(line) ?? callable.exec(line);
    if (!match) continue;
    const [, prefix, name] = match;
    declared.add(name!);
    if (prefix && publicNames.has(name!)) exported.add(name!);
  }
  for (const line of printed.split("\n")) {
    if (!/^export \{[^}]*\};$/.test(line)) continue;
    for (const binding of line.slice("export {".length, -2).split(",")) {
      const [local, alias = local] = binding.trim().split(" as ");
      if (local && alias && declared.has(local) && publicNames.has(alias)) exported.add(alias);
    }
  }
  return { declared: [...declared], exported: [...exported] };
}

function scanSource(path: string, buffer: Buffer, sharedScopes: ReadonlySet<string>): StructureFile {
  const source = buffer.toString("utf8");
  const lines = source ? source.split(/\r\n|\r|\n/).length - Number(/[\r\n]$/.test(source)) : 0;
  let names: Pick<StructureFile, "declared" | "exported"> = { declared: [], exported: [] };
  if (sharedScopes.has(path.split("/")[0]!) && /\.[cm]?[jt]sx?$/.test(path) && !/\.d\.[cm]?ts$/.test(path)) {
    try { names = structureNames(source, path); }
    catch (error) { throw new Error(`Could not scan ${path}: ${error instanceof Error ? error.message : String(error)}`); }
  }
  return { path, bytes: buffer.byteLength, lines, ...names };
}

export function scanStructure(root: string, rules: StructureRules): StructureFile[] {
  const sharedScopes = new Set(rules.shared.map(pattern => pattern.split("/")[0]!));
  const scopes = [...new Set([...rules.roots, ...sharedScopes])];
  const files = new Map<string, StructureFile>();

  function visit(path: string, walk: boolean): void {
    const fullPath = join(root, path);
    const stat = lstatSync(fullPath, { throwIfNoEntry: false });
    if (!stat || stat.isSymbolicLink() || path === rules.baseline + ".lock") return;
    if (stat.isDirectory()) {
      if (walk) for (const entry of readdirSync(fullPath).sort()) visit(`${path}/${entry}`, true);
      return;
    }
    if (!stat.isFile() || files.has(path) || path === rules.baseline) return;
    const buffer = readFileSync(fullPath);
    files.set(path, scanSource(path, buffer, sharedScopes));
  }

  const directories = new Map<string, boolean>();
  function safeParents(path: string): boolean {
    const parts = path.split("/");
    for (const [index] of parts.slice(0, -1).entries()) {
      const dir = parts.slice(0, index + 1).join("/");
      let safe = directories.get(dir);
      if (safe === undefined) {
        safe = lstatSync(join(root, dir), { throwIfNoEntry: false })?.isDirectory() === true;
        directories.set(dir, safe);
      }
      if (!safe) return false;
    }
    return true;
  }

  const tracked = hubGitSync(["--literal-pathspecs", "ls-files", "-z", "--cached", "--", ...scopes], {
    cwd: root, encoding: "utf8", env: hubGitEnv({ ...process.env, LC_ALL: "C" }, { readOnlyDiagnostic: true }),
  });
  if (tracked.status === 0) {
    for (const path of tracked.stdout.split("\0")) if (path && safeParents(path)) visit(path, false);
  } else if (tracked.status === 128 && tracked.stderr.includes("not a git repository")) {
    for (const scope of scopes.sort()) if (safeParents(scope)) visit(scope, true);
  } else {
    throw new Error("Could not list tracked structure files. Check Git and the worktree index, then rerun ahub structure check.");
  }
  return [...files.values()].sort((a, b) => a.path.localeCompare(b.path));
}

export function readStructureBaseline(path: string): StructureBaseline | undefined {
  const stat = lstatSync(path, { throwIfNoEntry: false });
  if (!stat) return undefined;
  const invalid = new Error("Structure baseline must be a regular JSON file with sizes and sharedNames. Restore a valid baseline from version control.");
  if (!stat.isFile() || stat.nlink !== 1) throw invalid;
  return parseStructureBaseline(readFileSync(path, "utf8"));
}

export function parseStructureBaseline(source: string): StructureBaseline {
  const invalid = new Error("Structure baseline must be a regular JSON file with sizes and sharedNames. Restore a valid baseline from version control.");
  const validSize = (value: unknown): boolean => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
  const raw = JSON.parse(source) as StructureBaseline | null;
  if (!raw || !raw.sizes || typeof raw.sizes !== "object" || Array.isArray(raw.sizes) ||
      Object.values(raw.sizes).some(size => !size || !validSize(size.lines) || !validSize(size.bytes)) ||
      !Array.isArray(raw.sharedNames) || raw.sharedNames.some(key => {
        if (typeof key !== "string") return true;
        try {
          const pair: unknown = JSON.parse(key);
          return !Array.isArray(pair) || pair.length !== 2 || !pair.every(value => typeof value === "string");
        } catch { return true; }
      })) throw invalid;
  return raw;
}

/** Read scoped regular blobs from the exact commit, without using the checkout's files. */
export function scanStructureRevision(
  rules: StructureRules,
  tree: string,
  run: (args: string[], input?: string) => Buffer | undefined,
  visible: (path: string) => boolean,
): StructureFile[] | undefined {
  const sharedScopes = new Set(rules.shared.map(pattern => pattern.split("/")[0]!));
  const scopes = [...new Set([...rules.roots, ...sharedScopes])];
  const listed = run(["--literal-pathspecs", "ls-tree", "-r", "-z", tree, "--", ...scopes]);
  if (!listed) return undefined;
  const blobs = listed.toString("utf8").split("\0").flatMap(row => {
    const match = /^100(?:644|755) blob ([0-9a-f]+)\t([\s\S]+)$/.exec(row);
    const path = match?.[2];
    return path && path !== rules.baseline && visible(path) ? [{ oid: match[1]!, path }] : [];
  });
  if (!blobs.length) return [];
  const contents = run(["cat-file", "--batch"], blobs.map(blob => blob.oid).join("\n") + "\n");
  if (!contents) return undefined;
  const files: StructureFile[] = [];
  let offset: number = 0;
  for (const { oid, path } of blobs) {
    const newline: number = contents.indexOf(10, offset);
    if (newline < 0) return undefined;
    const header: string[] = contents.toString("ascii", offset, newline).split(" ");
    const [actual, kind, size] = header;
    const length: number = Number(size);
    const end: number = newline + 1 + length;
    if (actual !== oid || kind !== "blob" || !Number.isSafeInteger(length) || length < 0 || end >= contents.length || contents[end] !== 10) return undefined;
    files.push(scanSource(path, contents.subarray(newline + 1, end), sharedScopes));
    offset = end + 1;
  }
  return offset === contents.length ? files : undefined;
}
