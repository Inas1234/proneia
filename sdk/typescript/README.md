# @prometheus-agent/sdk

Write [Prometheus](https://github.com/prometheus-agent/prometheus) plugins in
TypeScript. A plugin can add step types the model can chain, expectation
predicates, `before_chain` hooks that inspect, rewrite or block a chain,
slash commands, system-prompt text, and event observers.

- Zero runtime dependencies.
- Node 18 or later, and Bun.
- Full types for every protocol shape: `Chain`, `Step`, `Expect`, `Event`,
  `Observation`, `ToolSpec`, `PredicateResult`, `HookDecision`,
  `ChainReport`, and more.

```sh
npm install @prometheus-agent/sdk
```

## Example

```ts
import { block, definePlugin } from "@prometheus-agent/sdk";

definePlugin({
  name: "shout",
  version: "0.1.0",
  systemPrompt: "Use `shout` to upper-case text.",
  tools: {
    shout: {
      description: "Upper-case `text`",
      sideEffect: "readonly",
      observe: true,
      args: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
      run: ({ text }) => String(text).toUpperCase(),
    },
  },
  predicates: {
    is_upper: {
      description: "The output is all upper case",
      check: (_arg, obs) => obs.output === obs.output.toUpperCase(),
    },
  },
  beforeChain: (chain) => (chain.steps.length > 10 ? block("keep chains short") : undefined),
  commands: { shout: (args) => args.toUpperCase() },
  events: ["surprise"],
  onEvent: (e, ctx) => ctx.notice(`surprise: ${JSON.stringify(e)}`, "warn"),
});
```

Register the plugin in `.prometheus/config.toml`:

```toml
[[plugins]]
name = "shout"
command = "node"
args = ["plugins/shout/dist/index.js"]   # or: command = "bun", args = ["plugins/shout/src/index.ts"]
```

The model can now write
`{"id": "s2", "do": "shout", "text": "hi", "expect": {"is_upper": true}}`.

## API

| Export | Purpose |
| --- | --- |
| `definePlugin(def)` | Serve `def` on stdin/stdout, with `console.log` routed to stderr. Call it once in your entry file. |
| `runPlugin(def, { input, output, exitOnEnd, redirectConsole })` | The same on any streams (tests, embedding). |
| `PluginServer` | The transport-free protocol core: `await server.handle(message)` returns the response. |
| `block(reason)`, `replace(chain)`, `proceed()` | `beforeChain` results. Returning nothing also continues. |
| `RpcError(code, message)` | Throw it to send a specific JSON-RPC error code. |
| `stepPaths(step)`, `isBuiltinStep(step)` | Helpers for inspecting chains. |
| `normalizeSideEffect(s)` | `"read_only"` / `"readOnly"` → `"readonly"`. |
| Types | Everything in `src/types.ts`, e.g. `EventOf<"chain_finished">`. |

Each handler gets a `ctx` with `workspace`, `config` (settings from the
host), `host`, `log(level, message)` and `notice(message, level?)`. A tool's
`run` returns a string or `{ output, exitCode }`. A predicate's `check`
returns a boolean or `{ passed, expected?, got? }`. Errors thrown by a
handler become JSON-RPC errors; the plugin keeps running. Requests are
handled concurrently.

Set `failClosed: true` for guards. Then, if `beforeChain` crashes or hangs,
the host blocks chains instead of running them unchecked.

See [`docs/plugins.md`](../../docs/plugins.md) for the wire protocol, the
host's timeout and crash rules, a Python plugin without an SDK, and in-process
Rust extensions.

## Development

```sh
npm install
npm run build   # tsc → dist/
npm test        # node --test; also runs a plugin subprocess under Bun when bun is installed
```
