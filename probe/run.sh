#!/bin/bash
sw_vers; sysctl -n hw.ncpu; csrutil status; mdutil -s / /System/Volumes/Data
clang -framework CoreServices -undefined dynamic_lookup probe/label.c -o /tmp/label || exit 1
BB="$HOME/Library/Messages/Attachments/BlueBubbles"
dirs=("$BB" "$HOME/Library/labels" "$HOME/Documents/labels" "$HOME/Documents/labels.noindex" "/tmp/labels")
n=0
round(){ for d in "${dirs[@]}"; do mkdir -p "$d"; n=$((n+1)); f="$d/pic$n.png"; cp probe/pic.png "$f"; echo "[$1] $d: $(/tmp/label "$f" 2>&1)"; [ "$2" = x ] && xattr -l "$f"; done; }
echo "=== quiet"; round quiet x; round quiet
paused(){ echo "=== $1 paused 25s"; P=$(pgrep -x "$1"); echo "pids: $P"; [ -z "$P" ] && return
  for d in "${dirs[@]}"; do n=$((n+1)); f="$d/pic$n.png"; cp probe/pic.png "$f"
    sudo kill -STOP $P; (sleep 25; sudo kill -CONT $P) & 
    /tmp/label "$f" > /tmp/out 2>&1 & L=$!; sleep 6
    if kill -0 $L 2>/dev/null; then echo "[$1 paused] $d: STUCK after 6s"; [ "$d" = "$BB" ] && sudo sample $L 1 -mayDie 2>/dev/null | sed -n '/Call graph/,/Total number/p' | head -60; fi
    wait $L; echo "[$1 paused] $d: $(cat /tmp/out)"; sudo kill -CONT $P; wait; done; }
for s in mds mds_stores mdworker_shared corespotlightd metadata_framework; do paused $s; done
echo "=== excluded through VolumeConfiguration"
PL=/System/Volumes/Data/.Spotlight-V100/VolumeConfiguration.plist
sudo plutil -p $PL | head -20
sudo /usr/libexec/PlistBuddy -c "Add :Exclusions array" $PL; sudo /usr/libexec/PlistBuddy -c "Add :Exclusions: string $HOME/Library/Messages/Attachments" $PL
sudo launchctl kickstart -k system/com.apple.metadata.mds 2>&1 || sudo killall mds; sleep 20
sudo plutil -p $PL | head; round excluded; paused mds
echo "=== load"
for i in $(seq 1 400); do (while :; do :; done) & done
mkdir -p "$HOME/Documents/churn"; for w in 1 2 3 4 5 6 7 8; do (i=0; while :; do i=$((i+1)); head -c 4000 /dev/urandom | base64 > "$HOME/Documents/churn/$w-$i.txt"; done) & done
sleep 60; uptime
for r in 1 2 3 4 5 6; do round "load $r"; done; uptime; ps -Ao pcpu,comm -r | head -8
kill $(jobs -p) 2>/dev/null; pkill -P $$; exit 0
