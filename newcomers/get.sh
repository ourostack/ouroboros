#!/usr/bin/env bash
# get.sh <tag> <dir>: the published release, checked against its own checksums.
set -euo pipefail
E=tar.gz
case "$(uname -s)-$(uname -m)" in Darwin-arm64) T=aarch64-apple-darwin;; Darwin-*) T=x86_64-apple-darwin;; MINGW*|MSYS*) T=x86_64-pc-windows-msvc; E=zip;; *) T=x86_64-unknown-linux-gnu;; esac
mkdir -p "$2"; cd "$2"; F="ouro-v2-$1-$T.$E"
gh release download "$1" -R ourostack/ouroboros -p "$F" -p SHA256SUMS.txt
grep -F "$F" SHA256SUMS.txt | tr -d '\r' | (sha256sum -c - 2>/dev/null || shasum -a 256 -c -)
if [ $E = zip ]; then python -m zipfile -e "$F" x; mv "$(dirname "$(find x -name ouro-v2.exe)")" bin; else tar xzf "$F"; mv "${F%.tar.gz}" bin; fi
echo "$2/bin:"; ls bin; bin/ouro-v2 --version
