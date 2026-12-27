# ADR-0005: General Event Stream & Foundational Primitives Boundary

- **Status:** Accepted
- **Date:** 2026-11-27

## Context

`iskra` aims to be a **modern `tmux`**: a small set of fast, composable primitives rather than a monolithic app that hardcodes every workflow or desktop integration inside the daemon.

Prior to this decision:
- External tools could **drive** `iskra-server` cleanly via `iskra` CLI verbs and `--json` snapshots (`ls`, `layout`, `status`).
- However, external tools could only **react** to one narrow transition (`ClientMsg::WaitForStatus` for agent states). `ClientMsg::SubscribeOverview` pushed whole-state snapshots intended for `iskra-gui`'s sidebar rather than discrete lifecycle deltas.
- Building reactive integrations (Waybar/status-bar widgets, custom desktop notification rules, auto tab-renamers, build/test exit watchers, audit logs, or external session state recorders) required either polling `iskra status --json` or adding bespoke logic to `iskra-server` / `iskra-gui`.

## Decision

Add a first-class, real-time, filtered event stream to `iskra-proto`, `iskra-server`, and `iskra-cli` (`PROTOCOL_VERSION = 12`):

1. **Structured Event Contract (`iskra-proto`):**
   - `WireEvent { seq, timestamp_ms, session, session_name, kind: WireEventKind }` covering session (`session.*`), client (`client.*`), tab (`tab.*`), pane (`pane.*`), layout (`layout.*`), OSC 7501 program status (`status.changed`), and config (`config.reloaded`) transitions.
   - `PaneExited` carries the exit code or terminating signal of the child. The kernel has it moments after the child closed its terminal, so the server waits for it, up to 20 ms (`Pty::reap_soon`). Both are null for a pane somebody closed, and for a program that closed its terminal and went on.
   - `ClientMsg::SubscribeEvents { enabled, session, filters }` supports optional session scoping and exact or category-prefix filtering (e.g. `pane.exited`, `pane`, `status.*`), validated against a single shared table in `iskra-proto`.
   - `ServerMsg::Event(WireEvent)` streams matching events to subscribed clients.

2. **Zero-Overhead Fast Path (`iskra-server`):**
   - `ServerState` maintains `event_subscriber_count`. When `0`, `emit_event_raw` / `emit_session_event` returns in a single branch without calling the event-builder closure, reading wall-clock time, or allocating.
   - Slow unattached event subscribers whose outbound buffer exceeds `4 MiB` are disconnected cleanly so a stalled consumer can never grow daemon memory or affect PTY latency.

3. **Composable CLI Surface (`iskra events`):**
   - `iskra events [--json] [--session S] [--filter TYPE[,TYPE...]] [--count N] [--timeout SEC] [--list-types]`
   - `--json` emits compact RFC 8259 NDJSON (one object per line, flushed immediately on each event) suitable for `jq`, shell pipelines, and external daemons.
   - Handles `BrokenPipe` cleanly (exits `0` when downstream closes, e.g. `iskra events --json | head -n 1`) and returns exit code `124` on `--timeout` (consistent with `iskra wait`).

## Consequences

- **Pros:**
  - Completes the symmetric control plane (**commands in** via CLI + **events out** via `iskra events --json`), enabling out-of-process extensibility in any language with zero render-loop or PTY-loop risk.
  - Zero measurable overhead when no event subscriber is connected (preserving `iskra-bench` key-to-frame guardrails).
  - Keeps `iskra-server` lean: desktop bars, custom notification/sound routers, and workflow automations stay outside the core daemon.
- **Tradeoffs:**
  - `PROTOCOL_VERSION` bumps from `11` to `12`.
  - Event delivery is best-effort live streaming (no server-side ring buffer / replay for disconnected consumers); consumers needing initial state pair `iskra status --json` with `iskra events --json`.
