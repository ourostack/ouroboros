// An inbound A2A message can ask to be answered once it is taken, so a sender that only delivers a notice never waits
// on (or times out against) the recipient's whole turn. And a message naming a dedupe key it already sent with the same
// ask is answered at intake, with no new session and no model turn.
import * as fs from "node:fs"
import * as path from "node:path"
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest"
import { didKeyIdentityFromEd25519, ready, type DidKeyIdentity, type Sodium } from "@ouro.bot/friends/a2a-client"
import { FileFriendStore, upsertAgentPeer } from "@ouro.bot/friends"
import { createTmpBundle, type TmpBundleHandle } from "../test-helpers/tmpdir-bundle"
import { A2A_TURN_TIMEOUT_MS, startA2AServer, type A2AServerHandle, type A2ATurnRunner } from "../../a2a/server"
import { deliverSealedA2AChat, sendSealedA2AChat } from "../../a2a/client"
import { openChatMessage, sealChatMessage } from "../../a2a/sealed-chat"
import { FileA2ASeenLedger } from "../../a2a/seen-ledger"
import { INTAKE_DEDUPE_RETENTION_MS, openIntakeDedupe } from "../../a2a/intake-dedupe"
import * as inboundJournal from "../../senses/inbound-journal"
import { openInboundJournal } from "../../senses/inbound-journal"
import type { A2AIdentity } from "../../a2a/identity"
import type { A2AJsonRpcResponse, A2AMessage, A2ATask } from "../../a2a/types"

let sodium: Sodium
const bundles: TmpBundleHandle[] = []
const closers: Array<() => Promise<void>> = []

beforeAll(async () => { sodium = await ready() })
afterEach(async () => {
  for (const close of closers.splice(0).reverse()) await close()
  for (const handle of bundles.splice(0)) handle.cleanup()
})

function mintIdentity(): DidKeyIdentity {
  const kp = sodium.crypto_sign_keypair()
  return didKeyIdentityFromEd25519({ sodium, ed25519Pub: kp.publicKey, ed25519Priv: kp.privateKey })
}

const notice = (ask: string, key = "butler-house-sweep-scheduled-2026-12-08"): string =>
  ["from: the Butler", "urgency: batch", `ask: ${ask}`, `steps: ${ask}, in detail`, `dedupe key: ${key}`].join("\n")

/** A gate a turn waits on, so a test can see what happens while the turn is still running. */
function gate() {
  let open!: () => void
  const opened = new Promise<void>((resolve) => { open = resolve })
  return { open, opened }
}

async function agent(turnRunner: A2ATurnRunner, existing?: TmpBundleHandle & { identity: A2AIdentity; client: DidKeyIdentity }) {
  const tmp = existing ?? createTmpBundle({ agentName: `ack-${Date.now()}-${Math.random().toString(36).slice(2, 10)}` })
  if (!existing) bundles.push(tmp)
  const identity = existing?.identity ?? { ...mintIdentity(), seed: Buffer.from(sodium.randombytes_buf(32)).toString("base64url") }
  const client = existing?.client ?? mintIdentity()
  if (!existing) {
    const store = new FileFriendStore(`${tmp.agentRoot}/friends`)
    const record = await upsertAgentPeer(store, { name: "Butler", agentId: client.did, trustLevel: "family", a2a: { did: client.did, agentId: client.did, endpointUrl: "https://butler.example/a2a" } })
    await store.put(record.id, { ...record, admissionState: "active" })
  }
  const server = await startA2AServer({ agentName: tmp.agentName, agentRoot: tmp.agentRoot, port: 0, identity, turnRunner })
  let closed = false
  const close = async () => { if (!closed) { closed = true; await server.close() } }
  closers.push(close)
  const cardUrl = new URL("/.well-known/agent-card.json", server.url).toString()
  return { tmp: { ...tmp, identity, client }, server, client, cardUrl, close }
}

async function postRpc(server: A2AServerHandle, method: string, params: unknown): Promise<A2AJsonRpcResponse> {
  const response = await fetch(server.endpointUrl, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ jsonrpc: "2.0", id: "rpc-1", method, params }) })
  return await response.json() as A2AJsonRpcResponse
}

