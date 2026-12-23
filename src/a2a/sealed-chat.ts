/**
 * Sealed agent-to-agent chat over A2A (friends `message` kind).
 *
 * Both directions use the same primitive: the text is signed by the sender and
 * sealed to the recipient inside ONE friends DataPart, so a message is confidential
 * and tamper-evident over any transport (tailnet, LAN, relay). The network is a
 * pipe, not the lock.
 *
 * - `sealChatMessage` builds the single-DataPart A2A message for a recipient whose
 *   Ed25519 key the sender already trusts (a pinned DID, or a did:key card).
 * - `openChatMessage` opens one through the SAME `receiveShare` pipeline every
 *   friends kind uses (unseal, sender binding, pinned-key signature, replay guard,
 *   trust floor), pinned to the sender the opener expects. There is no second,
 *   hand-rolled verification path.
 */
import {
  keyAgreementFromDidKey,
  MemoryPinStore,
  pinOnFirstContact,
  receiveShare,
  sealEnvelope,
  wrapInDataPart,
  type A2AMessage as FriendsA2AMessage,
  type DidKeyIdentity,
  type SeenLedgerLike,
  type Sodium,
} from "@ouro.bot/friends/a2a-client"
import { MAX_MESSAGE_TEXT_CHARS, prepareMessage, type ApprovalAnswer, type FriendStore, type MissionStore } from "@ouro.bot/friends"
import { emitNervesEvent } from "../nerves/runtime"
import { withKeyHandoffs, type WithKeyHandoffs } from "./key-handoff"
import type { A2AMessage, A2AMessagePart } from "./types"

/** What an agent replies when its turn produced no text; sealed like any reply. */
export const EMPTY_CHAT_REPLY = "(no reply)"

export interface SealChatMessageInput {
  sodium: Sodium
  /** The sender's own identity (signs the envelope). */
  from: WithKeyHandoffs
  recipientDid: string
  /** The recipient's Ed25519 public key (from its pinned DID or did:key). */
  recipientEd25519Pub: Uint8Array
  text: string
  conversationId?: string
  /** Marks the text as a command relayed from the sender's principal; signed with it. */
  onBehalfOf?: "principal"
}

/** Seal `text` from `from` to the recipient as a single friends DataPart. Returns
 * the harness-shaped A2A message; callers add role/messageId/contextId. */
export function sealChatMessage(input: SealChatMessageInput): { parts: A2AMessagePart[] } {
  const text = input.text.trim() === "" ? EMPTY_CHAT_REPLY : input.text.slice(0, MAX_MESSAGE_TEXT_CHARS)
  const prepared = prepareMessage({
    fromAgentId: input.from.did,
    text,
    ...(input.conversationId !== undefined ? { conversationId: input.conversationId } : {}),
    ...(input.onBehalfOf ? { onBehalfOf: input.onBehalfOf } : {}),
  })
  /* v8 ignore next -- the text is normalized above and the sender DID comes from a real identity @preserve */
  if (!prepared.ok) throw new Error(`cannot prepare chat message: ${prepared.status}`)
  const sealed = sealEnvelope({
    sodium: input.sodium,
    envelope: withKeyHandoffs(prepared.envelope as unknown as Record<string, unknown>, input.from),
    friendsKind: "message",
    fromIdentity: input.from,
    recipientDid: input.recipientDid,
    recipientX25519Pub: keyAgreementFromDidKey({ sodium: input.sodium, ed25519Pub: input.recipientEd25519Pub }),
  })
  const wrapped = wrapInDataPart({ sealedEnvelope: sealed, recipientDid: input.recipientDid })
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_chat_sealed",
    message: "sealed an A2A chat message",
    meta: { recipientDid: input.recipientDid, chars: text.length },
  })
  return { parts: wrapped.parts as unknown as A2AMessagePart[] }
}

export interface OpenChatMessageInput {
  sodium: Sodium
  /** The opener's own identity (the seal recipient). */
  self: DidKeyIdentity
  message: A2AMessage
  /** The sender the opener expects, and its Ed25519 key, pinned before opening. */
  senderDid: string
  senderEd25519Pub: Uint8Array
  /** A durable seen ledger, so a replayed reply is refused across runs (the CLI keeps one beside its identity file).
   * Omitted: a fresh in-memory ledger, which still refuses unbound, stale and misaddressed replies. */
  seen?: SeenLedgerLike
  /** Clock override for the binding freshness check (tests). */
  now?: Date | number
}

export type OpenChatMessageResult =
  | { ok: true; text: string; conversationId?: string; issuedAt: string }
  | { ok: false; reason: string }

