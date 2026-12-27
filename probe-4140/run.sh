#!/bin/bash
# usage: run.sh <swap>
set -u
here=$(cd "$(dirname "$0")" && pwd); swap=$1; id=bot.ouro.probe.$swap
w=$HOME/probe/$swap; i=$w/install; mkdir -p "$i"
clang -framework ApplicationServices -o "$w/ask" "$here/ask.c" || exit 1
req="designated => identifier \"$id\""
for b in 1 2 3; do
  clang -DBUILD="\"build $b\"" -o "$w/v$b" "$here/host.c" || exit 1
  codesign -f -s - -i "$id" -r="$req" "$w/v$b"
done
cp "$w/v1" "$i/ouro"
csreq -r="identifier \"$id\"" -b "$w/req.bin"; hex=$(xxd -p "$w/req.bin" | tr -d '\n')
user="$HOME/Library/Application Support/com.apple.TCC/TCC.db"; sys="/Library/Application Support/com.apple.TCC/TCC.db"
grant() { sudo sqlite3 "$1" "insert or replace into access (service,client,client_type,auth_value,auth_reason,auth_version,csreq,indirect_object_identifier_type,indirect_object_identifier,flags) values ('$2','$i/ouro',1,2,3,1,X'$hex',$3,'$4',0)"; }
if [ "$swap" != ungranted ]; then
  grant "$user" kTCCServiceAppleEvents 0 com.apple.finder
  for s in SystemPolicyAllFiles Accessibility ScreenCapture; do grant "$sys" kTCCService$s 0 UNUSED; done
fi
sudo killall tccd 2>/dev/null; killall tccd 2>/dev/null
cat > "$w/a.plist" <<P
<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Label</key><string>$id</string>
<key>ProgramArguments</key><array><string>$i/ouro</string><string>$w</string><string>$here/job.sh</string></array>
<key>KeepAlive</key><true/><key>RunAtLoad</key><true/><key>ThrottleInterval</key><integer>1</integer><key>AbandonProcessGroup</key><true/></dict></plist>
P
launchctl bootstrap "gui/$(id -u)" "$w/a.plist"
start() { echo "$1" > "$w/start"; sleep 2; }
ask() { echo "--- $swap: job started on $1, $2"; touch "$w/ask-$1-$n"; for _ in $(seq 60); do [ -e "$w/said-$1-$n" ] && break; sleep 0.5; done; cat "$w/said-$1-$n" 2>/dev/null || echo "no answer"; n=$((n+1)); }
n=1
replace() { # new build
  new=$i/.staged; cp "$w/$1" "$new"; mkdir -p "$i/.previous"
  case $swap in
    move|ungranted) mv "$i/ouro" "$i/.ouro.bak"; mv "$new" "$i/ouro"; mv "$i/.ouro.bak" "$i/.previous/ouro";;
    copy) cp -p "$i/ouro" "$i/.previous/.new"; mv -f "$i/.previous/.new" "$i/.previous/ouro"; mv -f "$new" "$i/ouro";;
    clone) cp -c "$i/ouro" "$i/.previous/.new"; mv -f "$i/.previous/.new" "$i/.previous/ouro"; mv -f "$new" "$i/ouro";;
    link) ln -f "$i/ouro" "$i/.previous/ouro"; mv -f "$new" "$i/ouro";;
    unlink) cp -p "$i/ouro" "$i/.previous/ouro.new"; mv -f "$i/.previous/ouro.new" "$i/.previous/ouro"; mv "$i/ouro" "$i/.ouro.bak"; mv "$new" "$i/ouro"; rm "$i/.ouro.bak";;
  esac; }
restart() { launchctl kickstart -k "gui/$(id -u)/$id"; sleep 3; }
start one; ask one "before any update"
replace v2; ask one "files replaced, daemon not restarted"
restart; ask one "daemon restarted"
start two; ask two "after the update"
sudo killall tccd 2>/dev/null; killall tccd 2>/dev/null; sleep 1; ask one "with tccd restarted too"
replace v3; restart; ask one "two updates on"; ask two "one update on"
log show --last 3m --style compact --predicate 'subsystem == "com.apple.TCC" AND eventMessage CONTAINS "AttributionChain"' 2>/dev/null | grep -F "$id" | grep -o 'AttributionChain.*' | sort | uniq -c | sort -rn | cut -c1-700 | head -12
launchctl bootout "gui/$(id -u)/$id"; pkill -f "$here/job.sh"
true
