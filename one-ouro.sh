#!/bin/bash
# Throwaway computer: installs, makes a made-up agent, runs what a person types, and lists every answer that names
# `ouro-v2 <command>` or `--bundle`.
set -o pipefail
say() { printf '\n=== %s\n' "$*"; }
W=$RUNNER_TEMP/w; mkdir -p "$W/bin" "$W/out"
if [ "$CLI" = branch ]; then
  npm ci --ignore-scripts --no-audit --no-fund >/dev/null 2>&1 || npm ci --ignore-scripts
  npm run build >"$W/build.log" 2>&1 || tail -30 "$W/build.log"
  E=$PWD/dist/heart/daemon/ouro-entry.js
else
  tag=$(gh api 'repos/ourostack/ouroboros/releases?per_page=30' --jq '[.[]|select(.tag_name|startswith("v0"))][0].tag_name')
  gh release download "$tag" -R ourostack/ouroboros -p '*.tgz' -D "$W/dl"
  (mkdir -p "$W/pkg" && cd "$W/pkg" && npm init -y >/dev/null && npm i --ignore-scripts --no-audit --no-fund "$W"/dl/*.tgz 2>&1 | tail -3)
  E=$W/pkg/node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js
  echo "released: $tag"
fi
echo "npm's newest: $(npm view ouro.bot version) / $(npm view @ouro.bot/cli version)"
printf '#!/bin/sh\nexec node "%s" "$@"\n' "$E" >"$W/bin/ouro"; chmod +x "$W/bin/ouro"
export PATH=$W/bin:$PATH
cd "$HOME"
printf '{"agentName":"Ada","humanName":"Sam","provider":"anthropic","credentials":{"apiKey":"sk-ant-api-made-up"}}' >"$W/ada.json"
if [ "$(uname)" = Linux ]; then
  sudo apt-get update -q >/dev/null 2>&1; sudo apt-get install -y -q gnome-keyring libsecret-tools dbus-x11 2>&1 | tail -2; command -v secret-tool
  eval "$(dbus-launch --sh-syntax)"
  printf pw | gnome-keyring-daemon --replace --unlock --components=secrets >/dev/null 2>&1
fi
n=0
run() { # what a person types
  n=$((n + 1)); local f=$W/out/$(printf %03d $n).txt
  { echo "\$ $*"; perl -e 'alarm 180; exec @ARGV' "$@" </dev/null 2>&1; echo "[exit $?]"; } >"$f"
}
say "first run"; run ouro hatch --answers "$W/ada.json" --no-chat; cat "$W/out/001.txt"
mkdir -p ~/.ouro-cli; echo '{"agents":[{"agent":"Ada"},{"agent":"Bea"},{"agent":"Far","ssh":"no-such-host.invalid"}]}' > ~/.ouro-cli/fleet.json
ls -la ~/.local/bin; ~/.local/bin/ouro-v2 --version
# With several agents, and with one.
for round in one two; do
  [ $round = two ] && { sed 's/Ada/Bea/' "$W/ada.json" >"$W/bea.json"; run ouro hatch --answers "$W/bea.json" --no-chat; }
  a=(--agent Ada); [ $round = one ] && a=()
  while IFS= read -r line; do [ -n "$line" ] && eval "run ouro $line"; done <<L
status ${a[*]}
status
status --json ${a[*]}
doctor
doctor ${a[*]}
doctor --probe ${a[*]}
doctor --json ${a[*]}
doctor --sense mail ${a[*]}
up ${a[*]}
restart ${a[*]}
models ${a[*]}
models --use nope ${a[*]}
models --test ${a[*]}
check ${a[*]} --lane outward
auth verify ${a[*]}
auth ${a[*]} --provider github-copilot --second --check
auth ${a[*]} --provider anthropic --from-vault
auth ${a[*]} --provider anthropic
provider refresh ${a[*]}
senses ${a[*]}
senses --pause ${a[*]}
senses --resume ${a[*]}
senses --bring ${a[*]}
sessions ${a[*]}
obligations ${a[*]}
memory search tea ${a[*]}
approvals ${a[*]}
backup ${a[*]}
backup list ${a[*]}
backup verify nope.db ${a[*]}
bundle inspect ${a[*]}
ax usage ${a[*]}
db compact ${a[*]} --dry-run
cancel ${a[*]}
cancel --session cli ${a[*]}
flight XY123 2027-03-04 ${a[*]}
peer-board ${a[*]}
run-turn --message hi ${a[*]}
undo-later ${a[*]}
friction add ${a[*]}
mcp list ${a[*]}
mcp updates friends --mode auto ${a[*]}
msg --to Ada --why "trying it" "hi"
chat Ada
connect ${a[*]}
connect imessage ${a[*]}
connect teams ${a[*]}
connect telegram ${a[*]}
connect mail ${a[*]}
connect voice ${a[*]}
connect a2a ${a[*]}
connect search ${a[*]}
connect bluebubbles ${a[*]}
connect messages ${a[*]}
connect-messages
vault status ${a[*]}
vault unlock ${a[*]}
friend list ${a[*]}
habit list ${a[*]}
habit runs ${a[*]}
desk status ${a[*]}
mailbox list ${a[*]}
a2a card ${a[*]}
sync ${a[*]}
move Ada here
presence status ${a[*]}
presence join ${a[*]}
use ${a[*]} --lane outward --provider anthropic --model claude-opus-5.7
session list ${a[*]}
attention ${a[*]}
thoughts ${a[*]}
private status ${a[*]}
work card ${a[*]}
poke Ada --habit h
whoami ${a[*]}
logs ${a[*]}
version
rollback
update --check
self-update status
time-turns --count 2
repair ${a[*]}
a2a relay
a2a relay join ${a[*]}
a2a relay leave ${a[*]}
a2a relay leave --agent nobody-here
a2a identity --help
a2a identity --change-key ${a[*]}
a2a identity --copy-key-to /tmp/k.json ${a[*]}
a2a identity --replace-lost-key --change-key ${a[*]}
doctor --all
doctor --all --json
doctor --tell Ada
doctor --in-hand senses
doctor --agent Bea --in-hand senses --owner ops/fix --until 2099-01-31T18:00Z
doctor --all --strict
plugin --help
dns --help
acp-serve --trust friend --help
acp-serve --trust boss ${a[*]}
restart --sense mail ${a[*]}
rollback v2 --help
clone https://github.com/ourostack/no-such-agent.ouro.git
clone
stop ${a[*]}
status ${a[*]}
chat Ada
msg --to Ada --why "trying it" "hi"
stop --all
mind ${a[*]}
up ${a[*]}
setup --tool claude-code ${a[*]}
help
help --json
L
done
say "moving an agent from v1"
R=$HOME/AgentBundles/cy.ouro; mkdir -p "$R/arc/obligations" "$R/psyche"
printf '{"version":2,"enabled":true,"outward":{"provider":"anthropic","model":"m"},"inner":{"provider":"anthropic","model":"m"},"vault":{"email":"cy@example.com","serverUrl":"http://127.0.0.1:1"}}' >"$R/agent.json"
printf '{"runtimeVersion":"1.0.0"}' >"$R/bundle-meta.json"; printf 'state/\n' >"$R/.gitignore"; echo '# SOUL' >"$R/psyche/SOUL.md"
printf '{"id":"o1","content":"water the plants","status":"pending","createdAt":"2026-12-01T00:00:00Z"}' >"$R/arc/obligations/o1.json"
m=$n; for l in "bundle inspect --agent cy" "migrate-arc" "migrate-arc --agent cy" "migrate-arc --agent cy" "obligations --agent cy" "status --agent cy"; do eval "run ouro $l"; done
for i in $(seq $((m + 1)) $n); do head -c 900 "$W/out/$(printf %03d $i).txt"; echo; done
say "bringing an agent to a second home with no ouro-v2"
git config --global user.name t; git config --global user.email t@example.com; git config --global init.defaultBranch main
rm -rf "$W/dee"; cp -R "$R" "$W/dee"; rm -rf "$W/dee/state"; (cd "$W/dee" && sed -i.bak 's/"enabled":true/"enabled":true,"sync":{"enabled":true}/' agent.json && rm -f agent.json.bak && git init -q && git add -A && git commit -qm one && git init -q --bare "$W/dee.ouro.git" && git push -q "$W/dee.ouro.git" HEAD:main)
OLDHOME=$HOME; OLDPATH=$PATH; export HOME=$W/home2; mkdir -p "$HOME"; PATH=$(printf %s "$PATH" | tr : '\n' | grep -v "^$OLDHOME/.local/bin$" | paste -sd: -)
m=$n; for i in 1 2; do run node "$E" clone "$W/dee.ouro.git" --agent dee; done; run node "$E" clone "$W/dee.ouro.git" --agent dee --stopped-there
for i in $(seq $((m + 1)) $n); do head -c 1500 "$W/out/$(printf %03d $i).txt"; echo; done; ls "$HOME/.local/bin" | head -3; ls "$HOME/AgentBundles"
export HOME=$OLDHOME PATH=$OLDPATH
mkdir "$W/aside"; mv ~/.local/bin/* "$W/aside/"; pkill -x ouro-v2
for line in "status --agent Ada" "chat Ada" "sessions --agent Ada" "up --agent Ada" "update --check" "version" "rollback"; do eval "run ouro $line"; done
run ouro update
ls -la ~/.local/bin/ouro-v2
for c in $(ouro help --json | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>{const j=JSON.parse(s);console.log((j.commands||j.data.commands).map(c=>c.name.replace(/ /g,"_")).join(" "))})'); do run ouro ${c//_/ } --help; done
say "answers that name an ouro-v2 command or --bundle"
grep -nE 'ouro-v2 [a-z]|--bundle' "$W"/out/*.txt | sed "s#$W/out/##" | while IFS= read -r l; do f=${l%%:*}; echo "$(head -1 "$W/out/$f") :: ${l#*:}"; done | cut -c1-420 | sort | uniq > "$W/all"; grep -v -- "--help ::" "$W/all" | grep -E 'ouro-v2 (sessions|obligations|memory|ax|bundle|flight|peer-board|backup|restart|mind|undo-later|cancel|models|senses|approvals|run-turn|time-turns|friction|db|migrate-arc|mcp|mcp-serve|acp-serve|auth|chat|clone|connect-messages|doctor|down|up|status|update|rollback|hatch|help) ?|--bundle'; say "help pages"; grep -- "--help ::" "$W/all" | grep -E '`ouro-v2 |--bundle'
say "everything"; for f in "$W"/out/*.txt; do head -c 400000 "$f"; echo; done
~/.local/bin/ouro-v2 down --agent Ada >/dev/null 2>&1; true
