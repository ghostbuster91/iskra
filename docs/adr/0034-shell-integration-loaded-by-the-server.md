# ADR-0034: The Server Loads iskra's Shell Integration

- **Status:** Accepted
- **Date:** 2026-12-23

## Context

`iskra` exists because a terminal and a multiplexer that know nothing of each other do everything twice ([ADR-0001](0001-single-parse-client-server.md)). The same gap is left between `iskra` and the shell. Prompt jumps, the last command's output, exit codes, durations and the notification for a long command all need the shell to mark its commands (`OSC 133`), and it did so only for users who sourced `contrib/shell/iskra.plugin.zsh`. Without that they are missing, with nothing to say why.

Meanwhile prompt themes show things the terminal knows better. A clock in the prompt shows when the prompt was drawn, not when the command started, and is copied with the text. Restoring a session's programs also needs a hook in the shell: a program has to start at the first prompt, once `direnv` and the startup files are done, and leave the user in their shell when it ends.

Those features can only be built on marks that are there by default.

## Decision

1. **The server loads the integration into the shells it starts.** `[terminal] shell_integration`, on by default, applies to panes opened from then on. Like the other daemon settings it reaches the server from a `config.lua` too ([ADR-0022](0022-client-side-lua-config.md)). `ISKRA_SHELL_INTEGRATION=0` in the environment or a startup file turns it off for some shells only.
2. **Only for a pane started as a shell**, not one started with a command, even if that is a shell: its arguments are the caller's business.
3. **zsh first, through `ZDOTDIR`.** The server points it at a directory of its own, whose `.zshenv` (`contrib/shell/bootstrap.zshenv`) gives `ZDOTDIR` back its value or unsets it, then reads the user's `.zshenv`. zsh finds the other startup files by itself, also when the user's `.zshenv` moves `ZDOTDIR`.
4. **The plugin loads at the first prompt**, from a `precmd` hook that removes itself. By then every startup file and prompt theme has run, so nothing overwrites its hooks. A plugin the user already sources stays the one in use, and a `.zshrc` with its own copy of the hooks does not get them twice. It is read, and its functions run, with zsh's own options and without aliases, also when a `.zshrc` loads it itself.
5. **The scripts are compiled into `iskra-server`** and written beside its socket (`server-v<N>.shell/`), when the first zsh starts. They match the daemon whether it came from Nix, from `cargo run` or runs on another host. The directory stays when the daemon stops, and the next one writes it again.
6. **What can't be done safely isn't done.** The directory must belong to the user and be writable by nobody else, since shells run what is in it. If it is not, or can't be written, the pane starts its shell without the integration and the reason goes to the server's log.
7. **iskra does not become the shell.** It does not draw the prompt, edit the command line, or handle completion and history. The integration reports; it changes nothing the user sees. ([ADR-0038](0038-command-history.md) goes beyond this for the history: a key the user presses can change the line.)

Not chosen:

- **Typing a `source` line into the pane:** shows up on screen and in the history, and races with the startup files.
- **Asking users to source the plugin** stays as the way for shells iskra does not start.
- **Shipping a shell**, or a command line drawn by the GUI: competes with zsh and its plugins instead of working with them.
- **Pointing `ZDOTDIR` into the Nix store or an install prefix:** `cargo run` and a bare copied binary have neither.

`PROTOCOL_VERSION` 58 → 59, for the setting in `WireServerConfig`.

## Consequences

- Everything built on `OSC 133` works in zsh with no setup. Time marks and session restore can rely on it.
- Starting a zsh costs the server four small system calls, on the runtime directory's tmpfs.
- **A shell iskra did not start has no integration:** over ssh, in a container, one another program starts, and after `exec zsh`, since `ZDOTDIR` is the user's own again by then. Sourcing the plugin in `.zshrc` covers these. That goes for a `zsh` typed at the prompt too: a function of that name would load it there, but `exec zsh` would then start a second shell instead of replacing the first, and `which zsh` would print the function.
- If `/etc/zshenv` sets `ZDOTDIR`, zsh never reads our `.zshenv` and the integration is missing.
- bash, fish and the rest are unchanged. bash can follow through `--rcfile`.
- **The marks are not proof of anything.** Any text a program prints can contain them, so they may drive what is displayed, and never what is executed. Restoring programs needs a report that is authenticated.
- **Guardrails:** `bootstrap.zshenv` runs before the user's files, so it leaves nothing behind but the hook, which removes itself. The plugin has to stay safe to load twice, and in a terminal that is not iskra.
- **Testing:** `iskra-server`'s `shell` tests run the real zsh with a home of their own (`TestServer::start_with_zsh`); the scenario `zsh_reports_its_commands_with_no_setup` follows a command to the desktop notification.
