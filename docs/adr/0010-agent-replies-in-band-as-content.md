# ADR-0010: Agent Replies Travel as Content (`OSC 7502`); Turn Starts Are Tracked Marks

- **Status:** Accepted
- **Date:** 2026-11-30

## Context

Shell integration (`OSC 133`) lets iskra jump between prompts and copy a command's output, because a
shell's output is plain text between two marks. Users want the same for coding agents: jump to the
previous turn, and copy (or send to another agent) what the agent replied.

An agent's screen is TUI output: spinners, tool boxes, the input box, hard wraps and constant
redraws. Even exact start/end rows would copy that clutter, not the reply. Reusing `OSC 133` was
considered and rejected:

- It carries positions only, so it can't give clean text.
- The agent runs inside the shell's open `133;C` block. An agent-emitted `133;A` would end that block
  early in Ghostty's model, and Ghostty may treat `133;A` as a fresh-line request, moving the
  cursor in the middle of a TUI redraw.
- The prompt flag is stored on the row, which a TUI erases and rewrites constantly.

Agents also don't emit any of this today. Claude Code reports turns only through hooks, and a hook
must not write escape sequences to the shared tty, because its bytes can land inside the TUI's own
sequences.

## Decision

1. **Replies travel as content.** The Agent Turn Protocol
   ([`OSC 7502`](../protocols/agent-turn-protocol.md)) carries the reply as Base64 chunks between
   `begin` and `end`. The screen is never parsed for it.
2. **One record, two inputs.** The server keeps per-pane turns (`turns.rs`): the open turn's
   reassembly buffer (only while a turn is open) and up to 32 completed turns (4 MiB total). In-band
   `OSC 7502` and the IPC side channel (`ClientMsg::SetTurn`, `iskra set-turn`, used by the Claude
   Code plugin's `UserPromptSubmit`/`Stop` hooks) feed the same record.
3. **Turn starts are tracked grid refs, not row flags.** A `begin` creates a libghostty-vt tracked
   grid ref (`ghostty_terminal_grid_ref_track`) on the cursor row. It follows its row through
   scrolling, scrollback pruning and reflow, and survives the TUI rewriting the row's cells. For
   in-band `begin` the VT write is split at the end of the sequence, so the mark is the exact
   cursor row at that point of the stream. For IPC `begin` the server looks for the prompt text
   between the top of the active area and the cursor, falling back to the cursor row. A mark on
   the screen that isn't active (primary vs. alternate) isn't reported. Marks in the scrollback are
   released when a program erases it (`CSI 3 J`): the library would move them to the first row left.
4. **Turns are blocks, like command outputs.** Prompt jumps stop at turn starts as well as `OSC 133`
   prompts. `QueryCommandOutput` resolves a row to whichever anchor is nearest above it, a shell
   prompt or a turn start. For a turn, it returns the reported text (`yank`) and the rows from the
   start mark to the end mark (`select`). `WireBlockSource` lets the CLI ask for one kind only. So
   copy mode `y`/`o`/`a`, `{`/`}`, yank-last-output and send-last-output work on agent turns without
   new keys.
5. **One scanner pass.** `OSC 7502` shares the `OSC 7501` byte scanner (same framing and limits). The
   prefix match takes `7501;` or `7502;`, so PTY output is still walked once.
6. **Trust.** Any pane may emit turns (no `OSC 7501` prerequisite; live tracked marks are capped
   against floods). Anything sent elsewhere is labelled with its source pane and app (`Reply from
   pane %12 (claude-code, ~/wt/x):`), C0/DEL/C1 control characters other than `LF` and `HT` are
   stripped when pasting into a pane, and nothing acts on a turn by itself.

## Consequences

- Copying an agent's reply gives clean Markdown, never TUI output. That works the same through hooks
  today and natively once agents emit `OSC 7502`.
- Each tracked ref adds bookkeeping to page-list mutations. The cap (32 turns × 2 marks per pane)
  bounds it, and evicted or replaced turns release their marks.
- An IPC turn start is approximate: a hook runs asynchronously to the TUI's rendering. Native
  emission gives exact marks.
- The shared scanner validates `OSC 7502` sequences but buffers no reply: reassembly lives in the
  pane and exists only while a turn is open. The bench gate showed no read-path regression.
- `PROTOCOL_VERSION` 23: `QueryCommandOutput.source`, `CommandOutputRange.turn`, `SetTurn`,
  `WireTurnMeta`, and the `agent.turn_finished` event.
