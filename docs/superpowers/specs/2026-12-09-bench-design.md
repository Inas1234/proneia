# `prometheus bench` — short design

Approved 2026-12-09.

## Intent

A snake game finished "really quick". We want numbers behind that: does the
run-ahead loop actually spend fewer model calls, tokens and seconds than a
standard one-action-per-call loop, without solving fewer tasks? It must be
cheap on a Claude subscription and finish in minutes, so it can be rerun often.
This is the small local stand-in for the spec's SWE-bench evaluation
(`docs/spec.md`, Evaluation plan), not a replacement for it.

## Goals

- One command, `prometheus bench`, compares run-ahead against baseline on a
  fixed task set with the same model, tools and prompt.
- Per task: passed?, model calls, input / cached / output tokens, cost (when
  known), wall time. Totals plus the run-ahead vs baseline delta in percent.
- Results saved as JSON so runs can be compared over time.

## Non-goals

- SWE-bench, Docker, other agents, statistical significance (one run per
  task per arm; this is a smoke-level signal).
- Any GUI task. Snake is checked through its logic module.

## Anti-goals

- Touching the user's workspace or learned chain caps. Every run gets a fresh
  temp copy and a throwaway Prometheus home.
- Runaway usage: hard caps per run.

## Approaches considered

1. **Run-ahead vs `--baseline` on a small local suite** — picked. The harness
   already has a baseline mode (one step per model call), so the only variable
   is the loop. Cheap, fast, repeatable.
2. SWE-bench Verified vs mini-SWE-agent — credible but needs Docker, hours and
   real money. Deferred to the spec's evaluation.
3. Head-to-head against other agents — realistic but noisy and hard to keep fair.

## Design

- **Subcommand** `prometheus bench` in `prometheus-cli` (new module `bench.rs`).
  Flags: `--model` (inherited global), `--tasks a,b` (subset),
  `--only run-ahead|baseline`, `--timeout <secs>` (default 300),
  `--max-calls <n>` (default 20).
- **Tasks**: 5 fixtures embedded in the binary (`include_str!`), each a few
  small Python files, a prompt, and `check.py` that exits 0 on success:
  `fix-bug`, `add-flag`, `rename`, `snake` (logic + tests, no GUI), `csv`.
- **Each run**: write the fixture to a new temp dir; build the agent in-process
  with a temp home, `persist(false)`, `baseline` per arm, `max_turns(max-calls)`,
  safety mode autonomous and an auto-approver; run the prompt under the
  timeout with a silent event sink (progress lines only); then run
  `python check.py` (falls back to `python3`, `py`) in the temp dir for pass/fail;
  read `agent.stats()`.
- **Output**: a plain table to stdout, totals and deltas, and
  `<workspace>/.prometheus/bench/<timestamp>.json`.
- **Budget**: default 5 tasks × 2 arms = 10 runs, each capped at 20 calls and
  5 minutes. Use `--model claude-code:sonnet` / `haiku` to spend less.

## Left to the builder

- Exact fixture contents, as long as each is solvable in a few steps and the
  check is deterministic.
- Progress line format.
