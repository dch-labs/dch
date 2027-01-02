# dch

A terminal-based agentic coding assistant written in Rust, built on the
[`loopctl`](https://crates.io/crates/loopctl) agent-loop library.

## Features

- **Interactive TUI** — live streaming output, Markdown rendering with
  syntax highlighting, configurable themes, and a fresh-session welcome
  screen — the fjord above a centered composer box, until the first
  prompt. The splash paints its original truecolors by default
  everywhere: a multiplexer forwards them verbatim to clients with the
  RGB feature, and a terminal without it keeps the hues in its own
  approximation. A second rendition of the same photograph, authored
  natively for the fixed 256-color palette, is the explicit
  `display.splash_colors = "palette"` opt-in for a tmux whose clients
  it knows as 256-color — an honest grey night, since the fjord is
  darker than any blue that palette carries. On seats where the
  theme's canvas is in force the art's outer columns dissolve into
  it, so the photograph's dark margins never read as a strip of
  mismatched background beside it; a transparent or deferred session
  keeps the margins as authored. Inside a
  multiplexer dch writes no background or cursor color sequence at
  all — none of the terminal-state exchange reaches the client from a
  pane — and paints its canvas under its own cells.
- **Single-run mode** — run one task non-interactively (as an argument
  or piped on stdin), print only the final answer, exit with a
  meaningful shell status, and optionally write a JSON completion
  report for CI and orchestration.
- **Built-in tools** — file reads and paginated viewing, batched
  multi-file reads (`ReadFiles`) under one byte budget, single writes
  and per-file atomic multi-file edits (a batch is not transactional;
  a conflicting entry aborts the rest with a durable receipt naming
  what landed), writes behind a linter gate, `bash` with
  timeouts and background jobs, `glob` / `grep` / `tree` /
  code-search, per-session todos, and the `Skill` loader for Agent Skills.
- **Agent Skills** — reads the open `SKILL.md` standard from
  `.agents/skills`, `.claude/skills` and `.dch/skills` under the project
  (up to its git root) and the home directory; the user's own skills
  outrank a repository's. A `Skill` tool loads a skill's instructions on
  demand and serves its bundled files; nothing a skill says is ever
  executed by dch itself. See `[skills]` under Configuration.
- **Providers** — Ollama (local, the default), OpenAI, Anthropic,
  Google Gemini, AWS Bedrock, DeepSeek, Grok, Azure OpenAI,
  Moonshot, Z.AI; any OpenAI-compatible endpoint works via
  `base_url`. An optional
  `fallback_model` takes over when the primary fails repeatedly.
- **MCP** — external tool servers configured as `[[mcp.servers]]` are
  connected over stdio at startup and join the tool registry.
- **Roles** — `general` (default), `coding`, `refactor`, `debug`,
  `review`, `docs`, `tests`; each tunes the system prompt, set in
  config without rebuilding.
- **Named sessions** — every session gets a few-word title coined by
  the model from its first prompt, carried in the session file and
  shown by `--list-sessions` and the `/sessions` picker. A session is
  created when its first prompt is sent: a window closed before then
  leaves nothing in the store.
- **Containment** — file tools are confined to the working directory
  unless `--unsafe-paths` is given for the run. A skill's bundled files
  are served through the `Skill` tool under containment to the skill's
  own directory, never by widening that boundary.

## Workspace layout

```text
crates/
├── dch/            # Binary crate — CLI entrypoint, TUI/single-run dispatch, signals
├── dch-loop/       # Agent-loop wiring: runner, provider, prompt, MCP, console observer
├── dch-tools/      # Tool implementations (read, write, edit, bash, grep, todo, …)
├── dch-tui/        # Terminal UI (ratatui) — app loop, markdown pipeline, theming
├── dch-config/     # Configuration loading (TOML)
├── dch-permissions/ # The permission domain: modes, rules, engine, memory, policy seam
├── dch-telemetry/  # The flight recorder: records, the recorder thread, the sinks
└── dch-test-support/ # The test harness the crates share: the event capture (dev-only)
xtask/              # Workspace automation (crate-boundary checks)
```

The dependency graph is strictly layered and enforced in CI
(`make boundary`): `dch-permissions`, `dch-tools` and `dch-telemetry`
depend on no workspace crate (`dch-tools` and `dch-telemetry` on `loopctl`
alone), `dch-config` on `dch-permissions`, `dch-tui` on `dch-config` and
`dch-permissions`, `dch-loop` on `dch-config`, `dch-permissions` and
`dch-tools`, and the `dch` binary on `dch-config`, `dch-loop`,
`dch-permissions`, `dch-telemetry`, `dch-tools` and `dch-tui`. The rules read
runtime dependencies alone: `dch-test-support`, the event capture the pins
read telemetry through, is a dev-dependency wherever it appears.

## Installation

Requires Rust **1.100** (edition 2024).

```bash
git clone https://github.com/dch-labs/dch
cd dch
cargo build --release
target/release/dch                 # interactive TUI
target/release/dch "say hello"     # single task, non-interactive
```

## Usage

Interactive session (a terminal with no task argument and no piped
stdin):

```bash
dch
```

Single task, non-interactive — the result goes to stdout:

```bash
dch "fix the failing test in crates/dch-tools"
echo "summarize this repo" | dch
dch --skill pdf "extract the text from sample.pdf"
```

A single run is quiet by default: stdout carries only the final
answer, printed once when the run ends, and stderr carries only the
run's real trouble (warnings and failures) and then one closing line
naming the session id the run's transcript saved under
(`dch: session <uuid>` — the exact spelling `--resume` takes).
Pass `-v` to watch the run
instead — the reply streams to stdout as it forms and tool-call lines
narrate on stderr; a second `-v` adds durations, token counts, and the
run summary. A single run is non-interactive throughout: the model is
offered no `AskUserQuestion` tool, and permission asks it cannot
surface are denied rather than waited on.

A `TASK` argument selects single-run mode; with no argument, a stdin
that is not a terminal selects it too. When both arrive —
`ip a | dch "what is my ip"` — the piped output is delivered to the
agent as context and the task as its instruction, in one labeled
prompt (stdin first, task last); redirect `< /dev/null` to keep a
wrapper's stray stdin out. A bare invocation on a terminal opens the
fullscreen TUI. A `TASK` composes with `--resume` or `--continue`
(continue a saved session headless); neither combines with
`--list-sessions`.

Resume a saved session — the restored conversation seeds the display
and the agent's context (tool blocks carry their retained command
and output, so the model remembers what its tools returned),
further auto-saves keep writing the same session file, and the run
continues on the model the session last ran — a saved model that names
a configured `[[models]]` entry selects that entry's provider and
endpoint for the restored context, the current configuration's model
applying only when the saved one names none; `--model` overrides both,
and `--list-sessions` shows the saved model for each entry):

