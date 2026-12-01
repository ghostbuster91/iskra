# Agent Turn Protocol (`OSC 7502`) — draft

- **Status:** Draft (OSC number tentative, see Open questions)
- **Date:** 2026-12-01
- **Companion to:** `OSC 7501` Program Status Protocol (state: `working`/`done`/…)

## Purpose

A coding agent running in a terminal emits its finished reply—the text it showed the user—as clean
text in-band. The terminal can then hand that reply to another agent, the clipboard, or a script
without reading TUI output off the screen.

`OSC 133` does this for shell commands by marking where output starts and ends on screen. That doesn't
work for agents: their screen is TUI output (spinners, tool boxes, input box, hard wraps, redraws), so
even exact boundaries would select the wrong text. So this protocol carries the **content**, and screen
position is only extra information.

`OSC 7501` says *what state* the agent is in. `OSC 7502` says *what it said*. They are completely
independent protocols: a terminal must not require a prior `OSC 7501` record to accept `OSC 7502`
turns. An agent that implements both typically emits `7502 end` and then `7501 state=done`.

## Wire format

```text
ESC ] 7502 ; <key>=<value>[:<key>=<value>...] ST
```

Same framing as `OSC 7501`: `ST` = `ESC \`, 8-bit `0x9C`, or `BEL`; initiator `ESC ]` or `0x9D`.

- Pairs are separated by `:` and split at the first `=`, so a value may contain `=` (Base64 padding).
- Keys are `[a-z0-9_-]{1,16}` (same as `OSC 7501`).
- Values are printable non-space ASCII without `:` or `;` (`0x21`–`0x7E`, excluding `:` and `;`).
- Unknown keys are ignored for forward compatibility (their key and value syntax are still checked).
- Duplicate keys use last-value-wins, and every occurrence is validated.
- Empty pairs, pairs without `=`, invalid keys or values, or messages missing a key required by `t`
  are discarded whole.
- One sequence is at most **4,096 bytes** counting the initiator and the terminator; a longer one is
  discarded whole.

### Messages

| `t=` | Keys | Meaning |
| :--- | :--- | :--- |
| `begin` | `id`, `app`?, `fmt`?, `prompt`? | A turn starts. The terminal may record the cursor row as a "turn start" mark (see Screen marks). |
| `data` | `id`, `seq`, `d` | One chunk of the reply. `d` = RFC 4648 §4 standard Base64 (padding optional, no whitespace) of a slice of the reply's UTF-8 bytes. |
| `end` | `id`, `n`? | The turn is complete. `n` = total decoded byte count the agent sent, for verification. |
| `abort` | `id` | Discard the turn (cancelled, interrupted, or no user-facing reply). |

- `id`: `[A-Za-z0-9_.+-]{1,64}`. It ties `data`/`end`/`abort` to the open turn, so it should differ
  from the previous turn's `id` (e.g. a counter or a ULID) so stale messages cannot attach to the wrong
  turn; it does not need to be unique forever. At most one turn is open per pane: any `begin` discards
  an unfinished turn, even one with the same `id`. `data`, `end` and `abort` whose `id` is not the
  open turn's are ignored.
- `seq`: unsigned decimal integer, starting at `0`, consecutive (`0`, `1`, `2`, …). A gap or repeated
  `seq` invalidates the open turn until the next `begin` (including past the 1 MiB truncation cap).
- `d`: each chunk is a complete Base64 string decoded by itself; the decoded bytes are concatenated in
  `seq` order. A chunk may end in the middle of a multi-byte UTF-8 character. A terminal exposes
  nothing until `end`.
- `n`: unsigned decimal integer. The terminal tracks the total decoded byte count across all received
  chunks even past the 1 MiB cap; if `n` is present and differs from that total, the turn is dropped.
- `app`: same charset as `OSC 7501 app` (`[A-Za-z0-9_.+-]{1,32}`, e.g. `claude-code`, `codex`).
- `fmt`: `markdown` (default) or `text`. An unknown value is treated as `text`.
- `prompt`: standard Base64 of valid UTF-8: a display-only preview of the user prompt that started the
  turn. The terminal keeps at most 256 decoded bytes (truncating on a UTF-8 character boundary if
  longer) and renders it as one line (newlines and tabs become spaces, other control characters are
  removed). Malformed Base64 or invalid UTF-8 discards the `begin`.
- The reassembled bytes are checked for valid UTF-8 at `end`. Invalid → the turn is dropped.
- A terminal reset (`RIS`, `ESC c`) discards any unfinished turn.

Content is the agent's **final message of the turn as the user saw it**: the prose and code blocks it
showed when it stopped. Leave out earlier messages written between tool calls, tool-call arguments and
tool output, unless the agent showed them as part of that final message.

Because multi-step tool-calling agents usually don't know which assistant message is final until the
model stops without tool calls, an agent should emit `begin` when the turn starts and send `data`
chunks plus `end` once the final reply is produced (streaming `data` mid-turn only if it knows no
further tool calls will follow). If a turn ends with no user-facing reply, the agent should emit
`abort` rather than an empty `end` (though a terminal accepts an `end` with 0 bytes and `n=0` or
omitted).

### Limits

- Decoded reply: at most **1 MiB** (1,048,576 bytes) per turn. Above that the terminal stops buffering
  after the first 1 MiB, cuts back to a whole UTF-8 character boundary at `end`, continues validating
  `seq` and counting decoded bytes for `n`, and marks the turn `truncated`. Agents should not send
  more.
- The terminal must keep at least the latest completed turn per pane. History is optional (for
  example, keeping the last 32 turns up to 4 MiB per pane).

### Screen marks

A terminal may record the cursor row as it is right after a `begin` sequence (before the bytes that
follow it) as the turn's start, and use it like an `OSC 133` prompt mark: a stop for "jump to
previous/next prompt", and the anchor that maps a screen row back to a turn (so copying "the block
under the cursor" copies that turn's reply). Because a TUI rewrites its rows constantly, the mark
should follow the row (e.g. a tracked position), not be stored as a flag in the row's cells. A
terminal may record the cursor row at `end` the same way, as the turn's last row.

Agents should therefore emit `begin` when the turn becomes visible: after the prompt is echoed and
before the reply is drawn. The mark is the row the cursor is on, and a TUI usually parks its cursor in
the input box, so an agent should move the cursor to the turn's first row before it emits `begin`
(and may move it back afterwards). Without that the mark is only approximate. A terminal should not
record marks while the alternate screen is active, because its rows are not kept. Content stays
authoritative; the mark is only navigation.

### Feature detection

```text
ESC ] 7502 ; ? ST   -->   ESC ] 7502 ; ?:v=1 ST
```

The reply starts with `?`, optionally followed by `:`-separated `<key>=<value>` pairs using the same
key/value syntax as messages. `v` is the protocol version (`1` for this document); agents ignore keys
they don't know.

Agents should probe once at startup and emit turns only if the terminal replies, so that unaware
terminals and SSH links don't get about 1.4 MiB of ignored Base64 per turn. An unaware terminal sends
nothing back, so an agent should write the probe followed by a Primary Device Attributes request
(`ESC [ c`), which every terminal answers: if the DA reply arrives first, `7502` is not supported and
no timeout is needed.

A multiplexer that does not implement `7502` itself must not reply on behalf of the outer terminal and
should drop `7502` sequences rather than forwarding them via passthrough (forwarding to an outer
terminal that has no awareness of inner panes would mix turns and screen marks across panes).

### Example

```text
ESC]7502;t=begin:id=42:app=claude-code:prompt=Zml4IHRoZSB0ZXN0ESC\
ESC]7502;t=data:id=42:seq=0:d=SSBmaXhlZCB0aGUgb2ZmLWJ5LW9uZS4uLg==ESC\
ESC]7502;t=end:id=42:n=25ESC\
```

An agent that also speaks `OSC 7501` typically follows `end` with `ESC]7501;state=done:app=claude-codeESC\`.

## Emitting from a TUI

Write each sequence between frames, never in the middle of a frame or of another escape sequence, and
keep its bytes contiguous in the output stream (a `write(2)` to a pty can be partial: finish the
sequence before writing anything else). A process other than the TUI (e.g. a hook) must not write
`7502` to the shared tty, because its bytes can land inside the TUI's own escape sequences; it should
use a terminal-specific side channel instead.

## Trust

Any process that can write to the pane's tty can emit a turn, e.g. `cat` of a crafted file in a shell
pane. The protocol has no authentication. Terminals must therefore:

- never act on a turn by themselves. Sending it somewhere is always started by the user or a script;
- label the payload with its source pane and `app` when they forward it;
- remove C0 (`U+0000`–`U+001F`), `DEL` (`U+007F`), and C1 (`U+0080`–`U+009F`) control characters
  other than `LF` (`U+000A`) and `HT` (`U+0009`) (normalizing `CRLF` to `LF`) whenever they paste or
  send a turn into a pane—preventing `ESC`, UTF-8–encoded C1 `CSI` (`U+009B`), and bracketed-paste
  breakout (`ESC [ 201 ~`). The stored text stays as received; copying it to the clipboard or printing
  it for a script is not affected.

## Open questions

1. **Final OSC number:** `7502` is already used in the wild by at least one tool (`claude-fleet`) and
   sits next to `OSC 7501` (Superlogical/Rex). Coordinate with the `OSC 7501` authors and terminal
   registries to choose a collision-free number before finalizing v1.
2. Should a turn optionally carry a structured part (a list of files touched, the final tool calls)?
   Out of scope for v1.

Resolved: `begin` doubles as a screen mark (see Screen marks); how a terminal uses it is up to the
terminal.
