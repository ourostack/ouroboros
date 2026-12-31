import { createServer } from "node:http"
import { tmpdir } from "node:os"
import { join } from "node:path"
import sharp from "sharp"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const emitNervesEvent = vi.fn()

vi.mock("../../../nerves/runtime", () => ({
  emitNervesEvent: (...args: any[]) => emitNervesEvent(...args),
}))

vi.mock("../../../heart/identity", () => ({
  loadAgentConfig: vi.fn(() => ({
    provider: "anthropic",
    humanFacing: { provider: "anthropic", model: "claude-opus-5-5" },
    agentFacing: { provider: "anthropic", model: "claude-opus-5-5" },
  })),
  getAgentName: () => "slugger",
  // Pictures are saved here and flushed. A coverage shard keeps the temporary folder in memory, so a busy disk can't hold a test up.
  getAgentRoot: () => join(tmpdir(), "slugger.ouro"),
  getAgentToolsRoot: () => join(tmpdir(), "slugger.ouro", "state", "tools"),
}))

// The server-account check has its own tests (client-host-account.test.ts);
// here every server is taken to run under the agent's declared host account.
vi.mock("../../../senses/bluebubbles/host-account-verifier", () => ({
  verifyBlueBubblesServerAccount: vi.fn(async () => undefined),
}))

// Send health has its own tests (send-health.test.ts); here only what the client records is checked.
const sendHealth = vi.hoisted(() => ({ blocked: vi.fn(), delivered: vi.fn() }))
vi.mock("../../../senses/bluebubbles/send-health", () => ({
  recordBlueBubblesSendBlocked: (...args: unknown[]) => sendHealth.blocked(...args),
  recordBlueBubblesSendDelivered: (...args: unknown[]) => sendHealth.delivered(...args),
}))

// What BlueBubbles' AppleScript path answered on 2026-11-23 once macOS withdrew its Automation consent for Messages.
const AUTOMATION_DENIED_BODY = JSON.stringify({
  status: 500,
  message: "Message Send Error",
  error: {
    type: "iMessage Error",
    message: "Command failed: osascript -e \"tell application \\\"Messages\\\"\" ...\n49:85: execution error: Not authorized to send Apple events to Messages. (-1743)\n",
  },
})

const dmChat = {
  chatGuid: "any;-;owner@example.test",
  chatIdentifier: "owner@example.test",
  isGroup: false,
  sessionKey: "chat:any;-;owner@example.test",
  sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" } as const,
}

