# Known issues and recovery

A short runbook for bugs we've encountered and how to recognize / recover
from them. Add to this when you find a new one.

## Private Runtime Spend Boundaries

Starting the private runtime worker is process supervision, not a model turn.
Denied/default private-runtime policy records or queues work with zero provider calls.
Provider-readiness pings are explicit readiness checks, not private turns.

## Teams retries an activity or a reply acknowledgement is lost

Teams message admission records an immutable receipt in the session's existing
`<session>.turn.lock` SQLite database before starting a turn, steering an active
turn, or queuing a quoted follow-up. Receipt identity includes the bot, channel,
tenant, actor, conversation and incoming activity ID; text and quote target are
hashed separately to reject conflicting reuse. The database stores hashes and
admission time, not message text or raw identity. Identical text with a new
activity ID remains a new request.

An identical retry reports `channel.teams_request_stage` with
`stage: duplicate_held` and `outcome: not_replayed`. This means only that the
activity was previously admitted, **not** that execution or delivery completed.
Receipts survive process restart and `/new`. A process lost after admission can
therefore leave an unanswered request held rather than risk repeating its tools
or an uncertain send. A missing production activity ID, corrupt database,
conflicting payload, write-lock timeout or full receipt store fails admission
before model execution. The existing local developer mode permits ID-less
fixtures without durable deduplication.

**Recovery**: inspect the correlated request stages and actual conversation
before deciding whether new work is needed. Do not delete the lock database,
clear receipts, or automatically replay a held activity. If execution is still
needed, a genuinely new message must carry a new activity ID. New receipts fail
closed once the database reaches 64 MiB; existing receipts are never evicted.
Storage failure or capacity exhaustion requires preserving receipt evidence and
repairing the underlying storage before resuming new work.

A failed reply send with no acknowledgement is uncertain, not proof of
rejection. Normal message replies use the SDK's single-attempt, awaitable
`send` API and standard typing indicators, rather than its cumulative HTTP
stream: that stream queues void emits and retries unknown transport errors
internally. Accepted sends retain the incoming reply target and AI labels.
The adapter does not resend an uncertain reply as split-message recovery.
Splitting is permitted only after a structured HTTP 413 response and only when
the text can actually be reduced. Neither a healthy tunnel nor a held retry
proves a successful human conversation.

## BlueBubbles is running but inbound messages are silent

**Symptom**: the BlueBubbles app/process and Ouro daemon look healthy, but new iMessages do not reach the agent.

**Detection**: run `ouro doctor` and `ouro bluebubbles host status --json`. Host status deliberately separates app presence, LaunchAgent state, current process state, and bounded HTTP health. Doctor separately reports whether the Ouro-owned webhook is exact, missing, drifted, API-unreachable, or auth-failed. When upstream and exact webhook are healthy but there is no recent inbound evidence, doctor reports quiet/unverified: this is uncertainty, not proof of a broken pipe. Secret-bearing callback query strings are redacted.

**Recovery**: run `ouro connect bluebubbles --agent <name>` again. Standard setup repairs the native host and reconciles one owned `[*]` callback without deleting unrelated BlueBubbles webhooks. The daemon retries that reconciliation every 180 seconds. For a dedicated BlueBubbles macOS account, run only the fresh nonce-bound `human-required` command returned by Ouro in that logged-in account's Terminal, then run the matching `ouro bluebubbles host collect --request-id <id>` from the origin account. A collected launchd receipt is point-in-time evidence; current process and HTTP checks remain authoritative for current serving health.

### BlueBubbles refused: wrong or undeclared macOS host account

**Symptom**: `ouro status` or `ouro doctor` shows BlueBubbles refused with `no host account is declared`, sends fail with `the BlueBubbles server at <url> runs under macOS account "<account>", but the agent's iMessage host is "<host>"`, the webhook check reports `host-account-refused`, incoming iMessages stop arriving because webhook events are answered with HTTP 403, or `ouro bluebubbles host install|repair` exits with `BlueBubbles host setup refused for macOS account "<account>"`.

