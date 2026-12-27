# ADR-0026: Unified Inbox Modal (`Ctrl+b i`), Queued `ask-human`, `[agents.approvals]`, and Server-Side Agent Mailbox

- **Status:** Accepted
- **Date:** 2026-12-16

## Context

`iskra` already had four separate pieces of human-in-the-loop and agent-coordination infrastructure:

1. **Attention queue** (`Ctrl+b a`, `iskra attention`): cycles across `waiting > error > stalled > done` agents across sessions, jumping straight to each pane.
2. **Sidebar reply preview**: shows a 10-line preview of a focused `waiting` tab and forwards `1`–`9`/`y` or `r` guarded by `state_since_ms`.
3. **Immediate UI modals** (`iskra pick` / `iskra input`): pop up over the active window immediately, interrupting the user's current work when a background agent asks a question.
4. **Direct pane writes** (`iskra send`): refuses `waiting` panes (exit 3), so an agent sending a message to a pane waiting on a permission prompt fails instead of queueing.

When supervising several agents in parallel, users need one place to triage everything waiting on them without jumping panes or being interrupted by surprise modals: permission prompts (approvable/deniable with one key), queued human questions with fixed choices or free text, errors, stalled/finished turns, and agent-to-agent messages that never clobber a waiting prompt and carry human-verified provenance. This design is inspired by [tuios](https://github.com/Gaurav-Gosain/tuios)'s Inbox, `[agents.approvals]`, `ask-human`, and inter-agent messaging workflows.

## Decision

1. **Server-owned Inbox store (`iskra-server/src/inbox.rs`), protocol v46:**
   - **Queued human questions (`ClientMsg::AskHuman` / `WireHumanQuestion`):** `iskra ask-human` queues a question (optional fixed `WirePickOption` choices + `allow_custom`) on the server and waits until answered (`WireRequest::AnswerHumanQuestion`) or dismissed (`WireRequest::DismissHumanQuestion`). Disconnecting cleans up the pending question so timed-out callers never leave stale entries behind.
   - **Server-side agent mailbox (`WireRequest::SendMail` / `ListMail` / `ReadMail` / `DismissMail` + `ClientMsg::WaitMailReply`):** stores bounded messages (`MAX_MAIL_MESSAGES = 512`, `MAX_MAIL_BODY_BYTES = 256 KiB`) with `kind` (`Message`, `Question`, `Reply`), `reply_to`, and `delivery` (`Pending`, `Delivered`, `MailboxOnly`, `Failed`).
   - **Safe PTY delivery:** when `deliver_to_pty` is true and `to_pane` is `Some`, messages are sanitized (stripping C0/DEL/C1 except LF/HT, normalizing CRLF to LF) and written as one bracketed paste + CR (`\r`). If the target pane's effective agent state is `Waiting`, the server **never writes to the PTY** — it stores the message as `Pending` and auto-flushes queued messages in FIFO order when `set_pane_agent_status` transitions that pane out of `Waiting`. When `has_pending_deliveries()` is false, the check is a single branch with zero allocation. (Amended 2026-12-25: a message is typed only into a pane where a program reports an agent status or session and has bracketed paste on. Otherwise a shell would run it, or each line would be submitted on its own; delivery is `Failed` with `no_agent` or `bracketed_paste_disabled`. A reply that a `WaitMailReply` connection is waiting for goes there only.)
   - **Verified human provenance:** `WireHumanAnswer::Answered { verified }` and `WireMailMessage::from_human` are stamped by the server strictly from `client.attached_session.is_some()`. Unattached CLI callers (agents) cannot spoof verified human replies. *(Amended 2026-12-18 by [ADR-0029](0029-one-window-several-servers.md): stamped from whether the connection is a window (`ClientMsg::IdentifyWindow`, or having attached), so an answer given to a host the window does not show is still verified. It grants nothing attaching did not.)*
   - **Reactive events (`inbox` & `mail` categories):** `inbox.question_added`, `inbox.question_resolved`, `mail.sent`, `mail.delivered`, and `mail.updated` travel on the existing event stream (ADR-0005), keeping zero overhead when unused and giving `iskra-gui`, `iskra events --json`, and Lua `iskra.on(...)` live updates with zero polling.

2. **Shared `[agents.approvals]` configuration (`iskra-config`):**
   - Per-app `{ approve = "...", deny = "..." }` (or shorthand string / `"none"`, supporting single chars, `"enter"`, and `"esc"`, plus `"*"` fallback) with built-in defaults for `claude-code`, `codex`, `opencode`, `kilo`, and `qwen-code`.
   - Shared by both the Inbox modal (`a` approve / `n` deny) and desktop notifications (`Approve` button), while keeping explicit `[notifications.approve_keys]` overrides working as a backwards-compatible fallback.

3. **Dedicated GPU Inbox modal (`Ctrl+b i`, action `open_inbox`):**
   - Pure state machine (`iskra-gui/src/inbox.rs`) over `WireRequest::QueryInbox`, sorting items `waiting > question > error > mail > stalled > done` (oldest first within each group).
   - Shows a live preview for highlighted `Waiting` panes (refreshed every 1s), fixed-option pills (`1`–`9` or `←`/`→` + `Enter`) and inline free-text reply for queued `ask-human` questions, and inline verified replies (`r`) / dismiss (`d`) / pane jump (`Enter`/`g`) for mail. Text wraps and scrolls (`PgUp`/`PgDn`); options take as many rows as they need, half of the box at least, with the selected one always shown.
   - Bottom tab bar displays a compact `INBOX <N>` badge whenever queued questions or unread/pending mail exist.

4. **CLI verbs (`iskra-cli/src/inbox.rs`):**
   - `iskra inbox [--json]`
   - `iskra ask-human <question> [--option TEXT]... [--title T] [--app A] [--pane ID] [--allow-custom] [--timeout SEC] [--json]`
   - `iskra mail <send|ask|reply|list|read|dismiss> ...`

## Consequences

- **Non-interrupting human-in-the-loop:** agents can ask structured questions with `iskra ask-human` without hijacking focus; answers from the GUI Inbox are structurally marked `verified: true`.
- **Safe inter-agent communication:** `iskra mail send` and `iskra mail ask` never clobber a permission prompt, preserve message history in the daemon, and automatically deliver once the target agent leaves `waiting`.
- **No daemon bloat or blocking I/O:** all state is bounded in memory inside `InboxStore`, adheres to ADR-0017 (panic-free daemon), and adds only one branch on the status-change path when no mail is queued.
- **The Inbox always fits in one message** *(amended 2026-12-26)*: message bodies together hold at most 8 MiB, the oldest going first, and a question with its options at most what one question may.
- **Keys do only what the user meant** *(amended 2026-12-26)*: when what is being answered disappears, keys that act on an item are ignored until a second has passed without one, and holding a key down repeats only moving and typing. An `iskra pick` / `iskra input` prompt that arrives in the middle of a line waits until the line is entered or the user pauses for a second, and a note it interrupts comes back after it.
- **Wire version bump:** `PROTOCOL_VERSION` bumped from 45 to 46 (preserving the frozen `Hello`/`Inventory`/`Error` prefix and `ServerMsg::ImageData` index).
