# Keyboard Shortcuts

Defaults follow `tmux`: a `Ctrl+b` leader for multiplexing, plus `Ctrl+Shift` chords for the GUI-only features. Everything else passes through to the shell or editor.

Change the leader with `keys.leader` (e.g. `"ctrl+a"`, `"ctrl+space"` or `"none"`), and rebind or unbind anything under `[keys.direct]` and `[keys.leader_bindings]` in your config. A single letter after the leader is the one you type: `"c"` and `"C"` (`Shift+c`) are different bindings.

Scrolling a pane with the wheel or a touchpad focuses it, as a click does. While a mouse button is held, the focus stays where it is. `[mouse] focus_on_scroll = false` turns this off.

While the focused pane is scrolled back, the status bar says how far, e.g. `[-1,234 / 98,766 L · 1%]`: lines above the live screen, out of all the scrollback there is. Typing takes the pane back to the bottom. `Enter` only does that: it is not sent to the program, so a command waiting on the prompt does not run until you press it again.

Direct and leader bindings also work inside Vi Copy Mode (switching panes or tabs exits Copy Mode while keeping the old pane's scroll position; pressing the leader twice sends it to Copy Mode, e.g. `Ctrl+b Ctrl+b` for vi page-up).

Letters, digits and symbols are the keys labelled so in the active layout: `ctrl+a` is where AZERTY has its A. A key whose label no name covers goes by its position on a US keyboard, as the digit row of AZERTY and the letters of a Cyrillic layout do.

Keys other than the letters `a` to `z` and digits go by these names, in `leader`, `direct` and after the leader: `equal`, `minus`, `space`, `enter`, `tab`, `escape`, `backspace`, `delete`, `insert`, `left`, `right`, `up`, `down`, `page_up`, `page_down`, `home`, `end`, `comma`, `period`, `slash`, `backslash`, `semicolon`, `quote`, `bracket_left`, `bracket_right`, `backquote`, `intl_backslash`, `print_screen`, `pause`, `menu`, `f1` to `f12`, `numpad_0` to `numpad_9`, `numpad_add`, `numpad_subtract`, `numpad_multiply`, `numpad_divide` and `numpad_decimal`. After the leader any single character works too, as typed (`"%"`). A binding with a name iskra does not know is left out, and the reload says so.

## Direct

| Shortcut | Action |
| --- | --- |
| `Ctrl+Shift+P` | Command Palette |
| `Ctrl+Shift+S` | Session Switcher |
| `Ctrl+Shift+A` | Jump to Next Agent Needing Attention |
| `Ctrl+Shift+B` | Toggle Sidebar |
| `Alt+1` - `Alt+9`, `Alt+0` | Go to Tab Slot 1 - 10 (creates it if empty) |
| `Alt+Left/Right/Up/Down` | Focus Pane Left / Right / Up / Down |
| `Ctrl+Left/Right/Up/Down` | Resize Pane |
| `Ctrl+Shift+C` / `Ctrl+Shift+V` | Copy / Paste (files copied in a file manager are pasted as their paths; into an open search, the first line) |
| `Ctrl+Shift+F` | Search Scrollback |
| `Ctrl+Shift+X` | Vi Copy Mode |
| `Ctrl+Shift+Space` | Flash Jump Labels (every visible pane; `[flash] scope = "pane"` for the focused one); then `o` opens what is under the cursor |
| `Ctrl+Shift+H` | Hints (URLs, paths, hashes, …), same scope: type a label, then `y` yank, `p` paste, `o` open, `a` send to an agent or `v` select |
| `Ctrl+Shift+Up` / `Ctrl+Shift+Down` | Jump to Previous / Next Prompt (OSC 133) or Agent Turn (OSC 7502) |
| `Shift+PgUp` / `Shift+PgDown` | Scroll Up / Down 10 lines (`"scroll_up:<lines>"` / `"scroll_down:<lines>"` for another amount) |
| `Shift+Home` / `Shift+End` | Jump to the Top / Bottom of Scrollback |
| `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | Increase / Decrease / Reset Font Size |
| `Ctrl+Shift+R` | Reload Config |
| `Ctrl+Shift+O` | Toggle Diagnostic Overlay |
| `Ctrl`+click | Open the link under the pointer (an OSC 8 hyperlink or a plain URL, also one [to a pane](workflows.md#links-and-links-to-a-pane)), which is underlined while the key is held. Another key: `[mouse] link_modifier = "alt"`, `"shift"` or `"super"` |
| `Shift`+click | Open the file path under the pointer in Neovim, in a popup, at its `:line`. Another key: `[mouse] path_modifier`; another editor or place: `[editor]` |

## Leader Sequences (`Ctrl+b`, then key)

| Key | Action |
| --- | --- |
| `%`, `\|`, `\` | Split Right |
| `"`, `-` | Split Down |
| `x` | Close Pane (asks first while a program is running in it; `[terminal] confirm_close`) |
| `z` | Zoom / Unzoom Pane |
| `f`, `P` | Toggle Floating Popup |
| `h` / `j` / `k` / `l` | Focus Pane Left / Down / Up / Right |
| `;` | Focus the Last Pane, in any tab or session (again to come back) |
| `H` / `J` / `K` / `L`, `Ctrl`/`Alt`+arrows | Resize Pane |
| `S` | Swap / Arrange Panes (label every pane in the tab: press a label, click a pane, or `Enter` with 2 panes to swap; drag any pane onto another pane's center to swap, onto an edge to re-split beside it, or to a tab edge to dock full-span) |
| `=`, `E` | Equalize Pane Sizes in the Tab |
| `c` | New Tab |
| `n` / `p` | Next / Previous Tab |
| `1` - `9`, `0` | Go to Tab Slot 1 - 10 |
| `,` | Rename Tab |
| `&` | Close Tab, asking first as `x` does (the tabs left are renumbered `1..N`; `[terminal] renumber_tabs = false` keeps their numbers) |
| `w` | Session Switcher |
| `O` | Open Project Picker (`[projects]`) |
| `d` | Detach |
| `a` | Jump to Next Agent Needing Attention |
| `i` | Open Unified Inbox Modal (approvals, queued questions, agent mail, errors, finished turns) |
| `F` | Fork Agent Session in a Split |
| `W` | Fork Agent into a New Worktree (or open a fresh worktree when the pane has no agent) |
| `A` | Open a New Worktree Without Forking the Agent |
| `V` | Review Changes in a Separate Agent Split |
| `X` | Hand Off Agent Session to Another Agent |
| `M` | Merge / Finish Current Worktree (`iskra wt finish`) |
| `t` | Show / Hide [Time Marks](workflows.md#time-marks): when each command ran |
| `b` / `B` | Toggle / Focus Sidebar |
| `:` | Command Palette |
| `[` | Vi Copy Mode |
| Arrows | Vi Copy Mode, moving the cursor one step that way (bind `"left" = "focus_left"` etc. under `[keys.leader_bindings]` to focus panes instead) |
| `/` | Search Scrollback |
| `s` | Flash Jump Labels |
| `u` | Hints |
| `r` | Reload Config |
| `?`, `o` | Toggle Diagnostic Overlay |
| `Ctrl+b` | Send literal `Ctrl+b` to the terminal |

`connect_host` and `disconnect_host` (the palette's `Host: Connect…` / `Host: Disconnect…`) have no
default key; bind them under `[keys.leader_bindings]` or `[keys.direct]` to use them often, or run
`iskra connect-host <host>` / `iskra disconnect-host <host>` in a shell. See
[workflows §6.1](workflows.md#61-several-hosts-in-one-window).

## History Search

`Ctrl+R` in zsh is a key of the shell, not of iskra: it opens the
[search of your commands](workflows.md#history-of-commands). The keys inside it are set under
`[history.keys]`.
