import { describe, expect, it, vi } from "vitest"
import { A2AHttpStatusError, A2ARpcError, postJsonRpc, sendA2AMessage } from "../../a2a/client"

const request = { jsonrpc: "2.0" as const, id: "1", method: "message/send", params: {} }

describe("a message whose reply is uncertain", () => {
  const send = { endpointUrl: "https://peer/a2a", message: "act once" }

  it.each([200, 500])("does not take another request's method-not-found on HTTP %i as permission to resend", async (status) => {
    const fetchImpl = vi.fn(async () => Response.json({ jsonrpc: "2.0", id: "other", error: { code: -32601, message: "not found" } }, { status }))
    await expect(sendA2AMessage({ ...send, fetchImpl })).rejects.toThrow(/may already have run.*before sending again/)
    expect(fetchImpl).toHaveBeenCalledTimes(1)
  })

  it("refuses an empty result and never resends a contradictory response", async () => {
    for (const reply of [{ result: null }, { error: { code: -32601 } }, { error: null }, { result: {}, error: { code: -32601, message: "method not found" } }]) {
      const fetchImpl = vi.fn(async (_url, init) => Response.json({ jsonrpc: "2.0", id: JSON.parse(init.body).id, ...reply }))
      await expect(sendA2AMessage({ ...send, fetchImpl })).rejects.toThrow(/may already have run/)
      expect(fetchImpl).toHaveBeenCalledTimes(1)
    }
  })

  it.each([
    [200, `  {"jsonrpc":"2.0","id":"1","resu`],
    [200, `{"jsonrpc":"2.0","id":"1","resu`],
    [503, `{"jsonrpc":"2.0","id":"1","resu`],
    [500, "Internal Server Error"],
  ])("does not call a message undelivered when the agent's answer is broken (HTTP %i, %s)", async (status, body) => {
    await expect(sendA2AMessage({ ...send, fetchImpl: async () => new Response(body, { status }) })).rejects.toThrow(/may already have run/)
  })

  it("bounds the body wait even if a peer sends whitespace forever", async () => {
    const deadline = new AbortController()
    const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal)
    const fetchImpl = vi.fn(async (_url, init) => new Response(new ReadableStream({
      start(controller) {
        controller.enqueue(new TextEncoder().encode(" "))
        init.signal.addEventListener("abort", () => controller.error(init.signal.reason), { once: true })
      },
    })))
    try {
      const timedOut = sendA2AMessage({ ...send, fetchImpl })
      await vi.waitFor(() => expect(fetchImpl).toHaveBeenCalledTimes(1))
      // An agent's own send holds up its other turns, so it waits no longer than it always has.
      expect(timeout).toHaveBeenCalledWith(5 * 60_000)
      deadline.abort()
      await expect(timedOut).rejects.toThrow(/timed out.*may already have run/i)
      expect(fetchImpl).toHaveBeenCalledTimes(1)
    } finally {
      timeout.mockRestore()
    }
  })
})

describe("a message that never reached the peer", () => {
  it("says so when the connection is refused or a proxy page answers, instead of warning that it may have run", async () => {
    const send = { endpointUrl: "https://peer/a2a", message: "act once" }
    const refused = async () => { throw new TypeError("fetch failed", { cause: Object.assign(new Error("connect"), { code: "ECONNREFUSED" }) }) }
    await expect(sendA2AMessage({ ...send, fetchImpl: refused }))
      .rejects.toThrow("Could not connect to the A2A peer (ECONNREFUSED). The message was not delivered.")
    const offline = async () => new Response("<html>tunnel offline</html>", { status: 404, statusText: "Not Found" })
    await expect(sendA2AMessage({ ...send, fetchImpl: offline }))
      .rejects.toThrow("A2A JSON-RPC request failed (404 Not Found). The message was not delivered.")
  })
})

describe("postJsonRpc on a non-2xx reply", () => {
  it("returns a JSON-RPC answer carried on an error status (the peer decided)", async () => {
    const body = { jsonrpc: "2.0", id: null, error: { code: -32600, message: "request body too large" } }
    const fetchImpl = (async () => new Response(JSON.stringify(body), { status: 413 })) as typeof fetch
    expect(await postJsonRpc("https://peer/a2a", request, fetchImpl)).toEqual(body)
    const result = { jsonrpc: "2.0", id: "1", result: { ok: true } }
    expect(await postJsonRpc("https://peer/a2a", request, (async () => new Response(JSON.stringify(result), { status: 500 })) as typeof fetch)).toEqual(result)
  })

  it("throws a status error when something other than the agent answered", async () => {
    for (const text of ["<html>tunnel offline</html>", "null", JSON.stringify({ jsonrpc: "1.0", error: {} }), JSON.stringify({ jsonrpc: "2.0" })]) {
      const error = await postJsonRpc("https://peer/a2a", request, (async () => new Response(text, { status: 404, statusText: "Not Found" })) as typeof fetch).catch((e: unknown) => e)
      expect(error).toBeInstanceOf(A2AHttpStatusError)
      expect(error).not.toBeInstanceOf(A2ARpcError)
      expect(error).toMatchObject({ status: 404, message: "A2A JSON-RPC request failed (404 Not Found)" })
    }
  })

  it("treats an unreadable error body as not an answer", async () => {
    const fetchImpl = (async () => ({ ok: false, status: 502, statusText: "Bad Gateway", text: () => Promise.reject(new Error("aborted")) })) as unknown as typeof fetch
    await expect(postJsonRpc("https://peer/a2a", request, fetchImpl)).rejects.toMatchObject({ status: 502 })
  })
})

describe("postJsonRpc on a 2xx reply", () => {
  it("returns only a JSON-RPC response for this request", async () => {
    const answer = { jsonrpc: "2.0", id: "1", result: { ok: true } }
    expect(await postJsonRpc("https://peer/a2a", request, (async () => new Response(JSON.stringify(answer), { status: 200 })) as typeof fetch, "1.0", { strict: true })).toEqual(answer)
  })

  it("leaves a 2xx reply as it is unless the caller asks for a strict answer", async () => {
    expect(await postJsonRpc("https://peer/a2a", request, (async () => new Response("{}", { status: 200 })) as typeof fetch)).toEqual({})
  })

  it("treats a 2xx body that is not a JSON-RPC response for this request as not an answer", async () => {
    const bodies = [
      "{}",
      "<html>ok</html>",
      JSON.stringify({ jsonrpc: "2.0", id: "other", result: {} }),
      JSON.stringify({ jsonrpc: "2.0", id: "1" }),
      JSON.stringify({ jsonrpc: "1.0", id: "1", result: {} }),
    ]
    for (const text of bodies) {
      const error = await postJsonRpc("https://peer/a2a", request, (async () => new Response(text, { status: 200, statusText: "OK" })) as typeof fetch, "1.0", { strict: true }).catch((e: unknown) => e)
      expect(error).toBeInstanceOf(A2AHttpStatusError)
      expect(error).toMatchObject({ status: 200, message: "A2A JSON-RPC request failed (200 OK, not a JSON-RPC answer)" })
    }
  })
})
