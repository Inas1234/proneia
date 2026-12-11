# Proneia TUI: design language

The terminal UI is the face of Proneia. Its job is to make one idea
visible at a glance: **the model predicts, the harness checks in plain code,
and the model is called again only when a prediction fails.** Every visual
choice below serves that idea. Code: `crates/proneia-tui`.

## Principles

1. **The rail is the product, the prose is the voice.** The chain rail is
   the one bold structure, and the model's prose is the brightest text, so
   it is easy to find between rails. Everything else (the welcome card, the
   input box, the status rows) is framed in faint lines and stays quiet.
   Finished chains recede: their targets turn muted and their ids dim, while
   gold predictions keep their weight.
2. **Predictions light up when they come true.** A step's prediction is
   printed before it runs, in a muted gray. When the check passes, that same
   text turns gold. The color shows that the prediction was confirmed, not
   only that the step finished.
3. **Color is never the only signal.** Every state has its own glyph (✓ ✗ ↩ –
   ○ ◆) and a word where it matters (`undone`, `skipped`, `irreversible`).
   The `mono` theme and `NO_COLOR` lose nothing that matters.
4. **Inline, not full-screen.** Finished work goes into normal scrollback and
   stays there. Only the bottom of the screen (the live region) redraws, and
   it shrinks back when a chain finishes.
5. **Motion answers a change.** Three things move: the running step's coal,
   the one-time glow of a fresh pass, and the flare of a fresh surprise.
   Nothing else animates or loops.
6. **Numbers explain themselves.** The Done card says "4 model calls instead
   of 13", not just "69%".
7. **No background colors.** Frames are box-drawing characters in a role
   color, never painted cells, so the user's own terminal background shows
   through everywhere.

## Layout

Scrollback, top to bottom (from `proneia demo`, trimmed):

```
╭─ ▲ proneia 0.1.0 ─────────────────────────────────────────────────╮   welcome card (once)
│  Runs ahead of the model. It plans …     Reading the rail            │
│                                          ○ pending   the prediction… │
│  model  Opus 5.5 claude-code, subscr…    ✓ held      it turns gold…  │
│  cwd    ~/code/tokenly (fix/expired-…)   Last session here           │
│  chain  up to 6 steps per model call     ◆ Paginate the audit log…   │
│  Try  describe a bug, a failing test, or a small feature             │
╰──────────────────────────────────────────────────────────────────────╯

› Expired session tokens log users out … Fix it.                user (bold)

  ▸ c2  Refresh expired tokens in the session helper             atomic   chain rail
  │ ↩ s1 edit  src/auth/session.py            1 match          ⟲ undone
  │ ↩ s2 edit  src/auth/tokens.py             1 match          ⟲ undone
  │ ↩ s3 shell pytest tests/test_login.py -q  exit 0, has "passed"  undone
  │ ✗ s4 shell pytest -q                      exit 0, no "FAILED"     6.2s
  │            expected  exit 0                                      expected/got
  │            got       exit 1
  ↩ restored to before s1: atomic chain, both edits undone
  ╰ 3/4 as expected · surprise at s4 · 3 turns saved · back to the model · 9.2s

  ✎ note  Token refresh goes through the API rate limiter …     notices (grouped)

▲ The fix was right, but refresh calls hit the rate limiter. …  model prose

  ▸ c3  Refresh expired tokens and exempt refresh …
  │ ✓ s1 edit  src/auth/session.py  1 match           ⟲   38ms
  │            42 − return None                                 diff with
  │            42 + return refresh(token, client=client)        line numbers
  │ ✓ s4 shell pytest -q            exit 0, no "FAILED"   6.4s
  ╰ 5/5 as expected · 4 turns saved · 8.0s

╭─ ◆ Done ───────────────────────────────────────────────────────────╮   Done card (per task)
│ Expired tokens now refresh before login; refresh is exempt …       │
│ ▰▰▰▰▱▱▱▱▱▱▱▱▱  4 model calls instead of 13   69% saved             │
│ 4 chains, 3 clean   13 steps   88.3k tokens   Opus 5.5, subscr…    │
│ changed  src/api/limits.py   src/auth/session.py   …               │
╰────────────────────────────────────────────────────────────────────╯
```

The live region under it, while a chain runs:

