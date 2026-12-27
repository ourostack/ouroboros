#!/usr/bin/env bash
# Freezes a throwaway agent's daemon for real and watches the job `up` wrote bring it back.
set -u
say() { echo "$(date -u +%H:%M:%S) $*"; }
if [ "$(uname)" = Linux ]; then
  sudo loginctl enable-linger "$USER"; export XDG_RUNTIME_DIR=/run/user/$(id -u); sleep 3
  systemctl --user is-system-running
else
  launchctl print "gui/$(id -u)" >/dev/null && say "gui session is there"
fi
bin=$HOME/minder-trial-bin; mkdir -p "$bin"; cp "$1/ouro-v2" "$bin/"
ouro=$bin/ouro-v2
b=$HOME/AgentBundles/trial.ouro; mkdir -p "$b/psyche"
echo '{"name":"trial","humanFacing":{"provider":"anthropic","model":"m1"},"agentFacing":{"provider":"anthropic","model":"m1"},"senses":{"cli":{"enabled":true}}}' > "$b/agent.json"
echo "I keep promises." > "$b/psyche/SOUL.md"
"$ouro" migrate-arc --bundle "$b"; say "up:"; "$ouro" up --bundle "$b"
d=$(find "$b" -name daemon.json | head -1); say "descriptor $d"
field() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get(sys.argv[2],""))' "$d" "$1" 2>/dev/null; }
answers() { curl -s -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $(field token)" "http://$(field addr)/v1/health"; }
job() {
  if [ "$(uname)" = Linux ]; then
    cat ~/.config/systemd/user/ouro-v2-minder-trial.service; systemctl --user list-timers --all --no-pager
  else launchctl print "gui/$(id -u)/bot.ouro.v2.trial.minder" | head -20; fi
}
job
first=$(field pid); say "daemon $first answers $(answers)"
kill -STOP "$first"; froze=$(date +%s); say "froze $first; it answers $(answers)"
back=
for _ in $(seq 1 84); do
  sleep 5; now=$(field pid)
  if [ -n "$now" ] && [ "$now" != "$first" ] && [ "$(answers)" = 200 ]; then back=$now; break; fi
done
if [ -n "$back" ]; then say "new daemon $back answers, $(( $(date +%s) - froze )) s after the freeze"; else say "no new daemon in 420 s"; fi
up=0; down=0
for _ in $(seq 1 30); do
  sleep 5; if [ "$(field pid)" = "$back" ] && [ "$(answers)" = 200 ]; then up=$((up+1)); else down=$((down+1)); fi
done
say "over the next 150 s: $up looks found daemon $back answering, $down did not"
[ -n "$back" ] && [ $down = 0 ] && echo "VERDICT: brought back, and it stayed" || echo "VERDICT: NOT brought back for good"
echo "--- the job's own words"
cat "$b/state/minder.log" 2>/dev/null
[ "$(uname)" = Linux ] && journalctl --user -u ouro-v2-minder-trial.service --no-pager | tail -40
"$ouro" down --bundle "$b"; sleep 130
say "130 s after down: $(pgrep -f 'ouro-v2 up' | wc -l | tr -d ' ') daemon processes"
