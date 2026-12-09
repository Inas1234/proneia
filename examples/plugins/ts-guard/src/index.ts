// ts-guard: an example Prometheus plugin written with the TypeScript SDK.
//
// - `before_chain` blocks any chain whose steps touch a protected path
//   (configurable globs), before anything runs.
// - `json_valid` is a custom expectation predicate.
// - `/guard` lists the protected patterns.
//
// Settings (initialize `config`, or env vars from the plugin's config entry):
//   protected   string[]  globs to protect      env TS_GUARD_PROTECTED="a,b"
//   guardReads  boolean   block reads as well   env TS_GUARD_READS=1
import { readFile } from "node:fs/promises";
import path from "node:path";

import { block, definePlugin, isBuiltinStep, stepPaths, type Chain, type Step } from "@prometheus-agent/sdk";

import { PathGuard, shellWords } from "./glob.js";

const DEFAULT_PROTECTED = [".env", ".env.*", "*.pem", "*.key", "secrets/**", ".git/**", ".prometheus/config.toml"];

let guard = new PathGuard(DEFAULT_PROTECTED, process.cwd());
let guardReads = false;

function stringList(v: unknown): string[] | undefined {
  if (Array.isArray(v)) return v.filter((x): x is string => typeof x === "string");
  if (typeof v === "string") return v.split(",").map((s) => s.trim()).filter(Boolean);
  return undefined;
}

/** Paths a step touches, with what kind of touch it is. */
function touches(step: Step): { path: string; how: string }[] {
  if (isBuiltinStep(step)) {
    switch (step.do) {
      case "read":
        return guardReads ? [{ path: step.path, how: "reads" }] : [];
      case "edit":
      case "write":
        return [{ path: step.path, how: `${step.do}s` }];
      case "shell":
        return shellWords(step.cmd).map((w) => ({ path: w, how: "mentions in a shell command" }));
      default:
        return [];
    }
  }
  return stepPaths(step).map((p) => ({ path: p, how: `passes to ${step.do}` }));
}

function violations(chain: Chain): string[] {
  const out: string[] = [];
  for (const step of chain.steps) {
    for (const t of touches(step)) {
      const pattern = guard.match(t.path);
      if (pattern) out.push(`step ${step.id} ${t.how} \`${t.path}\` (protected by \`${pattern}\`)`);
    }
  }
  return out;
}

definePlugin({
  name: "ts-guard",
  version: "0.1.0",
  failClosed: true,

  onInitialize(ctx) {
    const patterns = stringList(ctx.config.protected) ?? stringList(process.env.TS_GUARD_PROTECTED) ?? DEFAULT_PROTECTED;
    guard = new PathGuard(patterns, ctx.workspace);
    guardReads = Boolean(ctx.config.guardReads ?? /^(1|true|yes)$/i.test(process.env.TS_GUARD_READS ?? ""));
    ctx.log("info", `protecting ${patterns.join(", ")}${guardReads ? " (reads too)" : ""}`);
  },

  systemPrompt: () =>
    `Protected paths: ${guard.patterns.join(", ")}. Chains that ${guardReads ? "read, " : ""}edit, write or ` +
    `name these paths in a shell command are blocked before they run; ask the user to change them instead.`,

  beforeChain(chain, ctx) {
    const found = violations(chain);
    if (found.length === 0) return;
    ctx.notice(`blocked a chain: ${found[0]}${found.length > 1 ? ` (+${found.length - 1} more)` : ""}`, "warn");
    return block(`ts-guard: ${found.join("; ")}. These paths are protected; leave them alone or ask the user.`);
  },

  predicates: {
    json_valid: {
      description:
        "true: the step's output (or, for edit/write, its file) is valid JSON; false: it is not; " +
        '"path": that file is valid JSON',
      async check(arg: boolean | string, obs) {
        let text: string;
        let what: string;
        try {
          if (typeof arg === "string") {
            what = arg;
            text = await readFile(path.resolve(obs.workspace, arg), "utf8");
          } else if ((obs.kind === "edit" || obs.kind === "write") && obs.path) {
            what = obs.path;
            text = await readFile(path.resolve(obs.workspace, obs.path), "utf8");
          } else {
            what = "output";
            text = obs.output;
          }
        } catch (e) {
          return { passed: false, expected: `json_valid ${JSON.stringify(arg)}`, got: `cannot read: ${(e as Error).message}` };
        }
        const want = arg !== false;
        try {
          JSON.parse(text.replace(/^﻿/, ""));
          return { passed: want, expected: want ? `valid JSON in ${what}` : `invalid JSON in ${what}`, got: "valid JSON" };
        } catch (e) {
          return {
            passed: !want,
            expected: want ? `valid JSON in ${what}` : `invalid JSON in ${what}`,
            got: `invalid JSON: ${(e as Error).message}`,
          };
        }
      },
    },
  },

  commands: {
    guard: {
      description: "List the protected path patterns",
      run: () => `Protected (${guardReads ? "reads, " : ""}edits, writes, shell mentions):\n` + guard.patterns.map((p) => `  ${p}`).join("\n"),
    },
  },
});