describe("BlueBubbles client", () => {
  const originalFetch = global.fetch

  beforeEach(() => {
    emitNervesEvent.mockReset()
    sendHealth.blocked.mockReset()
    sendHealth.delivered.mockReset()
  })

  afterEach(() => {
    global.fetch = originalFetch
    vi.restoreAllMocks()
    vi.doUnmock("../../../senses/bluebubbles/media")
    vi.doUnmock("../../../senses/bluebubbles/model")
    vi.doUnmock("../../../heart/provider-credentials")
    vi.resetModules()
  })

  it("sends threaded replies through the BlueBubbles text endpoint", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.sendText({
      chat: {
        chatGuid: "any;-;owner@example.test",
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat:any;-;owner@example.test",
        sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
      },
      text: "  hello from ouro  ",
      replyToMessageGuid: "incoming-guid",
    })

    expect(result).toEqual({ messageGuid: "sent-guid", chatGuid: expect.any(String) })
    expect(global.fetch).toHaveBeenCalledWith(
      "http://bluebubbles.local/api/v1/message/text?password=secret-token",
      expect.objectContaining({
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: expect.any(String),
        redirect: "manual",
        signal: expect.any(AbortSignal),
      }),
    )

    const request = JSON.parse((global.fetch as any).mock.calls[0][1].body)
    expect(request).toMatchObject({
      chatGuid: "any;-;owner@example.test",
      message: "hello from ouro",
      method: "private-api",
      selectedMessageGuid: "incoming-guid",
      partIndex: 0,
    })
  })

  it("sends every message through the Private API helper when the server reports it connected, so Messages' AppleScript permission isn't needed", async () => {
    const verifier = await import("../../../senses/bluebubbles/host-account-verifier")
    vi.mocked(verifier.verifyBlueBubblesServerAccount).mockResolvedValueOnce({ privateApiReady: true })
    global.fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 })) as typeof fetch
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient({ serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" }, { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 })
    await client.sendText({ chat: dmChat, text: "hello from ouro" })
    const request = JSON.parse((global.fetch as any).mock.calls[0][1].body)
    expect(request).toMatchObject({ chatGuid: "any;-;owner@example.test", message: "hello from ouro", method: "private-api" })
    expect(request).not.toHaveProperty("selectedMessageGuid")
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_send_start", meta: expect.objectContaining({ method: "private-api" }) }))
  })

  it("leaves the send method to the server when its Private API helper isn't connected", async () => {
    const verifier = await import("../../../senses/bluebubbles/host-account-verifier")
    vi.mocked(verifier.verifyBlueBubblesServerAccount).mockResolvedValueOnce({ privateApiReady: false })
    global.fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 })) as typeof fetch
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient({ serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" }, { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 })
    await client.sendText({ chat: dmChat, text: "hello from ouro" })
    const request = JSON.parse((global.fetch as any).mock.calls[0][1].body)
    expect(request).not.toHaveProperty("method")
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.bluebubbles_send_start", meta: expect.objectContaining({ method: "server-default" }) }))
  })

  it("does not follow an HTTP redirect across the exact send boundary", async () => {
    let redirectedRequests = 0
    const server = createServer((request, response) => {
      if (request.url?.startsWith("/api/v1/message/text")) {
        response.statusCode = 302
        response.setHeader("Location", "/redirected-success")
        response.end()
        return
      }
      redirectedRequests += 1
      response.statusCode = 200
      response.setHeader("Content-Type", "application/json")
      response.end(JSON.stringify({ data: { guid: "false-success-guid" } }))
    })
    await new Promise<void>((resolve, reject) => {
      server.once("error", reject)
      server.listen(0, "127.0.0.1", resolve)
    })
    const address = server.address()
    if (address === null || typeof address === "string") {
      await new Promise<void>((resolve) => server.close(() => resolve()))
      throw new Error("synthetic BlueBubbles server did not expose an address")
    }

    try {
      global.fetch = originalFetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        {
          serverUrl: `http://127.0.0.1:${address.port}`,
          password: "secret-token",
          accountId: "default",
        },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const error = await client.sendText({
        chat: dmChat,
        text: "do not follow",
      }).catch((caught: unknown) => caught)

      expect(error).toMatchObject({
        name: "BlueBubblesSendError",
        httpStatus: 302,
        errorCode: "http_302",
        transportInvoked: true,
      })
      expect(redirectedRequests).toBe(0)
    } finally {
      await new Promise<void>((resolve, reject) => {
        server.close((error) => error ? reject(error) : resolve())
      })
    }
  })

  it("marks the exact transport boundary immediately before the send fetch", async () => {
    const order: string[] = []
    global.fetch = vi.fn(async () => {
      order.push("fetch")
      return new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 })
    }) as typeof fetch
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
      { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
    )

    const result = await (client.sendText as any)({
      chat: dmChat,
      text: "boundary marker",
      beforeTransportInvocation: () => {
        order.push("admission")
        return true
      },
      onTransportInvocation: () => order.push("boundary"),
    })

    expect(result).toEqual({ messageGuid: "sent-guid", chatGuid: expect.any(String) })
    expect(order).toEqual(["admission", "boundary", "fetch"])
  })

  it("rechecks delivery admission after route resolution and before transport invocation", async () => {
    const order: string[] = []
    global.fetch = vi.fn(async () => {
      order.push("fetch")
      return new Response(JSON.stringify({ data: { guid: "stale-guid" } }), { status: 200 })
    }) as typeof fetch
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
      { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
    )

    const error = await (client.sendText as any)({
      chat: dmChat,
      text: "must stay behind the final fence",
      beforeTransportInvocation: () => {
        order.push("admission")
        return false
      },
      onTransportInvocation: () => order.push("boundary"),
    }).catch((caught: unknown) => caught)

    expect(error).toMatchObject({
      name: "BlueBubblesSendError",
      httpStatus: null,
      errorCode: "admission_denied",
      transportInvoked: false,
    })
    expect(order).toEqual(["admission"])
  })

  it.each([300, 399, 400, 408, 409, 425, 429, 499, 500, 503])(
    "preserves HTTP %i as typed send-boundary evidence",
    async (status) => {
      global.fetch = vi.fn().mockResolvedValue(new Response("synthetic failure", { status })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )
      const onTransportInvocation = vi.fn()

      const error = await (client.sendText as any)({
        chat: dmChat,
        text: "typed boundary failure",
        onTransportInvocation,
      }).catch((caught: unknown) => caught)

      expect(onTransportInvocation).toHaveBeenCalledTimes(1)
      expect(error).toMatchObject({
        name: "BlueBubblesSendError",
        httpStatus: status,
        errorCode: `http_${status}`,
        transportInvoked: true,
      })
    },
  )

  it("preserves a malformed HTTP 2xx payload as typed invoked boundary evidence", async () => {
    global.fetch = vi.fn().mockResolvedValue(new Response("{not-json", { status: 200 })) as typeof fetch
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
      { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
    )
    const onTransportInvocation = vi.fn()

    const error = await (client.sendText as any)({
      chat: dmChat,
      text: "malformed boundary response",
      onTransportInvocation,
    }).catch((caught: unknown) => caught)

    expect(onTransportInvocation).toHaveBeenCalledTimes(1)
    expect(error).toMatchObject({
      name: "BlueBubblesSendError",
      httpStatus: 200,
      errorCode: "malformed_response",
      transportInvoked: true,
    })
  })

  it.each([
    ["timeout", Object.assign(new Error("timed out"), { name: "TimeoutError" }), "timeout"],
    ["abort", Object.assign(new Error("aborted"), { name: "AbortError" }), "abort"],
    ["socket", new TypeError("socket closed"), "socket"],
    ["generic transport", new Error("transport closed"), "transport_error"],
  ] as const)("preserves an invoked %s exception as typed boundary evidence", async (_label, rejection, errorCode) => {
    global.fetch = vi.fn().mockRejectedValue(rejection) as typeof fetch
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
      { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
    )
    const onTransportInvocation = vi.fn()

    const error = await (client.sendText as any)({
      chat: dmChat,
      text: "typed boundary exception",
      onTransportInvocation,
    }).catch((caught: unknown) => caught)

    expect(onTransportInvocation).toHaveBeenCalledTimes(1)
    expect(error).toMatchObject({
      name: "BlueBubblesSendError",
      httpStatus: null,
      errorCode,
      transportInvoked: true,
    })
  })

  it("supports plain sends and root-level message guid responses", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ guid: "root-guid" }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local/",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.sendText({
      chat: {
        chatGuid: "any;+;group-guid",
        chatIdentifier: "group-guid",
        displayName: "Book club",
        isGroup: true,
        sessionKey: "chat:any;+;group-guid",
        sendTarget: { kind: "chat_guid", value: "any;+;group-guid" },
      },
      text: "plain send",
    })

    expect(result).toEqual({ messageGuid: "root-guid", chatGuid: expect.any(String) })
    const request = JSON.parse((global.fetch as any).mock.calls[0][1].body)
    expect(request).not.toHaveProperty("method")
    expect(request).not.toHaveProperty("selectedMessageGuid")
  })

  it("uses a caller-owned tempGuid when durable outbound state reserved one before send", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await client.sendText({
      chat: dmChat,
      text: "durably reserved send",
      tempGuid: "temp-from-ledger",
    })

    const request = JSON.parse((global.fetch as any).mock.calls[0][1].body)
    expect(request.tempGuid).toBe("temp-from-ledger")
  })

  it("composes caller cancellation into the BlueBubbles send request signal", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )
    const controller = new AbortController()

    await client.sendText({
      chat: dmChat,
      text: "deadline-bound send",
      signal: controller.signal,
    })

    const requestSignal = (global.fetch as any).mock.calls[0][1].signal as AbortSignal
    expect(requestSignal).toBeInstanceOf(AbortSignal)
    expect(requestSignal.aborted).toBe(false)
    controller.abort(new Error("restricted deadline elapsed"))
    expect(requestSignal.aborted).toBe(true)
  })

  it("edits outbound messages through the BlueBubbles edit endpoint", async () => {
    global.fetch = vi.fn().mockResolvedValue(new Response("", { status: 200 })) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.editMessage({
        messageGuid: "sent-guid",
        text: "  updated text  ",
      }),
    ).resolves.toBeUndefined()

    expect(global.fetch).toHaveBeenCalledWith(
      "http://bluebubbles.local/api/v1/message/sent-guid/edit?password=secret-token",
      expect.objectContaining({
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          editedMessage: "updated text",
          backwardsCompatibilityMessage: "Edited to: updated text",
          partIndex: 0,
        }),
        signal: expect.any(AbortSignal),
      }),
    )
  })

  it("supports explicit backwards-compatibility text and part indexes for edits", async () => {
    global.fetch = vi.fn().mockResolvedValue(new Response("", { status: 200 })) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await client.editMessage({
      messageGuid: "sent-guid",
      text: "updated text",
      backwardsCompatibilityMessage: "compat text",
      partIndex: 2,
    })

    expect(JSON.parse((global.fetch as any).mock.calls[0][1].body)).toEqual({
      editedMessage: "updated text",
      backwardsCompatibilityMessage: "compat text",
      partIndex: 2,
    })
  })

  it("rejects empty edit message ids and bodies before calling fetch", async () => {
    global.fetch = vi.fn() as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.editMessage({ messageGuid: "   ", text: "updated" })).rejects.toThrow(
      "BlueBubbles edit requires messageGuid.",
    )
    await expect(client.editMessage({ messageGuid: "sent-guid", text: "   " })).rejects.toThrow(
      "BlueBubbles edit requires non-empty text.",
    )
    expect(global.fetch).not.toHaveBeenCalled()
  })

  it("marks chats as read and toggles typing through the BlueBubbles chat endpoints", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(new Response("", { status: 200 }))
      .mockResolvedValueOnce(new Response("", { status: 200 }))
      .mockResolvedValueOnce(new Response("", { status: 200 })) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.markChatRead(dmChat)).resolves.toBeUndefined()
    await expect(client.setTyping(dmChat, true)).resolves.toBeUndefined()
    await expect(client.setTyping(dmChat, false)).resolves.toBeUndefined()

    expect(global.fetch).toHaveBeenNthCalledWith(
      1,
      "http://bluebubbles.local/api/v1/chat/any%3B-%3Bowner%40example.test/read?password=secret-token",
      expect.objectContaining({ method: "POST", signal: expect.any(AbortSignal) }),
    )
    expect(global.fetch).toHaveBeenNthCalledWith(
      2,
      "http://bluebubbles.local/api/v1/chat/any%3B-%3Bowner%40example.test/typing?password=secret-token",
      expect.objectContaining({ method: "POST", signal: expect.any(AbortSignal) }),
    )
    expect(global.fetch).toHaveBeenNthCalledWith(
      3,
      "http://bluebubbles.local/api/v1/chat/any%3B-%3Bowner%40example.test/typing?password=secret-token",
      expect.objectContaining({ method: "DELETE", signal: expect.any(AbortSignal) }),
    )
  })

  it("combines caller cancellation with typing and read request timeouts", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValue(new Response("", { status: 200 })) as typeof fetch
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )
    const readController = new AbortController()
    const typingController = new AbortController()

    await client.markChatRead(dmChat, readController.signal)
    await client.setTyping(dmChat, true, typingController.signal)
    const readSignal = vi.mocked(global.fetch).mock.calls[0]?.[1]?.signal
    const typingSignal = vi.mocked(global.fetch).mock.calls[1]?.[1]?.signal
    readController.abort(new Error("read superseded"))
    typingController.abort(new Error("typing superseded"))

    expect(readSignal?.aborted).toBe(true)
    expect(typingSignal?.aborted).toBe(true)
  })

  it("surfaces edit, typing, and read transport errors with response details", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(new Response("edit nope", { status: 500 }))
      .mockResolvedValueOnce(new Response("typing nope", { status: 502 }))
      .mockResolvedValueOnce(new Response("read nope", { status: 503 })) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.editMessage({ messageGuid: "sent-guid", text: "updated" })).rejects.toThrow(
      "BlueBubbles edit failed (500): edit nope",
    )
    await expect(client.setTyping(dmChat, true)).rejects.toThrow(
      "BlueBubbles typing failed (502): typing nope",
    )
    await expect(client.markChatRead(dmChat)).rejects.toThrow(
      "BlueBubbles read failed (503): read nope",
    )
  })

  it("falls back to unknown when edit, typing, or read error bodies cannot be read", async () => {
    const unreadable = (status: number) => ({
      ok: false,
      status,
      text: vi.fn().mockRejectedValue(new Error("body stream gone")),
    })
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(unreadable(500))
      .mockResolvedValueOnce(unreadable(502))
      .mockResolvedValueOnce(unreadable(503)) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.editMessage({ messageGuid: "sent-guid", text: "updated" })).rejects.toThrow(
      "BlueBubbles edit failed (500): unknown",
    )
    await expect(client.setTyping(dmChat, true)).rejects.toThrow(
      "BlueBubbles typing failed (502): unknown",
    )
    await expect(client.markChatRead(dmChat)).rejects.toThrow(
      "BlueBubbles read failed (503): unknown",
    )
  })

  it("no-ops typing and read operations when no chat guid can be resolved", async () => {
    global.fetch = vi.fn() as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const unresolvedChat = {
      isGroup: false,
      sessionKey: "chat_identifier:missing",
      sendTarget: { kind: "chat_identifier", value: "missing" } as const,
    }

    await expect(client.setTyping(unresolvedChat, true)).resolves.toBeUndefined()
    await expect(client.markChatRead(unresolvedChat)).resolves.toBeUndefined()
    expect(global.fetch).not.toHaveBeenCalled()
  })

  it("rejects empty text and missing routable chat identity before calling fetch", async () => {
    global.fetch = vi.fn() as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.sendText({
        chat: {
          chatGuid: "any;-;owner@example.test",
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat:any;-;owner@example.test",
          sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        },
        text: "   ",
      }),
    ).rejects.toThrow("non-empty text")

    await expect(
      client.sendText({
        chat: {
          isGroup: false,
          sessionKey: "chat_identifier:unknown",
          sendTarget: { kind: "chat_identifier", value: "unknown" },
        },
        text: "hello",
      }),
    ).rejects.toThrow("requires chat.chatGuid")
    await expect(
      client.sendText({
        chat: {
          isGroup: false,
          sessionKey: "chat_identifier:unknown",
          sendTarget: { kind: "chat_identifier", value: "unknown" },
        },
        text: "hello",
      }),
    ).rejects.toMatchObject({ name: "BlueBubblesSendError", errorCode: "chat_unresolved", transportInvoked: false })

    expect(global.fetch).not.toHaveBeenCalled()
  })

  it("resolves identifier-only chats to a chatGuid before sending", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            data: [
              {
                guid: "any;-;owner@example.test",
                chatIdentifier: "owner@example.test",
              },
            ],
          }),
          { status: 200 },
        ),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ data: { guid: "resolved-guid" } }), { status: 200 }),
      ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.sendText({
      chat: {
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat_identifier:owner@example.test",
        sendTarget: { kind: "chat_identifier", value: "owner@example.test" },
      },
      text: "hello from identifier",
    })

    expect(result).toEqual({ messageGuid: "resolved-guid", chatGuid: "any;-;owner@example.test" })
    expect(global.fetch).toHaveBeenNthCalledWith(
      1,
      "http://bluebubbles.local/api/v1/chat/query?password=secret-token",
      expect.objectContaining({
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          limit: 500,
          offset: 0,
          with: ["participants"],
        }),
      }),
    )
    expect(global.fetch).toHaveBeenNthCalledWith(
      2,
      "http://bluebubbles.local/api/v1/message/text?password=secret-token",
      expect.objectContaining({
        method: "POST",
        body: expect.any(String),
      }),
    )
    const sendBody = JSON.parse((global.fetch as any).mock.calls[1][1].body)
    expect(sendBody.chatGuid).toBe("any;-;owner@example.test")
  })

  it("can recover chat identifiers from guid-only chat query rows", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify([
            {
              guid: "any;-;owner@example.test",
            },
          ]),
          { status: 200 },
        ),
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ guid: "guid-only-result" }), { status: 200 }),
      ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.sendText({
      chat: {
        chatIdentifier: "owner@example.test",
        isGroup: false,
        sessionKey: "chat_identifier:owner@example.test",
        sendTarget: { kind: "chat_identifier", value: "owner@example.test" },
      },
      text: "guid fallback",
    })

    expect(result).toEqual({ messageGuid: "guid-only-result", chatGuid: expect.any(String) })
  })

  it("treats malformed guid-only chat query rows as unresolved routing", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify([
            {
              guid: "chat-guid-only",
            },
          ]),
          { status: 200 },
        ),
      ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.sendText({
        chat: {
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat_identifier:owner@example.test",
          sendTarget: { kind: "chat_identifier", value: "owner@example.test" },
        },
        text: "bad guid shape",
      }),
    ).rejects.toThrow("requires chat.chatGuid")
  })

  it("treats empty identifiers embedded in chat guids as unresolved routing", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify([
            {
              guid: "any;-;",
            },
          ]),
          { status: 200 },
        ),
      ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.sendText({
        chat: {
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat_identifier:owner@example.test",
          sendTarget: { kind: "chat_identifier", value: "owner@example.test" },
        },
        text: "empty guid identifier",
      }),
    ).rejects.toThrow("requires chat.chatGuid")
  })

  it("fails clearly when identifier-only routing cannot be resolved", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ data: [{ identifier: "someone-else" }, {}] }), { status: 200 }),
      ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.sendText({
        chat: {
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat_identifier:owner@example.test",
          sendTarget: { kind: "chat_identifier", value: "owner@example.test" },
        },
        text: "still needs routing",
      }),
    ).rejects.toThrow("requires chat.chatGuid")
  })

  it("treats invalid chat-query payloads as unresolved routing instead of crashing", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ data: { guid: "not-an-array" } }), { status: 200 }),
      ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.sendText({
        chat: {
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat_identifier:owner@example.test",
          sendTarget: { kind: "chat_identifier", value: "owner@example.test" },
        },
        text: "bad payload",
      }),
    ).rejects.toThrow("requires chat.chatGuid")
  })

  it("fails clearly when identifier lookup returns an HTTP error", async () => {
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(new Response("no query access", { status: 503 })) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.sendText({
        chat: {
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat_identifier:owner@example.test",
          sendTarget: { kind: "chat_identifier", value: "owner@example.test" },
        },
        text: "query failed",
      }),
    ).rejects.toThrow("requires chat.chatGuid")
  })

  it("surfaces BlueBubbles send errors with response details", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response("private api required", { status: 403 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.sendText({
        chat: {
          chatGuid: "any;-;owner@example.test",
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat:any;-;owner@example.test",
          sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        },
        text: "hello",
      }),
    ).rejects.toThrow("BlueBubbles send failed (403): private api required")
  })

  it("distinguishes empty or guid-less responses from malformed JSON and repairs events as passthrough", async () => {
    const responses = [
      new Response("", { status: 200 }),
      new Response("not-json", { status: 200 }),
      new Response(JSON.stringify({ data: {} }), { status: 200 }),
    ]
    global.fetch = vi.fn().mockImplementation(async () => responses.shift()!) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.sendText({ chat: dmChat, text: "hello once" })).resolves.toEqual({ messageGuid: undefined, chatGuid: expect.any(String) })
    await expect(client.sendText({ chat: dmChat, text: "hello twice" })).rejects.toMatchObject({
      name: "BlueBubblesSendError",
      httpStatus: 200,
      errorCode: "malformed_response",
      transportInvoked: true,
    })
    await expect(client.sendText({ chat: dmChat, text: "hello thrice" })).resolves.toEqual({ messageGuid: undefined, chatGuid: expect.any(String) })

    const event = {
      kind: "message" as const,
      eventType: "new-message",
      messageGuid: "msg-1",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle" as const,
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "hi",
      textForAgent: "hi",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: false,
    }

    await expect(client.repairEvent(event)).resolves.toBe(event)
  })

  it("probes upstream availability through the BlueBubbles message count endpoint", async () => {
    global.fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: { total: 42 } }), { status: 200 })) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.checkHealth()).resolves.toBeUndefined()
    expect(global.fetch).toHaveBeenCalledWith(
      "http://bluebubbles.local/api/v1/message/count?password=secret-token",
      expect.objectContaining({
        method: "GET",
        signal: expect.any(AbortSignal),
      }),
    )
  })

  it("surfaces upstream health probe failures with the response body when BlueBubbles is unreachable", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response("connection refused", { status: 503 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.checkHealth()).rejects.toThrow(
      "BlueBubbles upstream returned HTTP 503 at http://bluebubbles.local. Check the BlueBubbles app/server logs and confirm the upstream API is healthy. Raw error: connection refused",
    )
  })

  it("falls back to an unknown reason when BlueBubbles health probe responses cannot be read", async () => {
    global.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 502,
      text: vi.fn().mockRejectedValue(new Error("socket closed")),
    }) as unknown as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.checkHealth()).rejects.toThrow(
      "BlueBubbles upstream returned HTTP 502 at http://bluebubbles.local. Check the BlueBubbles app/server logs and confirm the upstream API is healthy. Raw error: unknown",
    )
  })

  it("surfaces network health probe failures with an actionable serverUrl fix path", async () => {
    global.fetch = vi.fn().mockRejectedValue(new Error("fetch failed")) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.checkHealth()).rejects.toThrow(
      "Cannot reach BlueBubbles at http://bluebubbles.local. Check `bluebubbles.serverUrl`, confirm the BlueBubbles app/API is running, and verify this machine can reach it. Raw error: fetch failed",
    )
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_healthcheck_error",
      meta: expect.objectContaining({
        serverUrl: "http://bluebubbles.local",
        reason: "fetch failed",
        classification: "network-error",
      }),
    }))
  })

  it("surfaces auth health probe failures with a password fix path", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response("unauthorized", { status: 401 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.checkHealth()).rejects.toThrow(
      "BlueBubbles auth failed at http://bluebubbles.local (HTTP 401). Check this machine's BlueBubbles attachment with `ouro connect bluebubbles --agent <agent>` and confirm the server accepts the password. Raw error: unauthorized",
    )
  })

  it("queries recent upstream messages through the BlueBubbles message query endpoint", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({
        data: [
          {
            guid: "recent-guid",
            text: "you missed this while bluebubbles was down",
            dateCreated: 1772949155000,
            isFromMe: false,
            handle: { address: "owner@example.test" },
            chats: [{ guid: "any;-;owner@example.test", chatIdentifier: "owner@example.test" }],
          },
        ],
      }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.listRecentMessages?.({ limit: 250, offset: -1 })

    expect(global.fetch).toHaveBeenCalledWith(
      "http://bluebubbles.local/api/v1/message/query?password=secret-token",
      expect.objectContaining({
        method: "POST",
        headers: { "Content-Type": "application/json" },
        signal: expect.any(AbortSignal),
      }),
    )
    expect(JSON.parse((global.fetch as any).mock.calls[0][1].body)).toEqual({
      limit: 100,
      offset: 0,
      sort: "DESC",
      with: ["chats", "attachments", "payloadData", "messageSummaryInfo"],
    })
    expect(result).toEqual([
      expect.objectContaining({
        kind: "message",
        messageGuid: "recent-guid",
        textForAgent: "you missed this while bluebubbles was down",
      }),
    ])
  })

  it("queries chat-scoped upstream messages before an anchor timestamp", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({
        data: [
          {
            guid: "same-chat-guid",
            text: "context from this exact chat",
            dateCreated: 1772949155000,
            isFromMe: true,
            handle: { address: "slugger@example.com" },
            chats: [{ guid: "any;-;owner@example.test", chatIdentifier: "owner@example.test" }],
          },
        ],
      }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.listRecentMessages?.({
      chatGuid: "any;-;owner@example.test",
      beforeTimestamp: 1772949200000,
      limit: 40,
    })

    expect(JSON.parse((global.fetch as any).mock.calls[0][1].body)).toEqual({
      limit: 40,
      offset: 0,
      sort: "DESC",
      chatGuid: "any;-;owner@example.test",
      before: 1772949200000,
      with: ["chats", "attachments", "payloadData", "messageSummaryInfo"],
    })
    expect(result).toEqual([
      expect.objectContaining({
        messageGuid: "same-chat-guid",
        fromMe: true,
        textForAgent: "context from this exact chat",
      }),
    ])
  })

  it("returns anchor-query verification metadata without issuing a second request", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({
        data: [
          {
            guid: "anchor-guid",
            text: "current request",
            dateCreated: 1772949200000,
            isFromMe: false,
            handle: { address: "owner@example.test" },
            chats: [{ guid: "any;-;owner@example.test", chatIdentifier: "owner@example.test" }],
          },
          { text: "malformed row without guid" },
          {
            guid: "prior-guid",
            text: "visible predecessor",
            dateCreated: 1772949155000,
            isFromMe: true,
            handle: { address: "shared-account@example.com" },
            chats: [{ guid: "any;-;owner@example.test", chatIdentifier: "owner@example.test" }],
          },
        ],
      }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.queryRecentMessagesWithMetadata?.({
      chatGuid: "any;-;owner@example.test",
      beforeTimestamp: 1772949200000,
      limit: 41,
      offset: 0,
    })

    expect(global.fetch).toHaveBeenCalledTimes(1)
    expect(JSON.parse((global.fetch as any).mock.calls[0][1].body)).toMatchObject({
      chatGuid: "any;-;owner@example.test",
      before: 1772949200000,
    })
    expect(JSON.parse((global.fetch as any).mock.calls[0][1].body)).not.toHaveProperty("beforeTimestamp")
    expect(result).toMatchObject({
      rawRowCount: 3,
      normalizedRowCount: 2,
      skippedRowCount: 1,
      request: {
        limit: 41,
        offset: 0,
        sort: "DESC",
        chatGuid: "any;-;owner@example.test",
        beforeTimestamp: 1772949200000,
      },
    })
    expect(result?.messages.map((event) => event.messageGuid)).toEqual(["anchor-guid", "prior-guid"])
  })

  it("marks raw rows without numeric causal timestamps as unverifiable before normalization", async () => {
    const futureAnchorTimestamp = Date.now() + 60_000
    const anchorRow = {
      guid: "future-anchor-guid",
      text: "current future-dated request",
      dateCreated: futureAnchorTimestamp,
      isFromMe: false,
      handle: { address: "owner@example.test" },
      chats: [{ guid: "any;-;owner@example.test", chatIdentifier: "owner@example.test" }],
    }
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({
        data: [
          anchorRow,
          {
            guid: "missing-timestamp-row",
            text: "must not become a predecessor via Date.now",
            isFromMe: true,
            chats: anchorRow.chats,
          },
          {
            guid: "string-timestamp-row",
            text: "must not become a predecessor via a numeric-looking string",
            dateCreated: String(futureAnchorTimestamp - 2_000),
            isFromMe: true,
            chats: anchorRow.chats,
          },
        ],
      }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const { normalizeBlueBubblesEvent } = await import("../../../senses/bluebubbles/model")
    const { buildBlueBubblesContextPacket } = await import("../../../senses/bluebubbles/context-packet")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )
    const query = await client.queryRecentMessagesWithMetadata?.({
      chatGuid: "any;-;owner@example.test",
      beforeTimestamp: futureAnchorTimestamp,
      limit: 41,
      offset: 0,
    })
    const anchor = normalizeBlueBubblesEvent({ type: "new-message", data: anchorRow })
    if (anchor.kind !== "message" || !query) throw new Error("test fixture did not produce a message query")

    expect(query.invalidCausalTimestampRowCount).toBe(2)
    await expect(buildBlueBubblesContextPacket({
      agentName: "slugger",
      client: { queryRecentMessagesWithMetadata: vi.fn().mockResolvedValue(query) },
      event: anchor,
    })).resolves.toBeNull()
  })

  it("queries recent messages by chat identifier when a chat guid is not available", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({
        data: [
          {
            guid: "identifier-chat-guid",
            text: "context from identifier route",
            dateCreated: 1772949155000,
            handle: { address: "slugger@example.com" },
            chats: [{ chatIdentifier: "owner@example.test" }],
          },
        ],
      }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.listRecentMessages?.({
      chatGuid: "   ",
      chatIdentifier: "  owner@example.test  ",
      limit: 40,
    })

    expect(JSON.parse((global.fetch as any).mock.calls[0][1].body)).toEqual({
      limit: 40,
      offset: 0,
      sort: "DESC",
      chatIdentifier: "owner@example.test",
      with: ["chats", "attachments", "payloadData", "messageSummaryInfo"],
    })
    expect(result).toEqual([
      expect.objectContaining({
        messageGuid: "identifier-chat-guid",
        textForAgent: "context from identifier route",
      }),
    ])
  })

  it("accepts BlueBubbles recent-message response wrapper variants", async () => {
    const responses = [
      { data: { messages: [{ guid: "messages-guid", text: "from data.messages" }] } },
      { data: { results: [{ guid: "results-guid", text: "from data.results" }] } },
      { messages: [{ guid: "root-messages-guid", text: "from root messages" }] },
      [{ guid: "root-array-guid", text: "from root array" }],
      { data: { nope: [] } },
    ].map((payload) => new Response(JSON.stringify(payload), { status: 200 }))
    responses.push(new Response("not-json", { status: 200 }))
    responses.push(new Response("", { status: 200 }))
    global.fetch = vi.fn()
      .mockResolvedValueOnce(responses[0])
      .mockResolvedValueOnce(responses[1])
      .mockResolvedValueOnce(responses[2])
      .mockResolvedValueOnce(responses[3])
      .mockResolvedValueOnce(responses[4])
      .mockResolvedValueOnce(responses[5])
      .mockResolvedValueOnce(responses[6]) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.listRecentMessages?.()).resolves.toEqual([
      expect.objectContaining({ messageGuid: "messages-guid" }),
    ])
    await expect(client.listRecentMessages?.()).resolves.toEqual([
      expect.objectContaining({ messageGuid: "results-guid" }),
    ])
    await expect(client.listRecentMessages?.()).resolves.toEqual([
      expect.objectContaining({ messageGuid: "root-messages-guid" }),
    ])
    await expect(client.listRecentMessages?.()).resolves.toEqual([
      expect.objectContaining({ messageGuid: "root-array-guid" }),
    ])
    await expect(client.listRecentMessages?.()).resolves.toEqual([])
    await expect(client.listRecentMessages?.()).resolves.toEqual([])
    await expect(client.listRecentMessages?.()).resolves.toEqual([])
  })

  it("skips unusable recent-message rows without failing the whole query", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({
        data: [
          { text: "missing guid" },
          { guid: "usable-guid", text: "still catch this" },
        ],
      }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.listRecentMessages?.()

    expect(result).toEqual([expect.objectContaining({ messageGuid: "usable-guid" })])
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_query_recent_skip",
      meta: expect.objectContaining({ reason: "BlueBubbles payload is missing data.guid" }),
    }))
  })

  it("stringifies non-Error recent-message normalization failures", async () => {
    vi.resetModules()
    vi.doMock("../../../senses/bluebubbles/model", async (importOriginal) => {
      const actual = await importOriginal<typeof import("../../../senses/bluebubbles/model")>()
      return {
        ...actual,
        normalizeBlueBubblesEvent: vi.fn(() => {
          throw "normalize string"
        }),
      }
    })
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({
        data: [
          { guid: "string-normalize-failure", text: "this row will throw" },
        ],
      }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.listRecentMessages?.()).resolves.toEqual([])
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_query_recent_skip",
      meta: expect.objectContaining({ reason: "normalize string" }),
    }))
  })

  it("surfaces recent-message query failures with response context", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response("query unavailable", { status: 503 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.listRecentMessages?.()).rejects.toThrow(
      "BlueBubbles recent message query failed (503): query unavailable",
    )
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_query_recent_error",
      meta: expect.objectContaining({ status: 503, reason: "query unavailable" }),
    }))
  })

  describe("listArrivalsAfter", () => {
    async function makeClient() {
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      return createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )
    }

    it("asks for rows past the cursor by ROWID and reads each one's arrival order, sent time and direction", async () => {
      global.fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({
        data: [
          { originalROWID: 30158, dateCreated: 1795807863063, isFromMe: false },
          { ROWID: 30159, dateCreated: 1795808323201, isFromMe: true },
          // A row without a ROWID is not an arrival; one without a sent time still holds its place.
          { dateCreated: 1795808323201 },
          { originalROWID: 30160, dateCreated: 0 },
        ],
      }), { status: 200 })) as typeof fetch
      const client = await makeClient()

      const arrivals = await client.listArrivalsAfter!({ afterRowId: 30157, throughRowId: 30257, limit: 100, offset: 200 })

      expect(global.fetch).toHaveBeenCalledWith(
        "http://bluebubbles.local/api/v1/message/query?password=secret-token",
        expect.objectContaining({ method: "POST", signal: expect.any(AbortSignal) }),
      )
      expect(JSON.parse((global.fetch as any).mock.calls[0][1].body)).toEqual({
        limit: 100,
        offset: 200,
        sort: "DESC",
        with: [],
        where: [
          { statement: "message.ROWID > :afterRowId", args: { afterRowId: 30157 } },
          { statement: "message.ROWID <= :throughRowId", args: { throughRowId: 30257 } },
        ],
      })
      expect(arrivals).toEqual([
        { rowId: 30158, sentAt: 1795807863063, fromMe: false },
        { rowId: 30159, sentAt: 1795808323201, fromMe: true },
        { rowId: 30160, sentAt: null, fromMe: false },
      ])
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.bluebubbles_arrivals_listed",
        meta: { afterRowId: 30157, throughRowId: 30257, rows: 4, arrivals: 3 },
      }))
    })

    it("asks for the newest rows when there is no cursor yet", async () => {
      global.fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: [] }), { status: 200 })) as typeof fetch
      const client = await makeClient()

      await expect(client.listArrivalsAfter!({ limit: 100, offset: 0 })).resolves.toEqual([])
      expect(JSON.parse((global.fetch as any).mock.calls[0][1].body)).toEqual({ limit: 100, offset: 0, sort: "DESC", with: [] })
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.bluebubbles_arrivals_listed",
        meta: { afterRowId: null, throughRowId: null, rows: 0, arrivals: 0 },
      }))
    })

    it("bounds only the top of the range when asked for rows up to a ROWID", async () => {
      global.fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: [] }), { status: 200 })) as typeof fetch
      const client = await makeClient()

      await client.listArrivalsAfter!({ throughRowId: 50, limit: 100, offset: 0 })
      expect(JSON.parse((global.fetch as any).mock.calls[0][1].body).where).toEqual([
        { statement: "message.ROWID <= :throughRowId", args: { throughRowId: 50 } },
      ])
    })

    it("fails with the server's reason, or unknown when the body cannot be read", async () => {
      global.fetch = vi.fn()
        .mockResolvedValueOnce(new Response("query unavailable", { status: 503 }))
        .mockResolvedValueOnce({ ok: false, status: 502, text: vi.fn().mockRejectedValue(new Error("body unreadable")) } as unknown as Response) as typeof fetch
      const client = await makeClient()

      await expect(client.listArrivalsAfter!({ afterRowId: 1, limit: 100, offset: 0 })).rejects.toThrow(
        "BlueBubbles arrival query failed (503): query unavailable",
      )
      await expect(client.listArrivalsAfter!({ afterRowId: 1, limit: 100, offset: 0 })).rejects.toThrow(
        "BlueBubbles arrival query failed (502): unknown",
      )
    })
  })

  it("surfaces recent-message query failures even when the response body cannot be read", async () => {
    global.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 502,
      text: vi.fn().mockRejectedValue(new Error("body unreadable")),
    } as unknown as Response) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(client.listRecentMessages?.()).rejects.toThrow(
      "BlueBubbles recent message query failed (502): unknown",
    )
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "senses.bluebubbles_query_recent_error",
      meta: expect.objectContaining({ status: 502, reason: "unknown" }),
    }))
  })

  it("promotes repaired state-only delivery mutations into inbound message events when the full message exists", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          data: {
            guid: "delivery-guid",
            text: "you missed this while the webhook path was sick",
            handle: {
              address: "owner@example.test",
              service: "iMessage",
            },
            isDelivered: true,
            dateDelivered: 1772949155000,
            chats: [
              {
                guid: "any;-;owner@example.test",
                style: 45,
                chatIdentifier: "owner@example.test",
                displayName: "",
              },
            ],
          },
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "delivery",
      messageGuid: "delivery-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      shouldNotifyAgent: false,
      textForAgent: "message marked as delivered",
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        kind: "message",
        messageGuid: "delivery-guid",
        textForAgent: "you missed this while the webhook path was sick",
        requiresRepair: false,
      }),
    )
  })

  it("keeps repaired state-only mutations as mutations when the fetched record still has no recoverable content", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          data: {
            guid: "delivery-guid",
            text: "",
            handle: {
              address: "owner@example.test",
              service: "iMessage",
            },
            chats: [
              {
                guid: "any;-;owner@example.test",
                style: 45,
                chatIdentifier: "owner@example.test",
                displayName: "",
              },
            ],
          },
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "delivery",
      messageGuid: "delivery-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      shouldNotifyAgent: false,
      textForAgent: "message marked as delivered",
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        kind: "message",
        eventType: "updated-message",
        textForAgent: "",
        requiresRepair: false,
      }),
    )
  })

  it("hydrates repairable OG-card messages by fetching the full BlueBubbles message record", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          data: {
            guid: "msg-og",
            text: "https://ouroboros.bot",
            handle: {
              address: "owner@example.test",
              service: "iMessage",
            },
            attachments: [
              {
                guid: "payload-guid",
                transferName: "preview.pluginPayloadAttachment",
                totalBytes: 1234,
              },
            ],
            balloonBundleId: "com.apple.messages.URLBalloonProvider",
            hasPayloadData: true,
            payloadData: [
              {
                title: "Ouroboros Bot",
                summary: "Agent harness for iMessage",
              },
            ],
            chats: [
              {
                guid: "any;-;owner@example.test",
                style: 45,
                chatIdentifier: "owner@example.test",
                displayName: "",
              },
            ],
          },
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "msg-og",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "https://ouroboros.bot",
      textForAgent: "https://ouroboros.bot\n[link preview attached]",
      attachments: [{ guid: "payload-guid", transferName: "preview.pluginPayloadAttachment" }],
      balloonBundleId: "com.apple.messages.URLBalloonProvider",
      hasPayloadData: true,
      requiresRepair: true,
    })

    expect(global.fetch).toHaveBeenCalledWith(
      expect.stringContaining("/api/v1/message/msg-og?"),
      expect.objectContaining({
        method: "GET",
        signal: expect.any(AbortSignal),
      }),
    )
    expect(result).toEqual(
      expect.objectContaining({
        kind: "message",
        messageGuid: "msg-og",
        requiresRepair: false,
      }),
    )
    expect(result.textForAgent).toContain("Ouroboros Bot")
    expect(result.textForAgent).toContain("Agent harness for iMessage")
  })

  it("returns an explicit fallback notice when repair fetch fails", async () => {
    global.fetch = vi.fn().mockRejectedValue(new Error("network down")) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "msg-audio",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "[audio attachment: Audio Message.mp3]",
      attachments: [{ guid: "audio-guid", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result.requiresRepair).toBe(false)
    expect(result.textForAgent).toContain("audio attachment")
    expect(result).toEqual(
      expect.objectContaining({
        repairNotice: expect.stringContaining("network down"),
      }),
    )
  })

  it("returns an explicit fallback notice when the repair endpoint returns an HTTP error", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response("missing private api helper", { status: 503 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "edit",
      messageGuid: "edit-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      shouldNotifyAgent: true,
      textForAgent: "edited message: newer text",
      requiresRepair: true,
    })

    expect(result.requiresRepair).toBe(false)
    expect(result).toEqual(
      expect.objectContaining({
        repairNotice: "BlueBubbles repair failed: missing private api helper",
      }),
    )
  })

  it("retries a 404 repair with the upper-case GUID that older captures lower-cased", async () => {
    const fetchMock = vi.fn(async (input: string | URL | Request) => {
      const url = String(input)
      if (url.includes("/api/v1/message/fe9bff1d-762f-4a21-9d2c-6c63e33e008a")) {
        return new Response(JSON.stringify({ status: 404, message: "Message does not exist!" }), { status: 404 })
      }
      return new Response(JSON.stringify({
        data: {
          guid: "FE9BFF1D-762F-4A21-9D2C-6C63E33E008A",
          text: "see, this is why i have trust issues lol",
          handle: { address: "owner@example.test", service: "iMessage" },
          isFromMe: false,
          chats: [{ guid: "any;-;owner@example.test", style: 45, chatIdentifier: "owner@example.test", displayName: "" }],
        },
      }), { status: 200 })
    })
    global.fetch = fetchMock as unknown as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
      { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "fe9bff1d-762f-4a21-9d2c-6c63e33e008a",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "see, this is why i have trust issues lol",
      textForAgent: "see, this is why i have trust issues lol",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(String(fetchMock.mock.calls[1]![0])).toContain("/api/v1/message/FE9BFF1D-762F-4A21-9D2C-6C63E33E008A")
    expect(result).toEqual(expect.objectContaining({
      kind: "message",
      messageGuid: "FE9BFF1D-762F-4A21-9D2C-6C63E33E008A",
      requiresRepair: false,
    }))
    expect(result.repairNotice).toBeUndefined()
  })

  it("falls back to HTTP status/unknown when the repair endpoint errors without a readable body", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response("", { status: 503 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "unsend",
      messageGuid: "unsend-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      shouldNotifyAgent: true,
      textForAgent: "unsent a message",
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        repairNotice: "BlueBubbles repair failed: HTTP 503",
      }),
    )
  })

  it("falls back to HTTP status/unknown when reading the repair error body throws", async () => {
    global.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 502,
      text: vi.fn().mockRejectedValue(new Error("no body")),
    }) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "delivery",
      messageGuid: "delivery-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      shouldNotifyAgent: false,
      textForAgent: "message marked as delivered",
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        repairNotice: "BlueBubbles repair failed: HTTP 502",
      }),
    )
  })

  it("returns an explicit fallback notice when the repair endpoint payload is unusable", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ data: { text: "missing guid" } }), { status: 200 }),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "broken-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "https://ouroboros.bot",
      textForAgent: "https://ouroboros.bot\n[link preview attached]",
      attachments: [{ guid: "payload-guid", transferName: "preview.pluginPayloadAttachment" }],
      balloonBundleId: "com.apple.messages.URLBalloonProvider",
      hasPayloadData: true,
      requiresRepair: true,
    })

    expect(result.requiresRepair).toBe(false)
    expect(result).toEqual(
      expect.objectContaining({
        repairNotice: "BlueBubbles repair failed: invalid message payload",
      }),
    )
  })

  it("marks repaired mutations as no longer requiring repair when fetch succeeds", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          data: {
            guid: "edit-guid",
            text: "edited version",
            handle: {
              address: "owner@example.test",
              service: "iMessage",
            },
            attachments: [],
            dateEdited: 1772949005000,
            chats: [
              {
                guid: "any;-;owner@example.test",
                style: 45,
                chatIdentifier: "owner@example.test",
                displayName: "",
              },
            ],
          },
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "mutation",
      eventType: "updated-message",
      mutationType: "edit",
      messageGuid: "edit-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      shouldNotifyAgent: true,
      textForAgent: "edited message: older version",
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        kind: "mutation",
        mutationType: "edit",
        requiresRepair: false,
      }),
    )
  })

  it("marks repaired non-balloon messages as no longer requiring repair without changing their text", async () => {
    const jpeg = await sharp({ create: { width: 8, height: 8, channels: 3, background: "blue" } }).jpeg().toBuffer()
    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            data: {
              guid: "image-guid",
              text: "",
              handle: {
                address: "owner@example.test",
                service: "iMessage",
              },
              attachments: [
                {
                  guid: "image-1",
                  mimeType: "image/jpeg",
                  transferName: "IMG_5045.heic.jpeg",
                  width: 600,
                  height: 800,
                },
              ],
              chats: [
                {
                  guid: "any;-;owner@example.test",
                  style: 45,
                  chatIdentifier: "owner@example.test",
                  displayName: "",
                },
              ],
            },
          }),
          { status: 200 },
        ),
      )
      .mockResolvedValueOnce(
        new Response(jpeg, {
          status: 200,
          headers: { "content-type": "image/jpeg" },
        }),
      ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "image-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "[image attachment: IMG_5045.heic.jpeg (600x800)]",
      attachments: [{ guid: "image-1", mimeType: "image/jpeg", transferName: "IMG_5045.heic.jpeg", width: 600, height: 800 }],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        kind: "message",
        requiresRepair: false,
        textForAgent: expect.stringContaining("attachment:bluebubbles:image-1"),
        inputPartsForAgent: [
          {
            type: "image_url",
            image_url: {
              url: `data:image/jpeg;base64,${jpeg.toString("base64")}`,
              detail: "auto",
            },
          },
        ],
      }),
    )
  })

  it("adds repaired voice-note transcripts to agent text when the provider cannot use raw audio", async () => {
    const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
      inputParts: [],
      transcriptAdditions: ["voice note (machine transcript; may mishear words): hello from audio"],
      notices: [],
    })
    vi.doMock("../../../senses/bluebubbles/media", () => ({
      hydrateBlueBubblesAttachments,
    }))

    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            data: {
              guid: "voice-guid",
              text: "",
              handle: {
                address: "owner@example.test",
                service: "iMessage",
              },
              attachments: [
                {
                  guid: "audio-1",
                  mimeType: "audio/mp3",
                  transferName: "Audio Message.mp3",
                },
              ],
              chats: [
                {
                  guid: "any;-;owner@example.test",
                  style: 45,
                  chatIdentifier: "owner@example.test",
                  displayName: "",
                },
              ],
            },
          }),
          { status: 200 },
        ),
      )
      .mockResolvedValueOnce(
        new Response(Buffer.from("audio-bytes"), {
          status: 200,
          headers: { "content-type": "audio/mpeg" },
        }),
      ) as typeof fetch

    vi.resetModules()
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "voice-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "[audio attachment: Audio Message.mp3]",
      attachments: [{ guid: "audio-1", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        kind: "message",
        requiresRepair: false,
        inputPartsForAgent: undefined,
        textForAgent: expect.stringContaining("[voice note (machine transcript; may mishear words): hello from audio]"),
      }),
    )
    expect(result.textForAgent).toContain("attachment:bluebubbles:audio-1")
    expect(hydrateBlueBubblesAttachments.mock.calls[0]?.[0]).toEqual([
      expect.objectContaining({ guid: "audio-1", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }),
    ])
    expect(hydrateBlueBubblesAttachments.mock.calls[0]?.[3]).toEqual(
      expect.objectContaining({ preferAudioInput: false }),
    )
  })

  it("keeps OpenAI Codex voice notes on the local-transcription path for the current Responses contract", async () => {
    const { loadAgentConfig } = await import("../../../heart/identity")
    vi.mocked(loadAgentConfig).mockReturnValue({ humanFacing: { provider: "openai-codex", model: "gpt-5.4" }, agentFacing: { provider: "openai-codex", model: "gpt-5.4" } } as any)
    const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
      inputParts: [],
      transcriptAdditions: ["voice note (machine transcript; may mishear words): hello from codex"],
      notices: [],
    })
    vi.doMock("../../../senses/bluebubbles/media", () => ({
      hydrateBlueBubblesAttachments,
    }))

    global.fetch = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            data: {
              guid: "voice-guid",
              text: "",
              handle: {
                address: "owner@example.test",
                service: "iMessage",
              },
              attachments: [
                {
                  guid: "audio-1",
                  mimeType: "audio/mp3",
                  transferName: "Audio Message.mp3",
                },
              ],
              chats: [
                {
                  guid: "any;-;owner@example.test",
                  style: 45,
                  chatIdentifier: "owner@example.test",
                  displayName: "",
                },
              ],
            },
          }),
          { status: 200 },
        ),
      )
      .mockResolvedValueOnce(
        new Response(Buffer.from("audio-bytes"), {
          status: 200,
          headers: { "content-type": "audio/mpeg" },
        }),
      ) as typeof fetch

    vi.resetModules()
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "voice-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "[audio attachment: Audio Message.mp3]",
      attachments: [{ guid: "audio-1", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        kind: "message",
        requiresRepair: false,
        textForAgent: expect.stringContaining("[voice note (machine transcript; may mishear words): hello from codex]"),
        inputPartsForAgent: undefined,
      }),
    )
    expect(result.textForAgent).toContain("attachment:bluebubbles:audio-1")
    expect(hydrateBlueBubblesAttachments).toHaveBeenCalledWith(
      [{ guid: "audio-1", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      expect.any(Object),
      expect.any(Object),
      expect.objectContaining({ preferAudioInput: false }),
    )
  })

  it("keeps MiniMax voice notes on the local-transcription path", async () => {
    const { loadAgentConfig } = await import("../../../heart/identity")
    vi.mocked(loadAgentConfig).mockReturnValue({ humanFacing: { provider: "minimax", model: "minimax-text-01" }, agentFacing: { provider: "minimax", model: "minimax-text-01" } } as any)
    const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
      inputParts: [],
      transcriptAdditions: ["voice note (machine transcript; may mishear words): hello from minimax"],
      notices: [],
    })
    vi.doMock("../../../senses/bluebubbles/media", () => ({
      hydrateBlueBubblesAttachments,
    }))

    global.fetch = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          data: {
            guid: "voice-guid",
            text: "",
            handle: {
              address: "owner@example.test",
              service: "iMessage",
            },
            attachments: [
              {
                guid: "audio-1",
                mimeType: "audio/mp3",
                transferName: "Audio Message.mp3",
              },
            ],
            chats: [
              {
                guid: "any;-;owner@example.test",
                style: 45,
                chatIdentifier: "owner@example.test",
                displayName: "",
              },
            ],
          },
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    vi.resetModules()
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "voice-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "[audio attachment: Audio Message.mp3]",
      attachments: [{ guid: "audio-1", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        kind: "message",
        requiresRepair: false,
        textForAgent: expect.stringContaining("[voice note (machine transcript; may mishear words): hello from minimax]"),
        inputPartsForAgent: undefined,
      }),
    )
    expect(result.textForAgent).toContain("attachment:bluebubbles:audio-1")
    expect(hydrateBlueBubblesAttachments).toHaveBeenCalledWith(
      [{ guid: "audio-1", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      expect.any(Object),
      expect.any(Object),
      expect.objectContaining({ preferAudioInput: false }),
    )
  })

  it("appends repair notices from hydrated media when no structured input is available", async () => {
    const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
      inputParts: [],
      transcriptAdditions: [],
      notices: ["attachment hydration failed for file.pdf: socket reset"],
    })
    vi.doMock("../../../senses/bluebubbles/media", () => ({
      hydrateBlueBubblesAttachments,
    }))

    global.fetch = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          data: {
            guid: "file-guid",
            text: "",
            handle: {
              address: "owner@example.test",
              service: "iMessage",
            },
            attachments: [
              {
                guid: "file-1",
                mimeType: "application/pdf",
                transferName: "file.pdf",
              },
            ],
            chats: [
              {
                guid: "any;-;owner@example.test",
                style: 45,
                chatIdentifier: "owner@example.test",
                displayName: "",
              },
            ],
          },
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    vi.resetModules()
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "file-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "[file attachment: file.pdf]",
      attachments: [{ guid: "file-1", mimeType: "application/pdf", transferName: "file.pdf" }],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        requiresRepair: false,
        inputPartsForAgent: undefined,
        textForAgent: expect.stringContaining("[attachment hydration failed for file.pdf: socket reset]"),
      }),
    )
    expect(result.textForAgent).toContain("attachment:bluebubbles:file-1")
  })

  it("appends hydrated media suffixes cleanly when the repaired agent text is empty", async () => {
    const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
      inputParts: [],
      transcriptAdditions: ["voice note (machine transcript; may mishear words): hello"],
      notices: [],
    })
    vi.doMock("../../../senses/bluebubbles/media", () => ({
      hydrateBlueBubblesAttachments,
    }))

    global.fetch = vi.fn().mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          data: {
            guid: "audio-guid",
            text: "",
            handle: {
              address: "owner@example.test",
              service: "iMessage",
            },
            attachments: [
              {
                guid: "audio-1",
                mimeType: "audio/mp3",
                transferName: "Audio Message.mp3",
              },
            ],
            chats: [
              {
                guid: "any;-;owner@example.test",
                style: 45,
                chatIdentifier: "owner@example.test",
                displayName: "",
              },
            ],
          },
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    vi.resetModules()
    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "audio-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "",
      attachments: [{ guid: "audio-1", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        requiresRepair: false,
        textForAgent: expect.stringContaining("[voice note (machine transcript; may mishear words): hello]"),
      }),
    )
    expect(result.textForAgent).toContain("attachment:bluebubbles:audio-1")
  })

  it("keeps generic OG-card fallback text when repair succeeds but no preview metadata is available", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          data: {
            guid: "msg-og-no-preview",
            text: "https://ouroboros.bot",
            handle: {
              address: "owner@example.test",
              service: "iMessage",
            },
            attachments: [
              {
                guid: "payload-guid",
                transferName: "preview.pluginPayloadAttachment",
                totalBytes: 1234,
              },
            ],
            balloonBundleId: "com.apple.messages.URLBalloonProvider",
            hasPayloadData: true,
            payloadData: [],
            chats: [
              {
                guid: "any;-;owner@example.test",
                style: 45,
                chatIdentifier: "owner@example.test",
                displayName: "",
              },
            ],
          },
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "msg-og-no-preview",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "https://ouroboros.bot",
      textForAgent: "https://ouroboros.bot\n[link preview attached]",
      attachments: [{ guid: "payload-guid", transferName: "preview.pluginPayloadAttachment" }],
      balloonBundleId: "com.apple.messages.URLBalloonProvider",
      hasPayloadData: true,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        requiresRepair: false,
        textForAgent: "https://ouroboros.bot\n[link preview attached]",
      }),
    )
  })

  it("accepts root-level repair payloads without a wrapping data envelope", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          guid: "root-level-guid",
          text: "plain repaired text",
          handle: {
            address: "owner@example.test",
            service: "iMessage",
          },
          attachments: [],
          chats: [
            {
              guid: "any;-;owner@example.test",
              style: 45,
              chatIdentifier: "owner@example.test",
              displayName: "",
            },
          ],
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "root-level-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "plain repaired text",
      textForAgent: "plain repaired text",
      attachments: [],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        messageGuid: "root-level-guid",
        requiresRepair: false,
        textForAgent: "plain repaired text",
      }),
    )
  })

  it("hydrates empty-text OG cards with preview metadata while capping noisy payload strings", async () => {
    global.fetch = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          guid: "root-level-preview-guid",
          text: "",
          handle: {
            address: "owner@example.test",
            service: "iMessage",
          },
          attachments: [
            {
              guid: "payload-guid",
              transferName: "preview.pluginPayloadAttachment",
            },
          ],
          balloonBundleId: "com.apple.messages.URLBalloonProvider",
          payloadData: [
            {
              title: "   ",
              summary: "One",
              subtitle: "Two",
              previewText: "Three",
              siteName: "Four",
              host: "Five",
            },
            {
              title: "Six",
            },
          ],
          chats: [
            {
              guid: "any;-;owner@example.test",
              style: 45,
              chatIdentifier: "owner@example.test",
              displayName: "",
            },
          ],
        }),
        { status: 200 },
      ),
    ) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "root-level-preview-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "[link preview attached]",
      attachments: [{ guid: "payload-guid", transferName: "preview.pluginPayloadAttachment" }],
      balloonBundleId: "com.apple.messages.URLBalloonProvider",
      hasPayloadData: true,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        requiresRepair: false,
        textForAgent: "[link preview: One — Two]",
      }),
    )
  })

  it("turns non-Error repair throws into explicit fallback notices too", async () => {
    global.fetch = vi.fn().mockRejectedValue("socket reset") as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    const result = await client.repairEvent({
      kind: "message",
      eventType: "new-message",
      messageGuid: "string-throw-guid",
      timestamp: 1,
      fromMe: false,
      sender: {
        provider: "imessage-handle",
        externalId: "owner@example.test",
        rawId: "owner@example.test",
        displayName: "owner@example.test",
      },
      chat: dmChat,
      text: "",
      textForAgent: "[audio attachment: Audio Message.mp3]",
      attachments: [{ guid: "audio-guid", mimeType: "audio/mp3", transferName: "Audio Message.mp3" }],
      hasPayloadData: false,
      requiresRepair: true,
    })

    expect(result).toEqual(
      expect.objectContaining({
        repairNotice: "BlueBubbles repair failed: socket reset",
      }),
    )
  })

  it("falls back to an unknown error body when reading the error response fails", async () => {
    global.fetch = vi.fn().mockResolvedValue({
      ok: false,
      status: 500,
      text: vi.fn().mockRejectedValue(new Error("no body")),
    }) as typeof fetch

    const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
    const client = createBlueBubblesClient(
      {
        serverUrl: "http://bluebubbles.local",
        password: "secret-token",
        accountId: "default",
      },
      {
        port: 18790,
        webhookPath: "/bluebubbles-webhook",
        requestTimeoutMs: 30000,
      },
    )

    await expect(
      client.sendText({
        chat: {
          chatGuid: "any;-;owner@example.test",
          chatIdentifier: "owner@example.test",
          isGroup: false,
          sessionKey: "chat:any;-;owner@example.test",
          sendTarget: { kind: "chat_guid", value: "any;-;owner@example.test" },
        },
        text: "hello",
      }),
    ).rejects.toThrow("BlueBubbles send failed (500): unknown")
  })

  describe("when macOS withdraws BlueBubbles' Automation consent for Messages", () => {
    const config = { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" }
    const channel = { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 }
    const file = { name: "menu.pdf", contentType: "application/pdf", bytes: Buffer.from("%PDF") }

    it("names the failure and says what a person must do, and records that sends are blocked", async () => {
      global.fetch = vi.fn(async () => new Response(AUTOMATION_DENIED_BODY, { status: 500 })) as typeof fetch
      const { createBlueBubblesClient, BlueBubblesSendError } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: "clawdbot" })

      const failure = await client.sendText({ chat: dmChat, text: "hello" }).catch((error: unknown) => error)

      expect(failure).toBeInstanceOf(BlueBubblesSendError)
      expect(failure).toMatchObject({ errorCode: "host_automation_denied", httpStatus: 500, transportInvoked: true })
      const message = (failure as Error).message
      expect(message).toContain("Not authorized to send Apple events to Messages (-1743)")
      expect(message).toContain("signed in to the \"clawdbot\" macOS account")
      expect(message).toContain("System Settings → Privacy & Security → Automation → BlueBubbles → Messages")
      expect(sendHealth.blocked).toHaveBeenCalledWith("slugger", { code: "host_automation_denied", detail: message }, undefined)
      expect(sendHealth.delivered).not.toHaveBeenCalled()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.bluebubbles_send_error",
        meta: expect.objectContaining({ errorCode: "host_automation_denied", status: 500 }),
      }))
    })

    it("names the account generically when none is declared", async () => {
      global.fetch = vi.fn(async () => new Response(AUTOMATION_DENIED_BODY, { status: 500 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: undefined })

      await expect(client.sendText({ chat: dmChat, text: "hello" })).rejects.toThrow("signed in to the macOS account BlueBubbles runs under")
    })

    it.each([
      ["a phone number ending in 1743", "call me at 555-1743"],
      ["a quote of this outage's error", "it said: 49:85: execution error: Not authorized to send Apple events to Messages. (-1743)"],
    ])("does not mistake %s in the echoed message body for the denial", async (_label, text) => {
      // BlueBubbles echoes the osascript command, message body included; only osascript's own last line is its error.
      const body = JSON.stringify({ status: 500, message: "Message Send Error", error: { type: "iMessage Error", message: `Command failed: osascript -e "send \\"${text}\\" to targetBuddy"\n12:40: execution error: Can’t get participant. (-1728)\n` } })
      global.fetch = vi.fn(async () => new Response(body, { status: 500 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: "clawdbot" })

      await expect(client.sendText({ chat: dmChat, text })).rejects.toMatchObject({ errorCode: "http_500" })
      expect(sendHealth.blocked).not.toHaveBeenCalled()
    })

    it("recognizes the denial in a plain-text error body too", async () => {
      global.fetch = vi.fn(async () => new Response("Command failed: osascript ...\n49:85: execution error: Not authorized to send Apple events to Messages. (-1743)", { status: 500 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: "clawdbot" })

      await expect(client.sendText({ chat: dmChat, text: "hello" })).rejects.toMatchObject({ errorCode: "host_automation_denied" })
    })

    it("records under the bundle the caller names", async () => {
      global.fetch = vi.fn(async () => new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", agentRoot: "/tmp/elsewhere/slugger.ouro", hostUsername: "clawdbot" })

      await client.sendText({ chat: dmChat, text: "hello" })

      expect(sendHealth.delivered).toHaveBeenCalledWith("slugger", "apple-script", "/tmp/elsewhere/slugger.ouro")
    })

    it("leaves other server errors as they were and records no block", async () => {
      global.fetch = vi.fn(async () => new Response("database is locked", { status: 500 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: "clawdbot" })

      await expect(client.sendText({ chat: dmChat, text: "hello" })).rejects.toMatchObject({ errorCode: "http_500" })
      expect(sendHealth.blocked).not.toHaveBeenCalled()
    })

    it("records a delivered send, which clears a recorded block", async () => {
      global.fetch = vi.fn(async () => new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: "clawdbot" })

      await client.sendText({ chat: dmChat, text: "hello" })

      expect(sendHealth.delivered).toHaveBeenCalledWith("slugger", "apple-script", undefined)
      expect(sendHealth.blocked).not.toHaveBeenCalled()
    })

    it("says a delivered text went through the Private API when it did, so an Automation denial is not taken as fixed", async () => {
      const verifier = await import("../../../senses/bluebubbles/host-account-verifier")
      vi.mocked(verifier.verifyBlueBubblesServerAccount).mockResolvedValueOnce({ privateApiReady: true })
      global.fetch = vi.fn(async () => new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")

      await createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: "clawdbot" }).sendText({ chat: dmChat, text: "hello" })

      expect(sendHealth.delivered).toHaveBeenCalledWith("slugger", "private-api", undefined)
    })

    it("records for the running agent when the client names none", async () => {
      global.fetch = vi.fn(async () => new Response(JSON.stringify({ data: { guid: "sent-guid" } }), { status: 200 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")

      await createBlueBubblesClient(config, channel).sendText({ chat: dmChat, text: "hello" })

      expect(sendHealth.delivered).toHaveBeenCalledWith("slugger", "apple-script", undefined)
    })

    it("records a delivered attachment, which clears a recorded block", async () => {
      global.fetch = vi.fn(async () => new Response("{}", { status: 200 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: "clawdbot" })

      await client.sendAttachment!({ chat: dmChat, file })

      expect(sendHealth.delivered).toHaveBeenCalledWith("slugger", "apple-script", undefined)
      expect(sendHealth.blocked).not.toHaveBeenCalled()
    })

    it("names an attachment refused for want of Automation consent, and records the block", async () => {
      global.fetch = vi.fn(async () => new Response(AUTOMATION_DENIED_BODY, { status: 500 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel, { agent: "slugger", hostUsername: "clawdbot" })

      const failure = await client.sendAttachment!({ chat: dmChat, file }).catch((error: unknown) => error as Error)
      expect(failure.message).toContain("Privacy & Security → Automation → BlueBubbles → Messages")
      // Attachments never go through the Private API, so the message must not suggest it spares them.
      expect(failure.message).toContain("attachments always do")
      expect(sendHealth.blocked).toHaveBeenCalledWith("slugger", expect.objectContaining({ code: "host_automation_denied" }), undefined)
    })
  })

  describe("react", () => {
    const config = { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" }
    const channel = { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 }

    it("sends one tapback to the chosen message", async () => {
      global.fetch = vi.fn(async () => new Response("{}", { status: 200 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      await createBlueBubblesClient(config, channel).react!({ chat: dmChat, messageGuid: "msg-1", reaction: "love" })
      const [url, init] = (global.fetch as any).mock.calls[0]
      expect(String(url)).toContain("/api/v1/message/react")
      expect(JSON.parse(init.body)).toEqual({ chatGuid: dmChat.chatGuid, selectedMessageGuid: "msg-1", reaction: "love", partIndex: 0 })
    })

    it("says when the server refuses or the chat can't be found", async () => {
      global.fetch = vi.fn(async () => new Response("private api off", { status: 500 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel)
      await expect(client.react!({ chat: dmChat, messageGuid: "msg-1", reaction: "like" })).rejects.toThrow("BlueBubbles reaction failed (500): private api off")
      global.fetch = vi.fn(async () => ({ ok: false, status: 500, text: async () => { throw new Error("gone") } })) as unknown as typeof fetch
      await expect(client.react!({ chat: dmChat, messageGuid: "msg-1", reaction: "like" })).rejects.toThrow("BlueBubbles reaction failed (500): unknown")
      await expect(client.react!({ chat: { ...dmChat, chatGuid: undefined, chatIdentifier: "" }, messageGuid: "msg-1", reaction: "like" }))
        .rejects.toThrow("BlueBubbles could not find this chat.")
    })
  })

  describe("sendAttachment", () => {
    const config = { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" }
    const channel = { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 }
    const file = { name: "menu.pdf", contentType: "application/pdf", bytes: Buffer.from("%PDF") }

    it("uploads the file into the chat as one attachment", async () => {
      global.fetch = vi.fn(async () => new Response("{}", { status: 200 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      await createBlueBubblesClient(config, channel).sendAttachment!({ chat: dmChat, file })
      const [url, init] = (global.fetch as any).mock.calls[0]
      expect(String(url)).toContain("/api/v1/message/attachment")
      const form = init.body as FormData
      expect(form.get("chatGuid")).toBe(dmChat.chatGuid)
      expect(form.get("name")).toBe("menu.pdf")
      expect(typeof form.get("tempGuid")).toBe("string")
      const attachment = form.get("attachment") as File
      expect(attachment.name).toBe("menu.pdf")
      expect(attachment.type).toBe("application/pdf")
      expect(Buffer.from(await attachment.arrayBuffer()).toString()).toBe("%PDF")
    })

    it("says when the server refuses or the chat can't be found", async () => {
      global.fetch = vi.fn(async () => new Response("too big", { status: 413 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(config, channel)
      await expect(client.sendAttachment!({ chat: dmChat, file })).rejects.toThrow("BlueBubbles attachment failed (413): too big")
      global.fetch = vi.fn(async () => ({ ok: false, status: 500, text: async () => { throw new Error("gone") } })) as unknown as typeof fetch
      await expect(client.sendAttachment!({ chat: dmChat, file })).rejects.toThrow("BlueBubbles attachment failed (500): unknown")
      await expect(client.sendAttachment!({ chat: { ...dmChat, chatGuid: undefined, chatIdentifier: "" }, file }))
        .rejects.toThrow("BlueBubbles could not find this chat.")
    })
  })

  describe("getRepliedMessage", () => {
    it.each([
      { kind: "the agent's own message", data: { text: " want it on your PocketBook? ", isFromMe: true }, want: { text: "want it on your PocketBook?", fromMe: true } },
      { kind: "someone else's message", data: { text: "add milk", isFromMe: false, handle: { address: "+15555550100" } }, want: { text: "add milk", fromMe: false, senderAddress: "+15555550100" } },
      { kind: "a message with no handle", data: { text: "hi" }, want: { text: "hi", fromMe: false } },
      { kind: "a message with only whitespace", data: { text: "   ", isFromMe: true }, want: null },
    ])("reads the words and sender of $kind (2026-10-29)", async ({ data, want }) => {
      global.fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data }), { status: 200 })) as typeof fetch
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      expect(await client.getRepliedMessage!("msg-guid-reply")).toEqual(want)
    })
  })

  describe("getServerMessage", () => {
    const client = async () => (await import("../../../senses/bluebubbles/client")).createBlueBubblesClient(
      { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
      { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
    )

    it("reads the server's own record of a message by GUID, with its chats", async () => {
      const fetchMock = vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: { guid: "m-1", text: "L7 2", handle: { address: "a@x.io", service: "iMessage" }, chats: [{ guid: "iMessage;-;a@x.io" }], dateCreated: 5 } }), { status: 200 }))
      global.fetch = fetchMock as typeof fetch
      expect(await (await client()).getServerMessage!("m-1")).toEqual({ guid: "m-1", text: "L7 2", sender: "a@x.io", service: "iMessage", chatGuids: ["iMessage;-;a@x.io"], dateCreated: 5 })
      expect(String(fetchMock.mock.calls[0][0])).toContain("/api/v1/message/m-1?")
    })

    it("returns null for a message the server doesn't hold, and throws on any other failure", async () => {
      global.fetch = vi.fn().mockResolvedValue(new Response("", { status: 404 })) as typeof fetch
      expect(await (await client()).getServerMessage!("m-9")).toBeNull()
      global.fetch = vi.fn().mockResolvedValue(new Response("", { status: 500 })) as typeof fetch
      await expect((await client()).getServerMessage!("m-9")).rejects.toThrow("the BlueBubbles server answered 500 for that message")
    })
  })

  describe("getMessageText", () => {
    it("returns text when API responds with valid payload", async () => {
      global.fetch = vi.fn().mockResolvedValue(
        new Response(JSON.stringify({ data: { text: "Hello from the thread" } }), { status: 200 }),
      ) as typeof fetch

      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const text = await client.getMessageText("msg-guid-123")
      expect(text).toBe("Hello from the thread")
    })

    it("returns null when API returns non-ok status", async () => {
      global.fetch = vi.fn().mockResolvedValue(
        new Response("Not Found", { status: 404 }),
      ) as typeof fetch

      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const text = await client.getMessageText("msg-guid-404")
      expect(text).toBeNull()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.bluebubbles_get_message_text_error",
      }))
    })

    it("returns null when payload is missing text field", async () => {
      global.fetch = vi.fn().mockResolvedValue(
        new Response(JSON.stringify({ data: { guid: "msg-guid-no-text" } }), { status: 200 }),
      ) as typeof fetch

      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const text = await client.getMessageText("msg-guid-no-text")
      expect(text).toBeNull()
    })

    it("returns null when fetch throws a non-Error value", async () => {
      global.fetch = vi.fn().mockRejectedValue("string rejection") as typeof fetch

      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const text = await client.getMessageText("msg-guid-string-err")
      expect(text).toBeNull()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.bluebubbles_get_message_text_error",
        meta: expect.objectContaining({ reason: "string rejection" }),
      }))
    })

    it("returns null when fetch throws (network error)", async () => {
      global.fetch = vi.fn().mockRejectedValue(new Error("Network error")) as typeof fetch

      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const text = await client.getMessageText("msg-guid-err")
      expect(text).toBeNull()
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.bluebubbles_get_message_text_error",
        meta: expect.objectContaining({ reason: "Network error" }),
      }))
    })

    it("returns null when text is empty after trimming", async () => {
      global.fetch = vi.fn().mockResolvedValue(
        new Response(JSON.stringify({ data: { text: "   " } }), { status: 200 }),
      ) as typeof fetch

      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const text = await client.getMessageText("msg-guid-empty")
      expect(text).toBeNull()
    })

    it("returns null when payload data is null (extractRepairData returns null)", async () => {
      global.fetch = vi.fn().mockResolvedValue(
        new Response("null", { status: 200 }),
      ) as typeof fetch

      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const text = await client.getMessageText("msg-guid-null-payload")
      expect(text).toBeNull()
    })

    it("returns null when data has no text property (not a string)", async () => {
      global.fetch = vi.fn().mockResolvedValue(
        new Response(JSON.stringify({ data: { text: 42 } }), { status: 200 }),
      ) as typeof fetch

      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      const text = await client.getMessageText("msg-guid-nonstring")
      expect(text).toBeNull()
    })
  })

  describe("warn-level promotion for B3 events", () => {
    it("senses.bluebubbles_repair_start emits at warn level", async () => {
      const { loadAgentConfig } = await import("../../../heart/identity")
      vi.mocked(loadAgentConfig).mockReturnValue({
        humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
        agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
      } as any)

      global.fetch = vi.fn().mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            data: {
              guid: "msg-warn-1",
              text: "hi",
              handle: { address: "owner@example.test", service: "iMessage" },
              attachments: [],
              chats: [
                {
                  guid: "any;-;owner@example.test",
                  style: 45,
                  chatIdentifier: "owner@example.test",
                  displayName: "",
                },
              ],
            },
          }),
          { status: 200 },
        ),
      ) as typeof fetch

      vi.resetModules()
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      await client.repairEvent({
        kind: "message",
        eventType: "new-message",
        messageGuid: "msg-warn-1",
        timestamp: 1,
        fromMe: false,
        sender: {
          provider: "imessage-handle",
          externalId: "owner@example.test",
          rawId: "owner@example.test",
          displayName: "owner@example.test",
        },
        chat: dmChat,
        text: "hi",
        textForAgent: "hi",
        attachments: [],
        hasPayloadData: false,
        requiresRepair: true,
      })

      const startEvent = emitNervesEvent.mock.calls.find(
        (c: unknown[]) => (c[0] as { event?: string }).event === "senses.bluebubbles_repair_start",
      )
      expect(startEvent).toBeDefined()
      expect((startEvent![0] as { level?: string }).level).toBe("warn")
    })

    it("senses.bluebubbles_repair_end emits at warn level", async () => {
      const { loadAgentConfig } = await import("../../../heart/identity")
      vi.mocked(loadAgentConfig).mockReturnValue({
        humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
        agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
      } as any)

      global.fetch = vi.fn().mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            data: {
              guid: "msg-warn-2",
              text: "hi",
              handle: { address: "owner@example.test", service: "iMessage" },
              attachments: [],
              chats: [
                {
                  guid: "any;-;owner@example.test",
                  style: 45,
                  chatIdentifier: "owner@example.test",
                  displayName: "",
                },
              ],
            },
          }),
          { status: 200 },
        ),
      ) as typeof fetch

      vi.resetModules()
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      await client.repairEvent({
        kind: "message",
        eventType: "new-message",
        messageGuid: "msg-warn-2",
        timestamp: 1,
        fromMe: false,
        sender: {
          provider: "imessage-handle",
          externalId: "owner@example.test",
          rawId: "owner@example.test",
          displayName: "owner@example.test",
        },
        chat: dmChat,
        text: "hi",
        textForAgent: "hi",
        attachments: [],
        hasPayloadData: false,
        requiresRepair: true,
      })

      const endEvent = emitNervesEvent.mock.calls.find(
        (c: unknown[]) => (c[0] as { event?: string }).event === "senses.bluebubbles_repair_end",
      )
      expect(endEvent).toBeDefined()
      expect((endEvent![0] as { level?: string }).level).toBe("warn")
    })

    it("senses.bluebubbles_event_normalized stays at info (NOT promoted to warn)", async () => {
      const { loadAgentConfig } = await import("../../../heart/identity")
      vi.mocked(loadAgentConfig).mockReturnValue({
        humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
        agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
      } as any)
      // Look for any event_normalized emit across all client tests; if any
      // such event surfaces in mocks during a routine create call, assert
      // its level is undefined or info (not warn).
      vi.resetModules()
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )
      const normalizedEvents = emitNervesEvent.mock.calls.filter(
        (c: unknown[]) =>
          (c[0] as { event?: string }).event === "senses.bluebubbles_event_normalized",
      )
      for (const ev of normalizedEvents) {
        const level = (ev[0] as { level?: string }).level
        expect(level === undefined || level === "info").toBe(true)
      }
    })
  })

  describe("VLM fallback wiring for image attachments", () => {
    function imageMessagePayload(guid: string) {
      return {
        data: {
          guid,
          text: "check this",
          handle: { address: "owner@example.test", service: "iMessage" },
          attachments: [{ guid: "img-1", mimeType: "image/png", transferName: "screenshot.png" }],
          chats: [
            {
              guid: "any;-;owner@example.test",
              style: 45,
              chatIdentifier: "owner@example.test",
              displayName: "",
            },
          ],
        },
      }
    }

    it("passes chatModel and vlmDescribe into hydrateBlueBubblesAttachments from loadAgentConfig", async () => {
      const { loadAgentConfig } = await import("../../../heart/identity")
      vi.mocked(loadAgentConfig).mockReturnValue({
        humanFacing: { provider: "minimax", model: "MiniMax-M2.5" },
        agentFacing: { provider: "minimax", model: "MiniMax-M2.5" },
      } as any)

      const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
        inputParts: [{ type: "text", text: "[image description: a cat]" }],
        transcriptAdditions: [],
        notices: [],
      })
      vi.doMock("../../../senses/bluebubbles/media", () => ({
        hydrateBlueBubblesAttachments,
      }))

      const minimaxVlmDescribe = vi.fn().mockResolvedValue("a cat")
      vi.doMock("../../../heart/providers/minimax-vlm", () => ({
        minimaxVlmDescribe,
      }))

      vi.doMock("../../../heart/provider-credentials", () => ({
        readProviderCredentialRecord: vi.fn(async () => ({
          ok: true,
          record: { credentials: { apiKey: "sk-test" }, config: {} },
        })),
      }))

      global.fetch = vi.fn().mockResolvedValueOnce(
        new Response(JSON.stringify(imageMessagePayload("img-msg")), { status: 200 }),
      ) as typeof fetch

      vi.resetModules()
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      await client.repairEvent({
        kind: "message",
        eventType: "new-message",
        messageGuid: "img-msg",
        timestamp: 1,
        fromMe: false,
        sender: {
          provider: "imessage-handle",
          externalId: "owner@example.test",
          rawId: "owner@example.test",
          displayName: "owner@example.test",
        },
        chat: dmChat,
        text: "check this",
        textForAgent: "check this",
        attachments: [{ guid: "img-1", mimeType: "image/png", transferName: "screenshot.png" }],
        hasPayloadData: true,
        requiresRepair: true,
      })

      expect(hydrateBlueBubblesAttachments).toHaveBeenCalledTimes(1)
      const depsArg = hydrateBlueBubblesAttachments.mock.calls[0][3] as {
        chatModel: string
        vlmDescribe: (params: {
          prompt: string
          imageDataUrl: string
          attachmentGuid?: string
          mimeType?: string
          chatModel?: string
        }) => Promise<string>
        userText?: string
      }
      expect(depsArg.chatModel).toBe("MiniMax-M2.5")
      expect(typeof depsArg.vlmDescribe).toBe("function")
      expect(depsArg.userText).toBe("check this")

      // Call the closure → it should invoke minimaxVlmDescribe with the bound apiKey/baseURL.
      const description = await depsArg.vlmDescribe({
        prompt: "p",
        imageDataUrl: "data:image/png;base64,xx",
        attachmentGuid: "img-1",
        mimeType: "image/png",
        chatModel: "MiniMax-M2.5",
      })
      expect(description).toBe("a cat")
      expect(minimaxVlmDescribe).toHaveBeenCalledTimes(1)
      const vlmCallArgs = minimaxVlmDescribe.mock.calls[0][0] as {
        apiKey: string
        baseURL: string
      }
      expect(vlmCallArgs.apiKey).toBe("sk-test")
      expect(vlmCallArgs.baseURL).toMatch(/api\.minimaxi\.chat\/v1/)

      vi.doUnmock("../../../senses/bluebubbles/media")
      vi.doUnmock("../../../heart/providers/minimax-vlm")
      vi.doUnmock("../../../heart/provider-credentials")
    })

    it("vlmDescribe refuses an unsupported configured model instead of borrowing the minimax key", async () => {
      const { loadAgentConfig } = await import("../../../heart/identity")
      vi.mocked(loadAgentConfig).mockReturnValue({
        humanFacing: { provider: "anthropic", model: "MiniMax-M2.5" },
        agentFacing: { provider: "anthropic", model: "MiniMax-M2.5" },
      } as any)

      const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
        inputParts: [],
        transcriptAdditions: [],
        notices: [],
      })
      vi.doMock("../../../senses/bluebubbles/media", () => ({
        hydrateBlueBubblesAttachments,
      }))

      const minimaxVlmDescribe = vi.fn().mockResolvedValue("a cat")
      vi.doMock("../../../heart/providers/minimax-vlm", () => ({
        minimaxVlmDescribe,
      }))

      vi.doMock("../../../heart/provider-credentials", () => ({
        readProviderCredentialRecord: vi.fn(async () => ({
          ok: true,
          record: { credentials: { apiKey: "sk-test" }, config: {} },
        })),
      }))

      global.fetch = vi.fn().mockResolvedValueOnce(
        new Response(JSON.stringify(imageMessagePayload("img-msg")), { status: 200 }),
      ) as typeof fetch

      vi.resetModules()
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      await client.repairEvent({
        kind: "message",
        eventType: "new-message",
        messageGuid: "img-msg",
        timestamp: 1,
        fromMe: false,
        sender: {
          provider: "imessage-handle",
          externalId: "owner@example.test",
          rawId: "owner@example.test",
          displayName: "owner@example.test",
        },
        chat: dmChat,
        text: "check this",
        textForAgent: "check this",
        attachments: [{ guid: "img-1", mimeType: "image/png", transferName: "screenshot.png" }],
        hasPayloadData: true,
        requiresRepair: true,
      })

      const depsArg = hydrateBlueBubblesAttachments.mock.calls[0][3] as {
        vlmDescribe: (params: {
          prompt: string
          imageDataUrl: string
          attachmentGuid?: string
          mimeType?: string
          chatModel?: string
        }) => Promise<string>
      }
      await expect(
        depsArg.vlmDescribe({
          prompt: "p",
          imageDataUrl: "data:image/png;base64,xx",
        }),
      ).rejects.toThrow(/does not support images/)
      expect(minimaxVlmDescribe).not.toHaveBeenCalled()

      vi.doUnmock("../../../senses/bluebubbles/media")
      vi.doUnmock("../../../heart/providers/minimax-vlm")
      vi.doUnmock("../../../heart/provider-credentials")
    })

    it("vlmDescribe closure throws AX-2 error when minimax credential is missing", async () => {
      const { loadAgentConfig } = await import("../../../heart/identity")
      vi.mocked(loadAgentConfig).mockReturnValue({
        humanFacing: { provider: "minimax", model: "MiniMax-M2.5" },
        agentFacing: { provider: "minimax", model: "MiniMax-M2.5" },
      } as any)

      const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
        inputParts: [],
        transcriptAdditions: [],
        notices: [],
      })
      vi.doMock("../../../senses/bluebubbles/media", () => ({
        hydrateBlueBubblesAttachments,
      }))

      const minimaxVlmDescribe = vi.fn()
      vi.doMock("../../../heart/providers/minimax-vlm", () => ({
        minimaxVlmDescribe,
      }))

      vi.doMock("../../../heart/provider-credentials", () => ({
        readProviderCredentialRecord: vi.fn(async () => ({
          ok: false,
          reason: "missing",
          poolPath: "vault:slugger:providers/*",
          error: "minimax credential missing",
        })),
      }))

      global.fetch = vi.fn().mockResolvedValueOnce(
        new Response(JSON.stringify(imageMessagePayload("img-msg")), { status: 200 }),
      ) as typeof fetch

      vi.resetModules()
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      await client.repairEvent({
        kind: "message",
        eventType: "new-message",
        messageGuid: "img-msg",
        timestamp: 1,
        fromMe: false,
        sender: {
          provider: "imessage-handle",
          externalId: "owner@example.test",
          rawId: "owner@example.test",
          displayName: "owner@example.test",
        },
        chat: dmChat,
        text: "check this",
        textForAgent: "check this",
        attachments: [{ guid: "img-1", mimeType: "image/png", transferName: "screenshot.png" }],
        hasPayloadData: true,
        requiresRepair: true,
      })

      const depsArg = hydrateBlueBubblesAttachments.mock.calls[0][3] as {
        vlmDescribe: (params: {
          prompt: string
          imageDataUrl: string
          attachmentGuid?: string
          mimeType?: string
          chatModel?: string
        }) => Promise<string>
      }
      await expect(
        depsArg.vlmDescribe({
          prompt: "p",
          imageDataUrl: "data:image/png;base64,xx",
        }),
      ).rejects.toThrow(/minimax.*has no credentials/)
      expect(minimaxVlmDescribe).not.toHaveBeenCalled()

      vi.doUnmock("../../../senses/bluebubbles/media")
      vi.doUnmock("../../../heart/providers/minimax-vlm")
      vi.doUnmock("../../../heart/provider-credentials")
    })

    it("VLM prompt userText defaults to empty string when data.text is not a string", async () => {
      const { loadAgentConfig } = await import("../../../heart/identity")
      vi.mocked(loadAgentConfig).mockReturnValue({
        humanFacing: { provider: "minimax", model: "MiniMax-M2.5" },
        agentFacing: { provider: "minimax", model: "MiniMax-M2.5" },
      } as any)

      const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
        inputParts: [],
        transcriptAdditions: [],
        notices: [],
      })
      vi.doMock("../../../senses/bluebubbles/media", () => ({
        hydrateBlueBubblesAttachments,
      }))

      vi.doMock("../../../heart/providers/minimax-vlm", () => ({
        minimaxVlmDescribe: vi.fn(),
      }))

      vi.doMock("../../../heart/provider-credentials", () => ({
        readProviderCredentialRecord: vi.fn(async () => ({
          ok: true,
          record: { credentials: { apiKey: "sk-test" }, config: {} },
        })),
      }))

      // data.text is a number (not a string) — the client should treat it as empty.
      global.fetch = vi.fn().mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            data: {
              guid: "img-non-string-text",
              text: 42, // explicitly not a string
              handle: { address: "owner@example.test", service: "iMessage" },
              attachments: [{ guid: "img-1", mimeType: "image/png", transferName: "pic.png" }],
              chats: [
                {
                  guid: "any;-;owner@example.test",
                  style: 45,
                  chatIdentifier: "owner@example.test",
                  displayName: "",
                },
              ],
            },
          }),
          { status: 200 },
        ),
      ) as typeof fetch

      vi.resetModules()
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      await client.repairEvent({
        kind: "message",
        eventType: "new-message",
        messageGuid: "img-non-string-text",
        timestamp: 1,
        fromMe: false,
        sender: {
          provider: "imessage-handle",
          externalId: "owner@example.test",
          rawId: "owner@example.test",
          displayName: "owner@example.test",
        },
        chat: dmChat,
        text: "",
        textForAgent: "",
        attachments: [{ guid: "img-1", mimeType: "image/png", transferName: "pic.png" }],
        hasPayloadData: true,
        requiresRepair: true,
      })

      const depsArg = hydrateBlueBubblesAttachments.mock.calls[0][3] as { userText: string }
      expect(depsArg.userText).toBe("")

      vi.doUnmock("../../../senses/bluebubbles/media")
      vi.doUnmock("../../../heart/providers/minimax-vlm")
      vi.doUnmock("../../../heart/provider-credentials")
    })

    it("vision-capable chat model: vlmDescribe closure is still passed but not called by hydration", async () => {
      const { loadAgentConfig } = await import("../../../heart/identity")
      vi.mocked(loadAgentConfig).mockReturnValue({
        humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
        agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
      } as any)

      const hydrateBlueBubblesAttachments = vi.fn().mockResolvedValue({
        inputParts: [{ type: "image_url", image_url: { url: "data:image/png;base64,xx", detail: "auto" } }],
        transcriptAdditions: [],
        notices: [],
      })
      vi.doMock("../../../senses/bluebubbles/media", () => ({
        hydrateBlueBubblesAttachments,
      }))

      vi.doMock("../../../heart/providers/minimax-vlm", () => ({
        minimaxVlmDescribe: vi.fn(),
      }))

      vi.doMock("../../../heart/provider-credentials", () => ({
        readProviderCredentialRecord: vi.fn(async () => ({
          ok: true,
          record: { credentials: { apiKey: "sk-test" }, config: {} },
        })),
      }))

      global.fetch = vi.fn().mockResolvedValueOnce(
        new Response(JSON.stringify(imageMessagePayload("img-msg")), { status: 200 }),
      ) as typeof fetch

      vi.resetModules()
      const { createBlueBubblesClient } = await import("../../../senses/bluebubbles/client")
      const client = createBlueBubblesClient(
        { serverUrl: "http://bluebubbles.local", password: "secret-token", accountId: "default" },
        { port: 18790, webhookPath: "/bluebubbles-webhook", requestTimeoutMs: 30000 },
      )

      await client.repairEvent({
        kind: "message",
        eventType: "new-message",
        messageGuid: "img-msg",
        timestamp: 1,
        fromMe: false,
        sender: {
          provider: "imessage-handle",
          externalId: "owner@example.test",
          rawId: "owner@example.test",
          displayName: "owner@example.test",
        },
        chat: dmChat,
        text: "check this",
        textForAgent: "check this",
        attachments: [{ guid: "img-1", mimeType: "image/png", transferName: "screenshot.png" }],
        hasPayloadData: true,
        requiresRepair: true,
      })

      const depsArg = hydrateBlueBubblesAttachments.mock.calls[0][3] as {
        chatModel: string
        vlmDescribe: unknown
      }
      expect(depsArg.chatModel).toBe("claude-opus-4-6")
      expect(typeof depsArg.vlmDescribe).toBe("function")

      vi.doUnmock("../../../senses/bluebubbles/media")
      vi.doUnmock("../../../heart/providers/minimax-vlm")
      vi.doUnmock("../../../heart/provider-credentials")
    })
  })
})
