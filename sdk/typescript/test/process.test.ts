// Runs the fixture plugin as a real child process, the way the Rust host
// does, under Node and (when installed) Bun.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import path from "node:path";

const here = path.dirname(fileURLToPath(import.meta.url));
const compiled = path.join(here, "fixtures", "echo-plugin.js");
// dist-test/test -> sdk root -> test/fixtures/echo-plugin.ts
const source = path.join(here, "..", "..", "test", "fixtures", "echo-plugin.ts");

function hasBun(): boolean {
  return spawnSync("bun", ["--version"], { stdio: "ignore" }).status === 0;
}

async function exercise(cmd: string, args: string[]) {
  const child = spawn(cmd, args, { stdio: ["pipe", "pipe", "pipe"] });
  let stderr = "";
  child.stderr.on("data", (d) => (stderr += d));
  const lines = createInterface({ input: child.stdout });
  const replies = new Map<number, (m: any) => void>();
  const junk: string[] = [];
  lines.on("line", (l) => {
    let m: any;
    try {
      m = JSON.parse(l);
    } catch {
      junk.push(l);
      return;
    }
    replies.get(m.id)?.(m);
  });
  let id = 0;
  const call = (method: string, params?: unknown) =>
    new Promise<any>((resolve) => {
      const n = ++id;
      replies.set(n, resolve);
      child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: n, method, params }) + "\n");
    });

  const init = await call("initialize", { protocol: 1, workspace: process.cwd(), config: {} });
  assert.equal(init.result.name, "echo");
  assert.equal(init.result.tools[0].side_effect, "readonly");
  const out = await call("run_tool", { tool: "echo", args: { text: "hey" }, workspace: process.cwd() });
  assert.deepEqual(out.result, { output: "hey", exit_code: 0 });
  const steps = Array.from({ length: 4 }, (_, i) => ({ id: `s${i}`, do: "finish" }));
  assert.equal((await call("before_chain", { chain: { steps } })).result.decision, "block");
  assert.equal((await call("shutdown")).result, null);
  const exited = new Promise<number | null>((r) => child.on("exit", (code) => r(code)));
  child.stdin.end();
  assert.equal(await exited, 0);
  assert.deepEqual(junk, [], "nothing but protocol on stdout");
  assert.match(stderr, /goes to stderr/);
}

test("subprocess under node", async () => {
  await exercise(process.execPath, [compiled]);
});

test("subprocess under bun", { skip: hasBun() ? false : "bun not installed" }, async () => {
  await exercise("bun", [source]);
});
