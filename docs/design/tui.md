# Prometheus TUI: design language

The terminal UI is the face of Prometheus. Its job is to make one idea
visible at a glance: **the model predicts, the harness checks in plain code,
and the model is called again only when a prediction fails.** Every visual
choice below serves that idea. Code: `crates/prometheus-tui`.

## Principles

1. **The rail is the product.** The chain rail is the one bold element.
   Everything else (header, prose, footer) stays quiet so the rail reads
   first.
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
6. **Numbers explain themselves.** The task card says "4 model calls instead
   of 13", not just "69%".

## Layout

```
  ▲ prometheus  0.1.0                                      welcome header (once)
    claude-code:opus   ~/code/tokenly   chain cap 6
    Enter sends, Alt-Enter adds a line, Esc cancels a run, …

 › Expired session tokens log users out … Fix it.          user message

  I'll reproduce the logout first, then find where …       assistant prose (2-col margin)

  ▸ c2  Refresh expired tokens in the session helper            atomic
    ✓ s1 edit  src/auth/session.py            1 match        ⟲   40ms
    ✓ s2 edit  src/auth/tokens.py             1 match        ⟲   38ms
    ✓ s3 shell pytest tests/test_login.py -q  exit 0, has "passed"  1.8s
    ✗ s4 shell pytest -q                      exit 0, no "FAILED"   6.2s
               expected exit 0  got exit 1
                                FAILED tests/test_api.py::test_refresh_rate_limit
    ↩ restored to before s1: atomic chain, both edits undone
    3/4 as expected · surprise at s4 · 3 turns saved · back to the model · 9.2s

  ✎ note  Token refresh goes through the API rate limiter …   notices (grouped)
  ↑ chain cap raised 6 → 8  75% of recent chains ran clean …

  ◆ Done  Expired tokens now refresh before login …         task card
    ▰▰▰▰▰▱▱▱▱▱▱▱▱▱▱▱  4 model calls instead of 13  69% saved
    4 chains, 3 clean  ·  13 steps  ·  88.3k tokens  ·  subscription  ·  54.3s
 ───────────────────────────────────────────── esc to cancel ─   live region ↓
 › |
 claude-code:opus   turns 4   ▰▰▰▱▱▱▱▱▱▱   saved 9 (69%)   clean 75%   cap 8   …
```

* **Indent is hierarchy.** Column 2 is for blocks (chain header, prose,
  notices, the card). Column 4 is for steps and their summary. The target
  column is for details under a step (expected/got, live output). Hanging
  indents keep wrapped lines aligned.
* **Spacing is grouping.** Each block has one blank line above it.
  Consecutive notices stay together, with no blank line between them.
* **The rail is only as wide as its content**, up to 112 columns. Durations
  sit beside their predictions, not at the far edge of a wide terminal. On
  narrow terminals (under about 70 columns) the prediction moves to its own
  line under the target.
* **The live region gives way from the top.** When the screen is short, the
  footer and input stay put. The top of the rail is cut first, with a
  "↑ N more lines above" marker.

## Palette: ember (default)

The palette assumes a dark background and paints no background color, so
it works with the user's own terminal background. All text pairs pass WCAG
AA (4.5:1) on Windows Terminal's `#0C0C0C`, VS Code's `#1E1E1E` and One
Half Dark's `#282C34`. The *faint* role is the exception. It is used only for
rules and separators, never for text.

| Role | Hex | Contrast on #0C0C0C | Used for |
| --- | --- | --- | --- |
| text | `#ECE1D1` bone | 15.1 | primary text, targets |
| muted | `#A3968A` warm gray | 6.8 | ids, labels, pending predictions, output tails |
| faint | `#5E534A` | structure only | rules, the output-tail bar |
| dim | `#857869` | 4.55 | undone and skipped steps |
| accent | `#F2893B` ember | 7.8 | prompt, chain ids, running work, key letters |
| pass | `#F5C451` gold | 12.0 | confirmed predictions (the glow), savings |
| pass_flash | `#FFF0C2` bold | — | the first ~0.45 s after a pass |
| surprise | `#FF5A3C` flare, bold | 6.3 | failed predictions, "got" |
| surprise_flash | flare, reversed | — | the first ~0.9 s after a surprise |
| rewind | `#8FB0C7` steel | 8.6 | ⟲ checkpoints, ↩ rollbacks, `atomic` |
| warn | `#F0A848` | 9.7 | warnings, cap lowered |
| code | `#DDBF94` sand | 11.1 | inline code and code blocks in prose |
| heading | ember, bold | — | markdown headings |