**Cause**: the agent's `senses.bluebubbles.hostUsername` is unset, or the BlueBubbles server that `bluebubbles.serverUrl` reaches runs under a different macOS account. Ouro fails closed here so an agent never sends iMessages from, or reads incoming iMessages of, a human's personal Apple ID.

**Recovery**: run the BlueBubbles server under the declared account and point `bluebubbles.serverUrl` at it (`ouro connect bluebubbles --agent <name>` sets this up). If `hostUsername` is unset, a human sets it to the macOS account signed in to the agent's own Apple ID; agents should not choose it themselves. To remove a BlueBubbles server installed under the wrong account, run `ouro bluebubbles host remove` in that account. Ouro does not remove webhooks it registered on that server before this check existed, because it will not act on a server under another account; until the server is removed, it keeps posting events that Ouro answers with HTTP 403 and ignores.

Do not send a synthetic iMessage just to make the diagnostic green. A real new inbound message may add evidence later, but diagnosis itself remains read-only.

## Doctor reports a hosted-mail cache mismatch

**Detection**: the Mailroom category compares a bounded, read-only hosted index authority snapshot with local search-cache metadata, projection, and key provenance. A mismatch means the reconstructible local cache is stale, malformed, or incomplete; it does not mean hosted mail is missing.

**Recovery**: run `ouro mail sync-cache --agent <name>`. The command refreshes credentials, re-observes complete hosted authority, and accepts convergence only after consecutive equal fingerprints within at most three authority passes. Body work uses at most 20 concurrent body reads; foreground output reports settlement and emits a 30-second heartbeat during stalls. Durable per-message missing-key receipts let unchanged unavailable encrypted records remain explained without repeated body downloads. The command atomically repairs only the local cache and does not mutate hosted mail. Definitive auth/config faults must be repaired first; transient or ambiguous authority does not authorize local deletion.

## Doctor identifies an oversized agent log stream

Run only the exact command doctor prints, such as `ouro logs prune --agent <name>`. A prune candidate must be a canonical direct `<name>.ouro` directory with present `agent.json`; directories without `agent.json` are task/work directories, not agents. The command rejects unsafe names, unknown bundles, symlinked bundle/log paths, and symlinked or non-regular active/generation entries before rotation. There is no aggregate or path-shaped prune command.

## Agent `state/` grows from legacy session archives or local mail copies

The v1 daemon runs automatic state retention (`runAgentStateRetention`) for home-bundle agents 10 minutes after start and every 24 hours thereafter. Legacy `state/sessions/**/*.archive.ndjson` files unmodified for at least 7 days are streaming-gzipped to `.archive.ndjson.gz` after a verified SHA-256 gunzip round-trip; compressed files remain readable with `gunzip`, and live `<session>.json` files and symlinks are skipped. Once an agent's mail is hosted (`mailroom.azureAccountUrl`), files in `state/mailroom/messages/` and `state/mailroom/raw/` unmodified for at least 30 days are gzipped with the same SHA-256 check, and gzipped copies are deleted (up to 5,000 per pass) only after Azure Blob is proven to hold the matching mail (`rawSha256`, `rawSize`, and a non-empty `rawObject`). Local-only mail stores and any unconfirmed copies stay on disk.

Check daemon logs for the counts-only events `daemon.state_retention_session_archives`, `daemon.state_retention_mailroom`, `daemon.state_retention_mailroom_proven_copies`, and `daemon.state_retention_error`. For live session recall retention (`state/sessions/.../<session>.json` in v1; `state/ouro.db` and `ouro-v2 db compact` in v2) and full rules, see [`docs/state-retention.md`](state-retention.md).

## A rollback unexpectedly advances on restart

