# Migrating Commerce / Payments from Ouroboros v1 Core to Agent Plugin 1.0

In Ouroboros v1, purchase mandates, Stripe Issuing virtual cards, and flight bookings lived in `src/commerce/{types,store}.ts`, `src/repertoire/tools-commerce.ts`, `src/repertoire/tools-stripe.ts`, `src/repertoire/stripe-client.ts`, and `src/repertoire/tools-flight.ts`, pulling the `stripe` SDK into the harness `package.json`.

In Ouroboros v2, core `engine/` contains zero commerce, Stripe, or flight-booking code. Agents that handle family payments pin and enable the standalone `commerce` Agent Plugins 1.0 package.

## Preserved Bundle State & Vault Credentials

| Path / vault item | Role | Migration behavior |
|---|---|---|
| `<bundle>/state/commerce/checkouts/<checkoutId>.json` | AP2 mandate records (`previewed -> confirmed -> reserved -> attempted -> consumed \| voided`) | Preserved untouched on disk |
| `<bundle>/state/commerce/access-log.jsonl` | Append-only audit trail of all mandate reads and state transitions | Preserved untouched on disk |
| Agent vault (`runtime/config` / ordinary credential item) | Stripe Issuing API key and travel booking credentials | Stay in the owning agent's vault; never written to bundle files |

## Consent Classes & Safety Invariants

- **`consequential` actions** (`commerce_checkout_commit`, `commerce_card_create`, `commerce_card_deactivate`, `commerce_flight_order`): require explicit confirmation prompts and host-enforced family trust.
- **`person-only` refusals** (`commerce_confirm_purchase`, `commerce_reveal_card_secret`, `commerce_raise_spend_policy`): never exposed as agent-callable MCP tools; direct calls return the typed Ouro Actions `person-only` refusal (`exit: 2`).
- **Current-turn human confirmation:** `commerce_checkout_commit` must verify that the authenticated family human's current-turn message carries the verbatim `CONFIRM_PURCHASE checkout <id> digest <sha256> for <summary>` phrase generated in a previous turn.
- **No blind double charges:** Every consequential payment call persists `attempted` before contacting Stripe/airlines and `consumed` only after confirmation.
- **Flight hold note:** In v1, `flight_hold` was a mandate-gated stub rather than a live airline inventory hold. The standalone `ouro-commerce-mcp` implementation must either wire a live provider hold API or explicitly report `unsupported` rather than simulating a hold.

## v1 to v2 Cutover Steps

1. Run `ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro --json` and confirm `state/commerce/` is preserved.
2. Pin and enable `commerce` from `plugins/marketplace.json` in `plugins.lock.json` and `agent.json`.
3. Verify `commerce_access_log` reads existing v1 audit history cleanly and `commerce_card_list` returns card IDs and last-4 digits only (zero PAN/CVC).
4. Prove the safety gates before live spend:
   - Non-family caller receives `family-required`.
   - `commerce_checkout_commit` without verbatim human current-turn confirmation fails with `commit-failed`.
   - Direct call to `commerce_confirm_purchase`, `commerce_reveal_card_secret`, or `commerce_raise_spend_policy` returns `code: "person-only"`.
   - Full preview -> family confirmation -> commit -> `attempted`/`consumed` round-trip succeeds on a sandbox/test card.

## Rollback

Disable `commerce` in `agent.json` and keep `state/commerce/` untouched; v1 reads the exact same checkout JSON and `access-log.jsonl` files.
