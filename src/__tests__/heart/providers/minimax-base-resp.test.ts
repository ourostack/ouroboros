import { afterEach, describe, expect, it, vi } from "vitest"

import { createMinimaxProviderRuntime } from "../../../heart/providers/minimax"

// The real OpenAI client with a made-up network under it: what it drops from a reply is the bug.
const answerWith = (body: string, init: ResponseInit) => vi.stubGlobal("fetch", vi.fn(async () => new Response(body, init)))
const asJson = (body: unknown, status = 200, headers: Record<string, string> = {}) => answerWith(JSON.stringify(body), { status, headers: { "content-type": "application/json", ...headers } })
const asStream = (...events: unknown[]) => answerWith([...events.map((event) => JSON.stringify(event)), "[DONE]"].map((data) => `data: ${data}\n\n`).join(""), { status: 200, headers: { "content-type": "text/event-stream" } })
const refusal = (status_code: number, status_msg = "") => ({ base_resp: { status_code, status_msg } })
const said = (content: string) => ({ choices: [{ index: 0, delta: { content } }] })

const runtime = () => createMinimaxProviderRuntime("MiniMax-M3", { apiKey: "made-up" })
const callbacks = () => ({ onModelStart: vi.fn(), onModelStreamStart: vi.fn(), onTextChunk: vi.fn(), onReasoningChunk: vi.fn(), onToolStart: vi.fn(), onToolEnd: vi.fn(), onError: vi.fn() })
const turn = (shown = callbacks(), signal?: AbortSignal) => runtime().streamTurn({ messages: [{ role: "user", content: "hi" }], activeTools: [], callbacks: shown, signal })
const failure = async (asked: Promise<unknown>) => {
  const error = await asked.then(() => { throw new Error("it was taken as an answer") }, (caught: unknown) => caught as Error & { status?: number })
  return { message: error.message, status: error.status, is: runtime().classifyError(error), error }
}

describe("a MiniMax reply that says it failed in base_resp", () => {
  afterEach(() => { vi.unstubAllGlobals() })

  it.each([
    [1008, "usage-limit"], [2053, "usage-limit"], [2056, "usage-limit"], [2067, "usage-limit"],
    [1004, "auth-failure"], [2049, "auth-failure"],
    [1002, "rate-limit"], [1039, "rate-limit"],
    [1024, "server-error"], [2064, "server-error"],
    [2013, "unknown"],
  ])("reads code %i on a 200 as %s, streamed, plain and in the health check", async (code, is) => {
    const wanted = { is, status: undefined, message: `what it said (${code})` }
    asStream(refusal(code, "what it said"))
    expect(await failure(turn())).toMatchObject(wanted)
    asJson(refusal(code, "what it said"))
    expect(await failure(turn())).toMatchObject(wanted)
    expect(await failure(runtime().ping())).toMatchObject(wanted)
  })

  it("keeps MiniMax's own words when they mention a timeout", async () => {
    asJson(refusal(1001, "request timeout"))
    expect(await failure(turn())).toMatchObject({ is: "server-error", message: "request timeout (1001)" })
  })

  it.each([400, 402, 429, 500])("goes by the code rather than HTTP %i, and keeps the status and headers", async (status) => {
    asJson(refusal(1008, "insufficient balance"), status, { "retry-after": "30" })
    const { error, ...rest } = await failure(turn())
    expect(rest).toEqual({ is: "usage-limit", status, message: "insufficient balance (1008)" })
    expect((error as unknown as { headers: Headers }).headers.get("retry-after")).toBe("30")
  })

  it("finds the code in a failed reply written as a stream", async () => {
    answerWith(`data: ${JSON.stringify(refusal(1008, "insufficient balance"))}\n\ndata: [DONE]\n\n`, { status: 429, headers: { "content-type": "text/event-stream" } })
    expect(await failure(turn())).toMatchObject({ is: "usage-limit", status: 429 })
  })

  it("leaves a code it doesn't know to the HTTP status", async () => {
    asJson(refusal(2999), 503)
    expect(await failure(turn())).toMatchObject({ is: "server-error", message: "MiniMax refused the request (2999)" })
  })

  it("reads an error object on a 200, whose words decide", async () => {
    asJson({ error: { message: "insufficient balance (1008)" } })
    expect(await failure(turn())).toMatchObject({ is: "usage-limit" })
    asJson({ error: "no such model" })
    expect(await failure(turn())).toMatchObject({ is: "unknown", message: "no such model" })
    asJson({ error: { type: "made_up" } })
    expect(await failure(turn())).toMatchObject({ is: "unknown", message: '{"type":"made_up"}' })
  })

  it("fails a reply that breaks off with a refusal after some text", async () => {
    asStream(said("Season"), refusal(1024, "internal error"))
    expect(await failure(turn())).toMatchObject({ is: "server-error" })
  })

  it("answers as before when base_resp says all went well", async () => {
    asStream(said("Season 2."), { choices: [], ...refusal(0) })
    expect((await turn()).content).toBe("Season 2.")
    asJson({ choices: [{ message: { content: "pong" } }], ...refusal(0) })
    await expect(runtime().ping()).resolves.toBeUndefined()
  })

  it("leaves other failures to the client, whose words and status they keep", async () => {
    asJson({ error: { message: "overloaded" } }, 529)
    expect(await failure(turn())).toMatchObject({ is: "server-error", status: 529, message: "529 overloaded" })
    answerWith("<html>bad gateway</html>", { status: 502, headers: { "content-type": "text/html" } })
    expect(await failure(turn())).toMatchObject({ is: "server-error", status: 502 })
    vi.stubGlobal("fetch", vi.fn(async () => { throw new TypeError("fetch failed") }))
    expect(await failure(turn())).toMatchObject({ is: "network-error" })
  })
})

describe("a reply with no choices in it", () => {
  afterEach(() => { vi.unstubAllGlobals() })

  it("is a failure the backup model can take over from, streamed or not", async () => {
    const wanted = { is: "server-error", message: "the model's reply had nothing in it" }
    asStream()
    expect(await failure(turn())).toMatchObject(wanted)
    asStream({ choices: [], usage: { prompt_tokens: 3, completion_tokens: 0, total_tokens: 3 } })
    expect(await failure(turn())).toMatchObject(wanted)
    asStream({ id: "made-up" })
    expect(await failure(turn())).toMatchObject(wanted)
    for (const body of [{ id: "made-up" }, null]) {
      asJson(body)
      expect(await failure(turn())).toMatchObject(wanted)
    }
  })

  it("is no failure when the turn was stopped", async () => {
    const stop = new AbortController()
    vi.stubGlobal("fetch", vi.fn(async () => { stop.abort(); return new Response("data: [DONE]\n\n", { headers: { "content-type": "text/event-stream" } }) }))
    expect((await turn(callbacks(), stop.signal)).content).toBe("")
  })
})
