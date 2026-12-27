#!/bin/bash
# Published packages only, in a throwaway container: the older release's own half-hourly check must do the update.
OLD=0.1.0-alpha.3159; HOLD=$1
H=$HOME/.ouro-cli
E=node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js
current() { basename "$(readlink $H/CurrentVersion)"; }
shmem() { local i; i=$(awk '$1=="inactive_file"{print $2}' /sys/fs/cgroup/memory.stat); echo $(( ($(cat /sys/fs/cgroup/memory.max) - $(cat /sys/fs/cgroup/memory.current) + i) / 1048576 )); }
mkdir -p $H/versions $HOME/AgentBundles
npm install --prefix $H/versions/$OLD --omit=dev --ignore-scripts --no-audit --no-fund --silent @ouro.bot/cli@$OLD || exit 1
echo "limit $(cat /sys/fs/cgroup/memory.max)"
ln -s $H/versions/$OLD $H/CurrentVersion
printf '{"schemaVersion":1,"mode":"pinned","targetVersion":"%s","pinnedAt":"%s"}\n' $OLD "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > $H/version-intent.json
node $H/versions/$OLD/$E up </dev/null > /tmp/up.txt 2>&1; echo "up exit $?"; tail -3 /tmp/up.txt
printf '{"schemaVersion":1,"mode":"latest","targetVersion":"%s"}\n' $OLD > $H/version-intent.json
$H/bin/ouro self-update enable </dev/null 2>&1 | tail -8
sleep 20
A=$(shmem); B=$((A-HOLD)); echo "usable $A MB, holding $B MB"
[ $B -gt 0 ] && { node -e "const b=Buffer.alloc($B*1048576,1);setInterval(()=>b[0],1e6)" & sleep 10; }
echo "usable while idle: $(shmem) MB (the pass itself then uses some; old rule wanted 378)"
echo "$(date -u +%H:%M:%S) waiting for the daemon's own check; nothing below starts an update"
LOW=99999
for n in $(seq 1 4500); do
  M=$(shmem); [ $M -lt $LOW ] && LOW=$M
  # What was usable once the new release was on disk and before the switch, which is when the memory rule is read.
  if [ "$(current)" = "$OLD" ] && pgrep -f "self-update --unattended" >/dev/null; then echo "$(date -u +%H:%M:%S) $M $(ls $H/versions | wc -l)" >> /tmp/pass.txt; fi
  if [ -f $H/update-state.json ] && [ $((n % 15)) = 0 ]; then
    S=$(tr -d '\n ' < $H/update-state.json)
    [ "$S" != "$LAST" ] && { echo "$(date -u +%H:%M:%S) usable $M MB $S"; LAST=$S; }
    case "$S" in *'"outcome":"updated"'*) break;; esac
  fi
  sleep 1
done
sleep 5
echo "usable each second of the pass, before the switch (time, MB, versions on disk):"; tail -45 /tmp/pass.txt
echo "lowest usable: $LOW MB"
$H/bin/ouro status </dev/null 2>&1 | tee /tmp/after.txt | head -20
grep oom_kill /sys/fs/cgroup/memory.events
C=$(current); echo "CurrentVersion $C"
if [ "$C" != "$OLD" ] && grep -q "$C" /tmp/after.txt && grep -q running /tmp/after.txt && ! grep -q "Version mismatch" /tmp/after.txt; then echo "ACCEPTANCE PASSED: $OLD moved itself to $C"; exit 0; fi
echo "ACCEPTANCE FAILED"; exit 1
