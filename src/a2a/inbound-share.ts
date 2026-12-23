import {
  unwrapDataPart,
  openSealedEnvelope,
  receiveShare,
  type EnvelopeBindingOptions,
  type PinStore,
  type SeenLedgerLike,
  type Sodium,
  type A2AMessage as FriendsA2AMessage,
} from "@ouro.bot/friends/a2a-client"
import {
  findFriendByDid,
  isTrustedLevel,
  type ApprovalAnswer,
  type FriendRecord,
  type FriendStore,
  type MissionStore,
  type TrustLevel,
} from "@ouro.bot/friends"
import { emitNervesEvent } from "../nerves/runtime"
import type { HarnessDidResolution } from "./did-resolution"
import type { A2AIdentity } from "./identity"
import { readKeyHandoffs } from "./key-handoff"
import { bindingWindowsWithinRetention } from "./seen-ledger"
import type { A2AMessage } from "./types"
import type { DidMismatch } from "./refusals"

/**
 * The dependencies the inbound bridge needs. The stores are the agent's own
 * file-backed friend/mission/pin/seen stores (the durable Slice-1 homes). The
 * `identity` is the agent's self A2A identity (its did:key + derived X25519 keys),
 * used as the unseal recipient.
 */
export interface InboundShareDeps {
  sodium: Sodium
  store: FriendStore
  missionStore: MissionStore
  pinStore: PinStore
  didResolution: HarnessDidResolution
  seen: SeenLedgerLike
  identity: A2AIdentity
  /** Clock and age windows for the signed binding check (tests inject a clock). Unbound envelopes are always refused. */
  bindingOptions?: Omit<EnvelopeBindingOptions, "rejectUnboundEnvelopes">
}

/** The outcome of bridging an inbound A2A message through `receiveShare`. */
export type InboundShareResult =
  | {
      /** The friends import completed. Run the turn keyed on `verifiedDid`. */
      outcome: "completed"
      /** The signed, verified sender DID — the turn's `externalId`. */
      verifiedDid: string
      /** The trust read from the friend store BY `verifiedDid` (never defaulted). */
      trust: TrustLevel
      friendsKind: string
      status: string
      /** Present for a verified `message` kind: the authenticated chat text. */
      message?: { text: string; conversationId?: string; onBehalfOf?: "principal"; approvalAnswer?: ApprovalAnswer; issuedAt: string }
      /** The sender's friend record, when the verified DID is a known friend. */
      friend?: FriendRecord
      /** The signed per-message id (friends' envelope binding): stable across redeliveries of the same message. */
      bindingId?: string
    }
  | {
      /** The message was rejected; do NOT run a turn. */
      outcome: "rejected"
      reason: string
      /** Set when the sender's address belongs to a friend this agent knows under another DID. */
      mismatch?: DidMismatch
    }
  | {
      /** The message carries no friends DataPart — the caller falls back to the
       * legacy text path (status-quo `stranger` behavior). */
      outcome: "not-a-share"
    }

/** Whether the inbound message carries a friends data part (kind:"data"). */
function hasDataPart(message: A2AMessage): boolean {
  return Array.isArray(message.parts) && message.parts.some((p) => p && p.kind === "data")
}

/**
 * The DID this agent has for the card address an unknown sender gave, when that is another DID: the sender's key changed.
 * The address is only a claim, so it words the refusal and never grants anything.
 */
async function didMismatch(message: A2AMessage, senderDid: string, store: FriendStore): Promise<DidMismatch | undefined> {
  const claimed = message.metadata?.senderCardUrl
  if (typeof claimed !== "string") return undefined
  for (const friend of await store.listAll!()) {
    const a2a = friend.agentMeta?.a2a
    // A record merged away after a key change can keep the old DID at the same address, so only trusted ones count.
    if (!isTrustedLevel(friend.trustLevel)) continue
    if (a2a?.cardUrl === claimed && a2a.did && a2a.did !== senderDid) return { expectedDid: a2a.did, senderDid }
  }
  return undefined
}

/**
 * Bridge an inbound A2A message through friends' `receiveShare`, keying the result
 * on the VERIFIED sender DID.
 *
 * Ordering (the security-critical trap — `trustOfSource` is read from the store BY
 * the just-verified DID, never defaulted, never from the envelope):
 *   1. `unwrapDataPart` — no friends part ⇒ `not-a-share` (caller does text path).
 *   2. `openSealedEnvelope` (pre-unseal) — extract the SIGNED sender DID. Unseal /
 *      recipient-mismatch failures ⇒ `rejected` (no turn). (This open does NOT
 *      verify the signature; the real auth gate is the `DidVerifier` inside
 *      `receiveShare`, so a forged-high-trust claim here is harmless — the forge is
 *      rejected by the verifier regardless of the trust we read.)
 *   3. `settleSender(verifiedDid)` — apply a signed rotation to that DID, or finish
 *      one whose record did not follow, BEFORE trust is read, so the first message
 *      after a rotation is judged against the moved record. A rejected rotation, or
 *      a record that still cannot follow ⇒ `resolve_failed`, nothing consumed. (A
 *      key handoff carries its own two signatures, so applying it before
 *      this message's signature is checked gives a forger nothing.)
 *   4. `findFriendByDid(store, verifiedDid)` — read trust off that record; an
 *      unknown DID ⇒ `stranger` (never a default-up).
 *   5. `receiveShare({ ..., trustOfSource })` — re-unseal (deterministic) + resolve
 *      & pin + run `DidVerifier` (forge fails HERE) + replay-dedup + import.
 *   6. Map the result. `completed` ⇒ run the turn at `verifiedDid`/`trust`.
 */
