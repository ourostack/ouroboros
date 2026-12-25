#!/bin/bash
# keepalive-test/run.sh <reset|drop|control> <broker>
# Does net.inet.tcp.always_keepalive, turned on while a connection is already open, make the Mac test it, and how soon does the
# program hear that the line is dead? control leaves the setting off and cuts the line the same way as drop.
# Times are shortened for the test: first probe after 10 s idle, then every 5 s, dead after 3 unanswered.
mode=$1 host=$2 port=1883
say() { echo "$(python3 -c 'import datetime;print(datetime.datetime.now(datetime.timezone.utc).strftime("%H:%M:%S.%f")[:12])') RUN $*"; }
rows() { say "netstat: $1"; netstat -anv -p tcp | sed -n 2p; netstat -anv -p tcp | grep "\.$port "; }
cd "$(dirname "$0")" || exit 1
sw_vers; uname -v; sysctl net.inet.tcp.always_keepalive net.inet.tcp.keepidle net.inet.tcp.keepintvl net.inet.tcp.keepcnt
swiftc -O peer.swift -o peer || exit 1
ip=$(python3 -c 'import socket,sys;print(socket.gethostbyname(sys.argv[1]))' "$host") || exit 1
dev=$(route -n get "$ip" | awk '/interface:/{print $2}')
say "mode $mode, peer $host $ip, interface $dev"
mkfifo cmd; ./peer "$ip" $port < cmd > app.log & exec 3> cmd
for n in quiet pinged; do echo "open nw nw-$n" >&3; echo "open bsd bsd-$n" >&3; done
sleep 8; rows "opened before the setting changes, before any capture or filter"
[ "$(grep -c 'received 4 bytes' app.log)" -ge 4 ] || { cat app.log; say "the peer did not accept all four connections"; exit 1; }
sudo tcpdump -i "$dev" -nn -S -U -w wire.pcap "tcp port $port" 2> tcpdump.log & sleep 3
rows "with the capture running"
sudo sysctl net.inet.tcp.keepidle=10000 net.inet.tcp.keepintvl=5000 net.inet.tcp.keepcnt=3
[ "$mode" = control ] || sudo sysctl net.inet.tcp.always_keepalive=1
say "SETTING CHANGED"
echo "open nw nw-new" >&3; echo "open bsd bsd-new" >&3
sleep 40; say "PINGING the two pinged connections, so data arrives on them after the change"
echo "ping nw-pinged" >&3; echo "ping bsd-pinged" >&3
sleep 40; rows "before the line is cut"
if [ "$mode" = reset ]; then
  printf 'block return-rst out quick proto tcp from any to any port %s\nblock drop in quick proto tcp from any port %s to any\n' $port $port > cut.conf
else
  printf 'block drop quick proto tcp from any to any port %s\nblock drop quick proto tcp from any port %s to any\n' $port $port > cut.conf
fi
sudo pfctl -f cut.conf 2>/dev/null; sudo pfctl -e 2>/dev/null; say "LINE CUT ($mode)"
sleep 90; rows "90 s after the cut"; sudo pfctl -s rules -v 2>/dev/null
say "PINGING everything once, to show the cut is real on each kind of connection"
for n in quiet pinged new; do echo "ping nw-$n" >&3; echo "ping bsd-$n" >&3; done
sleep 30; rows "at the end"
sudo pkill tcpdump; sleep 1
echo "===== what the program heard"; cat app.log
echo "===== the wire"; sudo tcpdump -nn -S -tttt -r wire.pcap 2>/dev/null
exec 3>&-
exit 0
