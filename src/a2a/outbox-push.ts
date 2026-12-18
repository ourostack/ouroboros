import * as fs from "node:fs"
import { isTrustedLevel, type FriendRecord, type FriendStore } from "@ouro.bot/friends"
import type { DidKeyIdentity } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../nerves/runtime"
import { deliverSealedA2AChat } from "./client"
import { FileOutboxStore, outboxRoot } from "./outbox-store"

/**
 * A peer that serves its own A2A card has a server, so it is not left to pull its outbox: each entry is pushed to it as
 * a sealed chat message, oldest first, and acked once the peer has taken it. A peer that fails keeps its entries, in
 * order, for the next pass. A peer with no card (a client such as a CLI) still pulls with `outbox/list`.
 */
export interface PushTarget {
  cardUrl: string
  did: string
}

/** Where a friend's outbox is pushed: an active agent at friend or family trust with a card URL and a pinned DID. */
export function pushTarget(friend: FriendRecord | null | undefined): PushTarget | null {
  const a2a = friend?.agentMeta?.a2a
  if (!friend || friend.kind !== "agent" || friend.admissionState === "revoked" || !isTrustedLevel(friend.trustLevel)) return null
  return a2a?.cardUrl && a2a.did ? { cardUrl: a2a.cardUrl, did: a2a.did } : null
}

export async function pushOutboxes(input: {
  agentRoot: string
  store: FriendStore
  identity: DidKeyIdentity
  deliver?: typeof deliverSealedA2AChat
}): Promise<{ pushed: number; failed: number }> {
  const deliver = input.deliver ?? deliverSealedA2AChat
  const outbox = new FileOutboxStore(input.agentRoot)
  let names: string[]
  try {
    names = fs.readdirSync(outboxRoot(input.agentRoot)).filter((name) => !name.startsWith("."))
  } catch {
    return { pushed: 0, failed: 0 }
  }
  let pushed = 0
  let failed = 0
  for (const friendId of names) {
    let target: PushTarget | null = null
    try {
      target = pushTarget(await input.store.get(friendId))
      if (!target) continue
      for (let listing = outbox.list(friendId); listing.entries.length > 0; listing = outbox.list(friendId)) {
        for (const entry of listing.entries) {
          const conversationId = typeof entry.meta?.conversationId === "string" ? entry.meta.conversationId : undefined
          await deliver({ cardUrl: target.cardUrl, expectedDid: target.did, text: entry.body, identity: input.identity, ...(conversationId ? { conversationId } : {}), signal: AbortSignal.timeout(30_000) })
          outbox.ack(friendId, [entry.id])
          pushed += 1
        }
      }
    } catch (error) {
      failed += 1
      emitNervesEvent({ level: "warn", component: "senses", event: "senses.a2a_outbox_push_error", message: "could not push a peer's outbox; its entries wait for the next pass", meta: { friendId, cardUrl: target?.cardUrl ?? null, error: error instanceof Error ? error.message : /* v8 ignore next -- fetch and the sealing path only throw Error instances @preserve */ String(error) } })
    }
  }
  if (pushed > 0) emitNervesEvent({ component: "senses", event: "senses.a2a_outbox_pushed", message: "pushed outbox entries to peers that serve a card", meta: { pushed, failed } })
  return { pushed, failed }
}
