# net.sh <hosts...>: make a certificate authority for this machine, serve the hosts, and point them here
W=$(cd "$(dirname "$0")/../.." && pwd)/w; mkdir -p "$W/ca"; cd "$W/ca"
O=openssl; [ -x /opt/homebrew/opt/openssl@3/bin/openssl ] && O=/opt/homebrew/opt/openssl@3/bin/openssl
[ -e real.pem ] || curl -fsS -o real.pem https://letsencrypt.org/certs/isrgrootx1.pem
if [ ! -e ca.pem ]; then
printf '[req]\nstring_mask=default\nprompt=no\ndistinguished_name=d\nx509_extensions=v\n[d]\nC=US\nO=Internet Security Research Group\nCN=ISRG Root X1\n[v]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n' > ca.cnf
$O req -x509 -newkey rsa:4096 -nodes -sha256 -days 30 -keyout ca.key -out ca.pem -config ca.cnf 2>/dev/null; $O genrsa -out leaf.key 2048 2>/dev/null; fi
printf '%s\n' "$@" >> hosts; sort -u hosts -o hosts; SAN=$(sed 's/^/DNS:/' hosts | paste -sd, -)
$O req -new -key leaf.key -subj "/CN=stand-in" -out leaf.csr 2>/dev/null
printf "subjectAltName=$SAN\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n" > leaf.ext
$O x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 30 -sha256 -extfile leaf.ext -out leaf1.pem 2>/dev/null; cat leaf1.pem ca.pem > leaf.pem
for h in "$@"; do grep -q "127.0.0.1 $h\$" /etc/hosts || echo "127.0.0.1 $h" | sudo tee -a /etc/hosts >/dev/null; done
sudo pkill -f t/net.py; sleep 1
sudo perl -MPOSIX -e 'exit if fork; setsid; exec @ARGV' python3 "$OLDPWD/$(dirname "$0")/net.py" "$W" >"$W/net.out" 2>&1; sleep 2; cat "$W/net.out"
