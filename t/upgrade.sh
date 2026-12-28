# upgrade.sh <copy>: an agent the old release started by hand, then the newest release's `ouro restart`
. t/lib.sh; model; use $1 v2-alpha.109 2980; keys; A=u$1; bundle $A; cred $A >/dev/null
run ouro up --agent $A | tail -2; run ouro restart --agent $A; alive $A; OLDP=$(pidof_ $A); OH=$HOME
NW="$(ls -d $R/../w/new*/npm $R/../w/n94/npm 2>/dev/null | tail -1)"; NB=$(dirname $NW)/home/.local/bin; [ -x $NB/ouro-v2 ] || NB="$REAL_HOME/.local/bin"
mv $HOME/.local/bin/ouro-v2 $HOME/.local/bin/ouro-v2.old; cp $NB/ouro-v2 $HOME/.local/bin/; export NPM_CONFIG_PREFIX=$NW PATH="$NW/bin:$PATH"; W=$(dirname $NW); pin; which_
run ouro restart --agent $A; echo "pid $OLDP -> $(pidof_ $A)"; alive $A; run ouro status --agent $A; run ouro msg --to $A --why test "after the upgrade"; run ouro stop --agent $A
