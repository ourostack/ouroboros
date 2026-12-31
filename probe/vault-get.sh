#!/bin/bash
# ourostack/ouroboros#5539, never merged. Made-up values only: a throwaway server, account and agent.
# Prints what the published CLI does and judges nothing.
set -uo pipefail
version="$1"
work="$(mktemp -d)"; export HOME="$work/home"; mkdir -p "$HOME"; cd "$work"; chmod 755 "$work"
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -keyout key.pem -out cert.pem -subj /CN=localhost \
  -addext "subjectAltName=DNS:localhost" -addext "basicConstraints=critical,CA:TRUE" 2>/dev/null
chmod 644 key.pem
export NODE_EXTRA_CA_CERTS="$work/cert.pem"
docker run -d --name vw -p 8443:80 -v "$work:/tls:ro" -e 'ROCKET_TLS={certs="/tls/cert.pem",key="/tls/key.pem"}' \
  -e SIGNUPS_ALLOWED=true -e DOMAIN=https://localhost:8443 vaultwarden/server:latest >/dev/null
for _ in $(seq 60); do curl -fsS --cacert cert.pem https://localhost:8443/alive >/dev/null 2>&1 && break; sleep 1; done
curl -fsS --cacert cert.pem https://localhost:8443/alive || { echo "the vault server never came up"; docker ps -a; docker logs vw; exit 1; }
echo
npm install --silent --prefix "$work/cli" "@ouro.bot/cli@$version" 2>&1 | tail -3
npm install --silent --prefix "$work/bw" @bitwarden/cli 2>&1 | tail -3
ouro() { "$work/cli/node_modules/.bin/ouro" "$@"; }
bw() { "$work/bw/node_modules/.bin/bw" "$@"; }
echo "installed: $(node -p "require('$work/cli/node_modules/@ouro.bot/cli/package.json').version")"
mkdir -p "$HOME/AgentBundles/throwaway.ouro"
cat > "$HOME/AgentBundles/throwaway.ouro/agent.json" <<'J'
{"version":2,"enabled":true,"humanFacing":{"provider":"anthropic","model":"claude-opus-4-6"},"agentFacing":{"provider":"anthropic","model":"claude-opus-4-6"},"phrases":{"thinking":["thinking"],"tool":["working"],"followup":["next"]}}
J
printf 'Made-up-Unlock-1!' > unlock
ouro vault create --agent throwaway --email throwaway@example.com --server https://localhost:8443 --store plaintext-file --secret-file "$work/unlock"  2>&1 | tail -20
[ "${PIPESTATUS[0]}" = 0 ] || { echo "vault create failed"; docker logs vw 2>&1 | tail -40; exit 1; }

export BW_PW='Made-up-Unlock-1!'
bw config server https://localhost:8443; echo
export BW_SESSION="$(bw login throwaway@example.com --passwordenv BW_PW --raw)"
put() { NAME="$1" VALUE="$2" node -e 'console.log(Buffer.from(JSON.stringify({type:1,name:process.env.NAME,notes:null,login:{username:"someone",password:process.env.VALUE,uris:[]}})).toString("base64"))' | bw create item >/dev/null; echo "saved $1 with bw: $?"; }
plain='made up: pass "word" é 123'
number='00112233'
odd='{"token":"MADEUPCANARY","kind":"other"}'
put apps/plain "$plain"; put apps/number "$number"; put apps/odd "$odd"
printf %s 'made-up-ouro-value' | ouro vault item set --agent throwaway --item apps/ouro --secret-field key --secret-stdin 2>&1 | tail -3

get() {
  item="$1"; want="$2"
  ouro vault item get --agent throwaway --item "$item" 2>err >out < /dev/null; echo "to a file: exit $?, $(wc -c <out) bytes"
  ouro vault item get --agent throwaway --item "$item" 2>err | shasum > got; code=${PIPESTATUS[0]}
  echo "== $item: exit $code"
  echo "   got  $(cut -c1-40 got)"
  echo "   want $(printf %s "$want" | shasum | cut -c1-40)"
  sed 's/^/   stderr: /' err
  grep -c MADEUPCANARY err | sed 's/^/   lines of stderr naming the value: /'
}
get apps/plain "$plain"; get apps/number "$number"; get apps/ouro made-up-ouro-value; get apps/odd "$odd"; get apps/missing ""
echo "== files under home that hold the odd value"; grep -rl MADEUPCANARY "$HOME" 2>/dev/null || echo none
exit 0
