#!/bin/bash
# The README's "Install v2" steps as a new person runs them, with a made-up key and no keyring.
# $1: the v2 release tag to try, $2: the ouro.bot version.
set -u
tag=$1
cli=$2
failed=0
step() { echo; echo "### $*"; }
check() { if "${@:2}"; then echo "OK   $1"; else echo "FAIL $1 (exit $?)"; failed=1; fi; }

step "The machine"
uname -a; id -un; . /etc/os-release; echo "$PRETTY_NAME"; node --version
command -v secret-tool gnome-keyring-daemon || echo "no keyring tools here"
echo "DBUS_SESSION_BUS_ADDRESS=${DBUS_SESSION_BUS_ADDRESS:-unset}"

step "1. Download and unpack $tag"
cd "$(mktemp -d)" || exit 1
file="ouro-v2-${tag#v2-}-x86_64-unknown-linux-gnu.tar.gz"
curl -fsSLO "https://github.com/ourostack/ouroboros/releases/download/$tag/$file" || curl -fsSLO "https://github.com/ourostack/ouroboros/releases/download/$tag/ouro-v2-x86_64-unknown-linux-gnu.tar.gz"
ls -l; tar xzf ./*.tar.gz; cd ./*/ || exit 1

step "2. ouro-v2 update --install-dir ~/.local/bin"
check "installed" ./ouro-v2 update --install-dir ~/.local/bin
export PATH="$HOME/.local/bin:$PATH"
ouro-v2 --version

step "3. Hatch with ouro.bot@$cli, answers from a file and a made-up key"
key="sk-ant-api03-made-up-4150"
printf '{"agentName":"Ada","humanName":"Sam","provider":"anthropic","credentials":{"apiKey":"%s"}}' "$key" > ~/answers.json
cd ~ || exit 1
check "hatched" npx --yes "ouro.bot@$cli" hatch --answers ~/answers.json --no-chat
rm ~/answers.json

step "Where the key is"
ouro-v2 auth --provider anthropic --check --json --bundle ~/AgentBundles/Ada.ouro
ls -la ~/.ouro-cli/vault-unlock-sealed 2>&1
found=$(grep -rlF "$key" "$HOME" 2>/dev/null)
if [ -z "$found" ]; then echo "OK   the key is in no file as plain text"; else echo "FAIL the key is in plain text: $found"; failed=1; fi

step "Does it run and answer?"
check "running" ouro-v2 status --bundle ~/AgentBundles/Ada.ouro
check "a synthetic turn answers" ouro-v2 run-turn --synthetic --bundle ~/AgentBundles/Ada.ouro --message hello
echo "-- a real turn: Anthropic should refuse the made-up key, which shows it was found and sent"
ouro-v2 run-turn --bundle ~/AgentBundles/Ada.ouro --message hello

step "After a restart, in a fresh process"
ouro-v2 stop --bundle ~/AgentBundles/Ada.ouro
check "up again" ouro-v2 up --bundle ~/AgentBundles/Ada.ouro
check "running again" ouro-v2 status --bundle ~/AgentBundles/Ada.ouro
ouro-v2 auth --provider anthropic --check --bundle ~/AgentBundles/Ada.ouro

step "Delete the key"
ouro-v2 auth --provider anthropic --delete --bundle ~/AgentBundles/Ada.ouro
ls -la ~/.ouro-cli/vault-unlock-sealed 2>&1
ouro-v2 stop --bundle ~/AgentBundles/Ada.ouro
exit $failed
