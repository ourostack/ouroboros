import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest"
import { parseDidKey, ready, type Sodium } from "@ouro.bot/friends/a2a-client"
import { FileFriendStore, findFriendByDid, upsertAgentPeer } from "@ouro.bot/friends"
import { createTmpBundle, type TmpBundleHandle } from "../test-helpers/tmpdir-bundle"

/** The vault, the bundle and the machine id are all throwaway; the keys, the seals and the receive path are real. */
const memory = new Map<string, { username: string; password: string; notes?: string }>()
let failStore = false
let tmp: TmpBundleHandle
vi.mock("../../repertoire/credential-access", () => ({
  getCredentialStore: () => ({
    getRawSecret: async (name: string) => {
      const item = memory.get(name)
      if (!item) throw new Error(`no credential found for domain "${name}"`)
      return item.password
    },
    store: async (name: string, item: { username: string; password: string }) => {
      if (failStore) throw new Error("vault is locked")
      memory.set(name, item)
    },
    retrieve: async (name: string) => memory.get(name) ?? null,
    delete: async (name: string) => { memory.delete(name) },
    list: async () => [...memory.keys()],
  }),
  resetCredentialStore: () => {},
}))
vi.mock("../../heart/machine-identity", () => ({ loadOrCreateMachineIdentity: () => ({ machineId: "machine_test", createdAt: "now" }) }))
vi.mock("../../heart/identity", async (original) => ({ ...await original<typeof import("../../heart/identity")>(), getAgentRoot: () => tmp.agentRoot }))

let sodium: Sodium
beforeAll(async () => { sodium = await ready() })
beforeEach(() => { memory.clear(); failStore = false; tmp = createTmpBundle({ agentName: `change-key-${Math.random().toString(36).slice(2, 8)}` }) })
afterEach(() => { tmp.cleanup() })

describe("an agent that changes its own A2A key", () => {
  it("is followed by a peer that missed two changes, at the trust it had", async () => {
    const { changeSelfA2AKey, loadSelfA2AIdentity, readPublishedA2ADid } = await import("../../a2a/identity")
    const { sealChatMessage } = await import("../../a2a/sealed-chat")
    const { receiveInboundShare } = await import("../../a2a/inbound-share")
    const { makeDidResolution } = await import("../../a2a/did-resolution")
    const { FileA2APinStore } = await import("../../a2a/pin-store")
    const { FileA2ASeenLedger } = await import("../../a2a/seen-ledger")
    const { delegationStoresFor } = await import("../../a2a/delegation-stores")
    const agentName = tmp.agentName
    const first = await loadSelfA2AIdentity({ agentName, sodium })
    expect(first.handoffs).toBeUndefined()

    const peerBundle = createTmpBundle({ agentName: "change-key-peer" })
    try {
      const store = new FileFriendStore(`${peerBundle.agentRoot}/friends`)
      await upsertAgentPeer(store, { name: "Changer", agentId: first.did, trustLevel: "family", a2a: { did: first.did, agentId: first.did, endpointUrl: "https://changer.example/a2a" } })

      const one = await changeSelfA2AKey({ agentName, sodium })
      const two = await changeSelfA2AKey({ agentName })
      expect(one).toEqual({ oldDid: first.did, newDid: two.oldDid })
      const now = await loadSelfA2AIdentity({ agentName, sodium })
      expect(now.did).toBe(two.newDid)
      expect(readPublishedA2ADid(tmp.agentRoot)).toBe(two.newDid)
      expect(now.handoffs?.map((handoff) => [handoff.oldDid, handoff.newDid])).toEqual([[first.did, two.oldDid], [two.oldDid, two.newDid]])

      const { didKeyIdentityFromEd25519 } = await import("@ouro.bot/friends/a2a-client")
      const pair = sodium.crypto_sign_keypair()
      const peer = didKeyIdentityFromEd25519({ sodium, ed25519Pub: pair.publicKey, ed25519Priv: pair.privateKey })
      const message = sealChatMessage({ sodium, from: now, recipientDid: peer.did, recipientEd25519Pub: parseDidKey(peer.did)!.ed25519Pub, text: "hello from my new key" })
      // A relay carries this in the open, so it must not name either of the sender's keys.
      expect(JSON.stringify(message)).not.toContain(first.did)
      expect(JSON.stringify(message)).not.toContain(now.did)
      const received = await receiveInboundShare(message, {
        sodium, store, missionStore: delegationStoresFor(peerBundle.agentRoot).missionStore,
        pinStore: new FileA2APinStore(peerBundle.agentRoot), seen: new FileA2ASeenLedger(peerBundle.agentRoot),
        didResolution: makeDidResolution({ sodium, store }), identity: { ...peer, seed: "x" },
      })
      expect(received).toMatchObject({ outcome: "completed", verifiedDid: now.did, trust: "family" })
      expect((await findFriendByDid(store, now.did))?.name).toBe("Changer")
    } finally { peerBundle.cleanup() }
  })

  it("keeps its old key when the new one can't be stored, and can try again", async () => {
    const { changeSelfA2AKey, loadSelfA2AIdentity, publishOwnA2ADid, readPublishedA2ADid } = await import("../../a2a/identity")
    const agentName = tmp.agentName
    const before = await loadSelfA2AIdentity({ agentName, sodium })
    publishOwnA2ADid(tmp.agentRoot, before.did)
    failStore = true
    await expect(changeSelfA2AKey({ agentName, sodium })).rejects.toThrow("vault is locked")
    expect((await loadSelfA2AIdentity({ agentName, sodium })).did).toBe(before.did)
    expect(readPublishedA2ADid(tmp.agentRoot)).toBe(before.did)
    failStore = false
    expect((await changeSelfA2AKey({ agentName, sodium })).oldDid).toBe(before.did)
  })
})
