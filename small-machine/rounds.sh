# rounds.sh <MB available> <round>: the released version exactly as published, on this one machine. The pass mark is in line.py.
cd "$(dirname "$0")"
v=release; f=g$1-v$2-$3; CHAT=$3 TARGET=$1 bash run.sh $v $f > $f.txt 2>&1; python3 line.py $f $1 $v | tee -a lines.txt "$GITHUB_STEP_SUMMARY"; exit 0
