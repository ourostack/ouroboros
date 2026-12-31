import { createHash } from "node:crypto"

import type { ApprovalRequestPayload } from "../a2a/approval-request-wire"
import { cardDid, deliverSealedA2AChat, fetchA2AAgentCard, sendSealedApprovalRequest } from "../a2a/client"
import { loadSelfA2AIdentity } from "../a2a/identity"
import { loadAgentConfig } from "../heart/identity"
import type { DidKeyIdentity } from "@ouro.bot/friends/a2a-client"
import { productFor, productIntroduction } from "../heart/product/active"
import type { ProductIntroduction } from "../heart/product/types"
import { emitNervesEvent } from "../nerves/runtime"

/**
 * The messages an agent starts itself (house notices, external events, unprompted messages) go to the owner's primary
 * agent over A2A instead of to the owner's Telegram, so one bot decides what reaches the phone (Ari, 2026-11-22: "my
 * desired end state is to only be getting notifications on my phone by the one primary bot"). Replies to the owner stay
 * on Telegram.
 */

/** The names the route's messages use, from the agent's settings and its product. */
export interface OwnerRouteWords extends ProductIntroduction {
  /** What the owner calls their primary agent. */
  peer: string
  /** Starts every dedupe key. The peer matches repeats on it, so it doesn't change when the agent is renamed. */
  keyPrefix: string
}

const UNNAMED_PEER = "your main agent"

/** The peer as the sending agent reads it: "your main agent" is said to the owner. */
export const ownerRoutePeerForAgent = (peer: string): string => peer === UNNAMED_PEER ? "the owner's main agent" : `${peer}, the owner's main agent`

export function ownerRouteWords(agentName: string, peerName?: string): OwnerRouteWords {
  const own = productIntroduction(agentName) ?? { name: agentName, from: agentName, owner: "the owner" }
  return { ...own, peer: peerName ?? UNNAMED_PEER, keyPrefix: productFor(agentName)?.id ?? agentName }
}

export interface OwnerRouteItem {
  /** The Telegram idempotency key the message would have gone out under. */
  key: string
  text: string
  /** A critical one goes to Telegram when the peer can't be reached; the rest wait for the peer. */
  critical: boolean
  /** One per condition, so a re-fire updates the peer's item instead of adding one. */
  dedupeKey: string
  /**
   * With the approval relay on, the request the peer's harness takes instead of the text: it is sent sealed in its own
   * part, and no text goes with it, so the token, code and action line never reach the peer's model.
   */
  approvalRequest?: ApprovalRequestPayload
  /** What only the owner can give this one; without it the message gives the product's reason, or none. */
  why?: string
}

export type OwnerRouteOutcome = { status: "delivered" } | { status: "unreachable"; detail: string }
export type OwnerRoute = ((item: OwnerRouteItem) => Promise<OwnerRouteOutcome>) & {
  /** Checks that the peer answers as itself, sending nothing. */
  probe?: () => Promise<OwnerRouteOutcome>
  /** The names its messages use; the agent's own when left out. */
  words?: OwnerRouteWords
  /** The peer's pinned DID, which the approval relay's switch must name. */
  peerDid?: string
}

/**
 * A route send that takes longer than this is abandoned, so the owner gets the card well inside its 5-minute window. The peer
 * answers once it has taken the message, not after its turn, so only a peer that hangs comes near it.
 */
export const OWNER_ROUTE_SEND_TIMEOUT_MS = 15_000

/** How often the agent checks the peer, and how many failed checks in a row (15 minutes) count as down. */
export const OWNER_ROUTE_WATCH_INTERVAL_MS = 5 * 60_000
export const OWNER_ROUTE_WATCH_FAILURES = 3
const sentence = (text: string): string => text.charAt(0).toUpperCase() + text.slice(1)

