# Flavite Features

This page describes the delivered editor capabilities of the Flavite desktop
app, in the shape of the finite command catalogue and the limits that bound
it. Everything here is a shipped surface: a listed command has production
behavior, availability, error handling, and a test (FEUX-0002 D-1).

---

## Editing model

Flavite is a **selection-first** editor: every edit operation acts on a
canonical *selection set* — an ordered, non-overlapping set of directed
ranges (each with an anchor and a head) plus one distinguished **primary**
member. Selections are:

- **Sorted** in document order and **non-overlapping** (adjacent ranges are
  kept separate; touching carets are absorbed into a range).
- **Grapheme-aligned**: endpoints always fall on extended-grapheme
  boundaries, even for a text that mixes combining marks, ZWJ sequences,
  or right-to-left scripts.
- **Bounded**: at most **10,000 members** per view. A command whose result
  would exceed the cap is refused whole, *before* any change, with the
  observed count (for example, `Would select 14,203 matches; the limit is
  10,000`).
- **Never empty**: a view always has at least one caret.

Editing happens in **atomic batches**: one command across N members is one
editor operation — one undo node, one notification, one selection-version
bump. Every mutation crosses the Session single-writer path; there is no
second buffer, no second undo tree, and no second matching engine.

![Three carets in one note, typing applied across the selection set](/screenshots/multi-cursor.png)

---

## Context Mode

![Context Mode COMMAND toolbar (Select, Go, Transform, Lines) above the editor](/screenshots/context-mode.png)

Context Mode is an optional selection-first command layer attached to one
editor view. Its horizontal toolbar sits inside the note pane, immediately
above the editing surface, with a permanently reachable **✕ Exit Context
Mode** control (highest priority, always visible even under overflow).

| Action | Keys (Linux/Windows) | Keys (macOS) |
|---|---|---|
| Enter / exit Context Mode | `Ctrl+Space` | `Ctrl+Shift+Space` |
| Exit Context Mode (toolbar / Esc behavior) | ✕ Exit control; `Esc` keeps primary | same |

While Context Mode is active, physical keys are interpreted as commands;
`Ctrl`/`Alt`/`Logo` chords never enter the grammar. The mode state is shown
in the toolbar badge; the detail row shows selection counts and messages.

### Command keys

| Key | Command | Effect |
|---|---|---|
| `i` / `Shift+I` | `editor.insert_start` / `editor.insert_line_start` | insert at each caret / at each line start (typing group) |
| `a` / `Shift+A` | `editor.insert_end` / `editor.insert_line_end` | insert after each caret / at each line end (typing group) |
| `o` / `Shift+O` | `editor.open_below` / `editor.open_above` | open a new line below/above each member (typing group); **auto-indent: copies source line's leading whitespace** |
| `c` | `editor.change` | delete each member's range and enter typing |
| `d` / `Shift+D` | `editor.delete` / `editor.cut` | delete each member / cut each member (copy joins with LF, then delete) |
| `y` | `editor.copy` | copy each member; fragments join with LF in document order |
| `p` | `editor.paste` | paste the single clipboard string at every member (broadcast) |
| `u` / `Shift+U` | `buffer.undo` / `buffer.redo` | shared-buffer undo/redo |
| `x` | `editor.select_line` | select the containing line of each member |
| `;` / `Shift+;` | `editor.collapse` / `workspace.command_palette` | collapse every range to its head / open the command palette |
| `/` / `Shift+/` | `workspace.find` / `workspace.replace` | owned find / replace bar |
| `f` / `Shift+F` | `editor.find_char` | **find character** forward / backward (see below) |
| `.` | `editor.repeat_last` | replay the last recorded command against the current selection set |
| `⇧G` | `editor.goto_line` | open line number draft or jump to line with pending count |
| `⇧.` | `editor.indent` | indent each member's containing line block by one unit (count: units) |
| `⇧,` | `editor.dedent` | dedent each member's containing line block by one unit (count: units) |
| `T` | `editor.menu_transform` | open **Transform** menu |
| `⇧T` | `editor.menu_lines` | open **Lines** menu |
| `Z` | `editor.menu_surround` | open **Surround** menu |
| `Escape` | `editor.context_back` | pop menus; collapse to primary; exit with hint |