After an update broke something, `ouro rollback` takes both programs back: `ouro` and `ouro-v2` each return to the version they had before. `ouro rollback 0.1.0-alpha.N` takes back `ouro` alone, and `ouro rollback v2-2.0.N` takes back `ouro-v2` alone. What went back stays there for seven days or until `ouro update`, and a second `ouro rollback` puts both programs back where they were. `ouro version` shows what is installed, what a rollback returns to, and until when updates wait.

For `ouro` itself, exact rollback intent is persistent. The standard Ouro bootstrap installs/verifies the stable recovery launcher before version intent is first committed. `ouro rollback <version>` installs and validates the selected runtime, then atomically pins and activates it. Ordinary `ouro up` preserves that pin. To leave the pin, run `ouro update`, or `ouro up --latest`, which changes the intent only after the latest version passes preflight. If an update is interrupted, rerun `ouro up` and the installed recovery launcher reconciles the installed link to the last committed intent.

A rollback pin records when it was written. The unattended updater (below) honors it for seven days, then rewrites the intent to `latest` and resumes updates; a pin written before pins carried a timestamp gets one written into `version-intent.json` the first time the updater sees it. `ouro update` and `ouro up --latest` leave the pin immediately; if `ouro update` then can't reach a release or install it, the pin stays. Startup never downgrades: when the newest release any source reports is older than the installed version (a lagging mirror or a failed lookup), `ouro up`, including `--latest`, keeps the installed version, records it as the `latest` intent and says so; going back to an older version takes `ouro rollback <version>`.

Rolling back below `0.1.0-alpha.905` stops unattended updates. The updater agent runs whatever `ouro` the launcher activates, and versions before `0.1.0-alpha.905` have no `self-update` command, so each hourly run fails until a human runs `ouro up --latest` (or `ouro rollback` to `0.1.0-alpha.905` or later).

## A machine stays on an old Ouro version