export const ownerRouteDownText = (peer: string): string => sentence(`${peer} has been unreachable for 15 min, so agents can't reach you that way.`)
export const ownerRouteBackText = (peer: string): string => sentence(`${peer} is reachable again, so agents can reach you that way as before.`)
export const ownerRouteFallbackPrefix = (peer: string): string => sentence(`${peer} can't be reached, so this comes to you directly.`)

/** Held notices the peer couldn't take are tried again after 30 seconds, then twice as long each time, up to 15 minutes. */
export const OWNER_ROUTE_RETRY_FIRST_MS = 30_000
export const OWNER_ROUTE_RETRY_MAX_MS = 15 * 60_000

/**
 * When the background tick may offer held notices to the peer again. A peer that can't be reached is retried on a
 * doubling delay instead of on every tick (the tick is seconds apart, and each held notice is one try). A pass that
 * leaves nothing held resets it. A new message still tries the peer at once, and takes the held ones with it.
 */
export function ownerRouteRetry(now: () => number = Date.now): { due: () => boolean; settle: (cleared: boolean) => void } {
  let failures = 0
  let retryAt = 0
  return {
    due: () => now() >= retryAt,
    settle(cleared) {
      if (cleared) { failures = 0; retryAt = 0; return }
      failures += 1
      const delayMs = Math.min(OWNER_ROUTE_RETRY_MAX_MS, OWNER_ROUTE_RETRY_FIRST_MS * 2 ** (failures - 1))
      retryAt = now() + delayMs
      emitNervesEvent({ level: "warn", component: "senses", event: "senses.telegram_owner_route_backoff", message: "held notices wait before the owner's primary agent is tried again", meta: { failures, delayMs } })
    },
  }
}

const slug = (value: string): string => value.toLowerCase().replace(/[^a-z0-9]+/gu, "-").replace(/^-+|-+$/gu, "")

export function ownerRouteDedupeKey(key: string, text: string, prefix: string): string {
  const [kind, ...rest] = key.split(":")
  const tail = rest.join(":")
  let condition: string
  if (kind === "external-event") {
    // The generation counts re-fires of one event; the condition is its source and id.
    let identity: unknown
    try { identity = JSON.parse(tail) } catch { identity = null }
    condition = Array.isArray(identity) && identity.length >= 2 ? `${identity[0]}-${identity[1]}` : key
  } else if (kind === "proactive") {
    // A proactive key is a fresh UUID each time, so the same words name the same condition.
    condition = `proactive-${createHash("sha256").update(text).digest("hex").slice(0, 12)}`
  } else if (kind === "approval" || kind === "owner-card") {
    // The peer must never learn an approval or admission id (security review H2), so the id is hashed. The same id
    // still gives the same key, so a re-fire updates the peer's item.
    const [id = "", ...phase] = tail.split(":")
    condition = [kind, createHash("sha256").update(id).digest("hex").slice(0, 16), ...phase].join("-")
  } else {
    condition = kind === "owner-notice" ? tail : key
  }
  return `${prefix}-${slug(condition)}`.slice(0, 120)
}

export function ownerRouteItem(key: string, text: string, critical: boolean, prefix: string): OwnerRouteItem {
  return { key, text, critical, dedupeKey: ownerRouteDedupeKey(key, text, prefix) }
}

export function formatOwnerRouteMessage(item: OwnerRouteItem, words: OwnerRouteWords): string {
  const firstLine = item.text.trim().split("\n")[0]!.trim()
  const ask = firstLine.length > 200 ? `${firstLine.slice(0, 199)}…` : firstLine
  const why = item.why ?? words.why
  return [
    `from: ${words.from}`,
    ...(item.critical ? ["critical: yes"] : []),
    `ask: ${ask}`,
    ...(why ? [`why only ${words.owner}: ${why}`] : []),
    `steps: ${item.text}`,
    "deadline: none",
    `dedupe key: ${item.dedupeKey}`,
  ].join("\n")
}

const reason = (error: unknown): string => error instanceof Error ? error.message : String(error)

