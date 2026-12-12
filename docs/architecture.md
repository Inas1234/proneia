# Proneia — architecture and build plan

Proneia is a CLI coding agent built on the run-ahead loop described in
[`spec.md`](spec.md). In each turn the model emits a **chain** of steps, and
each step carries a machine-checkable **expectation**. The harness runs the
chain in plain code and calls the model again only when an expectation fails,
which the spec calls a **surprise**. Every mutating step runs against a
checkpoint and can be rolled back.

*Proneia* is Greek for "forethought": the model states what it expects
before it acts.

## Decisions (from the owner)

| Topic | Decision |
| --- | --- |
| Language | Rust core, compiled to a single static binary. Builds as `proneia`, with the short alias `pm`. |
| Extensibility | Plugins run out of process and speak JSON-RPC 2.0 over stdio, so they can be written in any language. Proneia ships a TypeScript SDK and accepts in-process Rust `Extension`s. Prompts, predicates, tools, themes and safety lists can all be changed in TOML config. |
| Interface | Inline scrolling terminal output, like Pi or Claude Code. It is not a full-screen app. Each chain renders as a **live chain rail**: steps tick off as their predicates pass, a surprise flares, and rollbacks show as markers. A footer shows turns used and turns saved. |
| Theme | **Starlight**: a night-sky palette with soft sky and antique gold accents. Checks that pass shine gold, and surprises flare. `ember` (warm), `ash` (low-color) and `mono` themes are also included. |
| v1 providers | Claude subscription, Anthropic API key, OpenAI-compatible (OpenAI, OpenRouter, vLLM, SGLang, Ollama, llama.cpp, LM Studio), Gemini. |

### Claude subscription: how and why

Two paths exist, and the user picks one:

**`proneia login claude-oauth`** (default menu choice 1) runs Proneia's
own OAuth flow in `proneia-models/src/claude_oauth.rs`: PKCE, a localhost
callback on port 53692 with a paste fallback, and refresh against
`platform.claude.com`. Tokens are stored under the `claude-oauth` provider in
`~/.proneia/auth.json`, and `claude-oauth:<model>` is the Messages API adapter
with those tokens: `Authorization: Bearer`, the `claude-code-20250219` and
`oauth-2025-04-20` betas, a `claude-cli` user agent and a leading "You are
Claude Code" system block, refreshing the token when it expires. Like Pi, it
reuses Claude Code's OAuth client id, so consumer-plan accounts are subject to
Anthropic's terms for those tokens and may be blocked.

**The `claude-code` provider** drives the user's own, already signed-in
**Claude Code CLI** in its documented non-interactive mode. It calls `claude -p`
with built-in tools disabled, Proneia's own system prompt, and
`--json-schema` set to the chain schema, so Claude Code makes the model calls
with its own authentication and Proneia handles no token.
`proneia login claude-code` checks `claude auth status` and, if needed,
starts `claude auth login`.

The Anthropic API-key provider is the direct path when the user has API
credits.

## Crate map

Every crate depends only on `proneia-protocol`. The exception is
`proneia-cli`, which wires all the crates into the binary. Crates talk to
each other only through traits in the protocol crate, so each one can be built
and tested on its own against mocks.

