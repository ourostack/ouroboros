#!/bin/bash
# get.sh <version> <folder>: the release for this machine, checked against its own checksums.
set -euo pipefail
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) t=x86_64-unknown-linux-gnu;; Linux-aarch64) t=aarch64-unknown-linux-gnu;;
  Darwin-arm64) t=aarch64-apple-darwin;; Darwin-x86_64) t=x86_64-apple-darwin;;
esac
mkdir -p "$2"; cd "$2"
gh release download "$1" -R ourostack/ouroboros -p "*$t.tar.gz" -p SHA256SUMS.txt
shasum -a 256 -c --ignore-missing SHA256SUMS.txt
tar xzf ./*.tar.gz --strip-components=1
./ouro-v2 --version
