#!/bin/bash
# What a Mac does for one queued commit: builds its release for one target, and runs the lived-in gate where it can run the
# programs. See release_ahead.py. One Mac runs this for many commits, one after another, each as a user with nothing else on it.
#   release_ahead_macos.sh <target> <folder for the programs>
# It ends with 3 when the gate failed and 4 when cargo build did. release_ahead.py says so in the commit's check.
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
  cargo build --release --locked --target "$TARGET" "${BINS[@]/#/--bin=}" || exit 4
)
if [ "$TARGET" = aarch64-apple-darwin ]; then
  # Signed for real only once it's merged. Until then it's under the same rules with nobody's name on it, so the gate meets
  # what macOS refuses a hardened program.
  for b in "${BINS[@]}"; do
    ENTITLEMENTS=()
    if [ "$b" = ouro-v2 ]; then ENTITLEMENTS=(--entitlements engine/crates/ouro-cli/ouro-v2.entitlements); fi
    codesign --force --options runtime ${ENTITLEMENTS[@]+"${ENTITLEMENTS[@]}"} --identifier "bot.ouro.$b" --sign - "$OUT/$b"
  done
else
  for b in "${BINS[@]}"; do grep x86_64 <<< "$(file -b "$OUT/$b")"; done
fi
python3 engine/tools/package-release.py verify-binaries \
  --bin-dir "$OUT" --version "$OURO_V2_VERSION" --commit "$(git rev-parse HEAD)"
if [ "$TARGET" = aarch64-apple-darwin ]; then
  "$OUT/ouro-v2" help --json | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["tool"]=="ouro-v2"'
  python3 engine/tools/lived-in/run_lived_in.py --mode strict --bin-dir "$OUT" --summary "$HOME/gate.md" || exit 3
fi
mkdir -p "$TO"
cp "${BINS[@]/#/$OUT/}" "$TO/"
