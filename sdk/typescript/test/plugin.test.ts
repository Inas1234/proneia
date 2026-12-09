import { test } from "node:test";
import assert from "node:assert/strict";

import { block, normalizeSideEffect, replace, stepPaths, type Chain, type Observation } from "../src/index.js";
import { Harness, tick } from "./harness.js";

const obs = (output: string, extra: Partial<Observation> = {}): Observation => ({
  kind: "shell",
  output,
  exit_code: 0,
  applied: null,
  lines_changed: null,
  workspace: "/ws",
  path: null,
  junit_reports: [],
  ...extra,
});

test("handshake declares tools, predicates, commands, hooks and events", async () => {
  const h = new Harness({
    name: "demo",
    version: "1.2.3",
    systemPrompt: (ctx) => `workspace is ${ctx.workspace}`,
    tools: {
      lint: { description: "Lint", sideEffect: "read_only", observe: true, run: () => "ok" },
      deploy: { description: "Deploy", sideEffect: "irreversible", run: () => "done" },
      touch: { description: "Touch", run: () => "" },
    },
    predicates: { json_valid: { description: "JSON", appliesTo: ["read", "shell"], check: () => true } },
    commands: { hello: () => "hi", deploy: { description: "Ship it", run: () => "shipped" } },
    beforeChain: () => undefined,
    failClosed: true,
    events: ["chain_finished"],
    onEvent: () => {},
  });
  const r = await h.initialize();
  assert.equal(r.name, "demo");
  assert.equal(r.version, "1.2.3");
  assert.equal(r.protocol, 1);
  assert.equal(r.system_prompt, "workspace is /ws");
  assert.deepEqual(
    r.tools.map((t: any) => [t.name, t.side_effect, t.observe]),
    [["lint", "readonly", true], ["deploy", "irreversible", false], ["touch", "compensable", false]],
  );
  assert.deepEqual(r.predicates, [{ name: "json_valid", description: "JSON", applies_to: ["read", "shell"] }]);
  assert.deepEqual(r.commands, [{ name: "hello", description: "" }, { name: "deploy", description: "Ship it" }]);
  assert.deepEqual(r.hooks, ["before_chain"]);
  assert.deepEqual(r.events, ["chain_finished"]);
  assert.equal(r.fail_closed, true);
  await h.close();
});

test("plugins without hooks or observers declare none", async () => {
  const h = new Harness({ name: "bare" });
  const r = await h.initialize();
  assert.deepEqual(r.hooks, []);
  assert.deepEqual(r.events, []);
  assert.equal(r.system_prompt, undefined);
  const e = await h.raw("before_chain", { chain: { steps: [] } });
  assert.equal(e.error.code, -32601);
  await h.close();
});

test("onEvent without events subscribes to everything", async () => {
  const seen: string[] = [];
  const h = new Harness({ name: "obs", onEvent: (e) => void seen.push(e.event) });
  assert.deepEqual((await h.initialize()).events, ["*"]);
  h.notify("event", { event: { event: "user_message", text: "hi" } });
  h.notify("event", { event: { event: "turn_started", turn: 1 } });
  await tick();
  assert.deepEqual(seen, ["user_message", "turn_started"]);
  await h.close();
});

test("run_tool normalizes results and reports failures as JSON-RPC errors", async () => {
  const h = new Harness({
    name: "t",
    tools: {
      str: { description: "", run: (a) => `got ${a.x}` },
      obj: { description: "", run: () => ({ output: "o", exitCode: 3 }) },
      snake: { description: "", run: async () => ({ output: "s", exit_code: 0 }) },
      boom: {
        description: "",
        run: () => {
          throw new Error("kaput");
        },
      },
      ctx: { description: "", run: (_a, ctx) => `${ctx.tool}@${ctx.workspace}:${String(ctx.config.mode)}` },
    },
  });
  await h.initialize({ mode: "strict" });
  assert.deepEqual(await h.call("run_tool", { tool: "str", args: { x: 1 }, workspace: "/ws" }), { output: "got 1" });
  assert.deepEqual(await h.call("run_tool", { tool: "obj", args: {}, workspace: "/ws" }), { output: "o", exit_code: 3 });
  assert.deepEqual(await h.call("run_tool", { tool: "snake", args: {}, workspace: "/ws" }), { output: "s", exit_code: 0 });
  assert.deepEqual(await h.call("run_tool", { tool: "ctx", args: {}, workspace: "/ws" }), { output: "ctx@/ws:strict" });
  const boom = await h.raw("run_tool", { tool: "boom", args: {}, workspace: "/ws" });
  assert.equal(boom.error.code, -32000);
  assert.equal(boom.error.message, "kaput");
  const unknown = await h.raw("run_tool", { tool: "nope", args: {}, workspace: "/ws" });
  assert.equal(unknown.error.code, -32602);
  await h.close();
});

