import { createServer } from "node:http"
import type { AddressInfo } from "node:net"
import { afterEach, beforeAll, describe, expect, it } from "vitest"
import { ready, didKeyIdentityFromEd25519, type DidKeyIdentity, type Sodium } from "@ouro.bot/friends/a2a-client"
import { FileFriendStore, upsertAgentPeer, type FriendRecord, type TrustLevel } from "@ouro.bot/friends"
import { createTmpBundle, type TmpBundleHandle } from "../test-helpers/tmpdir-bundle"
import { startFakeRelay, type FakeRelay } from "../test-helpers/fake-relay"
import { startA2AServer, type A2AServerHandle } from "../../a2a/server"
import { pushOutboxes } from "../../a2a/outbox-push"
import { FileOutboxStore, OUTBOX_MAX_BODY_CHARS } from "../../a2a/outbox-store"
import { writeRelayContact } from "../../a2a/relay-contacts"
import { cacheMachineRuntimeCredentialConfig } from "../../heart/runtime-credentials"
import { a2aPeerSessionId } from "../../a2a/config"
import { loadSession } from "../../mind/context"
import { deliverToAgentPeer } from "../../repertoire/tools-a2a"

let sodium: Sodium
let tmp: TmpBundleHandle | null = null
let server: A2AServerHandle | null = null
let relay: FakeRelay | null = null
beforeAll(async () => { sodium = await ready() })
afterEach(async () => {
  await server?.close(); server = null
  await relay?.close(); relay = null
  tmp?.cleanup(); tmp = null
})

async function registerAtRelay(fake: FakeRelay, did: string): Promise<{ url: string; handle: string; sendCredential: string }> {
  const response = await fetch(`${fake.url}/register`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ handle: "peer-inbox", did, agentCard: {} }) })
  return { url: fake.url, handle: "peer-inbox", sendCredential: (await response.json() as { sendCredential: string }).sendCredential }
}

function identity(seed = sodium.randombytes_buf(32)): DidKeyIdentity & { seed: string } {
  const pair = sodium.crypto_sign_seed_keypair(seed)
  return { ...didKeyIdentityFromEd25519({ sodium, ed25519Pub: pair.publicKey, ed25519Priv: pair.privateKey }), seed: Buffer.from(seed).toString("base64url") }
}

/** A sending agent with its own key and one friend record for the peer. */
async function sender(name: string, peerDid: string, trustLevel: TrustLevel, endpointUrl?: string): Promise<{ self: DidKeyIdentity; peer: FriendRecord; send: (friendId?: string, content?: string) => ReturnType<typeof deliverToAgentPeer> }> {
  tmp = createTmpBundle({ agentName: name })
  const self = identity()
  cacheMachineRuntimeCredentialConfig(name, { a2a: { identity: { ed25519Seed: self.seed } } })
  const peer = await upsertAgentPeer(new FileFriendStore(`${tmp.agentRoot}/friends`), { name: "Slugger", agentId: peerDid, trustLevel, a2a: { did: peerDid, agentId: peerDid, ...(endpointUrl ? { endpointUrl } : {}) } })
  const agentRoot = tmp.agentRoot
  return { self, peer, send: (friendId = peer.id, content = "should Ari read the saga?") => deliverToAgentPeer({ agentName: name, agentRoot, friendId, content }) }
}

/** An address nothing listens on any more, so a connection is refused. (A low port such as 1 won't do: fetch blocks it itself.) */
async function closedOrigin(): Promise<string> {
  const listener = createServer()
  await new Promise<void>((resolve) => listener.listen(0, "127.0.0.1", resolve))
  const { port } = listener.address() as AddressInfo
  await new Promise((resolve) => listener.close(resolve))
  return `http://127.0.0.1:${port}`
}
/** What the chat that receives this peer's answers holds. */
const answeredIn = (did: string): unknown[] | undefined => loadSession(`${tmp!.agentRoot}/state/sessions/${a2aPeerSessionId(did)}/a2a/default.json`)?.messages.map((message) => message.content)
const withCard = (peer: FriendRecord, origin: string): FriendRecord => ({ ...peer, agentMeta: { ...peer.agentMeta!, a2a: { ...peer.agentMeta!.a2a!, cardUrl: `${origin}/.well-known/agent-card.json` } } })