```
  ● Running c3  step 4 of 5  6.1s                                     esc to interrupt
╭────────────────────────────────────────────────────────────────────────────────────╮
│ ›  Type to queue a follow-up                                                       │
╰────────────────────────────────────────────────────────────────────────────────────╯
  Opus 5.5 claude-code   ~/code/tokenly (fix/expired-refresh)    mode auto (shift+tab)
  calls 3   ▰▰▰▱▱▱ saved 5 (63%)   clean 67%   cap 6   ctx 7%              ? shortcuts
```

* **Three voices.** The user's message starts with an accent `›` at column
  0, in bold text, wrapped lines hanging at column 2. The model's prose
  starts with an accent `▲` at column 0, in `text`, hanging at column 2,
  with one blank line above and below each block (streamed prose too). The
  rail is the third voice: structure, not speech.
* **Indent is hierarchy.** Column 2 is for blocks (chain header, notices,
  status rows). Column 4 is for steps and their summary. The target column
  is for details under a step (diffs, expected/got, live output). Hanging
  indents keep wrapped lines aligned.
* **The spine** is a faint `│` at column 2 from the chain header to its
  summary, which starts with `╰`. While the chain runs the spine stays
  open. The rollback marker `↩` takes the spine's place on its row.
* **Diffs** sit under every `edit` step at the target column, before
  approval too: `find` lines as removals (`−`, `diff_del`), `replace` lines
  as additions (`+`, `diff_add`), up to two common lines as unsigned
  context, at most 8 lines and then "… N more lines". Over the cap,
  removals and additions share the room, so both sides stay visible. The
  line-number column comes from the executor's `EditLocated` event, sent
  before approval and again right before the step runs (an earlier edit to
  the same file can move it); without it the diff has no numbers. Undone
  and skipped edits drop their diff. `write` steps say "overwrites, N
  lines" or "new file, N lines" instead, from the executor's
  `WriteLocated` event, and "writes N lines" until it arrives.
* **Spacing is grouping.** Each block has one blank line above it.
  Consecutive notices stay together, with no blank line between them.
* **The rail is only as wide as its content**, up to 112 columns. Durations
  sit beside their predictions, not at the far edge of a wide terminal. On
  narrow terminals (under about 70 columns) the prediction moves to its own
  line under the target.

### Welcome card

Committed once, at launch, before the first prompt and before any notice.
The CLI sends the model, cwd, branch and last session first, in print mode
too, so every mode shows real model names; in print mode the welcome
comes with `SessionStarted`, as before. Plain and print mode, whose width
is a guess, always get the compact three-line header. A faint rounded frame titled
`▲ proneia <version>`. The left column says what Proneia does, then `model`
(display name, route, auth kind), `cwd` (home-shortened, with the git
branch in steel) and `chain` ("up to N steps per model call"). From 80
columns a right column adds the "Reading the rail" legend (pending, held,
surprise, undone, in their real glyphs and colors) and "Last session here":
the newest session in this workspace that finished a task, with its
summary, "N model calls instead of M" and its age. Under 80 columns the
right column goes; under 50 the frame goes and three plain lines remain.

### Live region

Top to bottom:

1. The upper part: streamed prose, the running chain, the thinking stream.
2. **Activity line** while busy: the coal, then `Running c2  step 3 of 5`
   (or `thinking` / `writing a chain`), the elapsed time, and
   `esc to interrupt` flush right.
3. `queued` lines, for messages sent while a task runs.
4. **Input box:** a faint rounded frame the full usable width, with `›` and
   the editor inside. The placeholder reads "Describe a task, or type / for
   commands", or "Type to queue a follow-up" while busy. Multi-line input
   grows the box. In bypass mode the frame is flare and titled
   `! bypass runs everything without asking`.
5. **Status row 1** says where the session runs: model display name and
   route (muted), cwd and branch, and `mode <name> (shift+tab)` flush
   right; bypass shows as `! bypass` in flare.
