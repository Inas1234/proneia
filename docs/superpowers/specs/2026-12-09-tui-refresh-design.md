# TUI refresh: design

Status: approved by the owner 2026-12-10. Visual source of truth:
[`docs/design/mockups/tui-redesign.html`](../../design/mockups/tui-redesign.html)
(frames 1–7, prose treatment **A**). Where this doc and the mockup disagree,
this doc wins (it records the owner's later decisions).

## Intent

The owner wants Prometheus to look and feel like a real coding terminal
agent, in the family of Claude Code and Pi, instead of "a text bar and some
basic stuff". Two specific complaints drove the revision:

1. The model's own prose is hard to find when a scrollback is full of chain
   rails.
2. There is no visible, switchable permission mode (ask / auto / bypass).

The model name should also read as the real model ("Opus 5.5"), not the alias
("opus") or the raw spec ("claude-code:opus").

## Goals

- Framed, recognizable agent chrome: welcome card, framed input box, two
  status rows, framed approval prompts, framed Done card.
- The model's prose is the easiest thing to find on screen.
- Permission modes are first-class: visible at all times, switchable at
  runtime with shift+tab and `/mode`.
- The chain rail reads better than today (spine, diffs, stacked expected/got)
  and stays the visual centerpiece.
- Real model display names everywhere a model is shown.

## Non-goals

- A `plan` (read-only) mode. The owner declined it. The mockup's frame 7
  shows it; ignore that part.
- An `@` file picker. Drop the `@ files` hint from the key row.
- Full-screen / alternate-screen layout, side panels, multi-pane views.
- A big ASCII logo.

## Anti-goals (a failure even if it works)

- Painting background colors. The palette respects the user's terminal
  background; frames are drawn with box-drawing characters only.
- The chrome burying the rail, or the rail becoming louder than the prose.
- Anything that only works in truecolor or Unicode. `mono`, `ash`, 16/256
  color, `NO_COLOR` and ASCII glyphs must keep every state readable.
- Regressing print mode (`-p`), plain mode, or flicker-free redraws.

## Constraints

- Inline renderer: scrollback above, only the live region redraws
  (`screen.rs`). Committed lines are never touched again.
- `prometheus-protocol` takes additive changes only. Every crate other than
  `prometheus-cli` depends only on the protocol crate.
- Existing tests in `prometheus-tui` (and e2e tests in `prometheus-cli`)
  must keep passing or be updated deliberately where the layout changes.

## Approaches considered

| Approach | Trade-off | Verdict |
| --- | --- | --- |
| **Evolve the existing renderer** (`app.rs`, `rail.rs`, `screen.rs`): add frame/box helpers to `style.rs`, restyle each block | Keeps the tested diffing renderer, synchronized updates, Windows paste handling, themes and fallbacks. Work is mostly layout code. | **Chosen** |
| Port to ratatui with an inline viewport | Gets widgets for boxes and lists, but it is a rewrite of a working renderer. Its inline viewport is fixed-height and handles resizing and growing live regions poorly. Existing behavior and tests would have to be rebuilt. | Rejected |
| Full-screen alternate-screen app | Closest to some TUIs, but breaks the owner's "inline, not full-screen" decision and loses native scrollback. | Rejected |

For runtime permission modes:

| Approach | Trade-off | Verdict |
| --- | --- | --- |
| **Shared mode cell** read by the executor at approval time and written by the CLI/TUI | One source of truth. The executor's existing `approval_reason` and `starts_early` logic stays. The session log records what really happened. | **Chosen** |
| Executor always asks and the TUI's `Approver` auto-answers based on mode | No executor change, but every chain emits approval events, streamed early-start is lost in all modes, and the log is misleading. | Rejected |

## Design

### 1. Layout and the three voices

- **User message:** `›` at column 0 in accent, text bold, hanging indent 2.
- **Model prose (treatment A):** an ember `▲` (the existing `g.mark` glyph;
  ASCII fallback from the glyph table) at column 0, prose in `text` at
  column 2, wrapped lines hang at column 2. One blank line above and below
  each prose block. This applies to streamed partial prose in the live
  region too.
- **Rail:** indented at column 2 (chain header) and 4 (steps), as today.
- **Receding finished steps:** once a chain has finished, its step targets
  render in `muted`, step ids in `dim`. Gold predictions and the running
  step keep their weight. Prose must be the brightest text on screen.

### 2. Welcome card (frame 1)

Committed once, at launch, before the first prompt. (Today the header only
appears on `SessionStarted`, which fires inside `agent.run` after the first
message is echoed, and never on `--resume`; the CLI must now send model,
cwd, branch and last-session data at startup, before an agent exists.) A
rounded frame titled
`▲ prometheus <version>`.

- Left column: a one-sentence description of what Prometheus does;
  `model` (display name + route, see §6), `cwd` (home-shortened, with git
  branch in parentheses, see §7), `chain` ("up to N steps per model call").
- Right column: "Reading the rail" legend (pending, held, surprise, undone,
  in their real glyphs and colors) and "Last session here": the most recent
  session in `<ws>/.prometheus/sessions/` that has a `TaskFinished`, showing
  its summary (one line, truncated), "N model calls instead of M" and a
  relative time. Omit the block if there is none.
- The mockup's "Try …" line is a fixed, generic tip (builder's call on the
  wording); it is not inferred from the repo.