```bash
dch --resume 01234567-89ab-cdef-0123-456789abcdef   # in the TUI
dch "keep going" --resume 01234567-89ab-cdef-0123-456789abcdef
```

A session file carries the settings and the prompt recall this version
gave it, under the format tag `dch.v1`. An older `dch` can still resume
such a file — the format is the same — but re-saves it without what it
does not know: from that save on the file holds neither the session's own
settings nor its recall, and the next launch of this version reads
nothing back. Before running an older binary against a session store this
version has written, keep a copy of the store, or keep the older binary
on a store of its own. With `[security] redact_secrets` on, the saved
recall is scrubbed under the same rule as the model's view and the
display — the file holds the placeholder, never the secret — while the
composer's own memory keeps what was typed, so `Up` still recalls it
in-session.

Continue the most recently saved session — the `--resume` id hunt,
skipped:

```bash
dch --continue
```

List saved sessions (newest first) and exit. The ten most recent
show by default; pass a count or `all` for more:

```bash
dch --list-sessions          # the 10 most recent
dch --list-sessions 30       # the 30 most recent
dch --list-sessions all      # everything
```

Every saved session carries a TITLE — a few words the model coins
from the conversation's first prompt (a one-shot side call to the
session's own model; a session whose naming call never answered reads
as a dash, and its next run tries again). A resumed session keeps its
title; `/clear` starts the fresh one untitled until its own first
prompt names it.

The MSGS column counts your submitted prompts — tool calls, replies,
error rows, and steered echo rows (a steer the run read, a hook's
reminder) all stay out. CONTEXT is the engine's context-size estimate
at the moment of the last save — the figure a running TUI's context
bar fills against and a headless run's save records from the loop
itself, and approximately the context a resume re-loads — not the
session's lifetime token spend.

WORKDIR is the directory the session ran in, as the envelope recorded
it at save time — the provenance that tells two same-model sessions in
different repositories apart. A session saved before the field existed
reads as a dash.

A missing session id warns and starts fresh; a corrupt file warns
loudly, starts fresh, and is never modified; a session file that
cannot be read at all exits non-zero. Files the restored transcript
shows being read are guarded for writes, but the first `Write` to one
requires a fresh `read` — the transcript cannot carry what the model
originally saw, so a stale overwrite of externally-changed files is
refused until the current bytes are read. A mid-session runner rebuild
(a `/model` switch) re-arms the same guard for every file the restored
transcript shows read — stricter than a resume, since the same UI
session saw those bytes moments ago: the first write after a rebuild
demands a fresh `read`.

Common options:

