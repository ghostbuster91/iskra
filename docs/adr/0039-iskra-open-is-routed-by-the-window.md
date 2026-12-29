# ADR-0039: `iskra open` Is Routed by the Window That Shows Its Pane

- **Status:** Accepted
- **Date:** 2026-12-29

## Context

[ADR-0031](0031-file-and-uri-opener-routing.md) gave every way of opening a path or an address one router, `[open]`. The router is one, but two programs run it, each with the config of its own machine:

- A click, a hint and `iskra.open(...)` are routed by the window, with the config of the person looking at it.
- `iskra open`, which a program in a pane runs (`yazi`, `fzf`, an agent), is routed by the CLI, with the config of the machine the pane is on.

On one machine these are the same file. On another host ([ADR-0029](0029-one-window-several-servers.md)) they are not: a click on a CSV there opens the viewer the user configured, and `yazi` in the same pane opens the host's default editor. The host also has no desktop, so `use = "desktop"` fails for every address `iskra open` is given there. The user would have to copy their `[open]` rules to every host, and Lua openers and the browser still would not work.

The daemon already passes work from a command to a window and the answer back: `iskra input` and `iskra pick`, `iskra connect-host` (ADR-0029, point 17), and `iskra pane call` to the client that serves a method ([ADR-0030](0030-pane-structured-state-and-rpc.md)).

## Decision

1. **`iskra open` asks the window to route.** The CLI still finds what the target names, because only the machine the program runs on knows what `./shot.png` is there. It then sends `WireRequest::OpenInWindow` with the text, the resolved file (absolute path, whether it is a directory, line and column), the source pane, and what the command line says over the rule: placement, size, focus, `--rule`, `--dry-run`.
2. **The daemon only passes it on.** It picks the window attached to the session of the source pane, the one used last when there are several, sends it `ServerMsg::OpenAsk`, and hands the window's `ClientMsg::AnswerOpenAsk` back as the reply (`WireReply::Opened`). It reads none of it and knows nothing about rules, as ADR-0031 requires.
3. **The window runs the flow a click starts**, without the path lookup, and answers with the rule, the action, the placement, the pane and the argv. A Lua opener runs in the window's Lua state, with `has_window = true`. The command prints the answer; the window shows no toast for it.
4. **With no window on the session, the CLI routes as before.** The daemon answers `NoWindow` at once, and the rules of the CLI's own machine decide. That is the case for a session nobody looks at, on this machine or another: the window is asked only for the session it shows. The CLI falls back on this answer alone. An error from the window, or the window closing before it answered, is an error of the command, because the target may be open already.
5. **A window that has moved on says `NoWindow` too.** The daemon may pick a window that shows another server or session by the time it reads the ask. The window checks both before any rule runs, so nothing is opened twice. `ServerMsg::OpenAsk` is accepted from any server for this reason (ADR-0029, point 12): a dropped ask would leave the command waiting.
6. **The window takes an ask before it does anything about it.** A window can be attached and not read: its machine sleeps, or the link to it is down, and the daemon learns that only when the connection breaks. The first request of the window's flow is `WireRequest::TakeOpenAsk`, answered with the overview the flow starts from. A window that has not sent it within two seconds (`OPEN_ASK_TAKEN_WITHIN_MS`) is no window: the daemon answers `NoWindow` and forgets the ask. A window that takes an ask the daemon has forgotten, because of this or because the command was interrupted, gets an error and opens nothing. So the CLI's fallback and the window never both open the target, whatever the delay between them. Once the ask is taken there is no time limit.
7. **The desktop and the clipboard are checked again when a rule gets to them.** An `rpc` rule waits for its pane for up to five seconds and a Lua opener may wait for the user, and the window can leave the session meanwhile. `desktop` and `yank` of an ask then fail instead of opening a page or setting the clipboard for a session that is no longer on screen. The actions that stay on the server (`run`, `editor`, `rpc`, `cd`) go on.
8. **`iskra.open` in an opener opens from the opener's pane.** Without `pane` it used the focused pane, which was the pane of a clicked target in practice. A program that runs `iskra open` need not be in the focused pane, so an opener's `iskra.open` now defaults to the pane its own target was opened from, as it did when the CLI ran the opener (`$ISKRA_PANE`).
9. **A dry run is answered by the window**, from the same rules, without doing anything. As in the CLI, it does not look for a Neovim and runs no Lua opener.
10. **Several targets in one command stay one command.** The CLI sends them one after the other and tells the window what the earlier ones started: the popup (`keep_popup`), which a later target must not replace, and the editor (`editor`), which takes the later files. An editor that is not up yet is answered with `EditorStarting`: the CLI waits for it as it did before, and asks again without it when it never takes files. Routing runs twice at most.
11. **What the ask names is checked as a clicked target is.** It comes from a program in a pane, maybe on another machine. The text goes through `parse_open_target`, the path must be absolute and free of control characters, sizes out of range are dropped, and a pane link is refused.
12. **An ask never moves the window.** Focus goes to a reused pane only in the session on screen (ADR-0029, point 8). Under a popup, which keeps the focus, the tab below turns to the pane, as it did when the CLI asked the daemon for the focus itself.
13. **A rule can say which hosts it is for.** The window's rules now reach a program in a pane of any host it shows, and a `run` rule starts its program on the pane's host, which may not have it. A rule's `source` says where the target must be opened from: `source.host` is `"local"` for the machine that routes, or globs on the name of another host as `[remote] hosts` and `iskra remote <host>` have it (`"*"` is every other host); `source.cwd` is what `when_cwd` was, which is gone with no alias. A Lua opener is told the same as `ctx.host`. The two keys are grouped because they describe the pane a target is opened from and not the target, and because a bare `cwd` is already where a rule's program starts. What the CLI routes itself is opened on its own machine, so it is always `local` there.

