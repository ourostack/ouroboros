import { describe, expect, it, vi } from "vitest"
import type { A2AMessage as FriendsA2AMessage } from "@ouro.bot/friends/a2a-client"
import { A2AUnreachableError, makeA2ATransport } from "../../a2a/transport"

/** A minimal wrapped friends DataPart message (the shape sendShare/wrapInDataPart produces). */
function dataPartMessage(): FriendsA2AMessage {
  return {
    messageId: "m-1",
    role: "agent",
    parts: [{ kind: "data", data: { v: 1, sealed: { n: "nonce", c: "cipher" } as never, recipientDid: "did:key:zRecipient" } }],
  }
}

describe("A2ATransport (direct rung)", () => {
  it("direct rung POSTs the wrapped message as message/send to the address", async () => {
    const calls: Array<{ url: string; body: unknown }> = []
    const fetchImpl = vi.fn(async (url: string | URL | Request, init?: RequestInit) => {
      calls.push({ url: String(url), body: JSON.parse(String(init?.body)) })
      return new Response(JSON.stringify({ jsonrpc: "2.0", id: (calls.at(-1)!.body as { id: string }).id, result: { id: "task-1", contextId: "c", status: { state: "completed", timestamp: "" }, history: [] } }), {
        status: 200, headers: { "content-type": "application/json" },
      })
    }) as unknown as typeof fetch

    const transport = makeA2ATransport({ fetchImpl })
    const message = dataPartMessage()
    await transport.send({ rung: "direct", address: "https://peer.example/a2a" }, message)

    expect(calls).toHaveLength(1)
    expect(calls[0].url).toBe("https://peer.example/a2a")
    const body = calls[0].body as { method: string; params: { message: FriendsA2AMessage } }
    expect(body.method).toMatch(/message\/send|SendMessage/i)
    // The posted body carries the wrapped DataPart message (the sealed envelope).
    expect(body.params.message.parts[0]).toMatchObject({ kind: "data" })
    expect(body.params.message.parts[0].data.recipientDid).toBe("did:key:zRecipient")
  })

  it("relay rung throws a typed not-wired error", async () => {
    const transport = makeA2ATransport({ fetchImpl: (async () => new Response("{}")) as typeof fetch })
    await expect(transport.send({ rung: "relay", address: "relay-handle" }, dataPartMessage()))
      .rejects.toThrow(/not wired.*only delivers direct/i)
  })

  it("mailbox rung throws the same typed not-wired error", async () => {
    const transport = makeA2ATransport({ fetchImpl: (async () => new Response("{}")) as typeof fetch })
    await expect(transport.send({ rung: "mailbox", address: "mailbox-handle" }, dataPartMessage()))
      .rejects.toThrow(/not wired.*only delivers direct/i)
  })

  it("retries with SendMessage when the server replies method-not-found to message/send", async () => {
    const methods: string[] = []
    const fetchImpl = (async (_url: string | URL | Request, init?: RequestInit) => {
      const body = JSON.parse(String(init?.body)) as { method: string; id: string }
      methods.push(body.method)
      if (body.method === "message/send") {
        // First attempt: the server doesn't speak message/send → -32601.
        return new Response(JSON.stringify({ jsonrpc: "2.0", id: body.id, error: { code: -32601, message: "method not found" } }), { status: 200, headers: { "content-type": "application/json" } })
      }
      // Fallback SendMessage succeeds.
      return new Response(JSON.stringify({ jsonrpc: "2.0", id: body.id, result: { id: "t", contextId: "c", status: { state: "completed", timestamp: "" }, history: [] } }), { status: 200, headers: { "content-type": "application/json" } })
    }) as unknown as typeof fetch

    const transport = makeA2ATransport({ fetchImpl })
    await transport.send({ rung: "direct", address: "https://peer.example/a2a" }, dataPartMessage())
    expect(methods).toEqual(["message/send", "SendMessage"])
  })

  it("throws when the server returns a JSON-RPC error (not method-not-found)", async () => {
    const fetchImpl = (async (_url: string | URL | Request, init?: RequestInit) => new Response(JSON.stringify({ jsonrpc: "2.0", id: (JSON.parse(String(init?.body)) as { id: string }).id, error: { code: -32000, message: "boom" } }), { status: 200, headers: { "content-type": "application/json" } })) as typeof fetch
    const transport = makeA2ATransport({ fetchImpl })
    await expect(transport.send({ rung: "direct", address: "https://peer.example/a2a" }, dataPartMessage()))
      .rejects.toThrow(/boom|-32000/i)
  })

  it("surfaces a transport-level POST failure (non-2xx) as a thrown error", async () => {
    const fetchImpl = (async () => new Response("nope", { status: 503, statusText: "unavailable" })) as typeof fetch
    const transport = makeA2ATransport({ fetchImpl })
    await expect(transport.send({ rung: "direct", address: "https://peer.example/a2a" }, dataPartMessage()))
      .rejects.toThrow(/503|failed/i)
  })
})

