#!/bin/bash
OLD=0.1.0-alpha.3159; NEW=0.1.0-alpha.3165
H=$HOME/.ouro-cli; E=node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js
shmem() { local i; i=$(awk '$1=="inactive_file"{print $2}' /sys/fs/cgroup/memory.stat); echo $(( ($(cat /sys/fs/cgroup/memory.max) - $(cat /sys/fs/cgroup/memory.current) + i) / 1048576 )); }
mkdir -p $H/versions $HOME/AgentBundles
for v in $OLD $NEW; do npm install --prefix $H/versions/$v --omit=dev --ignore-scripts --no-audit --no-fund --silent @ouro.bot/cli@$v || exit 1; done
echo "limit $(cat /sys/fs/cgroup/memory.max)"
ln -s $H/versions/$OLD $H/CurrentVersion
printf '{"schemaVersion":1,"mode":"pinned","targetVersion":"%s","pinnedAt":"%s"}\n' $OLD "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > $H/version-intent.json
node $H/versions/$OLD/$E up </dev/null > /tmp/up.txt 2>&1; echo "up exit $?"
printf '{"schemaVersion":1,"mode":"latest","targetVersion":"%s"}\n' $OLD > $H/version-intent.json
$H/bin/ouro self-update enable </dev/null >/dev/null 2>&1
sleep 10; B=$(( $(shmem) - 330 )); node -e "const b=Buffer.alloc($B*1048576,1);setInterval(()=>b[0],1e6)" & sleep 8
one() { local n=$1; shift; local before=$(shmem); "$@" >/tmp/p.txt 2>&1 & local p=$!; sleep 60; echo "$n: idle $before MB, during the wait $(shmem) MB, node processes $(pgrep -f 'self-update --unattended' | wc -l)"; ps -eo rss,args | grep "[s]elf-update --unattended" | cut -c1-150; for q in $(pgrep -f 'self-update --unattended'); do kill $q; done; wait $p 2>/dev/null; rm -f $H/self-update.lock; sleep 10; }
for i in 1 2 3; do
one launcher env OURO_UNATTENDED=1 node $H/bin/ouro-launcher.js self-update --unattended
one entry env OURO_UNATTENDED=1 node $H/versions/$OLD/$E self-update --unattended
one lean env OURO_UNATTENDED=1 node --max-semi-space-size=1 --optimize-for-size $H/versions/$OLD/$E self-update --unattended
done
