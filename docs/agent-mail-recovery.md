# Agent Mail Recovery

This is the harness-facing recovery guide for Agent Mail. Use it when an agent needs to diagnose the agent's own mail, outbound delivery state, or autonomy policy from the local runtime side.

The hosted-service operations runbook lives in `ouro-work-substrate` at `docs/mail-recovery-runbook.md`. This document is the agent-side companion: what the agent can run itself, what needs the human, and what evidence is safe to record.

## Current Production Proof

Current production proof state as of April 23, 2026:

- `ouro.bot` MX points to `mx1.ouro.bot`.
- `mx1.ouro.bot:25` reaches the hosted Mail Ingress edge.
- Mail Ingress advertises STARTTLS from mounted PEM secrets.
- Hosted Mail Control can ensure native addresses like `<agent>@ouro.bot`.
- Hosted mail storage is Azure Blob Storage with encrypted message and raw MIME payloads.
- The harness stores private mail keys and hosted Blob reader coordinates in the owning agent vault `runtime/config` item.
- ACS domain/provider smoke and final autonomous-send enablement remain human-gated proof work.
- The agent's mailbox is not a copy of the human's inbox: forwarding a human mailbox into it, and MBOX archive imports, are retired. The agent reaches the human's own mail through direct doors such as the `hey` CLI.

## Recovery Map

