#!/bin/bash
# What a Mac runs on one build of the merge queue: see queue_macos.py. One Mac runs this for many builds, one after another.
set -euo pipefail
# The tests at the end leave a login keychain of their own, so every build starts with a new, empty one, which is open once it's
# made. The old one is locked and moved, as those tests do it (ouro-vault/tests/keychain.rs): with its file only deleted, macOS
# went on asking for the old password (31 December 2026, #5604).
if [ "${RUNNER_ENVIRONMENT:-}" = github-hosted ]; then
  login="$(security login-keychain | tr -d '" ')"
  if [ -e "$login" ]; then
    security lock-keychain "$login"
    mv "$login" "$(mktemp -d)/"
  fi
  security create-keychain -p synthetic "$login"
  security set-keychain-settings "$login"
  security list-keychains -d user -s "$login"
  security default-keychain -d user -s "$login"
fi
cd engine
export RUSTFLAGS="-C debuginfo=0" OURO_SIM_SEEDS=16
# Most of the daemon's tests wait for a clock or another process, so a Mac's 3 processors sat idle at the default of 3 at once.
# 24 at once was no faster than 12 (28 Dec, #3074).
export RUST_TEST_THREADS=12
# engine/rust-toolchain.toml pins the exact toolchain and its components.
rustup show active-toolchain || rustup toolchain install
# PIECE is k/n: queue_macos.py cuts one build's tests into n pieces, so n Macs share them. The last piece is what isn't an ordinary
# test, and cargo-nextest cuts the rest by each test's name, so together the others run every one of them once. Without PIECE this
# runs them all.
piece="${PIECE:-}"
[ "$piece" != 1/1 ] || piece=  # one piece is all of them
if [ -n "$piece" ] && [ "${piece%/*}" != "${piece#*/}" ]; then
  cargo nextest run --workspace --locked --no-fail-fast --test-threads 12 --status-level fail --final-status-level fail \
    --partition "hash:${piece%/*}/$((${piece#*/} - 1))"
  exit
fi
cargo clippy --workspace --all-targets --locked -- -D warnings
if [ -n "$piece" ]; then
  cargo test --locked --workspace --doc
else
  cargo test --locked --workspace
fi
# Only this test uses SQLite's file layer that doesn't sync. A target of its own keeps that SQLite out of the other builds.
cargo --config 'env.LIBSQLITE3_FLAGS="-DSQLITE_NO_SYNC"' test --locked -p ouro-arc --target-dir target/arc-opening-no-sync \
  --test ouro-arc store::concurrent_open_on_fresh_database_never_fails_with_database_is_locked -- --ignored --exact
# The lived-in gate, as a release Mac runs it (release_ahead_macos.sh), but on the programs of a debug build, which take far less
# time to make. A change that fails only here would land, and then no release could be made until it's put right (#6164).
read -ra BINS < crates/ouro-core/release-binaries.txt
# Whether it's on main isn't known yet. Left unknown, the gate's doctor doesn't call it red.
if [ "${RUNNER_ENVIRONMENT:-}" = github-hosted ]; then git update-ref -d refs/remotes/origin/main; fi
cargo build --locked "${BINS[@]/#/--bin=}"
# With nobody's name, but under a release's rules, so the gate meets what macOS refuses a hardened program.
for b in "${BINS[@]}"; do
  entitlements=()
  if [ "$b" = ouro-v2 ]; then entitlements=(--entitlements crates/ouro-cli/ouro-v2.entitlements); fi
  codesign --force --options runtime ${entitlements[@]+"${entitlements[@]}"} --identifier "bot.ouro.$b" --sign - "target/debug/$b"
done
python3 tools/lived-in/run_lived_in.py --mode strict --bin-dir target/debug
# A daemon that starts after its login keychain was set aside. These replace the login keychain, so they go last.
cargo test -p ouro-daemon --locked sign_ins -- --ignored
cargo test -p ouro-vault --locked -- --ignored
