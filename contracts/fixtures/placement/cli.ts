import { lstat, open, unlink } from "node:fs/promises";
import { join, resolve } from "node:path";
import { appendFit, calibrate, loadFits, modelsReport, parseTargetAccuracy } from "./calibrate.ts";
import { COMMANDS, GLOBAL_FLAGS, GROUPS, type CommandSpec } from "./commands-table.ts";
import { adecHome, loadConfig, selectProvider } from "./config.ts";
import { OUTCOME_WORDS, parseMinMargin, parseQuestion, UsageError } from "./contract.ts";
import { decide } from "./decide.ts";
import { compareRows, evaluate, parseCompareOptions, parseEvalOptions, parseLabelRows, parsePredictionRecords, parsePredictRows, parseResultRows, parseRows, predict, score, type EvalReport, type PredictionRecord } from "./eval.ts";
import { loadGateFile, parseGateSince, shadowGate } from "./gate.ts";
import { readJsonBounded, readStdinBounded, readTextBounded } from "./io.ts";
import { listenMcp, manifest, serveMcp } from "./mcp.ts";
import { place } from "./place.ts";
import { loadPolicy } from "./policy.ts";
import { calibrateRouteOutcomes, evaluateRouteOutcomes, parseRouteOutcomeSet } from "./route-outcome.ts";
import { parseRouteRequest, route } from "./route.ts";
import {
  askReport, calibrateReport, compareReport, errorText, evalReport, helpCommand, helpOverview, labelledText, manifestReportText, modelsReportText, outputPolicy, placementText, predictText, setupReportText,
  providersReport, routeOutcomeCalibrationText, routeOutcomeEvalText, routeReportText, serveListening, shadowGateText, shadowReportText, usageErrorText, warningText, type OutputPolicy, type Terminal,
} from "./output.ts";
import { serve, VERSION } from "./serve.ts";
import { setup, type SetupTarget } from "./setup.ts";
import { exportShadow } from "./shadow-export.ts";
import { labelOutcome, placementReport, routeReport, shadowDir, shadowReport } from "./shadow.ts";

const QUESTION_BYTES = 64 * 1024, REQUEST_BYTES = 1024 * 1024, STATE_BYTES = 1024 * 1024, SET_BYTES = 64 * 1024 * 1024;
export const EXIT = { ok: 0, error: 1, usage: 2, abstained: 3 } as const;

/** `terminal` says which streams are TTYs (default: neither, as for pipes); color, markers and width are resolved from it and env. */
export interface Io { out: (s: string) => void; err: (s: string) => void; env: Record<string, string | undefined>; terminal?: Terminal }
const defaultIo: Io = { out: s => console.log(s), err: s => console.error(s), env: process.env,
  terminal: { out: !!process.stdout.isTTY, err: !!process.stderr.isTTY, ...(process.stdout.columns ? { columns: process.stdout.columns } : {}) } };

/** A usage error about one command: printed with that command's usage and a pointer to its help. */
export class CommandUsageError extends UsageError {
  constructor(message: string, readonly spec: CommandSpec | undefined) { super(message); }
}

const COLOR_VALUES = ["auto", "always", "never"];

interface Parsed { spec: CommandSpec; positional: string[]; values: Record<string, string>; flags: Set<string> }
export type Invocation = { color: string | undefined } & ({ kind: "run"; parsed: Parsed } | { kind: "help"; spec: CommandSpec | undefined; exit: 0 | 2 });