export function createA2AOwnerRoute(options: {
  cardUrl: string
  /** The peer's DID, pinned: a card at that address under another key is refused. */
  did: string
  words: OwnerRouteWords
  loadIdentity: () => Promise<DidKeyIdentity>
  fetchCard?: typeof fetchA2AAgentCard
  send?: typeof deliverSealedA2AChat
  sendRequest?: typeof sendSealedApprovalRequest
  /** Tests: how long one send may take. */
  timeoutMs?: number
}): OwnerRoute {
  const fetchCard = options.fetchCard ?? fetchA2AAgentCard
  const send = options.send ?? deliverSealedA2AChat
  const sendRequest = options.sendRequest ?? sendSealedApprovalRequest
  /** null when the card at the address serves the pinned DID; otherwise why not. */
  const pinned = async (signal?: AbortSignal): Promise<string | null> => {
    const served = cardDid(await fetchCard(options.cardUrl, undefined, signal))
    if (served === options.did) return null
    emitNervesEvent({ level: "error", component: "senses", event: "senses.telegram_owner_route_pin_mismatch", message: "the owner route's peer card serves another DID", meta: { cardUrl: options.cardUrl, served: served ?? null, pinned: options.did } })
    return `the card at ${options.cardUrl} serves ${served}, not the pinned ${options.did}`
  }
  const probe = async (): Promise<OwnerRouteOutcome> => {
    try {
      const detail = await pinned(AbortSignal.timeout(options.timeoutMs ?? OWNER_ROUTE_SEND_TIMEOUT_MS))
      return detail ? { status: "unreachable", detail } : { status: "delivered" }
    } catch (error) {
      return { status: "unreachable", detail: `A2A to ${options.cardUrl}: ${reason(error)}` }
    }
  }
  const route = async (item: OwnerRouteItem): Promise<OwnerRouteOutcome> => {
    // One deadline covers the card check and the send, so a peer that hangs can't hold the card.
    const signal = AbortSignal.timeout(options.timeoutMs ?? OWNER_ROUTE_SEND_TIMEOUT_MS)
    try {
      const detail = await pinned(signal)
      if (detail) return { status: "unreachable", detail }
      if (item.approvalRequest) {
        await sendRequest({ cardUrl: options.cardUrl, peerDid: options.did, payload: item.approvalRequest, identity: await options.loadIdentity(), signal })
      } else {
        await send({ cardUrl: options.cardUrl, text: formatOwnerRouteMessage(item, options.words), identity: await options.loadIdentity(), signal })
      }
      emitNervesEvent({ component: "senses", event: "senses.telegram_owner_route_delivered", message: "sent a self-started message to the owner's primary agent", meta: { critical: item.critical, dedupeKey: item.dedupeKey, relayed: item.approvalRequest !== undefined } })
      return { status: "delivered" }
    } catch (error) {
      emitNervesEvent({ level: "warn", component: "senses", event: "senses.telegram_owner_route_unreachable", message: "the owner's primary agent could not be reached", meta: { critical: item.critical, dedupeKey: item.dedupeKey, error: reason(error) } })
      return { status: "unreachable", detail: reason(error) }
    }
  }
  return Object.assign(route, { probe, words: options.words, peerDid: options.did })
}

/** The owner route `agent.json` names (`senses.telegram.ownerNoticesTo`), signing as this agent's A2A identity; none when unset. */
export function ownerRouteForAgent(agentName: string, agentRoot: string): OwnerRoute | undefined {
  const peer = loadAgentConfig({ agentName, agentRoot }).senses?.telegram.ownerNoticesTo
  emitNervesEvent({ component: "senses", event: "senses.telegram_owner_route_configured", message: "read the Telegram owner route", meta: { agentName, cardUrl: peer?.cardUrl ?? null } })
  if (!peer) return undefined
  return createA2AOwnerRoute({ cardUrl: peer.cardUrl, did: peer.did, words: ownerRouteWords(agentName, peer.name), loadIdentity: () => loadSelfA2AIdentity({ agentName }) })
}
