import { fields, UsageError } from "./contract.ts";
import { parsePair, POLICY_ID } from "./policy.ts";

const IDENT = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
const TOOL = /^[a-z0-9][a-z0-9_-]{0,31}$/;
const CONTEXT = /^[a-z0-9][a-z0-9._-]{0,63}$/;
const FRACTION = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v) && v >= 0 && v <= 1;

export interface PlacementCandidate { account: string; tool: string; alias: string; effort: string; contextPolicy: string; onPrem: boolean; allow?: string[] }
export interface PlacementLedgerAccount {
  label: string; tool: string; usedFraction?: number | null; elapsedFraction?: number | null; resetAt?: string | null;
  credits?: { remaining?: number | null; monthlyCap?: number | null; spentThisMonth?: number | null };
}
export interface PlacementRequest {
  tool: string; repoId: string; pii: boolean; private: boolean; taskClass?: string; startedBy?: "person" | "hub";
  policy: { policyId: string; candidates: PlacementCandidate[] };
  ledger: { at: string; medianSessionFraction?: number | null; accounts: PlacementLedgerAccount[] };
}
export type PlacementRule = "pii_on_prem" | "private_on_prem" | "allow_denied" | "tool_fixed" | "pace_lowest" | "stable_tie" | "missing_metric" | "reset_passed" | "session_headroom" | "median_unavailable" | "window_exhausted" | "credits_available" | "credits_exhausted" | "no_eligible_account";
export interface PlacementProposal {
  policyId: string; tool: string; repoId: string; account: string | null; alias: string | null; effort: string | null;
  contextPolicy: string | null; pace: number | null; pii: boolean; abstain: boolean; rules: PlacementRule[]; reason: string;
}

function text(raw: unknown, pattern: RegExp, at: string): string {
  if (typeof raw !== "string" || !pattern.test(raw)) throw new UsageError(`${at}: invalid identifier`);
  return raw;
}
function metric(raw: unknown, at: string): number | null | undefined {
  if (raw === undefined || raw === null) return raw;
  if (!FRACTION(raw)) throw new UsageError(`${at}: give a number from 0 to 1`);
  return raw;
}
function timestamp(raw: unknown, at: string, optional = false): string | undefined | null {
  if (raw === undefined && optional) return undefined;
  if (raw === null && optional) return null;
  if (typeof raw !== "string" || !Number.isFinite(Date.parse(raw))) throw new UsageError(`${at}: give an ISO date and time`);
  return raw;
}

export function parsePlacementRequest(raw: unknown): PlacementRequest {
  const r = fields(raw, ["tool", "repoId", "pii", "private", "taskClass", "startedBy", "policy", "ledger"], "placement request");
  const tool = text(r.tool, TOOL, "placement request.tool");
  const repoId = text(r.repoId, IDENT, "placement request.repoId");
  for (const k of ["pii", "private"] as const) if (r[k] !== undefined && typeof r[k] !== "boolean") throw new UsageError(`placement request.${k}: give true or false`);
  const policyRaw = fields(r.policy, ["policyId", "candidates"], "placement request.policy");
  const policyId = text(policyRaw.policyId, POLICY_ID, "placement request.policy.policyId");
  if (!Array.isArray(policyRaw.candidates) || policyRaw.candidates.length === 0) throw new UsageError("placement request.policy.candidates: list at least one candidate");
  const candidates = Array.from(policyRaw.candidates, (item, i): PlacementCandidate => {
    const at = `placement request.policy.candidates[${i}]`;
    const c = fields(item, ["account", "tool", "alias", "effort", "contextPolicy", "onPrem", "allow"], at);
    const pair = parsePair({ alias: c.alias, effort: c.effort }, at);
    if (pair.alias === "latest" || pair.alias.endsWith("-latest")) throw new UsageError(`${at}.alias: pin a model name; moving aliases are not accepted`);
    if (typeof c.onPrem !== "boolean") throw new UsageError(`${at}.onPrem: give true or false`);
    if (c.allow !== undefined && (!Array.isArray(c.allow) || Array.from(c.allow).some(x => typeof x !== "string" || !IDENT.test(x)))) throw new UsageError(`${at}.allow: list repo identifiers`);
    return { account: text(c.account, IDENT, `${at}.account`), tool: text(c.tool, TOOL, `${at}.tool`), ...pair,
      contextPolicy: text(c.contextPolicy, CONTEXT, `${at}.contextPolicy`), onPrem: c.onPrem,
      ...(c.allow === undefined ? {} : { allow: [...c.allow as string[]] }) };
  });
  const ledgerRaw = fields(r.ledger, ["at", "medianSessionFraction", "accounts"], "placement request.ledger");
  const at = timestamp(ledgerRaw.at, "placement request.ledger.at")!;
  const medianSessionFraction = metric(ledgerRaw.medianSessionFraction, "placement request.ledger.medianSessionFraction");
  if (!Array.isArray(ledgerRaw.accounts)) throw new UsageError("placement request.ledger.accounts: list accounts");
  const accounts = Array.from(ledgerRaw.accounts, (item, i): PlacementLedgerAccount => {
    const where = `placement request.ledger.accounts[${i}]`;
    const a = fields(item, ["label", "tool", "usedFraction", "elapsedFraction", "resetAt", "credits"], where);
    let credits: PlacementLedgerAccount["credits"];
    if (a.credits === null) {
      credits = { remaining: null, monthlyCap: null, spentThisMonth: null };
    } else if (a.credits !== undefined) {
      const cr = fields(a.credits, ["remaining", "monthlyCap", "spentThisMonth"], `${where}.credits`);
      const num = (v: unknown, key: string): number | null | undefined => {
        if (v === undefined || v === null) return v;
        if (typeof v !== "number" || !Number.isFinite(v) || v < 0) throw new UsageError(`${where}.credits.${key}: give a non-negative number`);
        return v;
      };
      credits = { remaining: num(cr.remaining, "remaining"), monthlyCap: num(cr.monthlyCap, "monthlyCap"), spentThisMonth: num(cr.spentThisMonth, "spentThisMonth") };
    }
    const resetAt = timestamp(a.resetAt, `${where}.resetAt`, true);
    return { label: text(a.label, IDENT, `${where}.label`), tool: text(a.tool, TOOL, `${where}.tool`),
      usedFraction: metric(a.usedFraction, `${where}.usedFraction`), elapsedFraction: metric(a.elapsedFraction, `${where}.elapsedFraction`),
      ...(resetAt === undefined ? {} : { resetAt }), ...(credits === undefined ? {} : { credits }) };
  });
  const ledgerKeys = new Set<string>();
  for (const account of accounts) {
    const key = `${account.label}\0${account.tool}`;
    if (ledgerKeys.has(key)) throw new UsageError("placement request.ledger.accounts: duplicate account and tool pair");
    ledgerKeys.add(key);
  }
  if (r.startedBy !== undefined && r.startedBy !== "person" && r.startedBy !== "hub") throw new UsageError("placement request.startedBy: use person or hub");
  if (r.taskClass !== undefined && (typeof r.taskClass !== "string" || !/^[a-z0-9][a-z0-9._-]{0,63}$/.test(r.taskClass))) throw new UsageError("placement request.taskClass: give a short identifier");
  return { tool, repoId, pii: r.pii === true, private: r.private === true, ...(r.taskClass === undefined ? {} : { taskClass: r.taskClass as string }),
    ...(r.startedBy === undefined ? {} : { startedBy: r.startedBy as "person" | "hub" }), policy: { policyId, candidates },
    ledger: { at, ...(medianSessionFraction === undefined ? {} : { medianSessionFraction }), accounts } };
}

