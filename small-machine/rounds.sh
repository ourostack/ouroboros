# rounds.sh <MB available> <round>: plain 3159 and all fixes, one after the other, on this one machine. The pass mark is in line.py.
cd "$(dirname "$0")"
o="base all"; [ $(($2 % 2)) = 0 ] && o="all base" # neither always goes first
for v in $o; do f=g$1-$v$2; TARGET=$1 bash run.sh $v $f > $f.txt 2>&1; python3 line.py $f $1 $v | tee -a lines.txt "$GITHUB_STEP_SUMMARY"; done; exit 0
