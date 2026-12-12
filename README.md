<p align="center">
  <img src="assets/icon.svg" width="120" alt="The Proneia icon: a gold triangle running ahead of a trail of chain steps">
</p>

<h1 align="center">Proneia</h1>

<p align="center">
  <a href="https://github.com/Inas1234/proneia/actions/workflows/ci.yml"><img src="https://github.com/Inas1234/proneia/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/Inas1234/proneia/releases/latest"><img src="https://img.shields.io/github/v/release/Inas1234/proneia?color=C6A25F" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-8EB8E5" alt="License: MIT OR Apache-2.0">
</p>

**A run-ahead coding agent.** The model writes a short chain of actions and
says what each one should produce. Proneia checks those predictions in
plain code and calls the model again only when one is wrong.

<p align="center">
  <img src="assets/demo.gif" alt="Proneia fixing a bug: a clean investigation chain, a fix whose full test run surprises and is rolled back, then a corrected chain that runs clean" width="900">
  <br>
  <sub><code>proneia demo</code>: a scripted replay through the real UI. No model is called and no files change.</sub>
</p>

Most agents call the model after every tool action, even when the action only
confirms what the model already expected: the edit applied, the test passed.
In Proneia each step carries an expectation, such as `{"exit": 0, "contains": "passed"}`.
The harness runs the chain and checks every expectation in milliseconds. It
stops at the first **surprise** and rolls the workspace back to a git
checkpoint. Only then does it ask the model again, with a compact report of
what was expected and what happened. The design is in [docs/spec.md](docs/spec.md).

*Proneia* means "forethought" in Greek.

## Quick start

Install `proneia` and its short alias `pm`:

```sh
# macOS and Linux
curl -LsSf https://github.com/Inas1234/proneia/releases/latest/download/proneia-cli-installer.sh | sh
```

```powershell
# Windows
powershell -ExecutionPolicy Bypass -c "irm https://github.com/Inas1234/proneia/releases/latest/download/proneia-cli-installer.ps1 | iex"
```