### Motions

`h j k l` move left / down / up / right; `w b e` move to next word,
previous word, next word end (per member, with per-member preferred column).
Hold `Shift` to extend. Line and document motions live in the **Go** menu
(`g`): `h` line start, `e` line end, `t` document start, `b` document end.
The **Select** menu (`v`) has `w` select word, `x` select line, `a` select
all.

### Count prefix (numeric grammar)

Digits 1-9 start or extend a pending count prefix; 0 extends only (a leading
0 is not a count and dispatches as an unbound key). The count is capped
at 10,000: digits that would exceed the cap are refused with the cap named
and **clears** the count. The count renders in the detail strip as a prefix
(e.g., `3·` for count=3).

Count acceptors (commands that multiply by the count):

- **Motions**: `h j k l w b e` — each member applies the motion `count` times
  in one plan
- `x` (`editor.select_line`) — selects `count` lines from each member's
  first line
- `f` / `⇧F` (`editor.find_char`) — finds the `count`-th occurrence of the
  character per member
- `.` (`editor.repeat_last`) — replays the last command `count` times
  (sequential replays; each replay is its own undo node)
- `⇧G` (`editor.goto_line`) — with pending count, jumps to line `count`
- `⇧.` / `⇧,` (`editor.indent` / `editor.dedent`) — applies `count` indentation units

Clearing: the count clears on escape, menu open, entering typing, unbound
key, and after any command dispatch (even if refused).

### Find character (`f` / `Shift+F`)

`f` (forward) or `Shift+F` (backward) enters a **"Waiting for character…"**
capture state. The next event carrying a produced character resolves the
command; the caret moves to the next occurrence of that character after
each member's head (extend with `Shift` held at resolution). Dead keys and
modifier-only events are ignored (never committed); `Escape` cancels back
to commands; any mode exit cancels.

### Transform menu (`T`)

The **Transform** menu provides case and number operations that act on
each selection independently as pure planners (one atomic undo node each).