| Flag | Description |
| --- | --- |
| `-m, --model MODEL` | Run a configured model: with `[[models]]` entries, selects one along with its endpoint, protocol, and credential |
| `--resume SESSION_ID` | Resume a saved session by id |
| `--list-sessions` | Print saved sessions and exit |
| `--theme NAME` | Override the configured theme |
| `--config PATH` | Use an alternate config file |
| `--unsafe-paths` | Let file tools reach paths outside the working directory |
| `--skill NAME` | Load a skill before the task runs (repeatable); its instructions ride ahead of the first task's text — the headless task, or the first task submitted in the interactive session |
| `--permissions-preset NAME` | Select a `[permissions.presets.<name>]` bundle for this run | 
| `--reasoning-effort LEVEL` | Override the configured thinking budget for this run |
| `--no-redact` | Disable secrets redaction for this run |
| `--done-file PATH` | Write a JSON completion status to PATH (single-run mode) |
| `--telemetry[=DETAIL]` | Record this run with the flight recorder: `full` alone, or `lifecycle`, `full` or `trace` named; into a file under the telemetry directory when the configuration lists no sink |
| `--telemetry-list [COUNT\|all]` | List the recorded telemetry sessions, newest first, and exit — the ten most recent alone, more by a count, `all` for every one; sessions still staged under `pending/` follow |
| `--telemetry-show SESSION` | Print one recorded session's timeline and totals, and exit — one line per record with its offset, kind, turn and numbers, never content; the session by its id or by a `pending` name |
| `--telemetry-tail SESSION` | Follow one recorded session as it is written — the timeline as it stands, then each new record — until it closes or Ctrl+C; through a `pending` session's adoption too |
| `--telemetry-kind KIND` | Show only these record kinds in a timeline; repeatable — the totals still cover the whole session |
| `--telemetry-full` | Add each shown record's `data` as JSON under its line: what the file holds, scrubbed and capped as it was written |
| `--telemetry-dir PATH` | The telemetry root to read, when the file sink was not the default one |
| `-v, --verbose` / `-q, --quiet` | Adjust verbosity — repeat `-v` to step up (`-v` narrates a single run, `-vv` adds token and duration detail; in the TUI the flags set the initial detail level — Quiet is one dim line per tool call and no thinking sections, Normal adds elapsed times, Verbose each tool's raw name and input). A single-run invocation is quiet by default |

Themes: `dch` (the house palette and the default — an
`opencode`-leaning blend of `opencode` and `autumn_night`),
`opencode` (near-black, derived from OpenCode's dark palette),
`transparent`, `dracula`, `nord`, `tokyo_night`,
`gruvbox_dark`, `gruvbox_light`, `solarized_dark`, `solarized_light`,
`catppuccin_latte`, `catppuccin_frappe`, `catppuccin_macchiato`,
`catppuccin_mocha`, `one_dark`, `monokai`, `github_dark`,
`github_light`, `ayu_dark`, `rose_pine`, `kanagawa_wave`, `dark_plus`,
`autumn_night`.
The transparent theme defers to the terminal's own colors, so the
terminal's background (transparency included) shows through; hairline
rules in the terminal's own dim tone mark the composer's top and
bottom, de-emphasized text (thinking, timestamps, system rows)
renders in a fixed mid gray so it greys out on every terminal, and
only the scrollbar and the success/warning/error indicators carry
colors of their own. The former `default` theme is now `opencode`;
configs and `--theme` spellings that name `default` keep resolving to
it. An unknown name falls back to the default.

### Exit codes and the done-file

Single-run mode exits `0` on success, `1` on a construction or usage
failure, `2` when the run itself fails, and `130` when cancelled by an
interrupt. With `--done-file PATH`, a JSON status (`success`,
`message`, `turns`, `tools_used`, `session_id`) is written on every
terminal path — including cancellation — so a polling orchestrator
never hangs. The marker records the outcome the run itself reached;
the exit code stays the source of truth — a double interrupt landing
after the marker was written exits `130` beside that earlier
outcome's marker. `session_id` names the session the run's transcript
saved under (`null` on failures that end before a session exists),
so a script can chain straight into `dch "follow-up" --resume <id>`.

### Keys

Input (always insert mode):

| Key | Action |
| --- | --- |
| `Enter`, `Ctrl+M` | Submit (Ctrl+M is the same byte as Enter on legacy terminals; enhanced ones report the modifier, and both submit) |
| `Shift+Enter`, `Ctrl+J`, or `\`+`Enter` | Newline (Shift+Enter on terminals with key-modifier reporting — kitty, wezterm, foot, ghostty, alacritty, xterm, and recent gnome-terminal; iTerm2 folds Shift+Enter into a plain one unless a profile key mapping sends `[13;2u` for it; macOS Terminal.app reports no modifiers at all — there Ctrl+J and the backslash form are the newline keys) |
| `Up` / `Down` | Move the caret through the composer's rendered rows; history recall from the top and bottom rows |
| `Ctrl-P` / `Ctrl-N` | History recall (always) |
| `Left` / `Right`, `Home` / `End`, `Ctrl-A` / `Ctrl-E` | Move by character; to line start/end |
| `Alt+Left` / `Alt+Right`, `Ctrl-W` | Move / delete by word |
| `Ctrl-U` / `Ctrl-K` | Delete to line start / end |
| `Tab` | Indent (four spaces) |
| paste | Inserts whole, newlines included — never submits |

Conversation:

| Key | Action |
| --- | --- |
| `Up` / `Down` | Scroll one line (only while the input is empty with nothing recallable) |
| `Alt+Up` / `Alt+Down` | Jump to the previous / next prompt you sent — the target prompt's first row lands at the top of the viewport, whatever the composer holds. Steered echoes and unsent drafts are not stops |
| `PageUp` / `PageDown` | Scroll ten lines |
| Mouse wheel | Scroll the transcript, one line per event; over an open plan section, walk its window an entry per event |
| Mouse drag | Select characters; the highlight stays after release and the text is copied to the clipboard. Dragging on the pane's top or bottom line scrolls the transcript with the selection |
| Mouse click (composer) | Place the caret where the press landed, clamped to the text |
| Mouse click (tool row) | Expand a tool call's block to its full command and output — pretty-printed input, then the (redacted) output; click any row of the open block to fold it back. Long output scrolls with the transcript. The last 256 tool calls stay expandable |
| `Shift` + arrows | Move the selection head — extend or shrink the current selection; the view follows and each step refreshes the clipboard copy |
| `Home` | Snap to the oldest line (only while the input is empty) |
| `End` | Snap to the newest line (only while the input is empty) |

The mouse and selection rows need `mouse_capture = true` (the
default): with capture off the terminal owns selection, a selection
can never start, the `Shift` + arrows rows do nothing, and the
click-to-expand rows below them have no path — expanding is
mouse-only.

Anywhere:

| Key | Action |
| --- | --- |
| `F2` | Cycle the conversation's detail level (Quiet → Normal → Verbose → Quiet; initial mode from `display.verbosity`): Quiet shows one dim line per tool call and no thinking sections, Normal adds elapsed times, Verbose shows each tool's raw name and input |
| `Ctrl-C` `Ctrl-C` | While a run is in flight, the double press is one action: the fire cancels the run exactly as `Esc Esc` cancels it (same stop, same `Agent cancelled` record) and terminates the program on the same press. (A permission ask on screen owns the keyboard and `Ctrl-C` under it denies the ask — see the sheet's own row below — so the chord runs only once the sheet is closed.) The first press only arms and says so; a stray key between the presses stands the whole action down. Text in the composer clears first wherever it stands, run or not — clearing is not consenting, and a paste never feeds an exit it was not offered to — so the ladder is always clear, then arm, then fire. At rest, with an empty composer, first press arms, second press quits. A prompt with its `Agent cancelled` record beside it was stopped deliberately and stays stopped. The prompts still waiting when the exit fires were never sent at all, and do not vanish with the process: each is written into the transcript as an unclaimed row — the record a resume reads, because the waiting queue itself is process state and dies with the process. The row renders dimmed: the model never read those words, so lift them from the transcript and re-send them if you still want them |
| `Esc` `Esc` | Cancel the run in flight — only that turn, and the prompts waiting behind it keep their place in the queue and run next (see [Waiting prompts](#waiting-prompts)). One press arms and says so on the notice (the right edge of the place row), the next fires, any other key between stands it down. Permission asks, questions, and the waiting section own Esc first — under them, close the sheet or release the section and the cancel is two presses away |
| `Ctrl-Shift-C` | Copy the selected transcript text (where the terminal reports the modifier) |
| `Ctrl-S` | Send the composer now: to the turn in flight as guidance when a run is running, as an ordinary prompt when one is not |
| `Ctrl-T` | Walk the plan section's postures: the first press folds the list when the cap already shows it whole, and opens the whole list when the cap cut an entry; then hidden, then capped again. The plan keeps updating underneath |

While a permission prompt is on screen (see
[Permissions](#permissions)), the prompt owns the keyboard:

| Key | Action |
| --- | --- |
| `y` | Allow the pending tool call |
| `Enter` | Swallowed — a queued submit press never lands as an approval |
| `n` / `Esc` | Deny it |
| `e` | Expand the command preview to its whole wrap (tail kept — the destructive suffix a three-row head can hide), and back; the hints name the press when the wrap truncates |
| `Ctrl-C` | Denies the pending ask, exactly as `Esc` — the hint's "esc or ctrl+c cancels" is this press, not the exit ladder, which stands down while the sheet owns the keyboard; the run's own cancel chord (Esc, Esc) cannot be served here either, for the same reason |

### Agent Skills

Skills are `SKILL.md` directories discovered from `.dch/skills`, `.agents/skills` and
`.claude/skills` under the working directory and its ancestors up to the git root, and the
same three under your home directory; `[skills] dirs` adds roots. An absent section leaves
all of that on, and the startup notice names what was found.

| Command | What it does |
| --- | --- |
| `/skills [<name>]` | List the session's skills with their scopes and descriptions, or show one in detail: location, compatibility, allowed tools, invocation flags — the name is everything after the command, spaces included |
| `/skill <name> [arguments…]` | Load the skill's instructions and run them as your next turn, in the invocation's place — the same rendering the `Skill` tool produces, placeholders substituted from the arguments; a name with spaces is quoted: `/skill "my skill" args` |

**Writing a skill.** A skill is a directory named after it, holding a `SKILL.md`: YAML
frontmatter with `name` (must match the directory) and `description` (what it does and
when to use it — the model matches on it), then Markdown instructions for the model.
Bundled files (`references/`, `scripts/`) are read on demand through the `Skill` tool's
`resource` field, contained to the skill's directory; nothing in a skill runs by itself.

```bash
mkdir -p ~/.dch/skills/release-notes/references
cat > ~/.dch/skills/release-notes/SKILL.md <<'EOF2'
---
name: release-notes
description: Use when the user asks for release notes or what changed between two refs.
argument-hint: "[from] [to]"
arguments: from, to
---
# Release notes
1. Run `git log $from..$to --oneline` and group by area.
2. Draft under Added / Changed / Fixed; match references/style.md (read it with `resource`).
EOF2
cat > ~/.dch/skills/release-notes/references/style.md <<'EOF2'
# Release-note style
- One line per change, grouped under Added / Changed / Fixed.
- Name the commit for every entry.
EOF2
```

Restart dch, then `/skills` lists it, `/skill release-notes v1.2 v1.3` runs it with
`$from`/`$to` filled, and the model loads it on a matching task. Placeholders:
`${CLAUDE_SKILL_DIR}`, `${CLAUDE_PROJECT_DIR}`, `${CLAUDE_SESSION_ID}`, and with
arguments `$ARGUMENTS`, `$1`…, `$name`. Optional frontmatter: `user-invocable: false`
(model-only), `disable-model-invocation: true` (user-only), `allowed-tools` (shown, not
enforced). Hide one with `[skills] disable = ["name"]`, or `[skills] project = false` to
ignore a repository's skills. Skills from the public ecosystem work as-is — copy the
folder into `~/.agents/skills/`.

### Waiting prompts

A prompt submitted while a run holds the agent waits in the queue, and
the section above the composer shows the one the queue is standing on,
numbered `[2/3]` — where it stands in the queue out of how many wait.
The section stands whenever anything waits, not only under a
run — a prompt can sit queued in the settle-to-claim moment between one
run ending and the next claiming it. Nothing waits after a resume: the
queue is process state and dies with the process, and the exit's
unclaimed rows are history to read, not a backlog to run. While they
wait, prompts are yours: `Ctrl+W` walks them and hands the section the
keys, `Ctrl+Q` folds the section to a one-row count of what waits —
and lifts it back — and once the section holds the keys, fix a wording
with `e`, aim one at your next run with `s`, or take one out with `d`.
Nothing enters the transcript until a prompt is actually sent — the
one exception is the exit's unclaimed rows above — the user
row a prompt gets is written at the moment its turn starts, with the
wording it goes out with.
So an edited prompt reads as its edit, and a dropped prompt never
appears at all. A cancelled turn is the other case again: its prompt
keeps the echo row written at its claim — the record of the words that
went out — and the prompts still waiting keep their place and run
next.

`Ctrl+W` takes the keyboard from anywhere (except while a permission or
question sheet owns it) and gives it to the section:

| Key | Action |
| --- | --- |
| `Ctrl+W` | Focus the waiting section, standing on the row the view last stood — over a folded section the press does nothing, and with nothing waiting it stays the composer's delete-a-word. Inside the section: step the walk forward, wrapping at the tail |
| `Ctrl+Q` | Fold the section to its one-row count and lift it back. With a prompt open for editing: save it and return to the section. With the section focused: hand the keyboard back |
| `Left` / `Right` | Walk the waiting prompts, wrapping at both ends. The queue's order is untouched: the walk moves what is shown, not what runs next |
| `e` | Lift the shown prompt's text into the composer to edit it. Refused, with the reason on the notice (the place row's right edge), while the composer holds a draft of its own |
| `Enter` | While a prompt is out for editing: save the text back into the prompt it came from, in its original slot, and clear the composer. A blank save is refused rather than emptying the prompt |
| `Esc` | With a prompt out for editing: discard the draft and leave the prompt exactly as it was. With the section focused: hand the keyboard back |
| `s` | Send the shown prompt to the turn already running, as guidance it reads at its next boundary — the prompt leaves the queue as it goes, so it cannot also run later. Asks first: `y` sends, any other key stands down. Refused, with the reason on the notice (the place row's right edge), while nothing is running |
| `Delete` / `d` | Take the shown prompt out of the queue for good — it never runs. Asks first: `y` drops, any other key stands down. Dropping the last waiting prompt releases the focus |

The section swallows everything else while it holds the keys, so a letter
typed while reading the backlog reaches neither the composer nor the
prompt on screen. While the section holds the keys — or stands one of
its asks — the composer greys out: its edge column and text fall to
the dim register and its caret hides, saying where the keys are going
without a word of prose. The run's own chords pass through — `Ctrl-C` still
cancels the run in flight (the waiting prompts are untouched — they
run next),
`Ctrl-S` still steers it, and `PageUp`/`PageDown` still scroll the
transcript you are reading for context. Saving an edit does not touch
the input history `Up` recalls: that stays the list of prompts actually
submitted.

An edit saved into a prompt the run has already claimed has no slot left to
return to, so it goes out as a turn of its own — and the turn that went out
with the superseded wording is taken out of the conversation the model
reads, so the correction replaces that turn rather than answering it. That
cut is possible only while the superseded turn is the newest one: once a
later answer has been built on it, the correction runs beside the
conversation as it stands. Either way the transcript keeps what happened —
what is pruned is what the model is shown. And a correction that a cancel
catches before its turn never re-enters the waiting section — the driver
holds it and claims it as the very next turn, the section's own "this
runs next" made good by the hand that owns the ordering, because the
corrected words are the only copy of what was typed.

### The plan

While the run's todo list holds unfinished tasks, it stands pinned
above the composer — no key, no overlay: a `TODO` badge (the waiting
section's pill, over the primary accent) with the done fraction
beside it (`2/5 done`), then one checkbox row per task (◐ the task in
progress and newly filed rows in the accent; ☑ finished rows uniform
in the dim register, the words struck through and the box plain), and
an ellipsis naming the tasks past the section's four
rows — and the ellipsis names the way to them: `Ctrl-T` opens the
list up to the screen's height when the cap actually cut an entry,
then folds the section, then stands the cap again — a cap that already
shows the whole list skips the opening press and folds instead — and
over an open section the mouse wheel walks the window an entry at a
time, never past the plan's end; the plan
updating underneath every posture. Between prompts the plan keeps
only what is owed: a new prompt inherits the entries in progress and
the completed history, while entries still pending — filed by an
earlier prompt and never started — retire at the claim. A resumed
session's first run carries its restored plan whole. Hidden keeps the badge row
standing in the section's place — the `TODO` pill with `2/9 · ctrl+t to show`
beside it — so a folded plan is out of sight without being out of
mind. It reads at a glance where the run is;
the transcript's own todo blocks hold every update in full for the
detail. The plan stays up after its run lands —
the final state, done or not, is there to read in the quiet after the
run — and the next prompt's claim retires it once every entry stands
completed. A run that ends with work still open carries its plan into the
next run instead, where the rows keep updating under the new prompt, so
the section always shows the plan the session actually stands on — never
one it has finished leaving behind. A steer delivers
mid-run without claiming, so the plan keeps updating through its own
run.

### Steering a running turn

`Enter` is patient. `Ctrl+S` is not: with a run in flight it hands the
composer's text to that run as guidance, and the run reads it at its next
turn boundary — never inside a request already sent or a tool call already
running, which is the same timing law the rest of the loop keeps. The
guidance joins the conversation the model continues, so it is still there
after the turn: the model reads it on the later turns too, and the session
saved to disk holds it.

A prompt already queued patiently can join the running turn too: focus the
waiting section (`Ctrl+W`), walk to it (`Left`/`Right`), press `s` — it
leaves the queue and reaches the model inside the turn, which is what you
want when the turn has made the point urgent.

Two edges, both settled the same way — the words are the user's:

- **Nothing is running, or the run ended that instant.** The offer is
  refused and the text takes the ordinary path, queueing or opening a turn
  like any other submit. A chord never eats what was typed.
- **The run ends before it reads the guidance.** The intent to send still
  stands, so it is sent: the text returns to the waiting section with its
  turn promised again, joins the transcript when that turn claims it, and
  the notice (the place row's right edge) says why. Until its own turn comes it can still be edited
  (`e`) or taken out (`d`) like any other waiting prompt — and if the advice
  has gone stale with the turn it was meant for, `d` is one key.
- **The session exits before the run reads the guidance.** The steered row
  keeps the words visible in the transcript, but they do not re-enter the
  waiting section: guidance aimed at a turn that died with the exit is
  advice for a conversation that no longer stands, and resurrecting it to
  run on resume would put words into a session their author never aimed
  there. Lift them from the transcript and re-send them if you still want
  them.

A prompt lifted out of the waiting section for editing (`e`) is steered
from the composer like any other text, and its waiting slot is retired as
it goes — the same words do not both reach the model now and run again
later.

## Permissions

How aggressively the agent may act is a mode, set by
`[runner] permission_mode` (default `auto`) or per-run with
`--permission-mode <auto|read-only|interactive>`:

| Mode | Behavior |
| --- | --- |
| `auto` | Runs everything without confirmation |
| `read-only` | Reads run — file tools and read-only shell — plus the session's own todo and question tools; writes, mutating shell, network, and outward meta tools are blocked, never asked |
| `interactive` | Uncovered side-effecting calls prompt; answers record into the two remembered lists (always allow / always deny) so each kind of work is decided once. The old `accept-edits` dissolves into this mode — auto-applied edits become an explicit allow rule |


Two carve-outs run inside every mode. The session's own furniture —
the todo list and the question tool — never prompts, in any mode: a
note and a question touch the conversation, not the world. And a
shell command that only looks reads like the file tools, `read_only`
included — a conservative reader allowlist decides, so `git log`,
`ls`, and `rg … | wc -l` qualify while `cargo`, any redirection or
substitution, and writing flags (`find -delete`, `sort -o`, `git log
--output`) never do. Read-only keeps its line through both, sharpened
from "executes nothing" to "touches nothing": it looks and takes
notes freely, and blocks what it blocks without asking.

In the TUI a prompt renders as a sheet over the prompt box,
answered with `y`/`n` (see
the key tables above); a headless run denies whatever it cannot ask
about. Unknown
tool names fail closed: only `auto` runs them without confirmation —
every other mode asks or blocks.

Rules sit above the mode. A `[permissions]` section in the config
pre-seeds the gate with verdict-and-matcher rules — `deny` a path glob
(`**/.env`), `ask` for a tool, `allow` a shell verb — evaluated ahead
of the mode matrix: a `deny` applies in every mode including
`read_only`; `ask` and `allow` are skipped under `read_only`, which
touches nothing beyond its reads regardless of what is configured. A
`deny` or `ask` fires on any match
(one bad target in a batch is enough); an `allow` loosens only when it
covers every axis of the call:

```toml
# [permissions]
# [[permissions.rules]]
# id = "no-env-writes"     # optional; a missing id takes the rule's position
# outcome = "deny"         # allow | ask | deny
# path_glob = "**/.env"    # tool | shell_prefix | path_glob — exactly one
```

An "allow always" (`a`) or "deny always" (`d`) answer records typed
rules, never prose. For a shell ask it remembers one verb prefix per
*writer* command segment — reader segments mint nothing on either
side of the sheet (the reader carve-out already runs them free), so
the same work with different flags runs free while a new writer
segment still asks. For
a write ask it remembers the target's directory scope
(`crates/dch-loop/**`) — a root-level file remembers itself exactly,
since a subtree glob at the root would be the whole workspace. The
sheet names the scope before the press lands. The deny list is checked
before the allow list in every mode: `allow: cargo test` +
`deny: cargo test` denies, and a matched deny blocks silently in every
mode including read-only — the user's "never" outranks the posture.
Remembered rules persist to the session's `permissions.json` and ride a
resume; `/permissions` lists configured rules, the allow list, and the
deny list, and `/permissions forget <n>` takes a remembered rule out of
the memory and the file in one motion, so that work asks again the next
time; `/permissions forget all` is the same motion over every
remembered rule at once. `/permissions repair` clears a standing damage
verdict: when a
session's permissions file was unreadable, the session runs failed
closed — side effects ask, and configured `allow` rules stay
suspended — until this command names the recovery, or the session
itself ends: a `/clear` rotation and a resume into a healthy session
adopt a fresh memory and put the config layer back as written (the
re-answers made along the way are kept; they never clear the posture
themselves).

Named presets make the session's choices reusable:

```toml
# [permissions]
# preset = "rust-dev"      # select a bundle below
# [permissions.presets.rust-dev]
# [[permissions.presets.rust-dev.rules]]
# outcome = "allow"
# shell_prefix = "cargo test"
```

`--permissions-preset rust-dev` selects one for a single run; `/preset
rust-dev` swaps the selection live — the very next dispatch evaluates
under the new join.

The mode is session state. `/mode <mode>` moves it live — even
mid-run, the very next tool call runs under the new mode — and the
session file remembers it, so a resume re-seats the session's own
mode whatever the configuration now says. The configuration's
`[runner] permission_mode` is the global default a fresh session
starts on, `--permission-mode` names the mode for one run and becomes
that session's standing override, and a `/clear`'s fresh session
falls back to the configured default. A `/mode` never writes the
config file: what one session chose cannot govern the next.

## Configuration

Configuration resolves in layers, each winning over the one below:

1. **Built-in defaults** — what an unconfigured `dch` runs.
2. **Your defaults file** — `~/.dch/config.toml` (a
   `~/.dch/config.local.toml`, when present, replaces it; `--config PATH`
   replaces both). Changes only by hand or by `/setg` and `/unsetg`, which
   edit one key in place, keep your comments and line endings (a file that
   mixes the two conventions takes its first line's), and validate before
   writing, under a companion lock file — `flock(2)` on Unix, so two `dch`
   sessions cannot lose each other's edit; where the kernel has no advisory
   lock, the atomic staging is the only guard.
3. **The session's own choices** — every `/set <key> <value>` (and
   `/preset`, `/model`) lands on the session's overlay, stored beside
   the transcript. A `/unset` drops one; a `/clear` drops them all but
   keeps the `/preset` selection; a resume carries them. They never touch
   your file. A launch `--model` outranks `/model` for the whole run.
4. **Launch flags** — this run's words: `--model`, `--theme`,
   `--reasoning-effort`, `--no-redact`, and the rest. Never stored — with
   one exception: `--permission-mode` becomes the opened session's
   standing override and is saved with it, until a `/clear`.

A session that never overrode a key follows your file when it changes
(the model excepted: a resume keeps the model the session last ran —
whichever command moved it; a mode the session opened under stands the
same way until a `/clear`); `/config` shows every value with its origin —
`s` set for this session, `f` from a flag, `*` differing from your default. A credential is
refused in session scope: put it in the defaults file
(`/setg api_key …`) or the provider's environment variable.

Configuration lives in `~/.dch/config.toml`; a
`~/.dch/config.local.toml`, when present, is loaded instead of it —
a complete replacement, not a field-level merge. Every field has a
default — an unconfigured `dch` works
against a local Ollama server. [`example.config`](./example.config)
documents every option with its possible values and defaults.

```toml
[api]
api_type = "ollama"               # ollama | openai | anthropic | gemini | deepseek |
                                  # grok | azure | moonshot | zai | bedrock | self_hosted
base_url = "http://localhost:11434/v1"   # OpenAI-compatible servers: include /v1
model = "qwen3.8:27b"
# api_key = "…"                   # optional; provider env vars also work
# fallback_model = "…"            # takes over when the primary fails repeatedly
# max_tokens = 32000              # output cap per model response
# context_window = 200000         # unset = discover from the provider
#                                 # (per-request share on local servers;
#                                 #  falls back to 200000); explicit wins

# [[models]]                      # more models, each selectable with --model
# model = "glm-4.6"               # required; also the name --model selects
# base_url = "https://api.z.ai/api/anthropic"
# api_type = "anthropic"          # its own endpoint, protocol, and credential;
#                                 # everything else inherits from [api]

[runner]
max_turns = 200
turn_timeout_secs = 300            # per-model-call streaming budget; ≥120 s, and the first-token wait is separately capped at 120 s
role = "general"                  # general | coding | refactor | debug | review | docs | tests
# permission_mode = "auto"        # auto | read_only | interactive (retired plan/accept_edits load, migrated) (see Permissions)

[display]
theme = "default"
# diff_layout = "inline"          # how edit diffs render in the
                                  # conversation: inline stacks removals
                                  # above insertions as full-width solid
                                  # bands; side-by-side pairs each removed
                                  # line with its replacement. Narrow
                                  # terminals fall back to inline
# diff_palette = "classic"        # the hues those bands paint with:
                                  # classic green/red (default), soft
                                  # lighter-green/dimmed-red for palettes
                                  # the saturated hues fight, or
                                  # blue-orange — the color-blind-safe
                                  # pairing
# mouse_capture = true            # the wheel scrolls dch; false hands
                                  # selection back to the terminal
verbosity = "normal"              # quiet | normal | verbose

# [[mcp.servers]]                 # external tool servers, connected over stdio
# name = "docs"
# command = "npx"                 # executable (resolved on PATH or absolute)
# args = ["-y", "@example/docs-server"]

# [skills]                       # Agent Skills, the open SKILL.md standard
# enabled = true                 # master switch; false removes the Skill tool
# project = true                 # .dch/.agents/.claude skills under the repo
# user = true                    # the same three names under the home directory
# dirs = []                      # extra roots, each an absolute path
# disable = []                   # skill names hidden from the session
# max_catalog_chars = 8000       # the `## Skill` catalog's budget in the prompt
# max_body_bytes = 131072        # one skill body or bundled file's budget; the dispatch cap below applies too
```

`[[models]]` entries are the models you switch between, one block each.
**The top entry is the default run** — reorder the list to change it —
and `dch --model NAME` picks any other by name, ignoring case, taking
that entry's endpoint, protocol, and credential with it. An entry states
what it needs and inherits the rest from `[api]`; name an optional
setting `""` to drop an inherited one. A name matching no entry stops at
startup and lists the configured ones. With no entries at all, `[api]`
is the whole configuration and `--model` just renames the model, as it
always has.

`mouse_capture = true` (the default) gives the app the wheel. Set it to
`false` to keep click-drag text selection with the terminal instead —
the two are mutually exclusive on terminals without a modifier bypass;
keyboard scrolling (PageUp/PageDown) still works either way.

See the `dch-config` crate docs (`make docs`) for the full schema.

## Development

Prefer the `Makefile` — every target maps 1:1 to a CI job:

```bash
make build       # cargo build --all-features
make check       # cargo check across the workspace
make test        # unit + integration + doctests
make clippy      # clippy --all-targets --all-features -- -D warnings
make fmt         # check formatting (CI-equivalent)
make lint        # auto-format (write)
make docs        # rustdoc with -D warnings
make boundary    # enforce crate-boundary rules (xtask)
make nodefault   # prove the workspace compiles without default features
make ci          # full local CI gate
make run ARGS="…"
```

The lint policy is deliberately strict: `clippy::pedantic` at warn
level with `-D warnings` in CI, and hard denials on `unwrap_used`,
`panic`, `todo`, `indexing_slicing`, arithmetic side effects, and
more. Errors are typed (`thiserror`); logs are structured
(`tracing`); every public API is documented (`cargo doc` runs with
`-D warnings`).

## Status

Pre-1.0. Working: the interactive TUI with multi-line input,
history, paste, and mouse-wheel scrolling, session auto-save (every
completed turn is persisted under `~/.dch/sessions/`), session resume
and listing (`--resume` / `--list-sessions`), single-run
mode with exit codes and done-files, the tool set above, MCP
attachment, roles, fallback models, permission gating (mode ×
category enforcement with the TUI approval overlay and
`--permission-mode`), signal handling, and the flight recorder:
`--telemetry` or `[telemetry] detail` records, into a private JSONL
file under `~/.dch/telemetry/`: from `lifecycle` up, the `tracing` events
at `info` or louder on the `dch::*`, `dch_loop::*`, `dch_tools::*` and
`dch_tui::*` targets and on loopctl's `engine` and `compact` targets; and
— at `full` or `trace` — the engine's own spans (`agent.run`,
`agent.turn`, `agent.tool`), the provider's rate-limit forensics, and the
`debug` events on those same targets; the detail level is editable from
the settings screen, and `[telemetry] level` installs a
log when `RUST_LOG` names none (an `http` sink, an `otlp` sink and a
`langfuse` sink are built in the default build: the first posts its
records as NDJSON to its URL, stripped of every class its `capture` line
does not list; the second exports the run's spans and metrics over OTLP —
and, with `logs = "on"` on its table, the host's `tracing` events as a
second OTLP signal to the same collector, in a build with
`telemetry-otel-logs`; a plain table carries none — its
`capture` list — narrowing the file's own `[telemetry] capture`, so a
class the file does not list rides no sink — deciding what content rides
the spans, at `detail = "full"` or `"trace"` alone (`prompts` and
`responses` together the turn's input and reply as `input.value` and
`output.value` — listed alone, neither leaves; `tool_io` a tool call's
arguments and result; each cut as the file's records are, and scrubbed when
`[security] redact_secrets` is on — a `/setg redact_secrets` moves the
spans' scrubbing once the rebuilt loop commits its new default, and leaves
it standing if the rebuild fails, while the file recorder keeps the policy
it started with until the next start;
`/set` refuses the key, redaction being the operator's and never a
session's — the raw `query`
never sent) and whether the prompt rides the shared
events every sink records, the file's among them; the third, the run as a
Langfuse trace with its scores, filed under the session's id — a resumed
session's runs beside the ones before it — metadata only,
the native route carrying no content by construction, or at `traces =
"otel"` the trace carried by the `otlp` sink and this one posting the
scores); a TUI on a terminal
whose log file cannot be
opened logs nothing rather than into the drawing, and says so on start.
The reader reads it back without a run: `--telemetry-list`,
`--telemetry-show <session>` and `--telemetry-tail <session>` — one line
per record, numbers and identifiers only, content under `--telemetry-full`
and only as the file holds it. The run's own log is no content destination
at any level: it records events alone and never a span's fields, so the
prompt, the reply and a tool call's arguments and result — which ride the
engine's spans for the exporters that capture them — reach no log line, in
text or in JSON, under `debug` as under `info`.

## License

Dual-licensed under **MIT OR Apache-2.0**, at your choice.