- Under ~80 columns, drop the right column; under ~50, drop the frame and
  fall back to today's three-line header.

### 3. Live region (frames 1–3)

Top to bottom:

1. Upper part (streamed prose, the running chain, notices) as today, with
   the new styling.
2. **Activity line** while busy: coal glyph, then "Running c2  step 3 of 5",
   or "thinking" / "writing a chain", elapsed time, and `esc to interrupt`
   right-aligned. This replaces the hint embedded in today's rule.
3. `queued` lines, as today.
4. **Input box:** a rounded frame the full usable width with `›` and the
   editor inside. Placeholder: "Describe a task, or type / for commands"
   when idle, "Type to queue a follow-up" while busy. Multi-line input grows
   the box. In bypass mode the frame is drawn in `surprise` (flare) and
   titled `! bypass runs everything without asking`.
5. **Status row 1:** model display name + route (muted), cwd + branch, and
   right-aligned `mode <name> (shift+tab)`; bypass renders as `! bypass` in
   flare.
6. **Status row 2:** the session ledger: `calls N`, savings bar,
   `saved N (P%)`, `clean P%`, `cap N`, `ctx P%`, tokens, then
   `? shortcuts` right-aligned. Before the first task it lists key hints
   instead (`enter send  alt+enter new line  / commands … ? shortcuts`).
   When the mode changes, this row shows the new mode's one-line
   description for ~3 s, then returns to the ledger. Footer hints and
   errors (`self.hint`) also use this row.

Segments drop by priority to fit, as `footer()` does today. Under ~70
columns both status rows fold into one (frame 6). When the screen is short,
the upper part gives way first, as today; the input box and status row 1 are
the last to go.

`?` on an empty input commits the Keys section of `/help` (no overlay).

### 4. Chain rail (frames 2, 4, 6)

- **Spine:** a `faint` `│` at column 2 on every step and detail row between
  the chain header and its summary. The summary row starts with `╰`. While
  the chain runs the spine stays open (no `╰`). The rollback marker `↩`
  takes the spine's place on its row. ASCII fallback: `|` and `\``.
- **Edit diffs:** under every `edit` step (pending, running and passed;
  shown before approval too), at the step's target column, render the
  `find` lines as removals (`−`, new role `diff_del`) and `replace` lines
  as additions (`+`, new role `diff_add`). Common leading/trailing lines may
  be shown as context with no sign. Cap at ~8 lines with "… N more lines".
  Undone and skipped edit steps drop their diff.
