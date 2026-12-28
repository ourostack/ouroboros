# term.sh <copy> <v2> <npm>: does the agent live on after its terminal closes?
. t/lib.sh; model; use $1 $2 $3; keys; N=0
try() { # try <how> <command...>
  N=$((N+1)); A=t$1$N; H=$2; bundle $A; cred $A >/dev/null; echo; echo "=== $1 | $H"; }
after() { P=$(pidof_ $A); sleep 4; ps -o pid,pgid,tty -p $P 2>/dev/null | tail -1; kill -0 $P 2>/dev/null && echo "RESULT $C | $H | alive" || echo "RESULT $C | $H | GONE"; jobs_ | grep $A; ouro stop --agent $A >/dev/null 2>&1; launchctl bootout gui/$(id -u)/bot.ouro.v2.$A 2>/dev/null; }
C=$1
for i in 1 2 3; do try $C "sh -c 'ouro-v2 up; true' in a pretend terminal"; python3 t/closeterm.py 60 sh -c "ouro-v2 up --agent $A; echo @@DONE; sleep 30"; after; done
for i in 1 2; do try $C "sh -c 'ouro up; true' in a pretend terminal"; python3 t/closeterm.py 90 sh -c "ouro up --agent $A; echo @@DONE; sleep 30"; after; done
try $C "ouro up run directly in a pretend terminal"; python3 t/closeterm.py 90 ouro up --agent $A; after
SSHD=1; [ -e ~/.ssh/k ] || { mkdir -p "$REAL_HOME/.ssh" ~/.ssh; ssh-keygen -q -t ed25519 -N '' -f ~/.ssh/k; cat ~/.ssh/k.pub >> "$REAL_HOME/.ssh/authorized_keys"; chmod 700 "$REAL_HOME/.ssh"; chmod 600 "$REAL_HOME/.ssh/authorized_keys"; }
if [ "$(uname)" = Darwin ]; then sudo launchctl enable system/com.openssh.sshd; sudo launchctl bootstrap system /System/Library/LaunchDaemons/ssh.plist 2>/dev/null; else sudo systemctl start ssh; sudo chmod go-w "$REAL_HOME"; fi; sleep 2
ENVS="HOME=$HOME PATH=$PATH ${DBUS_SESSION_BUS_ADDRESS:+DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR}"
S="ssh -tt -i $HOME/.ssh/k -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null $(id -un)@127.0.0.1"
for i in 1 2 3; do try $C "ssh -t <machine> ouro up"; perl -e 'alarm 90; exec @ARGV' $S "env $ENVS ouro up --agent $A" 2>&1 | tail -4 | cut -c1-300; after; done
for i in 1 2; do try $C "ouro restart in a pretend terminal"; ouro up --agent $A 2>&1 | tail -1 | cut -c1-200; P0=$(pidof_ $A); python3 t/closeterm.py 90 sh -c "ouro restart --agent $A; echo @@DONE; sleep 30"; echo "pid $P0 -> $(pidof_ $A)"; after; done
which_; jobs_
