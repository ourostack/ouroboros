# Sync And Merge Conventions

This document describes the shared merge behavior expected in this repo.

## Branch Naming

Use the `<agent>/<slug>` convention:

- `<agent>/runtime-metadata`
- `<agent>/bluebubbles-ax`

Do not create new `codex/<agent>` branches.

## Merge Strategy

- Merge to `main` through pull requests.
- Use merge commits, not squash or rebase, unless project policy explicitly changes.
- Do not push directly to `main`.

## Task-Doc Truth

Task docs are bundle-owned now. Do not assume they live in this repo.

The project-defined location is:

`~/AgentBundles/<agent>.ouro/tasks/one-shots/`

Planner/doer/merger should read `AGENTS.md` to discover that location rather than hardcoding it.

## Conflict Resolution

When main has moved since the feature branch split:

1. Read your own doing doc to understand your branch’s intent.
2. Use git history and diffs to understand what landed on `main`.
3. Optionally read other local task docs only if they materially clarify a conflict.
4. Resolve conflicts by preserving both intents whenever possible.

Primary git inputs:

```bash
git fetch origin main
git log origin/main --not HEAD --oneline
git diff --name-only HEAD...origin/main
```

Do not rely on repo-local task-doc globbing. That old model is gone.

## PR Workflow

After the branch is synced and tests pass:

1. push the feature branch
2. create a PR
3. wait for CI
4. self-repair fixable CI failures
5. merge to `main`
6. clean up the feature branch

PR descriptions should summarize the actual shipped change, not just paste work-unit names.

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

After merge:

```bash
git checkout main
git pull origin main
git branch -d <branch>
git push origin --delete <branch>
```

## Source Of Truth

The detailed executable workflow lives in:

- `AGENTS.md` for repo-scoped merge policy and workflow gates

This doc exists to keep the repo-level policy discoverable, concise, and current.

## Check five pull requests for the queue pilot

This command checks [five heads before queue entry](https://github.com/ourostack/ouroboros/issues/4403#issuecomment-8139746796). **It cannot submit a batch.** GitHub [queues in order by default](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue#how-merge-queues-work), so this check excludes originals already queued.

The [revised proposal](https://github.com/ourostack/ouroboros/issues/4403#issuecomment-8141708550) instead takes at least ten queued originals and puts one green combined entry first just after a landing. GitHub's `jump` option can do that, but it [restarts every build in progress](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue#jumping-to-the-top-of-the-queue). The [shared policy](https://github.com/ourostack/.github/blob/main/agents/prs-merge-within-30-minutes.md#a-fix-for-the-queue-itself-goes-first) forbids manual jumps and covers automated priority for queue fixes only. That proposal needs a policy decision and separate safeguards. This command implements neither a jump nor a ten-entry selection.

With Node 22.12 or newer and [gh ouro-pr](https://github.com/ourostack/.github/blob/main/agents/prs-merge-within-30-minutes.md#gh-ouro-pr-the-one-command), run `node --experimental-strip-types .github/scripts/queue-pilot.mts` followed by five space-separated `NUMBER@FULL_HEAD_SHA` pairs. Use the heads the workers reviewed. The command reads `ourostack/ouroboros` only. It prints JSON with the base, required checks, each original's queue position, issue links, paths and problems. A successful read grants no approval. Unknown mergeability, missing pages, a hold, a changed head or an incomplete required check all block selection. Recheck after resolving a problem.

**What prevents submission:** [GitHub's enqueue input](https://docs.github.com/en/graphql/reference/pulls#enqueuepullrequestinput) can pin only the combined head. [Closing a pull request](https://docs.github.com/en/graphql/reference/pulls#closepullrequestinput) takes no expected head. A push or `gh ouro-pr wait` can arrive between a last read and either write. A watcher or an extra merge-group check alone cannot close that gap. There is no apply flag, writer or scheduled job.

The [handoff](../.github/scripts/queue-pilot.mts) defines what a separately authorized integration would have to guarantee. The repository owner would need a provider that can check and act in one operation, including at landing. A fresh reader must review that integration. The [tests](../src/__tests__/scripts/queue-pilot.test.ts) exercise these decisions with synthetic state:

1. Identify each worker independently of the grant. Match the worker's current, revocable agreement to the exact selection, including each original's number, head, author and closing issues. Editing a closing link invalidates that agreement even if the commit stays the same. Auto-merge and a shared GitHub login do not prove worker agreement. Prepare a held entry with one independently revertible, attributed commit per original and no automatic closing references. Save its identity and membership separately from the live read.
2. Give each original one notice naming the combined entry and how to withdraw. Record the key covering both PR numbers and both heads as pending before sending. Read back that exact notice. Only confirmed absence permits a send. A lost acknowledgement stays unknown until reconciled.
3. Reread all heads, waits, agreements and check results before joining the queue and at the instant of landing. A change invalidates the combined entry alone. Never withdraw an entry that doesn't match the creation record. Require separate passing `pull_request` and `merge_group` results from the apps on every page of main's rules.
4. Verify the tested tree, author and patch of each rebased commit on `main` before supplying receipts. Later pushes may advance `main` if it still contains the landing. Read back each receipt comment, issue closure and original closure under its own key before advancing. Repeat those reads even for completed records. An uncertain result needs a fresh read, never a blind retry.

[Acceptance](https://github.com/ourostack/ouroboros/issues/4403) still requires at least ten changes in one protected landing, the correct original and issue outcomes, and an unattended repeat with more than 30 waiting.