```
proneia-protocol   shared types + traits (frozen; additive changes only)
  chain.rs            Chain, Step, Action (read/shell/edit/write/finish/custom)
  expect.rs           Expect (predicate set), Observation, PredicateResult
  validate.rs         structural validation (mutating steps need real predicates, ...)
  report.rs           StepReport, ChainReport, ChainOutcome
  event.rs            Event stream for UI/plugins/session log; SessionStats
  model.rs            ModelAdapter, ModelRequest/Response, Tier, Usage, StreamSink
  runner.rs           ChainRunner, ExpectationChecker, Approver, Cancel, RunContext
  checkpoint.rs       CheckpointBackend
  side_effect.rs      SideEffect classes + Classifier
  extension.rs        Extension trait (tools, predicates, hooks, commands)
  config.rs           Config (TOML), with defaults for everything
  schema.rs           chain JSON schema (run_chain tool input)

proneia-expect     BuiltinChecker: ExpectationChecker (exit, contains, matches, tests, applied, ...)
                      + test-runner parsers: pytest, Jest, Go test, JUnit XML
proneia-checkpoint GitCheckpoints: CheckpointBackend (hidden refs + temporary index; shadow repo for non-git dirs)
proneia-exec       Executor: ChainRunner. Validates, classifies, approves, checkpoints,
                      runs steps, checks expectations, stops on the first surprise, rolls back,
                      truncates output, writes logs, renders the model-facing result text
                      edits.rs: multi-edit (`edit` with `edits: [{find, replace, all?}]`, all
                      pairs or none) and the "rewrote N KB, M% unchanged" note on large writes;
                      procs.rs: background processes (`shell` + `background`, `logs`, `stop`),
                      killed as whole trees (Job Object / process group) on stop, cancel, exit
proneia-models     adapters: anthropic (API key), claude_code (subscription via CLI),
                      openai (OpenAI-compatible), gemini; parse.rs (tolerant chain parser);
                      registry.rs (provider:model -> adapter); auth.rs (stored keys, login)
proneia-core       Agent: turn loop, context building (stable prefix + append-only log),
                      system prompt + worked examples, adaptive chain length, notes,
                      observation masking, session persistence, config loading;
                      generate.rs: the parallel `generate` step (parts written by
                      concurrent side calls on a second adapter, metered via UsageMeter;
                      opt-in with `[agent] generate = true`)
                      skills.rs: skills in Claude Code's SKILL.md format (built-in
                      `skill-builder`, ~/.proneia/skills, .proneia/skills, .claude/skills);
                      names + descriptions in the prompt, the read-only `skill` step loads one,
                      `/skills` and `proneia skills` list/show/scaffold
proneia-plugin     PluginHost: spawns plugins, JSON-RPC over stdio, wraps each as an Extension
proneia-web        built-in `fetch` (URL -> readable markdown, full text saved under logs/web/)
                      and `search` (Brave Search / Tavily / SearXNG API the user configured),
                      offered as a read-only Extension; `[web]` in config.toml, keys from env vars
                      Claude models on the Anthropic API (anthropic, claude-oauth) search on
                      their own instead: the adapter adds the server-side `web_search` tool and
                      the `search` step is not offered; `[web] search = "<provider>"|"off"`
                      turns that off, as does `web_search = false` on the provider
proneia-browser    ScreenshotTool: the `screenshot` step, an in-process Extension. Starts a
                      headless Chrome/Chromium/Edge/Brave per shot and drives it over CDP
                      (WebSocket): waits for load + quiet network, captures, reports console
                      errors and failed requests; images reach the model via ToolOutput.images
proneia-mcp        McpHub: MCP connectors. Servers from `<ws>/.mcp.json` and `~/.proneia/mcp.json`
                      (`{"mcpServers": {...}}`, stdio `command` or streamable HTTP `url`), started
                      at session start; each tool becomes a step `<server>.<tool>` with an
                      `arguments` object (readOnlyHint / `readOnly` -> read-only, else
                      irreversible); `/mcp` and `proneia mcp` list, add, remove, enable, disable
proneia-tui        inline renderer: chain rail, streaming text, approvals, input line,
                      slash commands, footer, themes; `demo` replay mode
proneia-cli        `proneia` / `pm` binary: clap commands, wiring, run modes
sdk/typescript        @proneia-agent/sdk: definePlugin() for JSON-RPC plugins
examples/plugins/     example plugins (TypeScript + Python)
```

### Data flow of one task

```
user task ──▶ core::Agent ──(system prefix + log)──▶ ModelAdapter ──▶ chain JSON
                 ▲                                                        │
                 │  model_text (clean line / surprise report)             ▼
                 └──────────── exec::Executor (ChainRunner) ◀── before_chain hooks
                                 │ validate → classify → approve
                                 │ for each step: checkpoint → run → check → event
                                 │ stop on first surprise → restore checkpoint
                                 ▼
                         Event stream ──▶ tui (chain rail) / plugins / session log
```

**Streaming step execution.** With a tier-A model whose adapter streams the
tool input (`StreamSink::tool_input_delta`; today the Anthropic adapter),
the agent cuts each complete step object out of the `run_chain` JSON as it
arrives (`core/src/stream.rs`), normalizes it like the whole chain, emits
`ChainStepParsed` and feeds it to `ChainRunner::run_streamed`. The executor
starts steps while the model is still writing later ones, unless an approval
or a chain-rewriting extension (`Extension::rewrites_chains`) needs the whole
chain first. `finish` and irreversible steps always wait for the end. If the
finished chain fails validation, or the model call fails, the steps that ran
early are rolled back. `ChainParsed` with the whole chain follows when the
model is done.

