# TUI Refresh Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give Prometheus a framed, Claude-Code/Pi-style inline TUI with runtime permission modes, prominent model prose, line-numbered edit diffs and real model names.

**Architecture:** Evolve the existing inline renderer in `prometheus-tui` (no ratatui, no alt screen). New data reaches the TUI through additive protocol pieces: a shared `ModeCell`, two new events, and a default-method on `ModelAdapter`. The CLI wires the cell, model info, git branch and last-session data.

**Tech Stack:** Rust 2024 workspace, crossterm, tokio, serde.

**Spec:** `docs/superpowers/specs/2026-12-09-tui-refresh-design.md`. Visual reference: `docs/design/mockups/tui-redesign.html` (frames 1–7 and treatment A; ignore everything about `plan` mode and the `@ files` hint).

## Global Constraints

- Inline only: scrollback above, live region redraws (`screen.rs`). No alternate screen.
- `prometheus-protocol`: additive changes only. Other crates depend only on protocol, except `prometheus-cli`.
- Never paint a background color. Frames are box-drawing characters in a foreground role.
- Every state must read in `mono`, `ash`, 16/256 color, `NO_COLOR` and ASCII glyphs.
- Print mode (`-p`) and plain mode must behave as today.
- Test one crate with its own target dir: `CARGO_TARGET_DIR=target/<name> cargo test -p <crate>`.
- Mode names and descriptions (exact copy):
  - `ask` — "Asks before any chain that changes files or runs a command with effects."
  - `auto` — "Runs what it can undo. Asks only before steps that cannot be rolled back."
  - `bypass` — "Never asks, even for steps that cannot be undone."
- Diff colors: `diff_add` `#A9C77D` (16-color `green`), `diff_del` `#E08E7B` (16-color `red`).
- Placeholders: idle "Describe a task, or type / for commands"; busy "Type to queue a follow-up".

## Review Focus

1. **Edit whose `find` text is not in the file / file missing** → no `EditLocated` event, diff renders without numbers, nothing panics. Test in Task 2 and Task 6.
2. **Very long or many-line edits and CRLF files** → diff capped at 8 lines plus "… N more lines"; `\r` never reaches the terminal. Test in Task 6.
3. **Terminal under 50 / under 70 / under 80 columns and short terminals (10 rows)** → no row exceeds `usable_width`, input box and status row 1 survive, welcome card degrades. Tests in Tasks 7 and 9.
4. **Mode switched while a chain is waiting for approval or running** → takes effect from the next chain; current approval is not re-evaluated; no deadlock. Test in Task 2 and Task 8.
5. **Queued follow-ups** → each gets its own per-task Done card with correct deltas. Test in Task 9.

---

### Task 1: Protocol additions

**Files:**
- Modify: `crates/prometheus-protocol/src/config.rs` (PermissionMode helpers, `ModeCell`)
- Modify: `crates/prometheus-protocol/src/event.rs` (two variants)
- Modify: `crates/prometheus-protocol/src/model.rs` (`ModelAdapter::resolved_model`)
- Modify: `crates/prometheus-protocol/src/lib.rs` (re-export `ModeCell`)
- Modify: every exhaustive `match` on `Event` that stops compiling (at least `crates/prometheus-tui/src/app.rs::on_event`; add no-op arms there for now)

**Interfaces — Produces:**
- `impl PermissionMode { pub fn ui_name(self) -> &'static str /* "ask"|"auto"|"bypass" */; pub fn description(self) -> &'static str; pub fn next(self) -> PermissionMode /* ask→auto→bypass→ask */; pub fn from_ui_name(s: &str) -> Option<PermissionMode> /* accepts ui names and kebab config names */ }`
- `#[serde(alias = "ask")]` on `AskMutating`, `alias = "auto"` on `AskIrreversible`, `alias = "bypass"` on `Autonomous`.
- `#[derive(Clone, Debug)] pub struct ModeCell(Arc<AtomicU8>)` with `pub fn new(m: PermissionMode) -> Self`, `pub fn get(&self) -> PermissionMode`, `pub fn set(&self, m: PermissionMode)`.
- `Event::EditLocated { chain_id: String, step_id: String, line: u32 }` (1-based line where `find` starts).
- `Event::PermissionModeChanged { mode: PermissionMode }`.
- `ModelAdapter::resolved_model(&self) -> Option<String> { None }` (default method).

