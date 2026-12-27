#!/usr/bin/env bash
set -euo pipefail

# Same contract as provider-contract.yml. The example deletes the file before the first turn.
umask 077
file="$RUNNER_TEMP/moments-secrets.json"
trap 'rm -f "$file"' EXIT
printf '%s' "$OURO_REAL_SMOKE_SECRETS_JSON" > "$file"
unset OURO_REAL_SMOKE_SECRETS_JSON
jq -r '.. | strings | select(length >= 20) | "::add-mask::" + (gsub("%"; "%25") | gsub("\r"; "%0D") | gsub("\n"; "%0A"))' "$file"

case "$1" in
  restart_runtime)
    node .github/moments/restart-runtime.cjs --subject subject --label "$LABEL" --insists "$INSISTS" --secrets-file "$file" --rounds "$ROUNDS" ;;
  send_message)
    subject/engine/target/debug/examples/repeated_send --label "$LABEL" --insists "$INSISTS" --secrets-file "$file" --rounds "$ROUNDS" ;;
  shared_login)
    subject/engine/target/debug/examples/shared_lookup --secrets-file "$file" --rounds "$ROUNDS" ;;
  *)
    echo "Unknown moment: $1" >&2
    exit 2 ;;
esac | tee -a "$GITHUB_STEP_SUMMARY"
