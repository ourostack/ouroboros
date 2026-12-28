# Testing Conventions

These are the shared testing rules for code changes in this repo.

## Coverage Policy

Coverage is enforced at `100%` for:

- statements
- branches
- functions
- lines

Do not lower thresholds. If a change touches code, the changed behavior needs complete coverage.

## Required Commands

In a fresh worktree, install the repo-pinned local toolchain first:

```bash
npm run worktree:bootstrap
```

It reuses another checkout's `node_modules` when its installed versions match this `package-lock.json` (a copy-on-write clone on macOS, no network); otherwise it runs `npm install --ignore-scripts` without lifecycle scripts and explains any registry failure. Do not use direct `npx vitest`, `npx tsc`, or other local tool commands before bootstrapping; the repo `.npmrc` rejects new transient `npx` downloads, and Vitest config prints bootstrap guidance if an existing npm exec cache is reused without `node_modules`.

For runtime code changes, keep these green:

```bash
npm test
npx tsc --noEmit
npm run test:coverage
npm run test:integration
npm run test:e2e:package
npm run test:e2e:real-smoke -- --secrets-file /absolute/path/to/ouro-real-smoke.json
```

Treat warnings as problems to fix, not background noise. The real-smoke lane is the live external check; keep it ready in CI and run it locally whenever the change touches provider auth, portable capability onboarding, or live verification behavior and you have the sacrificial secrets file available.

## Cancelled Required Checks

The `Recover cancelled required checks` workflow handles completed CI runs, without a schedule. It requests one full rerun only for an open, non-draft PR with auto-merge enabled at the run's current head and a cancelled check required by its target branch, including the required GitHub App identity. A newer run covering that PR/head, any failed job or step, or a failed required check blocks recovery. In particular, a failed release preflight followed by whole-run cancellation is a failed gate, not a recoverable cancellation.

GitHub increments `run_attempt` on rerun; only attempt 1 is eligible. A manual rerun also consumes that lineage's budget. The handler serializes by run id and rechecks the live PR and attempt before requesting a rerun. Disarming auto-merge stops recovery. Cancellation actor identity is not inferred from the original run actor.

A cancelled merge queue run is handled separately, because the queue rebuilds an entry only when something ahead of it leaves. If the queue is still testing that commit and nothing really failed, only the jobs that didn't finish, and the checks that depend on them, are rerun once. GitHub then takes the entry back, and the entries behind it keep their work. A `coverage`, `integration` or `package-e2e` check that failed only because a job before it was cancelled doesn't count as a failure. A run the queue has already replaced is left alone. Two limits: a queue run someone cancels by hand while its entry is still queued also starts again once, so cancel it a second time or take the entry out of the queue; and an entry at the front may be removed before the rerun is requested.

Recovery executes only trusted default-branch code, never the triggering PR's code or artifacts. Its dependency-free regression tests run with `node --test .github/scripts/recover-cancelled-checks.node-test.cjs`; the workflow enforces complete coverage for the recovery module. The `node-test` filename keeps Vitest from discovering a suite that belongs to a different runner.

## Rehearse a combined queue entry