- [ ] **Step 1: Write failing tests** in `config.rs` tests: `mode_names_round_trip` (each mode: `from_ui_name(m.ui_name()) == Some(m)`; `from_ui_name("ask-irreversible") == Some(AskIrreversible)`; `from_ui_name("plan") == None`), `mode_cycle` (`AskMutating.next()==AskIrreversible`, `.next()==Autonomous`, `.next()==AskMutating`), `mode_cell_is_shared` (clone, set on one, get on other), `toml_accepts_mode_aliases` (`mode = "bypass"` parses to `Autonomous`).
- [ ] **Step 2:** `CARGO_TARGET_DIR=target/proto cargo test -p prometheus-protocol` → FAIL (missing items).
- [ ] **Step 3:** Implement the items above. Add no-op arms for the new events wherever a `match` on `Event` is exhaustive (`cargo check --workspace` finds them).
- [ ] **Step 4:** `cargo test -p prometheus-protocol` PASS; `CARGO_TARGET_DIR=target/check cargo check --workspace --all-targets` clean.
- [ ] **Step 5: Commit** `feat(protocol): mode cell, EditLocated and PermissionModeChanged events, resolved_model`

### Task 2: Executor reads the mode cell and locates edits

**Files:**
- Modify: `crates/prometheus-exec/src/executor.rs`
- Test: `crates/prometheus-exec/tests/executor.rs`

**Interfaces:**
- Consumes: `ModeCell`, `Event::EditLocated`, `Event::PermissionModeChanged` (Task 1).
- Produces: `Executor::with_mode(self, cell: ModeCell) -> Self`; `Executor::mode(&self) -> ModeCell` (a clone). Without `with_mode`, the cell is created from `config.safety.mode`.

