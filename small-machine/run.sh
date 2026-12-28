# run3.sh <base|fix|all> <out>: the cold job on a real 1 GB machine without swap, with TARGET MB available when it is sent
cd "$(dirname "$0")"; X="limactl shell --workdir / small sudo docker"; O=/dev/shm/standin-$2; N=standin-$2; vm() { limactl shell --workdir / small "$@" </dev/null; }
vm sudo sh -c "rm -rf $O; mkdir -m 777 $O"; dev=$(vm sh -c 'lsblk -ndo PATH,TYPE | grep disk | cut -d" " -f1' | tr '\n\r' '  ')
$X rm -f $N >/dev/null 2>&1; T=""; for d in $dev; do T="$T --device-read-bps $d:40mb"; done
$X run -d --init --name $N --cap-add SYS_RESOURCE --cap-add IPC_LOCK --ulimit memlock=-1 --cpus=${CPUS:-0.5} -e CHAT=${CHAT:-writing} $T -v $O:/out ouro-standin:$1 node /t/job.cjs >/dev/null || exit 1
for i in $(seq 1 120); do $X exec $N test -e /out/ready 2>/dev/null && break; sleep 3; done
$X exec $N sh -c "head -c 72000000 /dev/urandom > /hot; sync"; vm sudo sh -c "sync; echo 3 > /proc/sys/vm/drop_caches"
$X exec -d $N sh -c "echo -900 > /proc/self/oom_score_adj; exec python3 /t/watch2.py ${TARGET:-522}"; sleep 8; vm sudo sh -c 'sync; echo 3 > /proc/sys/vm/drop_caches'
$X exec $N touch /out/go; $X wait $N; $X logs $N 2>&1 | cut -c1-260; rm -rf out-$2; mkdir -p out-$2; vm sh -c "cd $O && tar cf - ." | tar xf - -C out-$2; $X rm $N >/dev/null; vm sudo rm -rf $O; python3 sum2.py out-$2
