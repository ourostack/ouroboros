import {
  applyAcceptedRotation,
  parseDidKey,
  pinOnFirstContact,
  evaluateRotation,
  type ApplyRotationResult,
  type DidResolution,
  type PinStore,
  type Sodium,
} from "@ouro.bot/friends/a2a-client"
import { createHash } from "node:crypto"
import { isTrustedLevel, type FriendRecord, type FriendStore, type TrustLevel } from "@ouro.bot/friends"
import { emitNervesEvent } from "../nerves/runtime"
import type { KeyHandoff } from "./key-handoff"

/** A pin store that can name the DID that rotated to a given DID (`FileA2APinStore`). Without it, a record left behind by
 * a rotation is not looked for. */
export interface RotationAwarePinStore extends PinStore {
  predecessorOf?(did: string): string | undefined
}

/** A notice for the agent's owner. A stable `noticeId` lets the delivery channel send it once. */
export interface OwnerNotice {
  noticeId: string
  text: string
}

export interface MakeDidResolutionInput {
  sodium: Sodium
  /** The friend store, so an accepted rotation moves the peer's record (and its trust) to the new DID. */
  store?: FriendStore
  /** The agent's name, used in the fix command an owner notice names. */
  agentName?: string
  /** Tells the owner when a verified rotation leaves the peer's friend record behind. Omitted: only nerves records it. */
  notifyOwner?: (notice: OwnerNotice) => Promise<void>
}

/** friends' `DidResolution` plus the step the receive paths run before they read the sender's trust. */
export interface HarnessDidResolution extends DidResolution {
  /**
   * Settle the sender's DID before its trust is read, so a message is judged against the record it belongs to: apply
   * the signed handoffs that arrive with the first message from a new DID, and finish a rotation whose record did not
   * follow its pins. Returns false when the message must be refused (`resolve_failed`): a presented rotation was
   * rejected, or the record still cannot follow.
   */
  settleSender(args: { did: string; pinStore: PinStore; handoffs?: KeyHandoff[] }): Promise<boolean>
}

type RecordMoveFailure = Extract<ApplyRotationResult, { ok: false }>["reason"]

/** Why a record could not move, in words an owner can read. A reason a later friends adds fails the type check. */
const MOVE_FAILURE_WORDS = {
  rotation_not_accepted: "this agent's saved keys do not show the change cleanly",
  rotation_chain_invalid: "its chain of key changes loops or is too long",
  record_not_found: "its friend record was not found under any of its earlier keys",
  successor_already_linked: "another friend record already holds the new key",
} satisfies Record<RecordMoveFailure, string>

/** At most this many earlier DIDs are followed back from a rotated pin (friends' `MAX_ROTATION_HOPS`). */
const MAX_PREDECESSOR_HOPS = 16

function refused(fromAgentId: string, reason: string, message: string): null {
  emitNervesEvent({ component: "channels", event: "channel.a2a_did_resolve_refused", message, meta: { fromAgentId, reason } })
  return null
}

/**
 * Build the friends `DidResolution` for did:key peers. `resolveAndPin` is the verify-and-pin core the inbound bridge
 * consumes. friends calls it with the SIGNED sender DID as both `fromAgentId` and `did`, so pins are keyed by DID:
 *   unparseable or empty DID, or a retired pin  → refused (null)
 *   pinned                                       → the pinned key (a did:key's key cannot change under the same DID)
 *   not pinned                                   → first contact (TOFU `pinOnFirstContact`)
 * The receive paths call `settleSender` first, so by the time `resolveAndPin` runs a key handoff is already applied.
 */
