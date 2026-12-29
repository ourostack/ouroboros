#!/usr/bin/env bash
# get.sh <tag> <dir>: the published release, checked against its own checksums.
set -euo pipefail
case "$(uname -s)-$(uname -m)" in Darwin-arm64) T=aarch64-apple-darwin;; Darwin-*) T=x86_64-apple-darwin;; *) T=x86_64-unknown-linux-gnu;; esac
mkdir -p "$2"; cd "$2"; F="ouro-v2-$1-$T.tar.gz"
gh release download "$1" -R ourostack/ouroboros -p "$F" -p SHA256SUMS.txt
grep -F "$F" SHA256SUMS.txt | shasum -a 256 -c -
tar xzf "$F"; mv "${F%.tar.gz}" bin; echo "$2/bin:"; ls bin; bin/ouro-v2 --version
