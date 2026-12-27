#!/usr/bin/env zsh
# Presses Tab in a real interactive zsh and checks what `_iskra` puts on the command line.
# Usage: zsh -f contrib/shell/test-completion.zsh [site-functions dir]
# Needs git, and `iskra` and `iskra-server` on PATH; it starts its own daemons.
emulate -L zsh
setopt err_exit no_unset
zmodload zsh/zpty

functions_dir=${1:-${0:A:h}/site-functions}
functions_dir=${functions_dir:A}
tmp=$(mktemp -d)
typeset -a servers=()
trap 'zpty -d sh 2>/dev/null || true; (( $#servers )) && kill $servers; rm -rf $tmp' EXIT

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_{AUTHOR,COMMITTER}_NAME=t GIT_{AUTHOR,COMMITTER}_EMAIL=t@t
git init -q -b main $tmp/shop
git -C $tmp/shop commit -q --allow-empty -m init
git -C $tmp/shop worktree add -q -b feat/auth $tmp/wt/feat-auth
git -C $tmp/shop worktree add -q -b fix/cart $tmp/wt/shop-cart

# The daemon of this version, which the CLI talks to, one older and one newer, and the socket file of
# a dead one.
version=$(iskra --version)
integer current=${${version##*protocol v}%%[^0-9]*}
integer newer=$(( current + 1 ))
export HOME=$tmp/home XDG_RUNTIME_DIR=$tmp/run XDG_STATE_HOME=$tmp/state
export ISKRA_SOCKET=$tmp/run/iskra/server-v$current.sock
mkdir -p $HOME $tmp/run/iskra
: > $tmp/run/iskra/server-v34.sock
for v in 45 $current $newer; do
  iskra-server --socket $tmp/run/iskra/server-v$v.sock --config $tmp/none.toml 2>$tmp/server-v$v.log &
  servers+=($!)
done
typeset -F SECONDS
typeset -F up_by=$(( SECONDS + 20 ))
until [[ $(iskra daemons --json) == *'"state":"live"'*'"state":"current"'*'"state":"live"'* ]]; do
  (( SECONDS < up_by )) || { print -ru2 "daemons did not start: $(iskra daemons --json)"; exit 1 }
  sleep 0.05
done

export TERM=dumb
zpty sh zsh -f -i
send() { zpty -w sh "$1" }
# Reads until the marker shows up; a hung shell fails instead of blocking forever.
expect() {
  local out= chunk
  local -F deadline=$(( SECONDS + 20 ))
  while [[ $out != *$1* ]]; do
    (( SECONDS < deadline )) || { print -ru2 "timed out waiting for $1; got: ${(V)out}"; exit 1 }
    if zpty -rt sh chunk; then out+=$chunk; else sleep 0.02; fi
  done
  REPLY=$out
}
# Ctrl+X Ctrl+L prints the command line in brackets and clears it.
send "PS1=; unsetopt zle_bracketed_paste 2>/dev/null; fpath=(${(q)functions_dir} \$fpath)
autoload -Uz compinit && compinit -u -d ${(q)tmp}/zcompdump
setopt no_beep no_list_ambiguous
show() { zle -I; print -r -- \"<[\$BUFFER]>\"; BUFFER= }; zle -N show; bindkey '^X^L' show
cd ${(q)tmp}/shop; print rea''dy"
expect ready

integer failed=0
check() {
  zpty -wn sh "$1"$'\t\C-x\C-l'
  expect ']>'
  local got=${${REPLY##*<\[}%%\]>*}
  if [[ $got == "$2" ]]; then
    print -r -- "ok    $1<Tab> -> $got"
  else
    print -r -- "FAIL  $1<Tab> -> '$got', expected '$2'"
    failed=1
  fi
}

check 'iskra equ' 'iskra equalize '
check 'iskra --v' 'iskra --version '
check 'iskra wt rem' 'iskra wt remove '
check 'iskra wt remove f' 'iskra wt remove feat-auth '
check 'iskra wt rm --force f' 'iskra wt rm --force feat-auth '
# The main checkout (`shop`) can be opened but not removed.
check 'iskra wt remove s' 'iskra wt remove shop-cart '
check 'iskra wt path s' 'iskra wt path shop'
check 'iskra wt remove --k' 'iskra wt remove --keep-branch '
check 'iskra wt merge --into fe' 'iskra wt merge --into feat/auth '
check 'iskra daemons s' 'iskra daemons stop '
check 'iskra daemons stop v4' 'iskra daemons stop v45 '
# Not the current daemon, which `stop` refuses.
check "iskra daemons stop v${newer[1]}" "iskra daemons stop v$newer "
# Nothing runs behind the v34 socket file.
check 'iskra daemons stop v3' 'iskra daemons stop v3'
check 'iskra daemons stop --yes o' 'iskra daemons stop --yes old '
check 'iskra daemons stop --l' 'iskra daemons stop --list-targets '
# The two subcommands of `history` have none of the options of a search.
: > $tmp/shop/old_history
check 'iskra history --fa' 'iskra history --failed '
check 'iskra history import o' 'iskra history import old_history '
check 'iskra history import --json o' 'iskra history import --json old_history '
check 'iskra history import --fa' 'iskra history import --fa'
check 'iskra history delete --j' 'iskra history delete --json '
check 'iskra history delete --fa' 'iskra history delete --fa'
exit $failed
