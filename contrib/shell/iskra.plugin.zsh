# iskra shell integration for zsh: semantic prompt marks (OSC 133) and the working directory
# (OSC 7). iskra uses them for prompt jumps (Ctrl+Shift+Up/Down, `{`/`}` in copy mode), "send last
# command output to an agent", `iskra capture --last-output`, `pane.command_finished` events with
# exit codes and durations, the notification when a long command finishes out of view, and tab
# names / new-pane cwd. Other terminals that speak OSC 133 / OSC 7 (Ghostty,
# kitty, WezTerm, foot, …) benefit too, so the marks are emitted everywhere, not only inside iskra.
#
#   OSC 133;A        prompt starts          (precmd)
#   OSC 133;B        command input starts   (zle line-init, i.e. after the prompt is drawn)
#   OSC 133;C        command output starts  (preexec)
#   OSC 133;D;<rc>   command finished       (next precmd, with the exit status)
#   OSC 7            cwd as file://host/path (on load and on every directory change)
#
# Inside iskra it also reports each command for the history (ADR-0038), over the socket in
# $ISKRA_HISTORY and not in the terminal's output. One typed with a space in front is not reported.
#
# iskra loads it by itself into the zsh a pane starts (`[terminal] shell_integration`). Load it from
# .zshrc for the shells iskra does not start: over ssh, in a container, after `exec zsh`, in another
# terminal. Both together are fine. Before or after the prompt theme, order doesn't matter:
#   source /path/to/iskra.plugin.zsh
# or as a plugin (oh-my-zsh / antidote / zinit / home-manager `programs.zsh.plugins`).
#
# Set ISKRA_SHELL_INTEGRATION=0 before loading to turn it off.

[[ -o interactive ]] || return 0
[[ "${ISKRA_SHELL_INTEGRATION:-1}" == 0 ]] && return 0
[[ "$TERM" == (dumb|linux) ]] && return 0
# Loaded once, but over an older copy: /etc/zshrc can have that of an installed iskra while a newer
# daemon brings its own. Raise the number when the hooks change.
(( ${_ISKRA_ZSH_LOADED:-0} >= 2 )) && return 0
typeset -g _ISKRA_ZSH_LOADED=2
typeset -gi _iskra_cmd_running=0
# The id of the command that was reported as started. Empty when there is none.
typeset -g _iskra_reported=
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
  fi
  printf '\e]133;A\a'
}

_iskra_preexec() {
  _iskra_cmd_running=1
  printf '\e]133;C\a'
  # `$1` is the line as typed. Nobody types one this long.
  (( _iskra_reports && ${#1} <= 16384 )) && [[ -n $1 && $1 != ' '* ]] || return 0
  _iskra_reported=$$.${(j:.:)epochtime[@]}
  _iskra_report start $_iskra_reported "${ISKRA_PANE-}" "$PWD" "$1"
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

_iskra_report_cwd() {
  local host=${HOST:-localhost}
  host=${host//[^A-Za-z0-9._-]/}
  _iskra_urlencode "$PWD"
  printf '\e]7;file://%s%s\a' "${host:-localhost}" "$REPLY"
}

# Run first in precmd so no other hook (prompt themes included) changes `$?` before we read it.
precmd_functions=(_iskra_precmd ${precmd_functions:#_iskra_precmd})
# Not twice either, when a .zshrc carries its own copy of these hooks.
preexec_functions=(${preexec_functions:#_iskra_preexec} _iskra_preexec)
chpwd_functions=(${chpwd_functions:#_iskra_report_cwd} _iskra_report_cwd)

autoload -Uz add-zle-hook-widget
add-zle-hook-widget line-init _iskra_line_init

_iskra_report_cwd
