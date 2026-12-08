---
name: commerce-mandates
description: "Execute AP2 digest-bound purchase previews, human-confirmed commits, capped Stripe virtual cards, and travel bookings while enforcing Ouro Actions consequential and person-only payment guardrails."
allowed-tools: commerce_checkout_preview, commerce_checkout_commit, commerce_receipt_get, commerce_access_log, commerce_card_list, commerce_card_create, commerce_card_deactivate, commerce_flight_search, commerce_flight_order
---

# Commerce Mandates

Use this skill for every payment, virtual card, or flight booking flow through the standalone `commerce` Agent Plugin 1.0.

## Mandatory AP2 Preview -> Human Confirmation -> Commit Flow

1. **Require family trust.** Never run commerce tools for strangers, acquaintances, or non-family friends.
2. **Always preview first.** Call `commerce_checkout_preview` with exact merchant, positive decimal amount (max 2 decimal places), 3-letter currency, allowed tool, and exact constraints (`type` and `merchant_categories` for `commerce_card_create`, `offer_id` for `commerce_flight_order`).
3. **Wait for a separate human turn.** Show the returned `confirmationMessage` to the family member and stop. Never self-confirm (`commerce_confirm_purchase` is `person-only`).
4. **Commit only on verbatim match.** In the turn where the family member replies verbatim with the `confirmationMessage`, call `commerce_checkout_commit` with `confirmation: "CONFIRM_PURCHASE"` and the exact `checkout_id` and `digest`.
5. **Reconcile on uncertainty, never blind-retry.** Payment tools mark a mandate `attempted` before calling Stripe or an airline. On any failure or timeout, inspect `commerce_card_list` and `commerce_receipt_get` before creating a new preview.
6. **Respect person-only boundaries.** Never ask for or output raw PAN/CVC (`commerce_reveal_card_secret`) or modify spend policy limits (`commerce_raise_spend_policy`).
