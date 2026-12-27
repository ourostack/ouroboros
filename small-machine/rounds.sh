# rounds.sh <MB available> <rounds>: plain 3159 and all fixes in turn, on this one machine. Rules as in line.py: a stall = over 20 s between two looks;
# valid = both card steps saved, nothing killed for memory, recorder still going at 150 s. An invalid run counts for neither and isn't repeated here.
cd "$(dirname "$0")"
for i in $(seq 1 $2); do for v in base all; do f=g$1-$v$i; TARGET=$1 bash run.sh $v $f > $f.txt 2>&1; python3 line.py $f $1 $v "$(cut -d' ' -f1-3 /proc/loadavg)" | tee -a "$GITHUB_STEP_SUMMARY"; done; done; exit 0
