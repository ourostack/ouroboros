#!/bin/bash
# What a Mac does for one queued commit: builds its release for one target, and runs the lived-in gate where it can run the
# programs. See release_ahead.py. One Mac runs this for many commits, one after another, each as a user with nothing else on it.
#   release_ahead_macos.sh <target> <folder for the programs>
set -euo pipefail
TARGET="$1" TO="$2"
export RUSTFLAGS="-C debuginfo=0"
# Whether it's on main isn't known yet. Left unknown, it's written in once it is, and the gate's doctor doesn't call it red.
git update-ref -d refs/remotes/origin/main
read -ra BINS < engine/crates/ouro-core/release-binaries.txt
OUT="engine/target/$TARGET/release"
(
  cd engine
  # Here already, unless this commit changes the toolchain.
  rustup show active-toolchain || rustup toolchain install
  rustup target add "$TARGET"
  cargo build --release --locked --target "$TARGET" "${BINS[@]/#/--bin=}"
)
if [ "$TARGET" = aarch64-apple-darwin ]; then
  # Signed for real only once it's merged. Until then it's under the same rules with nobody's name on it, so the gate meets
  # what macOS refuses a hardened program.
  for b in "${BINS[@]}"; do
    ENTITLEMENTS=()
    if [ "$b" = ouro-v2 ]; then ENTITLEMENTS=(--entitlements engine/crates/ouro-cli/ouro-v2.entitlements); fi
    codesign --force --options runtime ${ENTITLEMENTS[@]+"${ENTITLEMENTS[@]}"} --identifier "bot.ouro.$b" --sign - "$OUT/$b"
  done
  test "$("$OUT/ouro-v2" --version)" = "ouro-v2 $OURO_V2_VERSION ($(git rev-parse HEAD))"
  "$OUT/ouro-v2" help --json | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["tool"]=="ouro-v2"'
  python3 engine/tools/lived-in/run_lived_in.py --mode strict --bin-dir "$OUT"
else
  # A Mac with an Apple chip can't run these, so only their kind is checked.
  for b in "${BINS[@]}"; do grep x86_64 <<< "$(file "$OUT/$b")"; done
fi
mkdir -p "$TO"
cp "${BINS[@]/#/$OUT/}" "$TO/"
