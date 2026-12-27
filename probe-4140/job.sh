# A background job: answers each request with what macOS allows it.
d=$1; name=$2
while :; do
  for r in "$d"/ask-"$name"-*; do
    [ -e "$r" ] || continue
    out="$d/said-${r##*/ask-}"
    { "$d/ask"; perl -e 'alarm 8; exec @ARGV' osascript -e 'tell application "Finder" to get name' 2>&1; echo "event exit $?"; } > "$out.part" 2>&1
    rm "$r"; mv "$out.part" "$out"
  done
  sleep 0.3
done