- **Line numbers (owner: yes):** diffs show a line-number column, also on
  pending diffs before approval. The executor is the source: it already
  reads files to apply edits, so for each `edit` step it locates the
  `find` text's first line before the step runs (after validation, before
  approval; in streamed mode, when the step is fed) and emits an additive
  event, e.g. `EditLocated { chain_id, step_id, line }`. Removal lines
  count up from `line`; addition lines count up from `line` too (as in the
  mockup). If the file is missing or the text is not found, no event is
  sent and the diff renders without the number column; the step's own
  predicate reports the failure as today.
- `write` steps show "new file, N lines" (or "overwrites, N lines") instead
  of a diff.
- **Surprise:** `expected` and `got` stacked on separate lines, labels
  aligned, the got-detail lines hanging under the value.
- **Narrow (< ~70 columns):** as today, the prediction moves to its own line
  under the target.
- **Savings bar:** one cell per model call (used = ember `▰`, saved = gold
  `▱`), capped at ~16 cells, falling back to today's proportional bar beyond
  that.

### 5. Prompts: approval, pickers, slash palette (frames 3, 5, 7)

- **Approval** replaces the input box with a rounded frame in `accent`,
  titled `Run chain c2?`. The body is today's summary line, then a choice
  list: `y Run it`, `a Run it, and switch to auto: chains that can be undone
  stop asking`, `n Don't run it`. Keys y/a/n answer directly; ↑↓ + Enter
  also work; Esc declines. A hint row under the frame replaces status row 2.
- **Meaning of `a` changes:** today `a` is "always run, for the rest of the
  session". New: in `ask` mode, `a` runs the chain and switches the session
  to `auto`. In `auto` the approval prompt (which only appears for
  irreversible steps) offers `y` and `n` only.
- **Slash palette:** opens under the input box when the input starts with
  `/`, replacing both status rows while open. Selected row marked with `›`
  and bold. Hint row: `↑ ↓ choose  tab complete  enter run  esc close`.
- **`/model` picker:** rows show display name, route, auth kind, and
  `current` on the active one (frame 5).
- **`/mode [ask|auto|bypass]`:** new built-in command. With no argument it
  opens a picker of the three modes with their one-line descriptions.

### 6. Model display names

- A function in `prometheus-models` maps a resolved model id to a display
  name: `claude-opus-5-5` → "Opus 5.5", `claude-sonnet-5-5` → "Sonnet 5.5",
  `claude-haiku-5-5` → "Haiku 5.5", dated ids (`…-20261201`) handled, older
  ids (`claude-opus-4-8` → "Opus 4.8"). Non-Claude models show their id
  as-is (e.g. `gpt-5.1`).
- **Route** shown beside it in muted: the provider name (`claude-code`,
  `claude-oauth`, `anthropic`, `openrouter`, …). The Done card and welcome
  card add the auth kind ("subscription" / "api key").
- **Resolution:** for `anthropic` and `claude-oauth`, the alias already
  resolves to an id in code (`anthropic.rs` `opus` → `claude-opus-5-5`).
  For `claude-code`, the CLI's `system/init` stream message carries the
  resolved `model` id; the adapter reads it on the first call. Until the
  first call, show the alias-based guess (`opus` → "Opus 5.5").
- Delivering it to the TUI: an additive protocol change (e.g. a
  `ModelResolved { spec, id, display }` event, or a display-name field the
  CLI passes to `tui.set_model`). Builder's call; it must update when
  `/model` switches.

### 7. Git branch and context usage

- **Branch:** the CLI reads `.git/HEAD` in the workspace (no `git`
  subprocess; detached HEAD shows a short sha; no repo shows nothing) at
  startup and after each task, and passes it to the TUI.
- **ctx %:** the last model request's input tokens (incl. cached) divided
  by the adapter's `context_window()`. The TUI already receives per-turn
  usage in `TurnFinished`; it only needs the window size, delivered with
  the model info (§6). Hidden until the first turn.

### 8. Permission modes

User-facing names map onto the existing `PermissionMode`:

