import * as fs from "node:fs"
import * as path from "node:path"
import { parseDidKey, signFullSuccessor, type DidKeyIdentity, type Sodium } from "@ouro.bot/friends/a2a-client"
import { writeJsonAtomicSync } from "../heart/atomic-file"
import { emitNervesEvent } from "../nerves/runtime"

/**
 * A signed key handoff: the peer's OLD key names its new DID and key (`rotationProof`), and the NEW key consents to
 * succeed the old DID (`successorProof`), both over the same `issuedAt`. friends verifies both signatures and that
 * `issuedAt` is newer than the old pin's last rotation.
 */
export interface KeyHandoff {
  oldDid: string
  newDid: string
  rotationProof: string
  successorProof: string
  issuedAt: string
}

/**
 * The field of a sealed envelope that carries the sender's handoffs, so a peer that missed one key change can follow
 * several. They travel inside the seal: a relay must not learn who is writing.
 */
const KEY_HANDOFFS_FIELD = "keyHandoffs"

/** Where an agent keeps the handoffs between its own keys: in its bundle, beside its published DID. They hold no secret. */
const OWN_KEY_HANDOFFS_FILE = path.join("a2a", "key-handoffs.json")

/** An identity that has replaced an earlier key brings the handoffs that prove it. */
export type WithKeyHandoffs<T extends DidKeyIdentity = DidKeyIdentity> = T & { handoffs?: KeyHandoff[] }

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

/** Add the sender's handoffs, if it has any, to an envelope that is about to be signed and sealed. */
export function withKeyHandoffs(envelope: Record<string, unknown>, from: WithKeyHandoffs): Record<string, unknown> {
  return from.handoffs ? { ...envelope, [KEY_HANDOFFS_FIELD]: from.handoffs } : envelope
}

/** The agent's own handoffs, oldest first. */
export function readOwnKeyHandoffs(agentRoot: string): KeyHandoff[] {
  const file = path.join(agentRoot, OWN_KEY_HANDOFFS_FILE)
  return fs.existsSync(file) ? readKeyHandoffs(JSON.parse(fs.readFileSync(file, "utf8")) as Record<string, unknown>) : []
}

/** Keep one more of the agent's own handoffs. */
export function addOwnKeyHandoff(agentRoot: string, handoff: KeyHandoff): void {
  const file = path.join(agentRoot, OWN_KEY_HANDOFFS_FILE)
  fs.mkdirSync(path.dirname(file), { recursive: true })
  writeJsonAtomicSync(file, { [KEY_HANDOFFS_FIELD]: [...readOwnKeyHandoffs(agentRoot), handoff] })
}

/** The well-formed handoffs an envelope carries. Nothing is trusted here: each is verified before it moves anything. */
export function readKeyHandoffs(envelope: Record<string, unknown>): KeyHandoff[] {
  const carried = envelope[KEY_HANDOFFS_FIELD]
  return Array.isArray(carried) ? carried.filter(isKeyHandoff) : []
}
