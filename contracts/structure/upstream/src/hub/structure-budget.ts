import { posix } from "node:path";

export interface StructureRules {
  roots: readonly string[];
  maxLines: number;
  maxBytes: number;
  shared: readonly string[];
  baseline: string;
  grow: "warn" | "refuse";
}

interface FileSize {
  lines: number;
  bytes: number;
}

export interface StructureFile extends FileSize {
  path: string;
  declared: readonly string[];
  exported: readonly string[];
}

export interface StructureBaseline {
  sizes: Record<string, FileSize>;
  sharedNames: string[];
}

interface Finding {
  kind: "size" | "growth" | "shared-name";
  path: string;
  detail: string;
  next: string;
}

const splitModule = "Put the new code in its own module and wire it here.";
const trimBaseline = "Run ahub structure baseline --write and commit the smaller baseline.";
const within = (file: string, root: string): boolean => file === root || file.startsWith(root + "/");
const over = (file: FileSize, ceiling: FileSize): boolean => file.lines > ceiling.lines || file.bytes > ceiling.bytes;
const limitOf = (rules: StructureRules): FileSize => ({ lines: rules.maxLines, bytes: rules.maxBytes });

function sharedRedeclarations(rules: StructureRules, files: readonly StructureFile[]): Map<string, Finding> {
  const owners = new Map<string, Map<string, string[]>>();
  for (const file of files) {
    if (!rules.shared.some(pattern => posix.matchesGlob(file.path, pattern))) continue;
    const scope = file.path.split("/")[0]!;
    const names = owners.get(scope) ?? new Map<string, string[]>();
    for (const name of file.exported) names.set(name, [...(names.get(name) ?? []), file.path]);
    owners.set(scope, names);
  }
  const result = new Map<string, Finding>();
  for (const file of files) {
    const names = owners.get(file.path.split("/")[0]!);
    if (!names) continue;
    for (const name of file.declared) {
      const sources = names.get(name);
      if (!sources || sources.includes(file.path)) continue;
      result.set(JSON.stringify([file.path, name]), {
        kind: "shared-name", path: file.path,
        detail: `${name} is already exported by ${sources.join(", ")}`,
        next: "Import the shared declaration or rename the local declaration.",
      });
    }
  }
  return result;
}

function oversizedFiles(rules: StructureRules, files: readonly StructureFile[]): StructureFile[] {
  const limit = limitOf(rules);
  return files.filter(file => rules.roots.some(root => within(file.path, root)) && over(file, limit));
}

export function checkStructureBudget(rules: StructureRules, baseline: StructureBaseline, files: readonly StructureFile[]): {
  findings: Finding[];
  warnings: Finding[];
} {
  const findings: Finding[] = [], warnings: Finding[] = [];
  const oversized = new Set<string>();
  for (const file of oversizedFiles(rules, files)) {
    oversized.add(file.path);
    const ceiling = Object.hasOwn(baseline.sizes, file.path) ? baseline.sizes[file.path] : undefined;
    const size = `${file.lines} lines, ${file.bytes} bytes`;
    if (!ceiling) {
      findings.push({ kind: "size", path: file.path, detail: `${size} exceeds the configured budget`, next: splitModule });
    } else if (over(file, ceiling)) {
      (rules.grow === "warn" ? warnings : findings).push({
        kind: "growth", path: file.path, detail: `${size} exceeds the baseline of ${ceiling.lines} lines, ${ceiling.bytes} bytes`, next: splitModule,
      });
    }
  }
  for (const path of Object.keys(baseline.sizes)) {
    if (!oversized.has(path)) findings.push({ kind: "size", path, detail: "Stale size baseline entry", next: trimBaseline });
  }
  const shared = sharedRedeclarations(rules, files);
  const known = new Set(baseline.sharedNames);
  for (const [key, finding] of shared) if (!known.has(key)) findings.push(finding);
  for (const key of known) {
    if (!shared.has(key)) findings.push({ kind: "shared-name", path: JSON.parse(key)[0], detail: "Stale shared-name baseline entry", next: trimBaseline });
  }
  return { findings, warnings };
}

export function updateStructureBaseline(rules: StructureRules, baseline: StructureBaseline | undefined, files: readonly StructureFile[]): StructureBaseline {
  const oversized = oversizedFiles(rules, files);
  const shared = sharedRedeclarations(rules, files);
  if (!baseline) return {
    sizes: Object.fromEntries(oversized.map(({ path, lines, bytes }) => [path, { lines, bytes }])),
    sharedNames: [...shared.keys()].sort(),
  };
  const sizes = Object.fromEntries(oversized.flatMap(file => {
    const before = Object.hasOwn(baseline.sizes, file.path) ? baseline.sizes[file.path] : undefined;
    return before ? [[file.path, { lines: Math.min(before.lines, file.lines), bytes: Math.min(before.bytes, file.bytes) }]] : [];
  }));
  return { sizes, sharedNames: baseline.sharedNames.filter(key => shared.has(key)) };
}

export function structureNotice(
  rules: StructureRules | undefined,
  baseline: StructureBaseline | undefined,
  sizes: readonly Pick<StructureFile, "path" | "lines" | "bytes">[],
  planPaths: readonly string[],
): string | undefined {
  if (!rules || !baseline) return undefined;
  const planned = new Set(planPaths);
  const limit = limitOf(rules);
  const lines = sizes.filter(file => planned.has(file.path) && Object.hasOwn(baseline.sizes, file.path)
    && rules.roots.some(root => within(file.path, root)) && over(file, limit))
    .map(file => `${file.path}: ${file.lines} lines, ${file.bytes} bytes against the budget of ${limit.lines} lines and ${limit.bytes} bytes. ${splitModule}`);
  if (!lines.length) return undefined;
  if (rules.shared.length) lines.push(`Search shared modules first: ${rules.shared.join(", ")}.`);
  return lines.join("\n");
}
