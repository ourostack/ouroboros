#!/bin/bash
# Deletes the temporary branches that off-host cargo runs left on GitHub. engine/tools/cargo deletes
# its own when it ends; one whose sign-in failed, or that was killed, can't. A branch goes once no
# run that is waiting or working uses its commit. Run by .github/workflows/run-refs-prune.yml.
set -uo pipefail

stop() { echo "prune-run-refs: $*" >&2; exit 1; }
runs=repos/$GITHUB_REPOSITORY/actions/workflows/cargo-off-host.yml/runs
# 3600s: this script's author, 2026-12-29. The launcher pushes a branch seconds before it asks for
# the run, and nothing shows that a run is coming; an hour allows for a slow Mac. Guess.
grace=3600

# The branches are read before the runs, so a run that starts meanwhile is seen.
git fetch --quiet --no-tags --depth=2 --filter=tree:0 origin '+refs/run/*:refs/run/*' ||
  stop "couldn't read the branches. Nothing deleted."

# In the order a run goes through them, so one that moves on between two calls isn't missed. Twice,
# because a run that ends while its list is being read can push another off the next page.
active=
for status in requested waiting pending queued in_progress requested waiting pending queued in_progress; do
  commits=$(gh api --paginate "$runs?status=$status&per_page=100" \
    --jq '.workflow_runs[].display_title | if test("^cargo @[0-9a-f]{40}( |$)") then .[7:47] else "unknown" end') ||
    stop "couldn't read the runs that are $status. Nothing deleted."
  active+=$commits$'\n'
done
if grep -qx unknown <<< "$active"; then
  echo "A run that hasn't ended doesn't say which commit it uses. Nothing deleted; the next prune looks again."
  exit 0
fi

now=$(date +%s) || stop "couldn't read the clock. Nothing deleted."
kept=0 deleted=0 failed=0 others=0
while read -r ref tip at source; do
  # The launcher's names, now and before 2026-12-25. Somebody made any other by hand, so it's theirs.
  if ! [[ "$ref" =~ ^refs/run/(cargo-run\.[A-Za-z0-9]+|[0-9]{10}-[0-9]+)$ ]]; then
    others=$((others + 1))
    continue
  fi
  # The launcher's branch is a commit of its own on top of the one the run checks out.
  if [ $((now - at)) -lt "$grace" ] || grep -qxF -e "$tip" -e "${source:-$tip}" <<< "$active"; then
    kept=$((kept + 1))
  elif git push --quiet --force-with-lease="$ref:$tip" origin ":$ref" ||
    { left=$(git ls-remote --refs origin "$ref") && [ -z "$left" ]; }; then
    deleted=$((deleted + 1))
  else
    failed=$((failed + 1))
  fi
done < <(git for-each-ref --format='%(refname) %(objectname) %(committerdate:unix) %(parent)' refs/run)
echo "Deleted $deleted, kept $kept. Left $others that the launcher didn't name."
[ "$failed" = 0 ] || stop "couldn't delete $failed. The next prune tries again."
