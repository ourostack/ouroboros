#!/bin/bash
# Installs one published release the way people get it: its archive, checked against the
# release's own checksums, then that copy's `ouro-v2 update` into an empty folder.
set -euo pipefail
tag="$1"; into="$2"
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) triple=x86_64-unknown-linux-gnu ;;
  Darwin-arm64) triple=aarch64-apple-darwin ;;
  *) triple=x86_64-apple-darwin ;;
esac
mkdir -p "$into/archive" "$into/installed"
cd "$into/archive"
name="ouro-v2-$tag-$triple.tar.gz"
gh release download "$tag" --repo ourostack/ouroboros --pattern "$name" --pattern SHA256SUMS.txt
grep " \*\{0,1\}$name\$" SHA256SUMS.txt | shasum -a 256 -c -
tar -xzf "$name"
first=$(find . -name ouro-v2 -type f | head -1)
"$first" update --version "$tag" --install-dir "$into/installed"
"$into/installed/ouro-v2" --version
shasum -a 256 "$into/installed/ouro-v2"
ls "$into/installed"