Prebuilt archives for each platform are on the
[releases page](https://github.com/Inas1234/proneia/releases). To build from
source instead, use Rust 1.89 or newer:
`cargo install --git https://github.com/Inas1234/proneia proneia-cli`.

Proneia needs `git` on your PATH for checkpoints. The `claude-code` models need
the [Claude Code](https://claude.com/claude-code) CLI, and `screenshot` steps
need Chrome or Chromium.

```sh
proneia demo                              # watch a scripted run; no model, no changes
proneia login                             # Claude subscription or API keys
proneia                                   # interactive session in the current directory
proneia -p "make the failing test pass"   # one task, then exit
```

### Models

| Spec | What it uses |
| --- | --- |
| `claude-code:opus` (default), `claude-code:sonnet`, … | Your **Claude Pro/Max subscription**, through your own signed-in [Claude Code](https://claude.com/claude-code) CLI (`claude -p`) |
| `claude-oauth:<model>` | Your Claude subscription called directly; unofficial, see below |
| `anthropic:claude-opus-5-5` | Anthropic API key (`ANTHROPIC_API_KEY` or `proneia login`) |
| `openai:gpt-5`, `openrouter:<model>` | OpenAI-compatible APIs |
| `ollama:qwen3:8b`, `vllm:…`, `llamacpp:…`, `lmstudio:…`, `sglang:…` | Local OpenAI-compatible servers |
| `gemini:gemini-3-pro` | Gemini API |

Proneia asks every model for the same chain format, in the strongest form
the model supports: native tool calling, then JSON-schema output, then plain
text with a forgiving parser. Any model that can write JSON can drive it.
Chain length adapts per model: when a model's predictions fail too often,
Proneia falls back to one step per call, the same as a classic agent.

**About the Claude subscription:** there are two ways to use a Pro/Max plan.

- `claude-code:<model>` (the default) runs the official Claude Code CLI,
  which you sign in to yourself with `claude auth login`. Proneia never sees
  your Claude login.
- `claude-oauth:<model>` (`proneia login claude-oauth`) is unofficial. It signs
  in with Claude Code's OAuth client and calls the API directly with your
  subscription tokens. Anthropic's terms let a consumer plan be used only by
  Claude Code and Claude.ai, and Anthropic may block or suspend accounts that
  use it this way. Use it at your own risk; an API key (`anthropic:`) is the
  supported alternative.

## In the session

<table>
  <tr>
    <td width="50%"><img src="assets/screenshots/welcome.png" alt="The welcome card: model, working directory, how to read the rail, and the last session in this repo"></td>
    <td width="50%"><img src="assets/screenshots/chain.png" alt="Two chains on the rail: a clean investigation, then a fix with line-numbered diffs while the full test suite streams"></td>
  </tr>
  <tr>
    <td><b>Start.</b> The welcome card shows the model, the repo and how to read the rail.</td>
    <td><b>Run ahead.</b> Each step shows its prediction. Steps turn gold as their checks pass.</td>
  </tr>
  <tr>
    <td><img src="assets/screenshots/surprise.png" alt="A surprise: the full test run fails, the atomic chain is rolled back, a note is saved, and a corrected chain is planned"></td>
    <td><img src="assets/screenshots/done.png" alt="The corrected chain runs clean and the Done card shows 4 model calls instead of 13"></td>
  </tr>
  <tr>
    <td><b>Surprise.</b> Expected vs got, the edits rolled back, a note saved, a new plan.</td>
    <td><b>Done.</b> 4 model calls instead of 13 for the whole fix.</td>
  </tr>
</table>

- **Chain rail**: the whole plan appears at once, with each step's prediction.
  Steps tick off as their checks pass. A surprise flares with expected vs got,
  and rolled-back steps show `↩ undone`.
- **Footer**: model calls used, calls saved compared with a one-step loop,
  clean-chain rate, chain cap, tokens and cost.
- **Approvals**: by default Proneia asks only before irreversible steps,
  such as `git push` or deploys. Those never run inside a multi-step chain.
  Change this with `[safety] mode`, or pass `--yolo` inside a sandbox.
- **Commands**: `/model`, `/cap <n>`, `/undo` (roll back the last chain),
  `/notes`, `/stats`, `/login`, `/help`, `/quit`, plus commands from plugins.
- **Notes**: each surprise adds a line to `.proneia/notes.md`. The next
  session loads it, so the agent doesn't repeat the same wrong guess.

## Benchmark

`proneia bench` runs five small coding tasks twice, once with run-ahead and
once in baseline mode, then prints model calls, tokens, cost and pass rate side
by side. Each run gets a throwaway directory, so your workspace is untouched.
Results are also saved to `.proneia/bench/<time>.json`.

```
proneia bench --model claude-code:sonnet
proneia bench --tasks fix-bug,csv --only baseline --timeout 120 --max-calls 10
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

- `proneia config --init` writes a starter `.proneia/config.toml`.
  Global defaults live in `~/.proneia/config.toml`. You can set the model,
  provider endpoints and prices, chain limits, final checks, safety patterns,
  the theme (`starlight`, `ember`, `ash`, `mono` or your own TOML) and extra system-prompt
  text.
- **Plugins in any language** talk JSON-RPC over stdio. They can add step
  types, expectation predicates, slash commands and system-prompt text,
  observe every event, and rewrite or block chains before they run. See
  [docs/plugins.md](docs/plugins.md), the TypeScript SDK in
  [sdk/typescript](sdk/typescript) and the examples in
  [examples/plugins](examples/plugins).
- **Rust**: every part sits behind a trait in `proneia-protocol`, so you
  can swap the checkpoint backend, the model adapter, the expectation checker
  or the whole executor. See [docs/architecture.md](docs/architecture.md).

## Layout

| Crate | Role |
| --- | --- |
| `proneia-protocol` | Shared types and traits: chains, expectations, events, extension points |
| `proneia-exec` | Runs chains: validate, classify, approve, checkpoint, run, check, roll back |
| `proneia-checkpoint` | Git checkpoints in hidden refs; never touches your index, branches or stash |
| `proneia-expect` | Predicates and parsers for pytest, Jest/Vitest, go test and JUnit |
| `proneia-models` | Claude (CLI and API), OpenAI-compatible and Gemini adapters, plus the tolerant parser |
| `proneia-core` | Agent loop, system prompt, adaptive chain length, notes, masking, sessions |
| `proneia-plugin` | JSON-RPC plugin host |
| `proneia-tui` | Inline terminal UI and themes ([design notes](docs/design/tui.md)) |
| `proneia-cli` | The `proneia` / `pm` binary |

Run the tests with `cargo test --workspace`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option. Contributions are accepted under the same
terms. Third-party code is credited in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
Security issues: see [SECURITY.md](SECURITY.md).
