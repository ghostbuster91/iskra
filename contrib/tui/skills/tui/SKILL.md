---
name: tui
description: Open a terminal UI in an iskra pane beside yours — a live progress dashboard for a test run, build or benchmark from a ready template, or a spec you write as json-render with buttons to approve something, a list or table to pick from, a form, meters and charts — get back what the person chose when it closes, and inspect, patch or drive its controls over `iskra pane` structured capabilities. Use it when $ISKRA_PANE is set and the person asks for a TUI, a dashboard or a chart, to see something live, or when controls or live numbers work better than text (approving a deploy, picking items, filling in values, watching a benchmark or a test run).
---

# iskra TUIs

`T="${CLAUDE_SKILL_DIR}/../../bin/iskra-tui"` is the helper and `E="${CLAUDE_SKILL_DIR}/../../examples"`
holds its examples (`${CLAUDE_SKILL_DIR}` is the directory of this file). A shell variable does not
last from one Bash call to the next, so write the two paths out in each command. It needs Node.js 24
or later.

## Open first, fill afterwards

The person is watching the screen. Open the TUI with your first command after reading this, then
send it data. Everything you need is on this page: don't read the helper's source, and don't check
or preview before opening, because `open` refuses a spec with problems and prints them.

`open` runs with your Bash tool **in the background**. It opens the TUI in a split to the right of
your pane (`--down` below it, `--popup` floating), prints `pane=<id>` to stderr, and waits until it
closes. The focus stays where the person has it, who may be typing in another pane, tab or session.
Pass `--focus` only when they asked to be taken to the TUI. A popup always takes the keyboard of
your session, whichever tab it shows, so use `--popup` only when they asked for one. `--feed FILE` makes the TUI apply every JSON patch line that FILE holds or
that is appended to it later, so a script needs no pane id to update it. FILE's directory has to
exist; the file itself does not, and whatever writes the feed can start in the same turn as `open`,
before or after it.

For a dashboard the work ends when the job does: report from the job's own output, and leave the
TUI open for the person to close. Its `open` command keeps running until then, which is expected.
You don't need to capture the pane to confirm it is drawing.

### A run with progress: no spec to write

For a test run, a build, a benchmark, a migration or any job with steps, open the progress template:

```bash
"$T" open "$E/progress.json" --feed /path/you/pick/run.feed
```

It draws a header, a meter, a trend line, a table, a Problems box and a Log box, all from state.
Set what you have by appending lines like
`{"op":"replace","path":"/state/phase","value":"Running"}` to the feed:

| State key | What it shows |
| :--- | :--- |
| `title` | the window's title |
| `phase`, `detail`, `elapsed` | the header line: a short state word, what is going on now, the time so far |
| `bad` | `true` turns the phase and the meter red |
| `progress`, `summary` | the meter, from 0 to 1, and the line above it |
| `trend`, `trend_label` | numbers for a sparkline, hidden while `trend` is empty |
| `columns`, `rows` | the table: `[{"label","width","align"}]` and `[{"value","cells":[strings]}]` |
| `problems`, `log` | lines of the two boxes; the Log follows its end |

For `cargo test` the feed is written already. Start it in the background too, from the workspace's
root and where `cargo` is on PATH. With no arguments it tests the whole workspace. When the run
ends it prints one JSON line with the totals, the failed tests and the path of cargo's full output
(`log`), and exits with cargo's code:

```bash
"$E/cargo-test.ts" /path/you/pick/run.feed [cargo test arguments]
```

For another tool, write a script like it: parse the tool's output, and a few times a second
append a `replace` patch for each state key that changed.

### Anything else: write the spec and open it in one command

```bash
"$T" open - --feed /path/you/pick/ui.feed <<'EOF'
{
  "root": "main",
  "state": { "branch": "feat/parser", "checks": [] },
  "elements": {
    "main": { "type": "Stack", "props": { "direction": "vertical", "gap": 1, "padding": 1, "border": "rounded", "title": "Merge" }, "children": ["what", "checks", "buttons"] },
    "what": { "type": "Text", "props": { "content": { "$template": "Merge ${/branch} into main?" }, "bold": true }, "children": [] },
    "checks": { "type": "Table", "props": { "columns": [{ "label": "Check", "width": 30 }, { "label": "Result", "width": 10 }], "rows": { "$state": "/checks" } }, "visible": { "$state": "/checks/0" }, "children": [] },
    "buttons": { "type": "Stack", "props": { "direction": "horizontal", "gap": 2, "size": 1 }, "children": ["merge", "cancel"] },
    "merge": { "type": "Button", "props": { "label": "Merge", "tone": "success" }, "on": { "press": { "action": "exit", "params": { "result": "merge" } } }, "children": [] },
    "cancel": { "type": "Button", "props": { "label": "Cancel", "tone": "destructive" }, "on": { "press": { "action": "exit", "params": { "code": 1, "result": "cancel" } } }, "children": [] }
  }
}
EOF
```

A spec is one JSON object: `root` names an element, `elements` maps a key to
`{ "type", "props", "children": [keys] }`, and `state` seeds the data. `visible`, `on` and `repeat`
sit beside `props`, not inside it.

## Spec reference

Components and their props (`tone` is one of `default`, `primary`, `success`, `destructive`,
`muted`, `highlight`, `selected`, `code`, `link`, `heading`, `border`, `match`):