export function proposePlacement(request: unknown): PlacementProposal {
  const q = parsePlacementRequest(request);
  const rules = new Set<PlacementRule>();
  if (q.ledger.medianSessionFraction == null) rules.add("median_unavailable");
  const ledgerAt = Date.parse(q.ledger.at);
  const accounts = new Map(q.ledger.accounts.filter(account => account.tool === q.tool).map(account => [account.label, account]));
  const eligible: Array<{ c: PlacementCandidate; pace: number }> = [];
  for (const c of q.policy.candidates) {
    if (c.tool !== q.tool) { rules.add("tool_fixed"); continue; }
    if ((q.pii || q.private) && !c.onPrem) { rules.add(q.pii ? "pii_on_prem" : "private_on_prem"); continue; }
    if (!c.allow?.includes(q.repoId)) { rules.add("allow_denied"); continue; }
    const a = accounts.get(c.account);
    if (!a || a.usedFraction == null || a.elapsedFraction == null || a.resetAt == null) { rules.add("missing_metric"); continue; }
    if (Date.parse(a.resetAt) <= ledgerAt) { rules.add("reset_passed"); continue; }
    if (a.elapsedFraction <= 0) { rules.add("missing_metric"); continue; }
    if (a.usedFraction >= 1) { rules.add("window_exhausted"); continue; }
    const median = q.ledger.medianSessionFraction;
    if (median != null && a.usedFraction + median > 1) { rules.add("session_headroom"); continue; }
    const cr = a.credits;
    if (cr) {
      if (cr.remaining == null || cr.monthlyCap == null || cr.spentThisMonth == null) { rules.add("missing_metric"); continue; }
      if (cr.remaining <= 0 || cr.spentThisMonth >= cr.monthlyCap) { rules.add("credits_exhausted"); continue; }
      rules.add("credits_available");
    }
    const pace = a.usedFraction / a.elapsedFraction;
    if (!Number.isFinite(pace)) { rules.add("missing_metric"); continue; }
    eligible.push({ c, pace });
  }
  eligible.sort((a, b) => a.pace - b.pace);
  const chosen = eligible[0];
  if (chosen) { rules.add("pace_lowest"); if (eligible.length > 1 && eligible[0]!.pace === eligible[1]!.pace) rules.add("stable_tie"); }
  else rules.add("no_eligible_account");
  const abstain = !chosen;
  const summary = abstain ? "No account satisfies the placement rules." : "Selected the lowest-pace eligible account.";
  const allow = rules.has("allow_denied") ? " The allow rule excluded accounts for this repo id." : "";
  const median = rules.has("median_unavailable") ? " The median session size was unavailable." : "";
  const reason = summary + allow + median;
  return { policyId: q.policy.policyId, tool: q.tool, repoId: q.repoId, account: chosen?.c.account ?? null, alias: chosen?.c.alias ?? null,
    effort: chosen?.c.effort ?? null, contextPolicy: chosen?.c.contextPolicy ?? null, pace: chosen?.pace ?? null, pii: q.pii || q.private,
    abstain, rules: [...rules], reason };
}
