# ADR-0038: iskra Keeps the History of Shell Commands, With Where They Ran and How They Ended

- **Status:** Accepted
- **Date:** 2026-12-24

## Context

A shell's history is a list of texts. It does not say in which project a command ran, whether it worked or how long it took. [atuin](https://atuin.sh) and [zsh-histdb](https://github.com/larkery/zsh-histdb) record that from shell hooks and search it in a terminal UI.

The author of iskra used zsh-histdb with [zsh-histdb-skim](https://github.com/m42e/zsh-histdb-skim) and found it too limited. Its source shows why:

- It always opens on the commands of this shell, of which a new one has none.
- "Directory" is one exact directory. A subdirectory, or a git worktree of the same repository, is another place.
- The outcome is stored for the newest command in the database, so a command loses its exit code and duration when another shell starts one meanwhile.
- The list shows a date and the text. The rest is in a preview, one entry at a time, and nothing but the scope can be filtered.
- An entry can only be put on the prompt.

iskra already knows most of this. Since [ADR-0034](0034-shell-integration-loaded-by-the-server.md) and [ADR-0035](0035-time-marks.md) the daemon has the start, duration, exit code and row of every command, for each pane apart. What it lacks is the text.

## Decision

### Recording

1. **The shell tells the daemon over a Unix socket of its own**, not in the terminal's output. zsh connects by itself (`zsh/net/socket`), so no process is started: 0.04 ms for a short command, 0.2 ms for one of 16 KiB. One message says that a command starts: the time, an id the shell makes up, the pane, `$PWD` and the text. A second one says when the command with this id ended, and its exit code. The times are the shell's, so a duration is right even when the daemon reads a message late. Fields are separated by NUL, so nothing has to be encoded. If the daemon or the zsh module is not there, nothing is recorded and the shell does not notice.
2. **What is printed can't get into the history.** The marks of `OSC 133` can be in any file or on any host one looks at, and [ADR-0034](0034-shell-integration-loaded-by-the-server.md) does not allow them to lead to anything being executed. The socket is in the daemon's private directory, which only programs of the user can open, and those can already type into every pane through the main socket.
3. **Ids keep runs apart.** An `ssh` whose remote shell sends marks, a `zsh` inside a `zsh` and commands in many panes at once each get their own outcome. The id is also in the shell's `OSC 133;C`, where it does one thing: it finds the row of the command's output. A forged one would at most show another row.
4. **An entry is** the text as typed (the first argument of `preexec`: aliases not expanded, several lines kept), the directory, project, session, start, duration and exit code. The host is the daemon's own, by name, so that a run says where it ran even if it is read elsewhere one day. A run without an end (`exit`, `exec`, a closed pane, a crash) has no outcome.
5. **The project is the repository, its worktrees included.** The history thread walks up from the directory to `.git`. Where that is a file, only a git directory with a `commondir` is a worktree, and leads to the main repository; a submodule is a project of its own. No `git` is run. The project is stored with the run, so the history of a worktree stays with it after the worktree is deleted.
6. **Not recorded:** a line that starts with a space, which the shell does not send, whatever `HIST_IGNORE_SPACE` and `HIST_REDUCE_BLANKS` say; one that matches a pattern of `[history] ignore` (`*` and `?`, over the whole text); one over 16 KiB; one that runs `iskra history delete`, which has in it what is to be gone; anything in a hidden session. `[history] enabled = false` records nothing. It is on by default. With a `config.lua`, which the daemon does not read ([ADR-0022](0022-client-side-lua-config.md)), it keeps the runs in memory until a window has sent the settings. The same with a config that has an error, until it is mended and loaded: the patterns in it are not known.
7. **Shells covered** are those with the integration on a machine where a daemon runs: in its panes, and in a `zsh` started there whose `.zshrc` loads the plugin, after `exec zsh` too, since the socket's path is in the environment.

### Storage

8. **One SQLite database per host**, `~/.local/state/iskra/history.db`, created readable by the user only. Each distinct text and each directory of a host is stored once; a run refers to them. Every daemon of the user writes to it, so an upgrade keeps the history. A daemon on a socket with a name of its own records nothing.
9. **It outlives protocol versions, as the session file does** ([ADR-0036](0036-sessions-restored-at-start.md)). `user_version` numbers the format and is checked in every transaction that writes, since a newer daemon can raise it while an older one runs; one that finds a number it does not know stops recording. An added column has a default and does not raise it.
10. **A thread of the daemon has its only connection, reads the socket and answers searches.** The event loop exchanges messages with it and never waits. Other daemons can hold the database for a moment, so it waits for them (`busy_timeout`) while the socket queues. If the database cannot be opened, the log says so once and the terminal works as before.
11. **Deleting an entry deletes every run of that text**, and removes it from the disk (`secure_delete`, then `VACUUM` for the copies that leaves behind, then emptying the write-ahead log), since the reason is often a password. It takes about a second for 100 MB. Another daemon can delay it: it is tried again until it succeeds, and the window says so until then. Nothing is deleted by age. Removing the files (`history.db*`) deletes everything: a daemon notices before it reads or writes the next time, and starts a new one.
12. **It is a crate of its own, `iskra-history`:** the database, the search and the import, without IPC. It depends on `rusqlite`, linked with the SQLite of the Nix flake through `pkg-config` as `libghostty-vt` is.

### Searching

13. **The window draws the search**, as it does the palette. Every row shows the command, when it ran, how long it took and, when it failed, the exit code in red; directory and session are shown for the selected one. Control characters are shown escaped, here and by `iskra history` on a terminal.
14. **It opens on the project**, or on the directory outside a repository (`[history] scope`). One key goes through project, directory, session, this host and all connected hosts, and a second goes back; another shows only failures. The list changes in place and keeps the text typed. Where nothing matches, the search goes on by itself (unless `widen_scope = false`) to the next scope in this order that has a match, up to this host, and stays where it was if none has. It never goes on to the other hosts, which get what is typed only when the user has chosen them (point 19). What is typed next starts from the first scope again. A scope chosen with a key is shown even when it is empty, since the keys could not get past it otherwise.
15. **Matching is fuzzy, with the palette's matcher**: `gco main` finds `git checkout main`. Every word typed has to match, in any order, and letters that are together or start a word count for more. A recent run adds to the score, so that of two similar matches the one used lately is first; with nothing typed the newest is first. A word written `'so` has to occur as it is, as in fzf. Between the letters of a word there can be ten others for each of its own: without a limit, a long command matches nearly anything. The matcher moves out of the GUI into a small crate, `iskra-fuzzy`, so that both rank alike.
16. **The database gives the candidates, not the matches.** Opening the search, or changing its scope, reads the distinct texts of that scope once; typing searches those in memory. Those of the last four scopes are kept, since a search that finds nothing goes through as many with every letter (point 14). The texts are read again when the database has changed, and freed 10 s after the last search. The window has one search under way per host and asks next for what is typed by then, so a slow one is not queued behind others. Searching only the last matches when a letter is added would miss some: with the limit of point 15, a longer word can match where a shorter one did not.
17. **The same text is one row**, with its latest run and a count. A key shows every run.
18. **Nothing runs without `Enter` in a shell.** On an entry one can:
    - put it on the prompt (`Enter`), where zsh's line editor takes it as text, several lines included;
    - open a split in the directory it ran in, with the text on its prompt; not if that directory is gone;
    - go to its output, while its pane is open and the row is in the scrollback;
    - copy it, or delete it.

    The keys can be set. For an entry of another host only the first and copying are offered.
19. **Several hosts:** each daemon searches its own database, and the window merges the answers, whose scores are comparable, and shows the host on each row. What is typed goes to those hosts only in that scope. Nothing is copied between machines, so there is nothing to synchronise, and a host that is not connected is not searched. One that is connected and silent holds `Enter` up once: pressed again, it takes what is listed.
20. **`iskra history` does the same for scripts**: words, `--project`, `--failed`, `--json` and so on. With `iskra pick` or fzf that makes another interface. `iskra history delete` deletes.

### In the shell

21. **The key is bound in zsh**, to a widget that opens the search with what is on the line and replaces the line with the answer. The shell is the one that knows its line. Cancelling changes nothing. At a continuation prompt, where zsh offers only the last line, with no window that shows the session, and with the history turned off, the widget is zsh's own search. A shell that stops waiting (`Ctrl+C`, a closed pane) takes the search in the window along. The daemon tells the shell when the window has the search, and types a NUL into the pane. The shell drops what was typed before that: it was meant for the search, and an `Enter` among it would run the command chosen there. What comes after the NUL was typed when the search had closed again, and stays.
22. **`Ctrl+R` is bound only in iskra's panes and over zsh's defaults:** its own search in the emacs keymap, `redisplay` in vi insert mode. fzf, atuin and histdb-skim keep theirs until the user writes `bindkey '^R' iskra-history` for iskra's panes. `bindkey '^R' .history-incremental-search-backward` keeps zsh's own.
23. **This goes beyond [ADR-0034](0034-shell-integration-loaded-by-the-server.md), point 7**, by which the integration only reports and does not handle history. It still does nothing on its own: the line changes when the user has pressed a key and chosen an entry. zsh keeps its own history; arrow keys, `!!` and suggestions work as before.
24. **`iskra history import`** takes a `.zsh_history` (texts, and times with `EXTENDED_HISTORY`) or a histdb database (directories, exit codes and durations too). The daemon reads them in batches. A run that is already there, the same text started in the same second or the one next to it, is not added again, so importing twice adds nothing and neither does what both have recorded; it only gets the directory and outcome it did not have. Runs without a time are in the order of the file.

The text of what is recorded also goes into the notification for a long command, which then says what finished. What is not recorded is not named there either.

## Not chosen

- **The text in `pane.command_finished`, too.** It comes over the socket and the end of the command through the terminal, so for a quick command the end is often first: of commands typed one at a time 2–5 % had no name, of 50 pasted together four in five. Waiting for the name takes a queue and a timer per pane, which anything printed there can fill. A notification is for a command that ran for seconds, and scripts have `iskra history --json`.
- **Sending the text with `OSC 133;C`**, as kitty (`cmdline_url=`) and, with a nonce, VS Code do. It was the first draft. The text has to be encoded, `libghostty-vt` rejects a mark longer than 2 KiB and then misses the command, and the secret that tells real marks from printed ones shows up wherever the output goes: a trace, a log made with `tee`.
- **A process per command** (`iskra history add`), as atuin does: milliseconds before every prompt.
- **A text file, one JSON object per line.** It was the first draft. It needs no library, but is twice the size, is read whole before the first search, and is rewritten to delete one entry. A history is kept for years, and this one is meant to grow.
- **SQLite's own text search (FTS5).** It finds words, or runs of three letters, not letters with gaps between them.
- **Only whole words, newest first.** It was the first draft too: nothing unexpected in the list, but `gco` finds nothing.
- **iskra's search over atuin's or histdb's database.** Their hooks would do the recording a second time, without panes, projects or the way back to the output, and iskra would follow a format it does not control.
- **Reading the text off the screen**, between the prompt and the output: right prompts, continuation lines and redraws are in it.
- **Synchronising hosts.** It needs a service or a merge, and puts one machine's secrets on the others.
- **Recording what agents run in their own shells.** They do not go through a pane's prompt, and there are far more of them than of the user's commands.

## Consequences

- Commands are on the disk with their arguments, as in `.zsh_history`, which does the same. A password typed as an argument is in both files and has to be deleted from both.
- Commands run in an `ssh` typed at a prompt are not recorded, nor in a container: the socket is not there. Those run in a session of `iskra remote` are, by that host.
- Importing a `.zsh_history` brings back a text that was deleted here, if it is still there.
- A program of the user can write entries, and read them. It can also read `.zsh_history` and type into panes.
- Measured on one development machine, in a trial program with this schema, the palette's matcher and texts from a real `.zsh_history`, a third of them made distinct. A run is added in 0.09 ms.

  | Runs | Database | Open on one project of 40 | Each search there | Open on everything | Each search there |
  | --- | --- | --- | --- | --- | --- |
  | 100,000 | 12 MB | 2 ms | under 1 ms | 19 ms | 8–17 ms |
  | 1,000,000 | 126 MB | 20 ms | 2–4 ms | 185 ms | 84–168 ms |

  Everything out of a million runs takes 34 MB of memory until the texts are freed, and up to as much again for each narrower scope that was searched, too.
- The matcher takes 16 ms for a single text of 16 KiB, so it looks at the first 1 KiB of each.
- The daemon links a second C library. It is well tested, but a crash in it would end every session, as one in `libghostty-vt` would.
- The database can be read with `sqlite3`. Its schema is not an interface and can change; `iskra history --json` is one.
- A second channel from the shell, beside the marks. It carries what must be trusted, they carry what is shown.
- Write-ahead logging needs a local file system. With the state directory on a network one, history has to be turned off.
- A command that runs in the background of a shell (`&`) is recorded with the outcome of starting it.
- **Guardrail:** the event loop never touches the database, nothing read from the terminal's output is recorded, and a change that older builds would misread raises `user_version`.

`PROTOCOL_VERSION` goes up for the settings and the search requests, and again (70) for the mark on an answer that was cut off, which holds about 24 MB.
