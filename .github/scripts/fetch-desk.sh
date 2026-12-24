#!/usr/bin/env bash
set -euo pipefail

# Warm the build's pinned tree through the same verifier. Never retry the build itself.
connection="^desk-vendor: git fetch .* failed: fatal: unable to access '[^']+': (Failed to connect to github\.com port 443 |Could not resolve host: github\.com|Recv failure: Connection reset by peer)"
for delay in 5 10 0; do
  if output=$(node scripts/desk-vendor.cjs 2>&1); then
    printf '%s\n' "$output"
    exit 0
  else
    status=$?
  fi
  printf '%s\n' "$output" >&2
  if [[ $delay == 0 || ! $output =~ $connection ]]; then
    exit "$status"
  fi
  echo "::warning::Desk fetch lost its connection. Retrying in ${delay}s." >&2
  sleep "$delay"
done
