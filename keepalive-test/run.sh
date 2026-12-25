#!/bin/bash
# keepalive-test/run.sh <silent|forgotten> <on|off> <broker>
# Does net.inet.tcp.always_keepalive, turned on while a connection is already open, make the Mac test it, and how soon does the
# program hear that the line is dead? off is the control: same cut, setting left off.
# silent: nothing the Mac sends arrives any more, and nothing says so. forgotten: the peer has dropped the connection, so it answers the
# next packet with a reset. No packet filter: turning pf on ends Network.framework connections at once, which hides the answer.
# Times are shortened. Before the change: idle limit 120 s, in place of 2 hours. After it: 10 s idle, every 5 s, dead after 3 unanswered.
cut=$1 setting=$2 host=$3 port=1883
say() { echo "$(python3 -c 'import datetime;print(datetime.datetime.now(datetime.timezone.utc).strftime("%H:%M:%S.%f")[:12])') RUN $*"; }
rows() { say "netstat: $1"; netstat -anv -p tcp | sed -n 2p; netstat -anv -p tcp | grep "\.$port "; }
wire() { sudo tcpdump -nn -S -tttt -r wire.pcap 2>/dev/null; }
cd "$(dirname "$0")" || exit 1
sw_vers; uname -v; sudo sysctl net.inet.tcp.keepidle=120000
swiftc -O peer.swift -o peer || exit 1
ip=$(python3 -c 'import socket,sys;print(socket.gethostbyname(sys.argv[1]))' "$host") || exit 1
dev=$(route -n get "$ip" | awk '/interface:/{print $2}') gw=$(route -n get "$ip" | awk '/gateway:/{print $2}'); me=$(ipconfig getifaddr "$dev")
say "cut $cut, setting $setting, peer $host $ip, interface $dev"
sudo tcpdump -i "$dev" -nn -S -U -w wire.pcap "tcp port $port" 2> tcpdump.log & sleep 3
mkfifo cmd; ./peer "$ip" $port < cmd > app.log & exec 3> cmd
for n in quiet pinged; do echo "open nw nw-$n" >&3; echo "open bsd bsd-$n" >&3; done
sleep 8; rows "opened, setting still off"
[ "$(grep -c 'received 4 bytes' app.log)" -ge 4 ] || { cat app.log; say "the peer did not accept all four connections"; exit 1; }
sudo sysctl net.inet.tcp.keepidle=10000 net.inet.tcp.keepintvl=5000 net.inet.tcp.keepcnt=3
[ "$setting" = off ] || sudo sysctl net.inet.tcp.always_keepalive=1
say "SETTING CHANGED"
echo "open nw nw-new" >&3; echo "open bsd bsd-new" >&3
# A second program, started after the change, in case a program reads the setting only once, when it starts.
mkfifo cmd2; ./peer "$ip" $port < cmd2 > app2.log & exec 4> cmd2
echo "open nw nw-freshprogram" >&4; echo "open bsd bsd-freshprogram" >&4
sleep 40; say "PINGING the two pinged connections, so data arrives on them after the change"
echo "ping nw-pinged" >&3; echo "ping bsd-pinged" >&3
sleep 110; rows "before the cut, quiet connections open for over 150 s"
if [ "$cut" = forgotten ]; then
  wire | sudo python3 forget.py "$me" "$ip" $port; say "CUT: the peer was made to forget every connection"
  sleep 90
else
  arp -n "$gw"; sudo arp -S "$gw" 02:00:00:00:00:01; say "CUT: everything the Mac sends goes to a machine that isn't there"
  sleep 90; rows "90 s after the cut"; sudo arp -d "$gw"; say "line restored, so the runner can report"
fi
rows "at the end"
sleep 3; sudo pkill tcpdump; sleep 1
echo "===== what the program heard"; cat app.log app2.log
echo "===== the wire"; wire
exec 3>&- 4>&-
exit 0
