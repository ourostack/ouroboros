import * as fs from "fs/promises"
import * as os from "os"
import * as path from "path"
import * as crypto from "node:crypto"
import { WebSocket, WebSocketServer } from "ws"
import { describe, expect, it, vi } from "vitest"
import { buildVoiceTranscript, closeTwilioPhoneBridgeServer } from "../../../senses/voice"
import { loadSession } from "../../../mind/context"
import * as mcp from "../../../repertoire/mcp-manager"
import { McpClient } from "../../../repertoire/mcp-client"
import { getChannelCapabilities } from "@ouro.bot/friends"
import { getToolsForChannel, resolveToolDefinition } from "../../../repertoire/tools"
import { baseToolDefinitions } from "../../../repertoire/tools-base"
import * as nerves from "../../../nerves/runtime"
import { voiceToolDefinitions } from "../../../repertoire/tools-voice"
import { parseDeclaredTools } from "../../../repertoire/mcp-declared-tools"
import { makeMcpView } from "../../repertoire/mcp-fixture"
import {
  computeOpenAIWebhookSignature,
  computeTwilioSignature,
  createTwilioOutboundCall,
  createTwilioPhoneBridge as createTwilioPhoneBridgeUnsigned,
  defaultTwilioRecordingDownloader,
  normalizeTwilioE164PhoneNumber,
  normalizeTwilioPhoneBasePath,
  normalizeTwilioPhoneConversationEngine,
  normalizeTwilioPhonePlaybackMode,
  normalizeTwilioPhoneTransportMode,
  openAISipWebhookPath,
  openAISipWebhookUrl,
  outboundCallAnsweredPrompt,
  readRecentTwilioOutboundCallJobs,
  resolveTwilioPhoneAgentRoot,
  TwilioMediaStreamSession,
  twilioOutboundCallAmdCallbackUrl,
  twilioOutboundCallJobPath,
  twilioOutboundCallStatusCallbackUrl,
  twilioOutboundCallWebhookUrl,
  startTwilioPhoneBridgeServer as startTwilioPhoneBridgeServerUnsigned,
  twilioPhoneWebhookUrl,
  twilioPhoneVoiceSessionKey,
  twilioRecordingMediaUrl,
  updateTwilioOutboundCallJob,
  validateTwilioSignature,
  writeTwilioOutboundCallJob,
} from "../../../senses/voice/twilio-phone"
import type { VoiceTtsService, VoiceTranscriber } from "../../../senses/voice"
import { PendingVoiceCalls, mintVoiceCallToken, newVoiceCallNonce, type VoiceCallIdentity } from "../../../senses/voice/call-auth"
import type { VoiceRunSenseTurn } from "../../../senses/voice/turn"
import { voiceUtterances } from "../../../senses/voice/utterances"


const TEST_TWILIO_AUTH_TOKEN = "twilio-test-auth-token"

interface BridgeTestContext {
  pending: PendingVoiceCalls
  options: { agentName: string; publicBaseUrl: string; twilioAuthToken?: string; conversationEngine?: string; outboundConversationEngine?: string }
}
const bridgeContexts = new WeakMap<object, BridgeTestContext>()
let lastBridge: object | undefined

function withTestCallAuth<T extends { twilioAuthToken?: string; pendingVoiceCalls?: PendingVoiceCalls }>(options: T): T {
  // Mutate in place: some tests install getters on the options they pass in.
  if (!("twilioAuthToken" in options)) options.twilioAuthToken = TEST_TWILIO_AUTH_TOKEN
  options.pendingVoiceCalls ??= new PendingVoiceCalls()
  return options
}

/** Sign Twilio webhook POSTs the way Twilio does, so route tests exercise the real signature check. */
function signingBridge<B extends { handle(request: { method: string; path: string; headers: Record<string, string | string[] | undefined>; body: string | Uint8Array | AsyncIterable<Uint8Array> }): Promise<unknown> }>(
  bridge: B,
  options: BridgeTestContext["options"] & { pendingVoiceCalls?: PendingVoiceCalls },
): B {
  bridgeContexts.set(bridge, { pending: options.pendingVoiceCalls!, options })
  lastBridge = bridge
  const handle = bridge.handle.bind(bridge)
  bridge.handle = (request) => {
    const token = options.twilioAuthToken?.trim()
    if (request.method.toUpperCase() !== "POST" || !token || "x-twilio-signature" in request.headers || "webhook-signature" in request.headers || (request.body !== undefined && typeof request.body !== "string")) {
      return handle(request)
    }
    const rawBody = (request.body as string | undefined) ?? ""
    const path = request.path.startsWith("/") ? request.path : `/${request.path}`
    const params: Record<string, string> = {}
    for (const [key, value] of new URLSearchParams(rawBody)) params[key] = value
    const signature = computeTwilioSignature({ authToken: token, url: new URL(path, options.publicBaseUrl).toString(), params })
    return handle({ ...request, headers: { ...request.headers, "x-twilio-signature": signature } })
  }
  return bridge
}

function createTwilioPhoneBridge(options: Parameters<typeof createTwilioPhoneBridgeUnsigned>[0]) {
  const prepared = withTestCallAuth(options)
  return signingBridge(createTwilioPhoneBridgeUnsigned(prepared), prepared as never)
}

async function startTwilioPhoneBridgeServer(options: Parameters<typeof startTwilioPhoneBridgeServerUnsigned>[0]) {
  const prepared = withTestCallAuth(options)
  const server = await startTwilioPhoneBridgeServerUnsigned(prepared)
  signingBridge(server.bridge, prepared as never)
  return server
}

/**
 * Build a Media Stream `start` message the way a real call produces one: the identity lives in the
 * server-side registry and the stream carries only a token. Legacy-style custom parameters are
 * translated into the recorded identity so these tests describe the call, not the wire.
 */
function startMessage(
  start: { streamSid: string; callSid: string; customParameters?: Record<string, string> },
  extra: { engine?: VoiceCallIdentity["engine"]; token?: (callSid: string) => string } = {},
): Record<string, unknown> {
  const context = bridgeContexts.get(lastBridge!)!
  const cp = start.customParameters ?? {}
  const direction = cp.Direction === "outbound" ? "outbound" : "inbound"
  const identity: VoiceCallIdentity = {
    callSid: start.callSid,
    agentName: context.options.agentName,
    direction,
    from: direction === "outbound" ? cp.Remote || cp.To || "" : cp.From ?? "",
    to: direction === "outbound" ? cp.Line || cp.From || "" : cp.To ?? "",
    ...(cp.OutboundId ? { outboundId: cp.OutboundId } : {}),
    ...(cp.FriendId ? { friendId: cp.FriendId } : {}),
    ...(cp.Reason ? { reason: cp.Reason } : {}),
    ...(cp.InitialAudio ? { initialAudio: cp.InitialAudio } : {}),
    ...(cp.GreetingJobId ? { greetingJobId: cp.GreetingJobId } : {}),
    engine: extra.engine ?? (context.options.conversationEngine === "openai-realtime" ? "openai-realtime" : "cascade"),
  }
  const nonce = newVoiceCallNonce()
  context.pending.record(identity, nonce)
  const token = mintVoiceCallToken({
    secret: context.options.twilioAuthToken!, purpose: "stream", agentName: identity.agentName, callSid: identity.callSid,
    direction, outboundId: identity.outboundId, nowMs: Date.now(), nonce,
  })
  return { event: "start", start: { streamSid: start.streamSid, callSid: start.callSid, customParameters: { OuroToken: token } } }
}

let sipCallCounter = 0

/**
 * SIP headers as the signed Twilio webhook would put them on the `<Sip>` URI: only the agent, the
 * CallSid and a token. The caller details travel in the server-side record.
 */
function sipHeaders(headers: Array<{ name: string; value: string }>, overrides: { callSid?: string; token?: string } = {}): Array<{ name: string; value: string }> {
  const context = bridgeContexts.get(lastBridge!)!
  const get = (name: string) => headers.find((header) => header.name.toLowerCase() === name.toLowerCase())?.value ?? ""
  const direction = get("X-Ouro-Direction") === "outbound" ? "outbound" : "inbound"
  const callSid = overrides.callSid ?? `CASIP${++sipCallCounter}`
  const identity: VoiceCallIdentity = {
    callSid, agentName: context.options.agentName, direction, from: get("X-Ouro-From"), to: get("X-Ouro-To"), engine: "openai-sip",
    ...(get("X-Ouro-Outbound-Id") ? { outboundId: get("X-Ouro-Outbound-Id") } : {}),
    ...(get("X-Ouro-Friend-Id") ? { friendId: get("X-Ouro-Friend-Id") } : {}),
    ...(get("X-Ouro-Reason") ? { reason: get("X-Ouro-Reason") } : {}),
  }
  const nonce = newVoiceCallNonce()
  context.pending.record(identity, nonce)
  const token = overrides.token ?? mintVoiceCallToken({
    secret: context.options.twilioAuthToken!, purpose: "sip", agentName: identity.agentName, callSid, direction,
    outboundId: identity.outboundId, from: identity.from, to: identity.to, nowMs: Date.now(), nonce,
  })
  return [
    { name: "X-Ouro-Agent", value: identity.agentName },
    { name: "X-Ouro-Call-Sid", value: callSid },
    { name: "X-Ouro-Call-Token", value: token },
  ]
}

function twimlToken(body: unknown): string {
  const match = String(body).match(/<Parameter name="OuroToken" value="([^"]+)"/)
  if (!match) throw new Error(`missing OuroToken in ${String(body)}`)
  return match[1]!
}

/** A `start` message for the stream a webhook's TwiML just invited, carrying only that TwiML's token. */
function startFromTwiml(body: unknown, start: { streamSid: string; callSid: string }): Record<string, unknown> {
  return { event: "start", start: { ...start, customParameters: { OuroToken: twimlToken(body) } } }
}

function formBody(values: Record<string, string>): string {
  const params = new URLSearchParams()
  for (const [key, value] of Object.entries(values)) {
    params.set(key, value)
  }
  return params.toString()
}

async function collectBridgeBody(body: string | Uint8Array | AsyncIterable<Uint8Array>): Promise<Buffer> {
  if (typeof body === "string") return Buffer.from(body)
  if (body instanceof Uint8Array) return Buffer.from(body)
  const chunks: Buffer[] = []
  for await (const chunk of body) {
    chunks.push(Buffer.from(chunk))
  }
  return Buffer.concat(chunks)
}

function firstPlayUrl(body: string | Uint8Array | AsyncIterable<Uint8Array>): string {
  const text = String(body)
  const match = text.match(/<Play>([^<]+)<\/Play>/)
  if (!match) throw new Error(`missing Play URL in ${text}`)
  return match[1]!.replace(/&amp;/g, "&")
}

function waitForSocketOpen(socket: WebSocket): Promise<void> {
  if (socket.readyState === WebSocket.OPEN) return Promise.resolve()
  return new Promise((resolve, reject) => {
    const cleanup = () => {
      socket.off("open", onOpen)
      socket.off("error", onError)
    }
    const onOpen = () => {
      cleanup()
      resolve()
    }
    const onError = (error: Error) => {
      cleanup()
      reject(error)
    }
    socket.once("open", onOpen)
    socket.once("error", onError)
  })
}

function waitForSocketMessage(socket: WebSocket): Promise<Record<string, unknown>> {
  return new Promise((resolve, reject) => {
    socket.once("message", (raw) => {
      try {
        resolve(JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>)
      } catch (error) {
        reject(error)
      }
    })
    socket.once("error", reject)
  })
}

function waitForSocketClose(socket: WebSocket): Promise<void> {
  return new Promise((resolve, reject) => {
    if (socket.readyState === WebSocket.CLOSED) {
      resolve()
      return
    }
    socket.once("close", () => resolve())
    socket.once("error", reject)
  })
}

function collectSocketMessages(socket: WebSocket): Record<string, unknown>[] {
  const messages: Record<string, unknown>[] = []
  socket.on("message", (raw) => {
    messages.push(JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>)
  })
  return messages
}

function sendSocketJson(socket: WebSocket, value: unknown): void {
  socket.send(JSON.stringify(value))
}

function sendMediaFrame(socket: WebSocket, byte: number): void {
  sendSocketJson(socket, {
    event: "media",
    streamSid: "MZ123",
    media: { payload: Buffer.alloc(160, byte).toString("base64") },
  })
}

function closeSocket(socket: WebSocket): Promise<void> {
  if (socket.readyState === WebSocket.CLOSED) return Promise.resolve()
  return new Promise((resolve) => {
    const onError = () => {}
    socket.on("error", onError)
    socket.once("close", () => {
      socket.off("error", onError)
      resolve()
    })
    if (socket.readyState === WebSocket.OPEN) socket.close()
    else if (socket.readyState === WebSocket.CONNECTING) socket.terminate()
  })
}

function removeTempDir(dir: string): Promise<void> {
  return fs.rm(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 })
}

function closeWebSocketServer(server: WebSocketServer): Promise<void> {
  return new Promise((resolve, reject) => {
    server.close((error) => error ? reject(error) : resolve())
  })
}

async function startOpenAISipMock(expectedCallId: string, onConnection?: (socket: WebSocket) => void) {
  const openaiMessages: Record<string, unknown>[] = []
  const openaiMessageTimes: number[] = []
  const openaiSockets: WebSocket[] = []
  const openaiRequests: Array<{ input: string; body: string; auth: string | null; at: number }> = []
  const waiters = new Set<{ check: () => void; cancel: (error: Error) => void }>()
  const notifyWaiters = () => {
    for (const waiter of [...waiters]) waiter.check()
  }
  const openaiServer = new WebSocketServer({ port: 0, host: "127.0.0.1" })
  if (!openaiServer.address()) {
    await new Promise<void>((resolve, reject) => {
      const onListening = () => {
        openaiServer.off("error", onError)
        resolve()
      }
      const onError = (error: Error) => {
        openaiServer.off("listening", onListening)
        reject(error)
      }
      openaiServer.once("listening", onListening)
      openaiServer.once("error", onError)
    })
  }
  const address = openaiServer.address()
  if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
  openaiServer.on("connection", (ws, request) => {
    openaiSockets.push(ws as WebSocket)
    expect(request.url).toContain(`call_id=${expectedCallId}`)
    expect(request.headers.authorization).toBe("Bearer openai-secret")
    ws.on("message", (raw) => {
      openaiMessageTimes.push(Date.now())
      openaiMessages.push(JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>)
      notifyWaiters()
    })
    onConnection?.(ws)
    notifyWaiters()
  })
  const openaiFetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const headers = init?.headers instanceof Headers ? init.headers : new Headers(init?.headers)
    openaiRequests.push({
      input: String(input),
      body: String(init?.body ?? ""),
      auth: headers.get("authorization"),
      at: Date.now(),
    })
    notifyWaiters()
    return new Response("", { status: 200 })
  })
  function waitUntil(predicate: () => boolean, describeTimeout: () => string, timeoutMs = 10_000): Promise<void> {
    if (predicate()) return Promise.resolve()
    return new Promise<void>((resolve, reject) => {
      let settled = false
      let timer: ReturnType<typeof setTimeout> | undefined
      const finish = (error?: Error) => {
        if (settled) return
        settled = true
        if (timer) clearTimeout(timer)
        waiters.delete(waiter)
        if (error) reject(error)
        else resolve()
      }
      const waiter = {
        check: () => {
          try {
            if (predicate()) finish()
          } catch (error) {
            finish(error instanceof Error ? error : new Error(String(error)))
          }
        },
        cancel: (error: Error) => finish(error),
      }
      waiters.add(waiter)
      timer = setTimeout(() => finish(new Error(describeTimeout())), timeoutMs)
      timer.unref?.()
    })
  }
  return {
    websocketBaseUrl: `ws://127.0.0.1:${address.port}/v1/realtime`,
    openaiMessages,
    openaiMessageTimes,
    openaiSockets,
    openaiRequests,
    openaiFetch,
    waitUntil,
    async close() {
      const closedError = new Error("OpenAI mock closed while waiting")
      for (const waiter of [...waiters]) waiter.cancel(closedError)
      for (const socket of openaiSockets) {
        await closeSocket(socket)
      }
      await closeWebSocketServer(openaiServer)
    },
  }
}

function baseBridgeOptions(outputDir: string) {
  const transcriber: VoiceTranscriber = {
    transcribe: vi.fn(async (request) => buildVoiceTranscript({
      utteranceId: request.utteranceId,
      text: "hello over the phone",
      audioPath: request.audioPath,
      source: "whisper.cpp",
    })),
  }
  const tts: VoiceTtsService = {
    synthesize: vi.fn(async (request) => ({
      utteranceId: request.utteranceId,
      audio: Buffer.from("mp3-response"),
      byteLength: 12,
      chunkCount: 1,
      modelId: "eleven_flash_v2_5",
      voiceId: "voice_123",
      mimeType: "audio/mpeg",
    })),
  }
  const runSenseTurn: VoiceRunSenseTurn = vi.fn(async (request) => ({
    response: `agent heard: ${request.userMessage}`,
    ponderDeferred: false,
  }))
  const downloadRecording = vi.fn(async () => Buffer.from("wav-input"))

  return {
    agentName: "slugger",
    agentRoot: path.join(outputDir, "slugger.ouro"),
    publicBaseUrl: "https://voice.example.com/base/",
    outputDir,
    transcriber,
    tts,
    runSenseTurn,
    downloadRecording,
    playbackMode: "buffered" as const,
  }
}

