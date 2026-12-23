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
(( ${+_ISKRA_ZSH_LOADED} )) && return 0
typeset -g _ISKRA_ZSH_LOADED=1
typeset -gi _iskra_cmd_running=0

_iskra_precmd() {
  # First statement: `$?` is still the exit status of the command that just ran.
  local rc=$?
  if (( _iskra_cmd_running )); then
    printf '\e]133;D;%s\a' "$rc"
    _iskra_cmd_running=0
  fi
  printf '\e]133;A\a'
}

_iskra_preexec() {
  _iskra_cmd_running=1
  printf '\e]133;C\a'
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
