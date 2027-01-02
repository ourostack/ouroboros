#!/bin/bash
# What a Mac runs on one build of the merge queue: see queue_macos.py. One Mac runs this for many builds, one after another.
set -euo pipefail
# The keychain tests leave a login keychain of their own, so every build starts with a new, empty one, which is open once it's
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
# A Mac builds one change after another, so what the last build left saves the next about 30% of its compiling (2 January 2027,
# #6323). engine/Cargo.toml turns this off for everybody else, to save disk.
export CARGO_INCREMENTAL=1
# Most of the daemon's tests wait for a clock or another process, so a Mac's 3 processors sat idle at the default of 3 at once.
# 24 at once was no faster than 12 (28 Dec, #3074).
export RUST_TEST_THREADS=12
# engine/rust-toolchain.toml pins the exact toolchain and its components.
rustup show active-toolchain || rustup toolchain install
# PIECE is k/n: queue_macos.py cuts one build's tests into n pieces, so n Macs share them. cargo-nextest cuts the ordinary tests by
# each test's name, so together the others run every one of them once. The last piece is the lived-in gate alone, which waits five
# minutes for an agent's own clocks. Piece 0 only compiles what the others test. What else isn't an ordinary test goes to the pieces whose ordinary
# tests took the least time in all on 2 January 2027 (#6323). Without PIECE this runs it all, and needs cargo-nextest as well.
# Clippy for a Mac isn't here: Linux runs it on the same build (rust-v2.yml's mac-code, #6323).
doc_tests() { cargo test --locked --workspace --doc; }
# Only this test uses SQLite's file layer that doesn't sync. A target of its own keeps that SQLite out of the other builds.
sqlite_test() {
  cargo --config 'env.LIBSQLITE3_FLAGS="-DSQLITE_NO_SYNC"' test --locked -p ouro-arc --target-dir target/arc-opening-no-sync \
    --test ouro-arc store::concurrent_open_on_fresh_database_never_fails_with_database_is_locked -- --ignored --exact
}
# A daemon that starts after its login keychain was set aside. These replace the login keychain, so they go last, one at a time.
keychain_tests() {
  cargo nextest run --workspace --locked --no-fail-fast --test-threads 1 --status-level fail --final-status-level fail --run-ignored only \
    -E 'package(ouro-daemon) & test(/^sign_ins::/) | package(ouro-vault)'
}
# The lived-in gate, as a release Mac runs it (release_ahead_macos.sh), but on the programs of a debug build, which take far less
# time to make. A change that fails only here would land, and then no release could be made until it's put right (#6164).
gate() {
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
}
piece="${PIECE:-}"
if [ -z "$piece" ] || [ "$piece" = 1/1 ]; then  # one piece is all of them
  cargo test --locked --workspace
  sqlite_test
  gate
  keychain_tests
elif [ "${piece%/*}" = 0 ]; then
  cargo nextest run --workspace --locked --no-run
elif [ "${piece%/*}" = "${piece#*/}" ]; then
  gate
else
  # nextest's summary lists the failures and every test that took over a minute, so slow tests are named in the log (#6323).
  cargo nextest run --workspace --locked --no-fail-fast --test-threads 12 --status-level fail --final-status-level slow \
    --partition "hash:${piece%/*}/$((${piece#*/} - 1))"
  case "${piece%/*}" in
    4) keychain_tests ;;
    5)
      sqlite_test
      doc_tests
      ;;
  esac
fi
