#!/bin/bash
# What a Mac runs on one build of the merge queue: see queue_macos.py. One Mac runs this for many builds, one after another.
set -euo pipefail
# The tests at the end leave a login keychain of their own, so every build starts with a new, empty one that stays open.
if [ "${RUNNER_ENVIRONMENT:-}" = github-hosted ]; then
  login="$HOME/Library/Keychains/login.keychain-db"
  rm -f "$HOME/Library/Keychains/"login*.keychain-db
  security create-keychain -p synthetic "$login"
  security set-keychain-settings "$login"
  security unlock-keychain -p synthetic "$login"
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
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --locked --workspace
# A daemon that starts after its login keychain was set aside. These replace the login keychain, so they go last.
cargo test -p ouro-daemon --locked sign_ins -- --ignored
cargo test -p ouro-vault --locked -- --ignored
