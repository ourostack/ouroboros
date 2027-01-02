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

**If you pushed the branch's last commit yourself, settle the conflict on that branch.** The pull request keeps its number, description, comments and links.

The [queue rebases](https://github.com/ourostack/ouroboros/rules/28263131): it replays each commit on `main` by itself and leaves merge commits out. So don't merge `main` in, because the resolution would be dropped with the merge, even when GitHub says `MERGEABLE` ([#2681](https://github.com/ourostack/ouroboros/issues/2681)). A new commit on top doesn't help either when an earlier one conflicts.

### On the same pull request

**Check that the last push was yours.** Agents share a GitHub account, so a commit under its name can be another agent's. Yours is the newest `update by push` in `git reflog show --format='%H %gs' refs/remotes/origin/<branch>`, it's also in the log of the local branch you pushed it from (`git reflog show --format=%H <local branch>`), and `git ls-remote origin <branch>` still shows it. A commit you only fetched isn't yours. Worktrees of one clone share these logs, so they confirm a push you know this session, or the one it continues, made. If you can't tell, claim the pull request, as below.

**Or hold the pull request's claim:** `gh ouro-pr claim https://github.com/ourostack/ouroboros/issues/<number>`. It keeps others off, so whoever holds it may rebase the branch, whether or not the merge keeper offered it. If somebody else holds it or is still working on the branch, leave it to them. Right after you claim, read which commit the branch is at (`git ls-remote origin <branch>`), start from that one, and use it below wherever a step names the commit you last pushed. Use no other unless all of its change is in what you push: if somebody has pushed since, GitHub has to refuse your push.

1. **Fetch:** `git fetch origin`. Start with nothing uncommitted, on a branch whose history still holds the commit you last pushed. The old tip stays in `git reflog show <branch>`.
2. **Join the commits if a replay can't work:** the branch merged `main`, or one commit undoes what another did. This keeps the files as they are, in one commit: `git reset --soft "$(git merge-base HEAD origin/main)" && git commit -m "<what the pull request does>"`. Keep every author's credit.
3. **Rebase:** `git rebase --no-update-refs origin/main`. Settle each conflict so that both sides' intent stays, then `GIT_EDITOR=true git rebase --continue` until it's finished.
4. **Check the result:** read `git diff origin/main...HEAD` against what the pull request changed before, run `npm run release:preflight`, and rerun the tests for what the conflict touched. If settling it took a judgement, have somebody else read that part.
5. **Push the branch by name, never `HEAD`:** `git push --force-with-lease=<branch>:<full SHA you last pushed> origin <branch>`. In an unfinished rebase `HEAD` holds only what has been replayed so far, so pushing it would drop the rest or empty the pull request. If you settled the conflict on another branch, push that one: `origin <other>:<branch>`.
6. **See that it will merge:** `gh ouro-pr status <number>`. If nothing is set to merge it, run `gh ouro-pr merge <number>`.

**If the push is refused because the pull request is still queued,** wait until it has left the queue. Settle the conflict on another branch meanwhile if you like. **If the lease is refused as stale,** see whether the pull request has merged or your own push already landed. If neither, somebody else has pushed, and their work stays. Fetch it, then look who pushed and when:

- **They're still working on it:** their claim on the pull request or its issue is live (`gh ouro-pr status`), or they pushed in the last hour and haven't released their claim since. A bot or Desk itself never is. A push in the last hour doesn't count if its worker has no live claim and its name is the same as yours from its first character to the end of this pull request's or its issue's whole number: that was an earlier worker on your own job. A name without that number never matches. If they're still working on it, leave it to them, even with a conflict. Save your work on another branch and say on the pull request where it is, with a line of its own that says `Look again by:` and the UTC time two hours on, like 2027-01-02T15:00Z. Don't start that comment with "Waiting", which would hold the merge.
- **They aren't:** settle the conflict again with what they pushed, check that all of their change is in the result, test, and push with the lease naming the exact commit you settled with. Write that commit down when you fetch, and don't look it up again: a newer one could be there by then.
- **Refused a second time:** stop, save your work the same way and leave it, so that two agents don't keep settling over each other.

**If whoever claimed it only rebased your branch and is no longer working on it,** the conflict is settled and your commits are still in your clone. Run `git fetch origin`, then `git rebase --onto origin/<branch> <the commit you last pushed>`, which brings over only what you hadn't pushed, and push normally.

Never rewrite `main`, a release branch or a branch somebody else is working on.

### Replacement

Only when GitHub won't let you push to the pull request's branch at all, for another reason than the queue or a stale lease. Leave the original branch as it is. Run `git fetch origin`, `git switch --no-track -c <new-branch> origin/main`, `git fetch origin pull/<number>/head` and `git merge --squash FETCH_HEAD`, which brings everything that was pushed. Then bring in your own unpushed commits and anything you've already settled. Settle the conflict, check `git diff --cached` against both sides' intent, commit once with the original credit, test, and publish with `gh ouro-pr --base main`.

**Link it in the description, not in comments.** Write `Replaces #<old>` and the issues it's for. GitHub then shows the link on the old pull request and on each issue. If the old one is yours, or its writer has finished, close it without a comment. Otherwise leave it open: the link tells them. A comment is for something the link can't say, such as a warning or what is left to do.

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
