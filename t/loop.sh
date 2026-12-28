#!/bin/bash
# Runs t/cmd/<name>/<n>.sh in order as they are pushed, and pushes what each printed.
N=$1; LAST=0; END=$((SECONDS+${2:-6000})); OUT="$PWD/../out-$N"
git config --global user.name probe; git config --global user.email probe@example.test
git clone -q --depth 1 "$(git remote get-url origin)" "$OUT" 2>/dev/null || true
AUTH="$(git config --get http.https://github.com/.extraheader)"
git -C "$OUT" config http.https://github.com/.extraheader "$AUTH"
git -C "$OUT" switch -q --orphan "probe/4603-out-$N"
echo up > "$OUT/up"; (cd "$OUT" && git add -A && git commit -qm "out" && git push -qf origin HEAD)
while [ $SECONDS -lt $END ]; do
  git fetch -q origin "$GITHUB_REF_NAME" && git reset -q --hard FETCH_HEAD
  [ -e "t/cmd/$N/stop" ] && exit 0
  F="t/cmd/$N/$((LAST+1)).sh"
  if [ -e "$F" ]; then LAST=$((LAST+1)); echo "##[group]$F"
    perl -e 'alarm shift; exec @ARGV' 900 bash "$F" > "$OUT/$LAST.log" 2>&1 </dev/null; echo "exit $?" >> "$OUT/$LAST.log"
    cat "$OUT/$LAST.log"; echo "##[endgroup]"
    (cd "$OUT" && git add -A && git commit -qm "out $LAST" && git push -q origin HEAD)
  else sleep 8; fi
done