Protocol v79. The new variants are the last of their enums ([ADR-0016](0016-version-independent-daemon-discovery.md)).

Not chosen:

- **Sending the window's rules to the host's daemon**, as the theme is sent. Lua openers are functions and cannot travel, `desktop` and `yank` would still run on the host, two windows with different configs would overwrite each other, and the daemon would hold rules.
- **Asking the window for sessions it does not show.** The flow focuses panes, and focus on another server moves the window there; `desktop` and `yank` would let a host nobody looks at open pages and set the clipboard, which ADR-0029 point 6 keeps from such hosts. It can be added for the actions that stay on the host (`run`, `editor`, `rpc`, `cd`).
- **A timeout on the window's answer.** A Lua opener may ask the user something. The command waits, and Ctrl+C ends it: the daemon forgets the ask, and the window's late answer is dropped. Only taking the ask has a time limit (point 6).
- **An acknowledgement the window sends while it already routes.** An acknowledgement that arrives late would have the daemon say `NoWindow` for a target the window is opening. The window waits for the daemon's word instead, which costs nothing: it needs the overview anyway.
- **Passing over a rule whose program the host does not have.** It needs no config, but the window would have to ask the host's daemon about the program before every route, and a rule that is skipped without a word is harder to understand than one that says which hosts it is for.

## Consequences

- A program in a pane opens things the way the person looking at the pane configured, on any host. In the table in [configuration](../configuration.md) that says whose config applies, the host's row for `iskra open` is left with the sessions no window shows.
- `use = "desktop"` works from a pane of another host for addresses, and `use = "yank"` reaches the user's clipboard. A file of the host is still refused by `desktop`.
- **New: a program on a host can make the user's browser open a page without a click**, while its session is on screen. The scheme allowlist of `desktop` holds (`http(s)`, `ftp(s)`, `mailto`), as it does for a clicked link.
- The same `iskra open` does different things with and without a window on the session, when the two configs differ. `--dry-run` says which.
- `iskra open --list` still prints the rules of the machine it runs on.
- A config that has `when_cwd` gets `unknown key` for it and loses that rule until it says `source.cwd`.
- The CLI keeps its own router and Lua host, for the fallback and for `iskra do`.
- **Guardrails:**
  - The daemon stays a relay: no rule, no path and no placement is read there.
  - The CLI routes itself only after `NoWindow`. Any other failure is reported, never retried locally.
  - The window answers every `OpenAsk` it took, and every one it refuses before taking it, whatever server sent it.
  - The window opens nothing for an ask before the daemon has answered `TakeOpenAsk`.
  - An ask does not change the shown server or session.
- **Testing:** a `TestServer` test covers the relay (which window is asked, a forged answer, an ask that is taken and one that is not, a window that closes, no window). Headless scenarios cover a window that does not read while the command runs, an opener that opens something else for a pane without the focus, and a page whose rule gets to the desktop after the window left. Two more run the real CLI in a pane: one on another host whose config has a different rule (dry run, the window's viewer, a page on the window's desktop, a refusal printed in the pane, the host's rule once the window is elsewhere), one with two files for a Neovim the window starts. A third opens the same files from this machine and from another host under rules and a Lua opener that tell the two apart.
- **Implementation:** `WireOpenAsk`, `WireOpenAnswer` and `WireOpenDone` in `iskra-proto`; `ask_window_to_open` and `take_open_ask` in the daemon; `AppCore::open_asked` and `AskedOpen` in `crates/iskra-gui/src/app/open.rs`; `Opener::open_in_window` in `crates/iskra-cli/src/open.rs`; `OpenSource` and `SourceFilter` in `crates/iskra-config/src/open.rs`.