const taskOf = (response: A2AJsonRpcResponse): A2ATask => {
  if ("error" in response) throw new Error(response.error.message)
  return response.result as A2ATask
}
const tokenOf = (task: A2ATask): string => (task.metadata?.a2a as { accessToken: string }).accessToken
/** A sealed chat message from `client` as SendMessage params. */
const sealedParams = (client: DidKeyIdentity, to: A2AIdentity, text: string, configuration?: Record<string, unknown>) => {
  const sealed = sealChatMessage({ sodium, from: client, recipientDid: to.did, recipientEd25519Pub: to.ed25519Pub, text })
  return { message: { role: "ROLE_USER", messageId: `m-${Math.random()}`, parts: sealed.parts }, ...(configuration ? { configuration } : {}) }
}
const plain = (text: string, configuration?: Record<string, unknown>) => ({ message: { role: "ROLE_USER", messageId: `m-${Math.random()}`, parts: [{ text }] }, ...(configuration ? { configuration } : {}) })

describe("waiting for an A2A answer", () => {
  it("allows a silent older peer both the queue and turn windows at the HTTP layer", async () => {
    const { client, cardUrl } = await agent(async () => ({ response: "answer" }))
    await (await fetch(cardUrl)).text()
    const held = globalThis as unknown as Record<symbol, { dispatch: (options: { method: string; headersTimeout?: number; bodyTimeout?: number }, handler: unknown) => boolean }>
    const dispatch = vi.spyOn(held[Symbol.for("undici.globalDispatcher.2")] ?? held[Symbol.for("undici.globalDispatcher.1")]!, "dispatch")
    try {
      await sendSealedA2AChat({ cardUrl, text: "work", identity: client, sodium })
      const posts = dispatch.mock.calls.map(([options]) => options).filter((request) => request.method === "POST")
      expect(posts).toHaveLength(1)
      expect(posts[0]?.headersTimeout).toBeGreaterThan(2 * A2A_TURN_TIMEOUT_MS)
      expect(posts[0]?.bodyTimeout).toBeGreaterThan(2 * A2A_TURN_TIMEOUT_MS)
    } finally {
      dispatch.mockRestore()
    }
  })

  it("keeps the same sealed request alive past five minutes and returns just its answer", async () => {
    const started = gate()
    const turn = gate()
    const { client, cardUrl, tmp } = await agent(async () => {
      started.open()
      await turn.opened
      return { response: "finished once" }
    })
    let posts = 0
    let progress = ""
    const fetchImpl: typeof fetch = async (url, init) => {
      const response = await fetch(url, init)
      if (init?.method !== "POST") return response
      posts++
      expect(response.headers.get("content-type")).toContain("application/json")
      return new Response(response.body!.pipeThrough(new TransformStream<Uint8Array, Uint8Array>({
        transform(chunk, controller) {
          progress += new TextDecoder().decode(chunk)
          controller.enqueue(chunk)
        },
      })))
    }
    // Exercise both Node fetch idle windows (waiting for headers, then between body chunks) over real HTTP.
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "setTimeout", "clearTimeout"] })
    const seen = new FileA2ASeenLedger(path.join(tmp.bundlesRoot, "client"))
    const reply = sendSealedA2AChat({ cardUrl, text: "work", identity: client, seen, conversationId: "one", fetchImpl })
    try {
      await started.opened
      for (const seconds of [270, 40, 231]) {
        const before = progress.length
        await vi.advanceTimersByTimeAsync(seconds * 1000)
        await vi.waitFor(() => expect(progress.length).toBeGreaterThan(before))
        expect(progress.trim()).toBe("")
        expect(openInboundJournal(tmp.agentRoot, "a2a").pending()).toHaveLength(1)
      }
    } finally {
      turn.open()
      vi.useRealTimers()
    }
    expect(await reply).toMatchObject({ text: "finished once", peerDid: tmp.identity.did, conversationId: "one" })
    expect(posts).toBe(1)
    const message = taskOf(JSON.parse(progress)).status.message!
    expect(await openChatMessage({ sodium, self: client, message, senderDid: tmp.identity.did, senderEd25519Pub: tmp.identity.ed25519Pub, seen }))
      .toEqual({ ok: false, reason: "replayed" })
  })

  it("returns the peer's actual deadline failure after a full turn in the queue and a full turn running", async () => {
    const started = gate()
    const queued = gate()
    const { client, cardUrl } = await agent(async (input) => {
      queued.open()
      await started.opened
      input.onTurnStart?.()
      return new Promise(() => undefined)
    })
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "setTimeout", "clearTimeout"] })
    try {
      const sent = sendSealedA2AChat({ cardUrl, text: "long work", identity: client, sodium })
      const result = expect(sent).rejects.toMatchObject({ code: -32000, message: expect.stringContaining("stopped after 600 s without finishing") })
      await queued.opened
      await vi.advanceTimersByTimeAsync(599_000)
      started.open()
      await vi.advanceTimersByTimeAsync(600_000)
      await result
    } finally {
      vi.useRealTimers()
    }
  })

  it.each(["waits its turn", "runs"])("finishes a turn whose sender disconnects while it %s, keeps the answer and records that it was never delivered", async (when) => {
    const reached = gate()
    const release = gate()
    const action = vi.fn()
    let signal: AbortSignal | undefined
    const { server, tmp, cardUrl, client } = await agent(async (input) => {
      signal = input.signal
      if (when === "runs") input.onTurnStart?.()
      reached.open()
      await release.opened
      if (when !== "runs") input.onTurnStart?.()
      action()
      return { response: "done" }
    })
    const send = { text: notice("act once"), identity: client, sodium, cardUrl }
    const sent = sendSealedA2AChat(send)
    await reached.opened
    const journal = openInboundJournal(tmp.agentRoot, "a2a")
    const [pending] = journal.pending()
    server.server.closeAllConnections()
    await expect(sent).rejects.toThrow(/may already have run.*before sending again/i)
    release.open()
    await vi.waitFor(() => expect(journal.outcome(pending!.id)).toMatchObject({ outcome: "failed", detail: expect.stringContaining("never got the reply") }))
    expect(signal?.aborted).toBe(false)
    const tasks = path.join(tmp.agentRoot, "state", "a2a", "tasks")
    expect(fs.readdirSync(tasks).map((name) => (JSON.parse(fs.readFileSync(path.join(tasks, name), "utf-8")) as A2ATask).status.state)).toEqual(["TASK_STATE_COMPLETED"])
    expect((await sendSealedA2AChat(send)).text).toContain("Already have this")
    expect(action).toHaveBeenCalledTimes(1)
  })

  it.each([[true, "Already have this"], [false, "ran now"]])("after a crash, a keyed resend of a message whose turn had begun (%s) hears: %s", async (began, heard) => {
    const reached = gate()
    const { tmp, cardUrl, client } = await agent(async (input) => {
      if (began) input.onTurnStart?.()
      reached.open()
      return new Promise((_resolve, reject) => { input.signal!.addEventListener("abort", () => reject(input.signal!.reason), { once: true }) })
    })
    const send = { text: notice("act once"), identity: client, sodium }
    const lost = sendSealedA2AChat({ ...send, cardUrl }).catch((error: unknown) => error)
    await reached.opened
    // The next process finds the message as a crash left it: the first one never records an outcome.
    const next = await agent(async () => ({ response: "ran now" }), tmp)
    await next.server.replayed
    expect((await sendSealedA2AChat({ ...send, cardUrl: next.cardUrl })).text).toContain(heard)
    void lost
  })
})

