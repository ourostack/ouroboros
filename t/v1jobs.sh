L=../w/model.jsonl
ps_() { D_=$(systemctl --user show ouro -p MainPID --value); echo "   daemon $D_; worker process: $(pgrep -f '[a]gent-entry.js' | tr '\n' ' '); node processes in the service: $(systemctl --user status ouro --no-pager 2>/dev/null | grep -c 'node \|/node ') using $(systemctl --user show ouro -p MemoryCurrent --value | awk '{print int($1/1048576)}') MB; mark $(ls "$B/state/job-in-daemon" 2>/dev/null || echo no)"; }
asked() { python3 -c 'import json,sys
n=[json.loads(l) for l in open(sys.argv[1])]; n=[d for d in n if sys.argv[2] in d["text"]]
print("   model asked about",sys.argv[2],len(n),"times",[(d["role"],d["tools"].count("rest"),d["tools"].count("settle")) for d in n][:6])' $L "$1"; }
upto() { for i in $(seq 40); do grep -q "$1" $L && { echo "   $1 reached the model after about $i s"; return; }; sleep 1; done; echo "   $1 NOT at the model after 40 s"; }
job() { ouro msg --to "$A" --why "a test" --from relay "$1" 2>&1 | tail -1; }
before() { echo "== $*"; ps_; }
before "a job, and a chat during it"; job "SLOW 25 JOBONE"; upto JOBONE; ps_; S=$(date +%s); T=60 run python3 t/say.py "$A" own "CHATDURING please" | grep -v ^mcp; echo "   chat took $(($(date +%s)-S)) s"; ps_; sleep 28; ps_; asked JOBONE; asked CHATDURING
before "a job that fails, then one that works"; job "FAILJOB JOBTWO"; upto JOBTWO; sleep 12; ps_; job "JOBTHREE"; upto JOBTHREE; sleep 5; ps_; asked JOBTWO; asked JOBTHREE
T=40 run python3 t/say.py "$A" own "CHATAFTERFAIL" | grep -v ^mcp
before "stop during a job"; job "SLOW 40 JOBFOUR"; upto JOBFOUR; ps_; S=$(date +%s); T=100 run ouro stop | tail -3; echo "   stop took $(($(date +%s)-S)) s"; ps_; pgrep -fa 'daemon-entry|agent-entry' | cut -c1-150; T=200 run ouro up --no-repair | tail -2; sleep 45; ps_; asked JOBFOUR
before "the daemon is killed during a job"; job "SLOW 40 JOBFIVE"; upto JOBFIVE; ps_; kill -9 "$(systemctl --user show ouro -p MainPID --value)"; for i in $(seq 60); do sleep 1; ouro status 2>/dev/null | grep -q '●  running' && break; done; echo "   daemon back after about $i s"; ps_; for i in 1 2 3 4 5 6 7 8; do sleep 8; ps_; done; asked JOBFIVE
before "the job after the crash"; job "SLOW 12 JOBSIX"; upto JOBSIX; ps_; sleep 16; ps_; asked JOBSIX
before "the one after that"; job "SLOW 12 JOBSEVEN"; upto JOBSEVEN; ps_; sleep 16; ps_; T=40 run python3 t/say.py "$A" own "CHATLAST" | grep -v ^mcp
journalctl --user -u ouro --no-pager -n 6000 -o cat | grep "WARN\|ERROR" | grep -v "Sentinel\|sentinel\|agent-home\|phrase pools\|runtime credentials" | cut -c1-330 | sort | sed 's/^[0-9:]* //' | uniq -c | sort -rn | head -14
