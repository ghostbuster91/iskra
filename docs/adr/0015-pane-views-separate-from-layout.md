# ADR-0015: Pane Views Are Separate from Layout

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

[ADR-0001](0001-single-parse-client-server.md) made clients thin, and [ADR-0004](0004-mux-domain-and-layout-model.md) put all geometry on the server. Together they left two things welded to `ClientMsg::Attach`:

- **Frame delivery.** A client received frames only for the panes on the active tab of the one session it was attached to. Input, scroll, search and capture were already addressed by `PaneId` alone; frames were the exception.
- **Sizing.** A session's viewport followed the window of whichever attached client resized last. A client-less session could be given a size only when it was created (`NewSession { pinned: true }`).

So the only possible presentation was "one window showing one session's active tab". A client that arranges terminals differently (several sessions side by side, a dashboard of agent panes, a canvas of free-floating terminals, a remote or web client) had no way to ask for a pane's frames or to give a terminal a size without impersonating a GUI window.

Rex gets this flexibility by shipping the raw PTY stream and making every client a full terminal emulator. We keep the single parse, so the flexibility has to come from the protocol: which state belongs to the pane, which to the layout, and which to one client's view.

## Decision

1. **Three layers.**
   - A **pane** is a PTY, its `Terminal`, and a grid of exactly one size. It is addressable by `PaneId` for everything: input, scroll, search, capture, and now frames.
   - A **layout** (a session's tabs, split tree and popup, ADR-0004) arranges panes and is the only thing that sizes them.
   - A **view** is per client: the set of panes whose frames the client is sent.
2. **Viewers.** A client views a pane when it is attached to the pane's session while the layout shows that pane, or when it watches the pane (`ClientMsg::WatchPane { pane, enabled }`). `Attach` is therefore one way of viewing, not the only one. A watch needs no attach, works for a pane on an inactive tab or in another session, and ends with `ServerMsg::WatchEnded { pane }` when the pane exits.
3. **Every frame goes to all of a pane's viewers.** A pane's dirty flags, its `RowShadow` and its Kitty placement state exist once and are consumed by building a frame. A frame sent to one viewer alone would leave the others without the rows that snapshot marked clean, and later `row_copies` would refer to rows they never received. So a client that starts viewing a pane (attach, session switch, watch, `RequestResync`) triggers one forced full frame to all of the pane's viewers. This replaces the earlier "full frame to the client that asked for a resync, then forget the shadow".
4. **Pacing follows the viewers.** The burst interval and the 1-in-flight `FrameAck` check are computed over the clients that view the pane, not over the clients attached to its session. A pane nobody views is not snapshotted. (Amended 2026-12-25: a viewer that has read nothing for 50 ms while another keeps up no longer holds the pane back. It is left out of the pane's frames, and gets a full frame once its socket has drained.)
5. **Size belongs to the layout, and can be set without a window.** `ClientMsg::ResizeSession { session, viewport }` sets a session's `WireViewport` explicitly (matching [ADR-0013](0013-pixel-layout-with-per-pane-padding.md)). It applies to pinned sessions too, which `ResizeViewport` and `Attach` never resize. A free-standing terminal for another presentation is a single-pane, pinned, hidden session: the client creates it, sizes it, and watches its pane. A watcher of a pane inside someone else's split tree draws the grid at the size that layout gave it.
6. **Non-destructive pane notices reach watchers; clipboard writes stay attached-only.** `Bell` and `ProgressReport` go to the clients attached to the pane's session and to the clients watching the pane. `DesktopNotification` goes to the clients watching the pane and to one attached client, the session's most recently used window, so two windows never both show it. `ClipboardSet` (OSC 52) goes only to that window: several would fight over the clipboard, and a passive watcher's system clipboard is never overwritten by a pane it is merely viewing. "Most recently used" is a focused window first, then the one focused last; UI prompts pick their window the same way. (Amended 2026-12-10: notifications and clipboard writes used to go to every attached client.) `ConfigReloaded` goes to every client that is attached or watching.

## Consequences

- **Pros:**
  - A client can show any set of panes from any sessions, at sizes it chose, with one VT parse and without attaching.
  - The frame-consistency rule is now stated once and holds for every way of viewing. It also closes a gap in the two-GUI case: one client's `RequestResync` no longer makes the other miss rows that were dirty at that moment.
  - The built-in GUI is unchanged: it attaches, and the layout decides what it views.
- **Tradeoffs:**
  - When a client starts viewing a pane, the pane's other viewers receive one extra full frame.
  - Scroll position, focus, active tab and zoom stay shared. Two viewers of one pane scroll together. Per-client scroll needs a per-client snapshot of the same terminal and is not part of this decision. (Amended 2026-12-17: scroll position is per client, [ADR-0027](0027-per-client-scroll-position.md).)
  - A pane has one size. Two views that want different sizes of the same pane cannot both have them; the layout's size wins.
  - Sessions remain the unit of layout, so a free-standing terminal costs a session (name, `MAX_SESSIONS`).
  - `PROTOCOL_VERSION` bumped to `30`. The protocol is still not a stable interface for third parties.
- **Guardrails:**
  - Never send a frame built by `build_frame_update` to a subset of the pane's viewers. (Amended 2026-12-17: to a subset of the viewers that follow the pane. A viewer that scrolled is sent its own view, [ADR-0027](0027-per-client-scroll-position.md). A viewer that stopped reading is left out and gets a full frame before the next one it follows, point 4.)
  - Keep new frame routing in terms of viewers (`ClientConn::views`), not `attached_session`.
- *Amended 2026-12-18 ([ADR-0029](0029-one-window-several-servers.md)):* `ClientMsg::Leave` stops a
  client viewing its attached session and keeps the connection, its watches, subscriptions and
  scrolled views. A window that shows several servers is attached on one of them and has left the
  others.
