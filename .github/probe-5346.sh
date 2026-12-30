set -eu
export PROBE_DIR="$RUNNER_TEMP/probe-$1"
step() { PROBE_PHASE=$1 cargo test -q -p ouro-hands --test ouro-hands clock_probe -- --ignored --nocapture; }
forward() {
  if [ "$(uname)" = Darwin ]; then sudo date -u "$(date -u -v+20d +%m%d%H%M%Y.%S)"; else sudo date -u -s "$(date -u -d '+20 days' '+%F %T')"; fi
}
back() {
  if [ "$(uname)" = Darwin ]; then sudo date -u "$(date -u -v-20d +%m%d%H%M%Y.%S)"; else sudo date -u -s "$(date -u -d '-20 days' '+%F %T')"; fi
}
if [ "$(uname)" = Darwin ]; then sudo systemsetup -setusingnetworktime off || true; else sudo timedatectl set-ntp false || true; sudo systemctl stop chrony || true; fi
step start
if [ "$1" = zone ]; then
  if [ "$(uname)" = Darwin ]; then sudo ln -sf /usr/share/zoneinfo/Asia/Tokyo /etc/localtime; else sudo timedatectl set-timezone Asia/Tokyo; fi
  date
  step look
  step end
else
  forward
  step look
  step end
  forward
  step judge
  back
  back
fi
