#!/bin/sh
# Installs the Find My reader for the account whose Apple ID friends share with.
# That account must be logged in, and off the display unless the agent runs in it.
#   install.sh <account>, run as the account the agent runs in: the reader answers no other.
# macOS ties the reader's Accessibility grant to its signature, so it is
# signed with one self-signed identity, made on the first install and kept root-only in
# /var/root/ouro: a rebuild keeps the grant. Lose that identity and it must be granted again.
set -eu
account=${1:?usage: install.sh <account>}
here=$(cd "$(dirname "$0")" && pwd)
uid=$(id -u "$account")
dir=/usr/local/libexec/ouro-find-my
bin=$dir/ouro-find-my
label=bot.ouro.find-my
socket=/Users/Shared/$label.sock # READER_SOCKET in src/find_my.rs
# In the account's own folder: /Library/LaunchAgents would load it in every session.
plist=$(dscl . -read "/Users/$account" NFSHomeDirectory | cut -d" " -f2)/Library/LaunchAgents/$label.plist

sudo -n install -d -m 755 /usr/local/libexec "$dir"
if ! cmp -s "$here/ouro-find-my.swift" "$dir/ouro-find-my.swift"; then
  build=$(mktemp -d)
  swiftc -O "$here/ouro-find-my.swift" -o "$build/ouro-find-my"
  sudo -n sh -s "$build/ouro-find-my" "$label" <<'SIGN'
set -eu
umask 077
mkdir -p /var/root/ouro
cd /var/root/ouro
key=find-my-signing.pem
if ! [ -s "$key" ]; then
  openssl req -x509 -newkey rsa:2048 -nodes -days 7300 -subj "/CN=Ouro Find My reader" \
    -addext keyUsage=critical,digitalSignature -addext extendedKeyUsage=critical,codeSigning \
    -keyout "$key.new" -out "$key.crt" 2>/dev/null
  cat "$key.crt" >>"$key.new" && rm "$key.crt" && mv "$key.new" "$key"
fi
# A keychain for this one signature, gone when it is made.
work=$(mktemp -d)
trap 'security delete-keychain "$work/k.keychain" 2>/dev/null; rm -rf "$work"' EXIT
pass=$(openssl rand -hex 16)
openssl pkcs12 -export -in "$key" -out "$work/id.p12" -passout "pass:$pass" -legacy 2>/dev/null ||
  openssl pkcs12 -export -in "$key" -out "$work/id.p12" -passout "pass:$pass"
security create-keychain -p "$pass" "$work/k.keychain"
security unlock-keychain -p "$pass" "$work/k.keychain"
security import "$work/id.p12" -k "$work/k.keychain" -P "$pass" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple: -s -k "$pass" "$work/k.keychain" >/dev/null
hash=$(openssl x509 -in "$key" -noout -fingerprint -sha1 | cut -d= -f2 | tr -d :)
codesign --force --keychain "$work/k.keychain" --sign "$hash" --identifier "$2" "$1"
SIGN
  sudo -n install -o root -g wheel -m 755 "$build/ouro-find-my" "$bin"
  sudo -n install -o root -g wheel -m 644 "$here/ouro-find-my.swift" "$dir/ouro-find-my.swift"
  rm -r "$build"
  echo "built the reader; on a first install, add ouro-find-my for Find My, Always, in $account's System Settings > Privacy & Security > System & App Protection Override (Accessibility before macOS 27)"
fi

sudo -n -u "$account" mkdir -p "$(dirname "$plist")"
sudo -n -u "$account" tee "$plist" >/dev/null <<P
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$bin</string><string>--for</string><string>$(id -u)</string></array>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>ProcessType</key><string>Interactive</string>
  <key>inetdCompatibility</key><dict><key>Wait</key><false/></dict>
  <key>Sockets</key><dict><key>request</key><dict>
    <key>SockPathName</key><string>$socket</string>
    <key>SockPathMode</key><integer>432</integer>
    <key>SockPathGroup</key><integer>$(id -g "$account")</integer>
  </dict></dict>
</dict></plist>
P
sudo -n launchctl bootout "gui/$uid/$label" 2>/dev/null || true
# bootout can return before the job is gone, and bootstrap then fails.
for _ in 1 2 3 4 5 6 7 8 9 10; do
  sudo -n launchctl print "gui/$uid/$label" >/dev/null 2>&1 || break
  sleep 1
done
sudo -n launchctl bootstrap "gui/$uid" "$plist"
echo "the reader is listening on $socket, where sense-imessage looks for it"
