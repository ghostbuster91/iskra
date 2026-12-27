# ADR-0029: One Window Shows Sessions from Several Servers

- **Status:** Accepted
- **Date:** 2026-12-18

## Context

A window talks to one daemon. `AppCore` owns a single `ServerClient`, `remote_host` and `CliRunner` are set once per process, and the connection closing ends the GUI. Working on a laptop and two build machines therefore means three windows ([ADR-0014](0014-remote-attach-over-ssh.md): `iskra` plus one `iskra remote <host>` each), three sidebars, three attention queues and three Inboxes. The point of the sidebar, the attention queue and the Inbox ([ADR-0026](0026-inbox-modal-ask-human-and-agent-mailbox.md)) is one place to see every agent that needs the user, and that stops at the machine boundary.

What is already in place:

- A remote daemon is a local Unix socket (ADR-0014), so a second server is a second socket, not a second transport.
- `SubscribeOverview`, `SubscribeEvents`, `QueryAttention`, `ClientMsg::Request` and `SwitchSession` work on a connection that never attached. A client that is not attached is sent no frames ([ADR-0015](0015-pane-views-separate-from-layout.md)).
- The GUI raises agent notifications itself from `status.changed` events ([ADR-0024](0024-lua-event-handlers-session-themes-and-do.md)), for every session of the daemon, not only the attached one.

What is in the way:

- `SessionId`, `TabId` and `PaneId` are counters of one daemon. Two daemons both have a pane 3 and a session `main`.
- `ClientMsg::Detach` ends the connection. A client has no way to stop showing a daemon's session and keep the connection.
- The daemon stamps human provenance from `attached_session.is_some()` (ADR-0026) and sends UI prompts, its own desktop notifications and clipboard writes only to attached clients.
- `Attach` creates the session it names when there is none, and `ServerMsg::SessionClosed` (the daemon has no session left) ends the GUI.
- Layout belongs to one daemon ([ADR-0004](0004-mux-domain-and-layout-model.md)). A split tree cannot hold a pane of another daemon.
- `iskra remote` opens its SSH master with the terminal for ssh's prompts and without keepalives, and `--detach` does not say whether it started the master. The GUI has no terminal.

## Decision

**Servers and connections**

1. **A window has a set of servers and shows one session of one of them.** A server is a daemon: the local one, or one reached through `iskra remote`'s forward. The first is the window's **home**: the local daemon, or the host given to `iskra remote <host>`. The server whose session is on screen is the **shown** server. Tabs, splits, popups and geometry stay that daemon's (ADR-0004); nothing in the window is laid out across servers.
2. **One connection per server, for as long as the server is in the set.** After `Hello` the GUI sends `IdentifyWindow` (point 4), `SetImageEncoding { Zstd }` to another host's daemon ([ADR-0028](0028-compressed-image-chunks-for-remote-clients.md)) and `DisplayRefresh`, subscribes to events and, while the sidebar or switcher wants it, to the overview. It attaches only on the shown server.
3. **A server gets this window's config when the window first asks to show it, not when it connects.** That is the server config for a local daemon and the theme alone for a remote one ([ADR-0022](0022-client-side-lua-config.md)). A host in `[remote] hosts` that the user never visits keeps its own theme, as does whoever sits at that machine.
4. **`ClientMsg::IdentifyWindow` says the connection is a window with a person at it.** The daemon remembers it (`Attach` and `SwitchSession` imply it) and stamps human provenance from that, not from `attached_session`. An Inbox answer given to a server the window has never shown is then still verified. It grants nothing `Attach` did not already grant to anyone who can open the socket.
5. **`ClientMsg::Leave` stops showing a session and keeps the connection.** The daemon does what `Detach` does (drops `attached_session`, cancels the client's UI prompts, emits `client.detached`, updates focus and the overview), forgets the frame in flight and that the client was sent pane notes (`follows_notes`, so the next attach sends them again), answers `Ok`, and leaves the connection, its subscriptions and its scrolled views ([ADR-0027](0027-per-client-scroll-position.md)) in place. `Detach` keeps meaning "this client is going away". Both new variants go after the existing ones ([ADR-0016](0016-version-independent-daemon-discovery.md)); `PROTOCOL_VERSION` 51 → 52.
6. **What the daemon sends to attached clients only does not reach a window that left:** UI prompts, `DesktopNotification`, `ClipboardSet`, `Bell`, `ProgressReport`, `CommandFinished`. A session on another server behaves like a session with no window on it.

**Moving between servers**

7. **The window asks the target first and leaves the old server when the target answers.** Going to an existing session is a request-correlated `WireRequest::SwitchSession { create_if_missing: false }` on the target's connection, never `Attach`: a stale sidebar row, notification or focus-history entry must not create an empty session under an old name, and carrying a `RequestId` keeps another message's error (or a superseded switch on the same server) from being mistaken for the current switch's answer. Only an explicit "new session" creates one. A pane to focus there (a notification's, an attention item's, a tab's active pane) is focused first with `WireRequest::FocusPane`. On success the server replies `WireReply::Ok` immediately before `ServerMsg::Attached`, layout and frames: when the matching `WireReply::Ok` arrives, that server becomes the shown one, the GUI sends it the window's focus state (`WindowFocus`; attaching marks the client focused whatever the window is), and sends `Leave` to the server it came from, after letting go there of a Copy Mode hold (`HoldView`, [ADR-0027](0027-per-client-scroll-position.md)), which `Leave` keeps like any scrolled view. When the matching switch replies `WireReply::Error`, the window stays where it is and shows a toast (and sends `Leave` to the target in case a superseded earlier switch attached it). Until the switch completes, keys go to the old server. A switch the user gives up by picking something else first (a session on the shown server, or on a third one) is cancelled by sending the asked server `Leave`, which it reads after the switch, and an `Attached` from a server the window is not moving to is answered with `Leave`, so no daemon is left with the window attached and nobody acking its frames.
8. **Only a user action changes the shown server.** Nothing the daemons or the network do moves the window, so text being typed never lands on another machine:
   - **The connection is lost:** the window keeps its last frames, dimmed, under a line that says the host is gone; keys and pastes go nowhere. The GUI reconnects in the background with a capped backoff and asks for the same session name (`create_if_missing: false`). If the session is gone, the window stays empty for that host and says so.
   - **The server's last session ends** (`SessionClosed`): on the home server the window closes, as today. On another server the window shows that the host has no sessions and takes no input for a pane.
   - **`disconnect_host` on the shown server** is a user action: the window goes back to the session it last showed on the home server, or another of its sessions.
   - A lost server that is not shown is marked unavailable in the sidebar and reconnected the same way. Only the home server's connection ending ends the window.

