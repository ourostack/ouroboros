# source t/lib.sh; then: use <copy> <v2 tag> <npm version>
R="$PWD"; REAL_HOME="${REAL_HOME:-$HOME}"; export PORT=18081; unset GITHUB_TOKEN GH_TOKEN
NEWV=v2-2.0.33; NEWN=0.1.0-alpha.3340; BASEPATH="${BASEPATH:-$PATH}"
use() { # each copy has its own home, npm folder and programs
  [ "$(uname)-${3##*.}" = Darwin-3340 ] && { SAMEHOME=1; export HOME="$REAL_HOME"; } # launchd's own home is the machine's
  W="$(dirname "$R")/w/$1"; mkdir -p "$W/home"; [ "${SAMEHOME:-}" ] || export HOME="$W/home"
  export NPM_CONFIG_PREFIX="$W/npm" PATH="$W/npm/bin:$HOME/.local/bin:$BASEPATH"
  [ -e "$W/ok" ] || (cd "$W" && bash "$R/t/setup.sh" "$2" "0.1.0-alpha.${3#0.1.0-alpha.}" && touch ok) 2>&1 | grep -v '^sense-'
  pin; echo "##### $1: $(ouro-v2 --version) / ouro $(node -p "require('$W/npm/lib/node_modules/@ouro.bot/cli/package.json').version")"
}
model() { curl -s "http://127.0.0.1:$PORT/models" >/dev/null || { mkdir -p "$R/../w"; perl -MPOSIX -e 'setsid; exec @ARGV' python3 "$R/t/model.py" $PORT "$R/../w/model.jsonl" >"$R/../w/model.out" 2>&1 & sleep 2; }; }
bundle() { # bundle <agent> [extra python on d]
  B="$HOME/AgentBundles/$1.ouro"; A=$1; mkdir -p "$B/psyche" "$B/friends"
  python3 - "$B" "$1" "${2:-}" <<'P'
import json,sys
b,a,x=sys.argv[1:]
l={"provider":"github-copilot","model":"lived-in-model"}
d={"version":2,"enabled":True,"name":a,"outward":dict(l),"inner":dict(l),"autoUpdate":False,"sync":{"enabled":False},"phrases":{"thinking":["looking"],"followup":["back on this"]},"senses":{"cli":{"enabled":True}}}
exec(x)
json.dump(d,open(b+"/agent.json","w"),indent=1)
json.dump({"engine":"rust-v2","schemaRevision":1},open(b+"/bundle-meta.json","w"))
for n in ("SOUL","IDENTITY","LORE","TACIT","ASPIRATIONS"): open(f"{b}/psyche/{n}.md","w").write(f"# {n}\nMade up for a test.\n")
open(b+"/.gitignore","w").write("state/\n")
P
  echo "{\"token\":\"made-up\",\"base_url\":\"http://127.0.0.1:$PORT\"}" > "$HOME/cred.json"; chmod 600 "$HOME/cred.json"
}
run() { echo "\$ $*"; perl -e '$t=shift; $p=fork; if(!$p){setpgrp; exec @ARGV} $SIG{ALRM}=sub{print "[gave up after $t s]\n"; kill 9,-$p; exit 142}; alarm $t; waitpid $p,0; exit($?>>8)' "${T:-90}" "$@" 2>&1; echo "[exit $?]"; }
daemons() { ps -axo pid,ppid,pgid,tty,command | grep "[o]uro-v2" | cut -c1-260; }
keys() { # a keychain of this home's own; the newest release on a Mac uses the machine's real login keychain
  [ "${SAMEHOME:-}" ] && { security default-keychain; return; }
  if [ "$(uname)" = Darwin ]; then
    K="$HOME/Library/Keychains/login.keychain-db"; [ -e "$K" ] || { mkdir -p "$HOME/Library/Keychains" "$HOME/Library/Preferences"; security create-keychain -p x "$K"; security default-keychain -s "$K"; security login-keychain -s "$K"; security list-keychains -s "$K"; security set-keychain-settings "$K"; }
    security default-keychain
  else
    which secret-tool gnome-keyring-daemon >/dev/null || sudo apt-get update -qq; sudo apt-get install -qqy gnome-keyring libsecret-tools 2>&1 | tail -3
    export DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u)/bus" XDG_RUNTIME_DIR="/run/user/$(id -u)"
    pgrep -u "$(id -u)" gnome-keyring-d >/dev/null || echo -n x | HOME="$REAL_HOME" perl -MPOSIX -e 'setsid; exec @ARGV' gnome-keyring-daemon --unlock --components=secrets >/dev/null 2>&1
  fi
}
cred() { ouro-v2 auth --provider github-copilot --bundle "$HOME/AgentBundles/$1.ouro" --credential-file "$HOME/cred.json"; }
pidof_() { python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["pid"])' "$HOME/AgentBundles/$1.ouro/state/daemon.json" 2>/dev/null || echo none; }
alive() { kill -0 "$(pidof_ $1)" 2>/dev/null && echo "daemon $(pidof_ $1) RUNNING" || echo "daemon $(pidof_ $1) GONE"; }
jobs_() { if [ "$(uname)" = Darwin ]; then launchctl list | grep -i ouro; ls "$HOME/Library/LaunchAgents" 2>/dev/null; else systemctl --user list-units --all --no-legend 2>/dev/null | grep -i ouro; ls "$HOME/.config/systemd/user" 2>/dev/null; fi; true; }

pin() { # `ouro up` updates ouro from npm; hold it with ouro's own pin (what `ouro rollback` writes)
  local C V; V=$(node -p "require('$W/npm/lib/node_modules/@ouro.bot/cli/package.json').version"); C="$HOME/.ouro-cli"; mkdir -p "$C/versions/$V" "$C/bin"
  [ -e "$C/versions/$V/node_modules" ] || ln -s "$W/npm/lib/node_modules" "$C/versions/$V/node_modules"
  ln -sfn "$C/versions/$V" "$C/CurrentVersion"; echo "{\"schemaVersion\":1,\"mode\":\"pinned\",\"targetVersion\":\"$V\",\"pinnedAt\":\"$(date -u +%Y-%m-%dT%H:%M:%SZ)\"}" > "$C/version-intent.json"; }
hosts() { (cd "$R" && bash t/net.sh "$@"); CA="$(cd "$R/../w/ca" && pwd)"; export CA NODE_EXTRA_CA_CERTS="$CA/ca.pem"; }
which_() { echo "STILL $(ouro-v2 --version) / $(ouro --version 2>&1 | tail -1)"; }
said() { grep -v 'update check\|npm registry\|if it stays\|^local_time\|^sense: cli\|^trust:\|^</turn_context'; }