describe("an A2A message that asks to be answered once taken", () => {
  it("is acknowledged before the turn ends, and the turn still runs to an answer", async () => {
    const turn = gate()
    const heard: string[] = []
    const { tmp, client, cardUrl } = await agent(async (input) => { heard.push(input.message); await turn.opened; return { response: "noted" } })
    const signals: (AbortSignal | null | undefined)[] = []
    const fetchImpl: typeof fetch = async (input, init) => { signals.push(init?.signal); return fetch(input, init) }
    const signal = new AbortController().signal

    const { taskId } = await deliverSealedA2AChat({ cardUrl, text: notice("schedule the sweep"), identity: client, sodium, fetchImpl, signal })

    // The turn is still held at its gate: the delivery came back without waiting for it.
    expect(signals).toEqual([signal, signal])
    expect(typeof taskId).toBe("string")
    await vi.waitFor(() => expect(heard).toHaveLength(1))
    turn.open()
    await vi.waitFor(() => expect(openInboundJournal(tmp.agentRoot, "a2a").pending()).toEqual([]))
  })

  it("takes A2A 1.0 returnImmediately and 0.3 blocking:false, and waits for the turn otherwise", async () => {
    const turn = gate()
    const { server } = await agent(async () => { await turn.opened; return { response: "done" } })
    const immediate = taskOf(await postRpc(server, "SendMessage", plain("one", { returnImmediately: true })))
    expect(immediate.status.state).toBe("TASK_STATE_WORKING")
    const legacy = taskOf(await postRpc(server, "message/send", plain("two", { blocking: false })))
    expect(legacy.status.state).toBe("working")
    const waiting = postRpc(server, "SendMessage", plain("three", { blocking: true }))
    turn.open()
    expect(taskOf(await waiting).status.state).toBe("TASK_STATE_COMPLETED")
    await vi.waitFor(async () => expect(taskOf(await postRpc(server, "GetTask", { id: immediate.id, accessToken: tokenOf(immediate) })).status.state).toBe("TASK_STATE_COMPLETED"))
  })

  it("runs a taken message again after a restart that stopped its turn, since nobody waits on its reply", async () => {
    const heard: string[] = []
    const first = await agent(async (input) => { heard.push(input.message); return await new Promise(() => undefined) })
    taskOf(await postRpc(first.server, "SendMessage", plain("survive a restart", { returnImmediately: true })))
    await vi.waitFor(() => expect(heard).toHaveLength(1))
    await first.close()
    const second = await agent(async (input) => { heard.push(input.message); return { response: "ok" } }, first.tmp)
    await second.server.replayed
    expect(heard).toHaveLength(2)
    expect(openInboundJournal(first.tmp.agentRoot, "a2a").pending()).toEqual([])
  })

  it("still waits for a delegated command, so its sender hears whether it was admitted", async () => {
    const { server, client, tmp } = await agent(async () => ({ response: "ran" }))
    const sealed = sealChatMessage({ sodium, from: client, recipientDid: tmp.identity.did, recipientEd25519Pub: tmp.identity.ed25519Pub, text: "do it", onBehalfOf: "principal" })
    const rpc = await postRpc(server, "SendMessage", { message: { role: "ROLE_USER", messageId: "m-d", parts: sealed.parts }, configuration: { returnImmediately: true } })
    expect("error" in rpc && rpc.error.message).toMatch(/delegated command refused/)
  })

  it("refuses a delivery the peer did not take", async () => {
    const peer = mintIdentity()
    const card = { name: "Agent", url: "https://agent.example/a2a", preferredTransport: "JSONRPC", did: peer.did }
    const fakeFetch = (rpc: unknown): typeof fetch => async (_input, init) => {
      const body = init?.method === "POST" ? { ...(rpc as object), id: JSON.parse(String(init.body)).id } : card
      return new Response(JSON.stringify(body), { status: 200 })
    }
    await expect(deliverSealedA2AChat({ cardUrl: "https://agent.example/card", text: "hi", identity: mintIdentity(), sodium, fetchImpl: fakeFetch({ jsonrpc: "2.0", error: { code: -32003, message: "nope" } }) }))
      .rejects.toThrow(/A2A error -32003: nope/)
    await expect(deliverSealedA2AChat({ cardUrl: "https://agent.example/card", text: "hi", identity: mintIdentity(), fetchImpl: fakeFetch({ jsonrpc: "2.0", result: null }) }))
      .rejects.toThrow(/returned no task/)
  })
})

