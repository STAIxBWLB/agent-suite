#!/usr/bin/env bun
// Claude Code pipes a JSON document to its status line command on every render, and that document carries
// `rate_limits` (five_hour, seven_day: used_percentage, resets_at). `ahub claude` puts this script in front of the
// user's own status line command: it records the limits for the hub's budget coordinator and then runs the original
// command with the same input, so the status line looks exactly as before. It must never fail the render.
import { spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, renameSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { isAbsolute, join } from "node:path";
import { homeTag } from "../hub/home-tag.ts";
import { claudePeer, claudeStateFile, isClaudeSessionUuid } from "../hub/claude-state.ts";

const input = await Bun.stdin.text();
let own = "";
try {
  const parsed = JSON.parse(input);
  const limits = parsed.rate_limits;
  const pct = (w: any) => (typeof w?.used_percentage === "number" ? `${Math.round(w.used_percentage)}%` : "-");
  if (limits) own = `agent-hub  5h ${pct(limits.five_hour)}  wk ${pct(limits.seven_day)}`;
  const dir = process.env.AGENTHUB_STATE_DIR;
  // Usage is per account and shared; context and session belong to this peer (#450 I3: a claude-<name> instance).
  const peer = claudePeer(process.env.AGENTHUB_PEER_ID);
  const sessionId = typeof parsed.session_id === "string" ? parsed.session_id : typeof parsed.sessionId === "string" ? parsed.sessionId : "";
  if (limits && dir) {
    mkdirSync(dir, { recursive: true });
    const file = join(dir, "claude-usage.json");
    const quotaWindow = (window: unknown) => {
      if (!window || typeof window !== "object") return undefined;
      const value = window as { used_percentage?: unknown; resets_at?: unknown };
      const used = value.used_percentage;
      const resets = typeof value.resets_at === "number" || typeof value.resets_at === "string" ? Number(value.resets_at) : NaN;
      if (typeof used !== "number" || !Number.isFinite(used)) return undefined;
      return { used_percentage: used, ...(Number.isFinite(resets) && resets > 0 ? { resets_at: resets } : {}) };
    };
    const rate_limits = { five_hour: quotaWindow(limits.five_hour), seven_day: quotaWindow(limits.seven_day) };
    const launchId = process.env.AGENTHUB_LAUNCH_ID;
    writeFileSync(`${file}.tmp`, JSON.stringify({ at: Date.now(), peer, ...(isClaudeSessionUuid(sessionId) ? { sessionId } : {}),
      ...(isClaudeSessionUuid(launchId) ? { launchId } : {}), home: homeTag(process.env.CLAUDE_CONFIG_DIR && isAbsolute(process.env.CLAUDE_CONFIG_DIR) ? process.env.CLAUDE_CONFIG_DIR : join(homedir(), ".claude")), rate_limits }), { mode: 0o600 });
    renameSync(`${file}.tmp`, file);
    // #1810: a session under a configured home also writes that home's own reading, so each declared account has one file the daemon reads by tag. The path is hashed, never written.
    const configHome = process.env.CLAUDE_CONFIG_DIR;
    if (configHome && isAbsolute(configHome)) {
      const tagged = join(dir, `claude-usage.${homeTag(configHome)}.json`);
      writeFileSync(`${tagged}.tmp`, JSON.stringify({ at: Date.now(), peer, rate_limits }), { mode: 0o600 });
      renameSync(`${tagged}.tmp`, tagged);
    }
  }

  if (sessionId && dir) {
    // Bind context to the launcher, daemon and native session. Persist no prompts or transcript text.
    mkdirSync(dir, { recursive: true });
    const file = join(dir, claudeStateFile("claude-context", peer));
    const c = parsed.context_window;
    const current = c?.current_usage;
    const numeric = (v: unknown) => typeof v === "number" && Number.isFinite(v) && v >= 0 ? v : null;
    const record = current !== null && typeof current === "object" && !Array.isArray(current);
    const context = { context_window_size: numeric(c?.context_window_size), used_percentage: numeric(c?.used_percentage),
      current_usage: !record ? null : { input_tokens: numeric(current.input_tokens), cache_creation_input_tokens: numeric(current.cache_creation_input_tokens), cache_read_input_tokens: numeric(current.cache_read_input_tokens) } };
    writeFileSync(`${file}.tmp`, JSON.stringify({ at: Date.now(), sessionId, instanceId: process.env.AGENTHUB_INSTANCE_ID, launchId: process.env.AGENTHUB_LAUNCH_ID, context }), { mode: 0o600 });
    chmodSync(`${file}.tmp`, 0o600);
    renameSync(`${file}.tmp`, file);
  }
  if (sessionId && dir) {
    mkdirSync(dir, { recursive: true });
    const file = join(dir, claudeStateFile("claude-session", peer));
    // The transcript path lets the hub tell a zero-turn session (file not yet created, so
    // `claude --resume` can never work) from one whose conversation must be preserved (#64).
    const transcriptPath = typeof parsed.transcript_path === "string" && parsed.transcript_path ? parsed.transcript_path : undefined;
    writeFileSync(`${file}.tmp`, JSON.stringify({ at: Date.now(), sessionId, ...(transcriptPath ? { transcriptPath } : {}), ...(process.env.AGENTHUB_INSTANCE_ID ? { instanceId: process.env.AGENTHUB_INSTANCE_ID } : {}), ...(process.env.AGENTHUB_LAUNCH_ID ? { launchId: process.env.AGENTHUB_LAUNCH_ID } : {}) }), { mode: 0o600 });
    chmodSync(`${file}.tmp`, 0o600);
    renameSync(`${file}.tmp`, file);
  }
} catch {
  // not JSON, or the state dir is gone: the status line still has to render
}
const original = process.env.AGENTHUB_STATUSLINE_CMD;
if (original) {
  const res = spawnSync("/bin/sh", ["-c", original], { input, encoding: "utf8", timeout: 5000 });
  process.stdout.write(res.stdout ?? "");
} else {
  // No status line of the user's own to wrap: `--settings` still replaces whatever Claude Code would show, so say something useful.
  process.stdout.write(`${own}\n`);
}
