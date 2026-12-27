#!/bin/sh
# Tries one idea at a time on Desk's second start, three times each; prints MB of own memory.
b=/desk/mcp/bootstrap.cjs; f=/desk/mcp/src/runtime/bootstrap.js
sed -i 's/const archiveEntries = archiveBytes === undefined ? undefined : readRuntimeArchiveEntries(archiveBytes, errors)/const archiveEntries = process.env.NOUNPACK || archiveBytes === undefined ? undefined : readRuntimeArchiveEntries(archiveBytes, errors)/' $f
grep -c NOUNPACK $f
node /t/run.mjs /desk/mcp /tmp/a.log >/dev/null; mkdir /tmp/keep; cp -a /tmp/h-*/.cache /tmp/keep/; export DESK_KEEP=/tmp/keep/.cache
go() { n=$1; for i in 1 2 3; do VENV=$2 node /t/run.mjs /desk/mcp /tmp/b.log > /tmp/saves; node -e '
const t=require("fs").readFileSync("/tmp/b.log","utf8"),j=JSON.parse(t.slice(t.lastIndexOf("\n{")));const g=k=>Object.entries(j).find(([x])=>x.includes(k))?.[1];const i=g("node index.js"),s=g("sync-push");
console.log("RESULT",process.argv[1].padEnd(10),"server peak",i.own,"at",i.at,"idle",j.idle.own,"end",j.end.own,"push",s?.own,"all",j.all.own,"saves",require("fs").readFileSync("/tmp/saves","utf8").trim().split("\n").length-1)' $n; rm -rf /tmp/h-*; done; }
go base '{}'
go nounpack '{"NOUNPACK":"1"}'
go arena1 '{"MALLOC_ARENA_MAX":"1"}'
go trim '{"MALLOC_TRIM_THRESHOLD_":"131072","MALLOC_MMAP_THRESHOLD_":"65536"}'
go both '{"NOUNPACK":"1","MALLOC_ARENA_MAX":"1","MALLOC_TRIM_THRESHOLD_":"131072"}'
sed -i 's/--max-semi-space-size=4/--max-semi-space-size=1/' $b
go semi1 '{}'
sed -i 's/"--max-semi-space-size=1"/"--max-semi-space-size=1","--optimize-for-size"/' $b
go optsize '{}'
go everything '{"NOUNPACK":"1","MALLOC_ARENA_MAX":"1","MALLOC_TRIM_THRESHOLD_":"131072"}'
