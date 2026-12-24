import * as path from "node:path"
import { getAgentBundlesRoot } from "../heart/identity"
import { emitNervesEvent } from "../nerves/runtime"
import { FileFriendStore, upsertAgentPeer } from "@ouro.bot/friends"
import type { FriendStore, FriendRecord, TrustLevel } from "@ouro.bot/friends"
import { parseDidKey, verifyCardDidBinding } from "@ouro.bot/friends/a2a-client"
import { cardDid, endpointForCard, fetchA2AAgentCard } from "./client"
import { openV2Peers, type V2Target } from "./v2-peers"

export interface OnboardA2APeerOptions {
  agentName: string
  cardUrl: string
  trustLevel?: TrustLevel
  name?: string
  bundlesRoot?: string
  store?: FriendStore
  fetchImpl?: typeof fetch
  /** Set for an agent on ouro-v2, which also lists whom it can answer in its bundle. */
  v2?: V2Target
}

function storeFor(options: { agentName: string; bundlesRoot?: string; store?: FriendStore }): FriendStore {
  if (options.store) return options.store
  /* v8 ignore next -- default bundle root fallback is owned by identity path tests; CLI and onboarding tests inject explicit roots @preserve */
  return new FileFriendStore(path.join(options.bundlesRoot ?? getAgentBundlesRoot(), `${options.agentName}.ouro`, "friends"))
}

/** The normalized card URL (legacy URL-keyed identity for did-less cards). */
function urlAgentId(cardUrl: string): string {
  const parsed = new URL(cardUrl)
  parsed.hash = ""
  return parsed.toString()
}

export async function onboardA2APeer(options: OnboardA2APeerOptions): Promise<FriendRecord> {
  // HTTP/URL glue stays harness-side: fetch the agent card, resolve its JSON-RPC
  // endpoint, and derive the stable agentId. The record-shaping (mint/update the
  // agent-peer friend) is delegated to @ouro.bot/friends' upsertAgentPeer.
  const card = await fetchA2AAgentCard(options.cardUrl, options.fetchImpl).catch((error: unknown) => {
    const { message, cause } = error as Error & { cause?: { code?: string } }
    throw new Error(`Got no agent card from ${options.cardUrl}: ${cause?.code ?? message}. Nothing was saved.\nNext: check that the other agent is running and that this is its card's address, then run it again.`, { cause: error })
  })
  const store = storeFor(options)
  /* v8 ignore next -- fetchA2AAgentCard validates a usable endpoint or legacy url before returning a card @preserve */
  const endpointUrl = endpointForCard(card) ?? options.cardUrl
  const protocolVersion = card.supportedInterfaces?.find((entry) => entry.url === endpointUrl)?.protocolVersion
    ?? card.protocolVersion
  const name = options.name ?? card.name

  // THE FOOTGUN FIX: a DID-bearing card keys the record on its VERIFIED did:key
  // (so an inbound sealed envelope — keyed on the signed DID — resolves to THIS
  // record, not a stranger). A did-less (legacy) card keeps the URL-keyed identity
  // unchanged (backward compatible). For did:key the binding is self-contained
  // (`card.did === did`, `didDoc: null`); we ALSO require the served did:key to be a
  // well-formed, parseable Ed25519 key (a malformed did:key could never key/verify
  // an inbound envelope, so onboarding it would silently break the resolve later). A
  // card whose DID is unparseable or fails the binding is REFUSED (no record
  // written) — never TOFU-trust a mis-bound or malformed card.
  const did = cardDid(card)
  const v2Peers = options.v2 && openV2Peers(options.v2)
  v2Peers?.check(did, endpointUrl)
  if (did) {
    const parsed = parseDidKey(did)
    const bound = parsed !== null && verifyCardDidBinding({ card: { did, url: options.cardUrl }, did, didDoc: null })
    if (!bound) {
      emitNervesEvent({
        component: "friends",
        event: "friends.a2a_card_binding_rejected",
        message: "refused A2A onboarding: card↔DID binding failed",
        meta: { agentName: options.agentName, cardUrl: options.cardUrl, did, parseable: parsed !== null },
      })
      throw new Error(`A2A card↔DID binding failed for ${did}`)
    }
  }

  // DID-keyed when present (externalId === did, a2a.did === did), else URL-keyed.
  const externalId = did ?? urlAgentId(options.cardUrl)
  const record = await upsertAgentPeer(store, {
    name,
    agentId: externalId,
    ...(options.trustLevel ? { trustLevel: options.trustLevel } : {}),
    a2a: {
      cardUrl: options.cardUrl,
      endpointUrl,
      agentId: externalId,
      protocolVersion,
      ...(did ? { did } : {}),
    },
  })
  v2Peers?.add({ did: did!, name: record.name, url: endpointUrl })

  emitNervesEvent({
    component: "friends",
    event: "friends.a2a_peer_onboarded",
    message: "onboarded A2A peer into friend model",
    meta: { agentName: options.agentName, friendId: record.id, peerName: record.name, trustLevel: record.trustLevel, ...(did ? { did } : {}) },
  })
  return record
}

export interface OnboardA2AClientOptions {
  agentName: string
  did: string
  name: string
  trustLevel?: TrustLevel
  bundlesRoot?: string
  store?: FriendStore
  v2?: V2Target
}

/**
 * Onboard a client that serves no agent card (for example a coding harness with a
 * file-backed identity) by its did:key alone. The record is keyed on the DID, so its
 * signed, sealed messages resolve to this friend; the key must parse, or nothing is written.
 * `canAnswer` is false when the agent is on ouro-v2 and has no way back to it.
 */
export async function onboardA2AClientByDid(options: OnboardA2AClientOptions): Promise<{ record: FriendRecord; canAnswer: boolean }> {
  if (parseDidKey(options.did) === null) throw new Error(`not a valid did:key: ${options.did}`)
  const v2Peers = options.v2 && openV2Peers(options.v2)
  v2Peers?.check(options.did)
  const record = await upsertAgentPeer(storeFor(options), {
    name: options.name,
    agentId: options.did,
    ...(options.trustLevel ? { trustLevel: options.trustLevel } : {}),
    a2a: { did: options.did, agentId: options.did },
  })
  const canAnswer = v2Peers?.add({ did: options.did, name: record.name }) ?? true
  emitNervesEvent({
    component: "friends",
    event: "friends.a2a_client_onboarded",
    message: "onboarded card-less A2A client into friend model",
    meta: { agentName: options.agentName, friendId: record.id, peerName: record.name, trustLevel: record.trustLevel, did: options.did },
  })
  return { record, canAnswer }
}