describe("send_message to an agent friend", () => {
  it("reaches the peer now, signed with the sender's key", async () => {
    const recipient = identity()
    const other = createTmpBundle({ agentName: "peer-takes" })
    let heard: { message: string; peerAgentId: string } | undefined
    server = await startA2AServer({ agentName: "peer-takes", agentRoot: other.agentRoot, port: 0, identity: recipient, turnRunner: async (turn) => { heard = turn; return { response: "yes" } } })
    const { self, send } = await sender("sends-now", recipient.did, "family", server.endpointUrl)
    await upsertAgentPeer(new FileFriendStore(`${other.agentRoot}/friends`), { name: "Butler", agentId: self.did, trustLevel: "family", a2a: { did: self.did, agentId: self.did } })
    expect(await send()).toEqual({ status: "delivered_now", detail: `message delivered to Slugger (${recipient.did}) over the direct rung.` })
    expect(heard).toMatchObject({ message: "should Ari read the saga?", peerAgentId: self.did })
    // 2026-12-22: Butler denied a message it had sent, because the chat Slugger's answer reached did not have it.
    expect(answeredIn(recipient.did)).toEqual(["[you sent this via send_message, from outside this chat; an answer to it comes here] should Ari read the saga?"])
    other.cleanup()
  })

  it("says the peer refused it, instead of leaving it in a local queue", async () => {
    const recipient = identity()
    const other = createTmpBundle({ agentName: "peer-refuses" })
    server = await startA2AServer({ agentName: "peer-refuses", agentRoot: other.agentRoot, port: 0, identity: recipient, turnRunner: async () => ({ response: "no" }) })
    const { peer, send } = await sender("is-refused", recipient.did, "family", server.endpointUrl)
    const result = await send()
    expect(result.status).toBe("failed")
    expect(result.detail).toMatch(/^A2A to Slugger at http.* failed: .*untrusted_source/)
    expect(new FileOutboxStore(tmp!.agentRoot).list(peer.id).entries).toEqual([])
    expect(answeredIn(recipient.did)).toBeUndefined()
    other.cleanup()
  })

  it("says it is waiting at the relay when the peer is offline", async () => {
    const recipient = identity()
    relay = await startFakeRelay()
    const { send } = await sender("goes-to-relay", recipient.did, "family", "http://127.0.0.1:1/a2a")
    writeRelayContact(tmp!.agentRoot, { did: recipient.did, fetchedAt: new Date().toISOString(), contact: await registerAtRelay(relay, recipient.did) })
    const result = await send()
    expect(result.status).toBe("forwarded")
    expect(result.detail).toContain("queued at Slugger's relay")
  })

  it("keeps a message for a peer that is down, and delivers it once the peer is back", async () => {
    const recipient = identity()
    const down = await closedOrigin()
    const { self, peer, send } = await sender("retries", recipient.did, "family", `${down}/a2a`)
    const friends = new FileFriendStore(`${tmp!.agentRoot}/friends`)
    await friends.put(peer.id, withCard(peer, down))
    const result = await send()
    expect(result.status).toBe("forwarded")
    expect(result.detail).toContain(`A2A to Slugger at ${down}/a2a failed: `)
    expect(result.detail).toContain("sent again every 30 seconds until Slugger takes it")
    expect(answeredIn(recipient.did)).toEqual(["[you sent this via send_message, from outside this chat; an answer to it comes here] should Ari read the saga?"])
    const taken: string[] = []
    expect(await pushOutboxes({ agentRoot: tmp!.agentRoot, store: friends, identity: self, deliver: async ({ text }) => { taken.push(text); return { taskId: "t" } } })).toEqual({ pushed: 1, failed: 0 })
    expect(taken).toEqual(["should Ari read the saga?"])
  })

  it("names the peer and the error when it has only a relay entry and no direct address", async () => {
    const { peer, send } = await sender("relay-entry-only", identity().did, "family")
    await new FileFriendStore(`${tmp!.agentRoot}/friends`).put(peer.id, { ...peer, agentMeta: { ...peer.agentMeta!, a2a: { ...peer.agentMeta!.a2a!, relay: { url: "https://relay.example", handle: "peer" } } } })
    const result = await send()
    expect(result.status).toBe("failed")
    expect(result.detail).toMatch(/^A2A to Slugger failed: /)
  })

  it("fails a message too long to be saved whole", async () => {
    const down = await closedOrigin()
    const { peer, send } = await sender("too-long", identity().did, "family", `${down}/a2a`)
    await new FileFriendStore(`${tmp!.agentRoot}/friends`).put(peer.id, withCard(peer, down))
    expect((await send(peer.id, "x".repeat(OUTBOX_MAX_BODY_CHARS + 1))).status).toBe("failed")
  })

  it("sends nothing to a peer below friend trust", async () => {
    const { send } = await sender("low-trust", identity().did, "acquaintance", "https://peer.example/a2a")
    expect(await send()).toEqual({ status: "blocked", detail: "Slugger is below friend trust, so nothing was sent" })
  })

  it("leaves a friend it has no address for, and an unknown one, to the local queue", async () => {
    const { send } = await sender("client-only", identity().did, "family")
    expect(await send()).toEqual({ status: "unavailable", detail: "" })
    expect((await send("nobody")).status).toBe("unavailable")
  })
})