describe("intake dedupe", () => {
  it("answers a repeat of the same dedupe key and ask without a turn, and lets a changed ask through", async () => {
    const heard: string[] = []
    const { client, cardUrl } = await agent(async (input) => { heard.push(input.message); return { response: "on it" } })

    expect((await sendSealedA2AChat({ cardUrl, text: notice("schedule the sweep"), identity: client, sodium })).text).toBe("on it")
    const repeat = await sendSealedA2AChat({ cardUrl, text: notice("schedule the sweep"), identity: client, sodium })
    expect(repeat.text).toMatch(/^Already have this: a message with dedupe key "butler-house-sweep-scheduled-2026-12-08" and the same ask/)
    expect(heard).toHaveLength(1)

    await sendSealedA2AChat({ cardUrl, text: notice("the sweep moved to Friday"), identity: client, sodium })
    expect(heard).toHaveLength(2)
  })

  it("leaves unverified senders alone, since they all share one id and one could silence another", async () => {
    const heard: string[] = []
    const { server } = await agent(async (input) => { heard.push(input.message); return { response: "ok" } })
    taskOf(await postRpc(server, "SendMessage", plain(notice("check the pool"))))
    taskOf(await postRpc(server, "SendMessage", plain(notice("check the pool"))))
    expect(heard).toHaveLength(2)
  })

  it("gives a direct message's key back when it arrives as the agent shuts down, so a resend to the next process runs", async () => {
    let close: (() => Promise<void>) | undefined
    const real = inboundJournal.openInboundJournal
    const spy = vi.spyOn(inboundJournal, "openInboundJournal").mockImplementation((root, sense, options) => {
      const journal = real(root, sense, options)
      return { ...journal, record: (id, payload) => { journal.record(id, payload); void close?.() } } as typeof journal
    })
    try {
      const started = await agent(async () => ({ response: "unused" }))
      close = started.close
      const rpc = await postRpc(started.server, "SendMessage", sealedParams(started.client, started.tmp.identity, notice("shut down")))
      expect("error" in rpc && rpc.error.message).toMatch(/restarting/)
      const file = path.join(started.tmp.agentRoot, "state", "a2a", "intake-dedupe.json")
      expect(JSON.parse(fs.readFileSync(file, "utf8"))).toEqual({})
    } finally {
      spy.mockRestore()
    }
  })

  it("does not count a message whose turn failed or was canceled as handled", async () => {
    let fail = true
    const heard: string[] = []
    const { server, client, cardUrl, tmp } = await agent(async (input) => {
      heard.push(input.message)
      if (fail) { fail = false; throw new Error("provider down") }
      if (input.message.includes("cancel me")) return await new Promise(() => undefined)
      return { response: "ok" }
    })
    await expect(sendSealedA2AChat({ cardUrl, text: notice("retry me"), identity: client, sodium })).rejects.toThrow(/provider down/)
    await sendSealedA2AChat({ cardUrl, text: notice("retry me"), identity: client, sodium })
    expect(heard).toHaveLength(2)

    const taken = taskOf(await postRpc(server, "SendMessage", sealedParams(client, tmp.identity, notice("cancel me", "k2"), { returnImmediately: true })))
    await vi.waitFor(() => expect(heard).toHaveLength(3))
    taskOf(await postRpc(server, "CancelTask", { id: taken.id, accessToken: tokenOf(taken) }))
    await vi.waitFor(async () => {
      taskOf(await postRpc(server, "SendMessage", sealedParams(client, tmp.identity, notice("cancel me", "k2"), { returnImmediately: true })))
      expect(heard.length).toBeGreaterThanOrEqual(4)
    })
  })

  it("reads the sealed repeat answer as the peer's own", async () => {
    const { server, client, tmp } = await agent(async () => ({ response: "ok" }))
    const send = async () => taskOf(await postRpc(server, "SendMessage", sealedParams(client, tmp.identity, notice("seal it"))))
    await send()
    const repeat = await send()
    const opened = await openChatMessage({ sodium, self: client, message: repeat.status.message as A2AMessage, senderDid: tmp.identity.did, senderEd25519Pub: tmp.identity.ed25519Pub })
    expect(opened.ok && opened.text).toMatch(/^Already have this/)
  })
})