export async function receiveInboundShare(
  message: A2AMessage,
  deps: InboundShareDeps,
): Promise<InboundShareResult> {
  const friendsMessage = message as unknown as FriendsA2AMessage
  const payload = unwrapDataPart(friendsMessage)
  if (!payload) {
    // No (valid) friends part. If there was a data part at all, it was a malformed
    // friends attempt → reject; otherwise it's a legacy text message → not-a-share.
    if (hasDataPart(message)) {
      emitNervesEvent({
        component: "channels",
        event: "channel.a2a_inbound_rejected",
        message: "rejected malformed inbound A2A data part",
        meta: { reason: "malformed_message" },
      })
      return { outcome: "rejected", reason: "malformed_message" }
    }
    return { outcome: "not-a-share" }
  }

  const recipientIdentity = {
    x25519Priv: deps.identity.x25519Priv,
    x25519Pub: deps.identity.x25519Pub,
  }

  // Pre-unseal to learn the SIGNED sender DID before we can read its trust.
  const opened = openSealedEnvelope({
    sodium: deps.sodium,
    sealedEnvelope: { v: payload.v, sealed: payload.sealed },
    recipientDid: deps.identity.did,
    recipientIdentity,
  })
  if (!opened.ok) {
    emitNervesEvent({
      component: "channels",
      event: "channel.a2a_inbound_rejected",
      message: "rejected inbound A2A envelope (unseal/recipient)",
      meta: { reason: opened.error },
    })
    return { outcome: "rejected", reason: opened.error }
  }

  const verifiedDid = opened.fromAgentId
  if (!(await deps.didResolution.settleSender({ did: verifiedDid, pinStore: deps.pinStore, handoffs: readKeyHandoffs(message.metadata) }))) {
    emitNervesEvent({
      component: "channels",
      event: "channel.a2a_inbound_rejected",
      message: "rejected inbound A2A share (the sender's key rotation could not be applied)",
      meta: { reason: "resolve_failed", verifiedDid },
    })
    return { outcome: "rejected", reason: "resolve_failed" }
  }
  // Read trust from the friend store BY the verified DID — never defaulted, never
  // from the envelope. Unknown (or empty) DID ⇒ stranger. `findFriendByDid` itself
  // refuses a falsy did (never matches a did-less record), so this is safe to call
  // unconditionally.
  const record = await findFriendByDid(deps.store, verifiedDid)
  const trust: TrustLevel = record?.trustLevel ?? "stranger"

  const result = await receiveShare({
    sodium: deps.sodium,
    store: deps.store,
    missionStore: deps.missionStore,
    pinStore: deps.pinStore,
    didResolution: deps.didResolution,
    seen: deps.seen,
    a2aMessage: friendsMessage,
    recipientDid: deps.identity.did,
    recipientIdentity,
    trustOfSource: trust,
    // Every sender on friends alpha.15 or later binds its envelopes to recipient, kind, id and time; an unbound
    // envelope can be replayed or re-sealed to another recipient, so it is refused.
    options: { ...bindingWindowsWithinRetention(deps.bindingOptions), rejectUnboundEnvelopes: true },
  })

  if (result.state === "completed") {
    emitNervesEvent({
      component: "channels",
      event: "channel.a2a_inbound_verified",
      message: "verified inbound A2A share; keying turn on sender DID",
      meta: { verifiedDid, trust, friendsKind: result.friendsKind, status: result.status },
    })
    return {
      outcome: "completed",
      verifiedDid,
      trust,
      friendsKind: result.friendsKind,
      status: result.status,
      ...(result.message ? { message: result.message } : {}),
      // Unbound envelopes are refused above, so a completed receipt always carries its signed binding id.
      bindingId: result.bindingId,
      /* v8 ignore next -- a completed receipt implies a trusted friend record: an unknown DID reads as stranger and is refused @preserve */
      ...(record ? { friend: record } : {}),
    }
  }

  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_inbound_rejected",
    message: "rejected inbound A2A share",
    meta: { reason: result.reason, verifiedDid, trust },
  })
  const mismatch = result.reason === "untrusted_source" && !record ? await didMismatch(message, verifiedDid, deps.store) : undefined
  return { outcome: "rejected", reason: result.reason, ...(mismatch ? { mismatch } : {}) }
}
