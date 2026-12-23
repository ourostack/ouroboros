#!/usr/bin/env bash
# npm ci for the CI jobs. better-sqlite3 compiles with node-gyp, which downloads Node's headers from nodejs.org; one
# failed download put a green pull request out of the merge queue (run 51434961165). The Node that setup-node installs
# carries the same headers, so build against them. A missing header file fails here instead of falling back to the download.
set -euo pipefail
nodedir="$(dirname "$(dirname "$(command -v node)")")"
test -f "$nodedir/include/node/node.h" || { echo "::error::no Node headers under $nodedir/include/node; is this the Node that setup-node installed?"; exit 1; }
npm ci --nodedir="$nodedir" "$@"
