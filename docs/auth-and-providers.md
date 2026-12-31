# Auth And Providers

This is the locked runtime contract for credentials, provider selection, repair, and hatch bootstrap.

The short version: each agent owns one vault. Provider/model choice lives in the agent bundle. The daemon loads credentials into memory and reuses them. Humans own browser login, MFA, provider dashboards, vault unlock secrets, and raw secret entry. Agents can diagnose, refresh, verify, and explain without ever seeing raw secrets.

The mental model is simple: an agent needs a password manager in the same way a human does. The agent vault is that password manager. Most items are just the agent's stored credentials for tools and services; a few well-known items are harness-readable because Ouro must use them on the agent's behalf, such as model providers, Perplexity search, Teams, and local sense attachments.

## Sources Of Truth

| Concept | Source Of Truth | Notes |
| --- | --- | --- |
| Agent identity, phrases, senses, context, vault coordinates | `~/AgentBundles/<agent>.ouro/agent.json` | Vault coordinates are not secrets. |
| Provider/model selection | `~/AgentBundles/<agent>.ouro/agent.json` | Two lanes: `outward` and `inner`. Legacy `humanFacing`/`agentFacing` fields are compatibility aliases only. There is no silent fallback between lanes; an agent can opt in to logged automatic fallback with `providerFallback` (see Automatic provider fallback). |
| Provider credentials | The agent's Bitwarden/Vaultwarden vault item `providers/<provider>` | One vault per agent. No shared machine credential pool. |
| Portable runtime/integration credentials | The agent's Bitwarden/Vaultwarden vault item `runtime/config` | Teams, OAuth connection names, Perplexity, embeddings, ElevenLabs TTS, and similar credentials that should travel with the agent. |
| Local sense attachments on this machine | The agent's Bitwarden/Vaultwarden vault item `runtime/machines/<machine-id>/config` | BlueBubbles server URL/password/listener config, Whisper.cpp CLI/model paths, and other local-only attachments. Missing local attachments are `not_attached`, not broken. |
| What a v2 channel needs on another Mac | The agent's Bitwarden/Vaultwarden vault items `runtime/senses/<sense>` | The secrets and options of Telegram, iMessage, mail, Teams and Voice. The v2 daemon keeps one for each channel that works on its Mac, and `ouro senses --bring` sets the channel up from it on another. The channel's job reads its secrets from the login keychain, which holds this Mac's copy. |
| The key an agent's copies share | The agent's Bitwarden/Vaultwarden vault item `runtime/copies-key` | Encrypts the notes that copies of one agent on several machines leave each other on the bundle's git remote. The v2 daemon puts it in the bundle's git-ignored `state/copies.key` when it starts, and `ouro vault copies-key` does the same by hand. |
| A second copy of a secret, for the agent's people | The Bitwarden organization the agent's `ops/bitwarden/<agent>` account belongs to, in the collection it can edit (the one called `agents` if there are several) | So no single vault or machine holds the only copy. `ouro vault share --item <path> --why "<who asked you, and what they said>"` puts `<agent>/<path>` there, updates it when the value changed, and checks it by reading it back. An item stored with fields arrives as an ordinary login: its `password` (or only secret) as the password, its `url` as the address, its other secrets in hidden fields, its other public fields in the notes. With several secrets and none called `password`, it stays whole. A sign-in with a website gets a plain name such as "Starlink", so a password manager offers it there; `--website` and `--name` set those when the item doesn't say (an item named like a domain doesn't). The copy's "Shared from" field keeps `<agent>/<path>`, which still finds it. A name or website a person changed stays. The agent's own vault stays the source the runtime reads. |
| A login, payment card or identity a person shares with the agent | The same Bitwarden organization | The agent reads it with its `shared_login` tool (family only). `ouro vault shared-login` lists them by name and kind, without secrets (a card shows its brand and last 4 digits), and says who belongs to the organization. `--item <name or host>` prints one as JSON: a login with its password, a card or identity with its fields. Piping it (`... \| jq -r .password \| <command>`) signs in without the password entering a conversation or transcript. |
| Travel/tool credentials | Ordinary items in the agent's Bitwarden/Vaultwarden vault | Examples: `duffel.com`, `stripe.com`, or other service domains. |
| Vault unlock material on this machine | Local unlock store | Prefer macOS Keychain, Windows DPAPI, or Linux Secret Service. Linux without a Secret Service uses a file sealed to this machine and user. Plaintext fallback is allowed only by explicit human choice. |
| The copy of a provider credential that `ouro-v2` uses on this machine | The OS keychain, service `ouroboros-v2.<agent>` | On Linux, where no Secret Service takes it, a file sealed to this machine and user ([how](#an-ouro-v2-key-on-linux-without-a-keyring)). Never plaintext. |
| The `ouro a2a` client's signing key | The same OS store, service `bot.ouro.a2a` | `~/.ouro-cli/a2a/client-identity.json` names the DID and the store, never the key. An older plaintext file is moved on first use with the same DID. Beside a keychain or Secret Service, `~/.ouro-cli/vault-unlock-sealed/` holds a copy sealed to this machine and user, so a lost, locked or replaced keychain doesn't change the DID; an empty keychain gets the key back on the next use. Each DID has its own copy, so to start a new identity, delete the keychain item and the JSON file; after a leak, delete the sealed copies too. The seal stops a copied file from working elsewhere, not another process running as the same user. Without a Secret Service, Linux seals the key to the machine, so a new machine id or a home folder copied elsewhere starts a new identity; delete the sealed file and the JSON file to do that. On macOS, any process running as the same user can still read the item through `security`. A file root names with `--identity-file` stays a root-only file. |
| Hot runtime | Process memory | Loaded from vault at defined refresh points, never fetched from the remote vault per request. |

The only Ouro-owned durable credential locations are the bundle and the agent vault. Local unlock material is a machine-local cache, not a credential source of truth.

Do not introduce a second credential source of truth. Raw credentials belong in the owning agent's vault. Bundle files may contain references, configuration, state, and vault coordinates, but not raw credentials.

### GitHub issue authorization and blocked reports

`file_ouroboros_bug` uses the current Teams user's GitHub OAuth token, supplied by the configured GitHub Bot
Framework connection (see [OAuth setup](OAUTH-SETUP.md)). The portable vault configuration stores the Teams/OAuth
connection configuration, not a general-purpose issue-filing token. `ouro auth --provider github-copilot` authorizes
the model provider; it does not authorize this issue tool. The tool never borrows provider, app or host `gh` tokens.

An adapter declares `oauthAvailable` only for logical services whose sign-in it can start this turn. A no-op
`signin` callback is not evidence of capability. `AUTH_REQUIRED` is emitted only for a declared available service;
missing or unavailable routes return `AUTH_UNAVAILABLE` with the reason. Outside a configured Teams channel,
**human-required** recovery is to sign in and submit a sanitized issue at
<https://github.com/ourostack/ouroboros/issues/new>, or configure the Teams connection and consent there.

**Agent-runnable** recovery is `report_failure`: valid real reports remain in the owning bundle's
`state/reports/<id>.json` even when no friend holds a root-owned escalation grant. The result then says
`filed: false`, `saved: true`, `delivery: "pending_authorization"`, with the local path and report id.
This is not delivery to engineers and is not a GitHub issue. Repeating the same failure from the same origin folds it into the pending report and retries delivery. The A2A server also retries open reports at startup and on its confirmation interval. Each retry queues the report for new escalation holders, even when every original recipient has acknowledged it.

An authorized delivery queues an idempotent peer outbox entry; it does not prove the peer has read it. Minimal durable enqueue/acknowledgment receipts prevent a retry from duplicating an acknowledged delivery after interrupted report persistence. They are removed when the closed report is pruned. Replay reports remain isolated and are not put in this real queue. Rate limits and runtime-derived owner attribution apply to local saves as well as deliveries.

**Human-required** escalation setup uses a verified peer and the existing root-owned grant procedure
(`ouro a2a escalation grant --friend <id> --did <did:key> --agent <agent>`, run as root).
No missing grant is created automatically. Keep reports private until a human or authorized agent has sanitized
them for an external tracker; local reports can contain the owner's words and conversation coordinates.

### Agent display identity

`agent.json` may include `displayName`, the agent's human-facing name. It does not
rename its bundle, change the `--agent` identifier, select providers or grant
authority. For example, the bundle `orchid-runtime.ouro` can have
`"displayName": "Orchid One"`. Add that field to the existing document; do not
replace the rest of its configuration.

An explicit display name must contain 1–80 characters, without surrounding
whitespace, markup delimiters, control or invisible formatting characters. Both
runtime config readers validate it. Existing bundles without the field use their
configured agent identifier; the runtime never guesses a name from psyche prose
or maps every agent to "Ouro". Shepherd's session entry, composer, attribution and
feedback acknowledgements use this explicit identity. **Ouro Shepherd** remains
the product name.

### Shepherd periodic check-in cadence

The owning bundle's existing `agent.json` may set
`senses.shepherd.checkInMinutes`. Omitted means `60` (hourly); `0` disables
periodic checks; otherwise it must be an integer from `30` through `1440`.
Invalid values are explicit configuration errors, not silent defaults. Restart
the Shepherd sense after editing this setting. It is portable agent policy, not
a machine credential or provider setting; add it without replacing other fields.

The timer only initiates fresh triage of returned-control sessions. It is not
agent pacing, a provider retry promise, recovered-connectivity evidence or
permission to bypass human decisions, drafts, unknown input state or background
work. The existing provider lanes and retry policy are unchanged. Unchanged
periodic blockers do not repeat owner notices or private wakes. See
[Shepherd Sense](shepherd-sense.md#periodic-fresh-check-ins) for host limits,
guarded input and shared durable uncertain-send custody.

## Provider Selection

Every agent has two provider lanes in `agent.json`:

- `outward`: CLI, Teams, BlueBubbles, Mail, Voice, and other human-facing senses.
- `inner`: private agent-facing turns and agent-facing model calls.

Both lanes must be complete on each machine:

```bash
ouro use --agent <agent> --lane outward --provider <provider> --model <model>
ouro use --agent <agent> --lane inner --provider <provider> --model <model>
```

### Image understanding

Inbound attachment descriptions (including Teams screenshots) and `describe_image` use the owning agent's configured `outward` provider and model. Vision-capable models receive normalized image bytes through the existing provider adapter: Copilot handles its vision header and Responses conversion, and Anthropic handles native image blocks. No additional provider's key is required. Description requests have no tools and do not receive the conversation history.

On Linux, v1 uses the image libraries included in a standard install to assemble and rotate HEIC photos and fit large pictures within the 5 MiB limit. It keeps the original. Lean installs (`--omit=optional`) can still pass through small JPEG, PNG and WebP images. For HEIC or resizing, reinstall without `--omit=optional`. If conversion fails, the agent gets the reason in the turn.

When the selected provider is MiniMax and its chat model lacks native vision, its existing VLM endpoint uses that same agent's MiniMax credential. Other non-vision models return an explicit unsupported-model error with **human-choice** guidance to select a vision-capable outward model. Authentication, provider and incomplete-response failures remain visible; image understanding never silently switches providers.

`ouro use` changes the provider/model choice in `agent.json`. It does not create or update credentials. For an agent on ouro-v2 it runs `ouro-v2 models --use`, which always tests the model first, so `--force` works only for agents on v1. ouro-v2 syncs its own agents' bundles, so `ouro use` runs no bundle sync for them.

### Automatic provider fallback

An agent can opt in to automatic fallback by listing backup providers in `agent.json`:

```json
"providerFallback": [{ "provider": "minimax", "model": "MiniMax-M3" }]
```

With that set, each lane's chain is its own provider and model, then the other lane's, then each `providerFallback` entry in order. When a provider call fails with an error the agent cannot fix (auth failure, spent credit or a usage limit, a 429, an overload or outage, a network error) after the retry ladder below, the entry is benched and the same turn carries on with the next entry that is not benched and has credentials in the vault. Nobody is asked to switch. Spent credit is not retried on the same account first, and its 400 does not get the corrected-history retry. Unknown errors, such as a malformed request, do not fall back.

Benches last until the provider's `Retry-After`, otherwise an hour for spent credit or a rejected key and five minutes for a throttle, an outage or the network. Credit and keys belong to the account, so those bench every model on that provider; throttles and outages bench one model. While the primary is benched, turns start on the first entry that is not; after the bench ends, the next turn tries the primary again and moves back by itself.

This is not silent. Every switch is an `engine.provider_fallback` nerves event, every bench is `engine.provider_cooldown`, every answered turn records the provider that served it as `engine.provider_served`, and the move back is `engine.provider_fallback_recovered`. The owner gets one plain notice when a backup takes over (Telegram, or the private runtime queue when Telegram is absent), at most once a day. It promises a return only for a throttle or an outage: for spent credit or a rejected key it says that nobody knows yet whether that provider comes back. When every entry failed and spent credit or a rejected key is among the reasons, the owner gets one notice a day that nothing can answer (`engine.provider_chain_failed`); it needs no model. The friend-facing "switch to <provider>" text appears only when every entry in the chain failed.

The daemon's start-up check follows the same chain. When a main provider fails it with an error turns fall back on, the daemon asks the rest of the chain and starts if one answers; its health names the provider that failed, why, and the backup, and the main provider is asked again every hour. When nothing answers, the daemon still stays up, because turns that can't be answered are what tell the owner; the container's healthcheck fails meanwhile and the daemon keeps asking.

All processes using the same agent bundle share benches and notice history in `state/provider-fallback.sqlite`. A one-off run or a restart doesn't retry a benched primary when a backup is ready, or repeat an alert. The two notices have separate rolling 24-hour limits. The backup notice also needs a new outage: only a successful response from the affected primary ends the previous one, not the expiry of its bench.

Without `providerFallback`, nothing falls back automatically, and a main provider that fails its start-up check stops the daemon from starting. The start-up error and `ouro status` then give the provider's own reason and the fix, and the health file says `down`. When the provider refused the key, its words are left out, because they can repeat part of it.

### Reply gate in group chats

In a group chat most messages are people talking to each other, and a full model turn that ends in `observe` still pays for the agent's instructions, tools and memory. An agent can opt in to asking a small decision model first:

```json
"replyGate": { "deployment": "decision-1-1", "replyAtValue": 1.5 }
```

Before each group-chat turn, one call to [Microsoft-Decision-1.1](https://learn.microsoft.com/azure/foundry/foundry-models/how-to/use-foundry-models-microsoft-decision) scores how valuable a reply would be, from 0 to 3. Below `replyAtValue` (default 1.5) the agent stays quiet without a model turn, and the session records the same `observe` call a quiet turn writes. `deployment` is the model's deployment name in the Foundry resource the `providers/azure` vault item points at; the gate uses that item's endpoint and API key, or Azure sign-in when there is no key, so `ouro auth --agent <agent> --provider azure` sets it up. The gate does not run in Teams, where a bot in a group hears only messages that @mention it, or when something is queued for the turn (a pending message, a deferred return), since only a model turn delivers it. A message that names the agent, a message with no words, a missing endpoint, an error or a reply slower than 4 seconds all run the turn as if the gate were off. The idea and its first eval come from [ourostack/chime-in](https://github.com/ourostack/chime-in). Without `replyGate`, every group message gets a model turn.

## Credentials

Provider credentials are stored with:

```bash
ouro auth --agent <agent> --provider <provider>
```

`ouro auth` stores credentials in that agent's vault. It does not switch a provider lane. In a human terminal it keeps a visible checklist for the auth attempt, vault write, refresh, and verification steps so browser login or vault IO never looks like a dead cursor.

For an agent on ouro-v2, `ouro auth` gets the credential, saves it in the agent's vault when `agent.json` names one, and has `ouro-v2 auth` keep it on this machine and tell the running agent. If the vault can't be opened, the sign-in still works on this machine and the answer says it isn't saved in the vault. An OpenAI API key and a ChatGPT sign-in share one vault record, and saving or refreshing either keeps the other; v1 uses the sign-in when there is one, and otherwise the key, on api.openai.com. `github-copilot` uses the same GitHub sign-in as v1. `anthropic`, `openai-codex` and `minimax` each take an API key, typed unseen or read with `--api-key-file`: ouro-v2 can't use a Claude or ChatGPT sign-in, a custom base URL or an account pool. `ouro provider refresh` replaces this machine's Copilot credential with the vault's, after a sign-in elsewhere.

For an agent on ouro-v2, `ouro auth verify` and `ouro check` run `ouro-v2 models --test`, which sends each model in the lanes' chains one short request with the credential the agent uses. A provider no lane uses is asked for its model list instead. The exit code is 0 when everything answered, 3 when each lane still answers but one of its models doesn't, and 1 when a lane or the provider you named can't answer. The vault's copy isn't tested.

After a sign-in elsewhere, `ouro provider refresh` takes API keys from the vault too, not only Copilot's credential: one for each provider that the lanes and their enabled fallbacks use. An API key on this machine that differs from the vault's stays until you ask to replace it ([how](#replacing-a-v2-agents-credential-while-it-runs)).

`ouro check`, `ouro auth verify` and `ouro repair` say what they're checking on stderr before calling ouro-v2. If the provider's name won't resolve or it refuses the connection, the model check reports that failure without retrying. It still waits when the provider answers with a rate limit or a temporary server error. Turns keep their usual retries and fallbacks.

`github-copilot` takes its GitHub token from `GH_TOKEN` or `GITHUB_TOKEN`, then from `gh auth token`, and otherwise logs in with `gh auth login`. On a host without `gh` (an appliance, a container), it runs GitHub's device flow itself: it shows a code to enter at `https://github.com/login/device` on any device, waits for approval, and stores the token in the vault. The flow uses the GitHub CLI's public OAuth app and default scopes, so the token is the same kind `gh auth login` would have produced.

The two generic Chat Completions identities are deliberately separate vault items and provider identities:

- `minimax` uses `providers/minimax` and MiniMax models (`MiniMax-M3` by default).
- `openai-compatible` uses `providers/openai-compatible`, the canonical base URL `https://api.z.ai/api/paas/v4/`, and GLM models (`glm-5.3-flash` by default; `glm-4.5-flash` is an explicit zero-cost bootstrap probe; `glm-4.7-flash` remains an explicit same-lane probe; `glm-5.2` and `glm-5-turbo` remain explicit same-lane alternatives).
- `openai-compatible-gemini` uses `providers/openai-compatible-gemini`, the canonical base URL `https://generativelanguage.googleapis.com/v1beta/openai/`, and `gemini-3.6-flash`.

Both items store `apiKey` as credential material and `baseUrl` as provider configuration. The base URL is exact after trailing-slash normalization; arbitrary compatible hosts are rejected. API keys are collected through hidden input only. Neither provider is a silent fallback for the other or for another lane.

### GitHub Copilot account pool

An agent can bill `github-copilot` across several of the human's Copilot accounts instead of one. It opts in with `accountPool` in `agent.json`:

```json
"accountPool": {
  "eligible": "work",
  "fleet": { "gistId": "<fleet gist id>", "user": "<github.com login>", "machine": "laptop" }
}
```

- `eligible` is `"work"` (Microsoft accounts: GitHub Enterprise `*.ghe.com` hosts and the EMU `_microsoft` login), `"personal"` (everything else), or a list of `login@host` globs. It defaults to `"work"`.
- `fleet` is optional. With it the agent reads the fleet's quota readings from that gist and publishes its own as `<machine>.<agent>.quota.txt` (`{machine, agent, at, readings: [{key, leftPct, burnPerH, dryAt, overageOk, at, remaining, entitlement, reset}]}`, the shape the Copilot app balancer reads) when it has changed, at most every 30 minutes and at least every 5 hours, once its readings have loaded. GitHub allows 100 gist writes an hour per user, shared by the whole fleet, and the balancer trusts a reading for 6 hours. Switching accounts never waits on the gist. `burnPerH` is the agent's requests in the last hour summed across all its processes, which share their request times through `state/account-burn/<pid>.json` on every request. `machine` has no dots. It defaults to the name this Mac's own quota balancer uses (`last.machine` in `~/.config/mac-fleet/quota-balance.json`, e.g. `laptop`), else its `LocalHostName`, else the host name, lowercased, so a generic host name such as "Mac" never makes two machines share one file. Leave it out for an agent present on several machines: `ouro auth` stores it in the agent's vault, which every presence shares.

With `accountPool` set, `ouro auth --agent <agent> --provider github-copilot` discovers the pool instead of reading one token. The accounts are the ones signed in to the Copilot app (its own database, in its order: default first, then sign-in order); without the app, the GitHub CLI's signed-in accounts. Nothing is hard-coded. Each eligible account is checked on its own host: `gh auth token --hostname <host> --user <login>`, then `https://api.<host>/copilot_internal/user` (`api.github.com` for github.com) for its `endpoints.api`. A token whose `login` differs is refused. The pool (tokens included) is stored in `providers/github-copilot` as `accountPool`, with the fleet token as `fleetGistToken`; `githubToken` and `baseUrl` hold the first account, so the record also works as a single-account credential. Auth prints each skipped account and why.

At runtime the pool moves between accounts by quota tranche, the same rule the Copilot app balancer uses: fill each account to 30% used before moving to the next, then 60%, then 90%, then the last 10%; only after that, enterprise overage. Readings come from `~/.config/mac-fleet/quota-balance.json`, the fleet gist, and each account's own `/copilot_internal/user`, refreshed in the background every five minutes. The account is chosen when a turn's runtime is built, so a tranche move never happens mid-turn. A 401, 402 or 429 is different: the account is marked refused (until `Retry-After`; for a 402 or a quota or billing error, until the quota reset; for a 401, a rejected or revoked credential, one hour, so it costs one request an hour and a re-stored credential comes back on its own; otherwise five minutes, so a plain rate limit stays short), the pool moves to the next account at once, and that request is retried once. If no other account can serve, the original error stands. This is account selection inside one provider, not provider fallback. Every move is one JSON line in `state/account-switches.jsonl` (`at`, `agent`, `from`, `to`, `reason`: `start`, `tranche`, `401`, `402` or `429`, and the readings at the time) and a `engine.account_switched` nerves event.

Pool state is kept per agent. Refusals are shared by the agent's processes through `state/account-refusals.json`, and so is the gist write cadence (`state/account-burn-published.json`, so the 30-minute floor holds for the agent, not per process), so one 402 or 429 benches an account for all of them until it can serve again. A runtime built without an owning agent, such as a daemon-side provider ping, still moves to the next account on a 402 or 429 but keeps no state, writes no switch log and publishes nothing.

Run `ouro auth --agent <agent> --provider github-copilot` again (agent-runnable) after an account is added to or removed from the Copilot app.

Credential verification is explicit:

```bash
ouro auth verify --agent <agent>
ouro auth verify --agent <agent> --provider <provider>
```

Provider credential refresh is explicit and also participates in retry:

```bash
ouro provider refresh --agent <agent>
```

Refresh means: read the latest provider credential records from the agent vault, update the daemon's in-memory credential cache, and rebuild provider runtime objects only when the credential revision or provider/model binding changed.

Guided integration and local-sense setup starts with:

```bash
ouro connect --agent <agent>
ouro connect providers --agent <agent>
ouro connect search --agent <agent>
ouro connect perplexity --agent <agent>
ouro connect embeddings --agent <agent>
ouro connect teams --agent <agent>
ouro connect bluebubbles --agent <agent>
ouro connect voice --agent <agent>
```

`ouro connect` opens the connect bay as a shared wizard: one recommended next step, separate sections for providers, portable capabilities, and machine-local attachments, and a prompt that lets the human choose by number or name instead of remembering subcommands first. Every time the root connect bay opens, Ouro uses the shared provider credential read and live ping machinery, but with an orientation policy: one live attempt, a short hard timeout, and no provider-lane mutation. That keeps the menu truthful without spending the full startup retry budget before the human can choose a setup task. `ouro up`, `ouro check`, `ouro auth verify`, and chat startup still own full provider retry behavior. Portable capabilities with saved keys, such as Perplexity search and memory embeddings, are live-checked there too. Before the menu appears, Ouro prints a short `checking current connections` progress step while it verifies providers and reads portable and machine-local runtime settings. If a provider is slow, that step says which provider/model is being checked and then routes the quick failure into the menu as `needs attention` instead of leaving the terminal looking dead.

Guided connectors open with a short capability guide that answers three questions up front: what this unlocks, what the human needs, and where the credential will live. They close with the same shared outcome guide language used by auth, vault, and hatch: a calm title, `What changed`, and `Next moves`.

For an agent that runs on ouro-v2, `ouro connect` reads everything from ouro-v2 instead: `ouro-v2 models --test` for each lane's model, the keys it would search the web with, and what `ouro-v2 doctor` says about each channel. `ouro connect search` tests a Tavily or Brave Search key with one search and has ouro-v2 keep it on this machine; pipe the key in with `--api-key-file /dev/stdin` where there is no terminal. The channels are still set up by hand, so `ouro connect <channel>` says how one is doing here, or links to [its steps](migrations/v1-to-v2-cutover.md#phase-3-starting-the-v2-daemon--native-senses). For an agent on v1, `ouro connect search` is `ouro connect perplexity`.

When a human runs bare `ouro` in a TTY, Ouro opens the same command family from the home deck instead of silently behaving like `ouro up`. The home deck routes into `ouro up`, `ouro connect`, `ouro repair`, `ouro chat`, `ouro hatch`, and help without requiring the human to remember exact command names first. For an agent that runs on the Rust daemon, chat (from the deck, `ouro chat <agent>` or `ouro <agent>`) opens `ouro-v2 chat` on that agent's bundle, and "Start Ouro" starts it, as `ouro up` does. `ouro up`, `ouro status`, `ouro doctor` and `ouro stop` cover the agents on both daemons, and `--agent <agent>` picks one; when every agent on the machine runs on the Rust daemon they leave the TypeScript daemon alone.

`ouro connect providers` routes into the same provider auth flow as `ouro auth`, but from the connect bay instead of making the human remember the auth command first.

`ouro connect perplexity` connects Perplexity search. It prompts for the API key without echoing it, stores `integrations.perplexityApiKey` in `runtime/config`, and runs a live Perplexity probe before claiming the capability is ready.

`ouro connect embeddings` connects memory embeddings. It prompts for the OpenAI embeddings API key without echoing it, stores `integrations.openaiEmbeddingsApiKey` in `runtime/config`, and runs a live embeddings probe before claiming the capability is ready.

`ouro connect teams` connects the Teams sense. It prompts for `teams.clientId`, `teams.clientSecret`, `teams.tenantId`, and optional `teams.managedIdentityClientId`, stores them in `runtime/config`, and enables `senses.teams.enabled` in `agent.json`.

Bot credentials and proactive delivery do not prove conversational ingress.
Verify the bot registration's endpoint separately from the local receiver and
its public route. For an existing supervised local quick tunnel, use the
controller described in `scripts/teams-sense/README.md`; a living Cloudflare
process or a printed hostname can conceal a permanently rejected tunnel.
Conversational diagnostics correlate `inboundActivityId`, conversation, bot and
tenant identifiers through received, admitted, running and reply/failure stages,
without logging message bodies. `reply_emitted` is explicitly unconfirmed stream
output; `replied` requires a returned outgoing activity ID. Neither is a substitute
for operator-led live acceptance of a new request in the actual Teams conversation.

`ouro connect bluebubbles` is the standard setup for this machine's BlueBubbles attachment. It prompts for the local server URL, app password, webhook listener settings, stores them in `runtime/machines/<machine-id>/config`, enables `senses.bluebubbles.enabled` in `agent.json`, and sets up host continuity. For a same-user bridge, Ouro installs or verifies the native-compatible `com.bluebubbles.server` LaunchAgent. For a bridge in another logged-in macOS account, Ouro installs a generic helper and returns one nonce-bound `human-required` Terminal command plus a matching `ouro bluebubbles host collect --request-id <id>` command; it never requests, stores, or logs that account's login password.

BlueBubbles sends iMessages as whichever Apple ID is signed in to the macOS account its server runs under, so each agent declares that account in `agent.json` as `senses.bluebubbles.hostUsername` (for example `"bluebubbles": { "enabled": true, "hostUsername": "clawdbot" }`). Ouro itself may run in that account or in another one. Before anything that acts as the Apple ID (sending, editing, typing indicators, read receipts, and the sense health check), the BlueBubbles client asks the server which account it runs under (`computer_id` in `/api/v1/server/info`) and refuses unless it is the declared host; every send asks again rather than reusing an earlier answer. Listening is gated the same way: the sense registers its webhook only on a server running under the declared host, rechecks before taking in each incoming webhook event and drops it (HTTP 403) when that cannot be confirmed, and reading messages from the server (catch-up, queued recovery, message lookups, `ouro bluebubbles replay` and `context-smoke`) is refused the same way, so the agent never takes in another account's iMessages. Queued messages stay queued until the account is confirmed. This applies to the BlueBubbles sense, the agent's `send_message` tool and RSVP sends alike. The daemon does not start the sense, and the agent does not see BlueBubbles as ready, until a host account is declared. `ouro connect bluebubbles` asks for the account by name, never defaults it to whoever runs the command, refuses an account that differs from an already declared host, and records it before installing anything. `ouro bluebubbles host install|repair` refuses any account that no BlueBubbles-enabled agent declares; `status` and `remove` stay available so a wrong account can be inspected and cleaned up. `ouro doctor` fails when the host account is missing, and its webhook check fails when the server runs under another account. Choosing `hostUsername` is a human decision, because it chooses whose Apple ID the agent speaks as.

After the listener binds, connect reconciles exactly one machine-and-agent-owned BlueBubbles `[*]` webhook. The running sense repeats the bounded, single-flight reconciliation every 180 seconds, preserves unrelated callbacks, and creates the desired callback before deleting a stale owned one. If the listener or BlueBubbles API is unavailable, the connector reports saved-but-incomplete instead of claiming success. `ouro doctor` reports whether the owned webhook is exact, missing, drifted, API-unreachable, or auth-failed without printing the secret-bearing callback URL. `ouro bluebubbles host status --json` reports app, plist/service, process, and HTTP health separately; cross-user launchd receipts are point-in-time evidence, not current serving proof.

An exact webhook plus a healthy upstream proves configuration and reachability, not that a person recently wrote. With no recent inbound event, doctor reports quiet/unverified and does not synthesize an inbound message. Repair actual host or webhook faults through the standard `ouro connect bluebubbles --agent <agent>` path; do not create a fake message merely to turn quiet evidence green.

If Ouro is already running, the connector recycles the daemon once so the local listener starts with the freshly saved machine attachment; if Ouro is not running, the next `ouro up` loads it. An agent that runs on `ouro-v2` has its own daemon, so the connector leaves Ouro's alone and prints the `ouro restart --agent <agent>` or `ouro up --agent <agent>` command that loads the change. The attachment and host setup are machine-local and do not make that Mac Messages bridge portable to every machine.

`ouro connect voice` describes the current voice foundation and the required config fields. Voice is one sense with multiple transports. Spoken voice belongs to the agent's identity, but the product should expose one coherent current phone voice rather than asking people to reconcile multiple provider voices. `voice.openaiRealtimeVoice` is the current native Realtime phone voice, `voice.openaiRealtimeVoiceStyle` is the spoken identity target applied from the first audible greeting, and `voice.openaiRealtimeVoiceSpeed` is a small cadence nudge. ElevenLabs TTS credentials (`integrations.elevenLabsApiKey` and `integrations.elevenLabsVoiceId`) remain portable runtime config for the legacy cascade path, not a second canonical phone identity. Whisper.cpp STT uses this machine's `voice.whisperCliPath` and `voice.whisperModelPath` in `runtime/machines/<machine-id>/config`. Enabling `senses.voice.enabled` gives the agent first-class `voice` sessions; those sessions are transcript-first and are stored as text. Meeting links have URL intake plus BlackHole/Multi-Output readiness checks. The managed Twilio phone transport attaches to the Voice entrypoint when this machine has `voice.twilioPublicUrl`; its default managed route is `/voice/agents/<agent>/twilio/incoming`. `voice.twilioTransportMode=record-play` keeps the conservative Twilio Record -> Whisper.cpp -> voice session -> tool-delivered `speak`/`settle` text -> ElevenLabs -> Twilio Play path. `voice.twilioTransportMode=media-stream` can run the cascade stream path or `voice.twilioConversationEngine=openai-realtime`. Native Realtime paths route Twilio audio through OpenAI Realtime speech-to-speech, use a compact voice-native identity prompt with recent transcript instead of the full general prompt, expose action tools plus `voice_end_call` and `voice_play_audio`, and keep turn detection separate from permission to speak by using Ouro floor-control over manual `response.create`. That floor-control contract is replayable: trace fixtures can assert floor-state and speech-policy events before a transport change reaches a live call. `voice.twilioConversationEngine=openai-sip` is the preferred low-latency inbound phone path when a phone-number transport can speak SIP: Twilio answers the existing number and returns `<Dial><Sip>` to OpenAI's project SIP endpoint, OpenAI sends `realtime.call.incoming` webhooks to Ouro at `/voice/agents/<agent>/sip/openai`, and Ouro verifies, accepts, monitors, transcripts, tools, and hangs up the call while keeping the same stable voice session. When SIP is paired with `media-stream`, outbound defaults to native OpenAI Realtime Media Streams to avoid the current Twilio outbound `<Dial><Sip>` post-pickup ringback; `voice.twilioOutboundConversationEngine` may override that default. Voice phone transports resolve known callers through the canonical friend record, preferring an existing explicit friend id and otherwise matching normalized phone numbers with `imessage-handle`, so trust and tool permissions stay consistent with text and mail. SIP exposes `voice_end_call` and model-rendered `voice_play_audio` tone cues; arbitrary URL/file clip bytes still need a media bridge such as a Twilio Conference/SIP mixer before the transport can inject raw audio while keeping the Realtime leg alive. Twilio phone sessions are keyed to the stable phone voice channel (friend/caller plus dialed line when available), while CallSid/OpenAI call id stay transport metadata for per-call artifacts. `voice.twilioPlaybackMode=buffered` remains available for local Record/Play compatibility testing. Live browser join/injection remains a handoff edge until provider automation lands.

Ouro Workbench is a local machine sense for terminal/TUI agents, but it is not enabled by a synced `agent.json` entry. When the native Workbench app launches a boss agent, it starts `ouro acp-serve --agent <agent> --workbench-mcp`, which injects the `ouro_workbench` tools for that served turn without writing `senses.workbench.enabled` or `mcpServers.ouro_workbench` into the bundle. The native app supplies the exact Bun executable, bundled cmux CLI, live control socket, and inherited cmux socket capability as turn-local MCP environment; the daemon forwards only those four values to the MCP child and does not journal them. The authoritative active signal is the presence of `workbench_*` tools in that turn. `ouro connect workbench --agent <agent>` verifies the installed `OuroWorkbenchMCP` binary and removes stale Workbench bundle entries left by old setups; it does not persist a Workbench server or sense. A leftover `senses.workbench: { enabled: false }` reads as disabled, not stale. Workbench setup does not require provider secrets beyond the selected boss agent's existing vault-backed provider lanes.

When a CLI auth/connect/vault repair command mutates the bundle, such as writing vault coordinates or enabling BlueBubbles in `agent.json`, Ouro runs the existing bundle sync path if `sync.enabled` is true (`ouro-v2 sync` for an agent on v2). A successful command stays successful even if the bundle push fails, but the output includes a compact `bundle sync` line so the human and agent know whether the bundle change reached the remote.

Low-level runtime fields can still be stored directly:

```bash
ouro vault config set --agent <agent> --key teams.clientSecret
ouro vault config set --agent <agent> --key integrations.perplexityApiKey
ouro vault config set --agent <agent> --key bluebubbles.password --scope machine
ouro vault config set --agent <agent> --key integrations.elevenLabsApiKey
ouro vault config set --agent <agent> --key integrations.elevenLabsVoiceId
ouro vault config set --agent <agent> --key voice.openaiRealtimeVoice
ouro vault config set --agent <agent> --key voice.openaiRealtimeVoiceStyle
ouro vault config set --agent <agent> --key voice.openaiRealtimeVoiceSpeed
ouro vault config set --agent <agent> --scope machine --key voice.openaiRealtimeVadSilenceDurationMs
ouro vault config set --agent <agent> --key voice.whisperCliPath --scope machine
ouro vault config set --agent <agent> --key voice.whisperModelPath --scope machine
ouro vault config set --agent <agent> --key voice.twilioAccountSid
ouro vault config set --agent <agent> --key voice.twilioAuthToken
ouro vault config set --agent <agent> --key voice.twilioPublicUrl --scope machine
ouro vault config set --agent <agent> --key voice.twilioBasePath --value /voice/agents/<agent>/twilio --scope machine
ouro vault config set --agent <agent> --key voice.twilioPort --value 18910 --scope machine
ouro vault config set --agent <agent> --key voice.twilioTransportMode --value media-stream --scope machine
ouro vault config set --agent <agent> --key voice.twilioPlaybackMode --value stream --scope machine
ouro vault config set --agent <agent> --key voice.twilioGreetingPrebufferMs --value 12000 --scope machine
ouro vault config set --agent <agent> --key voice.twilioConversationEngine --value openai-sip --scope machine
ouro vault config set --agent <agent> --key voice.twilioOutboundConversationEngine --value openai-realtime --scope machine
ouro vault config set --agent <agent> --key voice.openaiSipProjectId
ouro vault config set --agent <agent> --key voice.openaiSipWebhookSecret
ouro vault config set --agent <agent> --key voice.openaiSipWebhookPath --value /voice/agents/<agent>/sip/openai --scope machine
```

The values are written into the selected vault item and are not printed back. Prefer `ouro connect` for guided setup when it exists; use `vault config set` for fields that do not have a guided connector yet.

## Vault Items, Managed Workflows, And Bindings

The primitive is a vault item / credential: a private record in the owning agent vault with a stable item name/path, hidden secret material, optional public fields, freeform notes, folder-ish organization, timestamps/provenance, and no assumed use.

Everything else lives outside that item.

### Managed workflow

`ouro connect` is not a generic password-manager entry tool. It is reserved for harness-managed workflows whose runtime behavior Ouro owns: model providers, portable integrations, local sense attachments, and Agent Mail. A credential should get an `ouro connect <name>` flow only when the harness can explain the capability, store it in a known runtime location, verify it, repair it, and apply the resulting runtime state.

### Freeform vault item

Use freeform vault items when an agent or human needs to store a credential or secret without teaching Ouro a new capability:

```bash
ouro vault item set --agent <agent> --item <path> --secret-field <name> [--secret-stdin] [--public-field <key=value>] [--note <text>]
ouro vault item set --agent <agent> --item <path> --template porkbun-api
ouro vault item status --agent <agent> --item <path>
ouro vault item get --agent <agent> --item <path> [--secret-field <name>] | your-command
ouro vault item list --agent <agent> [--prefix <path-prefix>]
```

By default, `set` asks for each secret at a hidden terminal prompt. To store a key directly from another command, have that command write only the key to stdout and close the pipe:

```bash
generate-key | ouro vault item set --agent <agent> --item ops/service --secret-field secret --secret-stdin
```

`--secret-stdin` takes no argument. Use it with exactly one `--secret-field`, no template, and a non-terminal input. Ouro reads through EOF (up to 64 KiB of UTF-8 text, no NUL bytes), removes one final LF or CRLF, preserves other whitespace and rejects blank input. The usual vault access checks and item replacement behavior apply. Keep secrets out of arguments, including public fields and notes.

`status` checks metadata only. To use a value saved with `item set`, pipe `item get` directly to a trusted command that reads stdin without displaying or recording it. It works for the agent's linked local owner and for the agent on a login of its own, the one its bundle belongs to; that login needs access to the agent's unlocked vault. A refusal names the condition that failed. With one secret, omit `--secret-field`; with several, name exactly one. Only its saved UTF-8 bytes go to the pipe, with no added newline. Terminals, regular files and managed records are refused.

Templates are convenience only. A template may shape hidden prompts and field names, but it does not create a new credential species. `--template porkbun-api` stores an ordinary vault item with hidden `apiKey` and `secretApiKey` fields.

Notes are for humans and agents. Code must not parse meaning out of notes. Notes can explain what the item is, what not to assume, how it was obtained, who can rotate it, and recovery hints. If a workflow needs machine-readable facts, put them in explicit workflow binding fields or committed non-secret run config, not prose.

### Binding / run config

A binding is non-secret configuration that says a workflow should use a specific vault item for a specific task.

For example, a DNS workflow binding may say:

```yaml
domain: ouro.bot
driver: porkbun
credentialItem: ops/registrars/porkbun/accounts/you@example.com
resourceAllowlist:
  - ouro.bot
```

That binding does not make the referenced vault item a DNS credential, provider credential, ops credential, or authority. It only says this workflow plans to use that ordinary item through this driver and allowlist.

The older Porkbun helper remains as a deprecated compatibility alias:

```bash
ouro vault ops porkbun set --agent <agent> --account <porkbun-account>
ouro vault ops porkbun status --agent <agent> --account <porkbun-account>
```

It should store and report an ordinary vault item, then point humans and agents toward `ouro vault item set --template porkbun-api`.

## Human CLI Progress

Human-facing commands must not turn into a wall of text or a silent blinking cursor. Any command that may wait on browser login, vault IO, daemon startup, daemon restart, provider live checks, or guided connector setup should use the shared checklist progress surface.

The checklist contract is:

- start with the fewest words that orient a non-terminal user
- print or animate the active step when work may take more than about three seconds
- show changed substeps such as `reading vault items`, `storing openai-codex credentials`, or `opening credential vault`
- for daemon replacement, say that Ouro is replacing the running background service and keep the step unresolved until the replacement is actually answering
- complete with a compact success/failure summary, `What changed`, and a `Next moves` landing
- never print raw secrets, OAuth tokens, provider API keys, vault unlock secrets, or machine-local passwords

TTY help/readiness surfaces should share one visual language instead of every command inventing its own transcript. The shared board layer is the intended human surface for `ouro`, `ouro up`, `ouro connect`, `ouro auth verify`, `ouro repair`, `ouro help`, `ouro whoami`, and the `ouro hatch` welcome shell. Non-TTY and automation paths should stay compact plain text.

Agent-runnable shortcuts may stay compact when they are intended for automation and already return structured results. Human-choice and human-required flows should choose friendliness over terseness.

## Runtime Caching

The remote vault is not in the hot path.

Normal model calls use this path:

```text
LLM request -> in-memory provider runtime -> provider API
```

They must not use this path:

```text
LLM request -> Bitwarden/Vaultwarden -> provider API
```

The daemon may read the vault at these boundaries:

- daemon startup
- `ouro vault unlock`
- `ouro auth`
- `ouro auth verify`
- `ouro provider refresh`
- `ouro use` provider/model checks
- `ouro connect`
- one bounded refresh attempt during provider failure retry

The daemon should keep provider and runtime credentials only in process memory after loading them. There is no local provider-key or runtime-secret cache on disk. The vault remains the credential source of truth.

Processes on one machine share a vault login. The first one to log in leaves its access token and the still-encrypted user key in the store that holds the unlock secret, and the others use them until the token expires (two hours on Vaultwarden). The saved login never holds the master password or a readable user key, and `sharedVaultLogin` in `src/repertoire/vault-unlock.ts` is the only door to it. This matters because the vault server limits logins per network address, so a burst of short commands on one machine could lock out every machine in the house. When the server does answer that its login limit is used up, the client says when to try again and doesn't ask before then.

The daemon reads the vault once at startup (`runtime/config`, this machine's `runtime/machines/<machine-id>/config` and the selected providers, all from one vault listing) and hands its managed agent workers and senses a bootstrap over IPC: the items it loaded, plus `absent` for the items the vault said don't exist. A child asks the vault itself only for an item the bootstrap didn't settle (never read, or the vault was unreachable). Each vault ask spawns the vault CLI, which costs seconds and over 100 MB on a small machine, so a child normally starts without one.

## Failure And Repair

Provider failure handling should use the same shared repair model everywhere: CLI errors, `ouro up`, `ouro status`, start-of-turn provider visibility, and prompt guidance.

The retry ladder is:

1. A provider request fails.
2. Classify the failure, but still treat it as eligible for bounded retry because failures can be misleading.
3. Clear the provider runtime cache for the affected lane.
4. Refresh provider credentials from the agent vault into the daemon's in-memory credential cache.
5. If the credential revision or provider/model binding changed, rebuild the provider runtime.
6. Retry the request within the bounded retry policy.
7. If it still fails, mark the lane degraded and surface exact repair guidance.

### Vault outage at daemon startup

If the vault does not answer at all (a network timeout, refused or reset connection, DNS failure) when the daemon starts, the daemon stays up instead of exiting. That agent is marked degraded as `vault:<agent>` in the daemon health file (so `ouro status`, Housesitter and Shepherd see it), and the daemon retries the vault with capped exponential backoff (5 s doubling to 5 min), clearing the state when the vault answers. No credential is cached on disk to bridge the outage: a fresh daemon process holds none, so anything that needs a secret (provider calls, runtime-config senses) stays down until the vault returns, while the rest of the daemon (process management, health, habits that need no secret) keeps running. Any other vault or local unlock-store error that is not a rejection (for example a locked macOS login keychain before first login, or a bw or server hiccup) is treated the same way and never asks a human to unlock. A vault that answers with a rejection of the saved unlock secret, a missing saved secret, or a missing or invalid credential is still fatal and human-directed. Destructive commands such as `ouro mail sweep-orphans` keep requiring a fresh vault read and never use cached credentials.

Repair guidance must include an actor:

- `agent-runnable`: safe for the agent to run when it has tool access, such as status, verify, and refresh commands.
- `human-required`: only the person's body can do it: approve a number or prompt on their own phone (MFA, GitHub Mobile, passkey), pay with their card, or make an irreversible call that is theirs. Browser login, provider dashboards and API-token creation are the agent's, with its vault and browser.
- `human-choice`: requires the human to decide which provider/model this machine should use.

Agents may run agent-runnable checks and refreshes. Agents must not ask the user to paste secrets into chat. When repair requires a human, the agent does every other step itself and hands them only that approval, payment or call.

## Agent-Facing Knowledge

Agents need compact live operational truth, not a long tutorial in every prompt.

The system prompt should render a small provider section from current runtime state:

```text
runtime uses provider bindings from agent.json:
- outward: minimax / MiniMax-M2.5 [ready; credentials: vault]
- inner: openai-codex / gpt-5.5 [failed: auth; repair: ouro auth --agent <agent> --provider openai-codex]
```

When provider readiness is degraded, prompt guidance should include:

```text
If my provider is degraded, I can run agent-runnable repair commands when I have tool access.
I cannot complete browser login, MFA, provider dashboard token creation, or secret entry.
I never ask the user to paste secrets into chat; I direct them to the terminal/browser/provider console.
```

The full mental model lives in this doc. Runtime behavior and repair strings should be generated by shared code, not copied into prompt text, CLI text, and docs separately.

## SerpentGuide And Hatch

SerpentGuide needs provider credentials to run the adoption conversation.

Interactive hatch should bootstrap SerpentGuide like this:

1. Discover usable provider credentials from already installed agents whose vaults are unlockable on this machine.
2. Show where each option came from, such as `minimax from <agent-a>` or `anthropic from <agent-b>`.
3. If no usable credentials are found, prompt the human: "No credentials found. What should your new agent use?"
4. Guide the human through provider-specific auth without asking for secrets in chat.
5. Ping-check the selected provider credentials.
6. Use the selected credentials to run SerpentGuide in memory.
7. Prompt the human outside model context for a human-chosen hatchling vault unlock secret, confirm it, and enforce the same strength rules used by `ouro vault create`.
8. Create/configure the hatchling bundle and hatchling vault.
9. Store the selected provider credentials into the hatchling vault.

The hatchling vault unlock secret is not generated, printed, included in tool arguments, or sent through chat. The terminal secret prompt does not echo it and asks for confirmation. The human must save the hatchling vault unlock secret outside Ouro if they want to unlock that new agent on another machine.

Interactive hatch must not create, mutate, or persist a SerpentGuide vault. Persistent SerpentGuide provider credentials are not a supported state: there is no durable human-custody path for a SerpentGuide vault unlock secret, and a packaged bootstrap specialist should not become a hidden credential owner.

Direct/noninteractive hatch may accept explicit provider credentials to run the flow, but must store them in the hatchling vault only. If the flow needs to create a hatchling vault, the human provides the unlock secret: either at a non-echoing prompt with confirmation, or, for an unattended setup with no terminal, in a file the human wrote. Ouro never generates or prints one.

An unattended hatch reads everything from files, so no secret appears in argv or shell history:

```bash
ouro hatch --answers ./hatch.json --secret-file /dev/fd/3 --no-chat 3< ./unlock-secret
```

`hatch.json` holds `{"agentName", "humanName", "provider", "credentials": {...}}` (the same credential fields as the hatch flags). The secret file is read once and must meet the `ouro vault create` strength rules. The hatch creates the hatchling's vault and saves its local unlock before storing credentials, then starts the daemon. With `--answers`, nothing is prompted: anything missing is a usage error. `--no-chat` skips the first chat. `ouro vault unlock|create|replace|recover --secret-file <path>` work the same way.

On a machine with ouro-v2 installed and no agent on v1, the same commands hatch an agent for ouro-v2, with these differences:

- Its providers are `anthropic`, `openai-codex` and `minimax`, each with `{"apiKey"}`, and `github-copilot` with `{"githubToken"}`. `ouro-v2 hatch` is built to take `github-copilot` with no token too: `--sign-in` prints a code the person types on their phone and stores the token GitHub answers with. It doesn't offer this yet: it will once Copilot has been shown to accept a sign-in from Ouro's own GitHub app ([#4900](https://github.com/ourostack/ouroboros/issues/4900)); it never uses another program's app, `gh` or its token. A Claude or ChatGPT sign-in token is refused before anything is written. Interactive hatch offers all four, and the guide's own chat runs on whichever one the person picks.
- ouro-v2 keeps the credential on this machine, so a direct hatch creates a vault only with `--secret-file`. `ouro vault create --agent <name>` adds one later.
- It starts the agent on ouro-v2 and never starts v1's daemon.

The file can also hold the rest of what `ouro-v2 hatch` asks: `"helpWith"`, `"manner"`, `"computer"`, `"model"` and `"talk"`. With any of these in it, `ouro` hands the whole file to `ouro-v2 hatch --answers`, whichever engine the machine's other agents run on. ouro-v2 then needs every answer it requires in the file, so no other hatch flag goes beside it except `--no-chat`, no chat opens afterwards, and the answers have to be in an ordinary file, not a pipe. A file with only the four answers above works as before. An answer neither program knows is refused by name.

### Vault account registration

Hatch and `ouro vault create` register the vault account with the current Bitwarden/Vaultwarden flow: `POST /identity/accounts/register/send-verification-email` with `{ email, name, receiveMarketingEmails: false }` returns a verification token, and `POST /identity/accounts/register/finish` creates the account with that `emailVerificationToken`. Vaultwarden 2026.x removed the old single-step `POST /identity/accounts/register`; Ouro uses it only when a server returns 404 for the verification step.

- If the server has signups closed, it answers "Registration not allowed or user already exists" unless the address was invited. The fix is human-required: the server admin invites the agent's email (Vaultwarden admin panel → Invite User), then the human re-runs hatch or `ouro vault create`.
- If the server has mail and signup verification on, it emails a link instead of returning a token. Ouro can't finish that unattended and says so; the admin creates or invites the account with verification off, or the human finishes signup from the email.

## Continue An Existing Agent Bundle

When a bundle is copied, pulled, or cloned onto a machine, the durable Ouro-owned story is bundle plus vault:

1. The bundle brings identity, vault coordinates, sync settings, and local-state templates.
2. The remote vault brings raw provider, portable runtime/integration, local machine attachment, travel, and tool credentials.
3. The remote vault does not live inside the bundle, and raw credentials do not live in the bundle.
4. Local unlock material is recreated per machine by unlocking the agent vault once.

Start from the bundle remote:

```bash
ouro clone <bundle-git-remote>
```

If the bundle already exists at `~/AgentBundles/<agent>.ouro`, start at unlock:

```bash
ouro vault unlock --agent <agent>
```

Then refresh and verify what this machine can use:

```bash
ouro repair --agent <agent>
ouro provider refresh --agent <agent>
ouro auth verify --agent <agent>
ouro vault config status --agent <agent>
```

Start the daemon when the vault and provider lanes are ready:

```bash
ouro up
```

Local attachments are per machine. If BlueBubbles is enabled for the agent but this computer is not attached, run:

```bash
ouro connect bluebubbles --agent <agent>
```

Windows DPAPI means a CurrentUser-protected encrypted local unlock file. Windows keeps the protection keys; Ouro stores only the encrypted blob. This fits local unlock caching because the blob is usable by the same Windows user on the same machine, not as a portable credential source.

Linux Secret Service is the freedesktop desktop-secret API usually backed by GNOME Keyring, KWallet, or another `libsecret` provider. It is often unavailable on headless servers, minimal Linux installs, and WSL. There Ouro seals the unlock to the machine and user instead (`sealed-file`, below), which needs nothing installed. A locked keyring is still an error, not a reason to seal. On Linux a sealed unlock is read before the keyring, and saving an unlock in another store removes it, so of those two the newest is always the one used.

If the machine has no usable local secret store, which on Linux means no Secret Service and no readable machine identity, the harness may offer an explicit plaintext unlock fallback in ignored local state. That fallback must be opt-in, clearly labeled, and never selected silently.

A headless appliance can choose that fallback once for the whole machine: set `OURO_VAULT_UNLOCK_STORE=plaintext-file` in the environment of the ouro service and of every ouro command run there. Any store name `--store` accepts works (`auto`, `macos-keychain`, `windows-dpapi`, `linux-secret-service`, `plaintext-file`, `sealed-file`). `sealed-file` (Linux and macOS) keeps the secret in a chmod 0600 file under `~/.ouro-cli/vault-unlock-sealed`, encrypted with AES-256-GCM under a key derived from this machine's hardware identity (the device-tree serial or DMI UUID, then `/etc/machine-id` or `/var/lib/dbus/machine-id`; IOPlatformUUID on macOS), the user and the vault. The file alone can't be opened on another machine. Anyone who can run code as this user on this machine can still unseal it, and so can anyone who has both the file and the machine's identity, such as from a backup of the whole disk. An explicit `--store` still wins, and reads and writes both follow the choice. This is a deliberate exception to the no-environment-variable policy: the store is a property of the machine, not the bundle, and hatch has no `--store` flag.

Hatch, `ouro vault create`, `ouro vault replace` and `ouro vault recover` resolve the local unlock store before they create a vault account. On a machine with no usable store they stop with the store guidance and create nothing, so no orphaned vault account blocks the next attempt with "user already exists".

### The vault unlock on macOS, when the keychain is set aside

macOS can set the login keychain aside at a restart and start an empty one, which takes the saved vault unlock with it. So each time `ouro-v2` opens the vault with an unlock from the keychain, it keeps a copy as a `sealed-file`, encrypted to this machine as above, and opens the vault with that copy when the keychain has none. Nobody has to type the unlock again. A store named by `OURO_VAULT_UNLOCK_STORE` stays the only one. To forget the unlock on this Mac, delete both the keychain item and the file in `~/.ouro-cli/vault-unlock-sealed`.

### Tools' own sign-ins on macOS, when the keychain is set aside

`gh`, the HEY CLI and Claude Code keep their sign-ins in the login keychain too, so a new keychain signs them out. List the ones to keep in `agent.json`, by the keychain item's service and account:

```json
"vault": {
  "email": "<agent>@ouro.bot",
  "keychain": [
    { "service": "gh:github.com", "account": "" },
    { "service": "gh:github.com", "account": "<login>" }
  ]
}
```

**Find the names on each Mac,** because a tool can change them. `gh` 2.86 uses the two above; `gh` 2.108 uses one, `gh:_refreshable:github.com` with the login as its account. Neither command shows a secret:

```sh
security dump-keychain | grep '"svce"'            # every item's service
security find-generic-password -s '<service>'     # one item; its account is on the "acct" line
```

One list can serve several Macs: a sign-in a Mac never had is skipped there.

**Check it** with `ouro doctor --probe`. It says which sign-ins have a copy, which were signed out and which were never found on this Mac, so a wrong name shows. One that is in the keychain without a copy is red.

The `ouro-v2` daemon looks once a minute whether the keychain changed. It copies a new or changed sign-in to the vault, as `runtime/machines/<machine-id>/keychain/<service>/<account>`, and puts it back when macOS has started an empty keychain. It tells the two apart by a small item of its own for each sign-in, with the service `ouro.sign-ins`: while that is there, a missing sign-in means somebody signed out, and its copy is emptied. A sign-in made since in the new keychain wins over the copy. Each machine has its own copies, because a tool may change its token as it uses it.

- **List only sign-ins the tool saves through macOS's `security` command**, as those three do. macOS asks the person at the screen before it shows `security` any other app's item.
- **A sign-in longer than about 4,000 characters** can't be put back that way, so no copy is kept. The daemon logs `sign_ins_not_kept` with the reason.
- **After the keychain refuses to show a sign-in,** the daemon doesn't ask for it again until that item changes, so the person at the screen isn't asked again and again.

### Provider credentials on v2, when the keychain loses them

On a Mac, `ouro-v2` checks that the default keychain points to an existing file before saving. If it can't confirm one, `doctor --probe` and `auth --check` can still use a credential they read from the vault. An explicit save or `auth --from-vault` reports why the check failed. If the account has no default or its file is missing, choose an existing keychain as the default in Keychain Access, then retry the save. The check and save share a 30-second limit. If the save times out, check whether the item was saved before retrying.

`ouro-v2` reads the OS keychain first (service `ouroboros-v2.<agent>`, account `providers/<provider>`). On Windows that is a file in `%LOCALAPPDATA%\Ouro\credentials`, encrypted with DPAPI so that only the same Windows account can open it. When that copy is gone, it opens the agent's vault with this machine's saved unlock, reads the provider's item and puts the credential back in the keychain if it can. This works for an agent in `~/AgentBundles/<agent>.ouro` whose `agent.json` names a vault. It requires neither `ouro` nor Node.js.

`github-copilot` (also called `copilot`) uses the Copilot sign-in. `anthropic`, `openai-codex`, `minimax` and the v2-only names `openai` and `openai-compat` each use `credentials.apiKey` in their own item. A browser sign-in alone isn't a copy of the API key. `ouro doctor --probe` reports missing or unreadable copies without printing their values. For a missing or refused unlock, run `ouro vault unlock --agent <agent>` under the account running the copy.

`ouro auth --agent <agent> --provider <provider> --check` reports a lookup, not a provider test. `vault_configured` means v2 has a reader for this provider, not that a backup exists. For a lane using Copilot, `ouro doctor --agent <agent> --probe` asks `/models` with each vault copy separately, without falling back to the other sign-in. In JSON, `vault_provider_copies` lists readable copies; `vault_provider_health` reports `present` (not tested, as for every provider but Copilot), `verified` (a nonempty listing, not a model turn), `refused` (red even if the lane works), or `inconclusive` (unproven; retry the probe). `token_differs` compares the saved Copilot token with the one loaded here, or is null when unknown. `doctor --fix`, which the agent's daemon runs about every 40 minutes, saves the Copilot sign-in here over a vault copy that GitHub refuses, once GitHub has listed its models for the one here and refused the copy again. It leaves a copy that works, one whose check was inconclusive, and one that another machine has saved meanwhile, and it doesn't add a missing one. `--dry-run` says what it would save. If the sign-in here doesn't work either, the refusal stays red until someone signs in again.

`ouro auth --provider <provider> --credential-stdin` (add `< <path>` to read it from a file) saves on this machine, then saves a copy in the configured vault. If the backup fails, the answer says so and the local copy remains. Retry the same command once the vault is available. The shared Copilot item can keep a token and a base URL but not a machine-specific integration id.

v2 can open a vault with a PBKDF2 password login or a saved API key. It can't open one that uses Argon2id, two-step login or new-device verification; it says which of those is in the way.

On Windows, run the copy as its own non-admin account and save the unlock under that account with `ouro vault unlock --agent <agent> --store windows-dpapi`, once per Windows profile: a DPAPI file copied from another host or user doesn't unlock anything. DPAPI keeps the unlock from other accounts; any program running as the same user can use it, so don't give the copy's tools access to the profile outside the bundle.

### An ouro-v2 key on Linux without a keyring

`ouro-v2` saves a provider credential through `secret-tool`. When that isn't installed, no Secret Service answers it, or the keyring refuses the write, the credential goes in a file under `~/.ouro-cli/vault-unlock-sealed`, chmod 0600, encrypted the same way as the `sealed-file` unlock store. A new agent on a server or in WSL2 needs nothing extra installed. `ouro auth --check` names the place as `sealed-file`.

- **What the seal protects:** the file alone can't be opened on another machine. Only its permissions (mode 0600) keep it from other users of this machine: the encryption key comes from the machine's identity, often `/etc/machine-id`, which every user can read. So anyone with both the file and that identity, such as from a backup of the whole disk, can open it, and so can any program that runs as this user.
- **Which copy counts:** a sealed credential is newer than any the keyring holds, so it is read first. The next `ouro auth` that the keyring accepts removes the sealed file. `--delete` removes both, unless the agent's vault has a copy that would come back, and says so when the keyring is locked or can't be asked about a copy it may still hold.
- **When the machine changes:** after a new machine id or a restore elsewhere, the file can't be opened. A vault unlock sealed to the old machine can't be either, so enter it again first with `ouro vault unlock --agent <agent>`. Once the agent's vault opens here, `ouro-v2` uses its copy, which may be older. Where there is none it says so, and it never falls back to an older key in the keyring. To keep one here again, store the credential with `ouro auth --agent <agent> --provider <provider>`.
- **When neither works:** an agent whose vault opens here reads its key from there. For one without a vault, `ouro hatch` first asks `ouro-v2 auth --provider <provider> --can-keep`, which stores and removes a made-up secret. If that fails, it makes no agent and says what to install.

### Replacing a v2 agent's credential while it runs

`ouro auth --provider <provider> --credential-stdin` stores the new credential and tells the agent's running daemon, which uses it from the next turn. A turn already running finishes on the old one. A turn that waits because the provider refused the old one (HTTP 401, and no other model on its lane could answer) takes the new one within seconds and goes on; until then `ouro doctor` names it, and nobody's chat hears of it. `--delete` won't remove a local credential if a shared vault copy would restore it; if the vault can't be read, it removes the local one and says the vault wasn't checked. The answer's `daemon` field says `reloaded`, `not-running` (the next start reads the new one) or `needs-restart` with the restart command, for a daemon too old to be told or one that didn't answer.

If the sign-in was repaired without telling the daemon, the waiting turn finds out by itself: before each retry, about once a minute, it reads this machine's stored copy again. It reads the agent's vault instead when this machine has no copy. When it has one, a sign-in repaired only in the vault still needs `--from-vault`, below. While the keychain can't be read, or a locked keyring holds one, nothing changes until a later retry can read it, unless the credential the provider refused was the vault's: then the turn looks in the vault too. It picks up a changed credential, including a second Copilot sign-in, without a restart or a repeat message, and one given to `up` with `--credential-stdin` gives way to the stored one once the provider has refused it, and is then gone, as at a restart. A first Copilot sign-in that the provider hasn't refused is kept while the turn waits for another provider's. An unchanged credential keeps its refusal history.

An agent starts on its vault's credential when this machine's own can't be read, such as while the keyring is locked. The one here may be newer, and the agent keeps using the vault's until it restarts or its credential is reloaded. `ouro auth --check` and `ouro doctor` say so, with the reason and what to run. A running agent's own answer counts, because another shell may reach a keyring the agent can't, or the other way round.

When the new credential is already in the vault, `ouro auth --provider <provider> --from-vault` replaces this machine's copy with the vault's and tells the daemon the same way. It only reads the vault. An API key here that differs from the vault's may be the newer one, so it stays, and the command says so, unless you add `--replace`. One that can't be read here stays too. `ouro provider refresh` never adds it; `ouro auth` does, because it has just saved the new key in the vault. Where the keychain refuses a write and holds no older copy, the answer's `source` is `vault` and ouro-v2 reads the credential there. The same goes for an API key taken without `--replace` when a Linux keyring can't be asked, such as on a host without a Secret Service. If that keyring does hold a key, an agent that can reach it may use that one instead, and the command says so. With `--replace`, and for Copilot, the vault's credential is sealed here and is the one used. If it can't be sealed here either, `source` is `vault` again, and an older key in that keyring is used once the keyring can be asked. On macOS this requires a successful default-keychain check first. If the vault can't be read or has no item, this machine's copy stays as it was.

An agent on ouro-v2 can hold a second GitHub Copilot sign-in, so that one cancelled login doesn't stop it: `ouro auth --agent <agent> --provider github-copilot --second --credential-stdin`. Take it from another app or account, because GitHub ends every token of an app at once when a person cancels that app's approval. A fine-grained personal access token that has only the "Copilot Requests" permission belongs to no app, and is stored as GitHub gives it; `ouro doctor` then says when it ends. `--second` works with `--check`, `--from-vault` and `--delete` too. The second one is kept like the first, in the keychain (`providers/github-copilot-second`) and as an item of that name in the agent's vault, where it may have an integration id. `ouro` reads only the first, and `--delete` moves the second's vault item to the trash.

If a sign-in is a personal access token, choose its expiry on purpose when you make it. [A link that fills in GitHub's form](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens) gives 30 days when it leaves out `expires_in`; `expires_in=none` makes one that doesn't expire, unless an organisation's token lifetime policy blocks that. Give each agent's tokens different end dates, so that no two sign-ins stop on the same day. `ouro doctor` shows a personal access token's end date and turns red 7 days before it, while the sign-in still works. If someone has signed in again on another machine by then, `doctor --fix`, which the agent's daemon runs about every 40 minutes, takes the newer token from the agent's vault once GitHub answers it. Otherwise the agent is told once for each end date, on one of its machines, so its person is asked once, and it keeps the date in view until the sign-in is replaced. Doctor also names the sign-ins with no end date, and the other providers' keys, whose end nothing says. When GitHub gives no date, or one only minutes away, which [it has done wrongly](https://github.com/orgs/community/discussions/172213), doctor says it can't tell.

A tool server's own sign-in gets the same notice when the server says when it ends. A server in `mcpServers` with a read-only `auth_status` tool that answers `{"authenticated": true}` can add `signInEndsAt`: an ISO 8601 time, or `null` when the sign-in has no end. It is when someone has to sign in again, so it stays the same time until they do. A server that renews its own access tokens, or whose sign-in lasts longer with use, leaves the field out. `ouro doctor --probe`, which the agent's daemon runs about every 40 minutes, turns red 7 days before that time and tells the agent once for each end date, on one of its machines. Ouro doesn't renew a tool server's sign-in: the agent signs it in again, on each machine it runs on, and asks its person only if that needs approval. A signed-in server that leaves the field out is named among those whose end isn't known.

While GitHub refuses the first, model calls and web search use the second within the same turn. The first is tried again about once a minute and used from when it works. Only a refused sign-in moves a turn: HTTP 401, or a 403 whose text is `unauthorized: not licensed to use Copilot` or `unauthorized: not authorized to use this Copilot feature`. A rate limit, a used-up quota or a policy or content refusal doesn't. When the second can't help either, say because it is out of quota, the turn waits for a sign-in as it does with one. `ouro doctor` has a line for each of the two. The line is red while GitHub refuses that sign-in, even when the other answers every turn. The one in reserve is checked by listing its models, which uses no model allowance and doesn't prove that a model would answer. So when a model refused the one in reserve, a listing doesn't clear its line; a model's answer does, and so does storing the sign-in again, which proves nothing by itself. `ouro models --agent <agent> --test --second` asks each Copilot model of the lanes, and web search, one short question with the second sign-in only, even while the first works. The running daemon notes how it went. Doctor is also red when both are the same token, since they stop together.

### A v2 agent's A2A key, when its machine loses it

An agent's peers know it by its A2A key, so losing the key would make it a stranger to all of them. `sense-a2a` keeps the key on its machine and, on every start, saves a copy in the agent's vault. The item is `runtime/a2a-keys/<key id>`, one per DID, so a key changed on purpose gets its own copy and never replaces the old one.

When a start finds no key for the DID that `a2a/public-identity.json` names, or a sealed key file that is damaged or was sealed on another machine, it reads that item, checks that what comes back makes exactly that DID, and puts it back. No one has to do anything as long as the vault holds the copy and this machine can still unlock the vault. If it can't get the key, it says why, keeps trying once a minute and never makes a new one. This covers agents in `~/AgentBundles/<agent>.ouro` whose `agent.json` names a vault. v1 keeps its key in the vault already, in the machine's runtime config. On Windows `sense-a2a` can't keep a key yet, on the machine or in the vault.

## Existing Agents

There is no hidden recovery path for a lost vault unlock secret.

For an existing agent with no vault locator, run `ouro vault create --agent <agent>`. The command prompts twice for a human-chosen vault unlock secret without echoing it, writes vault coordinates to `agent.json`, and stores local unlock material for this machine. New unlock secrets must be at least 8 characters and include uppercase and lowercase letters, one number, and one special character. The human must keep that unlock secret outside Ouro; Ouro will not print it, write a portable copy into the bundle, or store it inside the vault.

For an existing agent with a vault locator and a saved unlock secret, run `ouro vault unlock --agent <agent>` on each new machine and enter the saved agent vault unlock secret from the human/operator who controls that vault. Ouro stores only local unlock material for that machine. When the machine's keychain refuses it (a sandbox around the command, or a locked login keychain), the error (`keychain-refused`) says what blocked it, why, and what to run instead.

`ouro vault unlock` verifies the typed unlock secret against the agent vault before replacing this machine's saved local unlock material. A failed validation must not overwrite a previously working Keychain/DPAPI/Secret Service/sealed-file/plaintext entry.

Ouro reads and writes the vault without the `bw` CLI: its own client (`src/repertoire/bitwarden-native.ts`) does the Bitwarden prelogin, a PBKDF2-SHA256 password login, `/api/sync` and the AES-256-CBC + HMAC-SHA256 encryption and decryption with Node's crypto. So a daemon reading its runtime config and provider credentials, and `ouro auth` or `ouro vault config set` writing them, start no `bw` process (each one a full Node.js process), and keep working when an endpoint security product quarantines files inside `bw`. Every store in a process shares one login and one sync; reads within 30 seconds of a sync are served from it. A write creates or updates the login item named for the credential, keeping an existing item's own key, folder, custom fields, password history and other login data exactly as stored; the server refuses it if the item changed since this process read it. Ouro then reads the item back to check it, and a delete moves the item to the trash, as `bw delete item` does. A vault this client does not support (Argon2id KDF, two-step login, new-device verification) goes through `bw` instead, and `OURO_VAULT_NATIVE_READS=0` sends reads and writes through `bw`. `ouro-v2` has its own client (`engine/crates/ouro-vault`) that follows this one and reads and writes the same items; it never uses `bw`. `@bitwarden/cli` is an optional package: an install without it (`npm config set omit optional`) finds `bw` on PATH, or installs the pinned version, only when a vault needs it.

The saved unlock secret, the login kept beside it and `ouro-v2`'s copies of provider credentials are the only durable local credentials. Each agent's folder under `~/.ouro-cli/bitwarden/` holds one disposable `bw` profile per installed `bw` version (`bw-<version>/`), so a machine with several `bw` installs (one per Node version) never shares or migrates one profile between them. When a local step fails on an authenticated profile (an unlock that fails because the profile is corrupt or half-migrated, or because its session is missing), Ouro moves the profile aside and logs in fresh once with the saved unlock secret, without asking the human. Server steps (login, sync), network errors, rate limits, gateway errors, lock contention and rejected secrets never discard a profile, so a bad secret or a flaky server costs at most one server login.

When the vault rejects the saved unlock secret, Ouro keeps the saved entry and writes a private rejection record (`.ouro-unlock-rejected`, mode 0600) in the agent's `bw` folder. Every process honors the record and stops logging in with that secret, and reports `ouro vault unlock --agent <agent>` as the repair. Saving a secret with `ouro vault unlock` (even the same one) or any successful login clears the record. Ouro never deletes saved unlock material automatically, because a misclassified error would otherwise turn into a human prompt. Legacy local unlock entries may be read for compatibility, but they are copied to canonical vault coordinates only after a successful vault login.

For an existing agent whose `agent.json` already has vault coordinates but whose unlock secret was not saved or is lost, Ouro cannot recover it from the remote vault or expose it from Keychain, DPAPI, Secret Service, or plaintext fallback. The repair is to create a replacement agent vault and re-auth/re-enter credentials into it.

Use `ouro vault replace --agent <agent>` only when the bundle already has vault coordinates and there is no local credential export to import. By default it uses the stable agent vault email, `<agent>@ouro.bot`; it does not invent timestamped `+replaced` addresses. It creates an empty vault, writes vault coordinates to `agent.json`, stores local unlock material on this machine, and imports nothing.

Use `ouro vault recover --agent <agent> --from <json>` only when the human still has a local JSON credential export from an earlier alpha. By default it uses the stable agent vault email and imports the JSON once without printing credential values.

If the stable vault account already exists, the command stops. If the human has the unlock secret, run `ouro vault unlock --agent <agent>`. If the unlock secret is truly lost and the operator intentionally wants a different vault account, only use `--email <email>` when intentionally moving the agent; rerun `replace` or `recover` with that explicit address.

## Old Auth-Style Agents

Use this checklist for any existing agent that predates the vault-backed credential model.

1. Pull the latest bundle and harness.

   ```bash
   ouro clone <bundle-git-remote>
   ```

   If the bundle is already present, pull it with normal git sync or run `ouro up` once so bundle update hooks can run.

2. Check whether the bundle has vault coordinates.

   ```bash
   ouro vault status --agent <agent>
   ```

   If the status says `vault locator: not configured in agent.json`, the agent has not set up its vault yet. Create one:

   ```bash
   ouro vault create --agent <agent>
   ```

   Enter and confirm a human-chosen unlock secret when prompted. The prompt does not echo the secret. Save that unlock secret outside Ouro immediately. Another machine cannot unlock this agent vault without it. After this, re-enter provider/runtime credentials with the auth and vault config commands below.

3. If the bundle has vault coordinates but nobody saved an unlock secret, choose the repair path that matches what actually exists.

   If there is no local credential export, create an empty agent vault:

   ```bash
   ouro vault replace --agent <agent>
   ```

   This is the expected path for agents that already existed before provider credentials moved into per-agent vaults. Enter and confirm a human-chosen unlock secret when prompted, and save it outside Ouro immediately. The prompt does not echo the secret. The command stores vault coordinates in `agent.json` and imports no credentials.

   If the human does have a local JSON credential export, recover into the agent vault and import it:

   ```bash
   ouro vault recover --agent <agent> --from <json>
   ```

   Repeat `--from <json>` for each local JSON export that should be imported. Enter and confirm a human-chosen unlock secret when prompted, and save it outside Ouro immediately. The prompt does not echo the secret. The command stores vault coordinates in `agent.json`, imports provider credentials into `providers/*`, imports portable runtime/integration credentials into `runtime/config`, imports BlueBubbles local attachment fields into `runtime/machines/<machine-id>/config`, and prints only field/provider summaries.

4. Unlock the vault on this machine.

   Reads and writes never need `bw` (see the vault section above), so this only affects vaults that go through `bw`. When the bundled pinned `bw` fails to load one of its own modules (an endpoint security product can quarantine a file inside it), Ouro logs `repertoire.bw_cli_bundled_broken` once and uses the `bw` on PATH for the rest of the process, with that version's own profile directory. If readiness still reports that the local Bitwarden CLI installation is incomplete, no working `bw` was found: repair the CLI selected by Ouro (the bundled copy, or install one on PATH), then run `ouro doctor` before retrying `ouro up`. A working `bw --version` on PATH does not validate Ouro's bundled copy. A missing Node.js module is a local installation failure, not evidence that the vault is locked or provider credentials are invalid. Do not replace the vault or reauthenticate providers to repair missing CLI files. Startup remains blocked until the normal credential and provider checks pass.

   ```bash
   ouro vault unlock --agent <agent>
   ```

   If you just ran `ouro vault replace` or `ouro vault recover`, this machine is already unlocked for the agent vault; run `ouro vault status --agent <agent>` to confirm.

5. Re-enter provider credentials into the agent vault if recovery did not import them or if they are stale.

   ```bash
   ouro auth --agent <agent> --provider <provider>
   ```

   Repeat for every provider the agent should be able to use. Do not copy old local credential files into the bundle. Do not paste raw secrets into chat.

6. Re-enter runtime, sense, integration, travel, and tool credentials into vault items if recovery did not import them or if they are stale.

   ```bash
   ouro connect --agent <agent>
   ouro connect perplexity --agent <agent>
   ouro connect embeddings --agent <agent>
   ouro connect teams --agent <agent>
   ouro connect bluebubbles --agent <agent>
   ouro connect voice --agent <agent>
   ```

   Use `ouro connect` when a guided connector exists. Use `vault config set` only for fields that do not have a guided connector yet. BlueBubbles and Voice transports are local attachments; run their connectors separately on each machine that should bridge iMessage, local audio, Twilio phone calls, or browser meeting audio.

7. Choose this machine's provider/model lanes.

   ```bash
   ouro use --agent <agent> --lane outward --provider <provider> --model <model>
   ouro use --agent <agent> --lane inner --provider <provider> --model <model>
   ```

8. Refresh, verify, and start.

   ```bash
   ouro repair --agent <agent>
   ouro provider refresh --agent <agent>
   ouro auth verify --agent <agent>
   ouro vault config status --agent <agent>
   ouro up
   ```

9. After vault-backed auth verifies, remove obsolete local credential artifacts by hand. They are not a supported fallback and must not be committed.

## Command Vocabulary

Keep the core auth/provider vocabulary small:

```bash
ouro vault unlock --agent <agent>
ouro vault status --agent <agent>
ouro vault replace --agent <agent>
ouro vault recover --agent <agent> --from <json> [--from <json> ...]
ouro vault config set --agent <agent> --key <field>
ouro vault config set --agent <agent> --key <field> --scope machine
ouro vault config status --agent <agent> [--scope agent|machine|all]
ouro vault item set --agent <agent> --item <path> --secret-field <field> [--secret-stdin] [--public-field <key=value>] [--note <text>]
ouro vault item set --agent <agent> --item <path> --template porkbun-api
ouro vault item status --agent <agent> --item <path>
ouro vault item get --agent <agent> --item <path> [--secret-field <name>] | your-command
ouro vault item list --agent <agent> [--prefix <path-prefix>]
ouro vault ops porkbun set --agent <agent> --account <account>
ouro vault ops porkbun status --agent <agent> [--account <account>]
ouro connect --agent <agent>
ouro connect providers --agent <agent>
ouro connect search --agent <agent>
ouro connect perplexity --agent <agent>
ouro connect embeddings --agent <agent>
ouro connect teams --agent <agent>
ouro connect bluebubbles --agent <agent>
ouro connect voice --agent <agent>
ouro auth --agent <agent> --provider <provider>
ouro auth verify --agent <agent> [--provider <provider>]
ouro repair --agent <agent>
ouro provider refresh --agent <agent>
ouro use --agent <agent> --lane outward|inner --provider <provider> --model <model>
```

Deprecated or compatibility command paths should not become new architecture. This harness is still alpha; prefer the simple contract over legacy shims.

The `inner` lane is a provider/model lane, not the private-runtime system name.
Provider/model selection belongs to `agent.json` lanes; `privateRuntime` cannot select providers or models.
