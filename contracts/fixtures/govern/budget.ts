import { readFileSync } from "node:fs";
import { effectiveAppServerHome } from "../../adapters/codex-appserver.ts";
import { realPath } from "../../hub/project.ts";
import { budgetRenewalScope, budgetRenewalView, type BudgetRenewalView } from "../budget-renew-guidance.ts";
import { renderBudgetResult } from "../upgrade-output.ts";
import { renderBudget, renderExecutionBudgetStatus } from "../output.ts";
import type { CommandContext } from "../command-context.ts";

export async function run(context: CommandContext) {
  const { args, connect, outputArguments, outputOptions, printOutput, takeFlags } = context;
  const fail: CommandContext["fail"] = context.fail;
  const options = outputOptions();
  if (outputArguments()[0] === "renew") {
    const reply = (data: BudgetRenewalView | { ok: false; lines: string[] }, exitCode = 1) => {
      if (!data.ok) process.exitCode = exitCode;
      if (options.json) return console.log(JSON.stringify(data, null, 2));
      printOutput(data.lines.map(text => [{ text }]), options.color);
    };
    // Check the original caller before resolving home or contacting the hub.
    if (context.caller.role !== "console") return reply({ ok: false, lines: ["Only the person may renew quota. Run ahub budget renew in a person terminal."] });
    const [, peer, modeFlag, ...extra] = outputArguments();
    const mode = modeFlag === "--reset" ? "reset" : modeFlag === "--switched" ? "switched" : undefined;
    if (!peer || !/^[a-z][a-z0-9-]*$/.test(peer) || !mode || extra.length) {
      return reply({ ok: false, lines: ["Choose a peer and exactly one mode. Use ahub budget renew <peer> --reset or ahub budget renew <peer> --switched."] }, 2);
    }
    const definition = (id: string) => {
      try { return context.peerDefinition(id); } catch { return undefined; }
    };
    let callerHome: string | undefined, callerHomeIssue: string | undefined;
    const account = definition(peer)?.budget?.account ?? peer;
    if (mode === "switched" && definition(account)?.start.daemonPort === "codex-appserver") {
      callerHome = effectiveAppServerHome(process.env);
      if (!callerHome) callerHomeIssue = "The selected Codex home is relative or its base HOME is missing. Select an absolute home in this shell and retry.";
      else try { realPath(callerHome); } catch { callerHomeIssue = "The selected Codex home could not be resolved. Correct the home in this shell and retry."; }
    }
    let hub: Awaited<ReturnType<typeof connect>>;
    try { hub = await connect(); }
    catch { return reply({ ok: false, lines: ["Quota was not renewed because the project hub could not be reached. Run ahub status and start the project hub before retrying."] }); }
    try {
      const request = async (message: Record<string, unknown>) => {
        try { return await hub.request(message); } catch { return undefined; }
      };
      const response = await request({ t: "status" });
      if (response?.t !== "status" || response.ok === false || !response.status || typeof response.status !== "object") {
        return reply({ ok: false, lines: ["Quota was not renewed because the project status could not be read. Run ahub status before retrying."] });
      }
      const result = await request({ t: "budget_renew", peer, mode, ...(callerHome ? { callerHome } : {}) });
      if (result?.t !== "budget_renew" || typeof result.ok !== "boolean") {
        const scope = budgetRenewalScope(response.status.projectId) ?? "ahub";
        return reply({ ok: false, lines: [`The quota renewal outcome is unknown. Check with ${scope} budget before retrying.`] });
      }
      return reply(budgetRenewalView({ peer, mode, reply: result, status: response.status, callerHomeIssue, definition }));
    } finally { hub.close(); }
  }
  const hub = await connect();
  if (outputArguments()[0] === "execution") {
    const op = outputArguments()[1] ?? "status";
    let request: Record<string, unknown> = { t: "execution_budget", op, ...(outputArguments()[2] ? { id: outputArguments()[2] } : {}) };
    if (op === "configure") {
      // #1513 AC3: the reason is optional; without one the budget is configured exactly as before.
      const flags = takeFlags(outputArguments().slice(2), ["--reason"], []);
      const configPath = flags.rest[0];
      if (!configPath || flags.rest.length > 1) { hub.close(); fail("usage: ahub budget execution configure <config.json> [--reason <text>]"); }
      try { request = { t: "execution_budget", op, config: JSON.parse(readFileSync(configPath, "utf8")), ...(flags.one["--reason"] ? { reason: flags.one["--reason"] } : {}) }; }
      catch { hub.close(); fail("cannot read execution budget JSON configuration"); }
    }
    const result = await hub.request(request); hub.close();
    if (!result.ok) fail(result.error);
    const data = result.budgets ?? result.budget ?? { disabled: result.disabled };
    if (options.json) return console.log(JSON.stringify(data, null, 2));
    if (op === "configure" || op === "disable") return printOutput(renderBudgetResult(op, op === "configure" ? result.budget : result, options.columns, Date.now()), options.color);
    return printOutput(renderExecutionBudgetStatus(result.budgets, options.columns, Date.now()), options.color);
  }
  let set: Record<string, unknown> | undefined;
  if (args[0] === "resume") {
    if (!args[1]) fail("usage: ahub budget resume <peer>");
    const res = await hub.request({ t: "budget", resume: args[1] });
    hub.close();
    if (!res.ok) fail(res.error);
    return console.log(`${args[1]} resumed; the coordinator leaves it alone until its window resets`);
  }
  if (args[0] === "set") {
    const flags = takeFlags(args.slice(1), ["--resets-in", "--window"], []);
    const [peer, used] = flags.rest;
    if (!peer || used === undefined) fail("usage: ahub budget set <peer> <0..1> [--resets-in 30m] [--window 5h|week]");
    const m = /^(\d+)(s|m|h)$/.exec(flags.one["--resets-in"] ?? "");
    if (flags.one["--resets-in"] && !m) fail("--resets-in takes a duration like 90s, 30m or 5h");
    set = { peer, used: Number(used), window: flags.one["--window"], ...(m ? { resetsInMs: Number(m[1]) * { s: 1000, m: 60_000, h: 3_600_000 }[m[2] as "s" | "m" | "h"] } : {}) };
  }
  const res = await hub.request({ t: "budget", ...(set ? { set } : {}) });
  hub.close();
  if (!res.ok) fail(res.error);
  const data = { budget: res.budget, ...(res.peers ? { peers: res.peers } : {}), ...(res.review ? { review: res.review } : {}), gate: res.gate };
  if (options.json) return console.log(JSON.stringify(data, null, 2));
  printOutput(renderBudget(data, options.columns, Date.now(), options.full), options.color);
}
