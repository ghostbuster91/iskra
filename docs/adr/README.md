# Architecture Decision Records

Decisions that shape `iskra`'s architecture, invariants, and empirical tradeoffs are recorded here so every branch of work shares the same baseline context.

## Index

| ADR | Title | Status |
| :--- | :--- | :--- |
| [0001](0001-single-parse-client-server.md) | Single-Parse Client–Server Architecture over Structured Binary IPC | Accepted |
| [0002](0002-rust-and-libghostty-vt-c-abi.md) | Rust Workspace Linking `libghostty-vt` via `pkg-config` | Accepted |
| [0003](0003-wayland-sctk-wgpu-cosmic-text.md) | Native Wayland GUI Stack: SCTK, `wgpu`, `cosmic-text`, and Minimal GPU Chrome | Accepted |
| [0004](0004-mux-domain-and-layout-model.md) | Multiplexer Domain Model, Split Tree, Focus Routing, and Floating Layer | Accepted |
| [0005](0005-event-stream-and-foundational-primitives.md) | General Event Stream & Foundational Primitives Boundary | Accepted |
| [0006](0006-kitty-graphics-forwarding.md) | Kitty Graphics Forwarding & GPU Compositing | Accepted |
| [0010](0010-agent-replies-in-band-as-content.md) | Agent Replies Travel as Content (`OSC 7502`); Turn Starts Are Tracked Marks | Accepted |
| [0011](0011-agent-session-identity-and-cli-adapters.md) | Agent Session Identity Is Opaque Pane Metadata; Agent Behavior Lives in CLI Adapters | Accepted |
| [0012](0012-client-side-title-bar.md) | GPU-Drawn Client-Side Title Bar | Accepted |
| [0013](0013-pixel-layout-with-per-pane-padding.md) | Pixel Layout with Per-Pane Padding | Accepted |
| [0014](0014-remote-attach-over-ssh.md) | Remote Attach over an OpenSSH Control Master and Unix-Socket Forward | Accepted |
| [0015](0015-pane-views-separate-from-layout.md) | Pane Views Are Separate from Layout | Accepted |
| [0016](0016-version-independent-daemon-discovery.md) | Version-Independent Daemon Discovery | Accepted |
| [0017](0017-enforced-crate-boundaries-and-panic-free-daemon.md) | Enforced Crate Boundaries and a Panic-Free Daemon | Accepted |
| [0018](0018-request-ids-for-replies.md) | Request IDs Pair Replies with Requests | Accepted |
| [0019](0019-custom-shader-pass.md) | Ghostty-Compatible Custom Shaders over the Focused Pane | Accepted |
| [0020](0020-pane-key-passthrough.md) | Pane Focus/Resize Keys Pass Through to Listed Programs, Decided on the Server | Accepted |
| [0021](0021-log-files-and-crash-reports.md) | Log Files and Crash Reports | Accepted |
| [0022](0022-client-side-lua-config.md) | Lua Config Runs in the Clients, Never in the Daemon | Accepted |
| [0023](0023-lua-actions-as-coroutines-in-the-gui.md) | Lua Actions Run as Coroutines in the GUI, Paired with Replies by Request Id | Accepted |
| [0024](0024-lua-event-handlers-session-themes-and-do.md) | Reactive Lua Event Handlers, Per-Session Themes, and `iskra do` | Accepted |
| [0025](0025-session-root-cwd-and-project-picker.md) | Session Root Directories (`Session.cwd`), `new_tab_cwd`, and the Project Picker | Accepted |
| [0026](0026-inbox-modal-ask-human-and-agent-mailbox.md) | Unified Inbox Modal (`Ctrl+b i`), Queued `ask-human`, `[agents.approvals]`, and Server-Side Agent Mailbox | Accepted |
| [0027](0027-per-client-scroll-position.md) | Each Client Has Its Own Scroll Position | Accepted |
| [0028](0028-compressed-image-chunks-for-remote-clients.md) | Compressed Kitty Image Chunks for Clients on a Slow Link | Accepted |
| [0029](0029-one-window-several-servers.md) | One Window Shows Sessions from Several Servers | Accepted |
| [0030](0030-pane-structured-state-and-rpc.md) | Structured Pane State and Proxied Named RPC Methods (`iskra pane`) | Accepted |
| [0031](0031-file-and-uri-opener-routing.md) | One Router for Opening Files and Addresses (`[open]`, `iskra open`) | Accepted |
| [0032](0032-file-transfer-over-the-ssh-master.md) | File Transfer over the SSH Master (`iskra upload`, `iskra download`, Remote Paste) | Accepted |
| [0033](0033-server-in-its-own-systemd-scope.md) | The Server Runs in Its Own Systemd Scope | Accepted |
| [0034](0034-shell-integration-loaded-by-the-server.md) | The Server Loads iskra's Shell Integration | Accepted |
| [0035](0035-time-marks.md) | Time Marks Come From the Server and Are Switched in the Window | Accepted |
| [0036](0036-sessions-restored-at-start.md) | The Daemon Opens Its Sessions Again When It Starts | Accepted |
| [0037](0037-conversations-resumed-after-a-restore.md) | Agent Conversations Are Resumed After a Restore, by a Command From the User's Config | Accepted |
| [0038](0038-command-history.md) | iskra Keeps the History of Shell Commands, With Where They Ran and How They Ended | Accepted |
| [0039](0039-iskra-open-is-routed-by-the-window.md) | `iskra open` Is Routed by the Window That Shows Its Pane | Accepted |
| [0040](0040-os-crate.md) | `iskra-os`: One Crate for What Linux and macOS Answer Differently | Accepted |
| [0041](0041-macos-appkit-shell.md) | macOS: an AppKit Shell Beside the Wayland One | Accepted |

Numbers 0007–0009 are unused.

## Adding an ADR

When work converges on a durable architectural choice, add `NNNN-short-kebab-title.md` with:
1. **Status & Date** (`Proposed`, `Accepted`, `Superseded by NNNN`)
2. **Context** (constraints and problem statement)
3. **Decision** (what we chose and key invariants)
4. **Consequences** (benefits, tradeoffs, and guardrails not to regress)