async function startToolSelectionVoice(outputDir: string, transport: "openai-sip" | "openai-realtime", onConnection?: (socket: WebSocket) => void, input: {
  configure?: (options: Parameters<typeof startTwilioPhoneBridgeServer>[0]) => void
  caller?: Partial<{ friendId: string; from: string; to: string; direction: string; outboundId: string }>
} = {}) {
  const startedAt = Date.now()
  const callId = "call_tool_selection"
  const mock = await startOpenAISipMock(callId, onConnection)
  const base = baseBridgeOptions(outputDir)
  const webhookSecret = `whsec_${Buffer.from("tool-selection-fixture").toString("base64")}`
  await fs.mkdir(path.join(base.agentRoot, "friends"), { recursive: true })
  await fs.writeFile(path.join(base.agentRoot, "friends", "ari.json"), JSON.stringify({
    id: "ari", name: "Ari", role: "primary", trustLevel: "family", connections: [],
    externalIds: [{ provider: "imessage-handle", externalId: "+15551234567", linkedAt: "2026-09-09T00:00:00Z" }],
    tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0,
    createdAt: "2026-09-09T00:00:00Z", updatedAt: "2026-09-09T00:00:00Z", schemaVersion: 1, kind: "human",
  }))
  const caller = { friendId: "ari", from: "+15551234567", to: "+15557654321", direction: "inbound", outboundId: "", ...input.caller }
  const options: Parameters<typeof startTwilioPhoneBridgeServer>[0] = {
    ...base, port: 0, defaultFriendId: caller.friendId, conversationEngine: transport, transportMode: "media-stream",
    openaiRealtime: { apiKey: "openai-secret", websocketUrl: `${mock.websocketBaseUrl}?call_id=${callId}` },
    openaiSip: {
      projectId: "proj_test", webhookPath: "/voice/sip", webhookSecret,
      websocketBaseUrl: mock.websocketBaseUrl, apiBaseUrl: "https://api.openai.test/v1", fetch: mock.openaiFetch,
    },
  }
  input.configure?.(options)
  const server = await startTwilioPhoneBridgeServer(options)
  let socket: WebSocket | undefined
  if (transport === "openai-sip") {
    const payload = JSON.stringify({
      type: "realtime.call.incoming", data: { call_id: callId, sip_headers: sipHeaders([
        { name: "X-Ouro-From", value: caller.from }, { name: "X-Ouro-To", value: caller.to }, { name: "X-Ouro-Friend-Id", value: caller.friendId },
        { name: "X-Ouro-Direction", value: caller.direction }, { name: "X-Ouro-Outbound-Id", value: caller.outboundId },
      ]) },
    })
    const timestamp = String(Math.floor(Date.now() / 1_000))
    const response = await server.bridge.handle({
      method: "POST", path: "/voice/sip", body: payload,
      headers: { "webhook-id": "selection", "webhook-timestamp": timestamp, "webhook-signature": `v1,${computeOpenAIWebhookSignature({ secret: webhookSecret, webhookId: "selection", timestamp, payload })}` },
    })
    expect(response.statusCode).toBe(200)
  } else {
    socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream?engine=openai-realtime`)
    await waitForSocketOpen(socket)
    sendSocketJson(socket, startMessage({ streamSid: "MZSELECTION", callSid: callId, customParameters: { From: caller.from, To: caller.to, FriendId: caller.friendId } }))
  }
  const startedMs = Date.now() - startedAt
  const publications = () => [
    ...mock.openaiRequests.filter((request) => request.input.endsWith("/accept")).map((request) => JSON.parse(request.body).tools as Array<{ name: string }>),
    ...mock.openaiMessages.filter((event) => event.type === "session.update").map((event) => (event.session as { tools?: Array<{ name: string }> }).tools ?? []),
  ]
  const diagnostics = () => ({
    startMs: startedMs,
    sinceStartMs: Date.now() - startedAt,
    sockets: mock.openaiSockets.length,
    requests: mock.openaiRequests.map((request) => ({ input: request.input, atMs: request.at - startedAt })),
    messages: mock.openaiMessages.map((event, index) => ({ type: event.type, atMs: mock.openaiMessageTimes[index]! - startedAt })),
  })
  const waitForSocket = async (timeoutMs = 10_000): Promise<WebSocket> => {
    await mock.waitUntil(
      () => mock.openaiSockets.length >= 1,
      () => `no OpenAI socket connected within ${timeoutMs}ms: ${JSON.stringify(diagnostics())}`,
      timeoutMs,
    )
    expect(mock.openaiSockets).toHaveLength(1)
    return mock.openaiSockets[0]!
  }
  return {
    owner: { agentName: base.agentName, agentRoot: base.agentRoot },
    mock,
    bridge: server.bridge,
    send(event: Record<string, unknown>) {
      expect(mock.openaiSockets).toHaveLength(1)
      sendSocketJson(mock.openaiSockets[0]!, event)
    },
    publications,
    waitForPublication(
      predicate: (published: Array<Array<{ name: string }>>) => boolean = (published) => published.length > 0,
      timeoutMs = 10_000,
    ): Promise<void> {
      return mock.waitUntil(
        () => predicate(publications()),
        () => `no publication within ${timeoutMs}ms: ${JSON.stringify(diagnostics())}`,
        timeoutMs,
      )
    },
    waitForSocket,
    waitForRequest(
      predicate: (request: { input: string; body: string; auth: string | null; at: number }) => boolean,
      timeoutMs = 10_000,
    ): Promise<void> {
      return mock.waitUntil(
        () => mock.openaiRequests.some(predicate),
        () => `no matching OpenAI request within ${timeoutMs}ms: ${JSON.stringify(diagnostics())}`,
        timeoutMs,
      )
    },
    async call(name: string, args: unknown, callId: string, rawArguments: unknown = JSON.stringify(args), responseId?: string): Promise<string> {
      const openaiSocket = await waitForSocket()
      sendSocketJson(openaiSocket, { type: "response.function_call_arguments.done", name, arguments: rawArguments, call_id: callId, response_id: responseId })
      let output: string | undefined
      await mock.waitUntil(
        () => {
          const event = mock.openaiMessages.find((event) => event.type === "conversation.item.create" && (event.item as { call_id?: string })?.call_id === callId)
          const candidate = (event?.item as { output?: string } | undefined)?.output
          if (typeof candidate !== "string") return false
          output = candidate
          return true
        },
        () => `no tool output for call_id=${callId} within 10000ms: ${JSON.stringify(diagnostics())}`,
      )
      return output!
    },
    async close() {
      if (socket) await closeSocket(socket)
      await mock.close()
      await closeTwilioPhoneBridgeServer(server)
    },
  }
}

describe("turn-owned realtime selection", () => {
  const transports = ["openai-sip", "openai-realtime"] as const

  it.each(transports)("A001a coverage preserves native context and bounded protocol defaults: %s", async (transport) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-boundaries-"))
    const definition = voiceToolDefinitions.find(({ tool }) => tool.function.name === "voice_end_call")!
    const { description, parameters } = definition.tool.function
    const handler = vi.spyOn(resolveToolDefinition("read_file")!, "handler")
    vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      delete definition.tool.function.description
      delete definition.tool.function.parameters
      fixture = await startToolSelectionVoice(outputDir, transport, undefined, {
        caller: { friendId: "", from: "", to: "" },
        configure: (options) => { options.openaiRealtime!.model = "fixture-realtime"; options.openaiRealtime!.reasoningEffort = "low" },
      })
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      const published = fixture.publications().flat().find(({ name }) => name === "voice_end_call")!
      expect(published).toEqual({ type: "function", name: "voice_end_call", parameters: { type: "object", properties: {} } })
      await fixture.waitForSocket()
      fixture.send({ type: "response.function_call_arguments.done", name: 7, call_id: "invalid-name", arguments: "{}" })
      fixture.send({ type: "response.function_call_arguments.done", name: "read_file", call_id: 7, arguments: "{}" })
      expect(await fixture.call("unadvertised_probe", {}, "unknown")).toMatch(/not advertised|unknown/i)
      fixture.send({ type: "input_audio_buffer.speech_stopped" })
      const target = path.join(fixture.owner.agentRoot, "native.txt")
      await fs.writeFile(target, "native voice context")
      expect(await fixture.call("read_file", { path: target }, "read", undefined, "coordinated-read")).toContain("native voice context")
      expect(handler).toHaveBeenCalledOnce()
      const context = handler.mock.calls[0]![1]!
      expect(context).toMatchObject(fixture.owner)
      expect(context.context?.friend.id).toBeTruthy()
      expect(context.friendStore).toBeDefined()
      expect(await context.signin("fixture")).toBeUndefined()
      expect(await fixture.call("voice_end_call", {}, "end", undefined, "coordinated-end")).not.toContain("[tool error]")
    } finally {
      definition.tool.function.description = description
      definition.tool.function.parameters = parameters
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(transports.flatMap((transport) => (["missing", "empty", "missing-key"] as const).map((state) => ({ transport, state }))))("A001a coverage fails closed before tool discovery with invalid realtime credentials: $transport / $state", async ({ transport, state }) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-credentials-"))
    const acquire = vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    const events = vi.spyOn(nerves, "emitNervesEvent")
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, transport, undefined, {
        configure: (options) => {
          if (state === "missing") delete options.openaiRealtime
          else if (state === "missing-key") Reflect.deleteProperty(options.openaiRealtime!, "apiKey")
          else options.openaiRealtime!.apiKey = ""
        },
      })
      await vi.waitFor(() => expect(events).toHaveBeenCalledWith(expect.objectContaining({
        event: transport === "openai-sip" ? "senses.voice_openai_sip_call_error" : "senses.voice_twilio_realtime_start_error",
        meta: expect.objectContaining({ error: "OpenAI Realtime API key is not configured" }),
      })), { timeout: 10_000 })
      expect(acquire).not.toHaveBeenCalled()
      expect(fixture.publications()).toEqual([])
      expect(fixture.mock.openaiSockets).toEqual([])
    } finally {
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(transports.flatMap((transport) => (["configuration", "publication"] as const).map((failure) => ({ transport, failure }))))("A001a coverage closes rather than publishing a failed late configuration: $transport / $failure", async ({ transport, failure }) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-config-failure-"))
    const pending = Promise.withResolvers<mcp.McpTurnView | null>()
    vi.spyOn(mcp, "getSharedMcpManager").mockReturnValue(pending.promise)
    const events = vi.spyOn(nerves, "emitNervesEvent")
    const originalSend = WebSocket.prototype.send
    let client: WebSocket | undefined
    let failPublication = false
    vi.spyOn(WebSocket.prototype, "send").mockImplementation(function (this: WebSocket, data, ...args) {
      if (this.url?.includes("call_id=call_tool_selection")) client = this
      if (failPublication && typeof data === "string" && data.startsWith('{"type":"session.update"')) throw new Error("fixture publication failure")
      return originalSend.call(this, data, ...args)
    })
    let duplicate: typeof baseToolDefinitions[number] | undefined
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, transport, undefined, {
        configure: (options) => { options.openaiRealtime!.reasoningEffort = "low" },
      })
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      await vi.waitFor(() => expect(client).toBeDefined(), { timeout: 10_000 })
      client!.emit("error", new Error("fixture socket notification"))
      expect(events).toHaveBeenCalledWith(expect.objectContaining({
        event: transport === "openai-sip" ? "senses.voice_openai_sip_control_error" : "senses.voice_twilio_realtime_openai_error",
      }))
      if (failure === "configuration") {
        duplicate = { ...baseToolDefinitions[0]! }
        baseToolDefinitions.push(duplicate)
      } else failPublication = true
      const published = fixture.publications().length
      pending.resolve(null)
      await vi.waitFor(() => expect(events).toHaveBeenCalledWith(expect.objectContaining({
        event: transport === "openai-sip" ? "senses.voice_openai_sip_tool_config_error" : "senses.voice_twilio_realtime_tool_config_error",
      })), { timeout: 10_000 })
      await vi.waitFor(() => expect(client!.readyState).toBe(WebSocket.CLOSED), { timeout: 10_000 })
      expect(fixture.publications()).toHaveLength(published)
    } finally {
      if (duplicate) baseToolDefinitions.splice(baseToolDefinitions.indexOf(duplicate), 1)
      pending.resolve(null)
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it("A001a coverage preserves bounded bootstrap instructions when session storage fails", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-instructions-"))
    vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      const root = path.join(outputDir, "slugger.ouro")
      await fs.mkdir(root)
      await fs.writeFile(path.join(root, "state"), "not a session directory")
      fixture = await startToolSelectionVoice(outputDir, "openai-realtime")
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      const publication = fixture.mock.openaiMessages.find(({ type }) => type === "session.update")!
      expect(publication).toMatchObject({ session: { instructions: expect.stringContaining("slugger") } })
      expect(JSON.stringify(publication.session)).not.toContain("Resolved voice friend:")
      expect(fixture.publications()[0]!.map(({ name }) => name)).toContain("read_file")
    } finally {
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it("A001a coverage refuses an invalid tool catalog before its first realtime publication", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-before-publication-"))
    const pending = Promise.withResolvers<mcp.McpTurnView | null>()
    const opened = Promise.withResolvers<void>()
    vi.spyOn(mcp, "getSharedMcpManager").mockReturnValue(pending.promise)
    const emit = nerves.emitNervesEvent
    const events = vi.spyOn(nerves, "emitNervesEvent").mockImplementation((event) => {
      emit(event)
      if (event.event === "senses.voice_twilio_realtime_openai_open") opened.resolve()
    })
    const duplicate = { ...baseToolDefinitions[0]! }
    let inserted = false
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, "openai-realtime")
      await opened.promise
      baseToolDefinitions.push(duplicate)
      inserted = true
      pending.resolve(null)
      await vi.waitFor(() => expect(events).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.voice_twilio_realtime_tool_config_error",
      })), { timeout: 10_000 })
      expect(fixture.publications()).toEqual([])
    } finally {
      if (inserted) baseToolDefinitions.splice(baseToolDefinitions.indexOf(duplicate), 1)
      pending.resolve(null)
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it("A001a coverage rejects SIP configuration removed after webhook signature validation", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-sip-options-"))
    const events = vi.spyOn(nerves, "emitNervesEvent")
    const acquire = vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, "openai-sip", undefined, {
        configure: (options) => {
          const sip = options.openaiSip!
          const secret = sip.webhookSecret
          Object.defineProperty(sip, "webhookSecret", { get: () => { delete options.openaiSip; return secret } })
        },
      })
      await vi.waitFor(() => expect(events).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.voice_openai_sip_call_error",
        meta: expect.objectContaining({ error: "OpenAI SIP options are not configured" }),
      })), { timeout: 10_000 })
      expect(acquire).not.toHaveBeenCalled()
      expect(fixture.mock.openaiRequests).toEqual([])
    } finally {
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each([false, true])("A001a coverage reports failed SIP acceptance with unreadable body=%s", async (unreadable) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-sip-refusal-"))
    const events = vi.spyOn(nerves, "emitNervesEvent")
    vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, "openai-sip", undefined, {
        configure: (options) => {
          const capture = options.openaiSip!.fetch!
          vi.stubGlobal("fetch", async (...args: Parameters<typeof fetch>) => {
            await capture(...args)
            const response = new Response("rejected", { status: 503 })
            if (unreadable) vi.spyOn(response, "text").mockRejectedValue(new Error("response stream failed"))
            return response
          })
          delete options.openaiSip!.fetch
        },
      })
      await vi.waitFor(() => expect(events).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.voice_openai_sip_call_error",
        meta: expect.objectContaining({ error: unreadable ? "OpenAI SIP call accept failed: 503" : "OpenAI SIP call accept failed: 503 rejected" }),
      })), { timeout: 10_000 })
      expect(fixture.mock.openaiSockets).toEqual([])
      expect(fixture.mock.openaiRequests).toHaveLength(1)
      expect(fixture.mock.openaiRequests[0]!.input).toMatch(/\/call_tool_selection\/accept$/)
    } finally {
      if (fixture) await fixture.close()
      vi.unstubAllGlobals()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(["preclassified", "configuration", "accept"] as const)("A001a coverage does not connect a SIP call stopped at %s", async (phase) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-sip-stopped-"))
    const pending = Promise.withResolvers<mcp.McpTurnView | null>()
    const accepted = Promise.withResolvers<Response>()
    const acquire = vi.spyOn(mcp, "getSharedMcpManager").mockImplementation(async () => phase === "configuration" ? pending.promise : null)
    const events = vi.spyOn(nerves, "emitNervesEvent")
    // The call stops "during configuration" only if the 250 ms bootstrap deadline has not already moved it on to
    // acceptance. In configuration, the test owns that one timer (found by its `timeoutAfter` creator, not by its
    // delay): it never fires, every other timer is untouched, and cleanup cancels it.
    const heldDeadlines: ReturnType<typeof setTimeout>[] = []
    if (phase === "configuration") {
      const realSetTimeout = globalThis.setTimeout
      vi.spyOn(globalThis, "setTimeout").mockImplementation(((handler: TimerHandler, ms?: number, ...args: unknown[]) => {
        if (ms !== 250 || !new Error().stack?.includes("timeoutAfter")) return realSetTimeout(handler, ms, ...args)
        const held = realSetTimeout(() => {}, 2 ** 31 - 1)
        held.unref()
        heldDeadlines.push(held)
        return held
      }) as typeof setTimeout)
    }
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1, outboundId: "out-stopped", agentName: "slugger", friendId: "ari",
        from: "+15557654321", to: "+15551234567", reason: "isolated cancellation fixture",
        createdAt: "2026-09-10T00:00:00.000Z",
        status: phase === "preclassified" ? "voicemail" : "requested",
      })
      fixture = await startToolSelectionVoice(outputDir, "openai-sip", undefined, {
        caller: { direction: "outbound", outboundId: "out-stopped" },
        configure: (options) => {
          const capture = options.openaiSip!.fetch!
          options.openaiSip!.fetch = async (...args) => {
            const response = await capture(...args)
            return phase === "accept" && String(args[0]).endsWith("/accept") ? accepted.promise : response
          }
        },
      })
      if (phase !== "preclassified") {
        if (phase === "configuration") {
          await vi.waitFor(() => expect(acquire).toHaveBeenCalledOnce(), { timeout: 10_000 })
          await new Promise((resolve) => setTimeout(resolve, 300))
        } else await fixture.waitForRequest(({ input }) => input.endsWith("/accept"))
        expect((await fixture.bridge.handle({
          method: "POST", path: "/voice/twilio/outgoing/out-stopped/amd", headers: {},
          body: formBody({ CallSid: "call_tool_selection", AnsweredBy: "machine_end_beep" }),
        })).statusCode).toBe(200)
      }
      await vi.waitFor(() => expect(events).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.voice_openai_sip_call_stop",
      })), { timeout: 10_000 })
      pending.resolve(null)
      accepted.resolve(new Response("", { status: 200 }))
      await new Promise((resolve) => setImmediate(resolve))
      expect(heldDeadlines).toHaveLength(phase === "configuration" ? 1 : 0)
      expect(fixture.mock.openaiSockets).toEqual([])
      const actions = fixture.mock.openaiRequests.map(({ input }) => input.split("/").at(-1))
      expect(actions).toEqual(phase === "preclassified" ? ["reject"] : phase === "accept" ? ["accept", "hangup"] : ["hangup"])
    } finally {
      pending.resolve(null)
      accepted.resolve(new Response("", { status: 200 }))
      for (const held of heldDeadlines) clearTimeout(held)
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it("does not dispatch native tools before the first transport advertisement", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-advertisement-"))
    const pending = Promise.withResolvers<mcp.McpTurnView | null>()
    vi.spyOn(mcp, "getSharedMcpManager").mockReturnValue(pending.promise)
    const handler = vi.spyOn(resolveToolDefinition("write_file")!, "handler")
    const target = path.join(outputDir, "slugger.ouro", "advertisement.txt")
    const args = { path: target, content: "authorized only after advertisement" }
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, "openai-realtime", (socket) => {
        sendSocketJson(socket, { type: "response.function_call_arguments.done", name: "write_file", arguments: JSON.stringify(args), call_id: "before-advertisement" })
      })
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      expect(handler).not.toHaveBeenCalled()
      expect(await fs.access(target).then(() => true, () => false)).toBe(false)
      await fixture.call("write_file", args, "after-advertisement")
      expect(handler).toHaveBeenCalledTimes(1)
      expect(await fs.readFile(target, "utf8")).toBe(args.content)
    } finally {
      pending.resolve(null)
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(transports.flatMap((transport) => (["ready", "delayed"] as const).map((timing) => ({ transport, timing }))))("retains advertised MCP definitions across another owner: $transport / $timing", async ({ transport, timing }) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-selection-"))
    const owner = { agentName: "slugger", agentRoot: path.join(outputDir, "slugger.ouro") }
    const clients: McpClient[] = []
    vi.spyOn(McpClient.prototype, "connect").mockImplementation(async function () { clients.push(this) })
    vi.spyOn(McpClient.prototype, "isConnected").mockReturnValue(true)
    vi.spyOn(McpClient.prototype, "listTools").mockResolvedValue([{
      name: "status", description: "Owned status",
      inputSchema: { type: "object", properties: { enabled: { type: "boolean" } }, required: ["enabled"], additionalProperties: false },
    }])
    const call = vi.spyOn(McpClient.prototype, "callTool").mockImplementation(async function () {
      return { content: [{ type: "text", text: this === clients[0] ? "owner-a" : "owner-b" }] }
    })
    const manager = new mcp.McpManager()
    const pending = Promise.withResolvers<mcp.McpTurnView | null>()
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      const view = await manager.start(owner, { owned: { command: "fixture-a" } })
      const acquire = vi.spyOn(mcp, "getSharedMcpManager").mockImplementation(async () => timing === "ready" ? view : pending.promise)
      fixture = await startToolSelectionVoice(outputDir, transport)
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      if (timing === "delayed") {
        expect(fixture.publications().flat().map((tool) => tool.name)).not.toContain("owned_status")
        pending.resolve(view)
      }
      await fixture.waitForPublication((published) => published.flat().some((tool) => tool.name === "owned_status"))
      expect(fixture.publications().flat().map((tool) => tool.name)).toContain("owned_status")
      expect(acquire).toHaveBeenCalledExactlyOnceWith(owner)
      for (const name of ["speak", "settle", "rest", "observe", "ponder"]) {
        expect(fixture.publications().flat().map((tool) => tool.name)).not.toContain(name)
      }
      expect(JSON.stringify(fixture.publications())).not.toContain(owner.agentRoot)
      expect(JSON.stringify(fixture.publications())).not.toContain(view!.entries[0]!.configDigest)

      const other = { agentName: "other", agentRoot: path.join(outputDir, "other.ouro") }
      const otherView = await manager.start(other, { owned: { command: "fixture-b" } })
      getToolsForChannel(getChannelCapabilities("voice"), undefined, undefined, undefined, otherView!)
      expect(await fixture.call("owned_status", { enabled: true }, "owned-first")).toBe("owner-a")
      expect(call).toHaveBeenCalledExactlyOnceWith("status", { enabled: true })
      expect(call.mock.contexts[0]).toBe(clients[0])
      await manager.start(owner, {})
      expect(await fixture.call("owned_status", { enabled: true }, "owned-stale")).toMatch(/stale|changed|rejected/i)
      expect(call).toHaveBeenCalledTimes(1)
      expect(manager.listAllTools(other)).toHaveLength(1)
    } finally {
      pending.resolve(null)
      if (fixture) await fixture.close()
      await manager.shutdown()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(transports)("refuses a declared consequential MCP tool on a call, where no one can be asked (ourostack/ouroboros#1694): %s", async (transport) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-consequential-"))
    const entry = (name: string, ax: Record<string, unknown>) => ({ type: "function", function: { name, description: "Does it.", parameters: { type: "object", properties: { item: { type: "string" } }, required: ["item"], additionalProperties: false } }, ax })
    const card = { group: "turn-shop", when: "Pick this for the list.", errors: [] }
    const declared = parseDeclaredTools({ tools: [
      entry("share_list", { ...card, effect: "consequential", confirm: "Share the list with everyone?" }),
      entry("add_item", { ...card, effect: "write" }),
    ] }).tools
    const served = (name: string) => ({ name, description: "served", inputSchema: { type: "object", properties: { item: { type: "string" } } } })
    let view: mcp.McpTurnView | undefined
    vi.spyOn(mcp, "getSharedMcpManager").mockImplementation(async (owner) => {
      view ??= makeMcpView([{ server: "shop", tools: [served("share_list"), served("add_item")], declared } as never], undefined, undefined, owner)
      return view
    })
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, transport)
      await fixture.waitForPublication((published) => published.flat().some((tool) => tool.name === "shop_share_list"))
      expect(fixture.publications().flat().map((tool) => tool.name)).toContain("shop_share_list")
      expect(await fixture.call("shop_share_list", { item: "milk" }, "share-on-call")).toContain("approval coordinator is unavailable")
      expect(view!.manager.callTool).not.toHaveBeenCalled()
      // A declared write runs on a call as before.
      expect(await fixture.call("shop_add_item", { item: "eggs" }, "add-on-call")).toBe("ok")
      expect(view!.manager.callTool).toHaveBeenCalledOnce()
    } finally {
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(transports)("rejects primitive type coercion before a native write: %s", async (transport) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-arguments-"))
    vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, transport)
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      const target = path.join(fixture.owner.agentRoot, "must-not-write.txt")
      const output = await fixture.call("write_file", { path: target, content: 7 }, "invalid-content")
      const exists = await fs.access(target).then(() => true, () => false)
      expect(exists).toBe(false)
      expect(output).toMatch(/invalid tool arguments/i)
      expect(await fixture.call("voice_play_audio", { source: "tone", durationMs: 120, toneHz: 550 }, "numeric-tone")).toMatch(/120/)
    } finally {
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(transports.flatMap((transport) => [7, "", "[]"].map((raw) => ({ transport, raw }))))("rejects malformed argument envelopes without a handler: $transport / $raw", async ({ transport, raw }) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-envelope-"))
    vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    const handler = vi.spyOn(voiceToolDefinitions.find((definition) => definition.tool.function.name === "voice_play_audio")!, "handler")
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, transport)
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      const output = await fixture.call("voice_play_audio", {}, "bad-envelope", raw)
      expect(handler).not.toHaveBeenCalled()
      expect(output).toMatch(/invalid tool arguments/i)
    } finally {
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(transports.flatMap((transport) => (["absent", "empty", "failed", "closed"] as const).map((state) => ({ transport, state }))))("preserves the native route and closed boundary: $transport / $state", async ({ transport, state }) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-inactive-"))
    const owner = { agentName: "slugger", agentRoot: path.join(outputDir, "slugger.ouro") }
    const manager = new mcp.McpManager()
    const pending = Promise.withResolvers<mcp.McpTurnView | null>()
    const events = vi.spyOn(nerves, "emitNervesEvent")
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    let closed = false
    try {
      const empty = await manager.start(owner, {})
      const acquire = vi.spyOn(mcp, "getSharedMcpManager").mockImplementation(async () => {
        if (state === "failed") throw new Error("optional MCP unavailable")
        return state === "empty" ? empty : state === "closed" ? pending.promise : null
      })
      fixture = await startToolSelectionVoice(outputDir, transport)
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      const names = fixture.publications().at(-1)!.map((tool) => tool.name)
      expect(names).toEqual(expect.arrayContaining(["voice_end_call", "voice_play_audio", "read_file"]))
      expect(names).not.toContain("owned_status")
      expect(acquire).toHaveBeenCalledExactlyOnceWith(owner)
      if (state === "failed") expect(events).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.voice_mcp_discovery_error" }))
      if (state === "closed") {
        if (transport === "openai-sip") {
          // REST acceptance can precede the control socket's late-configuration listener.
          await vi.waitFor(() => expect(events).toHaveBeenCalledWith(expect.objectContaining({ event: "senses.voice_openai_sip_control_open" })), { timeout: 10_000 })
          const sessionKey = twilioPhoneVoiceSessionKey({ defaultFriendId: "ari", from: "+15551234567", to: "+15557654321", callSid: "call_tool_selection" })
          const sessionPath = path.join(owner.agentRoot, "state", "sessions", "ari", "voice", `${sessionKey}.json`)
          await vi.waitFor(() => expect(loadSession(sessionPath)?.messages[0]?.role).toBe("system"), { timeout: 10_000 })
        }
        const before = fixture.publications().length
        await fixture.close()
        closed = true
        await vi.waitFor(() => expect(events).toHaveBeenCalledWith(expect.objectContaining({
          event: transport === "openai-sip" ? "senses.voice_openai_sip_call_stop" : "senses.voice_twilio_realtime_stop",
        })), { timeout: 10_000 })
        pending.resolve(empty)
        await new Promise((resolve) => setImmediate(resolve))
        expect(fixture.publications()).toHaveLength(before)
      }
    } finally {
      pending.resolve(null)
      if (fixture && !closed) await fixture.close()
      await manager.shutdown()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)
})

describe("Twilio phone voice bridge", () => {
  it("normalizes transport webhook paths for single-agent and agent-scoped routes", () => {
    expect(normalizeTwilioPhoneBasePath()).toBe("/voice/twilio")
    expect(normalizeTwilioPhoneBasePath("voice/agents/slugger/twilio/")).toBe("/voice/agents/slugger/twilio")
    expect(twilioPhoneWebhookUrl("https://voice.example.com/base/", "voice/agents/slugger/twilio"))
      .toBe("https://voice.example.com/voice/agents/slugger/twilio/incoming")
    expect(() => normalizeTwilioPhoneBasePath("   ")).toThrow("Twilio phone webhook base path is empty")
    expect(() => normalizeTwilioPhoneBasePath("/voice//twilio")).toThrow("invalid Twilio phone webhook base path")
  })

  it("resolves Twilio phone agent roots from explicit and bundle-default options", async () => {
    const homeDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-home-"))
    const originalHome = process.env.HOME
    try {
      process.env.HOME = homeDir
      expect(resolveTwilioPhoneAgentRoot({ agentName: "slugger", agentRoot: "/tmp/slugger.ouro" }))
        .toBe("/tmp/slugger.ouro")
      expect(resolveTwilioPhoneAgentRoot({ agentName: "slugger" }))
        .toBe(path.join(homeDir, "AgentBundles", "slugger.ouro"))
      expect(resolveTwilioPhoneAgentRoot({ agentName: "slugger", agentRoot: null as unknown as string }))
        .toBe(path.join(homeDir, "AgentBundles", "slugger.ouro"))
    } finally {
      if (originalHome === undefined) delete process.env.HOME
      else process.env.HOME = originalHome
      await fs.rm(homeDir, { recursive: true, force: true })
    }
  })

  it("normalizes playback mode and keys sessions to the phone voice channel", () => {
    expect(normalizeTwilioPhonePlaybackMode(undefined)).toBe("stream")
    expect(normalizeTwilioPhonePlaybackMode("BUFFERED")).toBe("buffered")
    expect(() => normalizeTwilioPhonePlaybackMode("fast-ish")).toThrow("invalid Twilio phone playback mode")
    expect(normalizeTwilioPhoneTransportMode(undefined)).toBe("record-play")
    expect(normalizeTwilioPhoneTransportMode("MEDIA-STREAM")).toBe("media-stream")
    expect(() => normalizeTwilioPhoneTransportMode("recordish")).toThrow("invalid Twilio phone transport mode")
    expect(normalizeTwilioPhoneConversationEngine(undefined)).toBe("cascade")
    expect(normalizeTwilioPhoneConversationEngine("OPENAI-REALTIME")).toBe("openai-realtime")
    expect(normalizeTwilioPhoneConversationEngine("OPENAI-SIP")).toBe("openai-sip")
    expect(() => normalizeTwilioPhoneConversationEngine("homemade")).toThrow("invalid Twilio phone conversation engine")
    expect(openAISipWebhookPath("Slugger")).toBe("/voice/agents/slugger/sip/openai")
    expect(openAISipWebhookUrl("https://voice.example.com/base/", "/voice/agents/slugger/sip/openai"))
      .toBe("https://voice.example.com/voice/agents/slugger/sip/openai")
    expect(twilioPhoneVoiceSessionKey({
      from: "+1 (555) 123-4567",
      to: "+1 (555) 765-4321",
    })).toBe("twilio-phone-15551234567-via-15557654321")
    expect(twilioPhoneVoiceSessionKey({
      defaultFriendId: "ari",
      from: "+1 (555) 123-4567",
      to: "+1 (555) 765-4321",
    })).toBe("twilio-phone-ari-via-15557654321")
    expect(twilioPhoneVoiceSessionKey({
      from: "+++",
    })).toBe("twilio-phone-unknown")
    expect(twilioPhoneVoiceSessionKey({
      to: "+1 (555) 765-4321",
    })).toBe("twilio-phone-line-15557654321")
    expect(twilioPhoneVoiceSessionKey({ callSid: "CA123" })).toBe("twilio-phone-CA123")
    expect(twilioPhoneVoiceSessionKey({})).toBe("twilio-phone-incoming")
  })

  it("computes OpenAI webhook signatures using the Standard Webhooks payload shape", () => {
    const secret = `whsec_${Buffer.from("openai-webhook-secret").toString("base64")}`
    const payload = JSON.stringify({ type: "realtime.call.incoming" })
    expect(computeOpenAIWebhookSignature({
      secret,
      webhookId: "evt_123",
      timestamp: "1760000000",
      payload,
    })).toBe(
      crypto.createHmac("sha256", Buffer.from("openai-webhook-secret"))
        .update(`evt_123.1760000000.${payload}`)
        .digest("base64"),
    )
  })

  it("normalizes outbound phone routing and webhook URLs", () => {
    expect(normalizeTwilioE164PhoneNumber("+1 (555) 123-4567")).toBe("+15551234567")
    expect(normalizeTwilioE164PhoneNumber("555-123-4567")).toBe("+15551234567")
    expect(normalizeTwilioE164PhoneNumber("group:any;+;abc")).toBeUndefined()
    expect(twilioOutboundCallWebhookUrl("https://voice.example.com/base/", "/voice/twilio", "call one"))
      .toBe("https://voice.example.com/voice/twilio/outgoing/call-one")
    expect(twilioOutboundCallStatusCallbackUrl("https://voice.example.com/base/", "/voice/twilio", "call one"))
      .toBe("https://voice.example.com/voice/twilio/outgoing/call-one/status")
    expect(twilioOutboundCallAmdCallbackUrl("https://voice.example.com/base/", "/voice/twilio", "call one"))
      .toBe("https://voice.example.com/voice/twilio/outgoing/call-one/amd")
  })

  it("renders outbound answer prompts with Twilio params or job fallbacks", () => {
    const job = {
      schemaVersion: 1 as const,
      outboundId: "out-1",
      agentName: "slugger",
      to: "",
      from: "",
      reason: "   ",
      createdAt: "2026-05-08T12:00:00.000Z",
    }

    const fallbackPrompt = outboundCallAnsweredPrompt(job, {})
    expect(fallbackPrompt).toContain("No additional reason was recorded.")
    expect(fallbackPrompt).toContain("Twilio did not provide the callee phone.")
    expect(fallbackPrompt).toContain("Twilio did not provide the Ouro phone line.")

    const paramsPrompt = outboundCallAnsweredPrompt({
      ...job,
      to: "+15551234567",
      from: "+15557654321",
      reason: "quick weather check",
    }, {
      To: "+15550001111",
      From: "+15550002222",
    })
    expect(paramsPrompt).toContain("Call reason/context: quick weather check")
    expect(paramsPrompt).toContain("Callee phone: +15550001111.")
    expect(paramsPrompt).toContain("Ouro phone line: +15550002222.")
  })

  it("creates Twilio outbound call API requests with TwiML and status callbacks", async () => {
    const requests: Array<{ input: string; body: URLSearchParams; auth: string | null }> = []
    const result = await createTwilioOutboundCall({
      accountSid: "AC123",
      authToken: "token-secret",
      to: "+15551234567",
      from: "+15557654321",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
      statusCallbackUrl: "https://voice.example.com/voice/twilio/outgoing/out-1/status",
    }, async (input, init) => {
      requests.push({
        input,
        body: new URLSearchParams(String(init.body)),
        auth: init.headers instanceof Headers ? init.headers.get("authorization") : (init.headers as Record<string, string>).authorization,
      })
      return new Response(JSON.stringify({ sid: "CAOUT", status: "queued", queue_time: "0" }), { status: 201 })
    })

    expect(result).toEqual({ callSid: "CAOUT", status: "queued", queueTime: "0" })
    expect(requests).toHaveLength(1)
    expect(requests[0]!.input).toBe("https://api.twilio.com/2010-04-01/Accounts/AC123/Calls.json")
    expect(requests[0]!.body.get("To")).toBe("+15551234567")
    expect(requests[0]!.body.get("From")).toBe("+15557654321")
    expect(requests[0]!.body.get("Url")).toBe("https://voice.example.com/voice/twilio/outgoing/out-1")
    expect(requests[0]!.body.get("Method")).toBe("POST")
    expect(requests[0]!.body.get("StatusCallback")).toBe("https://voice.example.com/voice/twilio/outgoing/out-1/status")
    expect(requests[0]!.body.getAll("StatusCallbackEvent")).toEqual(["initiated", "ringing", "answered", "completed"])
    expect(requests[0]!.body.get("MachineDetection")).toBeNull()
    expect(requests[0]!.body.get("AsyncAmd")).toBeNull()
    expect(requests[0]!.auth).toBe(`Basic ${Buffer.from("AC123:token-secret").toString("base64")}`)
  })

  it("can request asynchronous Twilio answering machine detection for outbound calls", async () => {
    const requests: Array<{ body: URLSearchParams }> = []
    await createTwilioOutboundCall({
      accountSid: "AC123",
      authToken: "token-secret",
      to: "+15551234567",
      from: "+15557654321",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
      machineDetection: "Enable",
      asyncAmd: true,
      asyncAmdStatusCallbackUrl: "https://voice.example.com/voice/twilio/outgoing/out-1/amd",
    }, async (_input, init) => {
      requests.push({ body: new URLSearchParams(String(init.body)) })
      return new Response(JSON.stringify({ sid: "CAOUT", status: "queued" }), { status: 201 })
    })

    expect(requests[0]!.body.get("MachineDetection")).toBe("Enable")
    expect(requests[0]!.body.get("AsyncAmd")).toBe("true")
    expect(requests[0]!.body.get("AsyncAmdStatusCallback")).toBe("https://voice.example.com/voice/twilio/outgoing/out-1/amd")
    expect(requests[0]!.body.get("AsyncAmdStatusCallbackMethod")).toBe("POST")
  })

  it("fails outbound Twilio API requests with actionable validation and provider errors", async () => {
    await expect(createTwilioOutboundCall({
      accountSid: "",
      authToken: "token-secret",
      to: "+15551234567",
      from: "+15557654321",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
    })).rejects.toThrow("missing Twilio account SID")

    await expect(createTwilioOutboundCall({
      accountSid: "AC123",
      authToken: "",
      to: "+15551234567",
      from: "+15557654321",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
    })).rejects.toThrow("missing Twilio auth token")

    await expect(createTwilioOutboundCall({
      accountSid: "AC123",
      authToken: "token-secret",
      to: "not a phone",
      from: "+15557654321",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
    })).rejects.toThrow("target must be an E.164 phone number")

    await expect(createTwilioOutboundCall({
      accountSid: "AC123",
      authToken: "token-secret",
      to: "+15551234567",
      from: "not a phone",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
    })).rejects.toThrow("caller ID must be an E.164 phone number")

    await expect(createTwilioOutboundCall({
      accountSid: "AC123",
      authToken: "token-secret",
      to: "+15551234567",
      from: "+15557654321",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
    }, async () => new Response("twilio says no", { status: 400 }))).rejects.toThrow("Twilio outbound voice call failed: 400 twilio says no")

    await expect(createTwilioOutboundCall({
      accountSid: "AC123",
      authToken: "token-secret",
      to: "+15551234567",
      from: "+15557654321",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
    }, async () => new Response(JSON.stringify({ message: "number blocked" }), { status: 403 }))).rejects.toThrow("Twilio outbound voice call failed: 403 number blocked")

    await expect(createTwilioOutboundCall({
      accountSid: "AC123",
      authToken: "token-secret",
      to: "+15551234567",
      from: "+15557654321",
      twimlUrl: "https://voice.example.com/voice/twilio/outgoing/out-1",
    }, async () => new Response("", { status: 201 }))).resolves.toEqual({
      callSid: undefined,
      status: undefined,
      queueTime: undefined,
    })
  })

  it("updates and lists outbound call jobs while ignoring stale or malformed files", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-jobs-"))
    try {
      await expect(updateTwilioOutboundCallJob(outputDir, "missing", {
        status: "completed",
      })).resolves.toBeNull()

      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "recent",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "recent",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "queued",
      })
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "old",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "old",
        createdAt: "2026-05-08T10:00:00.000Z",
        status: "queued",
      })
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "other-friend",
        agentName: "slugger",
        friendId: "bea",
        to: "+15551234567",
        from: "+15557654321",
        reason: "other friend",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "queued",
      })
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "other-number",
        agentName: "slugger",
        friendId: "ari",
        to: "+15550000000",
        from: "+15557654321",
        reason: "other number",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "queued",
      })
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "invalid-date",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "bad date",
        createdAt: "not a date",
        status: "queued",
      })
      await fs.writeFile(path.join(outputDir, "outbound", "malformed.json"), "{", "utf8")
      await fs.writeFile(path.join(outputDir, "outbound", "wrong-schema.json"), JSON.stringify({
        schemaVersion: 2,
        outboundId: "wrong-schema",
      }), "utf8")
      await fs.writeFile(path.join(outputDir, "outbound", "ignored.txt"), "{}", "utf8")

      await expect(updateTwilioOutboundCallJob(outputDir, "recent", {
        status: "completed",
        updatedAt: "2026-05-08T12:00:10.000Z",
      })).resolves.toMatchObject({
        outboundId: "recent",
        status: "completed",
        updatedAt: "2026-05-08T12:00:10.000Z",
      })

      const recent = await readRecentTwilioOutboundCallJobs({
        outputDir,
        to: "+1 (555) 123-4567",
        friendId: "ari",
        sinceMs: 60_000,
        now: Date.parse("2026-05-08T12:00:30.000Z"),
      })

      expect(recent.map((job) => job.outboundId)).toEqual(["recent"])
      await expect(readRecentTwilioOutboundCallJobs({
        outputDir,
        sinceMs: Number.POSITIVE_INFINITY,
      })).resolves.toEqual(expect.arrayContaining([
        expect.objectContaining({ outboundId: "recent" }),
      ]))
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("starts an agent voice turn when answering inbound calls", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567", To: "+15557654321" }),
      })

      expect(response.statusCode).toBe(200)
      expect(response.headers["content-type"]).toBe("text/xml; charset=utf-8")
      expect(String(response.body)).toContain("<Response>")
      expect(String(response.body)).toContain("<Play>https://voice.example.com/voice/twilio/audio/CA123/twilio-ca123-connected.mp3</Play>")
      expect(String(response.body)).toContain("action=\"https://voice.example.com/voice/twilio/recording\"")
      expect(String(response.body)).toContain("method=\"POST\"")
      expect(String(response.body)).toContain("maxLength=\"30\"")
      expect(String(response.body)).not.toContain("<Say>Connected to Ouro voice")
      expect(String(response.body)).not.toContain("localhost")
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        agentName: "slugger",
        channel: "voice",
        friendId: expect.stringMatching(/^[0-9a-f-]{36}$/),
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}-via-15557654321$/),
        userMessage: expect.stringContaining("A Twilio phone voice call just connected."),
      }))
      expect(options.tts.synthesize).toHaveBeenCalledWith({
        utteranceId: "twilio-CA123-connected",
        text: expect.stringContaining("agent heard: A Twilio phone voice call just connected."),
      })
      expect(await fs.readFile(path.join(outputDir, "CA123", "twilio-ca123-connected.mp3"), "utf8")).toBe("mp3-response")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("starts an inbound agent voice turn even when Twilio omits call and caller identifiers", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: "",
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Play>https://voice.example.com/voice/twilio/audio/incoming/twilio-incoming-connected.mp3</Play>")
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        agentName: "slugger",
        channel: "voice",
        friendId: expect.stringMatching(/^[0-9a-f-]{36}$/),
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}$/),
        userMessage: expect.stringContaining("Twilio did not provide caller ID."),
      }))
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        userMessage: expect.stringContaining("Twilio did not provide the dialed line."),
      }))
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("can answer inbound calls with a bidirectional Twilio Media Stream", async () => {
    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      transportMode: "media-stream",
    })

    const response = await bridge.handle({
      method: "POST",
      path: "/voice/twilio/incoming",
      headers: {},
      body: formBody({ CallSid: "CA123", From: "+15551234567", To: "+15557654321" }),
    })

    expect(response.statusCode).toBe(200)
    expect(String(response.body)).toContain("<Connect action=\"https://voice.example.com/voice/twilio/stream-ended\" method=\"POST\"><Stream url=\"wss://voice.example.com/voice/twilio/media-stream\">")
    expect(String(response.body)).toContain("<Parameter name=\"OuroToken\" value=\"")
    // Identity stays on the server: nothing about the caller or the greeting rides on the stream.
    for (const name of ["From", "To", "Agent", "FriendId", "GreetingJobId", "Direction", "OutboundId"]) {
      expect(String(response.body)).not.toContain(`<Parameter name="${name}"`)
    }
    expect(String(response.body)).not.toContain("+15551234567")
    expect(String(response.body)).not.toContain("<Record")
    expect(String(response.body)).not.toContain("<Play>")
  })

  it("can answer inbound calls by dialing OpenAI SIP", async () => {
    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      conversationEngine: "openai-sip",
      openaiRealtime: { apiKey: "openai-secret", model: "gpt-realtime-2", voice: "cedar" },
      openaiSip: { projectId: "proj_test", allowUnsignedWebhooks: true },
    })

    const response = await bridge.handle({
      method: "POST",
      path: "/voice/twilio/incoming",
      headers: {},
      body: formBody({ CallSid: "CA123", From: "+15551234567", To: "+15557654321" }),
    })

    expect(response.statusCode).toBe(200)
    expect(String(response.body)).toContain("<Dial><Sip>")
    expect(String(response.body)).not.toContain("answerOnBridge")
    expect(String(response.body)).toContain("sip:proj_test@sip.api.openai.com;transport=tls?")
    expect(String(response.body)).toContain("X-Ouro-Agent=slugger")
    expect(String(response.body)).toContain("X-Ouro-Call-Sid=CA123")
    expect(String(response.body)).toMatch(/X-Ouro-Call-Token=[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+/)
    // Caller details are recorded server-side, not placed in SIP headers.
    for (const name of ["X-Ouro-Direction", "X-Ouro-From", "X-Ouro-To", "X-Ouro-Friend-Id"]) {
      expect(String(response.body)).not.toContain(name)
    }
    expect(String(response.body)).not.toContain("<Connect><Stream")
    expect(String(response.body)).not.toContain("<Record")
  })

  it("fails OpenAI SIP webhooks closed on unsigned, invalid, or incomplete payloads", async () => {
    const bridgeWithoutSigningConfig = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      conversationEngine: "openai-sip",
      openaiRealtime: { apiKey: "openai-secret", model: "gpt-realtime-2", voice: "cedar" },
      openaiSip: { projectId: "proj_test" },
    })

    const unsigned = await bridgeWithoutSigningConfig.handle({
      method: "POST",
      path: "/voice/agents/slugger/sip/openai",
      headers: {},
      body: JSON.stringify({ type: "realtime.call.incoming" }),
    })
    expect(unsigned).toMatchObject({
      statusCode: 401,
      body: "OpenAI SIP webhook signing secret is not configured",
    })

    const webhookSecret = `whsec_${Buffer.from("sip-webhook-secret").toString("base64")}`
    const bridgeWithSecret = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      conversationEngine: "openai-sip",
      openaiRealtime: { apiKey: "openai-secret", model: "gpt-realtime-2", voice: "cedar" },
      openaiSip: { projectId: "proj_test", webhookSecret },
    })
    const invalidSignature = await bridgeWithSecret.handle({
      method: "POST",
      path: "/voice/agents/slugger/sip/openai",
      headers: {
        "webhook-id": "evt_bad",
        "webhook-timestamp": String(Math.floor(Date.now() / 1_000)),
        "webhook-signature": "v1,bad",
      },
      body: JSON.stringify({ type: "realtime.call.incoming" }),
    })
    expect(invalidSignature).toMatchObject({
      statusCode: 400,
      body: "invalid OpenAI webhook signature",
    })

    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      conversationEngine: "openai-sip",
      openaiRealtime: { apiKey: "openai-secret", model: "gpt-realtime-2", voice: "cedar" },
      openaiSip: { projectId: "proj_test", allowUnsignedWebhooks: true },
    })
    await expect(bridge.handle({
      method: "POST",
      path: "/voice/agents/slugger/sip/openai",
      headers: {},
      body: "{",
    })).resolves.toMatchObject({
      statusCode: 400,
      body: "invalid OpenAI webhook payload",
    })
    await expect(bridge.handle({
      method: "POST",
      path: "/voice/agents/slugger/sip/openai",
      headers: {},
      body: JSON.stringify({ type: "realtime.call.ended" }),
    })).resolves.toMatchObject({
      statusCode: 200,
      body: "ok",
    })
    await expect(bridge.handle({
      method: "POST",
      path: "/voice/agents/slugger/sip/openai",
      headers: {},
      body: JSON.stringify({ type: "realtime.call.incoming", data: { sip_headers: [] } }),
    })).resolves.toMatchObject({
      statusCode: 400,
      body: "missing OpenAI SIP call metadata",
    })
  })

  it("accepts OpenAI SIP webhooks and controls the realtime call", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-openai-sip-"))
    const agentRoot = path.join(outputDir, "slugger.ouro")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiRequests: Array<{ input: string; body: string; auth: string | null }> = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}/v1/realtime`
    const webhookSecret = `whsec_${Buffer.from("sip-webhook-secret").toString("base64")}`
    const mcpAcquire = vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    try {
      await fs.mkdir(path.join(agentRoot, "friends"), { recursive: true })
      const now = new Date().toISOString()
      await fs.writeFile(path.join(agentRoot, "friends", "ari.json"), JSON.stringify({
        id: "ari",
        name: "Ari",
        role: "primary",
        trustLevel: "family",
        connections: [],
        externalIds: [{ provider: "imessage-handle", externalId: "+15551234567", linkedAt: now }],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        totalTokens: 0,
        createdAt: now,
        updatedAt: now,
        schemaVersion: 1,
        kind: "human",
      }, null, 2))

      openaiServer.on("connection", (ws, request) => {
        openaiSockets.push(ws as WebSocket)
        expect(request.url).toContain("call_id=call_123")
        expect(request.headers.authorization).toBe("Bearer openai-secret")
        ws.on("message", (raw) => {
          openaiMessages.push(JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>)
        })
      })

      const bridge = createTwilioPhoneBridge({
        ...baseBridgeOptions(outputDir),
        agentRoot,
        conversationEngine: "openai-sip",
        openaiRealtime: {
          apiKey: "openai-secret",
          model: "gpt-realtime-2",
          voice: "cedar",
          voiceStyle: "scrappy, upbeat, warm, lightly British",
          voiceSpeed: 1.08,
        },
        openaiSip: {
          projectId: "proj_test",
          webhookPath: "/voice/agents/slugger/sip/openai",
          webhookSecret,
          apiBaseUrl: "https://api.openai.test/v1",
          websocketBaseUrl: openaiUrl,
          fetch: vi.fn(async (input, init) => {
            const headers = init.headers instanceof Headers ? init.headers : new Headers(init.headers)
            openaiRequests.push({
              input,
              body: String(init.body ?? ""),
              auth: headers.get("authorization"),
            })
            return new Response("", { status: 200 })
          }),
        },
      })
      const payload = JSON.stringify({
        type: "realtime.call.incoming",
        data: {
          call_id: "call_123",
          sip_headers: sipHeaders([
            { name: "X-Ouro-From", value: "+15551234567" },
            { name: "X-Ouro-To", value: "+15557654321" },
            { name: "X-Ouro-Friend-Id", value: "ari" },
          ]),
        },
      })
      const timestamp = String(Math.floor(Date.now() / 1_000))
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/agents/slugger/sip/openai",
        headers: {
          "webhook-id": "evt_123",
          "webhook-timestamp": timestamp,
          "webhook-signature": `v1,${computeOpenAIWebhookSignature({
            secret: webhookSecret,
            webhookId: "evt_123",
            timestamp,
            payload,
          })}`,
        },
        body: payload,
      })

      expect(response.statusCode).toBe(200)
      await vi.waitFor(() => expect(openaiRequests.some((request) => request.input.endsWith("/realtime/calls/call_123/accept"))).toBe(true), { timeout: 10_000 })
      const accept = openaiRequests.find((request) => request.input.endsWith("/realtime/calls/call_123/accept"))!
      expect(accept.auth).toBe("Bearer openai-secret")
      const acceptBody = JSON.parse(accept.body) as {
        type?: string
        model?: string
        instructions?: string
        audio?: { output?: { voice?: string; speed?: number } }
        tools?: Array<{ name: string }>
      }
      expect(acceptBody).toMatchObject({
        type: "realtime",
        model: "gpt-realtime-2",
        audio: { output: { voice: "cedar", speed: 1.08 } },
      })
      expect(acceptBody.instructions).toContain("Phone voice target: scrappy, upbeat, warm, lightly British")
      expect(acceptBody.instructions).toContain("Resolved voice friend: Ari (friendId=ari, trust=family")
      expect(acceptBody.instructions).toContain("source=tone")
      expect(acceptBody.tools?.some((tool) => tool.name === "voice_end_call")).toBe(true)
      expect(acceptBody.tools?.some((tool) => tool.name === "voice_play_audio")).toBe(true)
      expect(acceptBody.tools?.some((tool) => tool.name === "web_search")).toBe(true)

      await vi.waitFor(() => expect(openaiMessages.some((event) => event.type === "response.create")).toBe(true), { timeout: 10_000 })
      const greeting = openaiMessages.find((event) => event.type === "response.create") as { response?: { instructions?: string } }
      expect(greeting.response?.instructions).toContain("A phone voice call just connected over OpenAI SIP.")
      // A response's own instructions replace the session's, so the greeting must carry the agent's identity itself.
      expect(greeting.response?.instructions).toContain("You are slugger.")
      expect(greeting.response?.instructions).toContain("never call yourself ChatGPT")
      expect(greeting.response?.instructions).toContain("Phone voice target for this first turn: scrappy, upbeat, warm, lightly British")

      openaiSockets[0]?.send(JSON.stringify({
        type: "conversation.item.input_audio_transcription.completed",
        transcript: "hello there",
      }))
      openaiSockets[0]?.send(JSON.stringify({
        type: "response.output_audio_transcript.done",
        transcript: "Hi, Ari.",
      }))
      await vi.waitFor(async () => {
        await fs.access(path.join(agentRoot, "state", "sessions", "ari", "voice", "twilio-phone-ari-via-15557654321.json"))
        const saved = loadSession(path.join(agentRoot, "state", "sessions", "ari", "voice", "twilio-phone-ari-via-15557654321.json"))
        expect(saved?.messages.some((message) => message.role === "user" && message.content === "hello there")).toBe(true)
        expect(saved?.messages.some((message) => message.role === "assistant" && message.content === "Hi, Ari.")).toBe(true)
      })

      const greetingResponseCreateCount = openaiMessages.filter((event) => event.type === "response.create").length
      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        call_id: "tool-before-created",
        name: "voice_play_audio",
        arguments: JSON.stringify({ source: "tone", label: "early beep", toneHz: 550, durationMs: 80 }),
      }))
      await vi.waitFor(() => expect(openaiMessages.some((event) => {
        if (event.type !== "conversation.item.create") return false
        const item = event.item as { type?: string; call_id?: string; output?: string } | undefined
        return item?.type === "function_call_output"
          && item.call_id === "tool-before-created"
          && item.output?.includes("Render the requested audio cue now")
      })).toBe(true), { timeout: 10_000 })
      expect(openaiMessages.filter((event) => event.type === "response.create")).toHaveLength(greetingResponseCreateCount)
      openaiSockets[0]?.send(JSON.stringify({ type: "response.created", response: { id: "resp-greeting" } }))
      openaiSockets[0]?.send(JSON.stringify({ type: "response.done", response: { id: "resp-greeting" } }))
      await vi.waitFor(() => {
        expect(openaiMessages.filter((event) => event.type === "response.create").length).toBeGreaterThan(greetingResponseCreateCount)
      }, { timeout: 10_000 })

      const followupResponseCreateCount = openaiMessages.filter((event) => event.type === "response.create").length
      openaiSockets[0]?.send(JSON.stringify({ type: "response.created", response: { id: "resp-followup" } }))
      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        call_id: "tool-queued-audio",
        name: "voice_play_audio",
        arguments: JSON.stringify({ source: "tone", label: "queued beep", toneHz: 660, durationMs: 80 }),
      }))
      await vi.waitFor(() => expect(openaiMessages.some((event) => {
        if (event.type !== "conversation.item.create") return false
        const item = event.item as { type?: string; call_id?: string; output?: string } | undefined
        return item?.type === "function_call_output"
          && item.call_id === "tool-queued-audio"
          && item.output?.includes("Render the requested audio cue now")
      })).toBe(true), { timeout: 10_000 })
      expect(openaiMessages.filter((event) => event.type === "response.create")).toHaveLength(followupResponseCreateCount)
      openaiSockets[0]?.send(JSON.stringify({ type: "response.done", response: { id: "resp-followup" } }))
      await vi.waitFor(() => {
        expect(openaiMessages.filter((event) => event.type === "response.create").length).toBeGreaterThan(followupResponseCreateCount)
      }, { timeout: 10_000 })

      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        response_id: "resp-audio",
        call_id: "tool-audio",
        name: "voice_play_audio",
        arguments: JSON.stringify({ source: "tone", label: "latency beep", toneHz: 880, durationMs: 500 }),
      }))
      openaiSockets[0]?.send(JSON.stringify({ type: "response.done", response: { id: "resp-audio" } }))
      await vi.waitFor(() => expect(openaiMessages.some((event) => {
        if (event.type !== "conversation.item.create") return false
        const item = event.item as { type?: string; call_id?: string; output?: string } | undefined
        return item?.type === "function_call_output"
          && item.call_id === "tool-audio"
          && item.output?.includes("Render the requested audio cue now")
      })).toBe(true), { timeout: 10_000 })
      expect(openaiMessages.some((event) => event.type === "response.create")).toBe(true)

      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        response_id: "resp-end",
        call_id: "tool-end",
        name: "voice_end_call",
        arguments: JSON.stringify({ reason: "caller said goodbye" }),
      }))
      openaiSockets[0]?.send(JSON.stringify({ type: "response.done", response: { id: "resp-end" } }))
      await vi.waitFor(() => expect(openaiRequests.some((request) => request.input.endsWith("/realtime/calls/call_123/hangup"))).toBe(true), { timeout: 10_000 })
      await vi.waitFor(() => expect(openaiMessages.some((event) => {
        if (event.type !== "conversation.item.create") return false
        const item = event.item as { type?: string; call_id?: string; output?: string } | undefined
        return item?.type === "function_call_output" && item.call_id === "tool-end" && item.output?.includes("voice call ending")
      })).toBe(true), { timeout: 10_000 })
      expect(mcpAcquire).toHaveBeenCalledWith({ agentName: "slugger", agentRoot })
    } finally {
      for (const openaiSocket of openaiSockets) {
        if (openaiSocket.readyState === WebSocket.OPEN) await closeSocket(openaiSocket)
      }
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
      mcpAcquire.mockRestore()
    }
  }, 20_000)

  it("starts outbound SIP greetings immediately while preserving later human AMD status", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-openai-sip-amd-human-"))
    const openai = await startOpenAISipMock("call_human")
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-sip-human",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "quick voice check",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      const bridge = createTwilioPhoneBridge({
        ...baseBridgeOptions(outputDir),
        conversationEngine: "openai-sip",
        openaiRealtime: { apiKey: "openai-secret", model: "gpt-realtime-2", voice: "cedar" },
        openaiSip: {
          projectId: "proj_test",
          webhookPath: "/voice/agents/slugger/sip/openai",
          allowUnsignedWebhooks: true,
          apiBaseUrl: "https://api.openai.test/v1",
          websocketBaseUrl: openai.websocketBaseUrl,
          fetch: openai.openaiFetch,
        },
      })
      const outgoing = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-sip-human",
        headers: {},
        body: formBody({ CallSid: "CATWILIOHUMAN", From: "+15557654321", To: "+15551234567" }),
      })
      expect(String(outgoing.body)).toContain("<Dial><Sip>")
      expect(String(outgoing.body)).not.toContain("answerOnBridge")

      const sipResponse = await bridge.handle({
        method: "POST",
        path: "/voice/agents/slugger/sip/openai",
        headers: {},
        body: JSON.stringify({
          type: "realtime.call.incoming",
          data: {
            call_id: "call_human",
            sip_headers: sipHeaders([
              { name: "X-Ouro-Direction", value: "outbound" },
              { name: "X-Ouro-From", value: "+15551234567" },
              { name: "X-Ouro-To", value: "+15557654321" },
              { name: "X-Ouro-Friend-Id", value: "ari" },
              { name: "X-Ouro-Outbound-Id", value: "out-sip-human" },
              { name: "X-Ouro-Reason", value: "quick voice check" },
            ]),
          },
        }),
      })
      expect(sipResponse.statusCode).toBe(200)
      await vi.waitFor(() => expect(openai.openaiRequests.some((request) => request.input.endsWith("/realtime/calls/call_human/accept"))).toBe(true), { timeout: 10_000 })
      const accept = openai.openaiRequests.find((request) => request.input.endsWith("/realtime/calls/call_human/accept"))!
      const acceptBody = JSON.parse(accept.body) as { audio?: { input?: { turn_detection?: { create_response?: boolean } } } }
      expect(acceptBody.audio?.input?.turn_detection?.create_response).toBe(false)
      await vi.waitFor(() => expect(openai.openaiSockets.length).toBe(1), { timeout: 10_000 })
      await vi.waitFor(() => expect(openai.openaiMessages.some((event) => event.type === "response.create")).toBe(true), { timeout: 10_000 })

      const amd = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-sip-human/amd",
        headers: {},
        body: formBody({ CallSid: "CATWILIOHUMAN", AnsweredBy: "human" }),
      })
      expect(amd.statusCode).toBe(200)
      expect(openai.openaiRequests.some((request) => request.input.endsWith("/realtime/calls/call_human/hangup"))).toBe(false)
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-sip-human"), "utf8")) as { status?: string; answeredBy?: string }
      expect(saved.status).toBe("answered")
      expect(saved.answeredBy).toBe("human")
    } finally {
      await openai.close()
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 20_000)

  it("keeps outbound SIP greetings alive when AMD returns unknown without waiting for caller audio", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-openai-sip-amd-unknown-human-"))
    const openai = await startOpenAISipMock("call_unknown_human")
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-sip-unknown-human",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "quick voice check",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      const bridge = createTwilioPhoneBridge({
        ...baseBridgeOptions(outputDir),
        conversationEngine: "openai-sip",
        openaiRealtime: { apiKey: "openai-secret", model: "gpt-realtime-2", voice: "cedar" },
        openaiSip: {
          projectId: "proj_test",
          webhookPath: "/voice/agents/slugger/sip/openai",
          allowUnsignedWebhooks: true,
          apiBaseUrl: "https://api.openai.test/v1",
          websocketBaseUrl: openai.websocketBaseUrl,
          fetch: openai.openaiFetch,
        },
      })
      await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-sip-unknown-human",
        headers: {},
        body: formBody({ CallSid: "CATWILIOUNKNOWN", From: "+15557654321", To: "+15551234567" }),
      })
      const sipResponse = await bridge.handle({
        method: "POST",
        path: "/voice/agents/slugger/sip/openai",
        headers: {},
        body: JSON.stringify({
          type: "realtime.call.incoming",
          data: {
            call_id: "call_unknown_human",
            sip_headers: sipHeaders([
              { name: "X-Ouro-Direction", value: "outbound" },
              { name: "X-Ouro-From", value: "+15551234567" },
              { name: "X-Ouro-To", value: "+15557654321" },
              { name: "X-Ouro-Friend-Id", value: "ari" },
              { name: "X-Ouro-Outbound-Id", value: "out-sip-unknown-human" },
              { name: "X-Ouro-Reason", value: "quick voice check" },
            ]),
          },
        }),
      })
      expect(sipResponse.statusCode).toBe(200)
      await vi.waitFor(() => expect(openai.openaiRequests.some((request) => request.input.endsWith("/realtime/calls/call_unknown_human/accept"))).toBe(true), { timeout: 10_000 })
      await vi.waitFor(() => expect(openai.openaiSockets.length).toBe(1), { timeout: 10_000 })
      await vi.waitFor(() => expect(openai.openaiMessages.some((event) => event.type === "response.create")).toBe(true), { timeout: 10_000 })

      const amd = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-sip-unknown-human/amd",
        headers: {},
        body: formBody({ CallSid: "CATWILIOUNKNOWN", AnsweredBy: "unknown" }),
      })
      expect(amd.statusCode).toBe(200)
      expect(openai.openaiRequests.some((request) => request.input.endsWith("/realtime/calls/call_unknown_human/hangup"))).toBe(false)
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-sip-unknown-human"), "utf8")) as { status?: string; answeredBy?: string }
      expect(saved.status).toBe("answered")
      expect(saved.answeredBy).toBe("unknown")
    } finally {
      await openai.close()
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 20_000)

  it("hangs up outbound SIP calls when async AMD reports voicemail after answer", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-openai-sip-amd-machine-"))
    const openai = await startOpenAISipMock("call_machine")
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-sip-machine",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "quick voice check",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      const bridge = createTwilioPhoneBridge({
        ...baseBridgeOptions(outputDir),
        conversationEngine: "openai-sip",
        openaiRealtime: { apiKey: "openai-secret", model: "gpt-realtime-2", voice: "cedar" },
        openaiSip: {
          projectId: "proj_test",
          webhookPath: "/voice/agents/slugger/sip/openai",
          allowUnsignedWebhooks: true,
          apiBaseUrl: "https://api.openai.test/v1",
          websocketBaseUrl: openai.websocketBaseUrl,
          fetch: openai.openaiFetch,
        },
      })
      const outgoing = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-sip-machine",
        headers: {},
        body: formBody({ CallSid: "CATWILIOMACHINE", From: "+15557654321", To: "+15551234567" }),
      })
      expect(String(outgoing.body)).toContain("<Dial><Sip>")
      expect(String(outgoing.body)).not.toContain("answerOnBridge")

      const sipResponse = await bridge.handle({
        method: "POST",
        path: "/voice/agents/slugger/sip/openai",
        headers: {},
        body: JSON.stringify({
          type: "realtime.call.incoming",
          data: {
            call_id: "call_machine",
            sip_headers: sipHeaders([
              { name: "X-Ouro-Direction", value: "outbound" },
              { name: "X-Ouro-From", value: "+15551234567" },
              { name: "X-Ouro-To", value: "+15557654321" },
              { name: "X-Ouro-Friend-Id", value: "ari" },
              { name: "X-Ouro-Outbound-Id", value: "out-sip-machine" },
              { name: "X-Ouro-Reason", value: "quick voice check" },
            ]),
          },
        }),
      })
      expect(sipResponse.statusCode).toBe(200)
      await vi.waitFor(() => expect(openai.openaiRequests.some((request) => request.input.endsWith("/realtime/calls/call_machine/accept"))).toBe(true), { timeout: 10_000 })
      const accept = openai.openaiRequests.find((request) => request.input.endsWith("/realtime/calls/call_machine/accept"))!
      const acceptBody = JSON.parse(accept.body) as { audio?: { input?: { turn_detection?: { create_response?: boolean } } } }
      expect(acceptBody.audio?.input?.turn_detection?.create_response).toBe(false)
      await vi.waitFor(() => expect(openai.openaiSockets.length).toBe(1), { timeout: 10_000 })
      await vi.waitFor(() => expect(openai.openaiMessages.some((event) => event.type === "response.create")).toBe(true), { timeout: 10_000 })
      // The voicemail greeting is heard as something said on the call.
      openai.openaiSockets[0]!.send(JSON.stringify({
        type: "conversation.item.input_audio_transcription.completed", item_id: "item-menu", transcript: "Please leave a message after the tone.",
      }))
      await vi.waitFor(() => expect(voiceUtterances(outputDir).get("sip-call_machine-item-menu")).not.toBeNull())

      const amd = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-sip-machine/amd",
        headers: {},
        body: formBody({ CallSid: "CATWILIOMACHINE", AnsweredBy: "machine_start" }),
      })
      expect(amd.statusCode).toBe(200)
      await vi.waitFor(() => expect(openai.openaiRequests.some((request) => request.input.endsWith("/realtime/calls/call_machine/hangup"))).toBe(true), { timeout: 10_000 })
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-sip-machine"), "utf8")) as { status?: string; answeredBy?: string; transportCallSid?: string }
      expect(saved.status).toBe("voicemail")
      expect(saved.answeredBy).toBe("machine_start")
      expect(saved.transportCallSid).toBe("CATWILIOMACHINE")
      await vi.waitFor(() => expect(voiceUtterances(outputDir).outcome("sip-call_machine-item-menu")).toMatchObject({
        outcome: "silent", detail: "a voicemail or fax machine answered the call, so it was ended",
      }))
    } finally {
      await openai.close()
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 20_000)

  it("prebuffers media-stream greetings before the WebSocket starts", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      const response = await server.bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567", To: "+15557654321" }),
      })
      const body = String(response.body)
      expect(body).toContain("<Parameter name=\"OuroToken\"")
      expect(body).not.toContain("GreetingJobId")
      expect(options.runSenseTurn).toHaveBeenCalledTimes(1)

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const messages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startFromTwiml(body, { streamSid: "MZ123", callSid: "CA123" }))
      await vi.waitFor(() => expect(messages.length).toBeGreaterThanOrEqual(2))

      expect(messages[0]).toEqual({
        event: "media",
        streamSid: "MZ123",
        media: { payload: Buffer.from("mp3-response").toString("base64") },
      })
      expect(messages[1]).toMatchObject({
        event: "mark",
        streamSid: "MZ123",
      })
      expect(options.runSenseTurn).toHaveBeenCalledTimes(1)
    } finally {
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("bridges Twilio Media Streams directly through OpenAI Realtime when selected", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const friendId = `test-realtime-${Date.now()}`
    const realtimeGreetingPayload = Buffer.alloc(160, 0x7f).toString("base64")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    const options = {
      ...baseBridgeOptions(outputDir),
      agentRoot: path.join(outputDir, "slugger.ouro"),
      defaultFriendId: friendId,
      transportMode: "media-stream" as const,
      conversationEngine: "openai-realtime" as const,
      openaiRealtime: {
        apiKey: "openai-secret",
        apiKeySource: "voice.openaiRealtimeApiKey",
        websocketUrl: openaiUrl,
        model: "gpt-realtime-2",
        voice: "marin",
        voiceStyle: "lightly British and interrupt-friendly",
        voiceSpeed: 1.1,
        reasoningEffort: "low" as const,
      },
    }
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    const mcpAcquire = vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    try {
      openaiServer.on("connection", (ws, request) => {
        openaiSockets.push(ws as WebSocket)
        expect(request.headers.authorization).toBe("Bearer openai-secret")
        ws.on("message", (raw) => {
          const event = JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>
          openaiMessages.push(event)
          if (event.type === "response.create") {
            ws.send(JSON.stringify({
              type: "response.output_audio.delta",
              item_id: "item-greeting",
              content_index: 0,
              delta: realtimeGreetingPayload,
            }))
            ws.send(JSON.stringify({
              type: "response.output_audio_transcript.done",
              transcript: "Hi, you're on with Slugger.",
            }))
            ws.send(JSON.stringify({
              type: "response.done",
              response: { id: "resp-greeting" },
            }))
          }
          if (event.type === "input_audio_buffer.append") {
            ws.send(JSON.stringify({ type: "input_audio_buffer.speech_started" }))
          }
        })
      })

      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      const response = await server.bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CAREALTIME", From: "+15551234567", To: "+15557654321" }),
      })
      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Connect action=\"https://voice.example.com/voice/twilio/stream-ended\" method=\"POST\"><Stream url=\"wss://voice.example.com/voice/twilio/media-stream\">")
      expect(String(response.body)).not.toContain("GreetingJobId")
      expect(options.runSenseTurn).not.toHaveBeenCalled()

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const twilioMessages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZREALTIME",
          callSid: "CAREALTIME",
          customParameters: {
            From: "+15551234567",
            To: "+15557654321",
          },
        }))

      await vi.waitFor(() => expect(openaiMessages.some((event) => event.type === "session.update")).toBe(true), { timeout: 10_000 })
      const sessionUpdate = openaiMessages.find((event) => event.type === "session.update") as { session: Record<string, unknown> }
      expect(sessionUpdate.session).toMatchObject({
        type: "realtime",
        model: "gpt-realtime-2",
        tool_choice: "auto",
        audio: {
          input: {
            format: { type: "audio/pcmu" },
            noise_reduction: { type: "near_field" },
            transcription: { model: "gpt-realtime-whisper" },
            turn_detection: {
              type: "server_vad",
              create_response: false,
              interrupt_response: false,
              threshold: 0.78,
              prefix_padding_ms: 300,
              silence_duration_ms: 900,
              idle_timeout_ms: 7_000,
            },
          },
          output: {
            format: { type: "audio/pcmu" },
            voice: "marin",
            speed: 1.1,
          },
        },
      })
      expect(sessionUpdate.session.instructions).toContain("Phone voice target: lightly British and interrupt-friendly")
      const tools = sessionUpdate.session.tools as Array<{ name: string }>
      expect(tools.some((tool) => tool.name === "voice_end_call")).toBe(true)
      expect(tools.some((tool) => tool.name === "voice_play_audio")).toBe(true)
      expect(tools.some((tool) => tool.name === "speak")).toBe(false)

      await vi.waitFor(() => expect(twilioMessages.some((event) => event.event === "media")).toBe(true))
      expect(twilioMessages.find((event) => event.event === "media")).toEqual({
        event: "media",
        streamSid: "MZREALTIME",
        media: { payload: realtimeGreetingPayload },
      })
      await vi.waitFor(() => expect(twilioMessages.some((event) => event.event === "mark")).toBe(true))
      const playbackMark = twilioMessages.find((event) => event.event === "mark") as { mark?: { name?: string } }
      expect(playbackMark.mark?.name).toMatch(/^rt-/)
      sendSocketJson(socket, {
        event: "mark",
        streamSid: "MZREALTIME",
        mark: { name: playbackMark.mark?.name },
      })

      for (let index = 0; index < 14; index += 1) sendMediaFrame(socket, 0x00)
      await vi.waitFor(() => expect(openaiMessages.some((event) => event.type === "input_audio_buffer.append")).toBe(true))
      await vi.waitFor(() => expect(twilioMessages.some((event) => event.event === "clear")).toBe(true))
      await vi.waitFor(() => expect(openaiMessages.some((event) => event.type === "conversation.item.truncate")).toBe(true))
      expect(openaiMessages.find((event) => event.type === "conversation.item.truncate")).toMatchObject({
        type: "conversation.item.truncate",
        item_id: "item-greeting",
        content_index: 0,
        audio_end_ms: 20,
      })

      const mediaCountBeforeToolAudio = twilioMessages.filter((event) => event.event === "media").length
      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        call_id: "call-play-audio",
        name: "voice_play_audio",
        arguments: JSON.stringify({ source: "tone", label: "test tone", durationMs: 80 }),
      }))
      await vi.waitFor(() => {
        expect(twilioMessages.filter((event) => event.event === "media").length).toBeGreaterThan(mediaCountBeforeToolAudio)
      })
      await vi.waitFor(() => {
        expect(openaiMessages.some((event) => {
          if (event.type !== "conversation.item.create") return false
          const item = event.item as { type?: string; output?: string } | undefined
          return item?.type === "function_call_output" && item.output?.includes("played audio")
        })).toBe(true)
      })

      const responseCreateCount = openaiMessages.filter((event) => event.type === "response.create").length
      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        response_id: "resp-tools",
        call_id: "call-tool-one",
        name: "definitely_missing_voice_tool_one",
        arguments: "{}",
      }))
      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        response_id: "resp-tools",
        call_id: "call-tool-two",
        name: "definitely_missing_voice_tool_two",
        arguments: "{}",
      }))
      openaiSockets[0]?.send(JSON.stringify({
        type: "response.done",
        response: { id: "resp-tools" },
      }))
      await vi.waitFor(() => {
        const outputs = openaiMessages.filter((event) => {
          if (event.type !== "conversation.item.create") return false
          const item = event.item as { type?: string; call_id?: string } | undefined
          return item?.type === "function_call_output" && item.call_id?.startsWith("call-tool-")
        })
        expect(outputs).toHaveLength(2)
      })
      await vi.waitFor(() => {
        // With the floor-control runtime gate, any tool follow-ups that were
        // delayed while the caller still owned the floor flush together after
        // the coordinated resp-tools follow-up releases the gate. Assert at
        // least one new response.create reached the wire — the gate may also
        // flush other previously queued requests in the same release window.
        expect(openaiMessages.filter((event) => event.type === "response.create").length)
          .toBeGreaterThanOrEqual(responseCreateCount + 1)
      })
      expect(options.runSenseTurn).not.toHaveBeenCalled()
      expect(options.tts.synthesize).not.toHaveBeenCalled()
      expect(options.transcriber.transcribe).not.toHaveBeenCalled()
      expect(mcpAcquire).toHaveBeenCalledWith({ agentName: "slugger", agentRoot: options.agentRoot })
    } finally {
      for (const openaiSocket of openaiSockets) {
        if (openaiSocket.readyState === WebSocket.OPEN) await closeSocket(openaiSocket)
      }
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
      mcpAcquire.mockRestore()
    }
  }, 15_000)

  it("resolves Realtime media stream callers without phone metadata as local voice identities", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const agentRoot = path.join(outputDir, "slugger.ouro")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    const twilioSockets: WebSocket[] = []
    try {
      openaiServer.on("connection", (ws) => {
        openaiSockets.push(ws as WebSocket)
        ws.on("message", (raw) => {
          const event = JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>
          openaiMessages.push(event)
          if (event.type === "session.update") {
            ws.send(JSON.stringify({ type: "session.updated", session: event.session ?? {} }))
          }
          if (event.type === "response.create") {
            ws.send(JSON.stringify({ type: "response.done", response: { id: "resp-local", status: "completed" } }))
          }
        })
      })

      server = await startTwilioPhoneBridgeServer({
        ...baseBridgeOptions(outputDir),
        publicBaseUrl: "https://voice.example.com",
        port: 0,
        agentRoot,
        defaultFriendId: "fallback-local",
        transportMode: "media-stream" as const,
        conversationEngine: "openai-realtime" as const,
        openaiRealtime: {
          apiKey: "openai-secret",
          websocketUrl: openaiUrl,
          model: "gpt-realtime-2",
        },
      })

      const startRealtimeSocket = async (
        callSid: string,
        customParameters: Record<string, string>,
        expectedSessionUpdates: number,
      ): Promise<void> => {
        const socket = new WebSocket(`${server!.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
        twilioSockets.push(socket)
        await waitForSocketOpen(socket)
        sendSocketJson(socket, startMessage({
            streamSid: `MZ${callSid}`,
            callSid,
            customParameters,
          }))
        await vi.waitFor(() => {
          expect(openaiMessages.filter((event) => event.type === "session.update")).toHaveLength(expectedSessionUpdates)
        }, { timeout: 10_000 })
        await closeSocket(socket)
      }

      await startRealtimeSocket("CALOCALFRIEND", { FriendId: "local-voice-friend" }, 1)
      await startRealtimeSocket("CALOCALDEFAULT", {}, 2)

      const sessionUpdates = openaiMessages.filter((event): event is { session: { instructions?: string } } =>
        event.type === "session.update" && typeof (event as { session?: { instructions?: unknown } }).session?.instructions === "string",
      )
      const resolved = sessionUpdates.map((event) => event.session.instructions?.match(/friendId=([^,)\s]+)/)?.[1])
      // Neither the client-claimed FriendId nor defaultFriendId decides who an inbound caller is.
      expect(resolved).toHaveLength(2)
      expect(resolved.every((id) => typeof id === "string" && /^[0-9a-f-]{36}$/.test(id))).toBe(true)
      expect(new Set(resolved).size).toBe(2)
      expect(sessionUpdates.some((event) => event.session.instructions?.includes("local-voice-friend") || event.session.instructions?.includes("fallback-local"))).toBe(false)
    } finally {
      for (const socket of twilioSockets) {
        if (socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      }
      for (const openaiSocket of openaiSockets) {
        if (openaiSocket.readyState === WebSocket.OPEN) await closeSocket(openaiSocket)
      }
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 15_000)

  it.each(["openai-sip", "openai-realtime"] as const)("keeps a call alive when saving the transcript fails: %s", async (transport) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-save-fail-"))
    const context = await import("../../../mind/context")
    const events = vi.spyOn(nerves, "emitNervesEvent")
    vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, transport)
      await fixture.waitForSocket()
      await fixture.waitForPublication()
      expect(fixture.publications().length).toBeGreaterThan(0)
      fixture.send({ type: "conversation.item.input_audio_transcription.completed", transcript: "   " })
      const save = vi.spyOn(context, "saveSession").mockImplementation(() => { throw new Error("disk full") })
      fixture.send({ type: "conversation.item.input_audio_transcription.completed", transcript: "hello there" })
      await vi.waitFor(() => expect(events.mock.calls.some(([event]) => (event as { event: string }).event === "senses.voice_transcript_save_error")).toBe(true), { timeout: 10_000 })
      expect(save).toHaveBeenCalled()
      // The session survived: a later tool call still gets an answer.
      save.mockRestore()
      expect(await fixture.call("unadvertised_probe", {}, "after-save-failure")).toMatch(/not advertised|unknown/i)
    } finally {
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it.each(["openai-sip", "openai-realtime"] as const)("never reads the friend store for an unsafe outbound friend id: %s", async (transport) => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-voice-traversal-"))
    const { FileFriendStore } = await import("@ouro.bot/friends")
    const get = vi.spyOn(FileFriendStore.prototype, "get")
    vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
    let fixture: Awaited<ReturnType<typeof startToolSelectionVoice>> | undefined
    try {
      fixture = await startToolSelectionVoice(outputDir, transport, undefined, {
        caller: { friendId: "../agent.json/x", direction: "outbound", outboundId: "out-unsafe" },
      })
      await fixture.waitForSocket()
      expect(get.mock.calls.map(([id]) => id)).not.toContain("../agent.json/x")
      expect(get.mock.calls.every(([id]) => /^[A-Za-z0-9._-]{1,128}$/.test(String(id)) && id !== "." && id !== "..")).toBe(true)
    } finally {
      if (fixture) await fixture.close()
      vi.restoreAllMocks()
      await removeTempDir(outputDir)
    }
  }, 15_000)

  it("plays configured initial audio after an OpenAI Realtime greeting", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const realtimeGreetingPayload = Buffer.alloc(160, 0x7f).toString("base64")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      openaiServer.on("connection", (ws) => {
        openaiSockets.push(ws as WebSocket)
        ws.on("message", (raw) => {
          const event = JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>
          openaiMessages.push(event)
          if (event.type !== "response.create") return
          ws.send(JSON.stringify({
            type: "response.output_audio.delta",
            item_id: "item-greeting",
            content_index: 0,
            delta: realtimeGreetingPayload,
          }))
          ws.send(JSON.stringify({
            type: "response.done",
            response: { id: "resp-greeting" },
          }))
        })
      })

      server = await startTwilioPhoneBridgeServer({
        ...baseBridgeOptions(outputDir),
        publicBaseUrl: "https://voice.example.com",
        port: 0,
        agentRoot: path.join(outputDir, "slugger.ouro"),
        transportMode: "media-stream" as const,
        conversationEngine: "openai-realtime" as const,
        openaiRealtime: {
          apiKey: "openai-secret",
          websocketUrl: openaiUrl,
          model: "gpt-realtime-2",
        },
      })
      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const twilioMessages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZINITIAL",
          callSid: "CAINITIAL",
          customParameters: {
            From: "+15551234567",
            To: "+15557654321",
            InitialAudio: JSON.stringify({ source: "tone", label: "hello tone", toneHz: 440, durationMs: 80 }),
          },
        }))

      await vi.waitFor(() => expect(openaiMessages.some((event) => event.type === "session.update")).toBe(true), { timeout: 10_000 })
      await vi.waitFor(() => expect(twilioMessages.some((event) =>
        event.event === "media" && (event as { media?: { payload?: string } }).media?.payload === realtimeGreetingPayload,
      )).toBe(true))
      await vi.waitFor(() => expect(twilioMessages.some((event) =>
        event.event === "media" && (event as { media?: { payload?: string } }).media?.payload !== realtimeGreetingPayload,
      )).toBe(true))
    } finally {
      for (const openaiSocket of openaiSockets) {
        if (openaiSocket.readyState === WebSocket.OPEN) await closeSocket(openaiSocket)
      }
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 15_000)

  it("answers outbound call webhooks as the trusted friend's stable voice session", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-1",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "check in about the voice alpha",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
        initialAudio: { source: "tone", label: "hello tone", toneHz: 440, durationMs: 80 },
      })
      const options = {
        ...baseBridgeOptions(outputDir),
        transportMode: "media-stream" as const,
      }
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-1",
        headers: {},
        body: formBody({ CallSid: "CAOUT", From: "+15557654321", To: "+15551234567" }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Connect action=\"https://voice.example.com/voice/twilio/stream-ended\" method=\"POST\"><Stream url=\"wss://voice.example.com/voice/twilio/media-stream\">")
      expect(String(response.body)).toContain("<Parameter name=\"OuroToken\" value=\"")
      for (const name of ["Direction", "Remote", "Line", "FriendId", "OutboundId", "Reason", "InitialAudio", "GreetingJobId"]) {
        expect(String(response.body)).not.toContain(`<Parameter name="${name}"`)
      }
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        friendId: "ari",
        sessionKey: "twilio-phone-ari-via-15557654321",
        userMessage: expect.stringContaining("A Twilio outbound phone voice call was answered."),
      }))
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        userMessage: expect.stringContaining("check in about the voice alpha"),
      }))
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-1"), "utf8")) as { status?: string; transportCallSid?: string }
      expect(saved.status).toBe("answered")
      expect(saved.transportCallSid).toBe("CAOUT")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("can route outbound OpenAI calls through Media Streams even when inbound calls use SIP", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      openaiServer.on("connection", (ws) => {
        openaiSockets.push(ws as WebSocket)
        ws.on("message", (raw) => {
          openaiMessages.push(JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>)
        })
      })
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-realtime-override",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "avoid second-ring SIP bridgeback",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      const options = {
        ...baseBridgeOptions(outputDir),
        publicBaseUrl: "https://voice.example.com",
        port: 0,
        transportMode: "media-stream",
        conversationEngine: "openai-sip",
        outboundConversationEngine: "openai-realtime",
        openaiRealtime: { apiKey: "openai-secret", websocketUrl: openaiUrl, model: "gpt-realtime-2", voice: "cedar" },
        openaiSip: {
          projectId: "proj_test",
          webhookPath: "/voice/agents/slugger/sip/openai",
          allowUnsignedWebhooks: true,
        },
      } as const
      server = await startTwilioPhoneBridgeServer(options)
      const response = await server.bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-realtime-override",
        headers: {},
        body: formBody({ CallSid: "CAOUTREALTIME", From: "+15557654321", To: "+15551234567" }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Connect action=\"https://voice.example.com/voice/twilio/stream-ended\" method=\"POST\"><Stream url=\"wss://voice.example.com/voice/twilio/media-stream\">")
      expect(String(response.body)).not.toContain("<Dial><Sip>")
      expect(String(response.body)).toContain("<Parameter name=\"OuroToken\"")

      // The engine for this outbound call rides in the server-side record, not in the stream URL.
      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startFromTwiml(response.body, { streamSid: "MZOUTREALTIME", callSid: "CAOUTREALTIME" }))
      await vi.waitFor(() => expect(openaiMessages.some((event) => event.type === "session.update")).toBe(true), { timeout: 10_000 })
      expect(options.runSenseTurn).not.toHaveBeenCalled()
    } finally {
      for (const openaiSocket of openaiSockets) {
        if (openaiSocket.readyState === WebSocket.OPEN) await closeSocket(openaiSocket)
      }
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 15_000)

  it("hangs up outbound calls answered by voicemail before starting an agent voice turn", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-machine",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "check in about the voice alpha",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      const options = {
        ...baseBridgeOptions(outputDir),
        transportMode: "media-stream" as const,
      }
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-machine",
        headers: {},
        body: formBody({ CallSid: "CAOUT", From: "+15557654321", To: "+15551234567", AnsweredBy: "machine_start" }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Hangup />")
      expect(options.runSenseTurn).not.toHaveBeenCalled()
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-machine"), "utf8")) as { status?: string; answeredBy?: string; events?: Array<{ status: string; answeredBy?: string }> }
      expect(saved.status).toBe("voicemail")
      expect(saved.answeredBy).toBe("machine_start")
      expect(saved.events?.at(-1)).toMatchObject({ status: "voicemail", answeredBy: "machine_start" })
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("hangs up outbound calls answered by fax before starting an agent voice turn", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-fax",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "check in about the voice alpha",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      const options = {
        ...baseBridgeOptions(outputDir),
        transportMode: "media-stream" as const,
      }
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-fax",
        headers: {},
        body: formBody({ CallSid: "CAFAX", From: "+15557654321", To: "+15551234567", AnsweredBy: "fax" }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Hangup />")
      expect(options.runSenseTurn).not.toHaveBeenCalled()
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-fax"), "utf8")) as { status?: string; answeredBy?: string }
      expect(saved.status).toBe("fax")
      expect(saved.answeredBy).toBe("fax")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("uses prewarmed outbound greetings instead of making humans wait after answer", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const greetingDir = path.join(outputDir, "outbound-greetings", "out-prewarm")
    const greetingPath = path.join(greetingDir, "greeting.audio")
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      await fs.mkdir(greetingDir, { recursive: true })
      await fs.writeFile(greetingPath, Buffer.from("ulaw-ready"))
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-prewarm",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "say the phone bridge is ready",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
        prewarmedGreeting: {
          utteranceId: "twilio-out-prewarm-outbound-connected",
          audioPath: greetingPath,
          mimeType: "audio/x-mulaw;rate=8000",
          byteLength: Buffer.byteLength("ulaw-ready"),
          preparedAt: "2026-05-08T11:59:58.000Z",
        },
      })
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      const response = await server.bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-prewarm",
        headers: {},
        body: formBody({ CallSid: "CAOUTPRE", From: "+15557654321", To: "+15551234567" }),
      })
      expect(options.runSenseTurn).not.toHaveBeenCalled()
      expect(String(response.body)).toContain("<Parameter name=\"OuroToken\"")

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZ123",
          callSid: "CAOUTPRE",
          customParameters: {
            From: "+15557654321",
            To: "+15551234567",
            Direction: "outbound",
            Remote: "+15551234567",
            Line: "+15557654321",
            FriendId: "ari",
            OutboundId: "out-prewarm",
            GreetingJobId: "twilio-CAOUTPRE-outbound-connected",
          },
        }))
      const media = await waitForSocketMessage(socket)
      expect(media).toEqual({
        event: "media",
        streamSid: "MZ123",
        media: { payload: Buffer.from("ulaw-ready").toString("base64") },
      })
    } finally {
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("falls back to a live outbound greeting when a prewarmed artifact is unavailable", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-prewarm-missing",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "say the phone bridge is ready",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
        prewarmedGreeting: {
          utteranceId: "twilio-out-prewarm-missing-outbound-connected",
          audioPath: path.join(outputDir, "missing.audio"),
          mimeType: "audio/x-mulaw;rate=8000",
          byteLength: 10,
          preparedAt: "2026-05-08T11:59:58.000Z",
        },
      })
      const options = {
        ...baseBridgeOptions(outputDir),
        transportMode: "media-stream" as const,
      }
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-prewarm-missing",
        headers: {},
        body: formBody({ CallSid: "CAOUTMISS", From: "+15557654321", To: "+15551234567" }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Parameter name=\"OuroToken\"")
      expect(options.runSenseTurn).toHaveBeenCalledTimes(1)
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("streams prebuffered outbound greetings over the Media Stream socket", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-2",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "say the phone bridge is ready",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      const response = await server.bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-2",
        headers: {},
        body: formBody({ CallSid: "CAOUT2", From: "+15557654321", To: "+15551234567" }),
      })
      expect(String(response.body)).toContain("<Parameter name=\"OuroToken\"")

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const messages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZ123",
          callSid: "CAOUT2",
          customParameters: {
            From: "+15557654321",
            To: "+15551234567",
            Direction: "outbound",
            Remote: "+15551234567",
            Line: "+15557654321",
            FriendId: "ari",
            OutboundId: "out-2",
            GreetingJobId: "twilio-CAOUT2-outbound-connected",
          },
        }))
      await vi.waitFor(() => expect(messages.length).toBeGreaterThanOrEqual(2))
      expect(messages[0]).toEqual({
        event: "media",
        streamSid: "MZ123",
        media: { payload: Buffer.from("mp3-response").toString("base64") },
      })
      expect(options.runSenseTurn).toHaveBeenCalledTimes(1)
    } finally {
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("records outbound call status callbacks", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-status",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "status test",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      const bridge = createTwilioPhoneBridge(baseBridgeOptions(outputDir))
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-status/status",
        headers: {},
        body: formBody({ CallSid: "CAOUT", CallStatus: "completed", AnsweredBy: "human" }),
      })
      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toBe("ok")
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-status"), "utf8")) as { status?: string; events?: Array<{ status: string; answeredBy?: string }> }
      expect(saved.status).toBe("completed")
      expect(saved.events?.at(-1)).toMatchObject({ status: "completed", answeredBy: "human" })
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("records voicemail status callbacks as terminal non-human answers", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-machine-status",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "status test",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "requested",
      })
      const bridge = createTwilioPhoneBridge(baseBridgeOptions(outputDir))
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-machine-status/status",
        headers: {},
        body: formBody({ CallSid: "CAOUT", CallStatus: "in-progress", AnsweredBy: "machine_end_beep" }),
      })
      expect(response.statusCode).toBe(200)
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-machine-status"), "utf8")) as { status?: string; answeredBy?: string; events?: Array<{ status: string; answeredBy?: string }> }
      expect(saved.status).toBe("voicemail")
      expect(saved.answeredBy).toBe("machine_end_beep")
      expect(saved.events?.at(-1)).toMatchObject({ status: "voicemail", answeredBy: "machine_end_beep" })
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("records human async AMD callbacks without ending the outbound call", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-human-amd",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "status test",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "answered",
      })
      const bridge = createTwilioPhoneBridge(baseBridgeOptions(outputDir))
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-human-amd/amd",
        headers: {},
        body: formBody({ CallSid: "CAOUT", AnsweredBy: "human" }),
      })
      expect(response.statusCode).toBe(200)
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-human-amd"), "utf8")) as { status?: string; answeredBy?: string; events?: Array<{ status: string; answeredBy?: string }> }
      expect(saved.status).toBe("answered")
      expect(saved.answeredBy).toBe("human")
      expect(saved.events?.at(-1)).toMatchObject({ status: "amd-human", answeredBy: "human" })
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("streams the agent greeting over a Twilio Media Stream WebSocket", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const messages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZ123",
          callSid: "CA123",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))
      await vi.waitFor(() => expect(messages.length).toBeGreaterThanOrEqual(2))
      const media = messages[0]
      const mark = messages[1]

      expect(media).toEqual({
        event: "media",
        streamSid: "MZ123",
        media: { payload: Buffer.from("mp3-response").toString("base64") },
      })
      expect(mark).toMatchObject({
        event: "mark",
        streamSid: "MZ123",
      })
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        channel: "voice",
        friendId: expect.stringMatching(/^[0-9a-f-]{36}$/),
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}-via-15557654321$/),
        userMessage: expect.stringContaining("A Twilio phone voice call just connected."),
      }))

    } finally {
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps caller speech during playback as a barge-in follow-up on Media Streams", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    let releaseGreeting: (() => void) | undefined
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    options.transcriber.transcribe = vi.fn(async (request) => buildVoiceTranscript({
      utteranceId: request.utteranceId,
      text: "wait actually",
      audioPath: request.audioPath,
      source: "whisper.cpp",
    }))
    options.tts.synthesize = vi.fn(async (request) => {
      if (request.utteranceId.endsWith("connected")) {
        request.onAudioChunk?.(Buffer.from("greet"))
        await new Promise<void>((resolve) => {
          releaseGreeting = resolve
        })
        return {
          utteranceId: request.utteranceId,
          audio: Buffer.from("greet"),
          byteLength: 5,
          chunkCount: 1,
          modelId: "eleven_flash_v2_5",
          voiceId: "voice_123",
          mimeType: "audio/x-mulaw;rate=8000",
        }
      }
      request.onAudioChunk?.(Buffer.from("reply"))
      return {
        utteranceId: request.utteranceId,
        audio: Buffer.from("reply"),
        byteLength: 5,
        chunkCount: 1,
        modelId: "eleven_flash_v2_5",
        voiceId: "voice_123",
        mimeType: "audio/x-mulaw;rate=8000",
      }
    })

    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const messages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZ123",
          callSid: "CA123",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))

      const greetingMedia = await waitForSocketMessage(socket)
      expect(greetingMedia).toMatchObject({ event: "media" })

      for (let index = 0; index < 8; index += 1) sendMediaFrame(socket, 0x00)
      for (let index = 0; index < 36; index += 1) sendMediaFrame(socket, 0xff)

      const clear = await waitForSocketMessage(socket)
      expect(clear).toEqual({ event: "clear", streamSid: "MZ123" })
      releaseGreeting?.()

      const followUpMedia = await waitForSocketMessage(socket)
      expect(followUpMedia).toEqual({
        event: "media",
        streamSid: "MZ123",
        media: { payload: Buffer.from("reply").toString("base64") },
      })
      expect(options.transcriber.transcribe).toHaveBeenCalledWith(expect.objectContaining({
        utteranceId: "twilio-CA123-1",
        audioPath: expect.stringContaining("twilio-CA123-1.wav"),
      }))
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        userMessage: expect.stringContaining("Caller said: wait actually"),
      }))
    } finally {
      releaseGreeting?.()
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("lets the agent end a Media Stream call after spoken playback finishes", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    options.runSenseTurn = vi.fn(async (request) => {
      await request.toolContext?.voiceCall?.requestEnd("caller said goodbye")
      await request.deliverySink?.onDelivery({ kind: "settle", text: "Talk soon." })
      return {
        response: "Talk soon.",
        ponderDeferred: false,
        deliveries: [{ kind: "settle" as const, text: "Talk soon." }],
        deliveryFailures: [],
      }
    })
    options.tts.synthesize = vi.fn(async (request) => {
      request.onAudioChunk?.(Buffer.from("bye"))
      return {
        utteranceId: request.utteranceId,
        audio: Buffer.from("bye"),
        byteLength: 3,
        chunkCount: 1,
        modelId: "eleven_flash_v2_5",
        voiceId: "voice_123",
        mimeType: "audio/x-mulaw;rate=8000",
      }
    })

    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const messages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZ123",
          callSid: "CAEND",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))
      await vi.waitFor(() => expect(messages.length).toBeGreaterThanOrEqual(2))

      const media = messages[0]
      expect(media).toEqual({
        event: "media",
        streamSid: "MZ123",
        media: { payload: Buffer.from("bye").toString("base64") },
      })
      const mark = messages[1]
      expect(mark).toMatchObject({ event: "mark", streamSid: "MZ123" })

      sendSocketJson(socket, {
        event: "mark",
        streamSid: "MZ123",
        mark: (mark as { mark?: unknown }).mark,
      })

      await waitForSocketClose(socket)
    } finally {
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("cancels a pending agent hangup when the caller barges in", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    let releaseGoodbye: (() => void) | undefined
    let turnCount = 0
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    options.transcriber.transcribe = vi.fn(async (request) => buildVoiceTranscript({
      utteranceId: request.utteranceId,
      text: "wait one more thing",
      audioPath: request.audioPath,
      source: "whisper.cpp",
    }))
    options.runSenseTurn = vi.fn(async (request) => {
      turnCount += 1
      if (turnCount === 1) {
        await request.toolContext?.voiceCall?.requestEnd("caller said goodbye")
        await request.deliverySink?.onDelivery({ kind: "settle", text: "Talk soon." })
        return {
          response: "Talk soon.",
          ponderDeferred: false,
          deliveries: [{ kind: "settle" as const, text: "Talk soon." }],
          deliveryFailures: [],
        }
      }
      await request.deliverySink?.onDelivery({ kind: "settle", text: "Go ahead." })
      return {
        response: "Go ahead.",
        ponderDeferred: false,
        deliveries: [{ kind: "settle" as const, text: "Go ahead." }],
        deliveryFailures: [],
      }
    })
    options.tts.synthesize = vi.fn(async (request) => {
      if (request.text === "Talk soon.") {
        request.onAudioChunk?.(Buffer.from("bye"))
        await new Promise<void>((resolve) => {
          releaseGoodbye = resolve
        })
        return {
          utteranceId: request.utteranceId,
          audio: Buffer.from("bye"),
          byteLength: 3,
          chunkCount: 1,
          modelId: "eleven_flash_v2_5",
          voiceId: "voice_123",
          mimeType: "audio/x-mulaw;rate=8000",
        }
      }
      request.onAudioChunk?.(Buffer.from("reply"))
      return {
        utteranceId: request.utteranceId,
        audio: Buffer.from("reply"),
        byteLength: 5,
        chunkCount: 1,
        modelId: "eleven_flash_v2_5",
        voiceId: "voice_123",
        mimeType: "audio/x-mulaw;rate=8000",
      }
    })

    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZ123",
          callSid: "CACANCEL",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))

      const goodbye = await waitForSocketMessage(socket)
      expect(goodbye).toMatchObject({ event: "media", streamSid: "MZ123" })

      for (let index = 0; index < 8; index += 1) sendMediaFrame(socket, 0x00)
      for (let index = 0; index < 36; index += 1) sendMediaFrame(socket, 0xff)

      const clear = await waitForSocketMessage(socket)
      expect(clear).toEqual({ event: "clear", streamSid: "MZ123" })
      releaseGoodbye?.()

      const followUp = await waitForSocketMessage(socket)
      expect(followUp).toEqual({
        event: "media",
        streamSid: "MZ123",
        media: { payload: Buffer.from("reply").toString("base64") },
      })
      expect(socket.readyState).toBe(WebSocket.OPEN)
    } finally {
      releaseGoodbye?.()
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("stops outbound Media Stream calls when STT hears a voicemail menu", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    options.transcriber.transcribe = vi.fn(async (request) => buildVoiceTranscript({
      utteranceId: request.utteranceId,
      text: "If you're satisfied with the message press 1. To listen to your message press 2. To erase and rerecord press 3.",
      audioPath: request.audioPath,
      source: "whisper.cpp",
    }))

    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-menu",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "check in about the voice alpha",
        createdAt: "2026-05-08T12:00:00.000Z",
        status: "answered",
      })
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZ123",
          callSid: "CAOUTMENU",
          customParameters: {
            From: "+15557654321",
            To: "+15551234567",
            Direction: "outbound",
            Remote: "+15551234567",
            Line: "+15557654321",
            FriendId: "ari",
            OutboundId: "out-menu",
          },
        }))
      await vi.waitFor(() => expect(options.runSenseTurn).toHaveBeenCalledTimes(1))
      vi.mocked(options.runSenseTurn).mockClear()

      for (let index = 0; index < 8; index += 1) sendMediaFrame(socket, 0x00)
      for (let index = 0; index < 36; index += 1) sendMediaFrame(socket, 0xff)

      await waitForSocketClose(socket)
      expect(options.runSenseTurn).not.toHaveBeenCalled()
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-menu"), "utf8")) as { status?: string; answeredBy?: string; transportCallSid?: string }
      expect(saved.status).toBe("voicemail")
      expect(saved.answeredBy).toBe("voicemail_menu")
      expect(saved.transportCallSid).toBe("CAOUTMENU")
    } finally {
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("stops active outbound Media Stream calls when async AMD reports voicemail", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const options = {
      ...baseBridgeOptions(outputDir),
      transportMode: "media-stream" as const,
    }
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      await writeTwilioOutboundCallJob(outputDir, {
        schemaVersion: 1,
        outboundId: "out-async-machine",
        agentName: "slugger",
        friendId: "ari",
        to: "+15551234567",
        from: "+15557654321",
        reason: "check in about the voice alpha",
        createdAt: "2026-05-08T12:00:00.000Z",
        transportCallSid: "CAASYNC",
        status: "answered",
      })
      server = await startTwilioPhoneBridgeServer({
        ...options,
        publicBaseUrl: "https://voice.example.com",
        port: 0,
      })
      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZ123",
          callSid: "CAASYNC",
          customParameters: {
            From: "+15557654321",
            To: "+15551234567",
            Direction: "outbound",
            Remote: "+15551234567",
            Line: "+15557654321",
            FriendId: "ari",
            OutboundId: "out-async-machine",
          },
        }))
      await vi.waitFor(() => expect(options.runSenseTurn).toHaveBeenCalledTimes(1))
      vi.mocked(options.runSenseTurn).mockClear()
      const end = vi.spyOn(TwilioMediaStreamSession.prototype, "end")

      const response = await server.bridge.handle({
        method: "POST",
        path: "/voice/twilio/outgoing/out-async-machine/amd",
        headers: {},
        body: formBody({ CallSid: "CAASYNC", AnsweredBy: "machine_start" }),
      })

      expect(response.statusCode).toBe(200)
      await waitForSocketClose(socket)
      // The bridge ends the call saying why. A Realtime session records what it heard as silent with this reason;
      // this cascade session takes no reason.
      expect(end).toHaveBeenCalledWith("a voicemail or fax machine answered the call, so it was ended")
      expect(options.runSenseTurn).not.toHaveBeenCalled()
      const saved = JSON.parse(await fs.readFile(twilioOutboundCallJobPath(outputDir, "out-async-machine"), "utf8")) as { status?: string; answeredBy?: string; transportCallSid?: string; events?: Array<{ status: string; answeredBy?: string }> }
      expect(saved.status).toBe("voicemail")
      expect(saved.answeredBy).toBe("machine_start")
      expect(saved.transportCallSid).toBe("CAASYNC")
      expect(saved.events?.at(-1)).toMatchObject({ status: "voicemail", answeredBy: "machine_start" })
    } finally {
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps Twilio routes under a configured agent-scoped transport path", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        basePath: "/voice/agents/slugger/twilio",
      }
      const bridge = createTwilioPhoneBridge(options)
      const incoming = await bridge.handle({
        method: "POST",
        path: "/voice/agents/slugger/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567" }),
      })
      const oldPath = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567" }),
      })
      const recording = await bridge.handle({
        method: "POST",
        path: "/voice/agents/slugger/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
        }),
      })

      expect(String(incoming.body)).toContain("action=\"https://voice.example.com/voice/agents/slugger/twilio/recording\"")
      expect(oldPath.statusCode).toBe(404)
      expect(String(recording.body)).toContain("<Play>https://voice.example.com/voice/agents/slugger/twilio/audio/CA111/twilio-ca111-re222.mp3</Play>")
      expect(String(recording.body)).toContain("<Redirect method=\"POST\">https://voice.example.com/voice/agents/slugger/twilio/listen</Redirect>")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps listening when the inbound agent greeting turn fails", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      options.runSenseTurn = vi.fn(async () => {
        throw new Error("agent unavailable")
      })
      const bridge = createTwilioPhoneBridge(options)

      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567" }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Record")
      expect(String(response.body)).toContain("action=\"https://voice.example.com/voice/twilio/recording\"")
      expect(String(response.body)).not.toContain("<Play>")
      expect(String(response.body)).not.toContain("<Say>")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps listening when the inbound agent greeting TTS fails", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      options.tts.synthesize = vi.fn(async () => {
        throw new Error("tts unavailable")
      })
      const bridge = createTwilioPhoneBridge(options)

      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567" }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Say>voice output failed after the text response was captured.</Say>")
      expect(String(response.body)).toContain("<Record")
      expect(String(response.body)).not.toContain("<Play>")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("returns not found for unknown Twilio POST routes with empty bodies", async () => {
    const bridge = createTwilioPhoneBridge(baseBridgeOptions("/tmp/ouro-twilio-phone"))

    const response = await bridge.handle({
      method: "POST",
      path: "voice/twilio/unknown",
      headers: {},
    })

    expect(response).toMatchObject({
      statusCode: 404,
      body: "not found",
    })
  })

  it("returns not found for unknown GET routes outside the configured voice path", async () => {
    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      basePath: "/voice/agents/slugger/twilio",
    })

    const staleHealthProbe = await bridge.handle({
      method: "GET",
      path: "/voice/twilio/health",
      headers: {},
    })
    const configuredHealthProbe = await bridge.handle({
      method: "GET",
      path: "/voice/agents/slugger/twilio/health",
      headers: {},
    })

    expect(staleHealthProbe).toMatchObject({
      statusCode: 404,
      body: "not found",
    })
    expect(configuredHealthProbe).toMatchObject({
      statusCode: 200,
      body: "ok",
    })
  })

  it("fails closed when a Twilio auth token is configured and the request is unsigned", async () => {
    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      twilioAuthToken: "twilio-token",
    })

    const response = await bridge.handle({
      method: "POST",
      path: "/voice/twilio/incoming",
      headers: { "x-twilio-signature": "" },
      body: formBody({ CallSid: "CA123", From: "+15551234567" }),
    })

    expect(response).toMatchObject({
      statusCode: 403,
      body: "invalid Twilio signature",
    })
  })

  it("fails closed when Twilio sends an empty signature header array", async () => {
    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      twilioAuthToken: "twilio-token",
    })

    const response = await bridge.handle({
      method: "POST",
      path: "/voice/twilio/incoming",
      headers: { "x-twilio-signature": [] },
      body: formBody({ CallSid: "CA123", From: "+15551234567" }),
    })

    expect(response.statusCode).toBe(403)
  })

  it("fails closed when Twilio sends an undefined signature header value", async () => {
    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      twilioAuthToken: "twilio-token",
    })

    const response = await bridge.handle({
      method: "POST",
      path: "/voice/twilio/incoming",
      headers: { "x-twilio-signature": undefined },
      body: formBody({ CallSid: "CA123", From: "+15551234567" }),
    })

    expect(response.statusCode).toBe(403)
  })

  it("accepts correctly signed Twilio form webhooks", async () => {
    const options = {
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      twilioAuthToken: "twilio-token",
    }
    const body = formBody({ CallSid: "CA123", From: "+15551234567" })
    const params = Object.fromEntries(new URLSearchParams(body))
    const signature = computeTwilioSignature({
      authToken: "twilio-token",
      url: "https://voice.example.com/voice/twilio/incoming",
      params,
    })
    const bridge = createTwilioPhoneBridge(options)

    const response = await bridge.handle({
      method: "POST",
      path: "/voice/twilio/incoming",
      headers: { "x-twilio-signature": signature },
      body,
    })

    expect(response.statusCode).toBe(200)
    expect(String(response.body)).toContain("<Record")
  })

  it("accepts signed Twilio webhooks with array headers and byte bodies", async () => {
    const body = formBody({ CallSid: "CA123", From: "+15551234567" })
    const params = Object.fromEntries(new URLSearchParams(body))
    const signature = computeTwilioSignature({
      authToken: "twilio-token",
      url: "https://voice.example.com/voice/twilio/incoming?source=phone",
      params,
    })
    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      twilioAuthToken: "twilio-token",
    })

    const response = await bridge.handle({
      method: "POST",
      path: "/voice/twilio/incoming?source=phone",
      headers: {
        "content-type": "application/x-www-form-urlencoded",
        "x-ignored-header": "skip",
        "X-Twilio-Signature": [signature],
      },
      body: Buffer.from(body),
    })

    expect(response.statusCode).toBe(200)
    expect(String(response.body)).toContain("<Record")
  })

  it("fails closed when the Twilio auth token is blank", () => {
    expect(validateTwilioSignature({
      authToken: "   ",
      url: "https://voice.example.com/voice/twilio/incoming",
      params: {},
      signature: "",
    })).toBe(false)
  })

  it("downloads Twilio recordings with optional Basic auth", async () => {
    const originalFetch = globalThis.fetch
    const fetchMock = vi.fn()
      .mockResolvedValueOnce(new Response(Buffer.from("wav-open")))
      .mockResolvedValueOnce(new Response(Buffer.from("wav-auth")))
      .mockResolvedValueOnce(new Response("missing", { status: 404, statusText: "Not Found" }))
    globalThis.fetch = fetchMock as unknown as typeof fetch

    try {
      await expect(defaultTwilioRecordingDownloader({
        recordingUrl: "https://api.twilio.com/Recordings/RE123.wav",
      })).resolves.toEqual(Buffer.from("wav-open"))
      expect(fetchMock).toHaveBeenNthCalledWith(1, "https://api.twilio.com/Recordings/RE123.wav", {
        headers: {},
      })

      await expect(defaultTwilioRecordingDownloader({
        recordingUrl: "https://api.twilio.com/Recordings/RE123.wav",
        accountSid: "AC123",
        authToken: "secret",
      })).resolves.toEqual(Buffer.from("wav-auth"))
      expect(fetchMock).toHaveBeenNthCalledWith(2, "https://api.twilio.com/Recordings/RE123.wav", {
        headers: { Authorization: expect.stringMatching(/^Basic /) },
      })

      await expect(defaultTwilioRecordingDownloader({
        recordingUrl: "https://api.twilio.com/Recordings/missing.wav",
      })).rejects.toThrow("Twilio recording download failed: 404 Not Found")
    } finally {
      globalThis.fetch = originalFetch
    }
  })

  it("uses the listen route for subsequent utterances", async () => {
    const bridge = createTwilioPhoneBridge({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      recordTimeoutSeconds: 4,
      recordMaxLengthSeconds: 12,
    })
    const defaultBridge = createTwilioPhoneBridge(baseBridgeOptions("/tmp/ouro-twilio-phone"))

    const response = await bridge.handle({
      method: "POST",
      path: "voice/twilio/listen?next=1",
      headers: {},
      body: "",
    })
    const defaultResponse = await defaultBridge.handle({
      method: "POST",
      path: "/voice/twilio/listen",
      headers: {},
      body: "",
    })

    expect(response.statusCode).toBe(200)
    expect(String(response.body)).toContain("<Record")
    expect(String(response.body)).toContain("timeout=\"4\"")
    expect(String(response.body)).toContain("maxLength=\"12\"")
    expect(String(response.body)).not.toContain("<Say>")
    expect(defaultResponse.statusCode).toBe(200)
    expect(String(defaultResponse.body)).toContain("timeout=\"1\"")
    expect(String(defaultResponse.body)).toContain("maxLength=\"30\"")
  })

  it("drives a full recording callback through STT, voice turn, TTS, Play, and Redirect", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/2010-04-01/Accounts/AC/Recordings/RE222",
          From: "+15551234567",
          To: "+15557654321",
        }),
      })

      expect(options.downloadRecording).toHaveBeenCalledWith({
        accountSid: undefined,
        authToken: TEST_TWILIO_AUTH_TOKEN,
        recordingUrl: "https://api.twilio.com/2010-04-01/Accounts/AC/Recordings/RE222.wav",
      })
      expect(options.transcriber.transcribe).toHaveBeenCalledWith({
        utteranceId: "twilio-CA111-RE222",
        audioPath: path.join(outputDir, "CA111", "RE222.wav"),
      })
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        agentName: "slugger",
        channel: "voice",
        friendId: expect.stringMatching(/^[0-9a-f-]{36}$/),
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}-via-15557654321$/),
        userMessage: "hello over the phone",
      }))
      expect(options.tts.synthesize).toHaveBeenCalledWith({
        utteranceId: "twilio-CA111-RE222",
        text: "agent heard: hello over the phone",
      })
      expect(await fs.readFile(path.join(outputDir, "CA111", "twilio-ca111-re222.mp3"), "utf8")).toBe("mp3-response")
      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Play>https://voice.example.com/voice/twilio/audio/CA111/twilio-ca111-re222.mp3</Play>")
      expect(String(response.body)).toContain("<Redirect method=\"POST\">https://voice.example.com/voice/twilio/listen</Redirect>")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("streams a recording callback through a Twilio Play URL as TTS chunks arrive", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    let releaseTts: (() => void) | undefined
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      options.tts.synthesize = vi.fn(async (request) => {
        request.onAudioChunk?.(Buffer.from("early-"))
        await new Promise<void>((resolve) => {
          releaseTts = resolve
        })
        request.onAudioChunk?.(Buffer.from("late"))
        return {
          utteranceId: request.utteranceId,
          audio: Buffer.from("early-late"),
          byteLength: 10,
          chunkCount: 2,
          modelId: "eleven_flash_v2_5",
          voiceId: "voice_123",
          mimeType: "audio/mpeg",
        }
      })
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
          To: "+15557654321",
        }),
      })

      expect(response.statusCode).toBe(200)
      const streamUrl = firstPlayUrl(response.body)
      expect(streamUrl).toBe("https://voice.example.com/voice/twilio/audio-stream/CA111/twilio-CA111-RE222.mp3")
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(streamUrl).pathname,
        headers: {},
      })

      expect(streamResponse.statusCode).toBe(200)
      expect(streamResponse.headers["cache-control"]).toBe("no-store")
      const iterator = (streamResponse.body as AsyncIterable<Uint8Array>)[Symbol.asyncIterator]()
      const first = await iterator.next()
      expect(Buffer.from(first.value).toString("utf8")).toBe("early-")
      releaseTts?.()

      const rest: Buffer[] = []
      for (;;) {
        const next = await iterator.next()
        if (next.done) break
        rest.push(Buffer.from(next.value))
      }

      expect(Buffer.concat(rest).toString("utf8")).toBe("late")
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}-via-15557654321$/),
      }))
      expect(await fs.readFile(path.join(outputDir, "CA111", "twilio-ca111-re222.mp3"), "utf8")).toBe("early-late")
    } finally {
      releaseTts?.()
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("streams an agent reprompt when Whisper returns an empty transcript error", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      options.transcriber.transcribe = vi.fn(async () => {
        throw new Error("whisper.cpp transcription failed: empty whisper.cpp transcript")
      })
      options.tts.synthesize = vi.fn(async (request) => {
        request.onAudioChunk?.(Buffer.from("reprompt"))
        return {
          utteranceId: request.utteranceId,
          audio: Buffer.from("reprompt"),
          byteLength: 8,
          chunkCount: 1,
          modelId: "eleven_flash_v2_5",
          voiceId: "voice_123",
          mimeType: "audio/mpeg",
        }
      })
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
        }),
      })

      expect(response.statusCode).toBe(200)
      const streamUrl = firstPlayUrl(response.body)
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(streamUrl).pathname,
        headers: {},
      })
      const streamed = await collectBridgeBody(streamResponse.body)

      expect(streamResponse.statusCode).toBe(200)
      expect(streamed.toString("utf8")).toBe("reprompt")
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        userMessage: expect.stringContaining("no intelligible speech"),
      }))
      expect(options.tts.synthesize).toHaveBeenCalledWith(expect.objectContaining({
        utteranceId: "twilio-CA111-RE222-nospeech",
        text: expect.stringContaining("agent heard: The last Twilio phone recording contained no intelligible speech."),
      }))
      expect(await fs.readFile(path.join(outputDir, "CA111", "twilio-ca111-re222-nospeech.mp3"), "utf8")).toBe("reprompt")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps the Twilio stream valid when STT fails before audio starts", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      options.transcriber.transcribe = vi.fn(async () => {
        throw new Error("stt unavailable")
      })
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
        }),
      })

      expect(response.statusCode).toBe(200)
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(firstPlayUrl(response.body)).pathname,
        headers: {},
      })

      const streamed = await collectBridgeBody(streamResponse.body)
      expect(streamed.byteLength).toBeGreaterThan(0)
      expect(streamed.subarray(0, 3).toString("utf8")).toBe("ID3")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("streams the inbound greeting through a Twilio Play URL", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567", To: "+15557654321" }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Record")
      const streamUrl = firstPlayUrl(response.body)
      expect(streamUrl).toBe("https://voice.example.com/voice/twilio/audio-stream/CA123/twilio-CA123-connected.mp3")

      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(streamUrl).pathname,
        headers: {},
      })

      expect(streamResponse.statusCode).toBe(200)
      expect(await collectBridgeBody(streamResponse.body)).toEqual(Buffer.from("mp3-response"))
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        userMessage: expect.stringContaining("A Twilio phone voice call just connected."),
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}-via-15557654321$/),
      }))
      expect(await fs.readFile(path.join(outputDir, "CA123", "twilio-ca123-connected.mp3"), "utf8")).toBe("mp3-response")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("can keep an inbound call ringing until greeting audio starts streaming", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    let emitFirstChunk: (() => void) | undefined
    let finishTts: (() => void) | undefined
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
        greetingPrebufferMs: 10_000,
      }
      options.tts.synthesize = vi.fn(async (request) => {
        await new Promise<void>((resolve) => {
          emitFirstChunk = () => {
            request.onAudioChunk?.(Buffer.from("ready-"))
            resolve()
          }
        })
        await new Promise<void>((resolve) => {
          finishTts = resolve
        })
        request.onAudioChunk?.(Buffer.from("done"))
        return {
          utteranceId: request.utteranceId,
          audio: Buffer.from("ready-done"),
          byteLength: 10,
          chunkCount: 2,
          modelId: "eleven_flash_v2_5",
          voiceId: "voice_123",
          mimeType: "audio/mpeg",
        }
      })
      const bridge = createTwilioPhoneBridge(options)
      let answered = false
      const responsePromise = bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567", To: "+15557654321" }),
      }).then((response) => {
        answered = true
        return response
      })

      await vi.waitFor(() => expect(emitFirstChunk).toBeDefined())
      expect(answered).toBe(false)
      emitFirstChunk?.()
      const response = await responsePromise

      expect(answered).toBe(true)
      expect(response.statusCode).toBe(200)
      expect(firstPlayUrl(response.body)).toBe("https://voice.example.com/voice/twilio/audio-stream/CA123/twilio-CA123-connected.mp3")

      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(firstPlayUrl(response.body)).pathname,
        headers: {},
      })
      const iterator = (streamResponse.body as AsyncIterable<Uint8Array>)[Symbol.asyncIterator]()

      await expect(iterator.next()).resolves.toMatchObject({
        done: false,
        value: Buffer.from("ready-"),
      })
      finishTts?.()
      const rest = await collectBridgeBody({ [Symbol.asyncIterator]: () => iterator })
      expect(rest.toString("utf8")).toBe("done")
    } finally {
      finishTts?.()
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("streams returned TTS audio when the provider does not expose early chunks", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
          To: "+15557654321",
        }),
      })

      expect(response.statusCode).toBe(200)
      const streamUrl = firstPlayUrl(response.body)
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(streamUrl).pathname,
        headers: {},
      })

      expect(streamResponse.statusCode).toBe(200)
      expect(await collectBridgeBody(streamResponse.body)).toEqual(Buffer.from("mp3-response"))
      expect(await fs.readFile(path.join(outputDir, "CA111", "twilio-ca111-re222.mp3"), "utf8")).toBe("mp3-response")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps the Twilio stream valid when a turn fails before any audio reaches Twilio", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      options.downloadRecording = vi.fn(async () => {
        throw new Error("recording unavailable")
      })
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
          To: "+15557654321",
        }),
      })

      expect(response.statusCode).toBe(200)
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(firstPlayUrl(response.body)).pathname,
        headers: {},
      })

      const streamed = await collectBridgeBody(streamResponse.body)
      expect(streamed.byteLength).toBeGreaterThan(0)
      expect(streamed.subarray(0, 3).toString("utf8")).toBe("ID3")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps the Twilio stream valid when TTS fails before any audio reaches Twilio", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      options.tts.synthesize = vi.fn(async () => {
        throw new Error("tts down")
      })
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
          To: "+15557654321",
        }),
      })

      expect(response.statusCode).toBe(200)
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(firstPlayUrl(response.body)).pathname,
        headers: {},
      })

      const streamed = await collectBridgeBody(streamResponse.body)
      expect(streamed.byteLength).toBeGreaterThan(0)
      expect(streamed.subarray(0, 3).toString("utf8")).toBe("ID3")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("ends a stream cleanly when TTS fails after audio already started", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      options.tts.synthesize = vi.fn(async (request) => {
        request.onAudioChunk?.(Buffer.from("partial"))
        throw new Error("late tts down")
      })
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567", To: "+15557654321" }),
      })
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(firstPlayUrl(response.body)).pathname,
        headers: {},
      })
      const iterator = (streamResponse.body as AsyncIterable<Uint8Array>)[Symbol.asyncIterator]()

      await expect(iterator.next()).resolves.toMatchObject({
        done: false,
        value: Buffer.from("partial"),
      })
      await expect(iterator.next()).resolves.toMatchObject({ done: true })
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("routes blank STT output through the streaming reprompt path", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      options.transcriber.transcribe = vi.fn(async (request) => buildVoiceTranscript({
        utteranceId: request.utteranceId,
        text: "[NO_SPEECH]",
        audioPath: request.audioPath,
        source: "whisper.cpp",
      }))
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
        }),
      })
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(firstPlayUrl(response.body)).pathname,
        headers: {},
      })

      expect(await collectBridgeBody(streamResponse.body)).toEqual(Buffer.from("mp3-response"))
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        userMessage: expect.stringContaining("no intelligible speech"),
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}$/),
      }))
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps streamed audio alive when artifact persistence fails afterward", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    let releaseTts: (() => void) | undefined
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        playbackMode: "stream" as const,
      }
      options.tts.synthesize = vi.fn(async (request) => {
        request.onAudioChunk?.(Buffer.from("voice"))
        await new Promise<void>((resolve) => {
          releaseTts = resolve
        })
        return {
          utteranceId: request.utteranceId,
          audio: Buffer.from("voice"),
          byteLength: 5,
          chunkCount: 1,
          modelId: "eleven_flash_v2_5",
          voiceId: "voice_123",
          mimeType: "audio/mpeg",
        }
      })
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/incoming",
        headers: {},
        body: formBody({ CallSid: "CA123", From: "+15551234567", To: "+15557654321" }),
      })
      const streamResponse = await bridge.handle({
        method: "GET",
        path: new URL(firstPlayUrl(response.body)).pathname,
        headers: {},
      })
      const iterator = (streamResponse.body as AsyncIterable<Uint8Array>)[Symbol.asyncIterator]()

      await expect(iterator.next()).resolves.toMatchObject({
        done: false,
        value: Buffer.from("voice"),
      })
      await fs.rm(path.join(outputDir, "CA123"), { recursive: true, force: true })
      await fs.writeFile(path.join(outputDir, "CA123"), "not a directory")
      releaseTts?.()

      await expect(iterator.next()).resolves.toMatchObject({ done: true })
    } finally {
      releaseTts?.()
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("routes blank STT output into an agent reprompt instead of speaking the blank token", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      options.transcriber.transcribe = vi.fn(async (request) => buildVoiceTranscript({
        utteranceId: request.utteranceId,
        text: "[BLANK_AUDIO]",
        audioPath: request.audioPath,
        source: "whisper.cpp",
      }))
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
        }),
      })

      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        agentName: "slugger",
        channel: "voice",
        friendId: expect.stringMatching(/^[0-9a-f-]{36}$/),
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}$/),
        userMessage: expect.stringContaining("no intelligible speech"),
      }))
      expect(options.runSenseTurn).not.toHaveBeenCalledWith(expect.objectContaining({
        userMessage: "[BLANK_AUDIO]",
      }))
      expect(options.tts.synthesize).toHaveBeenCalledWith({
        utteranceId: "twilio-CA111-RE222-nospeech",
        text: expect.stringContaining("agent heard: The last Twilio phone recording contained no intelligible speech."),
      })
      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Play>https://voice.example.com/voice/twilio/audio/CA111/twilio-ca111-re222-nospeech.mp3</Play>")
      expect(String(response.body)).toContain("<Redirect method=\"POST\">https://voice.example.com/voice/twilio/listen</Redirect>")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("passes Twilio credentials to recording downloads and ignores the configured default friend for inbound callers", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const body = formBody({
        CallSid: "CA111",
        RecordingSid: "RE222",
        RecordingUrl: "https://api.twilio.com/Recordings/RE222",
        From: "+15551234567",
      })
      const params = Object.fromEntries(new URLSearchParams(body))
      const signature = computeTwilioSignature({
        authToken: "twilio-token",
        url: "https://voice.example.com/voice/twilio/recording",
        params,
      })
      const options = {
        ...baseBridgeOptions(outputDir),
        defaultFriendId: "ari",
        twilioAccountSid: "AC_test",
        twilioAuthToken: "twilio-token",
      }
      const bridge = createTwilioPhoneBridge(options)

      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: { "x-twilio-signature": signature },
        body,
      })

      expect(response.statusCode).toBe(200)
      expect(options.downloadRecording).toHaveBeenCalledWith({
        accountSid: "AC_test",
        authToken: "twilio-token",
        recordingUrl: "https://api.twilio.com/Recordings/RE222.wav",
      })
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        friendId: expect.stringMatching(/^[0-9a-f-]{36}$/),
      }))
      expect(options.runSenseTurn).not.toHaveBeenCalledWith(expect.objectContaining({ friendId: "ari" }))
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("uses the default Twilio downloader when no downloader hook is supplied", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const originalFetch = globalThis.fetch
    const fetchMock = vi.fn(async () => new Response(Buffer.from("wav-input")))
    globalThis.fetch = fetchMock as unknown as typeof fetch
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        downloadRecording: undefined,
      }
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
        }),
      })

      expect(response.statusCode).toBe(200)
      expect(fetchMock).toHaveBeenCalledWith("https://api.twilio.com/Recordings/RE222.wav", {
        headers: {},
      })
    } finally {
      globalThis.fetch = originalFetch
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("sanitizes unsafe Twilio identifiers before writing artifacts", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = {
        ...baseBridgeOptions(outputDir),
        defaultFriendId: "   ",
      }
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "!!!",
          RecordingSid: "???",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "",
        }),
      })

      expect(response.statusCode).toBe(200)
      expect(options.transcriber.transcribe).toHaveBeenCalledWith({
        utteranceId: "twilio-unknown-unknown",
        audioPath: path.join(outputDir, "unknown", "unknown.wav"),
      })
      expect(options.runSenseTurn).toHaveBeenCalledWith(expect.objectContaining({
        friendId: expect.stringMatching(/^[0-9a-f-]{36}$/),
        sessionKey: expect.stringMatching(/^twilio-phone-[0-9a-f-]{36}$/),
      }))
      expect(await fs.readFile(path.join(outputDir, "unknown", "twilio-unknown-unknown.mp3"), "utf8")).toBe("mp3-response")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("falls back to TwiML Say and keeps listening when TTS fails", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      options.tts.synthesize = vi.fn(async () => {
        throw new Error("tts down")
      })
      const bridge = createTwilioPhoneBridge(options)
      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
        }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Say>voice output failed after the text response was captured.</Say>")
      expect(String(response.body)).toContain("<Redirect method=\"POST\">https://voice.example.com/voice/twilio/listen</Redirect>")
      expect(String(response.body)).not.toContain("<Play>")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it.each([
    ["CallSid", { RecordingSid: "RE222", RecordingUrl: "https://api.twilio.com/Recordings/RE222" }],
    ["RecordingSid", { CallSid: "CA111", RecordingUrl: "https://api.twilio.com/Recordings/RE222" }],
    ["RecordingUrl", { CallSid: "CA111", RecordingSid: "RE222" }],
  ])("keeps listening when Twilio omits %s from a recording callback", async (_fieldName, values) => {
    const bridge = createTwilioPhoneBridge(baseBridgeOptions("/tmp/ouro-twilio-phone"))

    const response = await bridge.handle({
      method: "POST",
      path: "/voice/twilio/recording",
      headers: {},
      body: formBody({ ...values, From: "+15551234567" }),
    })

    expect(response.statusCode).toBe(200)
    expect(String(response.body)).toContain("<Say>I did not receive audio. Please try again.</Say>")
    expect(String(response.body)).toContain("<Record")
  })

  it("keeps the call alive when a phone turn fails before TTS fallback", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      options.downloadRecording = vi.fn(async () => {
        throw new Error("recording unavailable")
      })
      const bridge = createTwilioPhoneBridge(options)

      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
        }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Say>I could not process that audio. Please try again.</Say>")
      expect(String(response.body)).toContain("<Redirect method=\"POST\">https://voice.example.com/voice/twilio/listen</Redirect>")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("keeps the call alive when a phone turn throws a non-Error value", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      const options = baseBridgeOptions(outputDir)
      options.downloadRecording = vi.fn(async () => {
        throw "recording unavailable"
      })
      const bridge = createTwilioPhoneBridge(options)

      const response = await bridge.handle({
        method: "POST",
        path: "/voice/twilio/recording",
        headers: {},
        body: formBody({
          CallSid: "CA111",
          RecordingSid: "RE222",
          RecordingUrl: "https://api.twilio.com/Recordings/RE222",
          From: "+15551234567",
        }),
      })

      expect(response.statusCode).toBe(200)
      expect(String(response.body)).toContain("<Say>I could not process that audio. Please try again.</Say>")
      expect(String(response.body)).toContain("<Redirect method=\"POST\">https://voice.example.com/voice/twilio/listen</Redirect>")
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("serves only generated call audio artifacts", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    try {
      await fs.mkdir(path.join(outputDir, "CA111"), { recursive: true })
      await fs.writeFile(path.join(outputDir, "CA111", "reply.mp3"), "mp3-response")
      await fs.writeFile(path.join(outputDir, "CA111", "reply.wav"), "wav-response")
      await fs.writeFile(path.join(outputDir, "CA111", "reply.pcm"), "pcm-response")
      await fs.writeFile(path.join(outputDir, "CA111", "reply.audio"), "audio-response")
      const bridge = createTwilioPhoneBridge(baseBridgeOptions(outputDir))

      const ok = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/CA111/reply.mp3",
        headers: {},
      })
      const wav = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/CA111/reply.wav",
        headers: {},
      })
      const pcm = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/CA111/reply.pcm",
        headers: {},
      })
      const unknown = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/CA111/reply.audio",
        headers: {},
      })
      const traversal = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/CA111/%2e%2e%2Fsecret.mp3",
        headers: {},
      })
      const short = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/CA111",
        headers: {},
      })
      const malformedEncoding = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/CA111/%E0%A4%A",
        headers: {},
      })
      const dotSegment = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/./reply.mp3",
        headers: {},
      })
      const missing = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio/CA111/missing.mp3",
        headers: {},
      })
      const shortStream = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio-stream/CA111",
        headers: {},
      })
      const invalidStreamSegment = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio-stream/%2e/reply.mp3",
        headers: {},
      })
      const missingStreamJob = await bridge.handle({
        method: "GET",
        path: "/voice/twilio/audio-stream/CA111/missing.mp3",
        headers: {},
      })

      expect(ok.statusCode).toBe(200)
      expect(ok.headers["content-type"]).toBe("audio/mpeg")
      expect(Buffer.from(ok.body as Uint8Array).toString("utf8")).toBe("mp3-response")
      expect(wav.headers["content-type"]).toBe("audio/wav")
      expect(pcm.headers["content-type"]).toBe("audio/pcm")
      expect(unknown.headers["content-type"]).toBe("application/octet-stream")
      expect(traversal.statusCode).toBe(404)
      expect(short.statusCode).toBe(404)
      expect(malformedEncoding.statusCode).toBe(404)
      expect(dotSegment.statusCode).toBe(404)
      expect(missing.statusCode).toBe(404)
      expect(shortStream.statusCode).toBe(404)
      expect(invalidStreamSegment.statusCode).toBe(404)
      expect(missingStreamJob.statusCode).toBe(404)
    } finally {
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("rejects unsupported non-GET and non-POST Twilio routes", async () => {
    const bridge = createTwilioPhoneBridge(baseBridgeOptions("/tmp/ouro-twilio-phone"))

    const response = await bridge.handle({
      method: "PUT",
      path: "/voice/twilio/incoming",
      headers: {},
    })

    expect(response).toMatchObject({
      statusCode: 405,
      body: "method not allowed",
    })
  })

  it("normalizes Twilio recording media URLs without double-appending extensions", () => {
    expect(twilioRecordingMediaUrl("https://api.twilio.com/Recordings/RE123")).toBe("https://api.twilio.com/Recordings/RE123.wav")
    expect(twilioRecordingMediaUrl("https://api.twilio.com/Recordings/RE123.mp3")).toBe("https://api.twilio.com/Recordings/RE123.mp3")
    expect(twilioRecordingMediaUrl("https://api.twilio.com/Recordings/RE123?Download=true")).toBe("https://api.twilio.com/Recordings/RE123.wav?Download=true")
  })

  it("starts a local HTTP server for Twilio webhooks", async () => {
    const server = await startTwilioPhoneBridgeServer({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      port: 0,
      host: "127.0.0.1",
    })
    try {
      const response = await fetch(`${server.localUrl}/voice/twilio/health`)

      expect(response.status).toBe(200)
      expect(await response.text()).toBe("ok")
    } finally {
      await new Promise<void>((resolve, reject) => {
        server.server.close((error) => error ? reject(error) : resolve())
      })
    }
  })

  it("serves streaming audio Play URLs through the local HTTP server", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-"))
    const server = await startTwilioPhoneBridgeServer({
      ...baseBridgeOptions(outputDir),
      playbackMode: "stream",
      port: 0,
      host: "127.0.0.1",
    })
    try {
      const recordingBody = formBody({
        CallSid: "CA111",
        RecordingSid: "RE222",
        RecordingUrl: "https://api.twilio.com/Recordings/RE222",
        From: "+15551234567",
        To: "+15557654321",
      })
      const twimlResponse = await fetch(`${server.localUrl}/voice/twilio/recording`, {
        method: "POST",
        headers: {
          "content-type": "application/x-www-form-urlencoded",
          "x-twilio-signature": computeTwilioSignature({
            authToken: TEST_TWILIO_AUTH_TOKEN,
            url: new URL("/voice/twilio/recording", baseBridgeOptions(outputDir).publicBaseUrl).toString(),
            params: Object.fromEntries(new URLSearchParams(recordingBody)),
          }),
        },
        body: recordingBody,
      })

      expect(twimlResponse.status).toBe(200)
      const streamUrl = firstPlayUrl(await twimlResponse.text())
      const audioResponse = await fetch(`${server.localUrl}${new URL(streamUrl).pathname}`)

      expect(audioResponse.status).toBe(200)
      expect(audioResponse.headers.get("content-type")).toBe("audio/mpeg")
      expect(await audioResponse.text()).toBe("mp3-response")
    } finally {
      await new Promise<void>((resolve, reject) => {
        server.server.close((error) => error ? reject(error) : resolve())
      })
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  })

  it("uses default host and port for the local HTTP server when omitted", async () => {
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    try {
      try {
        server = await startTwilioPhoneBridgeServer(baseBridgeOptions("/tmp/ouro-twilio-phone"))
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code === "EADDRINUSE") return
        throw error
      }
      expect(server.localUrl).toBe("http://127.0.0.1:18910")

      const response = await fetch(`${server.localUrl}/voice/twilio/health`)

      expect(response.status).toBe(200)
      expect(await response.text()).toBe("ok")
    } finally {
      if (server) {
        await new Promise<void>((resolve, reject) => {
          server.server.close((error) => error ? reject(error) : resolve())
        })
      }
    }
  })

  it("rejects when the local HTTP server cannot bind", async () => {
    await expect(startTwilioPhoneBridgeServer({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      port: 0,
      host: "256.256.256.256",
    })).rejects.toThrow()
  })

  it("surfaces server request failures without crashing the listener", async () => {
    const server = await startTwilioPhoneBridgeServer({
      ...baseBridgeOptions("/tmp/ouro-twilio-phone"),
      port: 0,
      host: "127.0.0.1",
    })
    try {
      const response = await fetch(`${server.localUrl}/voice/twilio/incoming`, {
        method: "POST",
        body: Buffer.alloc(1_000_001, "x"),
      }).catch((error: unknown) => error)

      if (response instanceof Response) {
        expect(response.status).toBe(500)
        expect(await response.text()).toBe("internal server error")
      } else {
        expect(response).toBeInstanceOf(Error)
      }
    } finally {
      await new Promise<void>((resolve, reject) => {
        server.server.close((error) => error ? reject(error) : resolve())
      })
    }
  })

  it("FLOOR GATE: blocks response.create while the caller owns the floor and flushes the queued request after the caller releases", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-gate-"))
    const friendId = `gate-${Date.now()}`
    const realtimeGreetingPayload = Buffer.alloc(160, 0x7f).toString("base64")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      openaiServer.on("connection", (ws) => {
        openaiSockets.push(ws as WebSocket)
        ws.on("message", (raw) => {
          const event = JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>
          openaiMessages.push(event)
          if (event.type !== "response.create") return
          const sequence = openaiMessages.filter((e) => e.type === "response.create").length
          const responseId = `resp-${sequence}`
          ws.send(JSON.stringify({ type: "response.created", response: { id: responseId } }))
          ws.send(JSON.stringify({
            type: "response.output_audio.delta",
            item_id: `item-${sequence}`,
            content_index: 0,
            delta: realtimeGreetingPayload,
          }))
          ws.send(JSON.stringify({ type: "response.done", response: { id: responseId } }))
        })
      })

      server = await startTwilioPhoneBridgeServer({
        ...baseBridgeOptions(outputDir),
        publicBaseUrl: "https://voice.example.com",
        port: 0,
        agentRoot: path.join(outputDir, "slugger.ouro"),
        defaultFriendId: friendId,
        transportMode: "media-stream" as const,
        conversationEngine: "openai-realtime" as const,
        openaiRealtime: {
          apiKey: "openai-secret",
          websocketUrl: openaiUrl,
          model: "gpt-realtime-2",
        },
      })

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const twilioMessages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZGATE",
          callSid: "CAGATE",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))

      await vi.waitFor(() => expect(openaiMessages.filter((e) => e.type === "response.create").length).toBeGreaterThanOrEqual(1), { timeout: 10_000 })
      await vi.waitFor(() => expect(twilioMessages.some((event) =>
        event.event === "media" && (event as { media?: { payload?: string } }).media?.payload === realtimeGreetingPayload,
      )).toBe(true), { timeout: 20_000 })
      // Give response.done time to propagate through the runtime's openai event handler
      await new Promise((resolve) => setTimeout(resolve, 100))
      const baselineResponseCreates = openaiMessages.filter((e) => e.type === "response.create").length

      // Send enough media frames with high-amplitude bytes to make the caller barge-in
      // detector accept the next speech_started as a reliable caller turn.
      const appendBaseline = openaiMessages.filter((e) => e.type === "input_audio_buffer.append").length
      for (let index = 0; index < 14; index += 1) sendMediaFrame(socket, 0x00)
      // Wait until the runtime has actually forwarded every frame to OpenAI before
      // sending speech_started so the hasReliableCallerBargeInSpeech window is
      // populated. Without this wait, CI can deliver speech_started before the
      // runtime processes the frames, and the floor never enters caller-speaking.
      await vi.waitFor(() => {
        const appended = openaiMessages.filter((e) => e.type === "input_audio_buffer.append").length
        expect(appended).toBeGreaterThanOrEqual(appendBaseline + 14)
      }, { timeout: 5_000 })
      openaiSockets[0]?.send(JSON.stringify({ type: "input_audio_buffer.speech_started" }))

      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        call_id: "call-floor-block",
        name: "definitely_missing_voice_tool_for_gate",
        arguments: "{}",
      }))

      await vi.waitFor(() => expect(openaiMessages.some((event) => {
        if (event.type !== "conversation.item.create") return false
        const item = event.item as { type?: string; call_id?: string } | undefined
        return item?.type === "function_call_output" && item.call_id === "call-floor-block"
      })).toBe(true), { timeout: 10_000 })

      await new Promise((resolve) => setTimeout(resolve, 1_200))

      expect(openaiMessages.filter((e) => e.type === "response.create")).toHaveLength(baselineResponseCreates)

      openaiSockets[0]?.send(JSON.stringify({
        type: "conversation.item.input_audio_transcription.completed",
        transcript: "I was saying something",
      }))

      await vi.waitFor(() => {
        expect(openaiMessages.filter((e) => e.type === "response.create").length).toBeGreaterThan(baselineResponseCreates)
      }, { timeout: 5_000 })
    } finally {
      for (const ws of openaiSockets) {
        if (ws.readyState === WebSocket.OPEN) await closeSocket(ws)
      }
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 20_000)

  it("FLOOR GATE: suppresses response.create after voice_end_call requests hangup", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-gate-hangup-"))
    const realtimeGreetingPayload = Buffer.alloc(160, 0x7f).toString("base64")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      openaiServer.on("connection", (ws) => {
        openaiSockets.push(ws as WebSocket)
        ws.on("message", (raw) => {
          const event = JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>
          openaiMessages.push(event)
          if (event.type !== "response.create") return
          const sequence = openaiMessages.filter((e) => e.type === "response.create").length
          ws.send(JSON.stringify({ type: "response.created", response: { id: `resp-hu-${sequence}` } }))
          ws.send(JSON.stringify({
            type: "response.output_audio.delta",
            item_id: `item-hu-${sequence}`,
            content_index: 0,
            delta: realtimeGreetingPayload,
          }))
          ws.send(JSON.stringify({ type: "response.done", response: { id: `resp-hu-${sequence}` } }))
        })
      })

      server = await startTwilioPhoneBridgeServer({
        ...baseBridgeOptions(outputDir),
        publicBaseUrl: "https://voice.example.com",
        port: 0,
        agentRoot: path.join(outputDir, "slugger.ouro"),
        transportMode: "media-stream" as const,
        conversationEngine: "openai-realtime" as const,
        openaiRealtime: {
          apiKey: "openai-secret",
          websocketUrl: openaiUrl,
          model: "gpt-realtime-2",
        },
      })

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const twilioMessages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZGATEHU",
          callSid: "CAGATEHU",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))

      await vi.waitFor(() => expect(twilioMessages.some((event) =>
        event.event === "media" && (event as { media?: { payload?: string } }).media?.payload === realtimeGreetingPayload,
      )).toBe(true), { timeout: 10_000 })
      await new Promise((resolve) => setTimeout(resolve, 100))
      const baselineResponseCreates = openaiMessages.filter((e) => e.type === "response.create").length

      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        call_id: "call-end-hu",
        name: "voice_end_call",
        arguments: JSON.stringify({ reason: "caller said goodbye" }),
      }))

      await vi.waitFor(() => expect(openaiMessages.some((event) => {
        if (event.type !== "conversation.item.create") return false
        const item = event.item as { type?: string; call_id?: string } | undefined
        return item?.type === "function_call_output" && item.call_id === "call-end-hu"
      })).toBe(true), { timeout: 10_000 })

      openaiSockets[0]?.send(JSON.stringify({
        type: "response.function_call_arguments.done",
        call_id: "call-after-hu",
        name: "definitely_missing_voice_tool_after_hu",
        arguments: "{}",
      }))

      await new Promise((resolve) => setTimeout(resolve, 1_500))

      expect(openaiMessages.filter((e) => e.type === "response.create")).toHaveLength(baselineResponseCreates)
    } finally {
      for (const ws of openaiSockets) {
        if (ws.readyState === WebSocket.OPEN) await closeSocket(ws)
      }
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 20_000)

  it("FLOOR GATE: caller barge-in mid-greeting still lets Slugger speak on the next caller turn", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-gate-barge-"))
    const realtimeGreetingPayload = Buffer.alloc(160, 0x7f).toString("base64")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      // Mock OpenAI side: every wire response.create produces audio. The
      // greeting response.done is HELD by the mock so we can simulate the
      // realistic timing where caller transcript-completed arrives BEFORE
      // OpenAI emits response.done for the in-flight greeting. The test
      // releases the held response.done after sending the transcript so we
      // exercise the post-barge-in cleanup path that previously left the floor
      // stuck with floorOwner=caller for the rest of the call.
      let greetingResponseCreateSeen = false
      let releaseGreetingDone: (() => void) | null = null
      const greetingDoneGate = new Promise<void>((resolve) => {
        releaseGreetingDone = resolve
      })
      openaiServer.on("connection", (ws) => {
        openaiSockets.push(ws as WebSocket)
        ws.on("message", (raw) => {
          const event = JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>
          openaiMessages.push(event)
          if (event.type !== "response.create") return
          const sequence = openaiMessages.filter((e) => e.type === "response.create").length
          const isGreeting = !greetingResponseCreateSeen
          if (isGreeting) greetingResponseCreateSeen = true
          const responseId = isGreeting ? "resp-greeting" : `resp-${sequence}`
          ws.send(JSON.stringify({ type: "response.created", response: { id: responseId } }))
          ws.send(JSON.stringify({
            type: "response.output_audio.delta",
            item_id: `item-${sequence}`,
            content_index: 0,
            delta: realtimeGreetingPayload,
          }))
          if (isGreeting) {
            // Hold the greeting's response.done until the test signals.
            void greetingDoneGate.then(() => {
              ws.send(JSON.stringify({ type: "response.done", response: { id: responseId } }))
            })
          } else {
            ws.send(JSON.stringify({ type: "response.done", response: { id: responseId } }))
          }
        })
      })

      server = await startTwilioPhoneBridgeServer({
        ...baseBridgeOptions(outputDir),
        publicBaseUrl: "https://voice.example.com",
        port: 0,
        agentRoot: path.join(outputDir, "slugger.ouro"),
        transportMode: "media-stream" as const,
        conversationEngine: "openai-realtime" as const,
        openaiRealtime: {
          apiKey: "openai-secret",
          websocketUrl: openaiUrl,
          model: "gpt-realtime-2",
        },
      })

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const twilioMessages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZBARGE",
          callSid: "CABARGE",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))

      // Wait until the greeting response.create has been sent and at least one
      // audio frame has been forwarded to Twilio.
      await vi.waitFor(() => expect(openaiMessages.filter((e) => e.type === "response.create").length).toBeGreaterThanOrEqual(1), { timeout: 10_000 })
      await vi.waitFor(() => expect(twilioMessages.some((event) =>
        event.event === "media" && (event as { media?: { payload?: string } }).media?.payload === realtimeGreetingPayload,
      )).toBe(true), { timeout: 10_000 })

      // Caller barges in mid-greeting. Send enough media frames to make the
      // barge-in detector accept the speech_started as a real caller turn.
      const appendBaseline = openaiMessages.filter((e) => e.type === "input_audio_buffer.append").length
      for (let index = 0; index < 14; index += 1) sendMediaFrame(socket, 0x00)
      await vi.waitFor(() => {
        const appended = openaiMessages.filter((e) => e.type === "input_audio_buffer.append").length
        expect(appended).toBeGreaterThanOrEqual(appendBaseline + 14)
      }, { timeout: 5_000 })
      openaiSockets[0]?.send(JSON.stringify({ type: "input_audio_buffer.speech_started" }))
      // Small pause so the runtime applies caller.speech.started before the
      // subsequent caller events arrive.
      await new Promise((resolve) => setTimeout(resolve, 50))

      const baselineResponseCreates = openaiMessages.filter((e) => e.type === "response.create").length

      // Caller's barge-in utterance finishes and OpenAI delivers its transcript
      // FIRST — the greeting's response.done is still held by the mock, so this
      // is the realistic case the legacy code raced through but the gate now
      // gets to observe in order.
      openaiSockets[0]?.send(JSON.stringify({ type: "input_audio_buffer.speech_stopped" }))
      openaiSockets[0]?.send(JSON.stringify({
        type: "conversation.item.input_audio_transcription.completed",
        transcript: "wait actually I have a different question",
      }))
      // Now release the held greeting response.done.
      releaseGreetingDone?.()

      // Slugger MUST speak on this next caller turn. If the floor stayed stuck
      // in caller-speaking from the unresolved barge-in, the gate would block
      // the user-turn-final timer's response.create and Slugger would be silent
      // for the rest of the call.
      await vi.waitFor(() => {
        expect(openaiMessages.filter((e) => e.type === "response.create").length).toBeGreaterThan(baselineResponseCreates)
      }, { timeout: 5_000 })
    } finally {
      for (const ws of openaiSockets) {
        if (ws.readyState === WebSocket.OPEN) await closeSocket(ws)
      }
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 25_000)

  it("FLOOR GATE: greeting response.done arriving BEFORE caller transcript-completed still lets Slugger respond", async () => {
    // This is the worst-case ordering: caller barges in, then OpenAI emits
    // response.done for the interrupted greeting BEFORE the caller's
    // transcript-completed event arrives. If the floor model is not properly
    // cleaned up at barge-in time, applyAssistantSpeechDone leaves
    // floorOwner=caller permanently set and every subsequent caller turn is
    // blocked by canRequestResponse's caller_has_floor delay — Slugger goes
    // silent.
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-gate-done-first-"))
    const realtimeGreetingPayload = Buffer.alloc(160, 0x7f).toString("base64")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      let greetingResponseCreateSeen = false
      let releaseGreetingDone: (() => void) | null = null
      const greetingDoneGate = new Promise<void>((resolve) => {
        releaseGreetingDone = resolve
      })
      openaiServer.on("connection", (ws) => {
        openaiSockets.push(ws as WebSocket)
        ws.on("message", (raw) => {
          const event = JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>
          openaiMessages.push(event)
          if (event.type !== "response.create") return
          const sequence = openaiMessages.filter((e) => e.type === "response.create").length
          const isGreeting = !greetingResponseCreateSeen
          if (isGreeting) greetingResponseCreateSeen = true
          const responseId = isGreeting ? "resp-greeting" : `resp-${sequence}`
          ws.send(JSON.stringify({ type: "response.created", response: { id: responseId } }))
          ws.send(JSON.stringify({
            type: "response.output_audio.delta",
            item_id: `item-${sequence}`,
            content_index: 0,
            delta: realtimeGreetingPayload,
          }))
          if (isGreeting) {
            void greetingDoneGate.then(() => {
              ws.send(JSON.stringify({ type: "response.done", response: { id: responseId } }))
            })
          } else {
            ws.send(JSON.stringify({ type: "response.done", response: { id: responseId } }))
          }
        })
      })

      server = await startTwilioPhoneBridgeServer({
        ...baseBridgeOptions(outputDir),
        publicBaseUrl: "https://voice.example.com",
        port: 0,
        agentRoot: path.join(outputDir, "slugger.ouro"),
        transportMode: "media-stream" as const,
        conversationEngine: "openai-realtime" as const,
        openaiRealtime: {
          apiKey: "openai-secret",
          websocketUrl: openaiUrl,
          model: "gpt-realtime-2",
        },
      })

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const twilioMessages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZDONEFIRST",
          callSid: "CADONEFIRST",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))

      await vi.waitFor(() => expect(twilioMessages.some((event) =>
        event.event === "media" && (event as { media?: { payload?: string } }).media?.payload === realtimeGreetingPayload,
      )).toBe(true), { timeout: 10_000 })

      // Caller barges in.
      const appendBaseline = openaiMessages.filter((e) => e.type === "input_audio_buffer.append").length
      for (let index = 0; index < 14; index += 1) sendMediaFrame(socket, 0x00)
      await vi.waitFor(() => {
        const appended = openaiMessages.filter((e) => e.type === "input_audio_buffer.append").length
        expect(appended).toBeGreaterThanOrEqual(appendBaseline + 14)
      }, { timeout: 5_000 })
      openaiSockets[0]?.send(JSON.stringify({ type: "input_audio_buffer.speech_started" }))
      await new Promise((resolve) => setTimeout(resolve, 50))

      const baselineResponseCreates = openaiMessages.filter((e) => e.type === "response.create").length

      // Release the held greeting response.done FIRST, BEFORE transcript.
      // This is the timing the original Slugger silence bug surfaced.
      releaseGreetingDone?.()
      await new Promise((resolve) => setTimeout(resolve, 100))

      // Now transcript arrives, completing the caller's barged-in turn.
      openaiSockets[0]?.send(JSON.stringify({
        type: "conversation.item.input_audio_transcription.completed",
        transcript: "actually never mind that, what's the weather",
      }))

      // The 700ms user-turn-final timer must fire response.create through the
      // gate. If the floor was left at floorOwner=caller by the
      // response.done-first ordering, this assertion times out and Slugger is
      // silent for the rest of the call.
      await vi.waitFor(() => {
        expect(openaiMessages.filter((e) => e.type === "response.create").length).toBeGreaterThan(baselineResponseCreates)
      }, { timeout: 5_000 })
    } finally {
      for (const ws of openaiSockets) {
        if (ws.readyState === WebSocket.OPEN) await closeSocket(ws)
      }
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 25_000)

  it("FLOOR GATE: caller utterance that never transcribes still releases the floor on input_audio_buffer.speech_stopped", async () => {
    const outputDir = await fs.mkdtemp(path.join(os.tmpdir(), "ouro-twilio-phone-gate-stopped-"))
    const realtimeGreetingPayload = Buffer.alloc(160, 0x7f).toString("base64")
    const openaiMessages: Record<string, unknown>[] = []
    const openaiSockets: WebSocket[] = []
    const openaiServer = new WebSocketServer({ port: 0 })
    const address = openaiServer.address()
    if (!address || typeof address === "string") throw new Error("OpenAI test server did not bind to a TCP port")
    const openaiUrl = `ws://127.0.0.1:${address.port}`
    let server: Awaited<ReturnType<typeof startTwilioPhoneBridgeServer>> | undefined
    let socket: WebSocket | undefined
    try {
      openaiServer.on("connection", (ws) => {
        openaiSockets.push(ws as WebSocket)
        ws.on("message", (raw) => {
          const event = JSON.parse(Buffer.from(raw as Buffer).toString("utf8")) as Record<string, unknown>
          openaiMessages.push(event)
          if (event.type !== "response.create") return
          const sequence = openaiMessages.filter((e) => e.type === "response.create").length
          const responseId = `resp-stopped-${sequence}`
          ws.send(JSON.stringify({ type: "response.created", response: { id: responseId } }))
          ws.send(JSON.stringify({
            type: "response.output_audio.delta",
            item_id: `item-${sequence}`,
            content_index: 0,
            delta: realtimeGreetingPayload,
          }))
          ws.send(JSON.stringify({ type: "response.done", response: { id: responseId } }))
        })
      })

      server = await startTwilioPhoneBridgeServer({
        ...baseBridgeOptions(outputDir),
        publicBaseUrl: "https://voice.example.com",
        port: 0,
        agentRoot: path.join(outputDir, "slugger.ouro"),
        transportMode: "media-stream" as const,
        conversationEngine: "openai-realtime" as const,
        openaiRealtime: {
          apiKey: "openai-secret",
          websocketUrl: openaiUrl,
          model: "gpt-realtime-2",
        },
      })

      socket = new WebSocket(`${server.localUrl.replace("http:", "ws:")}/voice/twilio/media-stream`)
      const twilioMessages = collectSocketMessages(socket)
      await waitForSocketOpen(socket)
      sendSocketJson(socket, startMessage({
          streamSid: "MZSTOPPED",
          callSid: "CASTOPPED",
          customParameters: { From: "+15551234567", To: "+15557654321" },
        }))

      // Greeting completes.
      await vi.waitFor(() => expect(twilioMessages.some((event) =>
        event.event === "media" && (event as { media?: { payload?: string } }).media?.payload === realtimeGreetingPayload,
      )).toBe(true), { timeout: 10_000 })
      await new Promise((resolve) => setTimeout(resolve, 100))
      const baselineResponseCreates = openaiMessages.filter((e) => e.type === "response.create").length

      // Caller makes a brief sub-vocal sound: VAD detects speech_started + frames,
      // but transcription never completes (no `conversation.item.input_audio_transcription.completed`).
      // OpenAI eventually emits speech_stopped. Without that event being wired
      // into the floor model, the floor stays stuck in caller-speaking and any
      // future legitimate response request is blocked.
      const appendBaseline = openaiMessages.filter((e) => e.type === "input_audio_buffer.append").length
      for (let index = 0; index < 14; index += 1) sendMediaFrame(socket, 0x00)
      await vi.waitFor(() => {
        const appended = openaiMessages.filter((e) => e.type === "input_audio_buffer.append").length
        expect(appended).toBeGreaterThanOrEqual(appendBaseline + 14)
      }, { timeout: 5_000 })
      openaiSockets[0]?.send(JSON.stringify({ type: "input_audio_buffer.speech_started" }))
      // Brief pause to let the runtime apply caller.speech.started.
      await new Promise((resolve) => setTimeout(resolve, 50))
      openaiSockets[0]?.send(JSON.stringify({ type: "input_audio_buffer.speech_stopped" }))

      // Now a real caller turn arrives with a transcript. The floor must have
      // released on speech_stopped so the gate allows the user-turn-final
      // response.create. Without speech_stopped wiring, the floor is stuck and
      // Slugger never speaks.
      openaiSockets[0]?.send(JSON.stringify({
        type: "conversation.item.input_audio_transcription.completed",
        transcript: "hey can you help me with something",
      }))

      await vi.waitFor(() => {
        expect(openaiMessages.filter((e) => e.type === "response.create").length).toBeGreaterThan(baselineResponseCreates)
      }, { timeout: 5_000 })
    } finally {
      for (const ws of openaiSockets) {
        if (ws.readyState === WebSocket.OPEN) await closeSocket(ws)
      }
      if (socket && socket.readyState === WebSocket.OPEN) await closeSocket(socket)
      if (server) await closeTwilioPhoneBridgeServer(server)
      await closeWebSocketServer(openaiServer)
      await fs.rm(outputDir, { recursive: true, force: true })
    }
  }, 25_000)
})