Why these colors: ember and gold are the same fire at two temperatures. Work
in progress burns ember, and a confirmed prediction glows gold. A surprise
gets the hottest red. Checkpoints and rollbacks get the only **cool** color
in the theme, because they move time backwards. Each meaning has its own
hue, and no hue is used for decoration.

**The coal.** In truecolor, the running step's `●` keeps its shape and its
color moves through ten ember shades (`coal` in the theme file), like a
glowing coal. In 256- and 16-color terminals the glyph turns instead
(`◦ • ● •`; ASCII `- \ | /`). The thinking indicator uses the same coal.

### Fallbacks

* **256 colors:** each role lists an explicit `ansi256` index. Roles without
  one are mapped to the nearest index in the 6×6×6 cube or the gray ramp.
* **16 colors:** each role names an ANSI color explicitly: accent `yellow`,
  pass `bright-yellow`, surprise `bright-red`, rewind `cyan`, muted, faint and
  dim `bright-black`, and text the terminal default.
* **No color** (`NO_COLOR`, `TERM=dumb`, `PROMETHEUS_COLOR=none`): only
  attributes remain (bold, reverse). Glyphs carry the state.
* **Detection order:** `PROMETHEUS_COLOR` (`truecolor|256|16|none`), then
  `NO_COLOR`, then `TERM=dumb`, `COLORTERM`, `WT_SESSION`, `TERM_PROGRAM`
  (Apple Terminal → 256), then `TERM` containing `256`. A bare Windows
  console is treated as truecolor. Anything else gets 16 colors.

## Other themes

* **ash**: low-color. Grays do all the work. Red is kept for surprises only,
  and checkpoints are a cool gray in italics. Use it when ember feels too
  loud, or on a 16-color terminal.
* **mono**: no color at all. Meaning comes from bold, dim, underline,
  reverse and glyphs. Use it on light backgrounds, in logs, and with screen
  readers.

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
| prompt | `›` | `>` |
| note | `✎` | `*` |
| cap raised / lowered | `↑` / `↓` | `^` / `v` |
| done | `◆` | `#` |
| savings bar used / saved | `▰` / `▱` | `#` / `.` |

ASCII is used when `ui.unicode = false`, when `PROMETHEUS_ASCII=1`, or on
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
  `/cap ` when the command needs an argument). Errors appear in the footer
  and say how to fix them ("Give a number: /cap 8"). `/help` and `/quit` are
  handled in the UI. Every other command is returned to the CLI.
* **Cancel and quit:** Esc cancels a running task. Ctrl-C clears the input,
  cancels a task or declines an approval. A second Ctrl-C within 2 s quits,
  and the footer warns after the first. Ctrl-D on an empty prompt quits.
* **Typing while a task runs** is allowed. Sent messages are listed as
  `queued` above the rule and delivered in order.
* **Approval** takes the place of the input line. It shows a one-line summary
  ("2 steps change files, checkpointed first · 1 step is irreversible (s5)").
  While it waits, the rail tags each mutating step. The keys are `y` run,
  `n` don't run, `a` always run (for the rest of the session). The chosen
  key glows for a moment.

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
base = "ember"            # roles you leave out come from here
[roles.pass]
fg = "#9BE564"            # truecolor
ansi256 = 149             # optional; derived when missing
ansi = "bright-green"     # optional; 16-color name
bold = false              # also italic, dim, underline, reverse
```

Point `ui.theme` at the file path. Unknown roles and bad colors are errors
that name the problem. The roles are: `text muted faint dim accent pass
pass_flash surprise surprise_flash rewind warn code heading`, plus an
optional `coal = [ ... ]` list of hex frames.