class MemorySeenLedger implements SeenLedgerLike {
  private readonly seen = new Set<string>()
  isSeen(nonce: string): boolean { return this.seen.has(nonce) }
  markSeen(nonce: string): void { this.seen.add(nonce) }
}

/** A `message` receipt imports nothing, so the stores must never be reached. */
function unreachableStore<T extends object>(name: string): T {
  return new Proxy({}, { get() { throw new Error(`sealed chat must not touch the ${name}`) } }) as T
}

/** Unseal and verify through `receiveShare`, pinned to the expected sender. Both openers below share this one path. */
async function receiveSealedMessage(input: OpenChatMessageInput): ReturnType<typeof receiveShare> {
  const pinStore = new MemoryPinStore()
  pinOnFirstContact({ pinStore, fromAgentId: input.senderDid, did: input.senderDid, ed25519Pub: input.senderEd25519Pub })
  return receiveShare({
    sodium: input.sodium,
    store: unreachableStore<FriendStore>("friend store"),
    missionStore: unreachableStore<MissionStore>("mission store"),
    pinStore,
    // Only the pre-pinned sender can verify: any other signer resolves to nothing.
    didResolution: {
      async resolveAndPin({ fromAgentId }) {
        const pinned = pinStore.get(fromAgentId)
        return pinned ? { ed25519Pub: pinned.ed25519Pub } : null
      },
    },
    seen: input.seen ?? new MemorySeenLedger(),
    a2aMessage: input.message as unknown as FriendsA2AMessage,
    recipientDid: input.self.did,
    recipientIdentity: { x25519Priv: input.self.x25519Priv, x25519Pub: input.self.x25519Pub },
    // The opener chose this sender; the signature, not this level, is the gate.
    trustOfSource: "family",
    options: { rejectUnboundEnvelopes: true, ...(input.now !== undefined ? { now: input.now } : {}) },
  })
}

/** Open a sealed chat message from an expected sender through `receiveShare`. */
export async function openChatMessage(input: OpenChatMessageInput): Promise<OpenChatMessageResult> {
  const result = await receiveSealedMessage(input)
  if (result.state === "rejected") {
    emitNervesEvent({
      level: "warn",
      component: "channels",
      event: "channel.a2a_chat_open_rejected",
      message: "refused a sealed A2A chat message",
      meta: { senderDid: input.senderDid, reason: result.reason },
    })
    return { ok: false, reason: result.reason }
  }
  /* v8 ignore next -- any other kind reaches a store, and these stores throw: only a message can complete here @preserve */
  if (result.friendsKind !== "message" || !result.message) return { ok: false, reason: "not_a_message" }
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_chat_opened",
    message: "opened a verified A2A chat message",
    meta: { senderDid: input.senderDid, chars: result.message.text.length },
  })
  return {
    ok: true,
    text: result.message.text,
    ...(result.message.conversationId !== undefined ? { conversationId: result.message.conversationId } : {}),
    issuedAt: result.message.issuedAt,
  }
}

export type OpenApprovalAnswerResult =
  | { ok: true; approvalAnswer: ApprovalAnswer; envelopeBindingId: string; issuedAt: string }
  | { ok: false; reason: string }

/**
 * Open a sealed approval answer from the expected sender. friends checks the signed field (deny only, a well-formed
 * relay token, never with `onBehalfOf`, bound and at most 10 minutes old) and refuses it from a sender it can't
 * verify. A sealed message without the field is refused here: only the field answers, never the text.
 */
export async function openApprovalAnswer(input: OpenChatMessageInput): Promise<OpenApprovalAnswerResult> {
  const result = await receiveSealedMessage(input)
  const refuse = (reason: string): OpenApprovalAnswerResult => {
    emitNervesEvent({ level: "warn", component: "channels", event: "channel.a2a_approval_answer_refused", message: "refused a sealed approval answer", meta: { senderDid: input.senderDid, reason } })
    return { ok: false, reason }
  }
  if (result.state === "rejected") return refuse(result.reason)
  // Only a message receipt carries `message`: any other kind reaches a store, and these stores throw.
  const answer = result.message?.approvalAnswer
  if (!answer) return refuse("not_an_approval_answer")
  /* v8 ignore next -- rejectUnboundEnvelopes is forced on, so a completed receipt always has its binding id @preserve */
  if (!result.bindingId) return refuse("unbound_approval_answer")
  emitNervesEvent({ component: "channels", event: "channel.a2a_approval_answer_opened", message: "opened a verified approval answer", meta: { senderDid: input.senderDid } })
  return { ok: true, approvalAnswer: { ...answer }, envelopeBindingId: result.bindingId, issuedAt: result.message!.issuedAt }
}
