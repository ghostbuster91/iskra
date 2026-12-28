# iskra shell integration for zsh: semantic prompt marks (OSC 133) and the working directory
# (OSC 7). iskra uses them for prompt jumps (Ctrl+Shift+Up/Down, `{`/`}` in copy mode), "send last
# command output to an agent", `iskra capture --last-output`, `pane.command_finished` events with
# exit codes and durations, the notification when a long command finishes out of view, and tab
# names / new-pane cwd. Other terminals that speak OSC 133 / OSC 7 (Ghostty,
# kitty, WezTerm, foot, …) benefit too, so the marks are emitted everywhere, not only inside iskra.
#
#   OSC 133;A;k=s    output is over         (precmd, before what other hooks print)
#   OSC 133;A        prompt starts          (precmd, after it)
#   OSC 133;B        command input starts   (zle line-init, i.e. after the prompt is drawn)
#   OSC 133;C        command output starts  (preexec; `;iskra=<id>` when the history has the command)
#   OSC 133;D;<rc>   command finished       (next precmd, with the exit status)
#   OSC 7            cwd as file://host/path (on load and on every directory change)
#
# Inside iskra it also reports each command for the history (ADR-0038), over the socket in
# $ISKRA_HISTORY and not in the terminal's output. One typed with a space in front is not reported.
# Ctrl+R searches that history in the window (the widget `iskra-history`), unless something else than
# zsh's own search is bound to it. To keep zsh's: bindkey '^R' .history-incremental-search-backward
#
# iskra loads it by itself into the zsh a pane starts (`[terminal] shell_integration`). Load it from
# .zshrc for the shells iskra does not start: over ssh, in a container, after `exec zsh`, in another
# terminal. Both together are fine. Before or after the prompt theme, order doesn't matter:
#   source /path/to/iskra.plugin.zsh
# or as a plugin (oh-my-zsh / antidote / zinit / home-manager `programs.zsh.plugins`).
#
# Set ISKRA_SHELL_INTEGRATION=0 before loading to turn it off.

# Read again with zsh's own options and without aliases, whatever a .zshrc has set before it loads
# this. The functions keep them (`emulate -c`). Not when this is a part of another file, a .zshrc it
# was copied into.
if [[ -z ${_iskra_file-} && ${(%):-%x} == *iskra.plugin.zsh && -r ${${(%):-%x}:A} ]]; then
  \builtin \typeset -g _iskra_file=${${(%):-%x}:A}
  \builtin \emulate zsh -o no_aliases -c '\builtin \source $_iskra_file'
  \builtin \unset _iskra_file
  \builtin \return 0
fi

[[ -o interactive ]] || return 0
[[ "${ISKRA_SHELL_INTEGRATION:-1}" == 0 ]] && return 0
[[ "$TERM" == (dumb|linux) ]] && return 0
# Loaded once, but over an older copy: /etc/zshrc can have that of an installed iskra while a newer
# daemon brings its own. Raise the number when the hooks change.
(( ${_ISKRA_ZSH_LOADED:-0} >= 7 )) && return 0
typeset -g _ISKRA_ZSH_LOADED=7
typeset -gi _iskra_cmd_running=0
# The id of the command that was reported as started. Empty when there is none.
typeset -g _iskra_reported=
# The line was typed with a space in front.
typeset -gi _iskra_private=0
# Both modules come with zsh. Without them there is no history, and the marks work as before.
typeset -gi _iskra_reports=0
[[ -n ${ISKRA_HISTORY-} ]] && zmodload -F zsh/net/socket b:zsocket 2>/dev/null &&
  zmodload -F zsh/datetime p:epochtime 2>/dev/null && _iskra_reports=1

# Send the kind of report, the time in milliseconds and the other arguments, separated by NUL.
# Nothing happens when nobody listens.
_iskra_report() {
  emulate -L zsh
  local REPLY
  local -a now=($epochtime)
  argv[1]+=$'\0'$(( now[1] * 1000 + now[2] / 1000000 ))
  zsocket $ISKRA_HISTORY 2>/dev/null || return 0
  local fd=$REPLY
  print -rnu $fd -- "${(pj:\0:)@}" 2>/dev/null
  exec {fd}>&-
}