- **Stack**: `direction` (`vertical` or `horizontal`), `gap`, `padding` (a number or `[rows, columns]`), `border` (`rounded`, `single`, `double`, `heavy`), `title`, `tone`, `bg`. Has children.
- **Text**: `content`, `tone`, `bold`, `dim`, `italic`, `underline`, `strikethrough`, `fg`, `bg`, `link`, `wrap`.
- **Markdown**: `content`.
- **Table**: `columns` (`[{ label, width?, align?: left|right }]`), `rows` (`[{ value, cells: [strings] }]`), `value`, `label`. Events: `change`, `select`, `highlight`.
- **Listbox**: `items` (`[{ value, label }]`), `value`, `label`. Events: `change`, `select`, `highlight`.
- **CheckboxGroup**: `items`, `value` (array of strings), `label`. Events: `change`, `highlight`, `submit`.
- **Tabs**: `items`, `value`, `label`. Has children. Events: `change`.
- **Input**: `value`, `placeholder`, `label`. Events: `change`, `submit`.
- **Textarea**: `value`, `placeholder`, `submitShortcut` (`enter` or `mod+enter`), `label`. Events: `change`, `submit`.
- **Button**: `label`, `tone`, `disabled`. Events: `press`.
- **Dialog**: `open`, `title`, `dismissible`, `width`, `height`. Has children, floats over the rest. Events: `open`, `close`.
- **ScrollArea**: `lines` (array of strings) or `content`, `mode` (`plain`, `markdown`, `diff`), `stickToEnd`, `offset`.
- **Meter**: `value` from 0 to 1, `label`, `tone`, `trackTone`.
- **Sparkline**: `values` (numbers), `label`, `min`, `max`, `tone`.
- **Chart**: `series` (`[{ values, tone? }]`), `min`, `max`.
- **Canvas**: `mode` (`blocks` or `braille`), `shapes` (points, lines, rects and circles with a `color`).

Every component but Dialog also takes `size`.

Values from state, usable for any prop:

- `{ "$state": "/path" }` reads a value; `{ "$bindState": "/path" }` on an input's `value` also writes it back.
- `{ "$template": "Done ${/done} of ${/total}" }` builds a string.
- `{ "$cond": { "$state": "/bad" }, "$then": "destructive", "$else": "success" }` picks one of two values.
- `"visible": { "$state": "/rows/0" }` shows an element only when the value is truthy; add `"not": true`, or one of `eq`, `neq`, `gt`, `gte`, `lt`, `lte`, to compare.
- `"repeat": { "statePath": "/items", "key": "id" }` draws the element's children once per array item; inside them `{ "$item": "field" }` reads the item.

Actions, bound as `"on": { "press": { "action": "...", "params": {...} } }`:

- `exit` with `{ "result": ..., "code": 0 }` closes the TUI and gives you the result.
- `setState` with `{ "statePath": "/path", "value": ... }`; `pushState` and `removeState` change arrays.

Layout:

- `size` is how much of its parent Stack an element takes along the Stack's direction: a positive
  integer is cells (rows in a vertical Stack, columns in a horizontal one), a negative integer is a
  share of the room left over (`-2` gets twice what `-1` gets).
- Without `size`, in a vertical Stack: Text takes its lines, Button 1 row, Meter 1 (2 with a
  label), Sparkline 3 (4 with a label), Chart and Canvas 8, a Table or Listbox of up to 8 rows its
  rows; a longer one and a ScrollArea share what is left.
- Give a horizontal Stack that is one row of the screen its own `size` (`1` for a line of Text or
  Buttons). Otherwise a child's `size`, meant as its width, also counts as the row's height.
- A ScrollArea's `label` is not drawn: put the ScrollArea in a Stack with a `border` and a `title`.

`"$T" prompt` prints the full reference (nested repeats, watchers, every prop). You rarely need it.

## While it is open

- **Live updates:** append patch lines to the feed, or call the TUI's pane directly:
  `iskra pane call <pane> patch '{"op":"replace","path":"/state/progress","value":0.6}'`
  (`{"patches":[...]}` for a batch). `add` with a path ending in `/-` appends to an array. Values
  the person changed in the TUI stay as they set them.
- **See it:** `iskra capture <pane>` prints its screen. `"$T" preview SPEC --feed FEED` draws a spec
  off-screen with the patches a feed holds, for when the layout looks wrong.
- **Inspect and drive:** `iskra pane state <pane> --json` reads its state (`tui`, `status`,
  `opened_by`, `state`), `iskra pane call <pane> snapshot --json` returns its components and screen,
  and `iskra pane call <pane> act '{"steps":[{"ref":"ok","action":"press","args":["enter"]}]}'`
  runs steps (`focus`, `press`, `type`, or a component action). Use `act` or `exit` only when the
  person asks you to operate or close the TUI for them. `iskra pane caps --all --json` finds the
  pane if you lost its id.
- **When it closes,** `open` prints the outcome as JSON, `{"exitCode", "result", "state"}`, and you
  are notified. Continue from it. If the person closes the pane instead, it exits 1 and says there
  is no outcome. Ctrl+C in the TUI closes it with no result.

## Rules

- Show only real data: what you read, measured or were given. Never fill a table, chart or result
  with made-up example values. With no data yet, seed an empty array or a "no data yet" Text and
  send the data live.
- Give each button that ends the TUI an `exit` action with a `result` that says what the person
  chose, and `code` 1 for a cancel.
- Nothing typed in a TUI is hidden: it is in the pane's state, in the outcome and on the screen. Ask
  for a password or a token with `iskra input --password` instead.
- The TUI is for the person in front of the screen. To ask one quick question or a pick from a
  list, `iskra input` / `iskra pick` (the `iskra` skill) are lighter.