**Identity in the GUI**

9. **`ServerId` exists only in the GUI, and is never reused.** It is a counter (`ServerId(u32)`), not a position in a list: `disconnect_host` must not change the id that an event-loop source, a worker thread, a notification or a pending request captured. It is never sent.
10. **A bare id means the shown server; anything else carries its server.** State of the shown session (frames, scrollbars, placements, images, focus, pane notes, progress) keeps bare ids and is dropped when the shown server changes. State that spans servers is keyed by `(ServerId, id)`: sidebar, switcher, attention queue, Inbox items, agent notifications and their "go to pane" action, focus history, `agent_seen`, and the session a Lua theme override belongs to.
11. **Whatever finishes later carries the server it was started for.** A paste waiting for the clipboard (`PasteTarget::Pane`), `RunAgentCli`, `ApplyLayout`, `ListProjects`, `CreateProjectDir`, a send-to-agent paste whose payload is built on a worker thread (and the notes it drops) and their worker events hold a `ServerId` taken when they were queued, and are carried out there or dropped if that server is gone. Request ids are unique per window and hold the `ServerId` that was asked, and a reply from any other server is ignored *(amended 2026-12-26)*: ids are easy to guess, and a host could otherwise answer for another.
12. **Every `ServerMsg` is either shown-only or accepted from any server.** `handle_server_msg` takes the `ServerId` the message came from and sorts each variant in one exhaustive match, so a new variant cannot be added without choosing. Accepted from any server: `Welcome`, `Ok`, `Error`, `OverviewUpdate`, `Event`, `AttentionQueue`, `Reply`, `CapturedText` and `SendRefused` (previews and quick replies in the sidebar and Inbox, matched by `(ServerId, PaneId)`), and `Attached` from the server the window asked. Everything else is dropped unless it came from the shown server, which also covers what was in flight when `Leave` was sent. An event from another server (`pane.exited`) clears only state keyed with its server.

**What the user sees**