_iskra_precmd() {
  # First statement: `$?` is still the exit status of the command that just ran.
  local rc=$?
  if (( _iskra_cmd_running )); then
    printf '\e]133;D;%s\a' "$rc"
    _iskra_cmd_running=0
    [[ -z $_iskra_reported ]] || _iskra_report end $_iskra_reported $rc
    _iskra_reported=
    # What the other hooks print is not output of the command. It is no prompt to stop at, either.
    printf '\e]133;A;k=s\a'
  fi
  # Another hook may have been added after ours, which then changes places at the next prompt.
  precmd_functions=(${precmd_functions:#_iskra_prompt} _iskra_prompt)
}

# The prompt starts here, after what the other hooks have printed (direnv, an empty line).
_iskra_prompt() {
  printf '\e]133;A\a'
}

# The line as typed. What `preexec` gets has lost the space in front with HIST_REDUCE_BLANKS.
_iskra_addhistory() {
  _iskra_private=0
  [[ $1 != ' '* ]] || _iskra_private=1
  return 0
}

_iskra_preexec() {
  _iskra_cmd_running=1
  # `$1` is the line. Nobody types one this long.
  if (( ! _iskra_reports || _iskra_private || ${#1} > 16384 )) || [[ -z $1 || $1 == ' '* ]]; then
    printf '\e]133;C\a'
    return 0
  fi
  _iskra_reported=$$.${(j:.:)epochtime[@]}
  # The id leads from the entry in the history to this command's output.
  printf '\e]133;C;iskra=%s\a' $_iskra_reported
  _iskra_report start $_iskra_reported "${ISKRA_PANE-}" "$PWD" "$1"
}

# Search the history in the window, with what is on the line, and put the command chosen there.
# Not `_iskra_history`: that is a function of the completion for `iskra`.
_iskra_history_widget() {
  emulate -L zsh
  local REPLY answer= text= took= key
  # Not at a continuation prompt, where only the last line could be replaced.
  if (( _iskra_reports )) && [[ $CONTEXT == start ]] && zsocket $ISKRA_HISTORY 2>/dev/null; then
    local fd=$REPLY
    # NUL separates the fields.
    local -a request=(search ${epochtime[1]}000 "${ISKRA_PANE-}" "$PWD" "${BUFFER//$'\0'/ }" '')
    {
      print -rnu $fd -- "${(pj:\0:)request}" 2>/dev/null
      # `open` says that keys go to the search from now on. The daemon answers when the user has
      # chosen, and hangs up at once if no window can ask.
      IFS= read -rd '' -u $fd answer
      if [[ $answer == open ]]; then
        # What was typed until then is still in the terminal. It was meant for the search, and an
        # Enter among it would run the command that is chosen there. The daemon typed a NUL after
        # it: the search may have closed since, and what follows is for the line. An older daemon
        # types none.
        while read -t 1 -k 1 key && [[ $key != $'\0' ]]; do :; done
        IFS= read -rd '' -u $fd answer
      fi
      [[ $answer == take ]] && IFS= read -rd '' -u $fd text && took=1
    } always {
      # Interrupted, too: that takes the search in the window along.
      exec {fd}>&-
    }
  fi
  case $answer in
    # The line stays when the daemon ended before all of it was here.
    (take) [[ -z $took ]] || BUFFER=$text CURSOR=${#text} ;;
    (cancelled) ;;
    (*) zle .history-incremental-search-backward ;;
  esac
}

_iskra_line_init() {
  printf '\e]133;B\a'
}

# Percent-encode a path for a file:// URL (RFC 3986 unreserved characters and `/` kept).
_iskra_urlencode() {
  emulate -L zsh
  setopt extendedglob
  local LC_ALL=C c hex out=
  local -i i
  for (( i = 1; i <= ${#1}; i++ )); do
    c=${1[i]}
    if [[ "$c" == [A-Za-z0-9/._~-] ]]; then
      out+=$c
    else
      printf -v hex '%%%02X' "'$c"
      out+=$hex
    fi
  done
  REPLY=$out
}

# zsh runs this in `$(cd x; …)` and `(cd x; …)` as well, where the shell itself goes nowhere, and
# with the output of the `cd` sent elsewhere: it is for the terminal alone.
_iskra_report_cwd() {
  (( ZSH_SUBSHELL )) && return 0
  local REPLY
  local host=${HOST:-localhost}
  host=${host//[^A-Za-z0-9._-]/}
  _iskra_urlencode "$PWD"
  if [[ -w ${TTY-} ]]; then
    printf '\e]7;file://%s%s\a' "${host:-localhost}" "$REPLY" >| $TTY
  else
    printf '\e]7;file://%s%s\a' "${host:-localhost}" "$REPLY"
  fi
}

# Run first in precmd so no other hook (prompt themes included) changes `$?` before we read it.
precmd_functions=(_iskra_precmd ${precmd_functions:#(_iskra_precmd|_iskra_prompt)} _iskra_prompt)
# Not twice either, when a .zshrc carries its own copy of these hooks.
preexec_functions=(${preexec_functions:#_iskra_preexec} _iskra_preexec)
zshaddhistory_functions=(${zshaddhistory_functions:#_iskra_addhistory} _iskra_addhistory)
chpwd_functions=(${chpwd_functions:#_iskra_report_cwd} _iskra_report_cwd)

autoload -Uz add-zle-hook-widget
add-zle-hook-widget line-init _iskra_line_init

# Where nothing is reported it is zsh's own search, so a .zshrc can bind it in any pane.
zle -N iskra-history _iskra_history_widget
if (( _iskra_reports )); then
  # Only over what zsh binds by itself. A .zshrc can have deleted either keymap.
  [[ $(bindkey -M emacs '^R' 2>/dev/null) != *' history-incremental-search-backward' ]] ||
    bindkey -M emacs '^R' iskra-history
  [[ $(bindkey -M viins '^R' 2>/dev/null) != *' '(redisplay|history-incremental-search-backward) ]] ||
    bindkey -M viins '^R' iskra-history
fi

# A split opened from the history starts with that command on its line. The shells iskra starts have
# taken it from the environment before their startup files.
if [[ -n ${ISKRA_PREFILL-} ]]; then
  print -rz -- "$ISKRA_PREFILL"
  unset ISKRA_PREFILL
fi

_iskra_report_cwd
