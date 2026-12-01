# Agent Turn Protocol (`OSC 7502`) — draft

- **Status:** Draft (number not final, see Open questions)
- **Date:** 2026-11-29
- **Companion to:** `OSC 7501` Program Status Protocol (state: `working`/`done`/…)

## Purpose

A coding agent running in a terminal emits its finished reply, the text it showed the user, as clean
text in-band. The terminal can then hand that reply to another agent, the clipboard or a script without
reading TUI output off the screen.

`OSC 133` does this for shell commands by marking where output starts and ends on screen. That doesn't
work for agents: their screen is TUI output (spinners, tool boxes, input box, hard wraps, redraws), so
even exact boundaries would select the wrong text. So this protocol carries the **content**, and screen
position is only extra information.

`OSC 7501` says *what state* the agent is in. `OSC 7502` says *what it said*. They are independent: an
agent typically emits `7502 end` and then `7501 state=done`.

## Wire format

```text
ESC ] 7502 ; <key>=<value>[:<key>=<value>...] ST
```

Same framing as `OSC 7501`: `ST` = `ESC \`, 8-bit `0x9C`, or `BEL`; initiator `ESC ]` or `0x9D`. Keys are
`[a-z]{1,16}`, values contain no `:`, `;` or control characters, unknown keys are ignored, and the last
duplicate wins. One sequence is at most **4,096 bytes**; a longer one is discarded whole.

### Messages

| `t=` | Keys | Meaning |
| :--- | :--- | :--- |
| `begin` | `id`, `app`?, `fmt`?, `prompt`? | A turn starts. The terminal may record the cursor row as a "turn start" mark (see Screen marks). |
| `data` | `id`, `seq`, `d` | One chunk of the reply. `d` = standard Base64 (padding optional) of UTF-8 bytes. |
| `end` | `id`, `n`? | The turn is complete. `n` = total decoded byte count, for verification. |
| `abort` | `id` | Discard the turn (cancelled or interrupted). |

- `id`: `[A-Za-z0-9_.+-]{1,64}`, unique per turn within the pane (e.g. a counter or a ULID). A
  `begin` with a new `id` discards any unfinished turn.
- `seq`: decimal, starting at `0`, consecutive. A gap or a repeated `seq` invalidates the turn until
  the next `begin`.
- `app`: same charset as `OSC 7501 app` (`claude-code`, `codex`, …).
- `fmt`: `markdown` (default) or `text`.
- `prompt`: Base64, at most 256 decoded bytes: a preview of the user prompt that started the turn, for
  display only.
- The text is decoded and checked for valid UTF-8 at `end`. Invalid → the turn is dropped.

Content is the reply **as the user saw it**: assistant prose and code blocks. Leave out tool-call
arguments and tool output unless the agent showed them as part of the reply.

### Limits

- Decoded reply: at most **1 MiB** per turn. Above that the terminal keeps the first 1 MiB and marks the
  turn `truncated`. Agents should not send more.
- The terminal must keep at least the latest completed turn per pane. History is optional (iskra
  keeps the last 32 turns, at most 4 MiB, per pane).

### Screen marks

A terminal may record the cursor row as it is right after a `begin` sequence (before the bytes that
follow it) as the turn's start, and use it like an `OSC 133` prompt mark: a stop for "jump to
previous/next prompt", and the anchor that maps a screen row back to a turn (so copying "the block
under the cursor" copies that turn's reply). Because a TUI rewrites its rows constantly, the mark
should follow the row (e.g. a tracked position), not be stored as a flag in the row's cells.

Agents should therefore emit `begin` when the turn becomes visible: after the prompt is echoed and
before the reply is drawn. Content stays authoritative; the mark is only navigation.

### Feature detection

```text
ESC ] 7502 ; ? ST   -->   ESC ] 7502 ; ? ST
```

Agents should probe once at startup and emit turns only if the terminal replies, so that unaware
terminals and SSH links don't get up to 1.3 MiB of ignored Base64 per turn. A multiplexer that
doesn't parse `7502` itself must not reply on behalf of the outer terminal.

### Example

```text
ESC]7502;t=begin:id=42:app=claude-code:prompt=Zml4IHRoZSB0ZXN0ESC\
ESC]7502;t=data:id=42:seq=0:d=SSBmaXhlZCB0aGUgb2ZmLWJ5LW9uZS4uLg==ESC\
ESC]7502;t=end:id=42:n=25ESC\
ESC]7501;state=done:app=claude-codeESC\
```

## Emitting from a TUI

Write each sequence in a single `write(2)` between frames, never in the middle of a frame or of another
escape sequence. A process other than the TUI (e.g. a hook) must not write `7502` to the shared tty,
because its bytes can land inside the TUI's own escape sequences. It should use a side channel
instead (in iskra: `iskra set-turn`, which feeds the same per-pane record).

## Trust

Any process that can write to the pane's tty can emit a turn, e.g. `cat` of a crafted file in a shell
pane. The protocol has no authentication. Terminals must therefore:

- never act on a turn by themselves. Sending it somewhere is always started by the user or a script;
- label the payload with its source pane and `app` when they forward it;
- accept turns only while the pane is a reported agent (it has a live `OSC 7501` record with `app`),
  which rules out the casual `cat` case.

## Open questions

1. Is `7502` free? Check it against known OSC registries and coordinate with the `OSC 7501` / Rex
   authors before calling this a standard.
2. Should a turn optionally carry a structured part (a list of files touched, the final tool calls)?
   Out of scope for v1.

Resolved: `begin` doubles as a screen mark (see Screen marks); how a terminal uses it is up to the
terminal.