export function makeDidResolution(input: MakeDidResolutionInput): HarnessDidResolution {
  const { sodium, store } = input
  const toldOwner = new Set<string>()

  /** Tell the owner, once per rotation, that the record could not follow and how to fix it. */
  function tellOwner(oldDid: string, newDid: string, record: FriendRecord, holder: FriendRecord | null, reason: RecordMoveFailure): void {
    const notify = input.notifyOwner
    const key = `${oldDid}>${newDid}`
    if (!notify || toldOwner.has(key)) return
    toldOwner.add(key)
    const agent = input.agentName ?? "<agent>"
    const [cause, command] = holder
      ? [
          `Its new key is already linked to another friend record, ${holder.name} (${holder.id}). If that is the same peer, merge the two records`,
          `ouro friend merge --agent ${agent} --into ${record.id} ${holder.id} --apply`,
        ]
      : [
          `The record could not move because ${MOVE_FAILURE_WORDS[reason]}. Link the record to the new key`,
          `ouro friend link ${agent} --friend ${record.id} --provider a2a-agent --external-id ${newDid}`,
        ]
    // The command sits on its own line with nothing after it, so it can be copied as is.
    const notice: OwnerNotice = {
      noticeId: `a2a-rotation-unmoved:${createHash("sha256").update(key).digest("hex").slice(0, 32)}`,
      text: [
        `${record.name} changed its A2A key to ${newDid}, but its friend record could not move to the new key, so this agent refuses its messages until this is fixed.`,
        `${cause}. Run:`,
        command,
        `${record.name}'s next message then moves the record.`,
      ].join("\n\n"),
    }
    notify(notice).catch((error: unknown) => {
      emitNervesEvent({
        level: "warn",
        component: "channels",
        event: "channel.a2a_rotation_notice_failed",
        message: "could not tell the owner that a rotated peer's record did not move",
        meta: { oldDid, newDid, error: error instanceof Error ? error.message : String(error) },
      })
    })
  }

  /** Move the peer's record along the rotation chain to `newDid`. On failure, warn and tell the owner. */
  async function moveRecord(friends: FriendStore, pinStore: PinStore, oldDid: string, newDid: string, record: FriendRecord): Promise<boolean> {
    const moved = await applyAcceptedRotation({ store: friends, pinStore, oldDid, newDid })
    if (moved.ok) return true
    // The pins moved but the friend record did not follow (another record already holds the new DID, or the chain is
    // broken). Refuse rather than run the message under a record that does not carry the old trust.
    emitNervesEvent({
      level: "warn",
      component: "channels",
      event: "channel.a2a_rotation_record_not_moved",
      message: "A2A key rotation verified but the friend record could not follow; refusing the message",
      meta: { oldDid, newDid, reason: moved.reason },
    })
    tellOwner(oldDid, newDid, record, await friends.findByExternalId("a2a-agent", newDid), moved.reason)
    return false
  }

  /** Judge a signed handoff to an unpinned DID and, when accepted, move the record. */
  async function rotateIn(pinStore: PinStore, handoff: KeyHandoff): Promise<boolean> {
    const { oldDid, newDid } = handoff
    // A rotation is judged at the trust of the peer the OLD DID belongs to: the new DID itself is still unknown.
    const oldRecord = store ? await store.findByExternalId("a2a-agent", oldDid) : null
    const oldTrust: TrustLevel = oldRecord?.trustLevel ?? "stranger"
    // A trusted peer this agent has only ever written to has no pin yet. Its DID is its key, so the record names the key.
    if (!pinStore.get(oldDid) && isTrustedLevel(oldTrust)) pinOnFirstContact({ pinStore, fromAgentId: oldDid, did: oldDid, ed25519Pub: parseDidKey(oldDid)!.ed25519Pub })
    // friends pins every sender, trusted or not, so a message that came without its handoff left a pin that says no more
    // than the DID itself. It must not block the handoff, so the judge does not see it.
    const judged: PinStore = {
      get: (did) => (did === newDid && pinStore.get(did)?.retiredBy === undefined ? undefined : pinStore.get(did)),
      set: (did, pinned) => pinStore.set(did, pinned),
      retire: (did, retiredBy, rotatedAt) => pinStore.retire(did, retiredBy, rotatedAt),
    }
    const decision = evaluateRotation({
      sodium,
      pinStore: judged,
      fromAgentId: oldDid,
      trustOfSource: oldTrust,
      newDid,
      newEd25519Pub: parseDidKey(newDid)!.ed25519Pub,
      rotationProof: handoff.rotationProof,
      successorProof: handoff.successorProof,
      issuedAt: handoff.issuedAt,
    })
    if (decision.decision !== "accepted") {
      emitNervesEvent({
        level: "warn",
        component: "channels",
        event: "channel.a2a_rotation_rejected",
        message: "A2A key rotation rejected",
        /* v8 ignore next -- the new DID has no pin, so evaluateRotation cannot call it unchanged @preserve */
        meta: { oldDid, newDid, trustOfSource: oldTrust, reason: decision.decision === "rejected" ? decision.reason : decision.decision },
      })
      return false
    }
    // Accepted means the old record is family or friend, which was read from `store`, so both are present.
    if (!(await moveRecord(store!, pinStore, oldDid, newDid, oldRecord!))) return false
    emitNervesEvent({
      component: "channels",
      event: "channel.a2a_rotation_accepted",
      message: "A2A signed key rotation accepted",
      meta: { oldDid, newDid, trustOfSource: oldTrust },
    })
    return true
  }

  /**
   * The handoffs that lead to `did` from a DID this agent already knows, oldest first. Empty when they lead from no
   * known DID, so an unknown sender's handoffs change nothing and it stays a first contact.
   */
  async function handoffsFromKnownDid(pinStore: PinStore, did: string, handoffs: KeyHandoff[]): Promise<KeyHandoff[]> {
    const chain: KeyHandoff[] = []
    let current = did
    while (chain.length < MAX_PREDECESSOR_HOPS) {
      const step = handoffs.find((handoff) => handoff.newDid === current)
      if (!step) return []
      chain.unshift(step)
      if (pinStore.get(step.oldDid) || await store?.findByExternalId("a2a-agent", step.oldDid)) return chain
      current = step.oldDid
    }
    return []
  }

  /**
   * A pin that a rotation moved to `did`: if the peer's record still sits at an earlier DID on the chain, the move
   * failed earlier, so retry it. Returns false while the record still cannot follow.
   */
  async function finishMove(pinStore: RotationAwarePinStore, did: string): Promise<boolean> {
    if (!store || typeof pinStore.predecessorOf !== "function") return true
    const chain: string[] = []
    for (let prev = pinStore.predecessorOf(did); prev !== undefined && chain.length < MAX_PREDECESSOR_HOPS; prev = pinStore.predecessorOf(prev)) {
      chain.unshift(prev)
    }
    for (const earlier of chain) {
      const record = await store.findByExternalId("a2a-agent", earlier)
      if (!record) continue
      emitNervesEvent({
        component: "channels",
        event: "channel.a2a_rotation_record_retry",
        message: "a rotated peer's friend record is still at its old DID; retrying the move",
        meta: { oldDid: earlier, newDid: did },
      })
      if (!(await moveRecord(store, pinStore, chain[0]!, did, record))) return false
      emitNervesEvent({
        component: "channels",
        event: "channel.a2a_rotation_record_moved",
        message: "moved a rotated peer's friend record to its new DID",
        meta: { oldDid: earlier, newDid: did },
      })
      return true
    }
    return true
  }

  return {
    async settleSender({ did, pinStore, handoffs = [] }): Promise<boolean> {
      // An unusable DID is refused by `resolveAndPin` itself.
      if (!parseDidKey(did)) return true
      const pinned = pinStore.get(did)
      if (pinned?.retiredBy !== undefined) return true
      if (pinned?.rotatedAt !== undefined) return finishMove(pinStore, did)
      const chain = await handoffsFromKnownDid(pinStore, did, handoffs)
      if (chain.length === 0) return true
      // A sender with its own friend record that is pinned or trusted is already a peer in its own right, perhaps because
      // the owner linked the new key by hand: a handoff must not merge the two, or refuse it.
      const own = await store?.findByExternalId("a2a-agent", did)
      if (own && (pinned || isTrustedLevel(own.trustLevel ?? "stranger"))) return true
      for (const handoff of chain) {
        if (!(await rotateIn(pinStore, handoff))) return false
      }
      return true
    },

    async resolveAndPin(args: {
      fromAgentId: string
      did: string
      pinStore: PinStore
      trustOfSource: TrustLevel
    }): Promise<{ ed25519Pub: Uint8Array } | null> {
      const { fromAgentId, did, pinStore } = args
      if (!did) return refused(fromAgentId, "empty_did", "A2A DID resolve refused (empty DID)")
      const parsed = parseDidKey(did)
      if (!parsed) return refused(fromAgentId, "parse_failed", "A2A DID resolve refused (unparseable did:key)")

      const pinned = pinStore.get(fromAgentId)
      // A retired pin is a tombstone: the old key must never verify again (friends requires hosts to enforce this).
      if (pinned?.retiredBy !== undefined) return refused(fromAgentId, "retired_pin", "A2A DID resolve refused (the DID was rotated away)")
      if (pinned) {
        const decision = evaluateRotation({ sodium, pinStore, fromAgentId, trustOfSource: args.trustOfSource, newDid: did, newEd25519Pub: parsed.ed25519Pub })
        if (decision.decision === "unchanged") return { ed25519Pub: parsed.ed25519Pub }
        // A did:key encodes its key, so a differing pin means the pin was filed under another DID (or edited by hand).
        /* v8 ignore next -- evaluateRotation only returns "accepted" with a proof, and none is passed here @preserve */
        return refused(fromAgentId, decision.decision === "rejected" ? decision.reason : "key_changed", "A2A DID resolve refused (pinned key differs)")
      }

      // First contact (TOFU): accept + pin the (did, key) under fromAgentId.
      pinOnFirstContact({ pinStore, fromAgentId, did, ed25519Pub: parsed.ed25519Pub })
      emitNervesEvent({
        component: "channels",
        event: "channel.a2a_pin_first_contact",
        message: "A2A DID pinned on first contact",
        meta: { fromAgentId, did },
      })
      return { ed25519Pub: parsed.ed25519Pub }
    },
  }
}
