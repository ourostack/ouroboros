#!/bin/sh
# Tries one idea at a time on Desk's second start, three times each; prints MB of own memory.
b=/desk/mcp/idle-proxy.cjs; f=/desk/mcp/src/runtime/bootstrap.js
sed -i 's/const archiveEntries = archiveBytes === undefined ? undefined : readRuntimeArchiveEntries(archiveBytes, errors)/const archiveEntries = process.env.NOUNPACK || archiveBytes === undefined ? undefined : readRuntimeArchiveEntries(archiveBytes, errors)/' $f
grep -c NOUNPACK $f
node /t/run.mjs /desk/mcp /tmp/a.log >/dev/null; mkdir /tmp/keep; cp -a /tmp/h-*/.cache /tmp/keep/; export DESK_KEEP=/tmp/keep/.cache
go() { n=$1; for i in 1 2 3; do VENV=$2 node /t/run.mjs /desk/mcp /tmp/b.log > /tmp/saves; node -e '
const j=JSON.parse(require("fs").readFileSync("/tmp/b.log.json","utf8"));const g=k=>Object.entries(j).find(([x])=>x.includes(k))?.[1];const i=g("node index.js"),s=g("sync-push");
console.log("RESULT",process.argv[1].padEnd(10),"server peak",i.own,"at",i.at,"idle",j.idle.own,"end",j.end.own,"push",s?.own,"all",j.all.own,"saves",require("fs").readFileSync("/tmp/saves","utf8").trim().split("\n").length-1)' $n; rm -rf /tmp/h-*; done; }
M='"MALLOC_ARENA_MAX":"1","MALLOC_TRIM_THRESHOLD_":"131072"'
flags() { sed -i "s/\"--max-semi-space-size=4\"/$1/" $b; grep -c -- "$1" $b; }
case $1 in
base) go base '{}';; nounpack) go nounpack '{"NOUNPACK":"1"}';; arena1) go arena1 '{"MALLOC_ARENA_MAX":"1"}';; arena2) go arena2 '{"MALLOC_ARENA_MAX":"2"}';;
trim) go trim '{"MALLOC_TRIM_THRESHOLD_":"131072"}';; both) go both "{\"NOUNPACK\":\"1\",$M}";;
semi1) flags '"--max-semi-space-size=1"'; go semi1 '{}';;
optsize) flags '"--max-semi-space-size=1","--optimize-for-size"'; go optsize '{}';;
everything) flags '"--max-semi-space-size=1","--optimize-for-size"'; go everything "{\"NOUNPACK\":\"1\",$M}";;
esac
