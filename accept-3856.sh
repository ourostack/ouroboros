#!/bin/bash
# Published packages only, in a throwaway container. No agent, vault or device.
OLD=0.1.0-alpha.3154
NEW=0.1.0-alpha.3159
H=$HOME/.ouro-cli
E=node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js
fail=0
check() { if [ "$2" = "$3" ]; then echo "PASS $1: $2"; else echo "FAIL $1: got '$2', want '$3'"; fail=1; fi; }
current() { basename "$(readlink $H/CurrentVersion)"; }
intent() { node -p "JSON.parse(require('fs').readFileSync('$H/version-intent.json')).targetVersion"; }
mem() { node -e "const {memAvailableBytes,ownMemoryStat,usableMemoryBytes}=require('$H/versions/$NEW/node_modules/@ouro.bot/cli/dist/heart/versioning/host-self-update.js');const fs=require('fs');const r=f=>fs.readFileSync(f,'utf8');console.log(Math.round(usableMemoryBytes(memAvailableBytes(r('/proc/meminfo')),process.availableMemory(),ownMemoryStat(r))/1048576))"; }
# In plain shell, so watching doesn't use the memory being watched.
shmem() { local i; i=$(awk '$1=="inactive_file"{print $2}' /sys/fs/cgroup/memory.stat); echo $(( ($(cat /sys/fs/cgroup/memory.max) - $(cat /sys/fs/cgroup/memory.current) + i) / 1048576 )); }
running() { new status --json 2>/dev/null | grep -o '"version": *"[^"]*"' | head -1 | cut -d'"' -f4; }
mkdir -p $H/versions $HOME/AgentBundles
for v in $OLD $NEW; do npm install --prefix $H/versions/$v --omit=dev --ignore-scripts --no-audit --no-fund --silent @ouro.bot/cli@$v || exit 1; done
echo "limit $(cat /sys/fs/cgroup/memory.max)"
new() { node $H/versions/$NEW/$E "$@"; }

echo "== start the older release's daemon"
ln -s $H/versions/$OLD $H/CurrentVersion
# Pinned only while it starts, so `up` doesn't fetch the newest release itself.
printf '{"schemaVersion":1,"mode":"pinned","targetVersion":"%s","pinnedAt":"%s"}\n' $OLD "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > $H/version-intent.json
node $H/versions/$OLD/$E up </dev/null > /tmp/up.txt 2>&1; echo "up exit $?"; tail -15 /tmp/up.txt
node $H/versions/$OLD/$E status </dev/null 2>&1 | head -20
ls -la $H $H/bin 2>/dev/null

echo "== status while the three versions differ"
ln -sfn $H/versions/$NEW $H/CurrentVersion
printf '{"schemaVersion":1,"mode":"latest","targetVersion":"%s"}\n' $OLD > $H/version-intent.json
new status > /tmp/status.txt 2>&1; cat /tmp/status.txt
check "status left CurrentVersion" "$(current)" $NEW
check "status left the record" "$(intent)" $OLD
grep -q "Version mismatch: running $OLD; CurrentVersion $NEW; recorded in version-intent.json: $OLD" /tmp/status.txt
check "status names all three versions" "$?" 0

echo "== switch with less memory than the old limit"
ln -sfn $H/versions/$OLD $H/CurrentVersion
A=$(mem); B=$((A-373)); echo "usable $A MB, holding $B MB"
if [ $B -gt 0 ]; then node -e "const b=Buffer.alloc($B*1048576,1);setInterval(()=>b[0],1e6)" & HOLD=$!; sleep 5; fi
M=$(mem); echo "usable before the switch: $M MB (old rule wanted 378, new wants 330)"
[ "$M" -ge 330 ] && [ "$M" -lt 378 ]; check "memory is under the old limit" "$?" 0
( while :; do shmem; sleep 1; done ) > /tmp/mem.txt & W=$!
new update $NEW </dev/null 2>&1 | tail -20
kill $W
echo "lowest usable during the switch: $(sort -n /tmp/mem.txt | head -1) MB"
check "CurrentVersion" "$(current)" $NEW
check "record" "$(intent)" $NEW
check "running daemon" "$(running)" $NEW
new status 2>&1 | tee /tmp/after.txt | head -25
grep -q "Version mismatch" /tmp/after.txt; check "no mismatch left" "$?" 1
cat $H/update-state.json

echo "== the installed ouro command, with the record on the old release"
for c in "status" "doctor" "version"; do
  ln -sfn $H/versions/$NEW $H/CurrentVersion
  printf '{"schemaVersion":1,"mode":"latest","targetVersion":"%s"}\n' $OLD > $H/version-intent.json
  $H/bin/ouro $c </dev/null > /tmp/cmd.txt 2>&1; echo "ouro $c exit $?"; grep "Version mismatch" /tmp/cmd.txt
  check "installed ouro $c left CurrentVersion" "$(current)" $NEW
  check "installed ouro $c left the record" "$(intent)" $OLD
done
grep -m1 oom_kill /sys/fs/cgroup/memory.events
[ $fail = 0 ] && echo "ACCEPTANCE PASSED"
exit $fail