13. **The sidebar, switcher, attention queue and Inbox cover every connected server.** Sessions are grouped by server and named `host:session` outside the home server, as in the window title. The GUI keeps one Inbox snapshot and one attention queue per server and shows their merge, so a slow link delays its own rows and nobody else's; a server's part is dropped when its connection is lost, and the `INBOX <N>` badge is the sum of what is left. `Ctrl+b a` asks every server, waits up to 400 ms, and uses the kept queue of a server that has not answered; the merge keeps each server's own order (urgency, then age). An action on an item or a sidebar row (close, new tab, merge worktree, reply key) goes to that row's server, with that server's `CliRunner`.
14. **What has no row acts on the shown server:** new sessions, the project picker ([ADR-0025](0025-session-root-cwd-and-project-picker.md)), `fork`/`review`/`handoff`, and send-to-agent (targets on the same server only, inline payload when it is remote). Nothing is offered across servers. On a sidebar row of a server that is not shown, non-interactive CLI actions (`wt finish`, plain `fork`/`review`) run there; variants that ask via an in-window `--ask` prompt need that host shown first (point 6).
15. **A Lua run belongs to the server that was shown when it started.** Its `ctx` and every request it makes go to that server, also after the window moved on, and it ends with an error if that server is lost. `iskra.on` filters are subscribed on the shown server alone and move with the window. Lua cannot see or address other servers.
16. **Agent notifications name the host, and their age is measured on the server's clock** (the event's `timestamp_ms` against `state_since_ms`), so a remote machine whose clock is off does not lose them to the 10 s cutoff. Every window hears the events, so each daemon tells its windows which one of them raises the notifications (`ServerMsg::AgentNotices`): the one used last. Windows report their focus to every server they are connected to, not only the shown one.

**Hosts and tunnels**

