# Sync And Merge Conventions

This document describes the shared merge behavior expected in this repo.

## Branch Naming

Use the `<agent>/<slug>` convention:

- `<agent>/runtime-metadata`
- `<agent>/bluebubbles-ax`

Do not create new `codex/<agent>` branches.

## Merge Strategy

Publish a reviewed, tested branch with `gh ouro-pr`. The [protected queue](https://github.com/ourostack/ouroboros/rules/28263131) rebases the commits and runs required checks on the combined changes. Don't push directly to `main` or update a PR just because it's behind.

## Task-Doc Truth

Task docs are bundle-owned now. Do not assume they live in this repo.

The project-defined location is:

`~/AgentBundles/<agent>.ouro/tasks/one-shots/`

Planner/doer/merger should read `AGENTS.md` to discover that location rather than hardcoding it.

## Conflict Resolution

**Keep the same pull request if a follow-up commit can settle the conflict.** Don't merge `main` into the branch. The queue can skip the merge commit that holds the resolution, even when GitHub says `MERGEABLE` ([#2681](https://github.com/ourostack/ouroboros/issues/2681)).

On your clean PR branch targeting `main`, run `git fetch origin`. Record the reviewed PR head and `origin/main` commit IDs. Check the PR head against your recorded last push and make sure your local branch contains it. If it moved, read the intervening commits and coordinate with the other writer before continuing. Two agents can push as the same account.

Stop on any command error other than a confirmed conflict or diff. Missing history, a missing ref or an unsupported command leaves the result unknown.

Run these checks separately with [Git 2.56 or later](https://github.com/git/git/blob/v2.56.0/Documentation/RelNotes/2.56.0.adoc). `merge-tree` checks the two tips; `replay` tries the individual commits even if the tips conflict. Keep `--ref-action=print`: without it `git replay` can move branches. Never apply its output.

```bash
git merge-tree --write-tree origin/main HEAD
echo "Tip exit: $?"
git replay --ref-action=print --linearize --onto=origin/main origin/main..HEAD
echo "Replay exit: $?"
```

1. **Replay succeeds, but the tips conflict.** Preserve both intents in a new commit on the PR branch. For example, if both sides picked the same default and a later PR commit changed it again, keep `main`'s default and move the PR's override to the caller. Run both checks again.
2. **Both succeed.** Compare the tree from `merge-tree` with the new commit in replay's `update <ref> <new> <old>` line: `git diff --exit-code <tree> <new>`. Require an empty diff and inspect the result against `origin/main`. Retest and [recheck both refs](#before-publishing). Push any follow-up with `git push origin HEAD:refs/heads/<PR-branch>`. If refused, fetch and reconcile, never force it.
3. **Replay conflicts (exit 1) or the trees differ.** A normal push keeps earlier commits, including any that fail before the queue reaches your fix. Follow the [shared recovery steps](https://github.com/ourostack/.github/blob/main/agents/prs-merge-within-30-minutes.md#a-rebase-queue-removed-a-mergeable-pr): `git switch --no-track -c <new-branch> <reviewed-main-sha>`, then `git merge --squash <reviewed-PR-head-sha>`. Resolve any conflicts, check `git diff --cached` against both intents, commit once, retest and [recheck both refs](#before-publishing). Publish against the same target. Link the replacement and preserve the original branch.

### Before publishing

Fetch again and compare `git ls-remote origin refs/heads/main refs/heads/<PR-branch>` with both recorded IDs. If the target moved, repeat the checks against it. If the PR moved, reconcile with its writer before publishing or superseding it. Keep any local work that wasn't on the remote head.

### A lease is still a rewrite

[#2677](https://github.com/ourostack/ouroboros/pull/2677) kept its number after a force push. This is not permission to repeat it. Never rewrite a shared branch. Desk requires explicit operator permission each time for an open PR. Even with permission on a sole-writer branch, the lease must name the exact commit **you last pushed**. A bare `--force-with-lease` or a lease on the latest fetch [can discard another writer's commit](https://github.com/ourostack/ouroboros/issues/4394#issuecomment-8139239869). If the record is missing or the lease fails, don't guess or refresh it.

## PR Workflow

PR descriptions should summarize the actual shipped change, not just paste work-unit names.

A push restarts checks and can cost the PR its queue position. Check `gh ouro-pr status <number>` for auto-merge, a queue entry or a named wait. If none is set, run `gh ouro-pr merge <number>`. Only the actual queue can confirm the landing.

## CI Failure Handling

The merge agent should attempt self-repair first for:

- test failures
- type-check failures
- coverage failures
- merge-break regressions

Escalate only when:

- the intent is genuinely ambiguous
- `gh` is unavailable or unauthenticated
- there is no GitHub remote
- repeated repair attempts still do not converge

## Post-Merge Cleanup

Verify the PR merged and no later work or dependent PR needs its branch. Leave remote cleanup to the repository. Remove only your own unused local branches after verifying their changes landed.

## Source Of Truth

The detailed executable workflow lives in:

- `AGENTS.md` for repo-scoped merge policy and workflow gates

This doc exists to keep the repo-level policy discoverable, concise, and current.