| UI name | Config value | Behavior (unchanged) | One-line description |
| --- | --- | --- | --- |
| `ask` | `ask-mutating` | asks before any chain that mutates | "Asks before any chain that changes files or runs a command with effects." |
| `auto` | `ask-irreversible` (default) | asks only for irreversible steps | "Runs what it can undo. Asks only before steps that cannot be rolled back." |
| `bypass` | `autonomous` | never asks | "Never asks, even for steps that cannot be undone." |

- **Runtime switching:** the mode moves out of the executor's immutable
  config into a shared cell (e.g. an `Arc<AtomicU8>`-backed `ModeCell`
  type, added to `prometheus-protocol`). The CLI creates it from config,
  gives it to the executor (read at each `approval_reason` and
  `starts_early` call) and to the TUI (written by shift+tab, `/mode`, and
  `a`). A mode change takes effect from the next chain; a chain already
  waiting for approval is not re-evaluated.
- **Cycle:** shift+tab goes ask → auto → bypass → ask. Entering bypass from
  shift+tab or `/mode bypass` shows a confirm frame in flare (frame 7),
  `n Stay in auto` preselected, `y Bypass until this session ends`, Esc
  stays. Confirmation is asked once per session; after that, cycling into
  bypass is immediate.
- Starting in bypass via config or the existing `--yolo` flag
  (`prometheus-cli/src/lib.rs`, `settings()`) needs no confirm.
- Today the TUI keeps its own "always run" flag (`prometheus-tui/src/lib.rs`,
  "same as answering always"). It is replaced by the mode cell: answering
  `a` writes `auto` to the cell instead.
- Config keeps accepting the existing kebab-case values; accepting `ask`,
  `auto`, `bypass` as aliases is the builder's call.
- An additive `PermissionModeChanged { mode }` event goes to the session
  log so the log reflects what really happened. The session log is only
  fed through core's event fan-out during `agent.run`, so the executor
  emits this event when the mode it reads for a chain differs from the
  mode it used last.
- Print mode (`-p`) is unchanged.

### 9. Done card (frame 4)

`TaskFinished` commits a rounded frame titled `◆ Done`: the summary
(wrapped), a blank line, savings bar with "N model calls instead of M",
`P% saved`, then chains/clean, steps, tokens, model display name and auth
kind, wall time, and a `changed` row listing files touched by
`edit`/`write` steps that were not rolled back (collected from
`StepFinished`/`RolledBack` events in the TUI).

**Scope (owner: per task).** Every number on the card and the `changed`
row cover only the task that just finished. `TaskFinished.stats` is
cumulative for the session, so the TUI snapshots the last stats it saw when
a task starts (each submitted message, queued ones included, is its own
task) and the card shows the difference. Status row 2 keeps showing session
totals. "Last session here" on the welcome card shows the most recent
session's last task the same way: its `TaskFinished` stats minus the
previous `TaskFinished` in that session file (or zero).

### 10. Theme

- New roles `diff_add` `#A9C77D` (sage) and `diff_del` `#E08E7B` (clay),
  contrast 10.4 / 7.8 on `#0C0C0C`. Add 256 and 16-color fallbacks
  (16-color: `green` / `red`); `ash` uses grays with the signs carrying the
  meaning; `mono`: add = bold, del = dim.
- Frames use `faint` (welcome, input, Done), `accent` (approval) and
  `surprise` (bypass input and confirm).
- Box glyphs (`╭╮╰╯─│`) join the glyph set with ASCII fallbacks
  (`+ + + + - |`).
- Update `docs/design/tui.md` to describe the new layout, roles and glyphs.

## Left to the builder

- Exact column breakpoints, segment priorities, and truncation rules,
  following the mockup.
- Shape of the additive protocol pieces (§6, §7, §8), within "additive
  only".
- Fixed tip wording on the welcome card.
- Test strategy; at minimum, extend the existing `app.rs` unit tests to
  cover each frame's live region at 100 and 68 columns, in ember and mono,
  Unicode and ASCII, and the mode cycle / bypass confirm / `a` behavior.
- Whether `demo` mode gets updated to show the new chrome (it should, if
  cheap: it is how the owner sees the UI without a model).
