// A peer that serves its own A2A card (a v2 sense, another v1 server) hears what this agent has for it as messages of
// its own: its outbox is pushed to it and acked, and a reply to a message it did not wait on comes back the same way.
import * as fs from "node:fs"
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest"
import { didKeyIdentityFromEd25519, ready, type Sodium } from "@ouro.bot/friends/a2a-client"
import { FileFriendStore, upsertAgentPeer, type FriendRecord } from "@ouro.bot/friends"
import { createTmpBundle, type TmpBundleHandle } from "../test-helpers/tmpdir-bundle"
import { startA2AServer, type A2ATurnRunner } from "../../a2a/server"
import { deliverSealedA2AChat } from "../../a2a/client"
import { sealChatMessage } from "../../a2a/sealed-chat"
import { FileOutboxStore, outboxRoot } from "../../a2a/outbox-store"
import { pushOutboxes, pushTarget } from "../../a2a/outbox-push"
import type { A2AIdentity } from "../../a2a/identity"

// The server also pushes on a timer, which would hide a reply it didn't push at once.
vi.mock("../../a2a/outbox-store", async (importOriginal) => ({ ...await importOriginal<object>(), OUTBOX_PUSH_INTERVAL_MS: 600_000 }))

let sodium: Sodium
const bundles: TmpBundleHandle[] = []
const closers: Array<() => Promise<void>> = []

beforeAll(async () => { sodium = await ready() })
afterEach(async () => {
  for (const close of closers.splice(0).reverse()) await close()
  for (const handle of bundles.splice(0)) handle.cleanup()
})

function mintIdentity(): A2AIdentity {
  const kp = sodium.crypto_sign_keypair()
  return { ...didKeyIdentityFromEd25519({ sodium, ed25519Pub: kp.publicKey, ed25519Priv: kp.privateKey }), seed: Buffer.from(sodium.randombytes_buf(32)).toString("base64url") }
}

/** One agent with a real server, its own identity, and a friend store to add peers to. */
async function agent(name: string, turnRunner: A2ATurnRunner) {
  const tmp = createTmpBundle({ agentName: `${name}-${Date.now()}-${Math.random().toString(36).slice(2, 8)}` })
  bundles.push(tmp)
  const identity = mintIdentity()
  const server = await startA2AServer({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, identity, turnRunner })
  closers.push(() => server.close())
  const cardUrl = new URL("/.well-known/agent-card.json", server.url).toString()
  const store = new FileFriendStore(`${tmp.agentRoot}/friends`)
  const befriend = async (peer: { identity: A2AIdentity; cardUrl?: string }, overrides: Partial<FriendRecord> = {}): Promise<FriendRecord> => {
    const record = await upsertAgentPeer(store, { name: "Peer", agentId: peer.identity.did, trustLevel: "family", a2a: { did: peer.identity.did, agentId: peer.identity.did, ...(peer.cardUrl ? { cardUrl: peer.cardUrl } : {}) } })
    const updated = { ...record, admissionState: "active" as const, ...overrides }
    await store.put(record.id, updated)
    return updated
  }
  return { tmp, identity, server, cardUrl, store, befriend }
}

