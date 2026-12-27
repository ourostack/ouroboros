#!/bin/bash
# Scenarios J and L of main's gate, over a slow line: $1 names the build, $2 holds its binaries.
for s in 11 12 13 14 15 20; do
  SLOW_FETCH=$s PATH="$GITHUB_WORKSPACE/new/.github/probe/slow:$PATH" python3 old/engine/tools/lived-in/run_lived_in.py --scenario J --mode strict --bin-dir "$2" --output "/tmp/$1-$s.json" >/dev/null 2>"/tmp/$1-$s.log"
  code=$?
  python3 - "$1" "$s" "$code" <<'P'
import json,sys
n,s,c=sys.argv[1:]
try:
    card=json.load(open(f"/tmp/{n}-{s}.json")); r=card["scenarios"][0]
    bad=[k.get("name") for k in r.get("checks",[]) if not k.get("passed",k.get("ok"))]
    print(f"{n} daemon, fetch held {s}s: exit {c}, failed checks: {bad or 'none'}")
except Exception as e: print(n,s,c,repr(e)); print(open(f"/tmp/{n}-{s}.log").read()[-1500:])
P
done
exit 0
