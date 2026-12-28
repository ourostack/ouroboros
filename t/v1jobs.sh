L=../w/model.jsonl
ps_() { D_=$(systemctl --user show ouro -p MainPID --value); echo "   daemon $D_; worker process: $(pgrep -f '[a]gent-entry.js' | tr '\n' ' '); node processes in the service: $(systemctl --user status ouro --no-pager 2>/dev/null | grep -c 'node \|/node ') using $(systemctl --user show ouro -p MemoryCurrent --value | awk '{print int($1/1048576)}') MB; mark $(ls "$B/state/job-in-daemon" 2>/dev/null || echo no)"; }
T0=$(date +%s)
asked() { python3 -c 'import json,sys
n=[json.loads(l) for l in open(sys.argv[1])]
print("   model requests whose newest job is",sys.argv[2],[(round(d["at"]-float(sys.argv[3])),d["role"]) for d in n if d["job"]==sys.argv[2]][:12])' $L "$1" $T0; }
upto() { for i in $(seq 40); do grep -q "$1" $L && { echo "   $1 reached the model after about $i s"; return; }; sleep 1; done; echo "   $1 NOT at the model after 40 s"; }
job() { ouro msg --to "$A" --why "a test" --from relay "$1" 2>&1 | tail -1; }
before() { echo "== $* (at $(($(date +%s)-T0)) s)"; ps_; }
kids() { systemctl --user status ouro --no-pager -l 2>/dev/null | grep "node\|[├└]" | sed "s|/home/runner/work/ouroboros/w/||g; s|/opt/hostedtoolcache/node/22.23.5/x64/bin/||g" | cut -c1-190; }
watch() { for i in $(seq $1); do sleep 5; ps_; done; }
python3 -c 'import json; print("tools", " ".join(x["function"]["name"] for x in json.load(open("../w/model.jsonl.tools"))))' | cut -c1-1500
before "a job that uses Desk, and a chat during it"; job "SLOW 20 JOBONE CALL desk_status {}"; upto JOBONE; ps_; kids; for i in 1 2 3; do S=$(date +%s%N); T=60 run python3 t/say.py "$A" own "CHATDURING$i please" | grep BACK; echo "   chat took $((($(date +%s%N)-S)/1000000)) ms"; done; ps_; sleep 24; ps_; asked JOBONE; grep -o '"role": "tool"[^}]*' $L | grep JOBONE | cut -c1-400 | head -3
before "stop during a job"; job "SLOW 40 JOBFOUR"; upto JOBFOUR; ps_; S=$(date +%s); T=100 run ouro stop | tail -3; echo "   stop took $(($(date +%s)-S)) s"; sleep 5; ps_; pgrep -fa 'daemon-entry|agent-entry' | cut -c1-150; T=200 run ouro up --no-repair | tail -2; watch 6; asked JOBFOUR
before "the daemon is killed during a job"; job "SLOW 40 JOBFIVE"; upto JOBFIVE; ps_; kill -9 "$(systemctl --user show ouro -p MainPID --value)"; echo "   killed at $(($(date +%s)-T0)) s"; for i in $(seq 40); do sleep 1; python3 t/say.py "$A" own "CHATBACK" 2>/dev/null | grep -q "BACK: HEARD" && break; done; echo "   chat answered again at $(($(date +%s)-T0)) s"; watch 6; asked JOBFIVE
before "the job after the crash"; job "SLOW 12 JOBSIX"; upto JOBSIX; ps_; watch 7; asked JOBSIX
before "the one after that"; job "SLOW 12 JOBSEVEN"; upto JOBSEVEN; ps_; watch 5; asked JOBSEVEN
before "and one more"; job "SLOW 12 JOBEIGHT"; upto JOBEIGHT; ps_; watch 4; asked JOBEIGHT; kids
before "a job that fails, then one that works"; job "JOBTWO"; upto JOBTWO; sleep 12; ps_; job "JOBTHREE"; upto JOBTHREE; watch 2; asked JOBTWO; asked JOBTHREE
T=40 run python3 t/say.py "$A" own "CHATLAST" | grep -v ^mcp
journalctl --user -u ouro --no-pager -n 6000 -o cat --since "@$T0" | grep "WARN\|ERROR" | grep -v "entinel\|agent-home\|phrase pools\|runtime credentials\|context window" | cut -c1-330 | head -24
