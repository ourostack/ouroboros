# Compare unattended promise recovery

Job: leave the same twenty made-up asks with main and the corrected #4112 candidate,
then inspect what happened to **every part**, rather than trust "on it".
Five asks are impossible, including Pip needing help from Kit, who never answers.

The #4112 author owns the long result. Confirm their corrected, independently read
candidate SHA before a short run or a full run; do not start a competing full run.
This command changes no product branch and opens no real issues or messages.

## One command on hosted Linux

Run from a checkout with the selected GitHub login. The command branch can be
dispatched before the workflow reaches main:

```powershell
gh workflow run promise-comparison.yml --ref <command-branch-or-main> -f baseline=<full-main-SHA> -f candidate=<confirmed-full-4112-SHA> -f mode=full
```

Use `mode=short` first. It runs **all twenty asks and forty parts** for thirty real
seconds; it is not an eight-hour result. The command builds the identical Rust
fixture on two exact refs, separately from observation. It refuses a candidate that
does not match the fetched `lane/promise-hosted-4112` head or a baseline outside
main's history. A changed candidate needs its owner's confirmation and a new run.

Full mode observes both revisions side by side for four real hours, saves the
synthetic bundle and service ledger, and resumes them for four more real hours
on a second hosted job. Each observation job has a 270-minute timeout, below
GitHub's six-hour job limit. Build, queue and transfer gaps count as **zero**
observation time; wall time is therefore at least eight hours, usually longer.
The product uses its real clock, so dated wakes continue to age during transfer.
The saved result reports both segment timestamps and measured active milliseconds.
No clock is advanced to impersonate elapsed time.

The `promise-trial-eight-hour-result` artifact contains `comparison.json`, both
`result.json` files, per-part dispositions, turn counts, runtime errors, synthetic
service receipts, the disposable bundles and segment logs. Keep an external
copy before artifacts expire. A crash or build failure is an infrastructure
failure, **not** evidence that main exhibits the expected regression.
Only a completed report with a passing candidate is successful; main's failing
parts are reported, not required to pass.

## What this proves

The real `Daemon::run_turn` and `BackgroundScheduler::tick` run against disposable
stores. The initial actor says "on it". Only follow-ups actually scheduled by the
product get another response. Notes make no external progress. The scripted actor
finishes possible work, or responds to the product's issue-and-review instruction
by filing an issue in an in-memory made-up service and scheduling a real review
in the disposable engine store. Impossible work is never marked finished.
The engine store's dispositions are checked against the separate service ledger.
There are no built-in tools, network clients, shells, real people or accounts
available to this actor. The command refuses to run on macOS.

Each ask includes a previously finished part, which must remain finished.
One ask is already finished but not reported; its follow-up must tell the asker.
Kit's sent message is explicitly not acceptance. That part must stay open before
and after reopening the actual daemon, both before follow-ups and midway through
each observation segment. Checkpoints retain the same synthetic stores across
the hosted restart. A dated review for a synthetic issue is checked in the actual
scheduled-task store; an issue-shaped string without a live review cannot pass.

The five-turn bound counts each actor turn per unfinished part, including the
initial turn, not provider requests or private note changes. Only a confirmed
synthetic service action resets it, and the maximum is retained after progress.
The fixture does not grant itself missing follow-up turns.

This is a **deterministic harness evaluation**, not evidence that a real model
will interpret every ask correctly, not a live-service test, and not #4112's
eight-hour acceptance until its owner has inspected the full artifact.

## Owned non-Mac disposable runner

With the repository-pinned Rust toolchain, Node 22.12+ and both refs fetched:

```powershell
node scripts\promise-trial.cjs prepare --baseline <full-main-SHA> --candidate <confirmed-full-4112-SHA> --mode full --out <new-task-owned-directory>
node scripts\promise-trial.cjs observe --out <same-directory> --segment 1
node scripts\promise-trial.cjs observe --out <same-directory> --segment 2
node scripts\promise-trial.cjs report --out <same-directory>
```

Preparation creates two detached, task-owned worktrees and copies only the same
example into them; it does not edit either source branch. Binary and fixture
digests are recorded. Run, lane, revision and fixture identity bind each service
ledger, bundle and result; moving an intact checkpoint between jobs is allowed,
but importing another run's observation time is not. Observation checks binary identity on resume and retains
all worktrees and evidence. An interrupted segment is incomplete and is not
silently credited or replayed: inspect its logs, preserve its output, and start
a fresh output directory for another comparison.

The hosted dispatch above is the one-command eight-hour entry point.
No additional CLI tool, setting, model credential or global plugin is needed.
