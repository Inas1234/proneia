# Prometheus

**A run-ahead coding agent.** The model writes a short chain of actions and
says what each one should produce. Prometheus checks those predictions in
plain code and calls the model again only when one is wrong.

```
  ▸ c3  Refresh expired tokens and exempt refresh from rate limiting
    ✓ s1 edit  src/auth/session.py  1 match               ⟲   38ms
    ✓ s2 edit  src/auth/tokens.py   1 match               ⟲   38ms
    ✓ s3 edit  src/api/limits.py    1 match, ≤2 lines     ⟲   38ms
    ✓ s4 shell pytest -q            exit 0, no "FAILED"       6.4s
    ✓ s5 shell ruff check src       exit 0                    0.6s
    5/5 as expected · 4 turns saved · 8.0s
```

Most agents call the model after every tool action, even when the action only
confirms what the model already expected: the edit applied, the test passed.
In Prometheus each step carries an expectation, such as `{"exit": 0, "contains": "passed"}`.
The harness runs the chain and checks every expectation in milliseconds. It
stops at the first **surprise** and rolls the workspace back to a git
checkpoint. Only then does it ask the model again, with a compact report of
what was expected and what happened. The design is in [docs/spec.md](docs/spec.md).

*Prometheus* means "forethought" in Greek.

## Quick start

```sh
cargo install --path crates/prometheus-cli   # installs `prometheus` and the short alias `pm`
prometheus demo                              # watch a scripted run; no model, no changes
prometheus login                             # Claude subscription or API keys
prometheus                                   # interactive session in the current directory
prometheus -p "make the failing test pass"   # one task, then exit
```

### Models

| Spec | What it uses |
| --- | --- |
| `claude-code:opus` (default), `claude-code:sonnet`, … | Your **Claude Pro/Max subscription**, through your own signed-in [Claude Code](https://claude.com/claude-code) CLI (`claude -p`) |
| `anthropic:claude-opus-5-5` | Anthropic API key (`ANTHROPIC_API_KEY` or `prometheus login`) |
| `openai:gpt-5`, `openrouter:<model>` | OpenAI-compatible APIs |
| `ollama:qwen3:8b`, `vllm:…`, `llamacpp:…`, `lmstudio:…`, `sglang:…` | Local OpenAI-compatible servers |
| `gemini:gemini-3-pro` | Gemini API |

Prometheus asks every model for the same chain format, in the strongest form
the model supports: native tool calling, then JSON-schema output, then plain
text with a forgiving parser. Any model that can write JSON can drive it.
Chain length adapts per model: when a model's predictions fail too often,
Prometheus falls back to one step per call, the same as a classic agent.

**About the Claude subscription:** Anthropic's terms let a consumer Claude
plan be used only by Claude Code and Claude.ai. Prometheus therefore never
handles your Claude login and never impersonates Claude Code. It runs the
official CLI, which you sign in to yourself with `claude auth login` or
`prometheus login`.

## In the session

- **Chain rail**: the whole plan appears at once, with each step's prediction.
  Steps tick off as their checks pass. A surprise flares with expected vs got,
  and rolled-back steps show `↩ undone`.
- **Footer**: model calls used, calls saved compared with a one-step loop,
  clean-chain rate, chain cap, tokens and cost.
- **Approvals**: by default Prometheus asks only before irreversible steps,
  such as `git push` or deploys. Those never run inside a multi-step chain.
  Change this with `[safety] mode`, or pass `--yolo` inside a sandbox.
- **Commands**: `/model`, `/cap <n>`, `/undo` (roll back the last chain),
  `/notes`, `/stats`, `/login`, `/help`, `/quit`, plus commands from plugins.
- **Notes**: each surprise adds a line to `.prometheus/notes.md`. The next
  session loads it, so the agent doesn't repeat the same wrong guess.

## Benchmark

`prometheus bench` runs five small coding tasks twice, once with run-ahead and
once in baseline mode, then prints model calls, tokens, cost and pass rate side
by side. Each run gets a throwaway directory, so your workspace is untouched.
Results are also saved to `.prometheus/bench/<time>.json`.

```
prometheus bench --model claude-code:sonnet
prometheus bench --tasks fix-bug,csv --only baseline --timeout 120 --max-calls 10
```

Tasks are `fix-bug`, `add-flag`, `rename`, `snake` and `csv`. It needs Python
on your PATH and a signed-in model.

Bench runs are autonomous: every shell command the model writes is approved
automatically and runs **unsandboxed, as your user**. Only file edits and the
working directory are confined to the throwaway directory; a command can still
read or change anything else your account can. Run it inside a VM or container
if that matters to you.

From your config, bench keeps only `model`, `thinking` and `providers`;
everything else (final checks, chain limits, prompt additions) uses the
defaults, so runs stay comparable. The delta line compares only tasks that
both arms passed and finished on their own.

## Configure and extend

- `prometheus config --init` writes a starter `.prometheus/config.toml`.
  Global defaults live in `~/.prometheus/config.toml`. You can set the model,
  provider endpoints and prices, chain limits, final checks, safety patterns,
  the theme (`ember`, `ash`, `mono` or your own TOML) and extra system-prompt
  text.
- **Plugins in any language** talk JSON-RPC over stdio. They can add step
  types, expectation predicates, slash commands and system-prompt text,
  observe every event, and rewrite or block chains before they run. See
  [docs/plugins.md](docs/plugins.md), the TypeScript SDK in
  [sdk/typescript](sdk/typescript) and the examples in
  [examples/plugins](examples/plugins).
- **Rust**: every part sits behind a trait in `prometheus-protocol`, so you
  can swap the checkpoint backend, the model adapter, the expectation checker
  or the whole executor. See [docs/architecture.md](docs/architecture.md).

## Layout

| Crate | Role |
| --- | --- |
| `prometheus-protocol` | Shared types and traits: chains, expectations, events, extension points |
| `prometheus-exec` | Runs chains: validate, classify, approve, checkpoint, run, check, roll back |
| `prometheus-checkpoint` | Git checkpoints in hidden refs; never touches your index, branches or stash |
| `prometheus-expect` | Predicates and parsers for pytest, Jest/Vitest, go test and JUnit |
| `prometheus-models` | Claude (CLI and API), OpenAI-compatible and Gemini adapters, plus the tolerant parser |
| `prometheus-core` | Agent loop, system prompt, adaptive chain length, notes, masking, sessions |
| `prometheus-plugin` | JSON-RPC plugin host |
| `prometheus-tui` | Inline terminal UI and themes ([design notes](docs/design/tui.md)) |
| `prometheus-cli` | The `prometheus` / `pm` binary |

Run the tests with `cargo test --workspace`.