describe("pushing a peer's outbox", () => {
  it("replies to a message its sender did not wait on as a message of its own, in the sender's conversation", async () => {
    const heard: Array<{ message: string; sessionKey: string }> = []
    const peer = await agent("peer", async (input) => { heard.push({ message: input.message, sessionKey: input.sessionKey }); return { response: "" } })
    const butler = await agent("butler", async (input) => ({ response: `pong: ${input.message}` }))
    await butler.befriend({ identity: peer.identity, cardUrl: peer.cardUrl })
    await peer.befriend({ identity: butler.identity, cardUrl: butler.cardUrl })

    await deliverSealedA2AChat({ cardUrl: butler.cardUrl, expectedDid: butler.identity.did, text: "ping", conversationId: "thread-7", identity: peer.identity, sodium })

    // The peer's own server runs a turn on the Butler's reply, in the thread it started.
    await vi.waitFor(() => expect(heard).toEqual([{ message: "pong: ping", sessionKey: "thread-7" }]))
    // The peer starts that turn before it tells the Butler it took the reply, and the Butler acks only once told, so
    // hearing the reply is no sign the Butler's outbox is empty yet: wait for the ack itself.
    await vi.waitFor(() => expect(fs.readdirSync(outboxRoot(butler.tmp.agentRoot)).flatMap((dir) => dir.startsWith(".") ? [] : fs.readdirSync(`${outboxRoot(butler.tmp.agentRoot)}/${dir}`))).toEqual([]))
    // The peer's empty answer is not pushed back, so two agents don't answer each other forever.
    await new Promise((resolve) => setTimeout(resolve, 200))
    expect(heard).toHaveLength(1)
  })

  it("answers a v2 sense's message, which names no conversation and does not wait, in the default conversation", async () => {
    const heard: Array<{ message: string; sessionKey: string }> = []
    const peer = await agent("peer", async (input) => { heard.push({ message: input.message, sessionKey: input.sessionKey }); return { response: "" } })
    const butler = await agent("butler", async () => ({ response: "on it" }))
    await butler.befriend({ identity: peer.identity, cardUrl: peer.cardUrl })
    await peer.befriend({ identity: butler.identity, cardUrl: butler.cardUrl })
    // The request a v2 sense sends: a sealed message with no conversation id, no message id and no context id.
    const sealed = sealChatMessage({ sodium, from: peer.identity, recipientDid: butler.identity.did, recipientEd25519Pub: butler.identity.ed25519Pub, text: "can you hear me?" })
    const response = await fetch(butler.server.endpointUrl, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({
      jsonrpc: "2.0", id: "v2-1", method: "message/send",
      params: { message: { kind: "message", role: "ROLE_AGENT", parts: sealed.parts }, configuration: { returnImmediately: true, blocking: false } },
    }) })
    expect(((await response.json()) as { result: { status: { state: string } } }).result.status.state).toBe("working")
    await vi.waitFor(() => expect(heard).toEqual([{ message: "on it", sessionKey: "default" }]))
  })

  it("leaves a peer's outbox alone, and keeps going, when its friend record can't be read", async () => {
    const tmp = createTmpBundle({ agentName: `unreadable-${Date.now()}` })
    bundles.push(tmp)
    new FileOutboxStore(tmp.agentRoot).append("someone", { kind: "failure_report", body: "x" })
    const store = { get: async () => { throw new Error("disk gone") } } as unknown as FileFriendStore
    expect(await pushOutboxes({ agentRoot: tmp.agentRoot, store, identity: mintIdentity() })).toEqual({ pushed: 0, failed: 1 })
  })

  it("pushes queued entries oldest first, acks each one taken, and keeps the rest in order when the peer fails", async () => {
    const tmp = createTmpBundle({ agentName: `push-${Date.now()}` })
    bundles.push(tmp)
    const store = new FileFriendStore(`${tmp.agentRoot}/friends`)
    const peerIdentity = mintIdentity()
    const record = await upsertAgentPeer(store, { name: "Slugger", agentId: peerIdentity.did, trustLevel: "family", a2a: { did: peerIdentity.did, agentId: peerIdentity.did, cardUrl: "https://slugger.example/.well-known/agent-card.json" } })
    await store.put(record.id, { ...record, admissionState: "active" })
    const client = await upsertAgentPeer(store, { name: "CLI", agentId: "did:key:z6MkClient", trustLevel: "family", a2a: { did: "did:key:z6MkClient", agentId: "did:key:z6MkClient" } })
    const outbox = new FileOutboxStore(tmp.agentRoot)
    outbox.append(record.id, { kind: "failure_report", body: "report one" }, 1)
    outbox.append(record.id, { kind: "reply", body: "report two", meta: { conversationId: "c-2" } }, 2)
    outbox.append(record.id, { kind: "failure_report", body: "report three" }, 3)
    outbox.append(client.id, { kind: "failure_report", body: "for a client that pulls" }, 4)

    const sent: Array<{ text: string; conversationId?: string; expectedDid?: string; cardUrl: string }> = []
    let failAt = 2
    const deliver = (async (input: { text: string; conversationId?: string; expectedDid?: string; cardUrl: string }) => {
      if (sent.length === failAt) throw new Error("peer is down")
      sent.push({ text: input.text, cardUrl: input.cardUrl, expectedDid: input.expectedDid, ...(input.conversationId ? { conversationId: input.conversationId } : {}) })
      return { taskId: "t" }
    }) as unknown as typeof deliverSealedA2AChat
    const identity = mintIdentity()

    expect(await pushOutboxes({ agentRoot: tmp.agentRoot, store, identity, deliver })).toEqual({ pushed: 2, failed: 1 })
    expect(sent).toEqual([
      { text: "report one", cardUrl: "https://slugger.example/.well-known/agent-card.json", expectedDid: peerIdentity.did },
      { text: "report two", cardUrl: "https://slugger.example/.well-known/agent-card.json", expectedDid: peerIdentity.did, conversationId: "c-2" },
    ])
    expect(outbox.list(record.id).entries.map((entry) => entry.body)).toEqual(["report three"])

    failAt = -1
    expect(await pushOutboxes({ agentRoot: tmp.agentRoot, store, identity, deliver })).toEqual({ pushed: 1, failed: 0 })
    expect(outbox.list(record.id).entries).toEqual([])
    // A peer with no card still pulls its own outbox.
    expect(outbox.list(client.id).entries.map((entry) => entry.body)).toEqual(["for a client that pulls"])
  })

  it("does nothing when there is no outbox yet", async () => {
    const tmp = createTmpBundle({ agentName: `empty-${Date.now()}` })
    bundles.push(tmp)
    expect(await pushOutboxes({ agentRoot: tmp.agentRoot, store: new FileFriendStore(`${tmp.agentRoot}/friends`), identity: mintIdentity() })).toEqual({ pushed: 0, failed: 0 })
  })

  it("pushes only to an active agent at friend or family trust with a card and a pinned DID", () => {
    const base = { kind: "agent", trustLevel: "family", admissionState: "active", agentMeta: { a2a: { did: "did:key:z6MkA", cardUrl: "https://a.example/card" } } } as unknown as FriendRecord
    expect(pushTarget(base)).toEqual({ did: "did:key:z6MkA", cardUrl: "https://a.example/card" })
    expect(pushTarget(null)).toBeNull()
    expect(pushTarget({ ...base, kind: "human" } as FriendRecord)).toBeNull()
    expect(pushTarget({ ...base, admissionState: "revoked" } as FriendRecord)).toBeNull()
    expect(pushTarget({ ...base, trustLevel: "stranger" } as FriendRecord)).toBeNull()
    expect(pushTarget({ ...base, agentMeta: { a2a: { did: "did:key:z6MkA" } } } as unknown as FriendRecord)).toBeNull()
    expect(pushTarget({ ...base, agentMeta: { a2a: { cardUrl: "https://a.example/card" } } } as unknown as FriendRecord)).toBeNull()
  })

  it("refuses to seal to a card that serves another DID than the one pinned", async () => {
    const peer = await agent("peer", async () => ({ response: "" }))
    await expect(deliverSealedA2AChat({ cardUrl: peer.cardUrl, expectedDid: mintIdentity().did, text: "hi", identity: mintIdentity(), sodium }))
      .rejects.toThrow(/serves did:key:.*, not did:key:/)
  })
})