- [ ] **Step 1: Write failing tests**: `mode_change_applies_to_next_chain` (cell starts `AskMutating`, a chain with an edit asks the approver; `cell.set(Autonomous)`; next chain does not ask), `mode_change_is_logged_once` (after the switch above, exactly one `PermissionModeChanged { mode: Autonomous }` is emitted, before the second chain's first step event; none when the mode did not change), `edit_located_before_approval` (file with `a\nb\nc\n`, edit `find: "b"`, mode `AskMutating`: `EditLocated { line: 2 }` is emitted before `ApprovalRequested`), `edit_located_skipped_when_missing` (find text absent and file absent: no `EditLocated`, chain still runs and the step's predicate reports as today), `edit_located_in_streamed_run` (via `run_streamed`, the event arrives before that step's `StepStarted`).
- [ ] **Step 2:** `CARGO_TARGET_DIR=target/pm-exec cargo test -p prometheus-exec` → FAIL.
- [ ] **Step 3:** Store `mode: ModeCell` and `last_mode: Mutex<Option<PermissionMode>>`; `approval_reason` and `starts_early` read `self.mode.get()`. At the start of each `run`/`run_streamed` chain, emit `PermissionModeChanged` if the mode differs from `last_mode` (record the first value silently). For each `edit` step, before approval (whole chain) or when the step is fed (streamed), read `workspace/path`, find the first occurrence of `find` (same matching rules the edit uses), compute `1 + count('\n')` before it, emit `EditLocated`. Ignore read errors.
- [ ] **Step 4:** Tests PASS, whole crate PASS.
- [ ] **Step 5: Commit** `feat(exec): runtime permission mode and EditLocated`

### Task 3: Model display names and resolved model

**Files:**
- Create: `crates/prometheus-models/src/display.rs` (+ `pub mod display;` and re-export `display_name`, `route_label` in `lib.rs`)
- Modify: `crates/prometheus-models/src/claude_code.rs` (store init `model`, implement `resolved_model`)
- Modify: `crates/prometheus-models/src/anthropic.rs` (implement `resolved_model` returning the resolved id; reuse the alias table at ~line 152 via a `pub fn resolve_alias(alias: &str) -> Option<&'static str>`)
- Modify: `crates/prometheus-core/src/agent.rs` (add `pub fn model(&self) -> Arc<dyn ModelAdapter>` if no accessor exists)

**Interfaces — Produces:**
- `pub fn display_name(id: &str) -> String` — Claude ids: `claude-<family>-<maj>-<min>[-<date>]` → `"<Family> <maj>.<min>"`, `claude-<family>-<maj>[-<date>]` → `"<Family> <maj>"`; bare aliases `opus|sonnet|haiku` → resolved via `resolve_alias` then mapped; anything else returned unchanged.
- `pub fn route_label(spec: &str) -> (String /* provider */, &'static str /* "subscription" | "api key" | "local" */)` — `claude-code`, `claude-oauth` → subscription; `anthropic`, `openai`, `openrouter`, `gemini` → api key; `ollama`, `llamacpp`, `lmstudio`, `vllm`, `sglang` → local; unknown → api key.

- [ ] **Step 1: Write failing tests** in `display.rs`: `claude_ids_get_display_names` (`claude-opus-5-5`→"Opus 5.5", `claude-sonnet-5-5-20261201`→"Sonnet 5.5", `claude-haiku-5-5`→"Haiku 5.5", `claude-opus-4-8`→"Opus 4.8", `claude-opus-5`→"Opus 5", `opus`→"Opus 5.5"), `other_ids_unchanged` (`gpt-5.1`→"gpt-5.1"), `routes` (`claude-code:opus`→("claude-code","subscription"), `anthropic:claude-opus-5-5`→("anthropic","api key"), `ollama:qwen3`→("ollama","local")). In `claude_code.rs` tests: `init_model_is_recorded` (feed `CHAIN_TURN`; `resolved_model() == Some("claude-haiku-5-5")`).
- [ ] **Step 2:** `CARGO_TARGET_DIR=target/pm-models cargo test -p prometheus-models` → FAIL.
- [ ] **Step 3:** Implement. `claude_code` keeps the last init `model` in a `Mutex<Option<String>>`.
- [ ] **Step 4:** PASS; `cargo check -p prometheus-core`.
- [ ] **Step 5: Commit** `feat(models): display names, route labels, resolved model`

### Task 4: Theme roles, box glyphs and the frame helper

**Files:**
- Modify: `crates/prometheus-tui/src/theme.rs` (roles `DiffAdd`, `DiffDel` in `Role` + `ALL` + `key()` "diff_add"/"diff_del"; entries in ember, ash, mono built-ins; glyphs)
- Create: `crates/prometheus-tui/src/frame.rs` (+ `pub mod frame;`)

**Interfaces — Produces:**
- `Glyphs` fields: `box_tl "╭"/"+"`, `box_tr "╮"/"+"`, `box_bl "╰"/"+"`, `box_br "╯"/"+"`, `box_h "─"/"-"`, `box_v "│"/"|"`, `spine "│"/"|"`, `spine_end "╰"/"\`"`, `diff_add "+"/"+"`, `diff_del "−"/"-"`.
- `pub fn boxed(t: &Theme, width: usize, border: Style, title: Option<Line>, body: &[Line]) -> Vec<Line>` — returns `body.len()+2` rows, each exactly `width` cells: top `╭─ <title> ─…╮` (or plain rule when no title), body rows `│ <line padded/truncated to width-4> │`, bottom `╰─…╯`.
- `pub fn boxed_rows_inner_width(width: usize) -> usize` (= `width - 4`).

- [ ] **Step 1: Write failing tests** in `frame.rs`: `boxed_rows_are_exact_width` (widths 20, 68, 100; every row's `width() == w`), `title_sits_in_top_border` (plain text of row 0 starts with `"╭─ Run chain c2? ─"`), `long_body_is_truncated_with_ellipsis`, `ascii_frame_uses_plus_and_dash` (with `Glyphs::ASCII`, row 0 starts with `"+- "`). In `theme.rs`: extend `builtins_parse_and_cover_every_role` to include the two roles.
- [ ] **Step 2:** `CARGO_TARGET_DIR=target/pm-tui cargo test -p prometheus-tui frame theme` → FAIL.
- [ ] **Step 3:** Implement. Ember `diff_add`/`diff_del` with the hexes above and ansi256 fallbacks; ash: `diff_add` = text gray, `diff_del` = dim gray; mono: add = bold, del = dim.
- [ ] **Step 4:** PASS (whole crate).
- [ ] **Step 5: Commit** `feat(tui): diff roles, box glyphs, frame helper`

### Task 5: Three voices

**Files:**
- Modify: `crates/prometheus-tui/src/app.rs` (`echo_user`, `stream_text`, `flush_stream`, `AssistantText` handling, `commit_markdown`, live partial prose in `render_live`)
- Modify: `crates/prometheus-tui/src/rail.rs` (receding finished chains)

**Interfaces — Produces:** `fn prose_lines(&self, rendered: Vec<Line>, first_of_block: bool) -> Vec<Line>` in `app.rs`: prefixes the first row of a prose block with `▲ ` (`g.mark`, `Role::Accent`) at column 0 and every other row with two spaces; markdown renders at `usable()-2`.

- [ ] **Step 1: Write failing tests** in `app.rs` tests: `user_message_is_bold_at_column_zero` (plain text starts `"› "`, span style of text is bold), `prose_block_starts_with_mark` (stream "Hello\nworld\n" → committed rows `"▲ Hello"`, `"  world"`), `mark_once_per_block_across_deltas` (deltas split mid-line still give one `▲`), `json_stream_has_no_mark` (existing json test still hidden), `finished_chain_recedes` (after `ChainFinished`, the committed passed-step target span uses `Role::Muted` style while the prediction keeps `Role::Pass`).
- [ ] **Step 2:** `cargo test -p prometheus-tui app::` → FAIL.
- [ ] **Step 3:** Implement. `ChainView::render` takes the finished state from `self.outcome.is_some()` to choose muted targets and dim ids.
- [ ] **Step 4:** PASS (whole crate; update existing assertions that encoded old indentation).
- [ ] **Step 5: Commit** `feat(tui): speaker mark for prose, bold user voice, receding rails`

### Task 6: Rail spine, diffs, stacked surprise, per-call bar

**Files:**
- Modify: `crates/prometheus-tui/src/rail.rs`
- Modify: `crates/prometheus-tui/src/app.rs` (`EditLocated` arm → `ChainView::edit_located`; `savings_bar`)

**Interfaces:**
- Consumes: `Event::EditLocated` (Task 1), glyphs and `Role::DiffAdd/DiffDel` (Task 4).
- Produces: `StepView { diff: Option<EditDiff>, line: Option<u32>, write_info: Option<String>, .. }`; `pub struct EditDiff { pub removed: Vec<String>, pub added: Vec<String>, pub context_before: Vec<String>, pub context_after: Vec<String> }`; `pub fn edit_diff(find: &str, replace: &str) -> EditDiff` (strip `\r`; common leading/trailing lines become context); `ChainView::edit_located(&mut self, step_id: &str, line: u32)`; `pub const DIFF_MAX_LINES: usize = 8`.

- [ ] **Step 1: Write failing tests** in `rail.rs`: `spine_runs_from_header_to_summary` (finished chain: every row between header and summary has `│` at col 2; summary row has `╰` at col 2), `running_chain_spine_stays_open` (no `╰`), `rollback_sits_on_spine` (rollback row has `↩` at col 2), `edit_diff_renders_with_line_numbers` (after `edit_located("s1", 47)`: rows contain `"48 −"`… and `"48 +"`… matching the mockup's numbering: context lines keep their own numbers, removed lines count from the first changed line, added lines restart at the same number), `edit_diff_without_location_has_no_numbers`, `diff_is_capped` (20-line replace → 8 diff rows + `"… 12 more lines"`), `crlf_is_stripped`, `undone_edit_drops_diff`, `write_step_shows_line_count` (`"new file, 3 lines"`), `surprise_stacks_expected_and_got` (rows `"expected  exit 0"`, `"got       exit 1"` at the target column, then detail rows hang under the value), `narrow_rail_with_diff_never_overflows` (width 40 and 68: every row `<= width`). In `app.rs`: `savings_bar_one_cell_per_call` (used 2, saved 3 → `"▰▰▱▱▱"`; used 10, saved 20 → 16 cells proportional).
- [ ] **Step 2:** FAIL.
- [ ] **Step 3:** Implement. Spine and ↩ at col 2; step rows keep col 4. Diff rows hang at `cols.prefix`; number column width = digits of the largest number. `savings_bar` uses one cell per call when `used+saved <= 16`.
- [ ] **Step 4:** PASS (whole crate).
- [ ] **Step 5: Commit** `feat(tui): rail spine, edit diffs with line numbers, stacked surprise`

### Task 7: Live region chrome: activity line, input box, status rows

**Files:**
- Create: `crates/prometheus-tui/src/status.rs` (status row builders)
- Modify: `crates/prometheus-tui/src/app.rs` (`render_live`, remove `footer` usage, `?` key)
- Modify: `crates/prometheus-tui/src/lib.rs` (new `Msg::SetSessionInfo`, `Tui::set_session_info`)

**Interfaces — Produces:**
- `#[derive(Clone, Debug, Default)] pub struct SessionInfo { pub model_display: String, pub route: String, pub auth: String, pub cwd: String, pub branch: Option<String>, pub context_window: Option<u32>, pub last_task: Option<LastTask> }` in `lib.rs` (re-exported); `LastTask` defined in Task 9 — add it here as `pub struct LastTask { pub summary: String, pub turns: u32, pub baseline: u32, pub age: String }`.
- `Tui::set_session_info(&self, info: SessionInfo)`; `App::set_session_info(&mut self, info: SessionInfo)`.
- `App` tracks `last_input_tokens: u64` from `TurnFinished.usage` (input + cached) → `ctx P%` when `context_window` is known.
- `pub fn status_row_1(t, w, info, mode: PermissionMode) -> Line`, `pub fn status_row_2(t, w, stats, cap, ctx_pct: Option<u32>, started: bool) -> Line` in `status.rs`.

- [ ] **Step 1: Write failing tests** in `app.rs`: `idle_live_region_layout` (100 cols: rows = box top, `│ ›  Describe a task…`, box bottom, status 1 containing `"Opus 5.5"`, `"claude-code"`, `"(main)"`, `"mode auto (shift+tab)"`, status 2 containing `"enter send"` and `"? shortcuts"`), `busy_shows_activity_line` (running chain c2 step 3 of 5 → a row containing `"Running c2"`, `"step 3 of 5"`, ending `"esc to interrupt"`; placeholder "Type to queue a follow-up"), `ledger_after_first_task` (status 2 contains `"calls"`, `"saved"`, `"ctx 14%"` for 28k of a 200k window), `bypass_titles_and_colors_input_box` (row 0 contains `"! bypass runs everything without asking"`, status 1 contains `"! bypass"`), `narrow_folds_status_rows` (68 cols: one status row), `short_terminal_keeps_input_and_status` (height 10 with a long rail: last rows are box + status 1), `every_live_row_fits` (widths 40, 68, 100, 160: no row wider than `usable()`), `question_mark_shows_keys` (`?` on empty input commits a "Keys" block; `?` mid-text inserts `?`).
- [ ] **Step 2:** FAIL.
- [ ] **Step 3:** Implement. Rule line and old footer are replaced; `self.hint` and footer errors render in status row 2. Multi-line editor rows render inside the box (box grows). Mode shown is read from the `ModeCell` (Task 8 wires it; until then `App` holds `mode: PermissionMode` defaulting to `AskIrreversible`).
- [ ] **Step 4:** PASS (whole crate; replace `footer_drops_segments_to_fit` with the equivalent status-row test).
- [ ] **Step 5: Commit** `feat(tui): input box, activity line, two status rows`

### Task 8: Permission modes in the TUI

**Files:**
- Modify: `crates/prometheus-tui/src/app.rs` (shift+tab, bypass confirm, approval frame, mode hint)
- Modify: `crates/prometheus-tui/src/lib.rs` (`TuiOptions.mode: Option<ModeCell>`; remove `approve_all` and `set_approve_all`; `Approver` no longer short-circuits)
- Modify: `crates/prometheus-tui/src/commands.rs` (`UiCommand::Mode(Option<String>)`, builtin `CommandSpec::new("mode", "[ask|auto|bypass]", "Choose when Prometheus asks before acting")`)

**Interfaces:**
- Consumes: `ModeCell`, `PermissionMode::{next, ui_name, description, from_ui_name}`.
- Produces: `App::set_mode_cell(&mut self, cell: ModeCell)`; `App::request_mode(&mut self, m: PermissionMode, now: Instant)` (shared by shift+tab, `/mode`, picker; opens the bypass confirm when needed); `/mode` is handled inside the TUI (not returned to the CLI), like `/help`.

- [ ] **Step 1: Write failing tests**: `shift_tab_cycles_modes` (BackTab from auto → bypass confirm opens; `n` → stays auto; BackTab from ask → auto immediately; status 2 shows the auto description), `bypass_confirm_once_per_session` (confirm `y` → bypass; BackTab → ask; BackTab ×2 → bypass without confirm), `esc_in_bypass_confirm_stays`, `mode_command_sets_mode` (`/mode ask` sets the cell; `/mode plan` shows error "Unknown mode plan: use ask, auto or bypass" in status 2; `/mode` alone opens a 3-item picker), `approval_is_framed_with_choices` (frame title `"Run chain c2?"`, rows `"› y  Run it"`, `"  a  Run it, and switch to auto: chains that can be undone stop asking"`, `"  n  Don't run it"`), `approval_a_switches_to_auto` (in ask, `a` approves and cell == AskIrreversible), `approval_in_auto_offers_y_n_only`, `approval_arrows_and_enter` (↓ then Enter picks `a`), `mode_change_during_pending_approval_does_not_resolve_it`.
- [ ] **Step 2:** FAIL.
- [ ] **Step 3:** Implement. Bypass confirm frame uses `Role::Surprise` border, title `"! Switch to bypass?"`, body copy from mockup frame 7, choices `n Stay in auto` (preselected) / `y Bypass until this session ends`. Approval frame border `Role::Accent`; hint row `"press y / a / n, or ↑ ↓ and enter"` … `"esc declines"` replaces status row 2.
- [ ] **Step 4:** PASS (whole crate; update `approval_takes_the_input_slot_and_answers`).
- [ ] **Step 5: Commit** `feat(tui): permission modes, shift+tab, bypass confirm, framed approvals`

### Task 9: Welcome card, per-task Done card, palette and pickers

**Files:**
- Modify: `crates/prometheus-tui/src/app.rs` (`welcome`, `task_card`, completions rendering, `render_picker`)
- Modify: `crates/prometheus-tui/src/lib.rs` (`Tui::welcome(&self)` sends `Msg::Welcome`)

**Interfaces:**
- Consumes: `SessionInfo`, `LastTask` (Task 7), `frame::boxed` (Task 4).
- Produces: `Tui::welcome(&self)` (commits the card once; `SessionStarted` no longer commits it, only updates fields). Per-task stats: `App.task_base: SessionStats` snapshotted in `deliver_now` for `UserInput::Text`; card shows `stats - task_base` field-wise (`wall_ms`, tokens, turns, turns_saved, chains, clean_chains, steps_run, cost). `App.changed_files: BTreeSet<String>` reset per task: add path on passed `edit`/`write` `StepFinished`, remove paths of steps marked undone.
- `PickItem` gains `pub columns: Vec<String>` (extra muted columns, may be empty) so `/model` rows show display name, route, auth, `current`.

- [ ] **Step 1: Write failing tests**: `welcome_card_at_100_cols` (frame title `"▲ prometheus 0.1.0"`, contains "Opus 5.5", "(main)", "up to 6 steps per model call", "Reading the rail", glyph rows for pending/held/surprise/undone; with `last_task` contains "Last session here" and "3 model calls instead of 9"; without it, no "Last session here"), `welcome_card_narrow` (70 cols: no legend column; 45 cols: no frame, three-line header), `welcome_only_once` (calling twice commits once), `done_card_is_per_task` (two tasks: second card's "model calls instead of" numbers equal the second task's delta, not totals), `queued_follow_up_gets_own_card`, `done_card_lists_changed_files` (two passed edits, one later undone → only the surviving path), `slash_palette_framed_hint` (typing `/` shows `"/mode [ask|auto|bypass]"` and hint `"↑ ↓ choose   tab complete   enter run"`, status rows hidden), `picker_columns_align`.
- [ ] **Step 2:** FAIL.
- [ ] **Step 3:** Implement per spec §2, §5, §9 and mockup frames 1, 4, 5. Done card border `Role::Faint`, title `"◆ Done"` in `Role::Pass`. Welcome "Try" line is fixed copy: `Try  describe a bug, a failing test, or a small feature`.
- [ ] **Step 4:** PASS (whole crate; update `task_card_explains_savings`).
- [ ] **Step 5: Commit** `feat(tui): welcome card, per-task done card, framed palette and pickers`

### Task 10: CLI wiring, demo, docs

**Files:**
- Modify: `crates/prometheus-cli/src/lib.rs`
- Create: `crates/prometheus-cli/src/session_info.rs` (branch + last task + info assembly)
- Modify: `crates/prometheus-tui/src/demo.rs` (show the new chrome: set session info, call welcome, include an edit with `EditLocated`, a mode switch)
- Modify: `docs/design/tui.md`

**Interfaces:**
- Consumes: everything above; `prometheus_models::display::{display_name, route_label}`; `Agent::model()`.
- Produces: `pub fn git_branch(workspace: &Path) -> Option<String>` (reads `.git/HEAD`; `ref: refs/heads/x` → `x`; detached → first 7 chars; `.git` file pointing to a worktree gitdir is followed; errors → None); `pub fn last_task(workspace: &Path) -> Option<LastTask>` (newest session file by mtime under `sessions_dir` with a `TaskFinished`; delta against the previous `TaskFinished` in that file; `age` like "2 hours ago", "yesterday", "3 days ago"); `fn session_info(settings, agent: Option<&Agent>, workspace) -> SessionInfo`.

- [ ] **Step 1: Write failing tests** in `session_info.rs`: `branch_from_head` (temp dir with `.git/HEAD` = `ref: refs/heads/fix/x\n` → `Some("fix/x")`), `detached_head_short_sha`, `no_repo_no_branch`, `worktree_gitdir_file_followed`, `last_task_uses_delta` (session jsonl with two `TaskFinished` records → turns/baseline of the second minus the first), `no_sessions_no_last_task`. In `crates/prometheus-cli/tests/e2e.rs`: existing tests still pass with the mode cell.
- [ ] **Step 2:** `CARGO_TARGET_DIR=target/cli cargo test -p prometheus-cli` → FAIL.
- [ ] **Step 3:** Implement. In `session()`: create `ModeCell::new(config.safety.mode)`, pass it to `Executor::with_mode` (in `build_parts`) and `TuiOptions.mode`; send `set_session_info` and call `tui.welcome()` before the first `read_input`; after each task and each `/model` switch, rebuild info (prefer `agent.model().resolved_model()` for the display name; context window from `agent.model().context_window()`; branch re-read). Remove `UiCommand::Mode` handling from the CLI match if the TUI consumes it; drop `set_approve_all` uses. The `/model` picker (`UiCommand::Model(None)`) passes `PickItem.columns` = [display name, route, auth, "current" on the active spec]. Print mode untouched.
- [ ] **Step 4:** `cargo test -p prometheus-cli` PASS; `CARGO_TARGET_DIR=target/check cargo test --workspace` PASS; `cargo run -p prometheus-tui --example demo -- --speed 4` shows the new look with no row overflow (visual check).
- [ ] **Step 5:** Update `docs/design/tui.md` (layout block, voices, modes, new roles and glyphs, status rows, welcome/Done cards).
- [ ] **Step 6: Commit** `feat(cli): wire modes, session info, welcome; update demo and TUI design doc`
