# What iskra-server starts zsh with (ADR-0034): the server writes this file as `.zshenv`, next to
# `iskra.plugin.zsh`, into a directory of its own and points ZDOTDIR there. It gives ZDOTDIR back
# its value, reads the user's own .zshenv as zsh would have, and loads the plugin at the first
# prompt, after every startup file and prompt theme. Not meant to be sourced by hand.

typeset -g _iskra_dir=$ZDOTDIR

# Set in a pane with a conversation to resume (ADR-0037). Unset before anything else runs, so that
# no program inherits it.
typeset -g _iskra_resume=${ISKRA_RESUME-}
unset ISKRA_RESUME

# The same for a split opened from the history (ADR-0038), which starts with that command on its
# line.
typeset -g _iskra_prefill=${ISKRA_PREFILL-}
unset ISKRA_PREFILL

# Set only when ZDOTDIR had a value, so an unset one stays unset.
if (( ${+ISKRA_ZSH_ZDOTDIR} )); then
  export ZDOTDIR=$ISKRA_ZSH_ZDOTDIR
  unset ISKRA_ZSH_ZDOTDIR
else
  unset ZDOTDIR
fi

{
  # It may set ZDOTDIR itself: zsh looks there for .zprofile, .zshrc and .zlogin.
  [[ ! -r ${ZDOTDIR-$HOME}/.zshenv ]] || source ${ZDOTDIR-$HOME}/.zshenv
} always {
  if [[ -o interactive ]]; then
    _iskra_first_prompt() {
      emulate -L zsh -o no_aliases
      local dir=$_iskra_dir
      precmd_functions=(${precmd_functions:#_iskra_first_prompt})
      unfunction _iskra_first_prompt
      if [[ -n $_iskra_resume && ${ISKRA_SHELL_INTEGRATION:-1} != 0 ]]; then
        # Entered as a line once every `precmd` hook has run. Not over what the user has typed
        # meanwhile, which would go to the agent.
        _iskra_enter_resume() {
          emulate -L zsh -o no_aliases
          add-zle-hook-widget -d line-init _iskra_enter_resume
          unfunction _iskra_enter_resume
          (( PENDING || ${#BUFFER} || ! ${+commands[iskra]} )) && return 0
          BUFFER=' iskra resume'
          zle .accept-line
        }
        zmodload zsh/zle
        autoload -Uz add-zle-hook-widget
        add-zle-hook-widget line-init _iskra_enter_resume
      fi
      [[ -z $_iskra_prefill ]] || print -rz -- "$_iskra_prefill"
      unset _iskra_dir _iskra_resume _iskra_prefill
      # A startup file may have loaded the plugin itself. Ours then only replaces an older one.
      [[ -r $dir/iskra.plugin.zsh ]] || return 0
      source $dir/iskra.plugin.zsh
      # The plugin adds no hooks when ISKRA_SHELL_INTEGRATION=0.
      (( ${+_ISKRA_ZSH_LOADED} )) || return 0
      # This prompt's `precmd` is already under way, without the hooks the plugin just added.
      _iskra_prompt
      # A zsh typed at the prompt loads the integration the same way. Only one that is sure to
      # read this file: with `-f` it would be left with our ZDOTDIR.
      (( ! ${+functions[zsh]} )) || return 0
      typeset -g _iskra_dir=$dir
      function zsh {
        emulate -L zsh -o no_aliases
        if [[ -n ${@:#(-i|-l|-il|-li|--interactive|--login)} || ! -r $_iskra_dir/.zshenv ]]; then
          command zsh "$@"
        elif [[ ${(t)ZDOTDIR} == *export* ]]; then
          ISKRA_ZSH_ZDOTDIR=$ZDOTDIR ZDOTDIR=$_iskra_dir command zsh "$@"
        else
          ZDOTDIR=$_iskra_dir command zsh "$@"
        fi
      }
      return 0
    }
    typeset -ga precmd_functions
    precmd_functions+=(_iskra_first_prompt)
  else
    unset _iskra_dir _iskra_resume _iskra_prefill
  fi
}
