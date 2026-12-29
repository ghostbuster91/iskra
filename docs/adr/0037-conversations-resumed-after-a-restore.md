# ADR-0037: Agent Conversations Are Resumed After a Restore, by a Command From the User's Config

- **Status:** Accepted
- **Date:** 2026-12-24

## Context

After a reboot the sessions come back with a shell in every pane ([ADR-0036](0036-sessions-restored-at-start.md)). In most panes that is enough. Where Claude Code was running it isn't: the user has to find the right conversation for every pane by hand.

`iskra` knows which conversation runs where. The agent's hooks report it, and the server keeps it with the pane as a record `{ app, id, transcript, cwd }` ([ADR-0011](0011-agent-session-identity-and-cli-adapters.md)). It is not saved, and saving it means that **something written to a file starts a program later, with nobody watching**. So this ADR is mostly about what may be started.

Rex has a protocol for the same purpose, `OSC 7577` (revision 0.6): a program prints the command that would bring it back, with a checksum over a secret from its environment, so that text shown by `cat` or `ssh` can't pass for a report. Rex then runs only what its trust rules allow, since the secret is inherited by everything started in the pane.

Checked by hand (Claude Code 2.1.354, zsh):

- On `SIGTERM`, `SIGHUP` or a closed terminal Claude still runs its `SessionEnd` hook, with the reason `other`. After `/exit` or Ctrl+C twice the reason is `prompt_input_exit`. Our hook clears the record in both cases, so **at logout it would be gone just before the save**.
- `ISKRA_PANE` is inherited by everything an agent starts, background Claude processes included. The server takes a report from any of them, so a nested `claude -p` can replace or clear the record of the one the user is looking at. That one has the pane's terminal; a command run by Claude's Bash tool has none.
- Claude starts every hook in a session of its own, without a terminal. The parent of that session's leader was Claude in every form of hook command tried. `$PPID` of the hook script was not: with `true && hook.sh; true` it is a shell that ends with the hook.
- A conversation without a first message has no transcript file. Resuming an id Claude can't find prints `No conversation found` and exits with 1.
- A command that zsh enters by itself from a `line-init` hook is an ordinary job: Ctrl+Z, `jobs` and `fg` work, and `preexec` sees it.

## Decision

### What may run

1. **The command comes from the user's config, never from the saved file.** Agent adapters get a fourth template next to `fork`, `prompt` and `review`:

   ```toml
   [agents.adapters.claude-code]
   resume = ["claude", "--resume", "{id}"]   # built in
   ```

   The record only fills in `{id}`, which is `[A-Za-z0-9._-]{1,128}` and does not start with `-`. The whole record goes through `WireAgentSession::validate` when it is reported and again when it is read from the file, where its paths must also be absolute. Each element is one argument; no shell parses them. Whoever can change the file can choose another of the user's conversations, and nothing else.
2. **Flags are not carried over.** A Claude started with `--dangerously-skip-permissions` or `--model` is resumed without them. A user who wants a flag every time writes it in the template, where they can see it.
3. **It never asks.** What the config names is resumed; anything else leaves the shell. The daemon starts with no window to ask in, and a question per pane after every reboot would soon be answered without reading.
4. **On for Claude Code, off per agent with `resume = []`.** `iskra resume` then ends without a word. `[terminal] restore_sessions = false` turns it off with the rest. Codex follows once its hooks report a conversation and its command has been checked. *(Added 2026-12-29: Pi is on too, with `pi --session <id>`, reported by the extension in `contrib/pi`.)*

### Whose report counts

5. **A record is saved only with an owner:** the agent's process.
   - The CLI finds it for a Claude hook, as the parent of the leader of the hook's own session. For other agents there is `--owner PID`. A hook whose session has a terminal gives no owner: it shares the pane's session, whose leader is the shell.
   - The server checks that the process belongs to the user and has the pane's terminal, and remembers when it started, so a reused pid doesn't match. An agent suspended with Ctrl+Z still has the terminal. A report with an owner that has no terminal or is another user's is refused. One with another terminal, such as an agent in tmux, `script` or Neovim's terminal, counts as a report without an owner: the pane can't tell when that terminal goes away.
   - A report without an owner works as before for `iskra fork` and `iskra review`, and is not saved. **It can't replace or clear a record whose owner is alive.**
6. **The record goes when the user ends the conversation, not when it is killed.**
   - The hook clears it for every reason but `other`, and the file is written at once. It names the conversation it clears, so a late one doesn't clear the record of the next.
   - An owner that is gone without a word (a zombie counts as gone) keeps its record for 5 seconds from when that was noticed, as long as ADR-0036 keeps killed panes. It is counted in time and not in saves, since another pane can cause two saves within milliseconds at logout. The save made when the daemon stops drops no record for a missing owner.
   - After that the record is gone from the server too, with `agent.session_changed`, so `iskra status` and `iskra fork` no longer show an agent that crashed.

### How it starts