Ouro updates itself without the daemon. On macOS, `ouro up` and `ouro update` install a launchd agent, `bot.ouro.updater` (`~/Library/LaunchAgents/bot.ouro.updater.plist`), that runs `ouro self-update --unattended` at login and every hour. On a Mac where every agent runs on `ouro-v2` they don't install it: `ouro-v2`'s own hourly job runs the same pass ([Updates at a lull](../engine/README.md#updates-at-a-lull)), `ouro-v2 doctor` shows its result, and `"autoUpdate": false` in any agent's `agent.json` holds it. `ouro self-update status` says which of these keeps this Mac updated. Elsewhere (Linux, outside a container and `ouro dev`), unattended updates are off until someone turns them on for that machine with `ouro self-update enable`, because on a small device an install (with npm, about 170 MB at peak and a full copy on disk) competes with everything else the device runs. Once on, the daemon is the schedule: when its half-hourly update check sees a newer release, it starts `ouro self-update --unattended` as its own process group, so the pass outlives the daemon restart it performs, unless a pass already holds the lock. That pass runs under `ionice -c 3` and `nice -n 19` when the host has them, and installs without optional dependencies unless the machine was enabled with `--full`. `ouro self-update disable` turns it off again, and `ouro self-update status` shows the setting, which lives in `~/.ouro-cli/self-update.json`. Each pass:

1. Honors a fresh rollback pin and expires one older than seven days.
2. Asks registry.npmjs.org, the npm registry configured on this machine, and GitHub releases for the newest `@ouro.bot/cli`, and installs from whichever source serves it. After publishing to npm, CI downloads the exact tarball npm serves (checked against the registry's integrity hash), attests its build provenance, and attaches it to a GitHub release, so a network that blocks registry.npmjs.org or a lagging npm mirror does not strand the machine. The updater trusts a GitHub release only when `github-actions[bot]` created both the release and the asset, the tag is `v<version>`, and the asset URL is `https://github.com/ourostack/ouroboros/releases/download/v<version>/ouro.bot-cli-<version>.tgz`. When nothing is newer, the status detail names any source that did not answer.
3. Stops before installing, as `install-failed`, when the disk holding `~/.ouro-cli` has less free space than the new version will use plus 64 MiB plus the machine's reserve (`--reserve-mb`, default 0), or, when npm has to run on a lean machine, less than the 3.5 times that size npm fills while it works; a half-written install on a small device can leave no room for anything else. On Linux it also stops while `MemAvailable` is below the machine's floor (`--min-mem-available-mb`, default 250 MB, the same default as the service's). If space is tight, the updater removes spare versions and measures again. Only if the install still won't fit, and removing the previous version would free enough, does it remove that one too; otherwise it refuses and keeps it. When that would make room for the release but not for an npm install, it downloads the release first and keeps the previous version if npm turns out to be needed. If an update then fails, the `previous` link to the removed version goes and `~/.ouro-cli/update-state.json` keeps its name (`removedPrevious`), so `ouro rollback` still returns to it by downloading it. It keeps the current version for rollback and protects the running daemon's version and the launcher's target. When the release locks the same dependencies as an installed version (most neighbouring releases do), npm doesn't run: the pass downloads the release's tarball, checks it against the published digest, unpacks it, and hard-links the installed version's `node_modules`, so a version adds only its own files to the disk. Otherwise npm installs it, without install scripts, after the disk and memory checks run again for a full copy. It keeps five versions, or the machine's `--keep-versions` (at least 2), current and previous first. While an installed version waits for its switch it takes the previous one's place if there is no room for both. `ouro rollback` downloads a removed version again. The updater validates the installed payload and runs its `--version` before activating it.
4. Restarts the daemon on the new version only if it was already running, and confirms that it comes up healthy on that version or a newer one. Linux runs the selected entry directly with a smaller V8 nursery for the smoke test and `ouro up`, not for the daemon. It reserves 80 MiB above the configured floor for this path, not the 128 MiB for an overlapping launcher. The restart leaves global npm wrapper sync to a later `ouro up`. If the running, linked and recorded versions differ, pruning keeps those copies until handoff even if they exceed the normal retention count. A newer release that came up meanwhile counts as healthy, not as a failure. A stopped daemon stays stopped.
5. If the restarted daemon is not healthy, reactivates the previous version, pins it with reason `auto-rollback`, and never retries the failed version. It restarts the daemon on the previous version only when the failed version is what runs or nothing answers, so a rollback never stops a daemon answering on another version. If memory is short it waits for room first, then restarts anyway, because no later pass starts a stopped daemon. A newer release replaces the auto-rollback pin.
6. If nothing is newer but a running daemon still reports an older version than `CurrentVersion` (a pass was killed between activation and restart), restarts it on `CurrentVersion` with the same health check and rollback.

`CurrentVersion` is swapped atomically (a new link renamed over the old one). A pass holds `~/.ouro-cli/self-update.lock` for as long as its process lives, and `ouro up` takes the same lock for its own update check: while another process holds it, `ouro up` skips installing and leaves updating to the holder (this includes the `ouro up` a pass runs to restart the daemon), and it does not reload the updater agent. The lock is reclaimed once its owner is gone or the lock is more than two hours old, so a crashed pass never blocks updates. The plist runs `/opt/homebrew/bin/node` or `/usr/local/bin/node` when one has the same major Node version as the CLI, so switching nvm versions does not rewrite it. The updater runs `ouro up` with stdin closed and `OURO_UNATTENDED=1`, so its prompts take their default answers instead of waiting.

If every install source reports a missing version (`ETARGET`) or a 404 on the release tarball, the updater records `deferred` and tries again next pass. If every attempt runs out of time, it records `install-timed-out`, keeps the active version and retries on the next pass. A release without a matching dependency lock goes straight to npm after the sharing check. If any source reports a different error and none succeeds, the updater records `install-failed` with each source's reason. A completed npm error such as `ETIMEDOUT` takes priority in `ouro up` and turns doctor red even if the whole pass times out waiting for another source.

If `--version` runs out of time before activation, the updater records `check-timed-out` and leaves the current version active. If the same release is still the latest, the next unattended pass checks the installed copy again without downloading it. If validation fails or `--version` finishes with an error or the wrong version, the updater records `rejected` and waits for a newer release.

`ouro status` reads `~/.ouro-cli/update-state.json` and reports any mismatch between the daemon's running version, the `CurrentVersion` link and the version recorded in `version-intent.json`. It does not change the selection. `ouro status --json` includes `versionDrift` when they disagree. The `Updates:` line starts with `needs attention` after a day of deferrals, when the last pass failed, when the updater has not run for three hours, or when the launchd agent is missing. A new download doesn't reset the day. On the first overdue pass, the updater queues one private note for the local scheduler agent and asks the daemon to wake it. The note names the running and waiting releases, the reason and the retry command. If either step fails, status says which one. Once the note is queued, the next pass retries only the wake.

To take an installed update without downloading or touching ouro-v2, run `ouro update <installed-version>` with the version on the `waits` line or in `ouro version`. It takes the update lock, checks the installed copy and memory, records the choice for future starts and restarts a running daemon with the usual health check and rollback. It doesn't pin: later updates continue. Going backwards takes `ouro rollback <version>`. Run `ouro update` to update both programs to the newest release and reinstall the updater agent; `ouro update --check` only checks.

## The daemon refuses to start: "another daemon already answers"

A starting daemon checks its socket first. If another daemon still answers there, it stops before it touches anything: it doesn't apply updates, signal leftover Ouro processes or unlink the socket. Every normal replacement (`ouro up`, a launchd bootout, a staged restart) stops the old daemon first, so this only happens when two daemons race for one socket, for example a test daemon that kept the default `/tmp/ouroboros-daemon.sock` under a temporary `HOME`. Run `ouro stop` to replace the live daemon, or give the second daemon its own `--socket`.

## The daemon refuses to start on a FAT or exFAT home

`~/.ouro-cli` needs Unix sockets, symlinks and file permissions, which FAT and exFAT don't have. On Linux, `ouro up` and the daemon check the filesystem (read-only) and stop with a message naming it. Set `HOME` to a directory on ext4 or another POSIX filesystem; on an appliance, use its ext4 data partition, not removable or media storage.

## `ouro status --json` times out

Status has a command-specific 5,000 ms end-to-end socket-operation deadline; long agent turns keep their longer command timeout. A timeout still returns parseable diagnostic JSON classified as `timeout`, rather than hanging for the general ten-minute command window. This distinguishes a deadline from immediate socket unavailability, but does not by itself prove whether the timeout occurred before or after connection. Run `ouro doctor` or `ouro up` as indicated by the accompanying details.

## Codex or another dev-tool host appears frozen around an Ouro MCP call

Run `ouro mcp doctor --agent <name> --json`. The bounded canary records capture time, child PID, protocol phase, duration, exit code/signal, and sanitized stderr. It returns exactly one evidence classification: `ouro-bridge-failed`, `ouro-bridge-healthy-at-capture`, or `host-stall-unexplained`. Pass `--host-stall-observed` only when the host stall was independently observed. A healthy bridge at capture does not prove Codex caused or did not cause an earlier stall, and `host-stall-unexplained` intentionally preserves that uncertainty. Re-run `ouro setup --tool codex --agent <name>` when registration or bridge evidence fails, then open a fresh Codex session because existing MCP subprocesses keep their old runtime.

## "Agent only produces `<think>` content with no answer" — MiniMax replay rejection

**Symptom**: agent sends MCP / CLI / BB messages but the operator sees
empty replies, raw `<think>...</think>` tags, or the diagnostic
"(agent produced reasoning but no final answer this turn — try
again, or check the session transcript for the trace)". The agent's
session shows many user messages in a row with no assistant messages
in between.

**Trigger**: MiniMax-M2.7 (and likely other MiniMax reasoning
variants) sometimes emits an assistant turn that contains both
inline `<think>...</think>` reasoning AND tool_calls. When that
combination is replayed in a subsequent turn, MiniMax rejects with
HTTP 400 error 2013 ("tool result's tool id not found"). Once a
session has one such poisoned assistant message, every subsequent
turn fails the same way and the failover layer fires repeatedly.

**Detection**: search the daemon log for `tool result's tool id` —
if it appears repeatedly with the same `call_function_*` id, the
session is poisoned. Confirm by reading the session JSON and looking
for an `assistant` event whose `content` field starts with
`<think>` AND whose `toolCalls` array is non-empty.

**Recovery (post-#612, alpha.492+)**: this is now self-healing. The
load-time repair in `sanitizeProviderMessages` strips inline `<think>`
blocks from any assistant message that also has tool_calls, and
inserts an explanatory synthetic tool-result that tells the agent
what happened. Just restart the daemon — the next turn will load
the cleaned shape and proceed normally.

**Recovery (pre-#612, manual)**: edit the session JSON directly.
Find the affected assistant event, set its `content` to either an
empty string or null, and add a synthetic tool event right after it
with the same `tool_call_id` and any non-empty `content`. Restart
the daemon.

## "Agent replies to itself in iMessage groups"

**Symptom**: the agent's own outbound message in a group chat appears
back in the conversation as if from another participant; the agent
then responds to it.

**Trigger**: BlueBubbles re-broadcasts the agent's own outbound
message back through the WebSocket with `isFromMe` missing or false.
The harness's only self-detection check was that single flag — in
direct chats the flag is reliable, in groups it isn't.

**Detection**: search the BB sense log for `senses.bluebubbles_self_handle_filtered`
events. That event indicates the secondary guard caught a real echo.
If you see consecutive replies in a group where the agent seems to be
talking to a phantom version of itself, this is likely the cause.

**Recovery (post-#610, alpha.488+)**: configure
`bluebubbles.ownHandles` in the agent's vault config to list the
agent's known iMessage handles (phone numbers and/or email
addresses). Run `ouro connect bluebubbles --agent <name>` and
populate the new prompt — it accepts comma-separated values. The
`isAgentSelfHandle` guard catches echoes that the `isFromMe` flag
missed.

## "Heartbeat keeps firing 'fresh work arrived' even after rest + HEARTBEAT_OK"

**Symptom**: the agent's private-runtime heartbeat appears to be in a
self-sustaining loop; rest is repeatedly rejected with "fresh work
arrived for me this turn — inspect the pending messages above and
take the next concrete action before you rest" even though the
top-level state is quiet.

**Trigger**: the rest tool's gate at `core.ts` reads from the turn-
start snapshot of `pendingMessages`. The snapshot doesn't update
mid-turn — so once pending was non-empty, every rest call within
the same turn gets the same rejection forever. PR #607 capped
*consecutive instinct turns* at 3; this is a different shape, an
*intra-turn* gate.

**Recovery (post-#611, alpha.491+)**: the gate is now once-per-turn.
The first rest call within a turn is rejected if pending work was
present at turn start; subsequent rest calls in the same turn pass.
The agent gets notified once and can then process or rest as needed.
Look for `engine.fresh_work_gate_fired` info events — they fire
exactly once per turn the gate triggers.

## "Repeated heartbeat probes make rest feel like failure"

**Symptom**: an agent cleanly rests with `status=HEARTBEAT_OK`,
then the harness/test loop fires the same heartbeat again a minute
later. The transcript can start to feel accusatory: the agent has
already verified there is no work, but is summoned again to prove it.

**Trigger**: heartbeat dispatch used to be observation-only for
runaway detection. It warned about suspicious cadence but still woke
the model for each duplicate heartbeat, even when the previous
heartbeat ended in clean `HEARTBEAT_OK` and no pending work existed.

**Recovery (post-inner-distress-relief)**: `HEARTBEAT_OK` is treated
as a valid quiet state. Repeated heartbeat messages inside the quiet
window are accepted by the worker without another model turn while
the pending queue is empty. Real work still gets through: pending
messages, explicit pokes, awaits, chats, and non-heartbeat habits drop
the quiet state and run normally. Look for
`senses.heartbeat_ok_rest_reused` info events when the worker reuses
the prior clean rest.

## "MCP empty-reply diagnostic appears even though the agent is actually thinking"

**Symptom**: operator sees "(agent produced reasoning but no final
answer this turn — try again, or check the session transcript for
the trace)" in their MCP client.

**Trigger**: the model emitted a complete `<think>...</think>` block
but no tool call AND no post-think text. With `tool_choice: required`
this is a model-side violation; MiniMax doesn't strictly enforce
the constraint for reasoning models.

**Recovery (post-#611, alpha.491+)**: the engine retries up to two
times with a corrective nudge ("no tool was called this turn — emit
the tool call now"). After cap, falls through to the diagnostic
shown above. Look for `engine.no_tool_call_retry` warn events. If
the diagnostic still appears after publish, the model is genuinely
stuck — re-prompt with simpler input or switch providers.

## AX rule for any future repair logic

**The agent must always have full awareness of its own state and any
failures.** When you write a session repair, message rewrite, or
sanitization pass, ask:

1. Does the agent's next turn see a clear signal of what was changed?
2. Can the agent take a concrete next action based on that signal?
3. Is the original information preserved somewhere (audit log, side
   field, nerves event) for human investigation?

If the answer to any of these is "no," the fix is incomplete. Silent
strips, silent rewrites, and silent migrations all degrade the
agent's ability to do their work.

The synthetic tool-result message after a session-repair is the
canonical place to surface "what just happened" to the agent —
write it like a post-incident note: cause, mitigation, suggested
next action. See `buildSyntheticToolResultMessage` in
`src/heart/session-events.ts` for the pattern.

## Regression test bundle

Provider replay-rejection bugs have a dedicated regression bundle
at `src/__tests__/heart/provider-replay-regressions.test.ts`. The
file exists as a documentation index — when a provider rejects on
what looks like a valid turn, grep that file first; the shape may
already be captured.

When you encounter a NEW replay rejection: capture the shape from
the daemon log, write the test BEFORE the fix (it should fail),
land the fix, verify the test passes. Each entry there cites the
PR + the runbook entry above.

## Sanitize-pass repair quick reference

`sanitizeProviderMessages` runs before every replay and applies a
fixed pipeline of repairs. Each repair emits a structured nerves
event so an operator can grep and quantify how often a given shape
occurs in real traffic. The four classes shipped so far:

| repair | nerves event | trigger | recovery shape |
| --- | --- | --- | --- |
| inline `<think>` + tool_calls | `engine.inline_reasoning_stripped` (info) | persist time | strip the `<think>` block from `content`, preserve original on `_inline_reasoning` |
| inline `<think>` on load (legacy) | `mind.session_invariant_repair` (info) | session load | same strip, plus an explanatory synthetic tool result for affected `tool_call_id`s |
| orphan tool result | `mind.session_orphan_tool_result_repair` (info) | sanitize | drop tool messages whose preceding assistant has no matching `tool_call_id` |
| invariant violation | `mind.session_invariant_violation` (info) | validate | reported but not repaired — operator action only |

When a session looks stuck, search the daemon log for these event
names — the meta tells you what was repaired, how many times, and
which call ids were affected. For deeper inspection of which
specific repairs *would* run on a saved session without committing,
the sanitize pipeline is testable as a pure function (see
`src/__tests__/heart/provider-replay-regressions.test.ts` for the
shape of an isolated repro).
