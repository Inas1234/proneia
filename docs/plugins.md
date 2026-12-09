# Writing Prometheus plugins

A plugin extends Prometheus without forking it. It can:

- add **step types** (tools) that the model can use in a chain: `{"do": "lint", ...}`
- add **expectation predicates**: `"expect": {"json_valid": true}`
- **inspect, rewrite or block** a chain before it runs (`before_chain`)
- add **slash commands**: `/deploy staging`
- add text to the **system prompt**
- **observe events**: every step, surprise, rollback and finished task

Plugins run **out of process**. A plugin is any executable that speaks
newline-delimited JSON-RPC 2.0 on stdin/stdout, so you can write one in any
language. TypeScript has a first-class SDK (`@prometheus-agent/sdk`). Python
needs no SDK: the protocol fits in about 60 lines. Rust code can also plug in
**in process** by implementing the `Extension` trait.

Contents:

1. [Quickstart (TypeScript)](#1-quickstart-typescript)
2. [Configuring plugins](#2-configuring-plugins)
3. [A plugin without an SDK (Python)](#3-a-plugin-without-an-sdk-python)
4. [Wire protocol reference](#4-wire-protocol-reference)
5. [How the host treats plugins](#5-how-the-host-treats-plugins)
6. [In-process Rust extensions](#6-in-process-rust-extensions)
7. [Ideas for what to build](#7-ideas-for-what-to-build)

The repository ships two complete examples in `examples/plugins/`:
`ts-guard` (TypeScript and the SDK: a path guard plus a `json_valid`
predicate) and `py-lint` (one dependency-free Python file that adds a `lint`
step type).

---

## 1. Quickstart (TypeScript)

```sh
mkdir my-plugin && cd my-plugin
npm init -y && npm pkg set type=module
npm install @prometheus-agent/sdk      # zero runtime dependencies
npm install -D typescript @types/node
```

`src/index.ts`:

```ts
import { readFile } from "node:fs/promises";
import path from "node:path";
import { block, definePlugin } from "@prometheus-agent/sdk";

definePlugin({
  name: "hello",
  version: "0.1.0",
  systemPrompt: "Use `word_count` to count words in a file.",

  tools: {
    word_count: {
      description: "Count the words in `path`",
      sideEffect: "readonly",   // only looks: allowed anywhere in a chain
      observe: true,            // the output goes back to the model
      args: { type: "object", properties: { path: { type: "string" } }, required: ["path"] },
      async run(args, ctx) {
        const text = await readFile(path.resolve(ctx.workspace, String(args.path)), "utf8");
        return { output: String(text.split(/\s+/).filter(Boolean).length), exitCode: 0 };
      },
    },
  },

  predicates: {
    // "expect": {"max_words": 500}
    max_words: {
      description: "The output has at most N words",
      check: (n: number, obs) => {
        const words = obs.output.split(/\s+/).filter(Boolean).length;
        return { passed: words <= n, got: `${words} words` };
      },
    },
  },

  beforeChain(chain) {
    if (chain.steps.some((s) => s.do === "shell" && String(s.cmd).includes("rm -rf /"))) {
      return block("refusing to run rm -rf /");
    }
    // returning nothing lets the chain run
  },

  commands: {
    hello: { description: "Say hello", run: (args) => `hello ${args || "world"}` },
  },

  events: ["chain_finished"],
  onEvent(event, ctx) {
    if (event.event === "chain_finished") ctx.log("info", `chain ${event.report.chain_id}: ${event.report.outcome.type}`);
  },
});
```

Build it with `npx tsc`, then register it (next section). The model now sees
`word_count` and `max_words` in its system prompt and can write:

```json
{"id": "s4", "do": "word_count", "path": "README.md", "expect": {"max_words": 500}}
```

### SDK reference

`definePlugin(def)` starts the JSON-RPC loop on stdin/stdout and returns
`{ server, done }`. It also routes `console.log/info/debug` to stderr so that
stray logging cannot corrupt the protocol stream. `runPlugin(def, { input,
output })` does the same on any streams (useful in tests), and `PluginServer`
is the transport-free core.

| Field | Meaning |
| --- | --- |
| `name`, `version` | Shown in logs and notices. The host identifies the plugin by the `name` in its config. |
| `systemPrompt` | A string, or `(ctx) => string`, which is evaluated after `initialize` so it can depend on settings. |
| `tools.<name>` | `description`, `sideEffect` (`readonly` / `reversible` / `compensable` / `irreversible`; default `compensable`), `observe`, `args` (a JSON schema), and `run(args, ctx)`, which returns a string or `{output, exitCode}`. |
| `predicates.<name>` | `description`, `appliesTo` (step kinds), and `check(arg, observation, ctx)`, which returns a boolean or `{passed, expected?, got?}`. |
| `commands.<name>` | `(args, ctx) => string`, or `{description, run}`. |
| `beforeChain(chain, ctx)` | Return nothing to continue, `block(reason)`, or `replace(newChain)`. |
| `failClosed` | If true and `beforeChain` crashes or times out, the host blocks the chain instead of letting it through. Use this for guards. |
| `events`, `onEvent` | The event names to receive (default `["*"]` when `onEvent` is set). |
| `onInitialize`, `onShutdown` | Lifecycle hooks. |

`ctx` gives you `workspace` (absolute; it is also the process cwd), `config`
(this plugin's settings from the host), `host`, `log(level, message)` (written
to the plugin log), and `notice(message, level?)` (shown in the UI).

If a handler throws, the host receives a JSON-RPC error: for a tool, the step
errors (a surprise); for a predicate, it fails. The plugin keeps running.

Helpers: `block`, `replace`, `proceed`, `stepPaths(step)` (the paths a step
names), `isBuiltinStep(step)`, and `RpcError(code, message)` for custom error
codes. Every protocol type is exported: `Chain`, `Step`, `Expect`, `Event`,
`EventOf<"surprise">`, `Observation`, `ToolSpec`, `PredicateResult`,
`HookDecision`, `ChainReport`, and so on.

The SDK works on Node 18 or later and on Bun. For a quick start without a
build step, `command = "bun"` with `args = ["src/index.ts"]` works too.

---

## 2. Configuring plugins

Add plugins to `~/.prometheus/config.toml` (global) or
`<workspace>/.prometheus/config.toml` (project):

```toml
[[plugins]]
name = "ts-guard"
command = "node"
args = ["examples/plugins/ts-guard/dist/index.js"]
env = { TS_GUARD_PROTECTED = ".env,secrets/**,infra/prod/**" }

[[plugins]]
name = "py-lint"
command = "python"
args = ["examples/plugins/py-lint/py_lint.py"]

[[plugins]]
name = "experimental"
command = "bun"
args = ["plugins/experimental.ts"]
enabled = false
```

- The plugin's cwd is the workspace root. A `command` that contains a path
  separator is resolved relative to the workspace. On Windows, bare names
  also resolve `.cmd` and `.bat` shims (`npx`, `tsx`, ...).
- The host passes `env` plus `PROMETHEUS_PLUGIN` (the plugin's name),
  `PROMETHEUS_WORKSPACE` and `PROMETHEUS_PROTOCOL`.
- Settings: `initialize` carries a `config` object for the plugin. Hosts
  embedding `prometheus-plugin` fill it from `HostOptions::settings`. With
  the stock config file, use `env` for settings (as `ts-guard` does with
  `TS_GUARD_PROTECTED`).
- Logs: the plugin's stderr, its `log` messages and host diagnostics go to
  `<workspace>/.prometheus/logs/plugins/<name>.log`. Look there first when a
  plugin misbehaves.

---

## 3. A plugin without an SDK (Python)

`examples/plugins/py-lint/py_lint.py` is a complete plugin in one file with no
dependencies. Its core is:

```python
import json, sys

def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()                      # one message per line, flushed

def initialize(params):
    return {
        "name": "py-lint", "version": "0.1.0", "protocol": 1,
        "tools": [{
            "name": "lint", "description": "Lint files; exit 0 when clean",
            "args_schema": {"type": "object", "properties": {"paths": {"type": "array"}}},
            "side_effect": "readonly", "observe": True,
        }],
        "system_prompt": 'Use {"do": "lint", "paths": [...], "expect": {"exit": 0}} after editing.',
    }

def run_tool(params):
    output, code = lint(params["args"].get("paths", ["."]))
    return {"output": output, "exit_code": code}

METHODS = {"initialize": initialize, "run_tool": run_tool, "shutdown": lambda p: None}

for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("id") is None:
        continue                            # a notification; we subscribed to none
    try:
        send({"jsonrpc": "2.0", "id": msg["id"], "result": METHODS[msg["method"]](msg.get("params") or {})})
    except KeyError:
        send({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "unknown method"}})
```

Rules for hand-written plugins:

- Write **only protocol messages** to stdout, one JSON object per line, and
  flush after each one. Log to stderr; the host saves stderr to the plugin
  log.
- Read and write UTF-8. Python on Windows needs
  `sys.stdin.reconfigure(encoding="utf-8")`.
- Answer methods you do not implement with error `-32601`. If you omit
  `hooks` from your `initialize` answer, the host tries `before_chain` once,
  and after a `-32601` it never sends it again.
- Requests may arrive before earlier ones are answered. You may answer them
  in any order, or one at a time; the host matches answers by `id`.

---

## 4. Wire protocol reference

The transport is JSON-RPC 2.0 over the plugin's stdin (host to plugin) and
stdout (plugin to host). Each message is one line of UTF-8 JSON ending in
`\n`. Requests carry a numeric `id`. Notifications carry none. The current
protocol version is **1**.

All types use the serde JSON shapes of the `prometheus-protocol` crate. The
SDK's `src/types.ts` mirrors them field for field.

### Host to plugin

| Method | Kind | Params | Result |
| --- | --- | --- | --- |
| `initialize` | request | `{protocol: 1, workspace, config, host: {name, version}}` | `InitializeResult` |
| `event` | notification | `{event: Event}` (only subscribed names) | none |
| `before_chain` | request | `{chain: Chain}` | `HookDecision` |
| `run_tool` | request | `{tool, args, workspace}` | `{output, exit_code?}` |
| `check_predicate` | request | `{name, arg, observation: Observation}` | `PredicateResult` |
| `run_command` | request | `{name, args: string}` | `{output}` |
| `shutdown` | request | `null` | `null`; the host then closes stdin |

`InitializeResult`:

```jsonc
{
  "name": "ts-guard",                 // informational; the config name is authoritative
  "version": "0.1.0",
  "protocol": 1,                      // optional; a different number is rejected
  "tools": [ToolSpec],                // [] if none
  "predicates": [PredicateSpec],
  "commands": ["guard", {"name": "deploy", "description": "Ship it"}],
  "system_prompt": "…",               // optional
  "events": ["chain_finished"],       // ["*"] for all; [] or absent for none
  "hooks": ["before_chain"],          // optional; see below
  "fail_closed": false                // optional; true blocks chains when before_chain fails
}
```

- `ToolSpec`: `{name, description, args_schema, side_effect, observe}`.
  `side_effect` is one of `readonly`, `reversible`, `compensable` or
  `irreversible`, and also accepts `read_only` and `read-only`. It defaults
  to `compensable`.
- `PredicateSpec`: `{name, description, applies_to: StepKind[]}`.
- `Event`: tagged by `event`, e.g.
  `{"event": "surprise", "chain_id": "c3", "step_id": "s2", "expected": "exit 0", "got": "exit 1"}`.
- `HookDecision`: `{"decision": "continue"}`,
  `{"decision": "replace", "chain": Chain}` or
  `{"decision": "block", "reason": "…"}`. `null` also means continue.
- `Observation`: `{kind, output, exit_code, applied, lines_changed, workspace, path, junit_reports}`.
  `output` is the step's full, untruncated output. `path` is the step's own
  path, if it has one.
- `run_tool` args are every field of the step object except `id`, `do` and
  `expect`. If the step has a `timeout_secs` arg, the host also uses it to
  raise its own time limit for that call.

The host accepts short forms of some answers. `run_tool` and `run_command`
may return a bare string. `check_predicate` may return a bare boolean or
`{passed, expected?, got?}`, and the host fills in `name` and `expected`.

### Plugin to host

| Method | Kind | Params |
| --- | --- | --- |
| `log` | notification | `{level: "trace"\|"debug"\|"info"\|"warn"\|"error", message}`: written to the plugin log |
| `notice` | notification | `{level: "info"\|"warn", message}`: shown in the UI as `[plugin] message` |

If either is sent as a request (with an `id`), the host answers `null`. The
host answers any other request with `-32601`.

### Error codes

| Code | Meaning |
| --- | --- |
| `-32700` | Parse error (the line was not JSON) |
| `-32601` | Method not found |
| `-32602` | Invalid params (for example an unknown tool name) |
| `-32000` | A handler threw (the SDK's code) |

### Example session

```text
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol":1,"workspace":"/src/app","config":{},"host":{"name":"prometheus","version":"0.1.0"}}}
← {"jsonrpc":"2.0","method":"log","params":{"level":"info","message":"ready"}}
← {"jsonrpc":"2.0","id":1,"result":{"name":"py-lint","protocol":1,"tools":[{"name":"lint","description":"…","side_effect":"readonly","observe":true}]}}
→ {"jsonrpc":"2.0","id":2,"method":"run_tool","params":{"tool":"lint","args":{"paths":["src"]},"workspace":"/src/app"}}
← {"jsonrpc":"2.0","id":2,"result":{"output":"src/a.py:3:9: W291 trailing whitespace\n1 issue in 4 files checked","exit_code":1}}
→ {"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}
← {"jsonrpc":"2.0","id":3,"result":null}
   (host closes stdin; the plugin exits)
```

---

## 5. How the host treats plugins

`prometheus-plugin`'s `PluginHost` starts every enabled plugin at the same
time. It sends `initialize`, waits up to 10 s by default, and wraps each
plugin that answers as an `Arc<dyn Extension>`. The agent then treats
plugins and in-process extensions the same way.

**Timeouts.** The defaults are: handshake 10 s, `before_chain` and
`check_predicate` 10 s, `run_tool` 300 s (a step's `timeout_secs` can raise
it), `run_command` 120 s, and shutdown 3 s. They are configurable in
`HostOptions::timeouts`.

**Crash isolation.** A plugin that exits, closes stdout or misses a deadline
is **disabled**. In-flight and later calls fail at once with a clear error,
the process is killed, and a warning notice appears in the UI. The agent
keeps running. A tool step on a disabled plugin errors and counts as a
surprise. A predicate on a disabled plugin fails. A disabled plugin's
`before_chain` lets the chain through, unless the plugin declared
`fail_closed`, in which case the chain is blocked with a reason the model
sees. Disabled plugins stay disabled until Prometheus restarts.

**Startup failures.** A plugin that cannot be spawned, fails its handshake
or speaks another protocol version is left out with a warning. The other
plugins load normally.

**Name clashes.** The built-in step types (`read`, `shell`, `edit`, `write`,
`finish`) and the built-in predicates (`exit`, `exit_nonzero`, `contains`,
`not_contains`, `matches`, `tests`, `applied`, `file_exists`,
`max_lines_changed`) are reserved. When two plugins register the same tool,
predicate or command, the plugin listed first in the config keeps it, and
the later plugin loses only that name, with a warning. Names must match
`[A-Za-z_][A-Za-z0-9_.-]*`.

**Misbehaviour.** If a plugin writes non-JSON to stdout, the host logs the
line and warns once. If a plugin stops reading its stdin, the host drops its
event notifications (with one warning) instead of blocking the agent.

**Order.** `host.extensions()` lists plugins in config order. The agent is
expected to run `before_chain` hooks in that order, each on the chain as
rewritten by the hooks before it, and to stop at the first block.

Embedding the host (for `prometheus-cli` and other front ends):

```rust
use prometheus_plugin::{HostOptions, PluginHost};

let host = PluginHost::start(&config.plugins, &workspace, HostOptions::default()).await;
host.forward_notices(event_sink.clone());          // plugin notices → Event::Notice
let mut extensions = my_rust_extensions;           // Vec<Arc<dyn Extension>>
extensions.extend(host.extensions());
for clash in prometheus_plugin::find_name_clashes(&extensions) {
    eprintln!("warning: {clash}");                 // clashes across Rust + plugins
}
// ... run the agent ...
host.shutdown().await;
```

---

## 6. In-process Rust extensions

To ship an extension inside the binary, or when you need zero IPC overhead,
implement `prometheus_protocol::Extension` directly. Every method has a
default, so implement only what you need:

```rust
use std::path::Path;
use async_trait::async_trait;
use prometheus_protocol::{
    Chain, Extension, HookDecision, Observation, PredicateResult, PredicateSpec, SideEffect, ToolOutput, ToolSpec,
};
use serde_json::{Map, Value};

pub struct CargoGuard;

#[async_trait]
impl Extension for CargoGuard {
    fn name(&self) -> &str { "cargo-guard" }

    fn system_prompt(&self) -> Option<String> {
        Some("Never edit Cargo.lock by hand; run cargo commands instead.".into())
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "crate_version".into(),
            description: "Print the version of crate `name` from Cargo.lock".into(),
            args_schema: serde_json::json!({"type": "object", "properties": {"name": {"type": "string"}}}),
            side_effect: SideEffect::ReadOnly,
            observe: true,
        }]
    }

    fn predicates(&self) -> Vec<PredicateSpec> {
        vec![PredicateSpec { name: "no_warnings".into(), description: "No `warning:` lines".into(), applies_to: vec![] }]
    }

    async fn before_chain(&self, chain: &Chain) -> HookDecision {
        let touches_lock = chain.steps.iter().any(|s| s.action.summary().ends_with("Cargo.lock"));
        if touches_lock { HookDecision::Block { reason: "Cargo.lock is generated".into() } } else { HookDecision::Continue }
    }

    async fn run_tool(&self, _tool: &str, args: &Map<String, Value>, ws: &Path) -> anyhow::Result<ToolOutput> {
        let name = args.get("name").and_then(Value::as_str).unwrap_or_default();
        let lock = tokio::fs::read_to_string(ws.join("Cargo.lock")).await?;
        let version = lock.split("[[package]]").find(|p| p.contains(&format!("name = \"{name}\"")))
            .and_then(|p| p.lines().find(|l| l.starts_with("version")))
            .unwrap_or("not found");
        Ok(ToolOutput { output: version.to_string(), exit_code: Some(0) })
    }

    async fn check_predicate(&self, name: &str, _arg: &Value, obs: &Observation) -> anyhow::Result<PredicateResult> {
        let n = obs.output.lines().filter(|l| l.starts_with("warning:")).count();
        Ok(if n == 0 { PredicateResult::pass(name, "no warnings", "") }
           else { PredicateResult::fail(name, "no warnings", format!("{n} warnings")) })
    }
}
```

Register it next to the plugins: `extensions.push(Arc::new(CargoGuard))`. An
in-process extension shares the agent's process: a panic or a blocking call
in it affects the agent, which is what plugins are isolated from.
`on_event` must return quickly. Spawn a task for slow work.

---

## 7. Ideas for what to build

- **MCP bridge.** Start an MCP server as a child process, list its tools in
  `initialize`, and forward `run_tool` to MCP `tools/call`. Every MCP tool
  becomes a step type the model can chain, with expectations like
  `{"contains": "\"status\": \"ok\""}`. Mark tools `readonly` or
  `irreversible` from the MCP tool annotations, so a destructive MCP call
  can never run in the middle of a chain.
- **Linters and formatters as step types.** Wrap `ruff`, `eslint`,
  `clippy`, `golangci-lint` or `hadolint` as `readonly`, `observe` tools that
  exit 0 when clean, so the model can write `{"do": "eslint", "paths":
  ["src"], "expect": {"exit": 0}}` without guessing CLI flags.
- **Deploy guards.** Use `before_chain` with `fail_closed: true` to block
  `kubectl`, `terraform apply` or `git push` outside allowed branches or
  hours, to require a ticket id in the chain `note`, or to replace `npm
  publish` with `npm publish --dry-run`.
- **Custom test predicates.** Examples: `coverage_at_least: 80` (parse
  `lcov` or coverage JSON), `snapshot_unchanged: "path"`, `bench_within:
  {"name": "parse", "pct": 5}`, `http_ok: "http://localhost:3000/health"`,
  `schema_valid: "openapi.yaml"`, `no_new_todos: true`.
- **Policy and safety.** Allow only certain hosts in shell commands, forbid
  edits outside `src/`, or cap the lines changed per chain for a junior
  repo.
- **Observability.** Subscribe to `chain_finished`, `surprise` and
  `task_finished` to stream run-ahead metrics (clean rate, turns saved, cost)
  to Prometheus/Grafana, Datadog or a Slack channel, or to write your own
  session replay.
- **Context providers.** A `systemPrompt` that injects team conventions, an
  ADR index or today's on-call notes, and a `docs_search` read-only tool
  backed by your internal docs.
- **Chain rewriters.** Expand a `make_release` step into its real steps,
  translate `pytest` into `python -m pytest` on machines without the shim,
  or pin `npm install` to `npm ci`.