Run `npm test -- src/__tests__/scripts/queue-trial.test.ts` with Git 2.38 or newer. The [fixture](../src/__tests__/scripts/queue-trial.test.ts) creates disposable branches and made-up pull requests. The [planner](../.github/scripts/queue-trial.ts) has no GitHub client, live command or scheduler. A pass means the rehearsal worked. [The protected landing and repeat run](https://github.com/ourostack/ouroboros/issues/4403) are still open.

Why not use `gh combine`? On 28 December 2026 we ran [its combination code](https://github.com/github/gh-combine/blob/2e351102eedf8f875bf67d98e682e2bb93219118/internal/cmd/combine_prs.go) against a mock REST client with two branches. Dry run made two reads and counted both. When the mock returned a conflict for the second branch, the write path counted one, asked to merge by branch name and requested a forced ref update. [Its CI filter](https://github.com/github/gh-combine/blob/2e351102eedf8f875bf67d98e682e2bb93219118/internal/cmd/match_criteria.go) also accepted a missing check rollup. We need exact commits and a linear history for this repository's REBASE queue.

The rehearsal prefers small changes near the back. It takes one single-author commit per pull request and excludes conflicts, overlapping paths, workflow edits and changes to the root `package.json` or `changelog.json`. It checks owner agreement for that pull request and commit, a clean wait status, and the [required checks and app](https://api.github.com/repos/ourostack/ouroboros/rules/branches/main) recorded on 28 December. Only optional jobs may be skipped. It uses complete, same-repository issue links, never closing words copied from a title or commit.

The fixture advances its own `main` with twelve rebased changes between two other queue entries. It requires matching `merge_group` results for that repository, base, entry and tested tree before mapping each original to its landed commit. A detached rebase or passing `pull_request` checks alone yields no receipts. It also verifies one local npm release plan with all twelve notes and a clean individual revert.

**Before a live trial**, the repository owner must authorize it, each participating owner must agree, and a fresh reader must check the live implementation. Keep originals in place. Notify each original with the combined pull request and how to withdraw (push or `gh ouro-pr wait`). Read current rules, heads, checks, `gh ouro-pr status` and issue links again before queueing and while queued. If an original changes, waits, withdraws or lands first, stop the combined entry and rebuild without it. The live implementation still needs a way to prevent a stale landing if this happens after the last read.

Run all normal checks on the new combined head and its merge group. For an identified Linux or Windows failure, omit the responsible change and retest. For a Mac-only or unexplained failure, test halves separately. After a protected landing of at least ten, verify the push against the tested tree and each original patch. Only then comment on each unchanged original with its actual landed SHA, reconcile the corresponding issues and verify each outcome. If any mapping is uncertain, leave the originals and issues alone. Check the [npm release](versioning-strategy.md) and [v2 packages](../.github/workflows/rust-v2-release.yml) on the landed revision. A second, separately reviewed automation step must demonstrate another run with more than 30 waiting.

## Dated npm Audit Exceptions

The existing release-preflight policy permits reviewed entries in `docs/audit-exceptions.json` when no patched release exists. A normal repository-reviewed PR and required-check merge authorize an entry; the policy does not name a separate approval role. General `intentional-debt.json` records do not accept npm advisories.

Each audit entry covers exactly its advisory URL and source dependency, with a reason and a valid UTC due date. Preflight stops accepting it on that date, so the release gate reopens without automatic renewal. Other advisories still fail unless independently covered.

## TDD Rule

Use strict red -> green -> refactor.

1. Write or update tests first.
2. Run them and confirm the new behavior is not already passing by accident.
3. Implement the smallest change that makes them pass.
4. Refactor while staying green.
5. Re-run the full required commands.

## Mocking Rule

- Mock network boundaries and external SDK behavior.
- Keep tests deterministic.
- Prefer the existing local test patterns in `src/__tests__/`.
- Reset cached config/runtime state between tests when the code under test depends on it.

## Runtime Observability Rule

Testing here is not only about return values. New production paths must also participate correctly in the nerves audit model.

That means:

- production code emits nerves events
- tests observe those events
- source coverage and start/end pairing stay valid

## Doing-Doc Evidence

When working through a doing doc, keep auditable evidence in the task’s adjacent artifacts directory under the owning bundle.

Typical evidence:

- failing-test logs
- green-test logs
- coverage logs
- notes that explain validation decisions

## Completion Checklist

Before calling runtime work complete:

- [ ] approved doing doc units are complete
- [ ] `npm test` passes
- [ ] `npx tsc --noEmit` passes
- [ ] `npm run test:coverage` passes
- [ ] `npm run test:integration` passes for runtime/daemon/provider/auth changes
- [ ] `npm run test:e2e:package` passes for package-install or CLI distribution changes
- [ ] `npm run test:e2e:real-smoke -- --secrets-file /absolute/path/to/ouro-real-smoke.json` passes when live provider/capability verification changed and sacrificial credentials are available
- [ ] new or changed code is fully covered
- [ ] runtime observability contracts remain valid

## Documentation-Only Changes

For docs-only work, the main requirement is truthfulness.

That usually means:

- fix or remove stale claims
- run targeted stale-reference searches over touched docs
- make sure the docs match the current code and workflow

If you changed runtime code and docs together, follow the full runtime test rules above.
