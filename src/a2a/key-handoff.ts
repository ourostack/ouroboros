import { parseDidKey, signFullSuccessor, type DidKeyIdentity, type Sodium } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../nerves/runtime"

/**
 * A signed key handoff: the peer's OLD key names its new DID and key (`rotationProof`), and the NEW key consents to
 * succeed the old DID (`successorProof`), both over the same `issuedAt`. friends verifies both signatures and that
 * `issuedAt` is newer than the old pin's last rotation. It proves itself, so it can travel in the open beside a message.
 */
export interface KeyHandoff {
  oldDid: string
  newDid: string
  rotationProof: string
  successorProof: string
  issuedAt: string
}

/** The message metadata field that carries the sender's handoffs, so a peer that missed one key change can follow several. */
export const KEY_HANDOFFS_METADATA = "keyHandoffs"

/** Sign the handoff from one of an agent's own keys to its next one. */
export function signKeyHandoff(input: { sodium: Sodium; from: DidKeyIdentity; to: DidKeyIdentity; issuedAt: string }): KeyHandoff {
  const { sodium, from, to, issuedAt } = input
  const proofs = signFullSuccessor({ sodium, oldDid: from.did, oldEd25519Priv: from.ed25519Priv, newDid: to.did, newEd25519Pub: to.ed25519Pub, newEd25519Priv: to.ed25519Priv, issuedAt })
  emitNervesEvent({ component: "channels", event: "channel.a2a_key_handoff_signed", message: "signed an A2A key handoff", meta: { oldDid: from.did, newDid: to.did, issuedAt } })
  return { oldDid: from.did, newDid: to.did, rotationProof: proofs.rotationProof, successorProof: proofs.successorProof, issuedAt }
}

function isKeyHandoff(value: unknown): value is KeyHandoff {
  const handoff = value as Partial<KeyHandoff> | null
  return typeof handoff === "object" && handoff !== null
    && [handoff.rotationProof, handoff.successorProof, handoff.issuedAt].every((field) => typeof field === "string")
    && [handoff.oldDid, handoff.newDid].every((did) => typeof did === "string" && parseDidKey(did) !== null)
}

/** The well-formed handoffs a message carries. Nothing is trusted here: each is verified before it moves anything. */
export function readKeyHandoffs(metadata: Record<string, unknown> | undefined): KeyHandoff[] {
  const carried = metadata?.[KEY_HANDOFFS_METADATA]
  return Array.isArray(carried) ? carried.filter(isKeyHandoff) : []
}
