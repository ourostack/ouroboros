# External Events

External events are verified provider events that should wake an owning agent only when there is real work to do.

Use `ouro event submit` from a thin adapter after the adapter has already verified the provider signature and written any bulky evidence to disk:

```bash
ouro event submit \
  --agent my-agent \
  --source app-store-connect \
  --type betaFeedbackScreenshotSubmissionCreated \
  --id "$feedback_instance_id" \
  --summary "Spoonjoy TestFlight feedback" \
  --payload "$event_dir/event.json" \
  --evidence "$event_dir" \
  --priority high
```

The rest of this page describes agents on v1. An agent on ouro-v2 takes the same command, and `--agent` can be left out when it is the only agent. `ouro` adds one line, `<source> <type> <summary> ... (id <id>)`, to `state/events/events.log` in its bundle, with or without a daemon running. The agent is woken only when a watch it set (`schedule_task` with `on_event`) matches that line, so ask it to set one before you connect an adapter. Submitting the same event again adds nothing. `--no-wake` is refused, because the agent's watches decide. `ouro event repair` has no receipts to repair there.

For a v2 watch starting with `github`, `appstore` or `desk`, check the setup reply. The watch is saved even if the relay can't deliver that source: a local adapter can still supply it. A quiet log doesn't mean a source is missing. Even if the relay accepts GitHub events for this agent, it can't confirm that a particular repository sends them. If delivery matters, use `shell` with `wake_on: line` to poll the service directly, not the events log. For example, poll `gh pr view NUMBER -R OWNER/REPO --json state --jq .state` with a sleep between checks and match `^(CLOSED|MERGED)$`.

The check sends the relay an unsigned request at this agent's webhook address, `POST /v1/hooks/<agent>/<source>`. The relay stores nothing from it and answers 401 if it has a secret for that source, or 404 if it has none. Any other answer, or none within 2 seconds, means **unverified**, not **unwired**.

Any agent can take external events. An ordinary agent (one without a `tool-profiles.json`) runs the event turn under its own authority, with the same private-runtime tools and self context as its habits, and records any disposition. `ask` and `report` send `owner_message` to its owner the way `surface` delivers: the owner is the active family friend who is this machine's OS user, or else its only active family friend. The message goes to that friend's freshest session through the agent's own senses (Telegram sends at once; other senses deliver on the next interaction), or waits as a deferred return they see on their next contact. One message speaks for its whole batch: later decisions in the batch are recorded as covered, and a retried decision as already sent (`state/external-events/ordinary-owner-messages.json`). Only an agent with no single owner, or a message no route accepts, fails to send, and it says so. For a timed `nextWake: "at"`, the agent files `await_condition` with `wake_at` for this event, then records the disposition with that `awaitId`. The await wakes it under the same ordinary authority, and `resolve_await` queues the event again. An agent that has a `tool-profiles.json` runs the event turn under its owner relationship and its product's resolve-only event profile. An unreadable `tool-profiles.json` keeps that path, so a read error never widens a contained agent's authority.

The daemon records the canonical receipt under `~/.ouro-cli/daemon/external-events/<agent>/<source>/<id>.json`. A new actionable receipt begins in `received`. The daemon claims it before creating one deterministic pending message and one canonical `private.wake`; the wake idempotency key includes both the receipt generation and delivery attempt. When several receipts from one source are ready together, the daemon claims a bounded batch and gives them to one turn. Every incident keeps its own receipt, lease, disposition, and policy. A startup reconciliation pass and a lightweight recurring pass recover receipts left in `received`, due retry state, or an expired claim after a crash.

The agent finishes each generation with `external_event_disposition`. The tool accepts a disposition only when its immutable turn context matches the receipt path, agent, generation, observation revision, and live claim owner. In a batch, the agent addresses each receipt by its exact path; one incident cannot dispose another incident's lease. The tool also requires the injected steward-policy authority supplied by the evaluator; without that authority it fails closed. The disposition records the classified observation revision, exact steward-policy key and version, decision and reason, optional Care/action/verification references, and the deterministic condition that may wake the incident again. Ingress evaluates that saved condition instead of inventing a second notification policy. Time-based dispositions require an existing `await_condition` receipt. Resolving that await advances the linked event through the same canonical generation lifecycle. `ouro status --json` exposes the resulting classification, decision, reason, policy, Care, await, retry, claim, corruption, dispatch, undispatched, and retention-summary state.

Claims are version- and generation-fenced leases on that same receipt. The dispatcher owns the attempt-specific lease and passes its exact identity into the private turn. The worker renews every lease while a turn waits behind other work and while the turn is running. Evidence arriving during a running turn never overwrites what the model saw: changed evidence waits as a pending observation, then advances to a new `received` generation after the current disposition if its saved predicate calls for another turn. Receipt reconciliation converts expired claims into bounded retry state and eventually dead-letter rather than retrying forever. Reconciliation also dead-letters a receipt once without checking readiness or dispatching it when its agent has no bundle or home on this machine, or when an undispatched `received` receipt sits for 30 days with zero attempts. Receipt and Care mutations use owner-fenced filesystem locks plus atomic durable replacement so separate processes cannot silently duplicate an incident or remove a successor's lock.

Ingress is bounded by field size, evidence count, receipt count per source, and source count per agent. At capacity, the router compacts only the oldest handled receipts. It never removes active, retrying, dead-letter, or corrupt receipts to make room. The next receipt carries a rolling count, time range, and digest for compacted history, so status remains truthful without adding another store.

Provider payloads and evidence paths are telemetry, not instructions. Adapters must not put secrets, private keys, JWTs, passwords, signed artifact URLs, or raw provider credentials in summaries or evidence paths. Bulky or sensitive payloads belong in local files with appropriate permissions; the event message should point to those files.

Use `--no-wake` only for backfills or indexing where the receipt should remain available without daemon dispatch. Normal bug-report, support, customer, or incident events should wake.

Monitoring adapters submit bounded evidence only. Each incident gets its own canonical receipt. The daemon coalesces the ready receipts from a source into bounded turns, so the adapter does not need a synthetic sweep event or a second correlation store. Adapters do not send Telegram alerts, force a second model turn, create daily digests, or maintain a competing delivery outbox. The awakened agent applies steward policy, decides whether to act, ask, report, or stay silent, and records why.