17. **Servers come from the config or an action.** `[remote] hosts = ["build-box", "gpu"]` is connected in the background at startup. `connect_host` asks for a host and `disconnect_host` removes one. A host is whatever `ssh` accepts, so `~/.ssh/config` applies; a host already in the set is not added twice. A window started by `iskra remote <host>` has that one server and does not connect `[remote] hosts`; `connect_host` works in it. On a config reload, hosts added to the list are connected and hosts removed from it are disconnected (those added by `connect_host` stay), and a changed theme goes to the servers the window has shown.

    *(Amended 2026-12-21: `iskra connect-host <host>` and `iskra disconnect-host <host>` do what the two actions do, from a shell. The command sends `RequestHost` to the local daemon, which passes it as `HostRequest` to the most recently used window that sent `TakeHostRequests`, and hands back the window's `HostRequestDone` once the host is connected or gone (protocol v53). A window sends `TakeHostRequests` to its home server alone, and only when that is on its own machine, and refuses a request from any other: otherwise a program on another host could make the window run `ssh`. The daemon only relays: the host is an opaque string to it. `connect-host` opens the master itself before asking, without `--batch`, so ssh can prompt in the terminal; that master has `ControlPersist=60` like a batch one, point 20. The window does not move to the host, point 8.)*
18. **The binary opens the tunnel, `AppCore` only gets a socket.** `AppCore` queues a `PlatformEffect`; the binary runs `iskra remote <host> --detach --batch` on a thread and reports the forwarded socket and the `RemoteTarget`, or the error. `--batch` is new: ssh runs in `BatchMode` with a `ConnectTimeout`, so it cannot prompt, and a host that needs a password or has an unknown key fails with a toast that says to run `iskra connect-host <host>` in a terminal, after which the GUI reuses that master.
19. **Every `iskra remote` master gets keepalives** (`ServerAliveInterval`, `ServerAliveCountMax`). After a suspend or a network change the master then ends within a minute, the forwarded connection closes, and point 8 takes over. Without them a dead link looks alive to `ssh -O check` for many minutes.
20. **A window does not close a master another window may be using.** Two windows with the same `[remote] hosts` share one master. Masters opened with `--batch` get `ControlPersist=60` and no window ever runs `ssh -O exit` on one: OpenSSH ends such a master a minute after its last channel closes, and every connection to the forward is a channel. A master opened from a terminal (`iskra remote <host>`, `ControlPersist=no`) is reused as it is, and the window recovers through point 8 when its owner closes it.
21. **A host on another protocol version is listed as unavailable with the reason** `iskra remote` already gives. `iskra remote` exits with `EXIT_PROTOCOL_MISMATCH` (76, `EX_PROTOCOL`) when `ensure-server` reports another version, so `open_tunnel` surfaces a typed mismatch rather than a transient ssh failure, and the window does not retry it on its own (`retry_at: None`); `Enter` on its row or `connect_host` tries again, for after its iskra was upgraded.

Not chosen:

- **Reconnecting instead of `Leave`** (one message fewer): `Detach`, then a new unattached connection. Every move between servers would lose the scroll position and drop the event subscription and the pending requests, while a session switch inside one server keeps all of them.
- **Staying attached on every server:** the daemons would build and pace frames nobody sees, size sessions to a window that does not show them, and send clipboard writes from sessions that are not on screen.
- **The local daemon relaying to remote ones:** network code and a second hop in the daemon (against ADR-0001 and ADR-0014), and every machine's daemon tied to the local one's version.
- **Panes of two servers in one tab:** needs a layout owned by the GUI over watched single-pane sessions (ADR-0015, point 5), which duplicates splits, zoom and popups on the client. Points 9 to 12 here are what it would build on.

## Consequences

- **Pros:**
  - One sidebar, one attention queue and one Inbox for the agents on every machine, with one window.
  - Each daemon still parses its own VT once and decides its own geometry. A daemon learns nothing about other daemons.
  - Servers that are not shown cost an overview and an event subscription: no frames, no snapshots, no pacing.
  - `iskra remote <host>` keeps working as it does.
  - Scroll position survives a move to another server and back, as it survives a session switch.
  - Human provenance no longer depends on which session a window happens to show.
- **Tradeoffs:**
  - An agent on a server that is not shown cannot open an `iskra input`/`pick` modal in the window, and its OSC 52 and OSC 9/777 notifications are not delivered. It reaches the user through its status, the attention queue and `iskra ask-human`.
  - Between a target's `Attached` and the `Leave` that follows, the window is attached on two servers, and the old one may build a frame that is dropped.
  - A window whose remote session ended or was lost shows an empty or dimmed pane until the user picks another session. That is the price of never moving input.
  - Every server in the set pushes a full overview on each change while the sidebar is open. Over SSH that is traffic the single-server window did not have.
  - Every server needs the same iskra version (ADR-0014). A version bump now strands a window's remote hosts until they are upgraded.
  - Session names repeat across servers, so session switching by name, the Lua session API and `iskra.window.session_name()` mean one server at a time.
  - `AppCore` gains a server parameter on every send and effect. About a hundred send sites and the server-message handler all change, in one slice that changes no behaviour.
  - A host that needs a password has to be opened from a terminal once per master.
  - While notification age uses the server's own clock (point 16), cross-server Inbox/attention sorting and displayed elapsed times still compare each server's raw timestamps against other hosts and the local clock; severe clock skew between machines affects those orders and labels.
- **Guardrails:**
  - No `ServerId` on the wire, and no daemon code that knows another daemon exists.
  - Only a user action changes the shown server. A dropped connection or a closed session must not change which pane receives keys.
  - Never send input, a paste or a pane request built from a bare `PaneId` on a connection other than the shown server's. Work that completes later uses the `ServerId` it captured, never the shown server at that moment.
  - Go to an existing session with `SwitchSession { create_if_missing: false }`. `Attach` on a second server would create sessions by accident.
  - `Leave` on the old server only after `Attached` from the new one, so the window is never attached nowhere because a target refused.
  - A new `ServerMsg` variant is sorted into shown-only or any-server in the one match.
  - With one server in the set, the frame path is today's: one connection, one source in the event loop, no extra lookup per frame beyond the `ServerId` compare.
- **Testing:** the headless harness (`app/headless.rs`) runs a real `TestServer` per host against one `AppCore`, answering the tunnel effect with that server's socket, and can cut a link as a dropped ssh connection does. Scenarios cover switching and coming back, a switch refused because the session went meanwhile, the merged sidebar, an Inbox answer to a host never shown (verified), Inbox approve and sidebar merge, new tab and close on another host whose session name, pane and tab ids match home's, a switch given up before the host answers, a notification and `Ctrl+b a` across hosts, a paste and a Lua run that cross a switch, a lost host and its return, an unreachable host, a host's last session ending, and `disconnect_host`, all without ssh. `Leave`, `IdentifyWindow` and provenance have a `TestServer` test; `--batch` and keepalives the `iskra-cli` tests against the fake `ssh`. `nix run .#e2e-wayland` runs the real path over the loopback `sshd`: a window with `[remote] hosts` opens a batch master, shows the host's session from the switcher, types into it, and leaves the master open when it closes.
- **Implementation:** `crates/iskra-gui/src/servers.rs` (the server set, `ServerId`, the tunnel and `TunnelError`), `crates/iskra-gui/src/app/hosts.rs` (sending, reading, losing, switching, the merges, `delivery`), `ClientMsg::IdentifyWindow`/`Leave` in the daemon (protocol v52), `TakeHostRequests`/`RequestHost`/`HostRequestDone`/`HostRequest` (protocol v53), `WireRequest::SwitchSession` (protocol v55), `iskra remote --batch` and `EXIT_PROTOCOL_MISMATCH`.
