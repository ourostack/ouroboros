#!/usr/bin/env bash
# Downloads one published release, checks it against its published sums and unpacks it to ./bin.
set -euo pipefail
tag=$1
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) p='*x86_64-unknown-linux-gnu.tar.gz';; Linux-aarch64) p='*aarch64-unknown-linux-gnu.tar.gz';;
  Darwin-arm64) p='*aarch64-apple-darwin.tar.gz';; *) p='*x86_64-pc-windows-msvc.zip';;
esac
mkdir "rel-$tag"
gh release download "$tag" -R ourostack/ouroboros -p "$p" -p SHA256SUMS.txt -D "rel-$tag"
cd "rel-$tag"
grep -F "$(ls | grep -v SUMS)" SHA256SUMS.txt > mine.txt
if command -v sha256sum >/dev/null; then sha256sum -c mine.txt; else shasum -a 256 -c mine.txt; fi
case "$p" in *.zip) 7z x -y ./*.zip >/dev/null;; *) tar xzf ./*.tar.gz;; esac
cd ..
mv "$(dirname "$(find "rel-$tag" -name 'ouro-v2' -type f -o -name 'ouro-v2.exe' -type f | head -1)")" bin
ls bin