7. **zsh starts it, at its first prompt**, by entering the line ` iskra resume`, with a leading space. By then the startup files and every `precmd` hook, `direnv`'s among them, have run, so `claude` is found as if the user had typed it, and quitting it leaves them in their shell. The line is the same every time and carries nothing from the record, so there is nothing to quote. It is visible in the pane, so nobody wonders where the program came from.
   - It is entered by a one-shot `line-init` hook, added next to the widgets the user has. `precmd` is too early: other hooks may still follow.
   - The server asks for it with a variable that holds no data. `bootstrap.zshenv` unsets it before it reads any of the user's files, so no other program inherits it, and sets up the hook also when `.zshrc` has loaded the plugin itself.
   - Nothing is entered when the user has typed ahead, since their keys would go to the agent, when `iskra` is not on `PATH`, or with `ISKRA_SHELL_INTEGRATION=0`.
8. **`iskra resume` does the agent's part**, as the CLI does for `fork` ([ADR-0011](0011-agent-session-identity-and-cli-adapters.md)). It gets the record from the server, reads the user's config, goes to the record's directory and becomes the agent. The server still doesn't know what an agent is.
9. **Once.** The server hands a record out one time. A resume that fails or crashes is not tried again at the next start; one that works is reported again by its own hook. A config with an error is no attempt: the record stays with the server.
   - A record nobody has fetched stays in the file, so a second reboot right after the first loses nothing. **As soon as somebody types into the pane it is no longer saved**: the pane is used for something else, and an old conversation must not turn up in it days later.
   - Until the pane closes or another agent reports, `iskra resume` by hand still gets it. That is the way in bash and other shells, where nothing enters the line.
10. **If it can't work, it isn't tried.** `iskra resume` says so in one line and leaves the shell when there is no template for the agent, or when the record names a directory or a transcript that is gone. A record without a transcript is resumed anyway, and one without a directory in the pane's own. A conversation that was open in two panes is given to the first when the server restores them, so the other is an ordinary shell from the start.

### `OSC 7577`

11. **It would be a second way to fill the same record, not a second way to run things.** A report is accepted under the protocol's own rules (checksum, 60 seconds), and the `pid` it must carry is the owner, checked as above. Its command is then compared with the `resume` templates: `claude --resume <id>` matches the one above and yields `claude-code` and the id. The command itself is not stored. If nothing matches, the pane has no record. The templates are the trust rules, so there is one list to read.
12. **Not built now.** Claude Code does not send it by itself; under Rex a hook does, and ours already reports through the socket. By Rex's list only Pi has it built in. It is worth adding when a program the user runs does. It has a price: the server would have to know the templates, sent in `WireServerConfig` like its other settings, and so a little about agents, which decision 8 avoids. *(2026-12-29: still not built. Pi has it since 1.7, but only sends it with `OSC7577_TOKEN` set, and its extension already reports through the socket.)*

Not chosen:

- **Saving the command line of whatever runs in a pane**, as `tmux-resurrect` does for a list of programs: it repeats side effects (`rm`, `git push`, a deploy) and saves passwords given as arguments.
- **Keeping the flags of the original command:** a saved file could then switch off the agent's permission checks.
- **Using the `OSC 133` marks**, which show the command too: any output can contain them ([ADR-0034](0034-shell-integration-loaded-by-the-server.md)).
- **Starting the agent as the pane's program**, without a shell: it would miss `direnv`, and the pane would close with it.
- **`claude --continue`:** picks the latest conversation of a directory, the wrong one as soon as two panes share it.

`PROTOCOL_VERSION` 61 → 62, for the owner and the conversation to clear in `SetAgentSession`, and the request behind `iskra resume`.

## Security

Anyone who can reach the server's socket can already run commands as the user, so reporting through it needs no secret. What is new is that a report has an effect later. The limits:

| Who | What they can do |
| :--- | :--- |
| Text printed in a pane (`cat`, `ssh`, a log) | Nothing: reports come through the socket |
| A program an agent started | Nothing by accident: it does not have the pane's terminal |
| A hostile program of the same user | Have another of the user's conversations opened. It could edit `.zshrc` just as well |
| A repository the agent works in | Nothing: templates are read from the user's config only |
| Another user | Nothing: socket and file are the user's own |

## Consequences

- After a reboot every Claude pane is back in its conversation, waiting at its prompt.
- **A Claude that ran with `--dangerously-skip-permissions` comes back with its permission checks.** Safer, and a surprise for those who rely on it. Other permission modes, such as plan mode, Claude brings back by itself: they belong to the conversation.
- Aliases and shell functions named `claude` are not used.
- `iskra` on `PATH` has to match the daemon's version. During an upgrade it may not; the pane then shows the error and is a shell.
- If the agent reported another directory than the shell's, `direnv` has loaded the shell's.
- Only zsh with the shell integration resumes by itself. In other shells it takes typing `iskra resume`.
- An agent that was a pane's own program (`iskra new -- claude`, a `wt` layout) comes back inside a shell, so quitting it no longer closes the pane.
- All agents start at once. Ten conversations are ten Claude processes in the first seconds.
- The leading space keeps `iskra resume` out of the history only with `hist_ignore_space`.
- Conversation ids and transcript paths are written to the saved file, readable by the user only. No text of a conversation is.
- `iskra fork` and `iskra review` stop picking up a nested agent's conversation.
- The hook script stays as it is: the CLI it calls finds the owner.
- The record is an optional field of a saved pane, so the file's `FORMAT` stays 1 (ADR-0036).
- **Guardrail:** nothing read from the saved file or a report may become a program name, a flag or shell text. A new field that would needs a new ADR.
- A resumed Claude does nothing until it is spoken to (checked with 2.1.354).
