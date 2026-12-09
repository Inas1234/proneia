# Run-Ahead Agent Harness — Technical Specification

Dec 9, 2026 · @Mlinas

## Overview

The run-ahead harness lets any language model emit a short chain of actions, each with a machine-checkable expectation, and calls the model again only when an expectation fails. It targets fewer model calls per task than today's agent loop at the same solve rate, which makes agents both cheaper and faster.

**Problem.** Today's coding agents call the model once per tool action. In 13.5M GitHub Copilot coding-agent sessions, LLM calls and tool calls ran at a ratio near 1:1 ([Microsoft Research, 2026](https://www.microsoft.com/en-us/research/wp-content/uploads/2026/08/ghcp_traces-6.pdf)). Across 600 published trajectories, turn count explained 84% of the variance in log cost, while observation size explained 4% ([TurnCost, 2026](https://arxiv.org/pdf/2610.15093)).

**Thesis.** Many turns only confirm something the model already expected: the edit applied, the test passed, the file exists. If the model states that expectation up front, the harness can check it without a model call.

**Goals (v1)**

- At least 25% fewer model calls, 20% lower cost and 20% lower wall-clock time per task than a standard loop, with no meaningful drop in solve rate. These are targets to validate, not measured results.
- Works with any model that outputs text: frontier APIs, open-weight models, small local models. No fine-tuning required.
- Never worse than a standard loop: with chain length 1 it behaves exactly like one.
- Every chain runs against a checkpoint and can be rolled back.
- Uses the same tools as current coding agents: shell, read, edit, write.

**Non-goals (v1)**

- Training or fine-tuning models.
- Multi-agent orchestration.
- Browser or GUI actions.
- Domains other than coding. The design extends to them, but v1 is measured on coding tasks.

## Core concepts

The harness uses eight terms. The unit of cost is the turn; everything else exists to make turns rarer.

| Term | Definition |
| --- | --- |
| Turn | One model call. Cost and latency scale with the number of turns. |
| Step | One tool action: `shell`, `read`, `edit`, `write` or `finish`. |
| Expectation | A predicate on a step's result that the harness checks without a model, such as "exit code 0" or "output contains `1 passed`". |
| Chain | An ordered list of steps emitted in one turn. A chain of length 1 is a classic agent turn. |
| Observe step | A step whose output the model needs to see, such as a file read. Its output is buffered and returned when the chain ends. |
| Surprise | A failed expectation. It stops the chain and triggers the next turn. |
| Checkpoint | A snapshot of the workspace taken before each mutating step, used for rollback. |
| Notes | A short, persistent log with one line per surprise. It is the agent's long-term memory of how the codebase actually behaves. |

## Execution model

One turn produces one chain; the harness runs the chain to the end or to the first surprise, then calls the model again.

&#91;embedded content: run-ahead loop · one model call per chain\]

Only the highlighted box costs a model call. Every step inside the loop on the right runs in plain code; a `finish` step ends the task once its final checks pass.

**Rules**

1. **Validate before running.** The harness parses the chain and rejects it if any mutating step (`edit`, `write`, `shell` that changes files) lacks a real expectation. A rejected chain costs one turn and returns the validation error.
2. **Checkpoint before each mutating step.** The checkpoint id is recorded on the step.
3. **Run steps in order.** Each step's result is checked against its expectation right after it runs, in milliseconds, with no model call.
4. **Buffer observe steps.** Their outputs are held and returned together when the chain ends.
5. **Stop on the first surprise.** Remaining steps are skipped. The workspace is restored to the checkpoint before the failed step, unless the chain was marked `atomic`, in which case it is restored to the chain start.
6. **Return a compact result.** A clean chain returns one status line plus buffered observe outputs. A surprise returns a surprise report (see Surprise reports).
7. **Finish.** A `finish` step runs the task's final checks. If they pass, the task ends.

**Dependency rule.** A step that needs the content of an observe step cannot sit in the same chain. The model ends the chain at the observe step and continues next turn. In practice chains look like "read three files" or "edit, test, run full suite, finish".

**Limits.** Default 12 steps per chain and 10 minutes of wall-clock time per chain. A timeout counts as a surprise.

## Chain protocol

A chain is one JSON object. The same schema is delivered three ways (see Model adapter layer), so any model that can write JSON can drive the harness.