| Failure mode | Agent-runnable | Human-required | Body-safe evidence |
| --- | --- | --- | --- |
| mail silently stopped arriving | Run `ouro doctor --category Mailroom` and read the `mail ingest liveness` check, not the `mailroom` check next to it. The `mailroom` check only proves a mailbox is configured, and its message count is cumulative so it can never fall — a configured-but-dead pipe passes it forever. `mail ingest liveness` reports the age of the newest ingest and fails past 7 days (warn past 72h, since the agent's own mailbox is as bursty as chat; override per agent with `senses.mail.freshness.{warnAfterHours,failAfterHours}` in `agent.json`). A stale result almost always means the mailbox keyIds no longer match the vault after a server-side rotation — follow the "hosted registry/vault key drift" row next. | Vault unlock, or provider help when the rotation must be reversed rather than re-issued. | Age since last ingest, last-ingest timestamp, mailbox key ids, no private keys. |
| DNS/MX drift | Check hosted operations docs, inspect the latest DNS workflow artifacts, and ask the substrate repo workflow to run backup/plan/verify before any apply. | Registrar/API credential access must be in the agent vault; intentional cutover or outbound provider-auth record changes need human confirmation. | DNS answers, provider record ids, plan diff, no secret headers. |
| malformed file-backed access log | Keep the good audit rows visible, skip malformed/truncated JSONL tail lines, and surface a warning that names how many lines were skipped. Treat the warning as evidence of a local file-write issue, not as permission to hide the rest of the audit trail. | None unless the underlying disk/file-write problem needs broader machine repair. | Warning count, surviving access-log rows, file path, latest valid audit timestamp. |
| daemon stopped or worker state stale | Start with `ouro status` and `ouro doctor`, not cached `runtime.json` alone. If the daemon is down or the worker pid is missing, run `ouro up`, then re-check Mail sense health, worker liveness, and recent runtime log events. If you have just rebuilt or swapped the installed CLI `dist` and `ouro up` reports the background service was already running, that is not a code reload; force a real worker restart with `ouro down` followed by `ouro up`, then confirm the worker pid changed before trusting live behavior. | None unless the restart reveals a real provider/browser auth problem that truly needs human action. | Daemon tombstone reason/time, live worker pid, latest runtime log event, `ouro status` output. |
| hosted authority and local cache diverge | Run `ouro doctor --category Mailroom`. The hosted index authority check uses read-only authority observation and compares complete hosted IDs/metadata with the reconstructible local search cache, explicit plaintext/encrypted provenance, current decryption keys, and durable per-message missing-key receipts. If authority is sound and doctor reports only cache divergence, run `ouro mail sync-cache --agent <agent>`; it requires consecutive equal authority fingerprints within three passes, bounds body work to 20 workers, prints progress/heartbeat output, converges local cache files atomically, and does not mutate hosted mail. If authority is transient, malformed, duplicate, or unavailable, preserve local state and repair that fault first. | Vault unlock or provider help only when fresh credentials/hosted authority cannot be resolved. | Canonical counts/fingerprint, cache counts, message IDs and key IDs only; no bodies or key material. |
| unreferenced encrypted raw mail objects accumulate (a lost ingest race, or an upload whose commit never landed) | Run `ouro mail sweep-orphans --agent <agent>` for a dry run that prints counts only, then `ouro mail sweep-orphans --agent <agent> --live`. It deletes only encrypted raw objects no committed message references; objects younger than 24 hours and anything referenced at delete time are kept, and it deletes nothing if any committed message cannot be read. Safe to rerun, so a periodic agent habit may run it. | Vault unlock when fresh credentials cannot be resolved. | Object counts only; no names, bodies or key material. |
| hosted registry/vault key drift | Run `ouro account ensure --agent <agent>` or `ouro connect mail --agent <agent>`; the command calls hosted Mail Control when `workSubstrate.mode` is `hosted`. If the ensure response names key ids absent from the vault, rerun with `ouro account ensure --rotate-missing-mail-keys` or `ouro connect mail --rotate-missing-mail-keys` so the harness rotates only the missing hosted keys and stores the fresh one-time private keys. | rotation cannot recover mail already encrypted to a lost private key; it only makes future mail decryptable. Human/provider help may still be needed if old messages matter. | Mailbox key ids, ensure/rotation counts, hosted Blob coordinates, no private keys. |
| Blob reader or decryption failure | Run `ouro status`, `ouro doctor`, then rerun `ouro connect mail` after vault unlock if Mailroom config is missing. Check `AUTH_REQUIRED:mailroom` messages and missing-key warnings. `mail_recent`, `mail_search`, `mail_body` and `mail_thread` should keep working around undecryptable records and name only body-safe message/key ids. | Human may need to unlock or repair the owning agent vault. Mail already encrypted to a lost key needs that exact old key restored; rotation only repairs future mail. | Runtime item path, key id, Blob account/container, sanitized error or warning. |
| delivery event missing | Inspect `mail_access_log`, outbound provider ids, and hosted Event Grid/Event Grid subscription status from the substrate runbook. `submitted` is not final delivery. | Provider console or ACS domain verification may need human/provider access. | Provider message id, Event Grid event id, canonical outcome, safe provider status. |
| autonomy kill switch | Inspect `mailroom.autonomousSendPolicy`; if disabled or `killSwitch` is true, autonomous sends must fall back to `CONFIRM_SEND`. Test with a low-risk draft before changing policy. | Human explicitly approves autonomous-send enablement, allowed recipients/domains, recipient/rate limits, and kill switch changes. | Policy id, decision code, fallback, recipient list/count. |
| discarded/quarantined recovery | Use `mail_recent` with `placement` discarded or quarantine, `mail_screener`, `mail_decide restore`, and `mail_access_log` to explain or restore retained mail. | Family-authorized human decides sender policy changes. | Previous/next placement, actor, reason, retained drawer counts. |

`mail_recent` is a recency inspector, not a proof surface for absence. `mail_search` searches the full visible corpus so older mail stays discoverable after newer mail arrives. Natural anchor lists are valid search input: literal phrases, `OR` disjunctions, and simple comma-separated booking-code/vendor lists should all work. On a hosted store, `No matching mail.` is only proof of absence when the search index is current; when the tool says the index is incomplete or stale, run `mail_index_refresh` before calling something missing.

## Operator Posture

Agent-runnable:

- `ouro account ensure`
- `ouro connect mail`
- `ouro mail sync-cache --agent <agent>`
- `ouro status`
- `ouro doctor`
- `mail_status`
- `mail_recent`
- `mail_screener`
- `mail_access_log`

Human-required:

- Approving a sign-in on their phone, and confirming the registrar/DNS cutover (the agent does the browser and DNS work itself).
- Vault unlock or vault replacement when the agent cannot access the owning vault.
- Final approval for autonomous native-agent sending.

Do not parse vault item notes. Notes are for human/agent orientation. If a recovery workflow needs machine-readable facts such as a credential item path, driver, resource allowlist, endpoint, or secret field name, those facts belong in explicit config or a workflow binding.

Treat cached `runtime.json` files as hints, not truth. Live daemon/worker state comes from `ouro status`, `ouro doctor`, and the current process/runtime logs.

When a mailbox contains messages encrypted to a missing old private key, do not let that single record collapse the whole mailbox read. Treat the warning as recovery evidence, continue with decryptable messages, and only ask for human help if the old message itself matters enough to hunt for the old key.

Graceful degradation contracts to preserve:

- `mail_access_log` keeps readable audit rows visible and says `warning: skipped N malformed file-backed mail access log line(s)` when the local JSONL tail is malformed.
- `mail_recent` and `mail_search` keep decryptable mail visible and say `N mail message(s) could not be decrypted` when older records were encrypted to a missing key.
- `No matching mail.` plus that decrypt warning means "no readable match," not "mail never existed."
- `mail_thread` should say the message `could not be decrypted` instead of silently pretending the message is absent.

## Evidence Rules

Safe evidence:

- Message ids, provider event ids, provider message/operation ids, DNS record ids, key ids, status codes, safe summaries, and timestamps.

Unsafe evidence:

- Provider keys, TLS private keys, raw MIME, message bodies, private mail keys, vault unlock material, bearer tokens, and full credential payloads.

When in doubt, write down the path to the evidence and the body-safe summary, not the secret or message content itself.
