---
name: tui
description: Open a terminal UI that you write as a json-render spec in an iskra pane beside yours — buttons to approve something, a list or table to pick from, a form, a live dashboard with meters and charts — get back what the person chose when it closes, and read or press its controls with the iskra-tui MCP tools. Use it when $ISKRA_PANE is set and the person asks for a TUI, a dashboard or a chart, or when controls or live numbers work better than text (approving a deploy, picking items, filling in values, watching a benchmark or a test run).
---

# iskra TUIs

`T="${CLAUDE_SKILL_DIR}/../../bin/iskra-tui"` is the helper. It needs Node.js 24 or later.

1. Run `"$T" prompt` once. It prints the components, their props, the actions and the spec format.
2. Write the spec to a file: JSON patches one a line, as the prompt shows, or one JSON object with
   `root`, `elements` and `state`. Put only real data in it: what you read, measured or were
   given. Never fill a table, chart or result with made-up example values. With no data yet,
   seed an empty array or a "no data yet" text, and send the data through the feed (step 5).
3. Run `"$T" check FILE`, then `"$T" preview FILE` (`--size 100x30`) to see the first screen as
   text. Fix the file until both look right.
4. Run `"$T" open FILE` with your Bash tool **in the background**. It opens the TUI in a split to
   the right of your pane (`--down` below it, `--popup` floating) and focuses it, then waits until
   it closes. When it closes, it prints the outcome as JSON, `{"exitCode", "result", "state"}`,
   and you are notified. Continue from it. If the person closes the pane instead, it exits 1 and
   says there is no outcome.
5. For live data (a dashboard, a benchmark, a long test run), open it with `--feed FEED` and append
   JSON patches to FEED, one a line, while it runs:
   `echo '{"op":"replace","path":"/state/progress","value":0.6}' >> FEED`, or
   `{"op":"add","path":"/state/rows/-","value":{...}}` to add a row. Patches can change elements
   too. Values the person changed in the TUI stay as they set them. A script you start can write
   the feed itself, so the TUI updates without you.
6. While it is open, the `snapshot` tool (iskra-tui MCP server) returns its components, their
   state and the screen, and `act` runs steps on them: `{"ref": "ok", "action": "press",
   "args": ["enter"]}` presses a button, `focus` and `type` work as named. `press` takes the key
   to press. Use `act` only when the person asks you to use the TUI for them.

Give each button that ends the TUI an `exit` action with a `result` that says what the person
chose, and `code` 1 for a cancel. Ctrl+C in the TUI closes it with no result.

The TUI is for the person in front of the screen. To ask one quick question or a pick from a
list, `iskra input` / `iskra pick` (the `iskra` skill) are lighter.