describe("openIntakeDedupe", () => {
  it("names only messages with a dedupe key, hashing the ask or else the whole text", () => {
    const tmp = createTmpBundle({ agentName: "dedupe-unit" })
    bundles.push(tmp)
    const dedupe = openIntakeDedupe(tmp.agentRoot)
    expect(dedupe.identify("a", "hello")).toBeNull()
    expect(dedupe.identify("a", "dedupe key:   ")).toBeNull()
    const noAsk = dedupe.identify("a", "dedupe key: k\nsteps: one")!
    expect(noAsk).toEqual({ key: "k", entry: "a\nk", ask: expect.any(String) })
    expect(dedupe.identify("a", "dedupe key: k\nsteps: two")!.ask).not.toBe(noAsk.ask)
    expect(dedupe.identify("a", "Ask: same\nsteps: one\nDedupe Key: k")!.ask).toBe(dedupe.identify("a", "ask: same\nsteps: two\ndedupe key: k")!.ask)
  })

  it("forgets a key after its retention, only forgets the ask it took, and reads a damaged file as empty", () => {
    const tmp = createTmpBundle({ agentName: "dedupe-retention" })
    bundles.push(tmp)
    let now = 1_000
    const dedupe = openIntakeDedupe(tmp.agentRoot, () => now)
    const first = dedupe.identify("a", "ask: one\ndedupe key: k")!
    dedupe.take(first)
    expect(dedupe.taken(first)).toBe(true)
    expect(dedupe.taken({ ...first, ask: "other" })).toBe(false)
    dedupe.forget({ ...first, ask: "other" })
    expect(dedupe.taken(first)).toBe(true)

    now += INTAKE_DEDUPE_RETENTION_MS
    expect(dedupe.taken(first)).toBe(false)
    const second = dedupe.identify("a", "ask: two\ndedupe key: k2")!
    dedupe.take(second)
    const file = path.join(tmp.agentRoot, "state", "a2a", "intake-dedupe.json")
    expect(Object.keys(JSON.parse(fs.readFileSync(file, "utf8")))).toEqual(["a\nk2"])

    fs.writeFileSync(file, "{not json")
    expect(dedupe.taken(second)).toBe(false)
  })
})