| Accelerator | Command | Effect |
|---|---|---|
| `u` | `editor.case_upper` | uppercase each character in each selection |
| `l` | `editor.case_lower` | lowercase each character in each selection |
| `s` | `editor.case_swap` | swap case of each character (cased→other case, uncased unchanged) |
| `t` | `editor.case_title` | title-case each word: first cased character uppercased, rest lowercased (UAX #29 word boundaries) |
| `n` | `editor.number_inc` | increment the first number in each selection; leading-zero width preserved |
| `d` | `editor.number_dec` | decrement the first number in each selection; leading-zero width preserved |
| `q` | `editor.number_sequence` | replace each selection's number with its document-order index (1-based); whole command refused if any selection has no number |
| `e` | `editor.tabs_to_spaces` | convert leading tabs to spaces (per line block; unit: detected tab width) |
| `r` | `editor.spaces_to_tabs` | convert leading spaces to tabs (per line block; unit: detected tab width) |

**Number scanning**: the first (leftmost) maximal run `[+-]?[0-9]+` fully inside
the selection range. For an empty selection (caret), scans outward from the
caret within UAX #29 numeric word boundaries. Integer-only; decimals scan
as the integer part only.

**Width preservation**: `007` + 1 → `008`; `099` + 1 → `100` (pad drops when
width grows). i64 bounds: values at `i64::MIN`/ `MAX` refuse with the number
named.

**Empty selection behavior**: uses the grapheme policy — the first grapheme
forward or the preceding non-newline grapheme.

**Indentation unit detection** (for indent/dedent and tabs↔spaces): a pure,
deterministic detector analyzes non-blank lines' leading whitespace.
Style is determined by majority vote of first whitespace character (tab vs
space); width is the smallest mode of all-space runs of 1–8 spaces; ties
use the smallest width; no signal defaults to `(Space, 4)`. The chosen unit
is reported in the completion message (e.g., "Indent · unit: 4 spaces").
Blank/whitespace-only lines are untouched by indent/dedent; conversion
commands include them (their entire content is indentation).

### Lines menu (`⇧T`)

The **Lines** menu operates on the *containing lines* of each selection
(the union of complete lines that intersect each member's range). All
operations are per-member: each member's block is transformed independently.

| Accelerator | Command | Effect |
|---|---|---|
| `s` | `editor.lines_sort_asc` | sort lines byte-lexicographic, stable within block |
| `d` | `editor.lines_sort_desc` | sort lines inverse byte-lexicographic, stable |
| `n` | `editor.lines_sort_numeric` | sort by first integer per line (sign-aware); lines without numbers sort after numbered lines, stable |
| `j` | `editor.lines_join` | replace interior newlines with single space; single-line member is no-op |
| `c` | `editor.lines_duplicate` | insert a byte-exact copy of each block immediately below it; after-set keeps original members |
| `e` | `editor.lines_dedupe` | remove lines that exactly equal an earlier line in the same block (byte-exact before newline) |
| `h` | `editor.lines_shuffle` | Fisher-Yates shuffle within each block; seeded by splitmix64 from system time |
| `u` | `editor.lines_move_up` | swap each block with the adjacent line-block above; refuses if any block is at BOF or overlaps |
| `k` | `editor.lines_move_down` | swap each block with the adjacent line-block below; refuses if any block is at EOF or overlaps |
| `a` | `editor.lines_align` | align lines on a literal delimiter: for each line containing the delimiter, pad the prefix with spaces so all delimiters align to the widest prefix in the block; opens draft host |

**Alignment draft**: `⇧G` without count opens a number draft; `a` in Lines menu
opens a text draft for the delimiter. Empty delimiter refuses at admission.

### Surround menu (`Z`)

The **Surround** menu adds, changes, or deletes surrounding delimiter pairs
using a unified `AwaitArgs` capture state (generalized from `AwaitChar`).

| Accelerator | Command | Args | Effect |
|---|---|---|---|
| `a` | `editor.surround_add` | 1 char | wrap each member with the pair; self-pair by construction for non-bracket chars |
| `c` | `editor.surround_change` | 2 chars | change existing surrounding pair: first char = old pair, second char = new pair |
| `d` | `editor.surround_delete` | 1 char | delete surrounding pair |

**Pair table**:
- Nesting pairs: `()` `{}` `[]` `<>` — scanner respects nesting depth
- Self-pairs: `"` `'` `` ` `` — same character both sides, non-nesting
- Any other printable character creates a self-pair by construction

**Scanning**: per member, finds the *innermost enclosing occurrence* of the
requested pair. For nesting pairs, uses depth-0 matching (innermost complete
pair). For self-pairs, finds the nearest enclosing occurrence.

**Failure semantics**: all-or-nothing. If any member has no enclosing pair,
the **whole command refuses** with the count of failing members (e.g., "3 of 5
selections have no enclosing (").

**Empty selection**: surround add on an empty member (caret) wraps the empty
range at the caret position.

**Capture state**: `AwaitArgs` replaces the former `AwaitChar` state. First
printable resolves index 0; for `surround_change`, second printable resolves
index 1. `Escape` cancels the whole capture. Menu keys cancel capture then
open the menu. Dead keys and modifier-only events are ignored.

### Repeat last (`.`)

Replays the last recorded class-E command against the **current** selection
set. Every command is a pure planner, so re-dispatching the same invocation
against a new set re-targets for free (free re-targeting).

**Recorded commands**: all class-E mutators including:
- All edit commands (delete, cut, paste, change, insert variants)
- All Transform menu commands
- All Lines menu commands
- All Surround menu commands

**Not recorded**: class-S selection commands, undo/redo, copy, goto-line,
menu openers, and `repeat_last` itself.

**Register**: lives and dies with the Context Mode session. Mode exit clears
it. Never persisted, never synced.

**`count·`**: with a pending count `N`, replays the last command `N` times
sequentially. Each replay re-plans against the post-previous state. A replay
that refuses (read-only, stale, disabled, pair-not-found, no-number) stops
the run with its reason; no rollback across replays (each replay is its own
undo node).

**Idempotence**: `.` replays the last *recorded* command, not the last `.`.
So `..` is idempotent — it replays the same original command twice.

**Refusals**: leave the register unchanged. Common refusal reasons include
"No command to repeat" (empty register), "Repeat was refused; source changed",
or command-specific reasons like "pair not found".

### Go to line (`⇧G`)

Jumps to a specific line number. Two behaviors:

- **With pending count N**: jump immediately to line N, column 0 (start-of-line
  semantics). Refuses if N = 0 or N > line count with the bound named.
- **Without count**: opens the number draft host; Enter dispatches to line N;
  `Escape` cancels. Same validation (1..line_count).

**Draft host**: a per-tab input row in the toolbar. Only one draft open per
tab, mutually exclusive with the matches draft. Number fields validate on
Enter: empty or out-of-range refuses with the line count named.

### Typing

Typing (`i a I A O o c` and ordinary text while a typing group is open)
inserts at **every caret** in one atomic batch under one undo group. The
group seals on repositioning, blur, or exit. `Escape` returns to commands;
the group stays undoable as one step.

### Selection-only commands

These change the selection set but create **no undo entry** and make no
text change:

| Command | Effect |
|---|---|
| `editor.keep_primary` | drop all members but the primary |
| `editor.collapse` | every range collapses to a caret at its head |
| `editor.clear_selection` | single caret at the primary head (at N=1 identical to collapse) |
| `editor.rotate_primary` | primary advances to the next/previous member |
| `editor.flip_selections` | swap anchor and head on every member |
| `editor.trim_selections` | trim whitespace from each member's edges; empty results become carets at the trim position |
| `editor.invert_selections` | line-bounded complement: for every line intersecting the set, the unselected spans of that line become the new set |
| `editor.add_caret_above` / `editor.add_caret_below` | one caret per member on the adjacent visual row; refused if the row does not exist or the cap would be exceeded |

### Pointer vocabulary

- Plain **click** replaces the set with one caret; **drag** selects one range.
- **Double / triple click** select word / line.
- **Shift-click** extends the primary.
- **Mod-click** (Ctrl/Cmd) toggles a caret: removes a caret that lands
  inside an existing selection (never the last), otherwise adds one.
- **Mod-drag** adds a range.
- **Right-click** enters Context Mode: inside any member it keeps the set;
  otherwise it selects the word/caret at the pointer.

### Multi-selection in ordinary Edit (OFF state)

Leaving Context Mode with more than one selection keeps them: the set
renders with a **muted fill** and a visible non-color count ("N selections")
in the note header/footer. In ordinary Edit, `Escape` first collapses
additional selections, then a remaining range to its head. Text drag-to-move
stays enabled outside Context Mode.

---

## Match-driven selection (select matches / split)

Both commands operate **document-wide** on the current frozen revision and
**replace** the whole selection set. They use the existing find engine
(literal or regex); no second matcher exists.

| Command | What it does |
|---|---|
| `editor.select_matches` | selects every match of the query (literal or regex, case-sensitive optional). |
| `editor.split_selection` | the Kakoune `S` complement: selects the gaps *between* matches, document-wide (leading/trailing gaps included only when nonempty). |
| `editor.keep_matching` | filters the *existing* selection set: with `keep`, only selections containing at least one match survive; without it, matching selections are dropped. Refused whole if the filter would empty the set. |

![Select-matches preview: four matches outlined before applying](/screenshots/select-matches.png)

Both are available from the **Select** menu and the command palette. From
the menu, the command opens an owned query row in the note pane with
literal/regex/case toggles; a **draft** collects matches and paints them as
an **outline overlay** — the committed set is untouched until you choose
**Apply** (Enter). `Escape`/Close discards the preview with zero effect. If
the source changes while the preview is open, Apply re-collects before
installing.

Refusal rules (all atomic — the committed set is left unchanged):

- **Zero matches** — `NoMatches`: nothing changes (a selection set is never
  empty; "select nothing" is not expressible).
- **Zero-width matches** (`select_matches`) — refused with the count of
  zero-width hits (`ZeroWidthMatches 5`): a zero-width span cannot become a
  selection. Navigation/replace of zero-width matches keeps working through
  the existing find semantics.
- **No gaps** (`split_selection`) — `NoGaps`: matches exist but no nonempty
  text lies between them; the prior set is kept.
- **Over the cap** — refused with the observed count
  (`TooManySelections 14000`) before anything is materialized or installed.
- **Regex worker unavailable** — a typed, actionable error naming the
  executable path; literal mode and typing/Exit keep working.

---

## History: budgets, eviction, truncation

Editing history is in-memory and bounded per buffer: **128 MiB / 10,000
nodes** retained per buffer, **512 MiB** app-wide. Accounting counts unique
retained text plus selection metadata per recorded edit. When a budget is
reached, eviction is deterministic and **oldest-first** (off-path branches
first, then the oldest removable prefix of the current path); the current
node and any restore target are never evicted.

- An operation whose history could not be reserved is **refused before any
  mutation**, with a typed limit error — a giant edit can never silently
  become non-undoable.
- The **Editing history** chooser marks truncation: "Earlier states removed
  to stay within the memory budget (oldest retained #N)." Chips referencing
  evicted states are disabled with a reason.
- A live page/cursor invalidated by eviction reports `HistoryChanged` and
  refreshes.
- History is process-local: closing the last buffer owner clears it; nothing
  is serialized.

---

## Diagnostics and the burst hint

A bounded, content-free diagnostics ring (≤1,000 events, ≤512 B each) tracks
outcomes locally: operation tickets issued/applied/refused/cancelled/
expired/deduplicated, selection operations, match collection/preview/commit,
history page/restore/evict, clipboard, and burst hints. It is in-memory,
cleared on exit, and exported **only** by the explicit palette command
`editor.diagnostics_export` (content-free by schema — no note text,
clipboard values, queries, or paths are ever recorded).

**Burst hint:** five or more accelerator activations within 1.5 s, of
which at least four are mutating or typing-entry, shows a non-blocking
banner once per 30 s offering exactly two actions — **Exit Context Mode**
and **Open history**. It never offers an "undo burst" action (shared-buffer
edits make that promise false), it never blocks, and it is dismissible.
The hint can be disabled with the typed setting
`editor.burst_hint_enabled = false` (default `true`).

---

## Limits and guards

| Limit | Value |
|---|---|
| Maximum selections per view | 10,000 |
| Maximum query length (find / select matches) | 8 KiB |
| History retention per buffer | 128 MiB / 10,000 nodes |
| History retention app-wide | 512 MiB |
| Diagnostics ring | ≤1,000 events, ≤512 B each |
| Count prefix cap | 10,000 |

Count-specific notes:

- Numpad digits (`Numpad0`-`Numpad9`) are **not** count inputs; they dispatch
  as unbound key notices. Only top-row digit positions are captured.
- The count indicator renders in the detail strip as `{N}·`; it never resizes
  the toolbar (interior text only).

Guards:

- **Link insertion** with more than one caret is refused with
  "Choose one caret to insert a link." (a link has one anchor).
- **Stale operations** are refused with zero effect: stale revision, stale
  selection version, replaced buffer incarnation, read-only targets, and
  replayed/expired/cancelled tickets each leave text, revision, undo depth,
  and format byte-identical. No-op edits create no history node.
- **No compatibility layer**: there are no aliases, shims, stubs, or
  placeholder controls. Old command IDs are never kept as aliases.

---

## Settings profiles (FEUX-0003)

Profiles capture the delta from descriptor defaults for visible settings only.
They are inert TOML documents stored under `<vault>/.flavite/profiles/` and are
**not** live-linked: they are explicitly applied through the existing settings
funnel (one CAS write per apply).

### Profile operations

| Operation | Effect |
|---|---|
| **Create** | Captures current resolved settings as delta from defaults; hidden keys and unknown keys are excluded |
| **Apply** | Atomic document write: merges profile into current settings; one-frame live adoption; reports counts |
| **Import** | Creates a profile from a TOML file (≤ 64 KiB); schema > 2 refused; unparseable refused |
| **Export** | Writes profile TOML to a chosen path; overwrite allowed |
| **Delete** | Removes profile from store; confirmation required |

### Limits

| Limit | Value |
|---|---|
| Maximum profiles | 64 |
| Maximum profile size | 64 KiB |
| Maximum profile name length | 64 bytes |

### recovery

Every apply creates a pre-write backup (`settings.toml.bak`). The Settings tab
carries a persistent **"Restore last settings backup"** affordance that reloads
the backup, byte-identical.

---

## Rebindable Context Mode keys (FEUX-0003)

Context Mode key bindings are fully rebindable via the
`shortcuts.context_keys` setting. The keymap is data-driven, validated as a
whole layer, and rebuilt synchronously at every settings adoption.

### Binding tokens

| Token format | Meaning |
|---|---|
| `physical:KeyD` | Bare position (KeyD) |
| `shift+physical:KeyD` | Shifted position (⇧D) |
| `unbound` | Remove the binding |

Position names are the 35-member vocabulary: all 26 letters plus
`Semicolon`, `Quote`, `Comma`, `Period`, `Slash`, `Backslash`,
`BracketLeft`, `BracketRight`, `Minus`, `Equal`.

### Binding families

- **Commands**: `editor.delete`, `editor.paste`, etc. (can use bare or shift)
- **Motions**: `editor.motion.previous`, etc. (bare only; shift always means extend)
- **Menu openers**: `editor.menu_select` (KeyV), `editor.menu_go` (KeyG) (bare only)
- **Menu accelerators**: command ids scoped by menu (bare only)

### Validation rules

1. **Injectivity**: no two root bindings share the same (position, shift) slot
2. **No shift on motions**: `shift+physical:KeyH` on a motion is a validation error
3. **Unknown ids**: binding to a non-existent id is refused
4. **Unknown positions**: binding to a non-admitted position is refused
5. **Whole-layer rejection**: any violation rejects the entire user layer; effective keymap = pure default

### Labels

Context Mode hints derive from the effective keymap and the declared
keyboard layout (`appearance.keyboard_layout`). Supported layouts:
`qwerty`, `dvorak`, `colemak`, `azerty`, `qwertz`. Labels show the unshifted
glyph for the position (e.g., on Dvorak, position KeyD renders as `e`);
shifted bindings show `⇧` + unshifted glyph.

### Layout tables

Each layout maps all 35 positions to their produced glyph. The declared
layout is user-asserted; verification from observed characters is a
follow-on.

---

## Keyboard layouts (FEUX-0003)

The `appearance.keyboard_layout` setting declares the physical keyboard layout
for Context Mode hint rendering. The setting has no effect on key behavior
— only on label display.

Supported layouts: QWERTY, Dvorak, Colemak, AZERTY, QWERTZ.

| Layout | Example mappings |
|---|---|
| QWERTY | `KeyD` → `d`, `KeyE` → `e` |
| Dvorak | `KeyD` → `e`, `KeyE` → `.` |
| Colemak | `KeyD` → `s`, `KeyE` → `f` |
| AZERTY | `KeyA` → `q`, `KeyQ` → `a` |
| QWERTZ | `KeyY` → `z`, `KeyZ` → `y` |

---

## Out of scope (deferred)

Registers and clipboard history, macros, shell pipes, LSP refactoring,
per-selection regex split/keep/drop, rectangular/column selection, and
scoped/union selection matching across views are not shipped and are not
planned in the current release horizon.

Note: The following features were previously deferred but are now shipped
as part of FEUX-0004: `.` repeat-last-change, counts (`3dw`), surround,
case/style/line transforms.