test("check_predicate accepts booleans and partial results", async () => {
  const h = new Harness({
    name: "p",
    predicates: {
      json_valid: {
        description: "",
        check: (_arg, o) => {
          try {
            JSON.parse(o.output);
            return true;
          } catch {
            return false;
          }
        },
      },
      min_len: {
        description: "",
        check: (n: number, o) => ({ passed: o.output.length >= n, got: `length ${o.output.length}` }),
      },
    },
  });
  await h.initialize();
  assert.deepEqual(await h.call("check_predicate", { name: "json_valid", arg: true, observation: obs('{"a":1}') }), {
    name: "json_valid",
    expected: "json_valid",
    got: "",
    passed: true,
  });
  const bad = await h.call("check_predicate", { name: "json_valid", arg: true, observation: obs("{oops") });
  assert.equal(bad.passed, false);
  assert.deepEqual(await h.call("check_predicate", { name: "min_len", arg: 10, observation: obs("short") }), {
    name: "min_len",
    expected: "min_len 10",
    got: "length 5",
    passed: false,
  });
  await h.close();
});

test("before_chain: undefined continues, helpers block and replace", async () => {
  const short: Chain = { steps: [{ id: "s1", do: "finish", summary: "done" }] };
  const h = new Harness({
    name: "g",
    beforeChain: (chain) => {
      if (chain.steps.some((s) => s.do === "write")) return block("no writes");
      if (chain.note === "rewrite") return replace(short);
      return undefined;
    },
  });
  await h.initialize();
  assert.deepEqual(await h.call("before_chain", { chain: { steps: [] } }), { decision: "continue" });
  assert.deepEqual(
    await h.call("before_chain", { chain: { steps: [{ id: "a", do: "write", path: "x", content: "" }] } }),
    { decision: "block", reason: "no writes" },
  );
  assert.deepEqual(await h.call("before_chain", { chain: { note: "rewrite", steps: [] } }), {
    decision: "replace",
    chain: short,
  });
  await h.close();
});

test("commands, log and notice", async () => {
  const h = new Harness({
    name: "c",
    commands: {
      greet: (args, ctx) => {
        ctx.log("info", `greeting ${args}`);
        ctx.notice(`said hi to ${args}`);
        return `hello ${args}`;
      },
      quiet: { run: () => undefined },
    },
  });
  await h.initialize();
  assert.deepEqual(await h.call("run_command", { name: "greet", args: "bob" }), { output: "hello bob" });
  assert.deepEqual(await h.call("run_command", { name: "quiet", args: "" }), { output: "" });
  assert.deepEqual(
    h.notifications.map((n) => [n.method, n.params.level, n.params.message]),
    [["log", "info", "greeting bob"], ["notice", "info", "said hi to bob"]],
  );
  await h.close();
});

test("requests run concurrently and answer out of order", async () => {
  const order: string[] = [];
  const h = new Harness({
    name: "slow",
    tools: {
      slow: {
        description: "",
        run: async () => {
          await new Promise((r) => setTimeout(r, 80));
          order.push("slow");
          return "slow";
        },
      },
      fast: { description: "", run: () => (order.push("fast"), "fast") },
    },
  });
  await h.initialize();
  const a = h.call("run_tool", { tool: "slow", args: {}, workspace: "/ws" });
  const b = h.call("run_tool", { tool: "fast", args: {}, workspace: "/ws" });
  assert.deepEqual(await Promise.all([a, b]), [{ output: "slow" }, { output: "fast" }]);
  assert.deepEqual(order, ["fast", "slow"]);
  await h.close();
});

test("shutdown calls onShutdown; unknown methods and bad JSON get errors", async () => {
  let shut = false;
  const h = new Harness({ name: "s", onShutdown: () => void (shut = true) });
  await h.initialize();
  assert.equal((await h.raw("nope")).error.code, -32601);
  assert.equal((await h.sendLine("{not json")).error.code, -32700);
  assert.equal(await h.call("shutdown"), null);
  assert.equal(shut, true);
  await h.close();
});

test("helpers", () => {
  assert.equal(normalizeSideEffect("readOnly"), "readonly");
  assert.equal(normalizeSideEffect("read-only"), "readonly");
  assert.equal(normalizeSideEffect(undefined), "compensable");
  assert.throws(() => normalizeSideEffect("sometimes" as any));
  assert.deepEqual(stepPaths({ id: "a", do: "edit", path: "src/x.ts", find: "a", replace: "b" }), ["src/x.ts"]);
  assert.deepEqual(stepPaths({ id: "a", do: "shell", cmd: "rm .env" }), []);
  assert.deepEqual(stepPaths({ id: "a", do: "lint", paths: ["a", "b"], file: "c" }), ["a", "b", "c"]);
});