```json
{
  "note": "Fix login: session helper returns None for expired tokens",
  "atomic": false,
  "steps": [
    {"id": "s1", "do": "edit", "path": "src/auth.py",
     "find": "return session", "replace": "return session or refresh(token)",
     "expect": {"applied": 1}},
    {"id": "s2", "do": "shell", "cmd": "pytest tests/test_login.py -q",
     "expect": {"exit": 0, "contains": "passed"}},
    {"id": "s3", "do": "shell", "cmd": "pytest -q",
     "expect": {"exit": 0, "not_contains": "FAILED"}},
    {"id": "s4", "do": "finish", "summary": "Expired tokens now refresh before login"}
  ]
}
```

**Step types**

| `do` | Fields | Mutating | Expectation |
| --- | --- | --- | --- |
| `read` | `path`, optional `lines` | No | Optional; output returned to the model |
| `shell` | `cmd`, optional `observe: true` | Depends on command | Required unless `observe: true` |
| `edit` | `path`, `find`, `replace` | Yes | Required; `applied` defaults to 1 |
| `write` | `path`, `content` | Yes | Required; `file_exists` defaults to true |
| `finish` | `summary` | No | Runs the task's final checks |

**Field rules**

- `note` is one line of intent, kept in the log. Long reasoning stays out of the chain to save output tokens.
- `id` is any short string unique in the chain; surprise reports refer to it.
- `atomic: true` means all-or-nothing: on a surprise, every step in the chain is rolled back.
- Unknown fields are ignored, so the protocol can grow without breaking older models.

## Expectation language

An expectation is a small JSON object of predicates; all must hold for the step to pass. The set is deliberately small so every model can learn it from the prompt alone, and every check runs in plain code.

| Predicate | Applies to | Passes when | Example |
| --- | --- | --- | --- |
| `exit` | `shell` | Exit code equals the value | `{"exit": 0}` |
| `exit_nonzero` | `shell` | Exit code is not 0 (for expected failures) | `{"exit_nonzero": true}` |
| `contains` | `shell`, `read` | Output contains the string | `{"contains": "3 passed"}` |
| `not_contains` | `shell`, `read` | Output lacks the string | `{"not_contains": "Traceback"}` |
| `matches` | `shell`, `read` | Output matches the regex | `{"matches": "\\d+ passed"}` |
| `tests` | `shell` running a test runner | Named tests passed or failed as listed | `{"tests": {"pass": ["test_login"]}}` |
| `applied` | `edit` | The `find` text matched exactly this many times | `{"applied": 1}` |
| `file_exists` | any | Path exists (true) or not (false) | `{"file_exists": "build/app.js"}` |
| `max_lines_changed` | `edit`, `write` | Diff stays within the limit | `{"max_lines_changed": 20}` |

**Validation rules**

- Every mutating step needs at least one predicate. `{}` or a missing `expect` on a mutating step rejects the chain.
- Predicates check the full output; only the report to the model is truncated.
- `tests` uses parsers for pytest, Jest, Go test and JUnit XML in v1. Other runners fall back to `exit` and `contains`.
- Regexes run with a 100 ms timeout so a bad pattern cannot hang the harness.

**Expectation quality.** The harness logs, per model, how often chains finish without a surprise. This number drives adaptive chain length (see Model adapter layer) and is the main metric of how well a model predicts its own actions.

## Checkpoints and rollback

v1 checkpoints files with a hidden git ref, which takes milliseconds for a typical repository and needs nothing beyond git.

**v1 mechanism (files)**

1. At task start the harness creates a private ref namespace, `refs/runahead/<task-id>/`, in the workspace repository. Non-git workspaces get a shadow repository in a temp directory.
2. Before each mutating step it snapshots the working tree, untracked files included, through a temporary index: `GIT_INDEX_FILE=<tmp> git add -A`, then `git write-tree` and `git commit-tree`. The user's real index is never touched. The commit hash is stored under `refs/runahead/<task-id>/<chain>-<step>`.
3. On a surprise it restores the checkpoint before the failed step: `git read-tree` into the temporary index, `git checkout-index -a -f`, then removal of files that are not in the checkpoint tree. For `atomic` chains it restores the chain-start checkpoint.
4. At task end the namespace is deleted. The user's own branches, index and stash list are never modified.

Ignored paths (`.gitignore`, plus `node_modules`, virtual environments and build caches by default) are not checkpointed. Edits there are flagged as compensable side effects (see Side effects).