/** `--color` and `--help`/`-h` are global options: accepted before the command or in any option position, never as another option's value. */
export function parseArgs(argv: string[]): Invocation {
  let color: string | undefined, i = 0;
  const takeColor = (a: string, next: () => string | undefined, spec?: CommandSpec): boolean => {
    let v: string | undefined;
    if (a.startsWith("--color=")) v = a.slice("--color=".length);
    else if (a === "--color") { v = next(); if (v === undefined) throw new CommandUsageError("--color needs a value: auto, always or never", spec); }
    else return false;
    if (color !== undefined) throw new CommandUsageError("--color given twice", spec);
    if (!COLOR_VALUES.includes(v)) throw new CommandUsageError("--color: give auto, always or never", spec);
    color = v;
    return true;
  };
  while (i < argv.length && takeColor(argv[i]!, () => argv[++i])) i++;
  const words = argv.slice(i);
  if (!words.length) return { color, kind: "help", spec: undefined, exit: 2 };
  if (words[0] === "help" || words[0] === "--help" || words[0] === "-h") {
    const rest: string[] = [];
    for (let j = 1; j < words.length; j++) if (!takeColor(words[j]!, () => words[++j])) rest.push(words[j]!);
    const topic = rest.join(" "), spec = COMMANDS.find(c => c.name === topic);
    if (topic && !spec) throw new CommandUsageError(`help: unknown command ${JSON.stringify(topic)}`, undefined);
    return { color, kind: "help", spec, exit: 0 };
  }
  const spec = [...COMMANDS].sort((a, b) => b.name.split(" ").length - a.name.split(" ").length)
    .find(c => c.name.split(" ").every((w, k) => words[k] === w));
  if (!spec) throw new CommandUsageError(`unknown command ${JSON.stringify(words.slice(0, 2).join(" "))}`, undefined);
  const rest = words.slice(spec.name.split(" ").length);
  const positional: string[] = [], values: Record<string, string> = {}, flags = new Set<string>();
  let help = false;
  for (let k = 0; k < rest.length; k++) {
    const a = rest[k]!;
    if (a === "--help" || a === "-h") { help = true; continue; }
    if (takeColor(a, () => rest[++k], spec)) continue;
    if (!a.startsWith("--")) { positional.push(a); continue; }
    const kind = spec.options[a];
    if (!kind) throw new CommandUsageError(`${spec.name}: unknown option ${a}`, spec);
    if (kind === "flag") { flags.add(a); continue; }
    const v = rest[++k];
    if (v === undefined) throw new CommandUsageError(`${spec.name}: ${a} needs a value`, spec);
    if (a in values) throw new CommandUsageError(`${spec.name}: ${a} given twice`, spec);
    values[a] = v;
  }
  if (help) return { color, kind: "help", spec, exit: 0 };
  return { color, kind: "run", parsed: { spec, positional, values, flags } };
}

function need(p: Parsed, option: string): string {
  const v = p.values[option];
  if (v === undefined) throw new CommandUsageError(`${p.spec.name}: ${option} is required`, p.spec);
  return v;
}

function noPositional(p: Parsed, count = 0) {
  if (p.positional.length === count) return;
  const want = count === 0 ? "takes no arguments" : `takes ${count} arguments`;
  throw new CommandUsageError(`${p.spec.name}: ${want}, got ${p.positional.length}`, p.spec);
}

async function state(p: Parsed): Promise<string> {
  const inline = p.values["--state"], file = p.values["--state-file"];
  if ((inline === undefined) === (file === undefined)) throw new CommandUsageError("ask: give exactly one of --state <text>, --state-file <file> or --state -", COMMANDS.find(c => c.name === "ask"));
  if (file !== undefined) return readTextBounded(file, STATE_BYTES, "state file");
  return inline === "-" ? readStdinBounded(STATE_BYTES, "state") : inline!;
}

function parseJson(text: string, what: string): unknown {
  try { return JSON.parse(text); } catch { throw new UsageError(`${what}: not valid JSON`); }
}


async function refuseExisting(path: string, cmd: string): Promise<void> {
  let exists = false;
  try { await lstat(path); exists = true; }
  catch (e) {
    if ((e as NodeJS.ErrnoException).code !== "ENOENT") throw new UsageError(`${cmd}: cannot inspect rows-out path; check directory permissions and retry`);
  }
  if (exists) throw new UsageError(`${cmd}: rows-out path already exists; give a new file path`);
}

