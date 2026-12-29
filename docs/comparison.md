# How iskra compares

Many recent projects combine a persistent session daemon with some awareness of coding agents. This page compares `iskra` with the eight closest, in two groups:

- **Terminals and multiplexers:** [Rex](https://www.superlogical.com/rex/), [Tern](https://github.com/stencil-hq/tern), [Muxy](https://github.com/muxy-app/muxy), [Nex](https://github.com/huacnlee/nex) and [tuios](https://github.com/Gaurav-Gosain/tuios).
- **Apps built around agents:** [Unpeel](https://github.com/unpeel-com/unpeel), [Diri](https://github.com/cristicretu/diri) and [Hyla](https://github.com/smallnest/hyla).

Most of them do more than `iskra`, and several do the same things on more platforms. `iskra` isn't trying to match them. It has a small, deliberate set of features, and this page is meant to help you see whether that set fits you.

For `tmux`, Zellij, Ghostty, WezTerm, kitty, foot and Alacritty, see the table in the [README](../README.md#how-it-compares).

> **Checked on 2026-12-22** against Tern `c2d1604`, Muxy `d7c121f`, Nex `5d5429c`, tuios `90f3e42`, Unpeel `01b011e`, Diri `919f0dd`, Hyla `6678226` and the public Rex docs and demos. We read their docs and source; we did not benchmark them or test every feature. These projects move quickly, so corrections are welcome.

## Which one to pick

- **`iskra`**: you use Linux with Wayland, want one keyboard-driven program in place of a terminal plus `tmux`, and are happy with a short feature list.
- **Rex**: you work on a Mac, iPhone or iPad, possibly against Linux servers, and want its expanding non-terminal block ecosystem.
- **Tern**: you want a native Rust workspace across desktop, mobile and browser with built-in non-terminal blocks (editor, git, browser, notebooks, data/media viewers), a semantic UI surface protocol and Luau plugins.
- **Muxy**: you want a design close to `iskra`'s on macOS or Windows too, with phone apps and web-based extensions.
- **Nex**: you want something like Rex on Linux or Windows today, and are fine with a very young project.
- **tuios**: you want to keep your current terminal, or need the same tool on Linux, macOS, Windows and the BSDs.
- **Unpeel**: you want agents running on your own Mac or Linux machine, steered from a Mac, iPhone or iPad.
- **Diri**: you want an app built around agent conversations, with diffs, approvals and schedules next to them.
- **Hyla**: you want to run many agents side by side, race them on a task, or talk to them from Feishu or Lark.

## Terminals and multiplexers

| | `iskra` | Rex | Tern | Muxy | Nex | tuios |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Interface on Linux** | Native Wayland | None yet, server only | Native Wayland and X11 app (`StencilKit`) | Experimental app, Wayland or X11; terminal UI | GTK 4 app | Your terminal; experimental desktop app |
| **Other platforms** | None | macOS, iOS; Windows in alpha; server on FreeBSD and Windows | macOS, Windows, iOS, Android, browser (Wasm/WebGPU) | macOS, Windows, iOS, Android | macOS, Windows | macOS, Windows, FreeBSD, OpenBSD; experimental Android app |
| **Terminal engine** | `libghostty-vt` | `libghostty` | Its own in Rust (`stencil-term`) | `libghostty-vt` | `libghostty-vt` | Its own in Go, or `libghostty-vt` as a build option |
| **What a client receives** | Changed rows, already parsed | A snapshot, then raw output [^rex-stream] | Mirrored output plus native surface and UI updates | Changed rows, already parsed | A snapshot, then raw output | A snapshot, then raw output |
| **`OSC 7501` agent status** | ✅ | ✅ (its authors created it) | ✅ | ✅ plus screen rules | ✅ | ✅ |
| **One list of what needs you** | ✅ Inbox | Planned | ✅ Notification Center, parked panes | ✅ Agents panel | Activity list | ✅ Inbox |
| **Git worktrees** | ✅ `iskra wt` | Not documented | Not documented | ✅ | ❌ | ✅ |
| **Scripting** | CLI with `--json`, event stream | CLI with `--json`, event stream, server API | CLI with `--json`, event stream, control protocol | CLI with `--json` | Through the `rex` CLI | CLI, JSON protocol, MCP server |
| **Extending it** | Lua or TOML config, external scripts | Lua, non-terminal block SDK/plugins | Luau plugins (host + window), Surface Protocol SDKs | Web extensions with permissions, marketplace | Some Rex plugins, Lua | Plugins, hooks, tape scripts |
| **Remote machines** | ssh | ssh, Tailscale | QUIC (with relay), ssh setup, Tailscale | ssh; TLS after pairing | No built-in transport | ssh; experimental QUIC; web client |
| **Programs survive a daemon upgrade** | The old daemon keeps running beside the new one | Restarted, some resume | ✅ live upgrade (macOS, Linux) | The old server stays until its terminals end | ❌ | ✅ live upgrade (experimental) |
| **After a reboot** | Sessions, tabs, splits and directories; Claude Code and Pi resume | Sessions, tabs and panes; some programs resume | Directories, screens, scrollback; agents and `OSC 7577` resume | Tabs, screen and history; some programs resume | Nothing is restored | Layout, directories, history; agents can resume |
| **Written in** | Rust | Not documented | Rust | Rust | Rust, TypeScript | Go |
| **Licence** | Apache-2.0 | No source or licence found in its docs | MIT | Apache-2.0 | Calls itself open source, but has no licence file | MIT |

[^rex-stream]: The Rex docs don't describe this. It comes from tuios's Rex client (`internal/rexclient`), which reads a snapshot followed by live output.

## Apps built around agents

| | `iskra` | Unpeel | Diri | Hyla |
| :--- | :--- | :--- | :--- | :--- |
| **What it is** | Terminal with a multiplexer built in | Agent session host and its apps | Desktop app for agent chats and terminals | Desktop terminal for agents |
| **Interface on Linux** | Native Wayland | CLI only | X11 (XWayland on Wayland) | Desktop app |
| **Other platforms** | None | macOS, iOS | macOS, Windows; iPhone beta | macOS, Windows, Android |
| **Terminal engine** | `libghostty-vt` | `libghostty-vt` on the host, `libghostty` in the Mac app | Its own in Odin | `libghostty-vt` |
| **What a client receives** | Changed rows, already parsed | A snapshot, then raw output | A snapshot, then raw output | Screen updates that its own terminal applies |
| **`OSC 7501` agent status** | ✅ | ✅ | ❌ uses hooks and screen rules | ✅ plus screen rules |
| **Finding what needs you** | ✅ Inbox, jump key | Status marks, notifications | Status marks, notifications | Status marks, jump key, notifications |
| **Git worktrees** | ✅ `iskra wt` | ✅ | ✅ | ✅ |
| **Tools for agents** | CLI with `--json`, event stream | CLI, MCP server with a browser | MCP server | CLI with `--json`, event stream, browser panes |
| **Extending it** | Lua or TOML config, external scripts | Runtime packages in the source tree | Built-in integrations | Plugins: packs, processes, web views |
| **Remote machines** | ssh | LAN, ssh, encrypted relay | ssh; phone over Tailscale | ssh, WSL, Kubernetes, encrypted relay |
| **Programs survive a daemon upgrade** | The old daemon keeps running beside the new one | ✅ live takeover | ✅ live handover | Restarted, agents resume |
| **After a reboot** | Sessions, tabs, splits and directories; Claude Code and Pi resume | Stopped sessions stay listed; agents can resume | Screen and directory; agents resume | Sessions and directories; agents resume |
| **Written in** | Rust | Rust, Swift | Odin, Swift | Go |
| **Licence** | Apache-2.0 | MIT; the relay backend is closed | AGPL-3.0 | MIT |

## What iskra includes, and what it leaves out

`iskra` is a terminal with sessions, tabs, splits and popups that outlive the window. On top of that it shows which agents need you, lets you answer them, and manages git worktrees. Everything can be driven from the keyboard or from the CLI.

These are left out on purpose:

- **Other platforms.** One native Wayland client, no toolkit, no phone or web app.
- **Non-terminal blocks and a UI toolkit.** Panes stay PTY-backed terminals ([docs/primitives.md](primitives.md#what-stays-out)). No built-in file manager, code editor, web view, data/media viewer, retained-DOM surface protocol, or block SDK. Projects like Rex and Tern are heading toward full network-transparent workspaces; `iskra` stays a focused terminal and multiplexer for keyboard, Neovim and coding-agent workflows.
- **An agent workspace.** No chat view, diff viewer or scheduler. An agent is a program in a pane, and your editor stays your editor.
- **Plugins and a marketplace.** The CLI, the event stream and a Lua config are the extension points. No user code runs in the daemon.
- **Servers for several users, accounts and network listeners.** The daemon belongs to one user, and remote attach goes through OpenSSH ([ADR-0014](adr/0014-remote-attach-over-ssh.md)).

If you need one of these, another project here is a better choice. Two more limits are not design decisions, just where the project is today: only Claude Code and Pi have a full integration, of which only Claude Code's is in daily use, and Nix is the only packaging.

## Project by project

### Rex

Rex is a persistent server with native clients, built on `libghostty`, with a `--json` CLI and `OSC 7501`, which its authors created. `iskra` follows it in many places. Rex is now expanding beyond terminals into runtime-registered, multi-paradigm non-terminal blocks (starting with PTY-less terminal-grid blocks and moving to graphical UI blocks, file-type openers, cross-host drag and drop and structured block RPC). `iskra` deliberately leaves out four things:

1. **Non-terminal blocks and a graphical UI paradigm.** In `iskra`, panes stay PTY-backed terminals; richer interoperability goes through the CLI/IPC control plane rather than a block SDK.
2. **Restarting any program after a reboot (`OSC 7577`).** Rex runs again what a program reports, if its trust rules allow it. `iskra` resumes agent conversations only, with a command from the user's config ([ADR-0037](adr/0037-conversations-resumed-after-a-restore.md)).
3. **Shared and login servers.** Rex can serve several users, with PAM logins. `iskra-server` is one process owned by one user, with no root, PAM or HTTP code.
4. **User code in the server.** Rex's server runs the block plugins that its Lua config declares. In `iskra`, Lua runs only in the GUI and CLI, in bounded steps ([ADR-0022](adr/0022-client-side-lua-config.md), [ADR-0023](adr/0023-lua-actions-as-coroutines-in-the-gui.md), [ADR-0024](adr/0024-lua-event-handlers-session-themes-and-do.md)).

### Tern

Tern is a multiplexing terminal built on Stencil Labs' own native Rust UI stack (`StencilKit`: a retained DOM, CSS engine, text shaping and GPU renderer, without Electron). It ships across macOS, Windows, Linux (Wayland and X11), iOS, Android and the browser, over QUIC with a relay and live daemon upgrades.

Beside terminal panes, Tern includes 13 built-in non-terminal blocks (code editor with LSP, git client, browser, notebooks, SQLite/data/media/PDF/3D viewers, kanban board, canvas, screen sharing and native agent chats), 73 command lenses, an in-band semantic UI protocol (the Tern Surface Protocol, with SDKs in Rust, Python, Go and TypeScript), and two-half Luau plugins (daemon worker threads plus window UI bundles). `iskra` takes the opposite bet: a small Wayland-only codebase with no UI toolkit and no built-in apps beside the shell.

### Muxy

Muxy is the closest in architecture: a Rust server that owns every terminal through `libghostty-vt`, sends changed rows to a GPU-drawn client, and keeps at most one frame in flight ([ADR-0001](adr/0001-single-parse-client-server.md) describes the same choice in `iskra`).

It covers much more ground: desktop apps for three systems, phone apps, a terminal UI, web-based extensions with a marketplace, Git in the app, and restoring screens, history and some programs after a restart, including through `OSC 7577`. `iskra` is the narrower of the two: one Linux client and a shorter list of features.

### Nex

Nex is an independent clone of Rex, built on the NSH app framework. It can serve Rex's own protocol, so the `rex` CLI and the Rex app can use its sessions, and it runs some Rex plugins. It shows agent activity from `OSC 7501`.

It is very new: its first commit is from 12 December 2026. We found no worktree support, no restoring after the server stops, and no licence file. It counts anonymous usage unless you turn that off.

### tuios

tuios has the most overlap in agent features, and `iskra`'s Inbox, approvals, `ask-human` and agent mail were inspired by it ([ADR-0026](adr/0026-inbox-modal-ask-human-and-agent-mailbox.md)). It goes further with an MCP server, per-pane permissions for agents, the same prompt run in several agents at once, a `tmux` shim, and sessions that span machines. It also has tiling modes `iskra` lacks, such as scrolling columns.

tuios runs inside your existing terminal and draws its interface as text, so it works nearly everywhere. `iskra` replaces the terminal instead. tuios also has an experimental desktop app, guios.

### Unpeel

Unpeel is a host for agent sessions that you reach from its Mac, iPhone and iPad apps, directly or through an end-to-end encrypted relay. It gives each agent a real browser, and lets agents read each other's sessions, asking you before one first writes to another. A new version takes over running terminals without restarting them.

On Linux it is a headless host: its terminal interface was removed in September 2026, which leaves the CLI. You use it from a Mac, iPhone or iPad.

### Diri

Diri is organised around conversations rather than panes. It shows agents as chats or in their own terminal, and puts diffs, line comments, notes, schedules and pull requests next to them. Agents can start and wait for other agents, and on a Mac they can operate other apps.

Its terminal is one part of the app: about 2,000 lines of scrollback, up to six sessions in a split, and no `OSC 7501`. In `iskra` it is the other way round: the terminal is the app, and an agent is one more program in a pane.

### Hyla

Hyla is a fork of Kero, a desktop terminal for agents. It goes furthest in running agents against each other: Arena gives several agents the same task in separate worktrees and merges the winner, and it adds file claims, checkpoints, a merge queue and unattended runs. It can also run an agent from a Feishu or Lark chat, and has an Android app.

Its CLI is close to `iskra`'s, with commands to send, read, wait and stream events. Like `iskra`, it can have a second agent review the first one's changes. `iskra` has nothing built in for racing or orchestrating agents.
