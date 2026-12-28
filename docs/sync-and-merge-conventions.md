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

**A follow-up can settle a conflict between tips only if the queue can replay the earlier commits.** Don't merge `main` into the branch. The queue can skip the merge commit that holds the resolution, even when GitHub says `MERGEABLE` ([#2681](https://github.com/ourostack/ouroboros/issues/2681)).

For a PR from this repository targeting `main`, confirm the [queue still rebases](https://github.com/ourostack/ouroboros/rules/28263131). Start on the clean PR branch. Fetch both branches and record their full commit IDs. Compare the PR head with your own last push and confirm your local branch contains it. If the branch is shared, another writer pushed or ownership or authority to update it is uncertain, [prepare a replacement](#replacement) without changing their branch.

### Normal push

Check `git replay -h` for `--linearize` and `--ref-action` ([Git 2.56](https://github.com/git/git/blob/v2.56.0/Documentation/RelNotes/2.56.0.adoc)). If either is missing, use a [replacement](#replacement). An unsupported command proves nothing about replay. Stop on other errors, including missing history or refs.

Run these separately. `merge-tree` checks the tips; `replay` tries the individual commits. Keep `--ref-action=print`: without it `git replay` can move branches. Never apply its output.

```bash
git merge-tree --write-tree origin/main HEAD
echo "Tip exit: $?"
git replay --ref-action=print --linearize --onto=origin/main origin/main..HEAD
echo "Replay exit: $?"
```

1. **Replay succeeds, but the tips conflict.** Preserve both intents in a new commit on the PR branch. For example, if both sides picked the same default and a later PR commit changed it again, keep `main`'s default and move the PR's override to the caller. Run both checks again.
2. **Both exit 0.** If there's no replay result, use a [replacement](#replacement). Compare the tree from `merge-tree` with the new commit in replay's `update <ref> <new> <old>` line: `git diff --exit-code <tree> <new>`. If the trees differ, use a replacement unless replay skipped a [saved resolution you are authorized to preserve](#authorized-rewrite-on-the-same-pr). Only after an empty diff and the [publication checks](#before-publishing), push the follow-up with `git push origin HEAD:refs/heads/<PR-branch>`. If refused, don't force it.
3. **Replay conflicts (exit 1).** A normal push retains the commit where replay stopped. The queue won't reach a later fix. Use a [replacement](#replacement) unless the following exception applies.

### Authorized rewrite on the same PR

**A force push with a lease rewrites history.** [#2677](https://github.com/ourostack/ouroboros/pull/2677) kept its number this way. That is neither a normal push nor permission to repeat it.

Check the repository rules already on `main` and the [Desk `git-hygiene` rule](https://github.com/ourostack/desk/blob/main/plugins/desk/skills/git-hygiene/SKILL.md) in effect for this session. Both must allow this specific rewrite. Obtain explicit operator permission for this push if required. A pending change to either rule cannot authorize itself. Never rewrite `main`, a release branch or a shared branch.

Only the exclusive writer of this PR branch can use this route. Before rebasing, match your own last push receipt to the live PR head, the newest `update by push` in `git reflog show --format='%H %gs' refs/remotes/origin/<PR-branch>` and an entry in `git reflog show --format='%H' refs/heads/<PR-branch>`. Worktrees share the remote log. A login, a fetch or that log alone [can't identify the writer](https://github.com/ourostack/ouroboros/issues/4394#issuecomment-8139239869). If any evidence or permission is missing, use a [replacement](#replacement).

Keep the original tip on a separate local branch before changing anything. **Only if a merge already holds the resolution**, prepare one ordinary commit containing the resolved files instead of replaying the merge. If the rules above don't permit this squash or combining the commits would lose necessary history or authors' credit, use a [replacement](#replacement).

1. From a clean checkout, run `git merge-base --all <saved-tip> origin/main`. Require exactly one result. Start a new unpublished branch at that base, run `git merge --squash <saved-tip>` and commit once with the original credit.
2. **Before rebasing**, compare `git rev-parse HEAD^{tree}` with `git rev-parse <saved-tip>^{tree}`. Require identical tree IDs, including any work after the merge. If the base or the saved result can't be verified, use a replacement.

With or without a squash, rebase onto the latest `origin/main` with `--no-update-refs` to protect the saved tip. Resolve conflicts and compare the net change against current `main` and both sides' intent. Repeat the [publication checks](#before-publishing) on that result. If verified, use `git push --force-with-lease=refs/heads/<PR-branch>:<full-sha-you-last-pushed> origin HEAD:refs/heads/<PR-branch>`. The lease checks only the remote tip. If rejected, never refresh the expected SHA to retry. Preserve the latest remote work and use a replacement.

### Replacement

Leave the original branch intact. Review the latest remote head, including other writers' changes, and preserve any local work separately. Follow the [shared recovery steps](https://github.com/ourostack/.github/blob/main/agents/prs-merge-within-30-minutes.md#a-rebase-queue-removed-a-mergeable-pr): `git switch --no-track -c <new-branch> <reviewed-main-sha>`, then `git merge --squash <reviewed-PR-head-sha>`. Resolve conflicts, include any outstanding local changes, check `git diff --cached` against both intents and commit once. Coordinate with the original writers before publishing. After the [publication checks](#before-publishing), publish with `gh ouro-pr --base main` and link the original. Don't close a PR someone still uses.

### Before publishing

Review the net change against the latest target, get an independent read and rerun the applicable tests and release checks. Fetch again and compare `git ls-remote origin refs/heads/main refs/heads/<PR-branch>` with both recorded IDs. If the target moved, repeat the checks against it. If the PR moved, preserve the new work and [prepare a replacement](#replacement). Respect existing waits.

## PR Workflow

PR descriptions should summarize the actual shipped change, not just paste work-unit names.

A push restarts checks and can cost the PR its queue position. Verify `gh pr view <number> --json headRefOid` matches the commit you pushed. Check `gh pr checks <number>` and `gh ouro-pr status <number>` for failures, auto-merge, queue entry or a named wait. If nothing is set and no wait stands, run `gh ouro-pr merge <number>`. Confirm queue admission and the final merge on the same PR before reporting an in-place recovery.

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