async function writeRows(path: string, rows: unknown[], cmd: string): Promise<void> {
  let handle;
  try { handle = await open(path, "wx", 0o600); }
  catch { throw new UsageError(`${cmd}: cannot create rows-out file; give a new writable file path (existing files are refused)`); }
  try {
    await handle.writeFile(rows.map(row => JSON.stringify(row) + "\n").join(""));
    await handle.close();
  } catch {
    await handle.close().catch(() => {});
    try { await unlink(path); }
    catch { throw new UsageError(`${cmd}: cannot remove incomplete rows-out file; remove the incomplete destination before retrying`); }
    throw new UsageError(`${cmd}: cannot write rows-out file; check free space and permissions, then retry`);
  }
}

/** The same calibrate command, for the copyable `--confirm` next step (values as given, shell-quoted when needed). */
function rerunCommand(p: Parsed): string {
  const q = (v: string) => (/^[A-Za-z0-9_./:@%+=,-]+$/.test(v) ? v : `'${v.replace(/'/g, `'\\''`)}'`);
  return ["adec", p.spec.name, ...Object.entries(p.values).flatMap(([k, v]) => [k, q(v)]), ...[...p.flags].filter(f => f !== "--confirm" && f !== "--json")].join(" ");
}

/** adec serve log lines on stderr: a refused reload in the warning format, other lines as they are. */
function serveLog(line: string, policy: OutputPolicy): string {
  const refused = /^adec serve: reload refused, keeping the previous set: (.*)$/.exec(line);
  return refused ? warningText("reload refused, keeping the previous set", refused[1]!, policy) : line;
}

async function run(p: Parsed, io: Io, policy: OutputPolicy): Promise<number> {
  const home = adecHome(io.env), asJson = p.flags.has("--json");
  // --json is never colored or wrapped; human reports are rendered by src/output.ts only when asked for.
  const show = (value: unknown, human: () => string) => io.out(asJson ? JSON.stringify(value, null, 2) : human());
  switch (p.spec.name) {
    case "ask": {
      noPositional(p);
      const question = parseQuestion(await readJsonBounded(need(p, "--question"), QUESTION_BYTES, "question file"));
      const minMargin = parseMinMargin(p.values["--min-margin"]);
      const provider = selectProvider(await loadConfig(home), p.values["--provider"]);
      const asked = p.values["--min-margin"] === undefined ? {} : { minMargin };
      const request = {
        question, state: await state(p), pii: p.flags.has("--pii"), ...asked,
        current: p.values["--current"], tags: p.values["--tags"]?.split(","),
      };
      const d = await decide(request, provider, { shadowDir: shadowDir(home), fits: await loadFits(home) }).catch((error: unknown) => {
        if (error instanceof UsageError && error.message.startsWith("request.current:"))
          throw new CommandUsageError(error.message.replace("request.current:", "--current:"), p.spec);
        if (error instanceof UsageError && error.message.startsWith("request: tags "))
          throw new CommandUsageError(error.message.replace("request: tags ", "--tags: "), p.spec);
        throw error;
      });
      show(d, () => askReport(d, { labels: [...question.options.map(o => o.id), ...OUTCOME_WORDS] }, policy));
      return d.abstain ? EXIT.abstained : EXIT.ok;
    }
    case "eval": {
      noPositional(p);
      const routePolicy = p.values["--policy"];
      if (routePolicy !== undefined) {
        const incompatible = ["--question", "--provider", "--rows-out", "--flip-question"].filter(flag => p.values[flag] !== undefined);
        if (incompatible.length) throw new UsageError(`eval: --policy cannot be combined with ${incompatible.join(", ")}`);
        const limit = p.values["--limit"] === undefined ? undefined : Number(p.values["--limit"]);
        const rows = parseRouteOutcomeSet(await readTextBounded(need(p, "--set"), SET_BYTES, "route-outcome set"));
        const result = evaluateRouteOutcomes(routePolicy, rows, { limit, minMargin: parseMinMargin(p.values["--min-margin"]) });
        show(result, () => routeOutcomeEvalText(result, policy));
        return EXIT.ok;
      }
      const question = parseQuestion(await readJsonBounded(need(p, "--question"), QUESTION_BYTES, "question file"));
      const rows = parseRows(await readTextBounded(need(p, "--set"), SET_BYTES, "set file"), question);
      const limitRaw = p.values["--limit"];
      const limit = limitRaw === undefined ? undefined : Number(limitRaw);
      if (limit !== undefined && (!Number.isInteger(limit) || limit < 1)) throw new UsageError("eval: --limit must be a positive integer");
      const provider = selectProvider(await loadConfig(home), p.values["--provider"]);
      const flipFile = p.values["--flip-question"], rowsOut = p.values["--rows-out"];
      const flipQuestion = flipFile === undefined ? undefined : parseQuestion(await readJsonBounded(flipFile, QUESTION_BYTES, "flip question file"));
      const options = parseEvalOptions({ minMargin: parseMinMargin(p.values["--min-margin"]), ...(limit === undefined ? {} : { limit }), perRow: rowsOut !== undefined, ...(flipQuestion ? { flipQuestion } : {}) }, question);
      if (rowsOut !== undefined) await refuseExisting(rowsOut, "eval");
      // Evaluation can fail after input validation (for example, while reading a key).
      // Do not create any output until it returns; wx still protects against a concurrent creator.
      const r = await evaluate(question, rows, provider, options);
      if (rowsOut !== undefined) await writeRows(rowsOut, r.rows!, "eval");
      // Per-row results belong to the requested file, not pooled command output.
      delete r.rows;
      show(r, () => evalReport(r, policy));
      return EXIT.ok;
    }
    case "eval compare": {
      noPositional(p, 2);
      const opts = parseCompareOptions({ seed: Number(need(p, "--seed")), ...(p.values["--resamples"] === undefined ? {} : { resamples: Number(p.values["--resamples"]) }) });
      const a = parseResultRows(await readTextBounded(p.positional[0]!, SET_BYTES, "eval results A"));
      const b = parseResultRows(await readTextBounded(p.positional[1]!, SET_BYTES, "eval results B"));
      const r = await compareRows(a, b, opts);
      show(r, () => compareReport(r, policy));
      return EXIT.ok;
    }
    case "predict": {
      noPositional(p);
      const question = parseQuestion(await readJsonBounded(need(p, "--question"), QUESTION_BYTES, "question file"));
      const rows = parsePredictRows(await readTextBounded(need(p, "--set"), SET_BYTES, "set file"));
      const rowsOut = need(p, "--rows-out");
      const provider = selectProvider(await loadConfig(home), p.values["--provider"]);
      const flipFile = p.values["--flip-question"];
      const flipQuestion = flipFile === undefined ? undefined : parseQuestion(await readJsonBounded(flipFile, QUESTION_BYTES, "flip question file"));
      parseEvalOptions(flipQuestion ? { flipQuestion } : {}, question);
      await refuseExisting(rowsOut, "predict");
      const records = await predict(question, rows, provider, flipQuestion ? { flipQuestion } : {});
      await writeRows(rowsOut, records, "predict");
      io.out(predictText(records.length, rowsOut, policy));
      return EXIT.ok;
    }
    case "score": {
      noPositional(p);
      const predictions = parsePredictionRecords(await readTextBounded(need(p, "--rows"), SET_BYTES, "prediction records"));
      const labels = parseLabelRows(await readTextBounded(need(p, "--labels"), SET_BYTES, "labels file"));
      const rowsOut = p.values["--rows-out"];
      if (rowsOut !== undefined) await refuseExisting(rowsOut, "score");
      const r = await score(predictions as PredictionRecord[], labels);
      if (rowsOut !== undefined) await writeRows(rowsOut, r.rows!, "score");
      delete r.rows;
      show(r, () => evalReport(r, policy));
      return EXIT.ok;
    }
    case "calibrate": {
      noPositional(p);
      const routePolicy = p.values["--policy"];
      if (routePolicy !== undefined) {
        if (p.values["--question"] !== undefined || p.values["--provider"] !== undefined || p.flags.has("--confirm"))
          throw new UsageError("calibrate: --policy cannot be combined with --question, --provider or --confirm");
        const rows = parseRouteOutcomeSet(await readTextBounded(need(p, "--set"), SET_BYTES, "route-outcome set"));
        const result = calibrateRouteOutcomes(routePolicy, rows, parseTargetAccuracy(p.values["--target-accuracy"]));
        show(result, () => routeOutcomeCalibrationText(result, policy));
        return EXIT.ok;
      }
      const question = parseQuestion(await readJsonBounded(need(p, "--question"), QUESTION_BYTES, "question file"));
      const rows = parseRows(await readTextBounded(need(p, "--set"), SET_BYTES, "set file"), question);
      const targetAccuracy = parseTargetAccuracy(p.values["--target-accuracy"]);
      const provider = selectProvider(await loadConfig(home), p.values["--provider"]);
      const fit = await calibrate(question, rows, provider, { targetAccuracy });
      const saved = p.flags.has("--confirm");
      if (saved) await appendFit(home, fit);
      show({ fit, saved }, () => calibrateReport({ fit, saved }, rerunCommand(p), policy));
      return EXIT.ok;
    }
    case "route placement": {
      noPositional(p);
      const file = need(p, "--request");
      const request = file === "-"
        ? parseJson(await readStdinBounded(REQUEST_BYTES, "placement request"), "placement request")
        : await readJsonBounded(file, REQUEST_BYTES, "placement request file");
      const result = await place(request, shadowDir(home));
      show(result, () => placementText(result, policy));
      return result.abstain ? EXIT.abstained : EXIT.ok;
    }
    case "route": {
      noPositional(p);
      const file = need(p, "--request");
      const request = parseRouteRequest(file === "-" ? parseJson(await readStdinBounded(REQUEST_BYTES, "route request"), "route request") : await readJsonBounded(file, REQUEST_BYTES, "route request file"));
      const config = await loadConfig(home);
      const routing = await loadPolicy(home, request.policyId, config);
      const r = await route(request, routing, selectProvider(config, routing.provider), { shadowDir: shadowDir(home) });
      show(r, () => routeReportText(r, policy));
      return r.alias === null ? EXIT.abstained : EXIT.ok;
    }
    case "serve": {
      noPositional(p);
      const portRaw = p.values["--port"];
      const port = portRaw === undefined ? undefined : Number(portRaw);
      if (port !== undefined && !Number.isInteger(port)) throw new UsageError("serve: --port must be an integer from 0 to 65535");
      const s = await serve({
        home, ...(port === undefined ? {} : { port }), ...(p.values["--host"] === undefined ? {} : { host: p.values["--host"] }),
        ...(p.flags.has("--persist-pins") ? { persistPins: true } : {}),
        proxy: p.flags.has("--proxy"), upstream: p.values["--upstream"], log: line => io.err(serveLog(line, policy)),
      });
      // SIGHUP checkpoints the pins (when persistence is on), then reloads.
      const reload = () => { void s.checkpoint().then(() => s.reload()); };
      // Handlers go in before the listening line: a supervisor may signal as soon as it reads it.
      const stopped = new Promise<void>(resolve => { const stop = () => { process.off("SIGHUP", reload); void s.checkpoint().finally(() => { s.stop(); resolve(); }); }; process.once("SIGINT", stop); process.once("SIGTERM", stop); });
      process.on("SIGHUP", reload);
      // Printed whole, never wrapped: a supervisor reads this line.
      io.out(serveListening(s.url, VERSION, process.pid));
      await stopped;
      return EXIT.ok;
    }
    case "setup": {
      noPositional(p, 1);
      if (p.flags.has("--apply") && p.flags.has("--undo")) throw new CommandUsageError("setup: give --apply or --undo, not both", p.spec);
      const mode = p.flags.has("--apply") ? "apply" as const : p.flags.has("--undo") ? "undo" as const : "preview" as const;
      const r = await setup({ target: p.positional[0] as SetupTarget, mode, adecHome: resolve(home), env: io.env, ...(p.values["--root"] === undefined ? {} : { root: p.values["--root"] }) });
      show(r, () => setupReportText(r, policy));
      return r.items.some(i => i.change === "refused") ? EXIT.error : EXIT.ok;
    }
    case "mcp": {
      noPositional(p);
      const socket = p.values["--listen"], idle = p.values["--idle-exit-ms"];
      if (idle !== undefined && socket === undefined) throw new CommandUsageError("mcp: --idle-exit-ms requires --listen", p.spec);
      const idleExitMs = idle === undefined ? undefined : Number(idle);
      if (idleExitMs !== undefined && (!Number.isInteger(idleExitMs) || idleExitMs < 1 || idleExitMs > 2_147_483_647)) {
        throw new CommandUsageError("mcp: --idle-exit-ms must be a positive integer up to 2147483647", p.spec);
      }
      if (socket === undefined) await serveMcp(home);
      else if (!socket.trim()) throw new CommandUsageError("mcp: give a socket path with --listen", p.spec);
      else await listenMcp(socket, idleExitMs);
      return EXIT.ok;
    }
    case "manifest": {
      noPositional(p);
      const value = manifest();
      show(value, () => manifestReportText(value, policy));
      return EXIT.ok;
    }
    case "models": {
      noPositional(p);
      const list = modelsReport(await loadConfig(home), await loadFits(home));
      show(list, () => modelsReportText(list, policy));
      return EXIT.ok;
    }
    case "shadow label": {
      noPositional(p, 2);
      const row = await labelOutcome(shadowDir(home), p.positional[0]!, p.positional[1]!);
      show(row, () => labelledText(row, policy));
      return EXIT.ok;
    }
    case "shadow report": {
      noPositional(p);
      const questions = await shadowReport(shadowDir(home)), policies = await routeReport(shadowDir(home));
      const placements = await placementReport(shadowDir(home));
      const result = { questions, policies, placements };
      show(result, () => shadowReportText(result, shadowDir(home), policy));
      return EXIT.ok;
    }
    case "shadow export": {
      noPositional(p);
      if (need(p, "--format") !== "jsonl") throw new UsageError("shadow export: use --format jsonl");
      for await (const item of exportShadow(shadowDir(home), p.values["--cursor"])) io.out(JSON.stringify(item));
      return EXIT.ok;
    }
    case "shadow gate": {
      noPositional(p);
      const since = parseGateSince(p.values["--since"]);
      const gate = await loadGateFile(need(p, "--gate"));
      const result = await shadowGate(shadowDir(home), gate, since);
      show(result, () => shadowGateText(result, policy));
      return EXIT.ok;
    }
    case "providers": {
      noPositional(p);
      const config = await loadConfig(home);
      const list = Object.values(config.providers).map(({ name, kind, model, onPrem, endpoint }) => ({ name, kind, model, onPrem, endpoint, default: name === config.default }));
      show(list, () => providersReport(list, policy));
      return EXIT.ok;
    }
  }
  throw new UsageError(`unhandled command ${p.spec.name}`);
}

export async function main(argv: string[], io: Io = defaultIo): Promise<number> {
  const terminal = io.terminal ?? { out: false, err: false };
  // Until --color is parsed, output uses the environment's decision (auto).
  let policy = outputPolicy(undefined, io.env, terminal) as OutputPolicy;
  try {
    const call = parseArgs(argv);
    policy = outputPolicy(call.color, io.env, terminal) as OutputPolicy;
    if (call.kind === "help") {
      io.out(call.spec ? helpCommand(call.spec, GLOBAL_FLAGS, policy) : helpOverview(COMMANDS, GROUPS, policy));
      return call.exit;
    }
    return await run(call.parsed, io, policy);
  } catch (e) {
    if (e instanceof UsageError) {
      const spec = e instanceof CommandUsageError ? e.spec : undefined;
      io.err(usageErrorText(e.message, e instanceof CommandUsageError ? (spec ? { usage: spec.usage, help: spec.name } : {}) : undefined, policy, e.next));
      return EXIT.usage;
    }
    io.err(errorText(`unexpected error (${e instanceof Error ? e.name : "unknown"}); rerun with the same arguments and report the command if it repeats`, policy));
    return EXIT.error;
  }
}