**Images.** A tool can return images (`ToolOutput.images`; today the
`screenshot` step). The executor keeps them on the step's
`StepOutput.images`, which is never serialized, so events stay small; the
agent attaches them to the chain's `ChainResult` message (`images`, which is
saved in the session log so a resumed session still has them). Adapters send
them natively: Anthropic as image blocks inside the `tool_result`, OpenAI as
`image_url` parts in a user message after the `tool` message, Gemini as
`inlineData` parts in the function-response turn. Routes that cannot
(`claude-code`, or `images = false` on a provider) send a one-line note with
the saved path instead. Masking drops the images of old results and leaves
that note; more than 8 images in the log trigger it even below the context
threshold.

## Runtime files

| Path | Purpose |
| --- | --- |
| `~/.proneia/config.toml` | global config |
| `~/.proneia/auth.json` | stored API keys (owner-only permissions) |
| `~/.proneia/models.json` | learned adaptive chain length per model |
| `~/.proneia/AGENTS.md` | optional instructions for every project; in the system prompt before the project's |
| `<ws>/.proneia/config.toml` | project config (overrides global) |
| `<ws>/AGENTS.md`, else `<ws>/CLAUDE.md` | project instructions in the system prompt (40 KB cap with the user file; `agent.project_instructions = false` turns both off) |
| `~/.proneia/skills/<name>/SKILL.md` | user skills, offered in every project |
| `<ws>/.proneia/skills/<name>/SKILL.md`, `<ws>/.claude/skills/<name>/SKILL.md` | project skills (override user skills of the same name); `agent.skills = false` turns skills off |
| `<ws>/.mcp.json`, `~/.proneia/mcp.json` | MCP connectors (project entries override user ones of the same name) |
| `<ws>/.proneia/logs/mcp/<name>.log` | stderr of a stdio MCP server |
| `<ws>/.proneia/notes.md` | one line per surprise; loaded into the stable prefix |
| `<ws>/.proneia/logs/<chain>-<step>.log` | full step output |
| `<ws>/.proneia/logs/bg-<name>.log` | output of a background process (`shell` with `background`) |
| `<ws>/.proneia/logs/web/<host>-<hash>.md` | whole converted text of a `fetch` (`.json`/`.txt` for those) |
| `<ws>/.proneia/screenshots/shot-<ms>.png` | full-size PNG of each `screenshot` step |
| `<ws>/.proneia/sessions/<id>.jsonl` | event log, used for resume and replay |
| `refs/proneia/<task-id>/<chain>-<step>` | checkpoints (git) |

## Plugin protocol (JSON-RPC 2.0, newline-delimited, over stdio)

The host sends these to a plugin:

- `initialize {protocol: 1, workspace, config}` → `{name, version, tools: ToolSpec[], predicates: PredicateSpec[], commands: string[], system_prompt?: string, events?: string[]}`
- `event {event: Event}`, a notification sent only for the event names the plugin subscribed to (`["*"]` for all)
- `before_chain {chain}` → `HookDecision` (`{decision:"continue"} | {decision:"replace", chain} | {decision:"block", reason}`)
- `run_tool {tool, args, workspace}` → `{output, exit_code?}`
- `check_predicate {name, arg, observation}` → `PredicateResult`
- `run_command {name, args}` → `{output}`
- `shutdown`

A plugin can send these to the host:

- `log {level, message}`, a notification
- `notice {level, message}`, a notification shown in the UI

Types use the serde JSON shapes in `proneia-protocol`.

## Conventions for everyone building this

- Rust 2024 edition, stable toolchain. `cargo fmt` and `cargo clippy` must be clean for your crate.
- Use `anyhow` for application errors and `thiserror` for public error enums.
  Add no `unwrap()` outside tests.
- Run tests for **your crate only**:
  `CARGO_TARGET_DIR=target/<your-session-name> cargo test -p <crate>`.
  Your own target dir means builds running in parallel don't block on each
  other's lock.
- Only the owner edits a crate's files. Don't edit `proneia-protocol`. If you
  truly need a change there, write it up in your final report instead and use
  a local type meanwhile.
- Prefer the dependencies already declared. If you need a new one, add it to
  **your crate's** `Cargo.toml` with an explicit version (not
  `workspace = true`), and mention it in your report.
- Proneia must work on Windows, macOS and Linux. Shell steps run through
  `bash -c` when bash is on PATH (Git Bash on Windows), otherwise
  `powershell -NoProfile -Command` on Windows or `sh -c` elsewhere.
- Don't commit, switch branches or touch git state in this checkout. Many
  sessions share it.
