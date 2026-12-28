#!/bin/bash
# usage: setup.sh <v2 tag> <npm version>. Installs one release of each for this throwaway machine and says which.
set -euo pipefail
V2=$1; NPM=$2
case "$(uname -s)-$(uname -m)" in Darwin-arm64) T=aarch64-apple-darwin;; Linux-x86_64) T=x86_64-unknown-linux-gnu;; esac
B="$HOME/.local/bin"; mkdir -p "$B" dl
A="ouro-v2-$V2-$T.tar.gz"
curl -fsSL --retry 5 -o "dl/$A" "https://github.com/ourostack/ouroboros/releases/download/$V2/$A"
echo "asset $A $(shasum -a 256 "dl/$A" | cut -c1-64)"
tar -xzf "dl/$A" -C dl
rm -f "$B"/ouro-v2 "$B"/sense-*; find dl -type f \( -name ouro-v2 -o -name 'sense-*' \) -exec cp {} "$B/" \;
chmod +x "$B"/*
npm install -g --no-audit --no-fund --loglevel=error "@ouro.bot/cli@$NPM"
echo "$B" >> "${GITHUB_PATH:-/dev/null}"; export PATH="$B:$PATH"
mkdir -p "$HOME/AgentBundles"
echo "WHICH COPY v2=$V2 npm=$NPM"; ls "$B"
"$B/ouro-v2" --version; echo "ouro package $(node -p "require('$(npm root -g)/@ouro.bot/cli/package.json').version") at $(which ouro)"