describe("A2ATransport (unreachable peers, real fetch)", () => {
  // These use Node's real fetch so what counts as delivered is proven against real failure shapes, not a mock's.
  const http = require("node:http") as typeof import("node:http")
  const sealedMessage = (): FriendsA2AMessage => ({
    messageId: "m-r",
    role: "agent",
    parts: [{ kind: "data", data: { v: 1, sealed: { v: 1, ePk: "e", n: "n", ct: "c" } as never, recipientDid: "did:key:zPeer" } }],
  })

  async function serve(handler: (req: import("node:http").IncomingMessage, res: import("node:http").ServerResponse) => void): Promise<{ url: string; close: () => Promise<void> }> {
    const server = http.createServer(handler)
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve))
    const port = (server.address() as import("node:net").AddressInfo).port
    return { url: `http://127.0.0.1:${port}/a2a`, close: () => new Promise<void>((resolve) => server.close(() => resolve())) }
  }

  /** A peer that answers 200 with `reply(the request's id)`, as the A2A server does. */
  function serveJsonRpc(reply: (id: unknown) => unknown): ReturnType<typeof serve> {
    return serve((req, res) => {
      let raw = ""
      req.on("data", (chunk) => { raw += String(chunk) })
      req.on("end", () => {
        res.writeHead(200, { "content-type": "application/json" })
        res.end(JSON.stringify(reply((JSON.parse(raw) as { id: unknown }).id)))
      })
    })
  }

  async function closedPortUrl(): Promise<string> {
    const s = await serve(() => undefined)
    await s.close()
    return s.url
  }

  /** How a send to `address` failed, as an `A2AUnreachableError`. */
  async function unreachable(address: string): Promise<A2AUnreachableError> {
    const error = await makeA2ATransport().send({ rung: "direct", address }, sealedMessage()).then(() => null, (reason: unknown) => reason)
    expect(error).toBeInstanceOf(A2AUnreachableError)
    return error as A2AUnreachableError
  }

  it("says the message was not delivered when the connection is refused", async () => {
    const refused = await unreachable(await closedPortUrl())
    expect(refused.message).toBe("fetch failed (ECONNREFUSED); it was not delivered")
    expect(refused.certainlyNotDelivered).toBe(true)
    // "localhost" resolves to two addresses, so the refusal arrives as an AggregateError with inner codes.
    const both = await unreachable((await closedPortUrl()).replace("127.0.0.1", "localhost"))
    expect(both.message).toMatch(/; it was not delivered$/)
    expect(both.certainlyNotDelivered).toBe(true)
  })

  it("says the message may have arrived after a reset or a gateway answer that can follow a delivery", async () => {
    const reset = await serve((req) => req.socket.destroy())
    const gateway = await serve((_req, res) => { res.writeHead(504, { "content-type": "text/html" }); res.end("gateway timeout") })
    const originTimeout = await serve((_req, res) => { res.writeHead(524, { "content-type": "text/html" }); res.end("a timeout occurred") })
    try {
      for (const peer of [reset, gateway, originTimeout]) {
        const error = await unreachable(peer.url)
        expect(error.message).toMatch(/; it may not have been delivered$/)
        expect(error.certainlyNotDelivered).toBe(false)
      }
    } finally {
      await Promise.all([reset.close(), gateway.close(), originTimeout.close()])
    }
  })

  it("does not authorize an outbox resend on heartbeats alone or an answer to another request", async () => {
    const peer = await serveJsonRpc(() => ({ jsonrpc: "2.0", id: "other", result: { id: "elsewhere" } }))
    const lost = await serve((_req, res) => res.end("  "))
    try {
      expect((await unreachable(peer.url)).certainlyNotDelivered).toBe(false)
      expect((await unreachable(lost.url)).certainlyNotDelivered).toBe(false)
    } finally {
      await Promise.all([peer.close(), lost.close()])
    }
  })

  it("treats a network that went away under an open connection as uncertain", async () => {
    const cause = Object.assign(new Error("read EHOSTUNREACH"), { code: "EHOSTUNREACH", syscall: "read" })
    const transport = makeA2ATransport({ fetchImpl: async () => { throw new Error("fetch failed", { cause }) } })
    await expect(transport.send({ rung: "direct", address: "https://peer.example/a2a" }, sealedMessage()))
      .rejects.toMatchObject({ certainlyNotDelivered: false })
  })

  it("treats a reset as uncertain even if another address refused the connection", async () => {
    const cause = { errors: [{ code: "ECONNREFUSED" }, { code: "ECONNRESET" }] }
    const transport = makeA2ATransport({ fetchImpl: async () => { throw new Error("fetch failed", { cause }) } })
    await expect(transport.send({ rung: "direct", address: "https://peer.example/a2a" }, sealedMessage()))
      .rejects.toMatchObject({ certainlyNotDelivered: false })
  })

  it("says the message was not delivered when something other than the agent answers", async () => {
    const tunnel = await serve((_req, res) => { res.writeHead(404, { "content-type": "text/html" }); res.end("<html>tunnel offline</html>") })
    const parked = await serve((_req, res) => { res.writeHead(200, { "content-type": "text/html" }); res.end("<html>parked</html>") })
    const otherService = await serve((_req, res) => { res.writeHead(200, { "content-type": "application/json" }); res.end("{}") })
    try {
      for (const peer of [tunnel, parked, otherService]) {
        const error = await unreachable(peer.url)
        expect(error.message).toMatch(/; it was not delivered$/)
        expect(error.certainlyNotDelivered).toBe(true)
      }
    } finally {
      await Promise.all([tunnel.close(), parked.close(), otherService.close()])
    }
  })

  it("passes on the peer's own refusal, on 200 or 413, as an answer and not as an unreachable peer", async () => {
    const refusing = await serveJsonRpc((id) => ({ jsonrpc: "2.0", id, error: { code: -32003, message: "A2A share rejected: untrusted_source" } }))
    const tooLarge = await serve((_req, res) => { res.writeHead(413, { "content-type": "application/json" }); res.end(JSON.stringify({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "request body too large" } })) })
    try {
      for (const [peer, reason] of [[refusing, /untrusted_source/], [tooLarge, /request body too large/]] as const) {
        const error = await makeA2ATransport().send({ rung: "direct", address: peer.url }, sealedMessage()).then(() => null, (failure: unknown) => failure)
        expect(error).not.toBeInstanceOf(A2AUnreachableError)
        expect(String(error)).toMatch(reason)
      }
    } finally {
      await Promise.all([refusing.close(), tooLarge.close()])
    }
  })
})