6. **Status row 2** is the session ledger: `calls N`, the savings bar,
   `saved N (P%)`, `clean P%`, `cap N`, `ctx P%` (the last request's input
   against the model's context window, hidden until the first call),
   tokens, and `? shortcuts` flush right. Before the first task it lists
   keys instead (`enter send   alt+enter new line   / commands`). For about
   3 s after a mode switch it shows the new mode's one-line description,
   and hints and errors use this row too.

Each row drops its least important segments first to fit (the route, then
the full path, then the branch; the mode stays). Under 70 columns both
status rows fold into one. An open approval or bypass confirm replaces the
input box, and a row of its keys takes the place of status row 2; a picker
or the slash palette replaces both status rows with its keys.

**The live region gives way from the top.** When the screen is short, the
top of the rail is cut first, with a "↑ N more lines above" marker; the
input box and status row 1 go last.

### Done card

`TaskFinished` commits a faint rounded frame titled `◆ Done`: the summary,
the savings bar with "N model calls instead of M" and `P% saved`, then
chains and clean chains, steps, tokens, model and auth kind, wall time, and
a `changed` row with the files that `edit` and `write` steps changed and
that were not rolled back. **Every number covers this task only**: the UI
snapshots the session totals when a task starts and shows the difference.
Status row 2 keeps the session totals.

## Palette: starlight (default)

The palette assumes a dark background and paints no background color, so
it works with the user's own terminal background. All text pairs pass WCAG
AA (4.5:1) on Windows Terminal's `#0C0C0C`, VS Code's `#1E1E1E`, One Half
Dark's `#282C34` and midnight indigo `#021024`, the background the palette
was drawn for. The *faint* role is the exception. It is used only for rules
and separators, never for text.

The source palette is royal space blue `#152550`, midnight indigo `#021024`,
antique gold `#C6A25F` and soft sky `#8EB8E5`. The two dark tones are too dark
to read as text, so they set the hue of the grays and the faint role, and
midnight indigo is the suggested terminal background.

| Role | Hex | Contrast on #0C0C0C | Used for |
| --- | --- | --- | --- |
| text | `#E4E9F2` pearl | 16.1 | primary text, targets |
| muted | `#A3AFC6` blue-gray | 8.9 | ids, labels, pending predictions, output tails |
| faint | `#44527F` space blue | structure only | frames, the rail spine, rules, the output-tail bar |
| dim | `#8A96B0` | 6.6 | undone and skipped steps |
| accent | `#8EB8E5` soft sky | 9.4 | prompt, chain ids, running work, key letters |
| pass | `#C6A25F` antique gold | 8.1 | confirmed predictions (the shine), savings |
| pass_flash | `#F4E6C3` bold | — | the first ~0.45 s after a pass |
| surprise | `#F46D57` coral flare, bold | 6.7 | failed predictions, "got" |
| surprise_flash | flare, reversed | — | the first ~0.9 s after a surprise |
| rewind | `#B3A4E6` lavender | 8.7 | ⟲ checkpoints, ↩ rollbacks, `atomic` |
| warn | `#E8B04F` amber | 10.0 | warnings, cap lowered |
| code | `#C3CCE6` periwinkle | 12.2 | inline code and code blocks in prose |
| heading | soft sky, bold | — | markdown headings |
| diff_add | `#93C5A4` seafoam | 10.0 | `+` lines of an edit diff |
| diff_del | `#E09A9A` rose | 8.6 | `−` lines of an edit diff |

Why these colors: the sky is what is still unfolding and the gold is what
has been foreseen. Work in progress glows soft sky, and a confirmed
prediction shines antique gold, so gold always means "this came true" and is
never used for decoration. A surprise gets a warm coral, the one hot color
on a cool screen. Checkpoints and rollbacks get lavender, set apart from the
sky because they move time backwards. The diff colors are muted on purpose
(seafoam and rose, not green and red) so a diff never outshines a gold
prediction or a coral surprise.

**Frames** take their color from what they hold: `faint` for the welcome
card, the input box and the Done card; `accent` for an approval; `surprise`
for the bypass input box and the bypass confirm.

**The star.** In truecolor, the running step's `●` keeps its shape and its
color twinkles through ten sky shades (`coal` in the theme file, a name kept
from the ember theme). In 256- and 16-color terminals the glyph turns
instead (`◦ • ● •`; ASCII `- \ | /`). The thinking indicator uses the same
frames.

### Fallbacks

* **256 colors:** a role may list an explicit `ansi256` index. Roles without
  one (all of starlight's) are mapped to the nearest index in the 6×6×6 cube
  or the gray ramp.
* **16 colors:** each role names an ANSI color explicitly: accent `cyan`,
  pass `yellow`, warn `bright-yellow`, surprise `bright-red`, rewind `magenta`, diff_add
  `green`, diff_del `red`, muted, faint and dim `bright-black`, and text the
  terminal default.
* **No color** (`NO_COLOR`, `TERM=dumb`, `PRONEIA_COLOR=none`): only
  attributes remain (bold, reverse). Glyphs carry the state.
* **Detection order:** `PRONEIA_COLOR` (`truecolor|256|16|none`), then
  `NO_COLOR`, then `TERM=dumb`, `COLORTERM`, `WT_SESSION`, `TERM_PROGRAM`
  (Apple Terminal → 256), then `TERM` containing `256`. A bare Windows
  console is treated as truecolor. Anything else gets 16 colors.

## Other themes

* **ember**: the original warm palette. Work in progress burns ember
  `#F2893B`, confirmed predictions glow gold `#F5C451`, surprises flare red
  and checkpoints are steel blue. Pick it with `theme = "ember"`.
* **ash**: low-color. Grays do all the work. Red is kept for surprises only,
  and checkpoints are a cool gray in italics. Diffs are a light and a dark
  gray, and the `+` / `−` signs carry the meaning. Use it when starlight feels
  too busy, or on a 16-color terminal.
* **mono**: no color at all. Meaning comes from bold, dim, underline,
  reverse and glyphs (diff additions bold, removals dim). Use it on light
  backgrounds, in logs, and with screen readers.

## Glyphs

| Meaning | Unicode | ASCII |
| --- | --- | --- |
| pending step | `○` | `o` |
| running step | coal `●` / `◦•●•` | `-\|/` |
| passed | `✓` | `+` |
| observed (output goes to the model) | `◆` | `=` |
| surprise | `✗` | `x` |
| undone (rolled back) | `↩` | `<` |
| skipped | `–` | `-` |
| checkpoint | `⟲` | `@` |
| chain | `▸` | `>` |
| prompt, user message | `›` | `>` |
| model prose, welcome title | `▲` | `^` |
| note | `✎` | `*` |
| cap raised / lowered | `↑` / `↓` | `^` / `v` |
| done | `◆` | `#` |
| savings bar used / saved | `▰` / `▱` | `#` / `.` |
| frame corners | `╭ ╮ ╰ ╯` | `+ + + +` |
| frame edges | `─` / `│` | `-` / `\|` |
| rail spine / spine end | `│` / `╰` | `\|` / `` ` `` |
| diff added / removed | `+` / `−` | `+` / `-` |
| bypass | `!` | `!` |

ASCII is used when `ui.unicode = false`, when `PRONEIA_ASCII=1`, or on
the Linux console (`TERM=linux`).

## States of a step

| State | Glyph | Target | Prediction | Right column |
| --- | --- | --- | --- | --- |
| pending | ○ muted | muted | muted | — |
| awaiting approval | ○ muted | muted | muted | `⟲ reversible` / `no checkpoint` / `irreversible` |
| running | coal | bold text | muted | live elapsed time, plus a tail of up to 4 output lines |
| passed | ✓ gold (flashes once) | text | **gold** | `⟲` if checkpointed, duration |
| observed | ◆ muted | text | `→ model, 80 lines` | duration |
| surprised | ✗ flare (flares once) | text | **flare** | duration, then an expected/got table |
| undone | ↩ steel | dim | dim | `undone` |
| skipped | – dim | dim | dim | `skipped` |

Chain summary lines:

Each summary line starts with the spine's `╰`.

* clean: **`4/4 as expected`** · `3 turns saved` · `9.6s`
* finish: `1/1 as expected` · `final checks passed` (or `final checks failed` in flare)
* surprise: `3/4 as expected` · **`surprise at s4`** · `3 turns saved` · `back to the model` · `9.2s`
* rejected / declined: the reason in flare / warn

## Interaction

* **Input:** multi-line. Enter sends. Alt-Enter, Ctrl-J or a trailing `\`
  adds a line. Up and Down move between lines, then through history (saved
  to `history_file`). Ctrl-A/E/U/K/W edit the line. Pastes keep their
  newlines and are never sent on their own. Windows consoles have no
  bracketed paste, so an Enter that arrives in the same burst as other keys
  counts as a newline.
* **Slash commands:** typing `/` opens a completion menu under the input.
  Tab completes, Up and Down choose, and Enter runs the command (or fills in
  `/cap ` when the command needs an argument). The palette replaces both
  status rows while it is open. Errors appear in status row 2 and say how to
  fix them ("Give a number: /cap 8"). `/help`, `/quit` and `/mode` are
  handled in the UI. Every other command is returned to the CLI. `?` on an
  empty input prints the Keys section of `/help`.
* **Pickers** (`/model`, `/think`, `/login`, `/mode`) replace the input box
  with an arrow-key list; Enter or a digit chooses, Esc closes. Rows can
  carry aligned columns: `/model` shows each model's display name ("Opus
  5.5", not the alias), route and auth kind, and `current` in gold on the
  active one.
* **Cancel and quit:** Esc cancels a running task. Ctrl-C clears the input,
  cancels a task or declines an approval. A second Ctrl-C within 2 s quits,
  and status row 2 warns after the first. Ctrl-D on an empty prompt quits.
* **Typing while a task runs** is allowed. Sent messages are listed as
  `queued` above the input box and delivered in order.
* **Approval** takes the place of the input box: an accent frame titled
  `Run chain c2?` with a one-line summary ("2 steps change files,
  checkpointed first · 1 step is irreversible (s5)") and a list of choices.
  While it waits, the rail tags each mutating step. In `ask` mode the
  choices are `y` Run it, `a` Run it, and switch to auto, and `n` Don't run
  it; in `auto` (where only irreversible steps ask) just `y` and `n`. The
  keys answer directly, Up/Down and Enter work too, and Esc declines. The
  chosen key glows for a moment. Enter and letter keys are ignored for
  400 ms after the frame (or the bypass confirm) opens, so an Enter meant
  for the input box cannot answer it, and keys that arrive in a burst (a
  paste) never answer a picker, the bypass confirm or an approval.

## Permission modes

The mode is always visible at the right of status row 1 and can change at
any time. It is one cell shared by the executor and the UI, read when the
next chain is checked, so a switch applies from the next chain on.

| UI name | Config value | Asks before | One-line description |
| --- | --- | --- | --- |
| `ask` | `ask-mutating` | any chain that changes something | Asks before any chain that changes files or runs a command with effects. |
| `auto` | `ask-irreversible` (default) | irreversible steps only | Runs what it can undo. Asks only before steps that cannot be rolled back. |
| `bypass` | `autonomous` | nothing | Never asks, even for steps that cannot be undone. |

* **Shift+Tab** cycles ask → auto → bypass → ask. **`/mode`** opens a picker
  of the three with their descriptions; `/mode auto` switches directly. In
  plain mode, which cannot draw a picker, `/mode` prints the modes as
  notices with the current one marked, and `/mode ask` prints "mode ask:
  <description>".
  After a switch, status row 2 shows the new mode's description for about
  3 s.
* **Answering `a`** to an approval in `ask` runs the chain and moves the
  session to `auto`.
* **Bypass asks once.** The first switch into bypass in a session opens a
  flare frame that explains what bypass runs, with `n Stay in auto`
  preselected and `y Bypass until this session ends`; Esc stays. After
  that, cycling into bypass is immediate. Starting in bypass (config or
  `--yolo`) needs no confirm. In bypass the input box is drawn in flare and
  the mode reads `! bypass`.
* Each change is logged as a `PermissionModeChanged` event when the next
  chain uses it, so the session log shows what really ran under which mode.
  Print mode (`-p`) is unaffected.

## Rendering (terminal compatibility)

A hand-rolled crossterm renderer. ratatui's inline viewport has a fixed
height, and this live region grows and shrinks.

* Every frame is one write, wrapped in a synchronized update (DEC 2026), and
  only changed lines are rewritten. Terminals without synchronized output
  (Terminal.app, older consoles) still do not flicker.
* All cursor movement is relative to the top of the live region, so
  scrolling underneath it does no harm. Lines are kept one column short of
  the width, so no line ever wraps on its own.
* **Resize:** the renderer works out how many rows the old live region takes
  after the terminal reflows it at the new width, moves up that far, clears,
  and redraws. Terminals that reflow (Windows Terminal, iTerm2, Terminal.app,
  VTE, kitty, WezTerm, Alacritty) come out clean. Terminals that do not
  reflow (xterm) can lose a few lines of scrollback from view when the
  window narrows.
* Tool output is cleaned before display: escape sequences and control
  characters are removed, so a child process cannot move the cursor.
* Not a TTY (piped, CI): plain line output with no live region, and input is
  read line by line from stdin.

## Theme files

```toml
name = "campfire"
base = "starlight"        # roles you leave out come from here
[roles.pass]
fg = "#9BE564"            # truecolor
ansi256 = 149             # optional; derived when missing
ansi = "bright-green"     # optional; 16-color name
bold = false              # also italic, dim, underline, reverse
```

Point `ui.theme` at the file path. Unknown roles and bad colors are errors
that name the problem. The roles are: `text muted faint dim accent pass
pass_flash surprise surprise_flash rewind warn code heading diff_add
diff_del`, plus an
optional `coal = [ ... ]` list of hex frames.