**v2 mechanism (processes and packages).** For steps that change installed packages, databases or running processes, v2 runs the workspace in a container with copy-on-write snapshots. Research sandboxes already reach millisecond-level checkpoint and rollback for whole sandboxes, including process state ([DeltaBox, 2026](https://arxiv.org/pdf/2605.22781)). The harness talks to the backend through one interface, `snapshot() -> id` and `restore(id)`, so backends can be swapped.

## Surprise reports and context

The context is built for prompt caching: a fixed prefix plus an append-only log of short entries. With caching, almost all input tokens are cache reads; the TurnCost study measured 98.6% of input tokens served from the prefix cache ([TurnCost, 2026](https://arxiv.org/pdf/2610.15093)). So each turn should be cheap to append to, and the number of turns is what matters.

**Context layout, in order**

1. **Stable prefix (cached, never changes during a task):** system prompt, chain protocol, tool list, repository map, and the Notes file from earlier sessions.
2. **Task:** the user's request.
3. **Append-only log:** per turn, the chain the model sent plus the harness result.

**Result of a clean chain** is one line plus any buffered observe outputs:

```text
chain c3: 4/4 steps as expected (edit s1, shell s2, shell s3, read s4)
--- s4 read src/session.py [1-80] ---
...file content...
```

**Result of a surprise** names the step, what was expected, what happened and the state the workspace is now in:

```text
SURPRISE in chain c4 at s2 (shell: pytest tests/test_login.py -q)
expected: exit 0, contains "passed"
got:      exit 1
output (last 40 of 212 lines, full output in .runahead/c4-s2.log):
  E   ImportError: cannot import name 'refresh' from 'src.session'
workspace: restored to before s2 (s1 edit kept)
not run: s3, s4
```

**Output limits.** Reported outputs are cut to the first 20 and last 40 lines. The full output goes to `.runahead/<chain>-<step>.log`, which the model can `read` if it needs more.

**Notes.** Each surprise also adds one line to `.runahead/notes.md`, for example `pytest tests/test_login.py: expected pass, got ImportError (refresh lives in src/tokens.py)`. Notes persist across sessions and load into the stable prefix of the next task, so the agent does not repeat the same wrong guess.

**Long tasks.** When the log passes a size threshold (default 60% of the model's context window), old observe outputs are masked and replaced by a one-line stub. Masking alone has halved agent cost while matching LLM summarization on solve rate ([Lindenbauer et al., 2025](https://arxiv.org/abs/2508.21433)), and it keeps the cached prefix intact.

## Model adapter layer

The harness needs one thing from a model: text that parses as a chain. Adapters deliver the chain schema in the strongest form each model supports, and adaptive chain length keeps weak models from doing worse than a standard loop.

**Delivery tiers**

| Tier | Models | How the chain is requested | Parse failure handling |
| --- | --- | --- | --- |
| A: native tool calling | Claude, GPT, Gemini, most current open-weight instruct models | One tool, `run_chain`, whose input schema is the chain schema | Tool call rejected, error returned, counts as a turn |
| B: structured output | APIs and local servers with JSON-schema or grammar-constrained decoding | Response format set to the chain schema | Rare; same as tier A |
| C: plain text | Any model | Prompt asks for one fenced `json` block | Tolerant parser (strips prose, fixes trailing commas), then one repair request |

**Adapter interface**

```python
class ModelAdapter(Protocol):
    tier: Literal["tool", "schema", "text"]
    supports_prompt_cache: bool
    context_window: int

    def complete(self, prefix: list[Message], log: list[Message]) -> str | ToolCall: ...
```

v1 ships adapters for the Anthropic API, OpenAI-compatible endpoints (which covers OpenAI, OpenRouter, vLLM, SGLang, Ollama and llama.cpp servers) and the Gemini API. Each adapter marks the end of the stable prefix as a cache breakpoint where the provider supports it.

**Adaptive chain length.** Each model starts with a maximum of 8 steps per chain. After every 5 chains the harness looks at the clean-chain rate (chains with no surprise):

- Above 70%: the maximum grows by 2, up to 12.
- Below 40%: the maximum halves, down to 1.
- At 1, the harness is a standard one-action-per-turn agent, so a model that predicts badly costs only the extra prompt tokens of the protocol.

Thresholds are starting values for tuning, stored per model so later tasks start from the learned setting.

**Prompt.** The system prompt holds the protocol, the expectation table and three worked examples: a clean chain, a chain that hits a surprise, and a chain that ends at an observe step. Writing a precise expectation is a skill current models were not trained for, so the examples carry most of the teaching.

## Side effects and safety

Running several steps without a model in between is only safe if every step can be undone or is harmless, so each step is classified before it runs and irreversible steps never run inside a multi-step chain.

| Class | Examples | Handling |
| --- | --- | --- |
| Read-only | `read`, `ls`, `grep`, `git diff`, most test runs | Runs freely |
| Reversible | `edit`, `write`, file moves and deletes in the workspace | Checkpoint before the step |
| Compensable | Package installs, local database migrations, edits in ignored paths | Allowed only inside the sandbox container; v1 logs them and v2 snapshots them |
| Irreversible | `git push`, deploys, network writes, sending messages, payments | Never inside a multi-step chain. Must be a chain of length 1, and needs approval under the user's permission policy |

**Classification.** Built-in steps carry their class. `shell` commands are matched against allow and deny pattern lists (for example `pytest*` is read-only, `git push*` is irreversible). Unmatched commands count as compensable, so they run only in the sandbox.

**Sandbox defaults.** Workspace mounted read-write, everything else read-only, network egress off unless the task enables it, and a 10-minute limit per chain.

**Permissions.** The harness reuses the usual coding-agent modes: ask before every mutating chain, ask only for irreversible steps, or fully autonomous inside the sandbox. Approving a chain approves all of its steps at once, which also means fewer interruptions for the user.

## Architecture

The harness has five components in its main loop and five supporting services. The executor and the expectation checker are new; the rest is what any agent harness already needs.

&#91;embedded content: components · main loop and supporting services\]

Each box maps to one module in v1. Only the model adapter calls a model; every other component is plain code, so a chain costs harness overhead in milliseconds plus the run time of its tools.

## Evaluation plan

The claim holds only if the run-ahead loop beats a standard loop on calls, cost and time with the same model, same tools and an unchanged solve rate. v1 measures that on SWE-bench Verified against mini-SWE-agent.

**Baseline.** mini-SWE-agent, a bash-only loop with one action per model call. Its published run with Claude Opus 4.6 resolved 75.6% of SWE-bench Verified, averaging about 29 model calls and $0.55 per task ([SWE-bench experiments](https://github.com/SWE-bench/experiments/tree/main/evaluation/verified/20260217_mini-v2.0.0_claude-4-6-opus)). The run-ahead arm reuses its prompts and tools and swaps only the loop.

**Setup**

- Tasks: a fixed random sample of 100 SWE-bench Verified tasks, the same for every arm.
- Models: one frontier API model, one open-weight coding model served with vLLM, and one small local model. Three models test the "any model" goal.
- Arms per model: baseline loop, and run-ahead with adaptive chain length.
- Prompt caching on in both arms, where the provider supports it.

**Metrics**

| Metric | Definition |
| --- | --- |
| Calls per task | Model calls, including rejected chains and repair requests |
| Cost per task | Billed USD, using cached and uncached input prices and output prices |
| Wall-clock per task | Task start to finish, model time plus tool time |
| Solve rate | Share of tasks resolved by the SWE-bench harness, with a 95% bootstrap interval |
| Clean-chain rate | Share of chains that ended without a surprise |
| Steps per chain | Mean and distribution |
| Output tokens per task | Tracked separately, since chains move tokens from input to output |

**Success criteria.** On at least two of the three models: calls per task down at least 25%, cost and wall-clock down at least 20%, and a solve-rate drop no larger than 2 points.

**Stop criteria.** If cost falls by less than 10% on every model, or solve rate drops more than 5 points on every model, the chain design gets reworked before any further build-out.

**Budget estimate.** About $55 per arm for the frontier model (100 tasks at about $0.55), so roughly $110 for both arms, plus GPU time for the open-weight runs.

## Prior art

Pieces of this design exist, but in a quick search no published harness combines multi-step chains, machine-checked expectations that gate execution, and checkpoint rollback for coding agents. The TurnCost authors state they know of no work aimed directly at redundant turns in coding agents ([TurnCost, 2026](https://arxiv.org/pdf/2610.15093)). A full literature review is still open (see Open questions).

| Work | What it does | Difference from run-ahead |
| --- | --- | --- |
| [CodeAct](https://openreview.net/pdf/83841e7b4f455993deefb892159741a71a9c6482.pdf) (2024) | Actions are Python code, so one turn can hold several operations; reported about 30% fewer turns | No expectations or rollback; the model reads all output every turn; measured on tool-use benchmarks, not as a coding harness |
| [ReWOO](https://arxiv.org/abs/2305.18323) (2023) | Plans all tool calls first, executes them without the model; 5x token efficiency on HotpotQA | Plans blind, with no checks mid-plan; built for question answering, not for editing code |
| [LLMCompiler](https://arxiv.org/pdf/2312.04511.pdf) (2023) | Plans function calls as a graph and runs them in parallel; up to 3.7x faster and 6.7x cheaper than ReAct | Function-calling tasks; replans on results rather than gating on predicted results |
| [Speculative Actions](https://arxiv.org/abs/2510.04371) (ICLR 2026) | A faster model guesses next actions and runs them early; commits when the guess matches | Cuts latency but spends extra model calls; run-ahead removes calls instead |
| [Aegis](https://arxiv.org/pdf/2508.19504) (2025) | The environment runs a likely next tool call early and bundles both results | Environment-side guess from usage statistics; no model-stated expectations |
| [Observation masking](https://arxiv.org/abs/2508.21433) (2025) | Hides old tool outputs; halves cost at a similar solve rate | Lowers cost per turn, not the number of turns; run-ahead uses it for long tasks |
| [DeltaBox](https://arxiv.org/pdf/2605.22781) (2026) and similar sandboxes | Millisecond checkpoint and rollback of whole agent sandboxes | Infrastructure; a candidate v2 checkpoint backend |

## Roadmap, risks and open questions

The build runs in four phases, and only a passed evaluation gate unlocks the full build-out. Durations are proposals.

&#91;embedded content: roadmap · 4 phases, 2 gates\]

If the evaluation gate fails, the stop criteria in the Evaluation plan apply before any Phase 2 work starts.

**Risks**

| Risk | Effect | Mitigation |
| --- | --- | --- |
| Models predict poorly and chains hit surprises often | Few turns saved | Adaptive chain length falls back to 1 step, which equals the baseline |
| Vague expectations such as `contains: ""` | Unsafe steps pass unchecked | Validator rejects empty and trivially true predicates |
| Chains raise output tokens, which cost more than input tokens | Savings shrink | Measure output tokens separately; keep `note` to one line |
| Mid-chain information is invisible to the model | It cannot react to an unexpected detail that still passes the check | Dependency rule ends chains at observe steps; tighter predicates |
| Expected-pass tests pass for the wrong reason | Wrong fixes land | Same exposure as today's agents; `finish` runs the full test suite |

**Open questions**

- [ ] Full literature review on expectation-gated execution before publishing claims of novelty
- [ ] Should a surprise keep earlier passed steps by default, or roll back the whole chain?
- [ ] Does one-step-per-turn fallback need its own prompt, or does the chain prompt with length 1 match baseline quality?
- [ ] Which predicates do models actually use, and is the v1 set too large or too small?
- [ ] Can a small fine-tune teach open models to write tighter expectations (Phase 3)?

## Sources

- [TurnCost: Turns, Not Observations (2026)](https://arxiv.org/pdf/2610.15093)
- [GitHub Copilot coding-agent traces, Microsoft Research (2026)](https://www.microsoft.com/en-us/research/wp-content/uploads/2026/08/ghcp_traces-6.pdf)
- [SWE-bench experiments: mini-SWE-agent with Claude 4.6 Opus](https://github.com/SWE-bench/experiments/tree/main/evaluation/verified/20260217_mini-v2.0.0_claude-4-6-opus)
- [The Complexity Trap: observation masking (2025)](https://arxiv.org/abs/2508.21433)
- [CodeAct: Executable Code Actions Elicit Better LLM Agents](https://openreview.net/pdf/83841e7b4f455993deefb892159741a71a9c6482.pdf)
- [ReWOO (2023)](https://arxiv.org/abs/2305.18323)
- [LLMCompiler (2023)](https://arxiv.org/pdf/2312.04511.pdf)
- [Speculative Actions (2025)](https://arxiv.org/abs/2510.04371)
- [Aegis (2025)](https://arxiv.org/pdf/2508.19504)
- [DeltaBox (2026)](https://arxiv.org/pdf/2605.22781)
