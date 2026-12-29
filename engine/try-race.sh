# Each opener, waiting for the disk or not: how many of 30 runs fail.
T=$(sed -n '/barrier.wait/,$!p' crates/ouro-arc/tests/store.rs | grep -o '^fn [a-z_0-9]*' | tail -1 | cut -c4-)
echo "RESULT test $T"
cp crates/ouro-arc/src/store.rs base.rs
for opener in new old; do for sync in OFF FULL; do
  cp base.rs crates/ouro-arc/src/store.rs
  [ $opener = old ] && $PY old-race.py
  perl -pi -e "s/^            \"OFF\",/            \"$sync\",/" crates/ouro-arc/src/store.rs
  if ! cargo test -q -p ouro-arc --test ouro-arc --locked --no-run; then echo "RESULT $opener $sync did not build"; continue; fi
  failed=0; start=$SECONDS
  for i in $(seq 30); do
    cargo test -q -p ouro-arc --test ouro-arc --locked -- --exact store::$T > out.txt 2>&1 || { failed=$((failed+1)); grep -m1 'failed to\|panicked' -A1 out.txt | cut -c1-300; }
  done
  echo "RESULT $opener $sync failed $failed of 30, $((SECONDS-start)) s"
done; done
