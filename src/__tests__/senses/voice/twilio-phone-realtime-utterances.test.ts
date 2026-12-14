import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { WebSocketServer, type WebSocket } from "ws"
import { afterEach, describe, expect, it, onTestFailed, onTestFinished, vi } from "vitest"
import { buildVoiceTranscript, closeTwilioPhoneBridgeServer } from "../../../senses/voice"
import * as atomicFile from "../../../heart/atomic-file"
import * as mcp from "../../../repertoire/mcp-manager"
import * as tools from "../../../repertoire/tools"
import * as audio from "../../../senses/voice/audio-playback"
import { PendingVoiceCalls } from "../../../senses/voice/call-auth"
import type { VoiceCallIdentity } from "../../../senses/voice/call-auth"
import {
  TwilioOpenAIRealtimeMediaStreamSession,
  computeOpenAIWebhookSignature,
  computeTwilioSignature,
  createTwilioPhoneBridge,
  startTwilioPhoneBridgeServer,
  type TwilioPhoneBridgeOptions,
  type VoiceSessionSocket,
} from "../../../senses/voice/twilio-phone"
import { closeVoiceUtteranceBridge, openVoiceUtteranceBridge, recordVoiceUtterance, voiceUtterances } from "../../../senses/voice/utterances"

const AUTH_TOKEN = "twilio-auth-token-for-tests"
const BASE_URL = "https://voice.example.com"
const WEBHOOK_SECRET = `whsec_${Buffer.from("sip-outcome-secret").toString("base64")}`
const LINE = "+15557654321"
const CALLER = "+15551234567"
const AUDIO = Buffer.alloc(160, 0x7f).toString("base64")

const cleanups: Array<() => Promise<void> | void> = []
const beforeCleanups: Array<() => void> = []
afterEach(async () => {
  while (beforeCleanups.length) beforeCleanups.pop()!()
  vi.restoreAllMocks()
  while (cleanups.length) await cleanups.pop()!()
})

/** A fake OpenAI Realtime server: it records what the call sends and lets a test speak for OpenAI. */
async function fakeOpenAI() {
  const server = new WebSocketServer({ port: 0 })
  await new Promise<void>((resolve) => server.once("listening", () => resolve()))
  const sockets: WebSocket[] = []
  const received: Array<Record<string, unknown>> = []
  server.on("connection", (ws) => {
    sockets.push(ws)
    ws.on("message", (raw) => { received.push(JSON.parse(String(raw)) as Record<string, unknown>) })
  })
  cleanups.push(() => new Promise<void>((resolve) => {
    for (const ws of sockets) ws.terminate()
    server.close(() => resolve())
  }))
  const address = server.address() as { port: number }
  return {
    url: `ws://127.0.0.1:${address.port}/v1/realtime`,
    sockets,
    received,
    send(event: Record<string, unknown>) { sockets[0]!.send(JSON.stringify(event)) },
    creates: () => received.filter((event) => event.type === "response.create") as Array<{ response?: { instructions?: string } }>,
  }
}

async function outputFolder(): Promise<{ outputDir: string; agentRoot: string }> {
  const outputDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-voice-realtime-outcomes-"))
  cleanups.push(() => fs.rmSync(outputDir, { recursive: true, force: true }))
  const agentRoot = path.join(outputDir, "slugger.ouro")
  fs.mkdirSync(path.join(agentRoot, "friends"), { recursive: true })
  fs.writeFileSync(path.join(agentRoot, "friends", "ari.json"), JSON.stringify({
    id: "ari", name: "Ari", role: "primary", trustLevel: "family", connections: [],
    externalIds: [{ provider: "imessage-handle", externalId: CALLER, linkedAt: "2026-09-09T00:00:00Z" }],
    tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0,
    createdAt: "2026-09-09T00:00:00Z", updatedAt: "2026-09-09T00:00:00Z", schemaVersion: 1, kind: "human",
  }))
  return { outputDir, agentRoot }
}

function baseOptions(outputDir: string, agentRoot: string, openaiUrl: string): TwilioPhoneBridgeOptions {
  return {
    agentName: "slugger",
    agentRoot,
    publicBaseUrl: BASE_URL,
    outputDir,
    transcriber: { transcribe: vi.fn(async (request: { utteranceId: string }) => buildVoiceTranscript({ utteranceId: request.utteranceId, text: "hi", source: "whisper.cpp" })) },
    tts: { synthesize: vi.fn() },
    runSenseTurn: vi.fn(async () => ({ response: "ok", ponderDeferred: false })),
    downloadRecording: vi.fn(),
    playbackMode: "buffered",
    transportMode: "media-stream",
    twilioAuthToken: AUTH_TOKEN,
    pendingVoiceCalls: new PendingVoiceCalls(),
    openaiRealtime: { apiKey: "openai-secret", websocketUrl: openaiUrl },
  } as unknown as TwilioPhoneBridgeOptions
}

function twilioSocket() {
  const state = { open: true }
  const sent: Array<Record<string, unknown>> = []
  const onSend: Array<(event: Record<string, unknown>) => void> = []
  const socket: VoiceSessionSocket = {
    send: (data: string) => {
      const event = JSON.parse(data) as Record<string, unknown>
      for (const listener of onSend) listener(event)
      sent.push(event)
    },
    close: () => { state.open = false },
    isOpen: () => state.open,
    on: (() => undefined) as VoiceSessionSocket["on"],
  }
  return { socket, sent, onSend, marks: () => sent.filter((event) => event.event === "mark").map((event) => (event.mark as { name: string }).name) }
}

/** Speech-note writes started by any case and not yet settled, so a report can say whether an earlier case's write was still running. */
let unsettledSpeechNoteWrites = 0

type RealtimeSessionInternals = Record<string, unknown> & {
  closed: boolean
  streamSid: string | null
  pendingAudioSendCount: number
  audioClearGeneration: number
}

/**
 * Where a reply's first mark got to, for a mark wait that fails: fixed labels, counts and elapsed milliseconds only,
 * never event contents or what was written. It watches one call's session, utterance journal and Twilio socket while
 * the wait runs, and puts each back when the wait settles or the test ends, whichever comes first.
 */
function replyMarkDiagnostics(
  session: TwilioOpenAIRealtimeMediaStreamSession,
  journal: ReturnType<typeof voiceUtterances>,
  twilio: ReturnType<typeof twilioSocket>,
  responseId: string,
) {
  const startedAt = performance.now()
  const timeline: string[] = []
  const writes = { started: 0, settled: 0, rejected: 0 }
  const earlierUnsettledWrites = unsettledSpeechNoteWrites
  let active = true
  const mark = (label: string): void => {
    if (active) timeline.push(`${label} +${Math.round(performance.now() - startedAt)}ms`)
  }
  const internals = session as unknown as RealtimeSessionInternals
  const wrapped: string[] = []
  const wrap = (name: string, after: (event: Record<string, unknown>) => string): void => {
    // Leave a method another double already replaced alone.
    if (Object.hasOwn(internals, name)) return
    const original = internals[name] as (...args: unknown[]) => unknown
    internals[name] = function (this: unknown, ...args: unknown[]) {
      try {
        return original.apply(this, args)
      } finally {
        mark(after(args[0] as Record<string, unknown>))
      }
    }
    wrapped.push(name)
  }
  wrap("noteRealtimeResponseCreated", (event) =>
    (event.response as { id?: unknown } | undefined)?.id === responseId ? "response.created handled" : "another response.created handled")
  wrap("handleOpenAIAudioDelta", (event) => {
    if (event.response_id !== responseId) return "another reply's audio delta handled"
    return internals.pendingAudioSendCount > 0 ? "audio delta handled, held for the speech note" : "audio delta handled, sent at once"
  })

  const originalMarkSpokeAsync = journal.markSpokeAsync
  const markSpokeAsync: typeof originalMarkSpokeAsync = function (this: unknown, ...args) {
    const write = originalMarkSpokeAsync.apply(this, args)
    writes.started += 1
    unsettledSpeechNoteWrites += 1
    mark("speech note write started")
    // A side chain: the caller still gets this same promise, fulfilment or rejection unchanged.
    write.then(() => {
      unsettledSpeechNoteWrites -= 1
      writes.settled += 1
      mark("speech note write settled")
    }, () => {
      unsettledSpeechNoteWrites -= 1
      writes.rejected += 1
      mark("speech note write rejected")
    })
    return write
  }
  journal.markSpokeAsync = markSpokeAsync

  const onTwilioSend = (event: Record<string, unknown>): void => {
    if (event.event === "media" || event.event === "mark" || event.event === "clear") mark(`${event.event} sent to Twilio`)
  }
  twilio.onSend.push(onTwilioSend)

  return {
    mark,
    wrapped: () => [...wrapped],
    report(reason: string): string {
      const state = [
        `session closed: ${internals.closed}`,
        `stream started: ${Boolean(internals.streamSid)}`,
        `audio sends waiting: ${internals.pendingAudioSendCount}`,
        `clears: ${internals.audioClearGeneration}`,
        `marks sent: ${twilio.marks().length}`,
        `speech note writes started/settled/rejected/pending: ${writes.started}/${writes.settled}/${writes.rejected}/${writes.started - writes.settled - writes.rejected}`,
        `earlier cases' writes unsettled at start: ${earlierUnsettledWrites}`,
      ]
      return [`reply mark diagnostics (${reason}) at +${Math.round(performance.now() - startedAt)}ms:`, ...timeline.map((entry) => `  ${entry}`), ...state.map((entry) => `  ${entry}`)].join("\n")
    },
    dispose(): void {
      if (!active) return
      active = false
      for (const name of wrapped.splice(0)) delete internals[name]
      if (journal.markSpokeAsync === markSpokeAsync) journal.markSpokeAsync = originalMarkSpokeAsync
      const listener = twilio.onSend.indexOf(onTwilioSend)
      if (listener >= 0) twilio.onSend.splice(listener, 1)
    },
  }
}

/** A Realtime phone call over a Media Stream, past its greeting. */
async function realtimeCall(call: { initialAudio?: string } = {}) {
  const openai = await fakeOpenAI()
  const { outputDir, agentRoot } = await outputFolder()
  vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
  const options = { ...baseOptions(outputDir, agentRoot, openai.url), conversationEngine: "openai-realtime" } as TwilioPhoneBridgeOptions
  const twilio = twilioSocket()
  const identity: VoiceCallIdentity = { callSid: "CAone", agentName: "slugger", direction: "inbound", from: CALLER, to: LINE, engine: "openai-realtime", ...(call.initialAudio ? { initialAudio: call.initialAudio } : {}) }
  const session = new TwilioOpenAIRealtimeMediaStreamSession(twilio.socket, identity, options)
  session.attach()
  cleanups.push(() => session.end())
  session.handleRawMessage(JSON.stringify({ event: "start", start: { streamSid: "MZone", callSid: "CAone", customParameters: {} } }))
  await vi.waitFor(() => expect(openai.creates()).toHaveLength(1), { timeout: 10_000 })
  // The greeting is a reply the call asked for itself.
  openai.send({ type: "response.created", response: { id: "greeting" } })
  openai.send({ type: "response.output_audio.delta", response_id: "greeting", item_id: "item-greeting", content_index: 0, delta: AUDIO })
  openai.send({ type: "response.done", response: { id: "greeting" } })
  await vi.waitFor(() => expect(twilio.marks()).toHaveLength(1))
  session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: twilio.marks()[0] } }))
  const journal = voiceUtterances(outputDir)
  let lastReplyReport: string | null = null
  return {
    openai, twilio, session, outputDir, journal,
    /** What the last reply's failed mark wait saw, or null when it got its mark. */
    replyReport: () => lastReplyReport,
    /** The caller says something, and the call asks OpenAI for a reply to it. */
    async callerSays(itemId: string) {
      const before = openai.creates().length
      openai.send({ type: "conversation.item.input_audio_transcription.completed", item_id: itemId, transcript: "what's the weather?" })
      await vi.waitFor(() => expect(journal.get(`realtime-CAone-${itemId}`)).not.toBeNull())
      await vi.waitFor(() => expect(openai.creates()).toHaveLength(before + 1), { timeout: 5_000 })
    },
    /** OpenAI starts a reply and sends some of its audio, which the call passes to Twilio with a mark. */
    async replies(responseId: string) {
      const marks = twilio.marks().length
      const diagnostics = replyMarkDiagnostics(session, journal, twilio, responseId)
      let settled = false
      let report: string | null = null
      lastReplyReport = null
      // A failing wait reports where its mark got to; a test timeout mid-wait reports what was seen by then.
      onTestFailed(() => {
        const text = report ?? (settled ? null : diagnostics.report("test failed during the mark wait"))
        if (text) process.stderr.write(`${text}\n`)
      })
      onTestFinished(() => diagnostics.dispose())
      // Runs before this call's own teardown ends the session, so a test ending mid-wait reports the state it ended in.
      cleanups.push(() => {
        if (!settled && report === null) report = diagnostics.report("test ended during the mark wait")
      })
      try {
        openai.send({ type: "response.created", response: { id: responseId } })
        diagnostics.mark("response.created sent")
        openai.send({ type: "response.output_audio.delta", response_id: responseId, item_id: `item-${responseId}`, content_index: 0, delta: AUDIO })
        diagnostics.mark("audio delta sent")
        await vi.waitFor(() => expect(twilio.marks()).toHaveLength(marks + 1))
      } catch (error) {
        report = diagnostics.report("mark wait rejected")
        lastReplyReport = report
        throw error
      } finally {
        settled = true
        diagnostics.dispose()
      }
      return twilio.marks().at(-1)!
    },
  }
}

const loud = JSON.stringify({ event: "media", media: { payload: Buffer.alloc(160, 0x00).toString("base64") } })

describe("OpenAI Realtime utterance outcomes", () => {
  it("records what the caller said before asking for a reply, notes the reply before its audio goes, and answers it once Twilio played it", async () => {
    const call = await realtimeCall()
    const id = "realtime-CAone-item-1"
    expect(call.journal.pending()).toEqual([])
    const spokeWhenSent: boolean[] = []
    call.twilio.onSend.push((event) => { if (event.event === "media") spokeWhenSent.push(call.journal.get(id)?.spoke ?? false) })

    await call.callerSays("item-1")
    expect(call.journal.get(id)).toMatchObject({ attempts: 1, payload: { callSid: "CAone", friendId: "ari", transport: "openai-realtime" } })
    const mark = await call.replies("resp-1")
    expect(spokeWhenSent).toEqual([true])
    call.openai.send({ type: "response.done", response: { id: "resp-1" } })
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(call.journal.outcome(id)).toBeNull()

    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: mark } }))
    expect(call.journal.outcome(id)).toMatchObject({ outcome: "answered", attempts: 1 })
  })

  it("records an utterance as failed when the caller hung up before its reply played", async () => {
    const call = await realtimeCall()
    await call.callerSays("item-1")
    await call.replies("resp-1")
    call.session.handleRawMessage(JSON.stringify({ event: "stop" }))
    expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({ outcome: "failed", detail: "the call ended before the reply was played" })
  })

  it("records an utterance as failed when the caller talked over its reply before any played, and a later reply answers what they said next", async () => {
    const call = await realtimeCall()
    await call.callerSays("item-1")
    await call.replies("resp-1")
    for (let i = 0; i < 14; i += 1) call.session.handleRawMessage(loud)
    call.openai.send({ type: "input_audio_buffer.speech_started" })
    await vi.waitFor(() => expect(call.twilio.sent.some((event) => event.event === "clear")).toBe(true))
    call.openai.send({ type: "response.done", response: { id: "resp-1" } })
    await vi.waitFor(() => expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({
      outcome: "failed", detail: "the caller spoke again before the reply was played",
    }))
    // Twilio hands back the cleared marks, which do not count as played.
    for (const name of call.twilio.marks()) call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name } }))
    expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({ outcome: "failed" })

    await call.callerSays("item-2")
    const mark = await call.replies("resp-2")
    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: mark } }))
    expect(call.journal.outcome("realtime-CAone-item-2")).toMatchObject({ outcome: "answered" })
  })

  it("answers a reply whose later audio played after the caller talked over its start", async () => {
    const call = await realtimeCall()
    await call.callerSays("item-1")
    await call.replies("resp-1")
    for (let i = 0; i < 14; i += 1) call.session.handleRawMessage(loud)
    call.openai.send({ type: "input_audio_buffer.speech_started" })
    await vi.waitFor(() => expect(call.twilio.sent.some((event) => event.event === "clear")).toBe(true))
    const marks = call.twilio.marks().length
    call.openai.send({ type: "response.output_audio.delta", response_id: "resp-1", item_id: "item-resp-1", content_index: 0, delta: AUDIO })
    call.openai.send({ type: "response.done", response: { id: "resp-1" } })
    await vi.waitFor(() => expect(call.twilio.marks()).toHaveLength(marks + 1))
    expect(call.journal.outcome("realtime-CAone-item-1")).toBeNull()
    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: call.twilio.marks().at(-1) } }))
    expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({ outcome: "answered" })
  })

  it("records a reply that audio a tool played took the place of as failed", async () => {
    const call = await realtimeCall()
    await call.callerSays("item-1")
    await call.replies("resp-1")
    call.openai.send({
      type: "response.function_call_arguments.done", response_id: "resp-1", call_id: "call-tone", name: "voice_play_audio",
      arguments: JSON.stringify({ source: "tone", durationMs: 80, label: "beep" }),
    })
    call.openai.send({ type: "response.done", response: { id: "resp-1" } })
    await vi.waitFor(() => expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({
      outcome: "failed", detail: "audio a tool played took its place before the reply was played",
    }))
  })

  it("keeps a playing reply's marks when the call's opening audio goes after it, so the reply still counts once played", async () => {
    // Opening audio from a link takes a while to fetch; the caller speaks and a reply starts playing meanwhile.
    const fetched = Promise.withResolvers<void>()
    const prepare = audio.prepareVoiceCallAudio
    vi.spyOn(audio, "prepareVoiceCallAudio").mockImplementation(async (request, options) => {
      await fetched.promise
      return prepare({ source: "tone", label: "chime", toneHz: 440, durationMs: 40 }, options)
    })
    const call = await realtimeCall({ initialAudio: JSON.stringify({ source: "url", url: "https://audio.example.com/hello.mp3", label: "hello" }) })
    await call.callerSays("item-1")
    const mark = await call.replies("resp-1")
    fetched.resolve()
    await vi.waitFor(() => expect(call.twilio.marks().some((name) => name.startsWith("tool-audio-"))).toBe(true))
    // It goes after what is playing rather than in its place.
    expect(call.twilio.sent.some((event) => event.event === "clear")).toBe(false)
    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: mark } }))
    expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({ outcome: "answered" })
  })

  it("hands a reply that only called a tool on to the follow-up, noting a send before the tool runs", async () => {
    const call = await realtimeCall()
    const id = "realtime-CAone-item-1"
    const spokeWhenRun: string[][] = []
    vi.spyOn(tools, "rejectionWithoutApprover").mockResolvedValue(null)
    vi.spyOn(tools, "execTool").mockImplementation(async (_name, _args, ctx) => {
      // Nothing is noted until the tool's own checks pass and it says it is about to run.
      spokeWhenRun.push((call.journal.get(id)?.spokeRecords ?? []).map((spoke) => spoke.kind))
      await ctx?.beforeHandler?.()
      spokeWhenRun.push((call.journal.get(id)?.spokeRecords ?? []).map((spoke) => spoke.kind))
      return "sent"
    })
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-tool" } })
    call.openai.send({
      type: "response.function_call_arguments.done", response_id: "resp-tool", call_id: "call-send", name: "send_message",
      arguments: JSON.stringify({ friendId: "ari", channel: "bluebubbles", content: "on my way" }),
    })
    call.openai.send({ type: "response.done", response: { id: "resp-tool" } })
    await vi.waitFor(() => expect(call.openai.creates()).toHaveLength(3))
    expect(spokeWhenRun).toEqual([[], ["tool:send_message"]])

    const mark = await call.replies("resp-follow-up")
    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: mark } }))
    expect(call.journal.outcome(id)).toMatchObject({ outcome: "answered" })
  })

  it("cannot tie a reply OpenAI did not name to what the caller said, so it ends failed with the call", async () => {
    const call = await realtimeCall()
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: {} })
    call.openai.send({ type: "response.output_audio.delta", item_id: "item-unnamed", content_index: 0, delta: AUDIO })
    await vi.waitFor(() => expect(call.twilio.marks()).toHaveLength(2))
    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: call.twilio.marks()[1] } }))
    call.session.handleRawMessage(JSON.stringify({ event: "stop" }))
    expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({ outcome: "failed", detail: "the call ended before this was answered" })
  })

  it("does not note a send the tool's own checks refused before it ran", async () => {
    const call = await realtimeCall()
    vi.spyOn(tools, "rejectionWithoutApprover").mockResolvedValue(null)
    // The tool's preflight refuses it, so its handler never runs and beforeHandler is never called.
    vi.spyOn(tools, "execTool").mockResolvedValue("rejected: relationship authorization required")
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-tool" } })
    call.openai.send({
      type: "response.function_call_arguments.done", response_id: "resp-tool", call_id: "call-send", name: "send_message",
      arguments: JSON.stringify({ friendId: "ari", channel: "bluebubbles", content: "on my way" }),
    })
    await vi.waitFor(() => expect(call.openai.received.some((event) => event.type === "conversation.item.create"
      && (event.item as { output?: string }).output === "rejected: relationship authorization required")).toBe(true))
    expect(call.journal.get("realtime-CAone-item-1")).toMatchObject({ spoke: false })
  })

  it("records what the caller said as silent when the call hung up by choice without a spoken reply", async () => {
    const call = await realtimeCall()
    vi.spyOn(tools, "rejectionWithoutApprover").mockResolvedValue(null)
    vi.spyOn(tools, "execTool").mockImplementation(async (_name, _args, ctx) => {
      ctx?.voiceCall?.requestEnd()
      return "ending the call"
    })
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-bye" } })
    call.openai.send({ type: "response.function_call_arguments.done", response_id: "resp-bye", call_id: "call-end", name: "voice_end_call", arguments: "{}" })
    await vi.waitFor(() => expect(tools.execTool).toHaveBeenCalled())
    call.session.handleRawMessage(JSON.stringify({ event: "stop" }))
    expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({ outcome: "silent", detail: "the call was ended without a spoken reply" })
  })

  it("records what the caller said as silent when a machine answered the call", async () => {
    const call = await realtimeCall()
    await call.callerSays("item-1")
    call.session.end("a voicemail or fax machine answered the call, so it was ended")
    expect(call.journal.outcome("realtime-CAone-item-1")).toMatchObject({
      outcome: "silent", detail: "a voicemail or fax machine answered the call, so it was ended",
    })
  })

  it("does not note a tool the call refused to run", async () => {
    const call = await realtimeCall()
    vi.spyOn(tools, "rejectionWithoutApprover").mockResolvedValue("refused: nobody can approve this on a call")
    const exec = vi.spyOn(tools, "execTool")
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-tool" } })
    call.openai.send({
      type: "response.function_call_arguments.done", response_id: "resp-tool", call_id: "call-send", name: "send_message",
      arguments: JSON.stringify({ friendId: "ari", channel: "bluebubbles", content: "on my way" }),
    })
    await vi.waitFor(() => expect(call.openai.received.some((event) => event.type === "conversation.item.create"
      && (event.item as { output?: string }).output === "refused: nobody can approve this on a call")).toBe(true))
    expect(exec).not.toHaveBeenCalled()
    expect(call.journal.get("realtime-CAone-item-1")).toMatchObject({ spoke: false })
  })

  it("holds Realtime audio deltas in order until the async speech note lands, without blocking the event loop", async () => {
    const call = await realtimeCall()
    const id = "realtime-CAone-item-1"
    await call.callerSays("item-1")

    const realWrite = atomicFile.writeJsonAtomic
    const started = Promise.withResolvers<void>()
    const release = Promise.withResolvers<void>()
    vi.spyOn(atomicFile, "writeJsonAtomic").mockImplementationOnce(async (filePath, value) => {
      started.resolve()
      await release.promise
      return realWrite(filePath, value)
    })

    const sentMedia: string[] = []
    call.twilio.onSend.push((event) => {
      if (event.event === "media") {
        expect(call.journal.get(id)?.spoke).toBe(true)
        sentMedia.push((event.media as { payload: string }).payload)
      }
    })
    const delta1 = Buffer.alloc(160, 0x11).toString("base64")
    const delta2 = Buffer.alloc(160, 0x22).toString("base64")
    call.openai.send({ type: "response.created", response: { id: "resp-1" } })
    call.openai.send({ type: "response.output_audio.delta", response_id: "resp-1", item_id: "item-r1", content_index: 0, delta: delta1 })
    call.openai.send({ type: "response.output_audio.delta", response_id: "resp-1", item_id: "item-r1", content_index: 0, delta: delta2 })
    await started.promise

    // Event loop remains responsive while the note is in flight, and neither delta has gone to Twilio yet.
    let timerRan = false
    await new Promise<void>((resolve) => setTimeout(() => { timerRan = true; resolve() }, 10))
    expect(timerRan).toBe(true)
    expect(sentMedia).toEqual([])

    release.resolve()
    await vi.waitFor(() => expect(sentMedia).toEqual([delta1, delta2]))
  })

  it("drops queued Realtime audio deltas if barge-in clears playback before the async speech note lands", async () => {
    const call = await realtimeCall()
    await call.callerSays("item-1")

    const realWrite = atomicFile.writeJsonAtomic
    const started = Promise.withResolvers<void>()
    const release = Promise.withResolvers<void>()
    vi.spyOn(atomicFile, "writeJsonAtomic").mockImplementationOnce(async (filePath, value) => {
      started.resolve()
      await release.promise
      return realWrite(filePath, value)
    })

    const beforeMedia = call.twilio.sent.filter((event) => event.event === "media").length
    call.openai.send({ type: "response.created", response: { id: "resp-1" } })
    call.openai.send({ type: "response.output_audio.delta", response_id: "resp-1", item_id: "item-r1", content_index: 0, delta: AUDIO })
    await started.promise

    for (let i = 0; i < 14; i += 1) call.session.handleRawMessage(loud)
    call.openai.send({ type: "input_audio_buffer.speech_started" })
    await vi.waitFor(() => expect(call.twilio.sent.some((event) => event.event === "clear")).toBe(true))

    release.resolve()
    await new Promise((resolve) => setTimeout(resolve, 30))
    expect(call.twilio.sent.filter((event) => event.event === "media")).toHaveLength(beforeMedia)
  })

  describe("reply mark diagnostics", () => {
    it("reports where a reply's first mark stopped, keeps the wait's own error, and puts the call back", async () => {
      const call = await realtimeCall()
      await call.callerSays("item-1")
      const markSpokeAsync = call.journal.markSpokeAsync
      // Withhold the speech note so the mark cannot go; this checks the report, it does not reproduce a CI failure.
      const realWrite = atomicFile.writeJsonAtomic
      const release = Promise.withResolvers<void>()
      vi.spyOn(atomicFile, "writeJsonAtomic").mockImplementationOnce(async (filePath, value) => {
        await release.promise
        return realWrite(filePath, value)
      })
      try {
        const error = await call.replies("resp-1").catch((caught: unknown) => caught)
        expect(String(error)).toContain("expected [ 'rt-1' ] to have a length of 2 but got 1")
        const report = call.replyReport()!
        const order = [
          "response.created sent", "audio delta sent", "response.created handled",
          "speech note write started", "audio delta handled, held for the speech note",
        ].map((label) => report.indexOf(label))
        expect(order.every((at) => at > 0)).toBe(true)
        expect(order).toEqual([...order].sort((a, b) => a - b))
        expect(report).toContain("speech note writes started/settled/rejected/pending: 1/0/0/1")
        expect(report).toContain("session closed: false")
        expect(report).not.toContain("sent to Twilio")
        expect(report).not.toContain(AUDIO)
        expect(report).not.toContain("weather")
        expect(Object.hasOwn(call.session, "handleOpenAIAudioDelta")).toBe(false)
        expect(Object.hasOwn(call.session, "noteRealtimeResponseCreated")).toBe(false)
        expect(call.journal.markSpokeAsync).toBe(markSpokeAsync)
      } finally {
        release.resolve()
      }
      // The withheld write lands inside this case, so nothing is left running into the next one.
      await vi.waitFor(() => expect(call.twilio.marks()).toHaveLength(2))
    })

    it("says nothing when the mark arrives", async () => {
      const call = await realtimeCall()
      await call.callerSays("item-1")
      const stderr = vi.spyOn(process.stderr, "write")
      await call.replies("resp-1")
      expect(call.replyReport()).toBeNull()
      expect(stderr.mock.calls.some(([text]) => String(text).includes("reply mark diagnostics"))).toBe(false)
      expect(call.journal.get("realtime-CAone-item-1")).toMatchObject({ spoke: true })
      expect(Object.hasOwn(call.session, "handleOpenAIAudioDelta")).toBe(false)
    })

    it("hands back the speech note write's own promise and puts back whatever was there before", async () => {
      const call = await realtimeCall()
      const realMarkSpokeAsync = call.journal.markSpokeAsync
      const failure = new Error("write failed")
      const written = Promise.reject(failure)
      written.catch(() => undefined)
      const stub = vi.fn(() => written)
      call.journal.markSpokeAsync = stub
      const otherDouble = vi.fn()
      Object.assign(call.session, { handleOpenAIAudioDelta: otherDouble })
      const diagnostics = replyMarkDiagnostics(call.session, call.journal, call.twilio, "resp-1")
      try {
        expect(diagnostics.wrapped()).toEqual(["noteRealtimeResponseCreated"])
        expect((call.session as unknown as Record<string, unknown>).handleOpenAIAudioDelta).toBe(otherDouble)
        const returned = call.journal.markSpokeAsync("realtime-CAone-item-1")
        expect(returned).toBe(written)
        await expect(returned).rejects.toBe(failure)
        expect(stub).toHaveBeenCalledWith("realtime-CAone-item-1")
        await vi.waitFor(() => expect(diagnostics.report("check")).toContain("speech note writes started/settled/rejected/pending: 1/0/1/0"))
      } finally {
        diagnostics.dispose()
      }
      expect(call.journal.markSpokeAsync).toBe(stub)
      expect((call.session as unknown as Record<string, unknown>).handleOpenAIAudioDelta).toBe(otherDouble)
      expect(Object.hasOwn(call.session, "noteRealtimeResponseCreated")).toBe(false)
      delete (call.session as unknown as Record<string, unknown>).handleOpenAIAudioDelta
      call.journal.markSpokeAsync = realMarkSpokeAsync
    })
  })
})

/** An OpenAI SIP phone call, accepted and past its greeting request. */
async function sipCall() {
  const openai = await fakeOpenAI()
  const { outputDir, agentRoot } = await outputFolder()
  vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
  const options = {
    ...baseOptions(outputDir, agentRoot, openai.url),
    conversationEngine: "openai-sip",
    openaiSip: {
      projectId: "proj_test", webhookPath: "/voice/sip", webhookSecret: WEBHOOK_SECRET,
      websocketBaseUrl: openai.url, apiBaseUrl: "https://api.openai.test/v1",
      fetch: vi.fn(async () => new Response("", { status: 200 })),
    },
  } as unknown as TwilioPhoneBridgeOptions
  const bridge = createTwilioPhoneBridge(options)
  const params = { CallSid: "CAsip", From: CALLER, To: LINE }
  const dial = await bridge.handle({
    method: "POST", path: "/voice/twilio/incoming", body: new URLSearchParams(params).toString(),
    headers: { "x-twilio-signature": computeTwilioSignature({ authToken: AUTH_TOKEN, url: new URL("/voice/twilio/incoming", BASE_URL).toString(), params }) },
  })
  const uri = String(dial.body).match(/<Sip>([^<]+)<\/Sip>/)![1]!.replace(/&amp;/g, "&")
  const headers = [...new URL(uri.replace(/^sip:/, "sip://")).searchParams].map(([name, value]) => ({ name, value }))
  const payload = JSON.stringify({ type: "realtime.call.incoming", data: { call_id: "call_one", sip_headers: headers } })
  const timestamp = String(Math.floor(Date.now() / 1_000))
  await bridge.handle({
    method: "POST", path: "/voice/sip", body: payload,
    headers: { "webhook-id": "wh_1", "webhook-timestamp": timestamp, "webhook-signature": `v1,${computeOpenAIWebhookSignature({ secret: WEBHOOK_SECRET, webhookId: "wh_1", timestamp, payload })}` },
  })
  await vi.waitFor(() => expect(openai.creates()).toHaveLength(1), { timeout: 10_000 })
  openai.send({ type: "response.created", response: { id: "greeting" } })
  openai.send({ type: "response.content_part.added", response_id: "greeting", part: { type: "audio" } })
  openai.send({ type: "output_audio_buffer.started", response_id: "greeting" })
  openai.send({ type: "response.done", response: { id: "greeting", output: [{ type: "message", content: [{ type: "output_audio" }] }] } })
  const journal = voiceUtterances(outputDir)
  return {
    openai, journal,
    async callerSays(itemId: string) {
      const before = openai.creates().length
      openai.send({ type: "conversation.item.input_audio_transcription.completed", item_id: itemId, transcript: "what's the weather?" })
      await vi.waitFor(() => expect(journal.get(`sip-call_one-${itemId}`)).not.toBeNull())
      await vi.waitFor(() => expect(openai.creates()).toHaveLength(before + 1), { timeout: 5_000 })
    },
  }
}

describe("OpenAI SIP utterance outcomes", () => {
  it("records what the caller said, notes the reply's audio as it starts, and answers it once OpenAI streams it to the caller", async () => {
    const call = await sipCall()
    const id = "sip-call_one-item-1"
    await call.callerSays("item-1")
    expect(call.journal.get(id)).toMatchObject({ attempts: 1, spoke: false, payload: { callSid: "call_one", friendId: "ari", transport: "openai-sip", owner: { pid: process.pid, bridge: expect.any(String) } } })
    call.openai.send({ type: "response.created", response: { id: "resp-1" } })
    call.openai.send({ type: "response.content_part.added", response_id: "resp-1", part: { type: "output_text" } })
    call.openai.send({ type: "response.content_part.added", response_id: "resp-1", part: { type: "output_audio" } })
    await vi.waitFor(() => expect(call.journal.get(id)).toMatchObject({ spoke: true, spokeRecords: [expect.objectContaining({ kind: "speech:audio" })] }))
    expect(call.journal.outcome(id)).toBeNull()
    call.openai.send({ type: "output_audio_buffer.started", response_id: "resp-1" })
    await vi.waitFor(() => expect(call.journal.outcome(id)).toMatchObject({ outcome: "answered", attempts: 1 }))
  })

  it("hands a reply that made no audio on to the next, and keeps one that did until its audio starts", async () => {
    const call = await sipCall()
    const id = "sip-call_one-item-1"
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-tool" } })
    call.openai.send({ type: "response.done", response: { id: "resp-tool", output: [{ type: "function_call" }] } })
    await call.callerSays("item-2")
    call.openai.send({ type: "response.created", response: { id: "resp-2" } })
    call.openai.send({ type: "response.done", response: { id: "resp-2", output: [{ type: "message", content: [{ type: "output_audio" }] }] } })
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(call.journal.outcome(id)).toBeNull()
    call.openai.send({ type: "response.output_audio.delta", response_id: "resp-2", delta: AUDIO })
    await vi.waitFor(() => expect(call.journal.outcome(id)).toMatchObject({ outcome: "answered" }))
    expect(call.journal.outcome("sip-call_one-item-2")).toMatchObject({ outcome: "answered" })
  })

  it("notes a send only once the tool's own checks passed and it is about to run", async () => {
    const call = await sipCall()
    const id = "sip-call_one-item-1"
    const spokeWhenRun: string[][] = []
    vi.spyOn(tools, "rejectionWithoutApprover").mockResolvedValue(null)
    vi.spyOn(tools, "execTool").mockImplementation(async (_name, _args, ctx) => {
      spokeWhenRun.push((call.journal.get(id)?.spokeRecords ?? []).map((spoke) => spoke.kind))
      await ctx?.beforeHandler?.()
      spokeWhenRun.push((call.journal.get(id)?.spokeRecords ?? []).map((spoke) => spoke.kind))
      return "sent"
    })
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-tool" } })
    call.openai.send({
      type: "response.function_call_arguments.done", response_id: "resp-tool", call_id: "call-send", name: "send_message",
      arguments: JSON.stringify({ friendId: "ari", channel: "bluebubbles", content: "on my way" }),
    })
    await vi.waitFor(() => expect(spokeWhenRun).toEqual([[], ["tool:send_message"]]))
  })

  it("does not note a send the tool's own checks refused before it ran", async () => {
    const call = await sipCall()
    vi.spyOn(tools, "rejectionWithoutApprover").mockResolvedValue(null)
    // The tool's preflight refuses it, so its handler never runs and beforeHandler is never called.
    vi.spyOn(tools, "execTool").mockResolvedValue("rejected: relationship authorization required")
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-tool" } })
    call.openai.send({
      type: "response.function_call_arguments.done", response_id: "resp-tool", call_id: "call-send", name: "send_message",
      arguments: JSON.stringify({ friendId: "ari", channel: "bluebubbles", content: "on my way" }),
    })
    await vi.waitFor(() => expect(call.openai.received.some((event) => event.type === "conversation.item.create"
      && (event.item as { output?: string }).output === "rejected: relationship authorization required")).toBe(true))
    expect(call.journal.get("sip-call_one-item-1")).toMatchObject({ spoke: false })
  })

  it("records what the caller said as silent when the call hung up by choice without a spoken reply", async () => {
    const call = await sipCall()
    vi.spyOn(tools, "rejectionWithoutApprover").mockResolvedValue(null)
    vi.spyOn(tools, "execTool").mockImplementation(async (_name, _args, ctx) => {
      ctx?.voiceCall?.requestEnd()
      return "ending the call"
    })
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-bye" } })
    call.openai.send({ type: "response.function_call_arguments.done", response_id: "resp-bye", call_id: "call-end", name: "voice_end_call", arguments: "{}" })
    await vi.waitFor(() => expect(tools.execTool).toHaveBeenCalled())
    call.openai.sockets[0]!.close()
    await vi.waitFor(() => expect(call.journal.outcome("sip-call_one-item-1")).toMatchObject({
      outcome: "silent", detail: "the call was ended without a spoken reply",
    }))
  })

  it("cannot tie a reply OpenAI did not name to what the caller said, so it ends failed with the call", async () => {
    const call = await sipCall()
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: {} })
    call.openai.send({ type: "output_audio_buffer.started" })
    await new Promise((resolve) => setTimeout(resolve, 50))
    call.openai.sockets[0]!.close()
    await vi.waitFor(() => expect(call.journal.outcome("sip-call_one-item-1")).toMatchObject({
      outcome: "failed", detail: "the call ended before this was answered",
    }))
  })

  it("records an utterance as failed when the call ended before its reply's audio started", async () => {
    const call = await sipCall()
    await call.callerSays("item-1")
    call.openai.send({ type: "response.created", response: { id: "resp-1" } })
    call.openai.send({ type: "response.content_part.added", response_id: "resp-1", part: { type: "audio" } })
    await vi.waitFor(() => expect(call.journal.get("sip-call_one-item-1")).toMatchObject({ spoke: true }))
    call.openai.sockets[0]!.close()
    await vi.waitFor(() => expect(call.journal.outcome("sip-call_one-item-1")).toMatchObject({
      outcome: "failed", detail: "the call ended before the reply was played",
    }))
  })
})

describe("Realtime and SIP utterances a stopped process left", () => {
  it("records them as failed once the bridge is listening, saying what the caller already heard", async () => {
    const { outputDir, agentRoot } = await outputFolder()
    const left = recordVoiceUtterance(outputDir, "sip-call_old-item-1", { callSid: "call_old", friendId: "ari", sessionKey: "phone", transport: "openai-sip" })!
    await left.noteSpoke({ kind: "speech:audio", sentAt: "2026-11-23T10:00:00.000Z", outboundRecordId: null, textHash: null, textLength: null })
    recordVoiceUtterance(outputDir, "realtime-CAold-item-1", { callSid: "CAold", friendId: "ari", sessionKey: "phone", transport: "openai-realtime" })
    const server = await startTwilioPhoneBridgeServer({ ...baseOptions(outputDir, agentRoot, "ws://127.0.0.1:9"), port: 0, host: "127.0.0.1" })
    cleanups.push(() => closeTwilioPhoneBridgeServer(server))
    expect(voiceUtterances(outputDir).outcome("sip-call_old-item-1")).toMatchObject({
      outcome: "failed", detail: "the voice sense restarted after 1 send (speech:audio at 2026-11-23T10:00:00.000Z) went out; live audio is not replayed",
    })
    expect(voiceUtterances(outputDir).outcome("realtime-CAold-item-1")).toMatchObject({ outcome: "failed" })
  })
})

function localAudioPhaseDiagnostics() {
  const start = performance.now()
  const timeline: string[] = []
  const restore: Array<() => void> = []
  let frozen: string | undefined
  const mark = (label: string, since?: number): void => {
    if (frozen !== undefined) return
    const now = performance.now()
    timeline.push(`${label} +${Math.round(now - start)}ms${since === undefined ? "" : ` duration=${Math.round(now - since)}ms`}`)
  }
  const report = (): string => frozen ?? `local audio phases at +${Math.round(performance.now() - start)}ms:\n${timeline.join("\n")}`
  const finish = (): void => {
    if (frozen !== undefined) return
    frozen = report()
    for (const undo of restore.splice(0).reverse()) undo()
    const index = beforeCleanups.indexOf(finish)
    if (index >= 0) beforeCleanups.splice(index, 1)
  }
  // Vitest can run afterEach before onTestFailed; freeze before session shutdown changes the evidence.
  beforeCleanups.push(finish)
  onTestFinished(finish)
  onTestFailed(() => process.stderr.write(`${report()}\n`))
  return {
    mark, report, finish,
    observe(target: object, key: "appendTranscript" | "settle"): void {
      if (frozen !== undefined) return
      const descriptor = Object.getOwnPropertyDescriptor(target, key)
      const original = Reflect.get(target, key)
      if (typeof original !== "function" || vi.isMockFunction(original) || (descriptor && (!descriptor.configurable || !("value" in descriptor)))) {
        mark(`${key} not instrumented`)
        return
      }
      const wrapped = function (this: unknown, ...args: unknown[]): unknown {
        const entered = performance.now()
        mark(`${key} started`)
        try {
          const result: unknown = Reflect.apply(original, this, args)
          if (result instanceof Promise) {
            // Observe a side chain; return the original promise, including its original rejection.
            void result.then(
              () => mark(`${key} settled`, entered),
              () => mark(`${key} rejected`, entered),
            )
          } else {
            mark(`${key} returned`, entered)
          }
          return result
        } catch (error) {
          mark(`${key} threw`, entered)
          throw error
        }
      }
      Object.defineProperty(target, key, descriptor
        ? { ...descriptor, value: wrapped }
        : { configurable: true, writable: true, value: wrapped })
      restore.push(() => {
        if (Reflect.get(target, key) !== wrapped) return
        if (descriptor) Object.defineProperty(target, key, descriptor)
        else Reflect.deleteProperty(target, key)
      })
    },
  }
}

/** A Realtime local audio room session, past its opening disclosure (or joined silently on consent). */
async function localAudioCall(
  options: { disclosure?: "spoken" | "silent"; ownerAlone?: boolean } = {},
  diagnostics?: ReturnType<typeof localAudioPhaseDiagnostics>,
) {
  diagnostics?.mark("fixture started")
  const disclosure = options.disclosure ?? "spoken"
  const openai = await fakeOpenAI()
  const { outputDir, agentRoot } = await outputFolder()
  vi.spyOn(mcp, "getSharedMcpManager").mockResolvedValue(null)
  const bridgeOptions = { ...baseOptions(outputDir, agentRoot, openai.url), conversationEngine: "openai-realtime" } as TwilioPhoneBridgeOptions
  const socket = twilioSocket()
  const bridge = openVoiceUtteranceBridge()
  cleanups.push(() => closeVoiceUtteranceBridge(bridge))
  const identity: VoiceCallIdentity = {
    callSid: "local-audio-room1",
    agentName: "slugger",
    direction: "inbound",
    from: "local-audio-room",
    to: "local-audio:slugger",
    engine: "openai-realtime",
    friendId: "ari",
    local: {
      mode: "conversation",
      ownerAlone: options.ownerAlone === true,
      ownerName: "Ari",
      participants: "Ari, Sam",
      occasion: "design review",
      disclosure,
      ...(disclosure === "silent" ? { consentStatement: "Ari said everyone agreed to a silent join" } : {}),
    },
  }
  const session = new TwilioOpenAIRealtimeMediaStreamSession(socket.socket, identity, bridgeOptions, { utteranceBridge: bridge })
  diagnostics?.observe(session, "appendTranscript")
  session.attach()
  cleanups.push(() => session.end())
  session.handleRawMessage(JSON.stringify({ event: "start", start: { streamSid: "MZlocal-audio-room1", callSid: "local-audio-room1", customParameters: {} } }))
  if (disclosure === "spoken") {
    await vi.waitFor(() => expect(openai.creates()).toHaveLength(1), { timeout: 10_000 })
    openai.send({ type: "response.created", response: { id: "disclosure-1" } })
    openai.send({ type: "response.output_audio.delta", response_id: "disclosure-1", item_id: "item-disc", content_index: 0, delta: AUDIO })
    openai.send({ type: "response.output_audio_transcript.done", response_id: "disclosure-1", item_id: "item-disc", transcript: "I'm slugger, Ari's AI assistant; I'm transcribing." })
    openai.send({ type: "response.done", response: { id: "disclosure-1", status: "completed" } })
    await vi.waitFor(() => expect(socket.marks().some((name) => name.startsWith("disclosure-"))).toBe(true))
    for (const mark of socket.marks()) session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: mark } }))
  } else {
    await vi.waitFor(() => expect(openai.received.some((event) => event.type === "session.update")).toBe(true), { timeout: 10_000 })
  }
  const journal = voiceUtterances(outputDir)
  diagnostics?.observe(journal, "settle")
  diagnostics?.mark("fixture ready")
  return {
    openai, socket, session, outputDir, journal, bridge,
    async roomSays(itemId: string, transcript = "Hey Slugger, what do you think?") {
      const before = openai.creates().length
      openai.send({ type: "conversation.item.input_audio_transcription.completed", item_id: itemId, transcript })
      diagnostics?.mark("transcript sent")
      await vi.waitFor(() => expect(journal.get(`local-audio-local-audio-room1-${itemId}`)).not.toBeNull())
      diagnostics?.mark("transcript recorded")
      await vi.waitFor(() => expect(openai.creates()).toHaveLength(before + 1), { timeout: 5_000 })
      diagnostics?.mark("response request observed")
    },
    async replies(responseId: string) {
      const marks = socket.marks().length
      openai.send({ type: "response.created", response: { id: responseId } })
      openai.send({ type: "response.output_audio.delta", response_id: responseId, item_id: `item-${responseId}`, content_index: 0, delta: AUDIO })
      diagnostics?.mark("reply sent")
      await vi.waitFor(() => expect(socket.marks()).toHaveLength(marks + 1))
      diagnostics?.mark("reply mark observed")
      return socket.marks().at(-1)!
    },
  }
}

describe("local audio phase diagnostics", () => {
  it("preserves receivers, arguments, return values and thrown errors without recording their contents", () => {
    const diagnostics = localAudioPhaseDiagnostics()
    const secret = { text: "private transcript" }
    const failure = new Error("private write error")
    const target = {
      appendTranscript(this: unknown, ...args: unknown[]) {
        expect(this).toBe(target)
        expect(args).toEqual(["user", secret])
        return secret
      },
      settle() { throw failure },
    }
    const append = target.appendTranscript
    const settle = target.settle
    diagnostics.observe(target, "appendTranscript")
    diagnostics.observe(target, "settle")
    expect(target.appendTranscript("user", secret)).toBe(secret)
    try {
      target.settle()
      expect.unreachable("settle must throw")
    } catch (error) {
      expect(error).toBe(failure)
    }
    diagnostics.finish()
    expect(target.appendTranscript).toBe(append)
    expect(target.settle).toBe(settle)
    expect(diagnostics.report()).toContain("appendTranscript returned")
    expect(diagnostics.report()).toContain("settle threw")
    expect(diagnostics.report()).not.toContain("private")
  })

  it("returns the original promises, distinguishes rejection, and ignores settlement after capture ends", async () => {
    const diagnostics = localAudioPhaseDiagnostics()
    const pending = Promise.withResolvers<void>()
    const failure = new Error("private rejection")
    const rejected = Promise.reject(failure)
    const target = { appendTranscript: () => pending.promise, settle: () => rejected }
    diagnostics.observe(target, "appendTranscript")
    diagnostics.observe(target, "settle")
    expect(target.appendTranscript()).toBe(pending.promise)
    const returned = target.settle()
    expect(returned).toBe(rejected)
    await expect(returned).rejects.toBe(failure)
    expect(diagnostics.report()).toContain("settle rejected")
    diagnostics.finish()
    const frozen = diagnostics.report()
    pending.resolve()
    await pending.promise
    expect(diagnostics.report()).toBe(frozen)
    expect(frozen).toContain("appendTranscript started")
    expect(frozen).not.toContain("appendTranscript settled")
  })

  it("leaves existing and replacement doubles alone and restores inherited methods", () => {
    const diagnostics = localAudioPhaseDiagnostics()
    const double = vi.fn()
    const target = new class {
      appendTranscript() {}
      settle = double
    }()
    const original = target.appendTranscript
    diagnostics.observe(target, "appendTranscript")
    diagnostics.observe(target, "settle")
    expect(target.settle).toBe(double)
    diagnostics.finish()
    expect(Object.hasOwn(target, "appendTranscript")).toBe(false)
    expect(target.appendTranscript).toBe(original)
    const next = localAudioPhaseDiagnostics()
    next.observe(target, "appendTranscript")
    target.appendTranscript = double
    next.finish()
    expect(target.appendTranscript).toBe(double)
  })

  it("observes fulfillment quietly and stops before teardown touches the same objects", async () => {
    const diagnostics = localAudioPhaseDiagnostics()
    const result = Promise.resolve("private result")
    const target = { appendTranscript: () => result }
    const original = target.appendTranscript
    const stderr = vi.spyOn(process.stderr, "write")
    diagnostics.observe(target, "appendTranscript")
    expect(target.appendTranscript()).toBe(result)
    await result
    expect(diagnostics.report()).toContain("appendTranscript settled")
    diagnostics.finish()
    const frozen = diagnostics.report()
    expect(target.appendTranscript).toBe(original)
    target.appendTranscript()
    diagnostics.mark("after teardown")
    expect(diagnostics.report()).toBe(frozen)
    expect(stderr).not.toHaveBeenCalled()
  })
})

describe("Local audio room Realtime utterance outcomes", () => {
  it("records local-audio transport, waits for async speech note before playback, and settles answered only after mark echo", async () => {
    const call = await localAudioCall()
    const id = "local-audio-local-audio-room1-item-1"
    expect(call.journal.pending()).toEqual([])
    await call.roomSays("item-1", "Hey Slugger, what time is it?")
    expect(call.journal.get(id)).toMatchObject({
      attempts: 1,
      spoke: false,
      payload: {
        callSid: "local-audio-room1",
        friendId: "ari",
        sessionKey: "local-audio-local-audio-room1",
        transport: "local-audio",
        owner: { pid: process.pid, bridge: call.bridge },
      },
    })

    const realWrite = atomicFile.writeJsonAtomic
    const started = Promise.withResolvers<void>()
    const release = Promise.withResolvers<void>()
    vi.spyOn(atomicFile, "writeJsonAtomic").mockImplementationOnce(async (filePath, value) => {
      started.resolve()
      await release.promise
      return realWrite(filePath, value)
    })

    const sentMedia: string[] = []
    call.socket.onSend.push((event) => {
      if (event.event === "media") {
        expect(call.journal.get(id)?.spoke).toBe(true)
        sentMedia.push((event.media as { payload: string }).payload)
      }
    })
    const delta1 = Buffer.alloc(160, 0x31).toString("base64")
    const delta2 = Buffer.alloc(160, 0x32).toString("base64")
    call.openai.send({ type: "response.created", response: { id: "resp-1" } })
    call.openai.send({ type: "response.output_audio.delta", response_id: "resp-1", item_id: "item-r1", content_index: 0, delta: delta1 })
    call.openai.send({ type: "response.output_audio.delta", response_id: "resp-1", item_id: "item-r1", content_index: 0, delta: delta2 })
    await started.promise

    // Speech note is still writing asynchronously: event loop runs and no audio has reached local playback yet.
    let timerRan = false
    await new Promise<void>((resolve) => setTimeout(() => { timerRan = true; resolve() }, 10))
    expect(timerRan).toBe(true)
    expect(sentMedia).toEqual([])

    release.resolve()
    await vi.waitFor(() => expect(sentMedia).toEqual([delta1, delta2]))
    call.openai.send({ type: "response.done", response: { id: "resp-1", status: "completed" } })
    await new Promise((resolve) => setTimeout(resolve, 40))
    expect(call.journal.outcome(id)).toBeNull()

    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: call.socket.marks().at(-1) } }))
    expect(call.journal.outcome(id)).toMatchObject({ outcome: "answered", attempts: 1 })
  })

  it("settles intentional room silence as silent without leaking into later addressed turns", async () => {
    const call = await localAudioCall({ disclosure: "silent" })
    const silentId = "local-audio-local-audio-room1-item-chatter"
    const addressedId = "local-audio-local-audio-room1-item-question"

    await call.roomSays("item-chatter", "Sam, did you see the game last night?")
    call.openai.send({ type: "response.created", response: { id: "resp-quiet" } })
    call.openai.send({ type: "response.done", response: { id: "resp-quiet", status: "completed", output: [] } })
    await vi.waitFor(() => expect(call.journal.outcome(silentId)).toMatchObject({
      outcome: "silent", detail: "stayed silent in the local audio room", attempts: 1,
    }))

    await call.roomSays("item-question", "Slugger, can you chime in?")
    const mark = await call.replies("resp-spoken")
    call.openai.send({ type: "response.done", response: { id: "resp-spoken", status: "completed" } })
    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: mark } }))
    expect(call.journal.outcome(addressedId)).toMatchObject({ outcome: "answered", attempts: 1 })
    expect(call.journal.outcome(silentId)).toMatchObject({ outcome: "silent" })
  })

  it("hands a tool-calling response on to the follow-up reply", async () => {
    const call = await localAudioCall({ disclosure: "silent" })
    const toneId = "local-audio-local-audio-room1-item-tone"
    await call.roomSays("item-tone", "Slugger, play a quick tone then tell me when done.")
    call.openai.send({ type: "response.created", response: { id: "resp-tool" } })
    call.openai.send({
      type: "response.function_call_arguments.done", response_id: "resp-tool", call_id: "call-tone", name: "voice_play_audio",
      arguments: JSON.stringify({ source: "tone", durationMs: 40, label: "beep" }),
    })
    call.openai.send({ type: "response.done", response: { id: "resp-tool", status: "completed", output: [{ type: "function_call" }] } })
    await vi.waitFor(() => expect(call.openai.creates()).toHaveLength(2), { timeout: 5_000 })
    expect(call.journal.outcome(toneId)).toBeNull()
    const mark = await call.replies("resp-after-tone")
    call.session.handleRawMessage(JSON.stringify({ event: "mark", mark: { name: mark } }))
    expect(call.journal.outcome(toneId)).toMatchObject({ outcome: "answered" })
  })

  it("settles voice_end_call without a spoken reply as silent", async () => {
    const call = await localAudioCall({ disclosure: "silent" })
    const byeId = "local-audio-local-audio-room1-item-bye"
    vi.spyOn(tools, "rejectionWithoutApprover").mockResolvedValue(null)
    vi.spyOn(tools, "execTool").mockImplementation(async (_name, _args, ctx) => {
      ctx?.voiceCall?.requestEnd()
      return "leaving"
    })
    await call.roomSays("item-bye", "Slugger, you can leave now.")
    call.openai.send({ type: "response.created", response: { id: "resp-bye" } })
    call.openai.send({ type: "response.function_call_arguments.done", response_id: "resp-bye", call_id: "call-end", name: "voice_end_call", arguments: "{}" })
    call.openai.send({ type: "response.done", response: { id: "resp-bye", status: "completed", output: [{ type: "function_call" }] } })
    await vi.waitFor(() => expect(tools.execTool).toHaveBeenCalled())
    call.session.handleRawMessage(JSON.stringify({ event: "stop" }))
    expect(call.journal.outcome(byeId)).toMatchObject({
      outcome: "silent", detail: "the local audio session was ended without a spoken reply",
    })
  })

  it("settles local-audio failures honestly on barge-in, response error, disconnect, and quiet leave with unplayed speech", async () => {
    const diagnostics = localAudioPhaseDiagnostics()
    try {
      const call = await localAudioCall({ disclosure: "silent" }, diagnostics)

      // Barge-in before audio played fails with room-specific wording.
      diagnostics.mark("barge-in started")
      await call.roomSays("item-barge", "Slugger, explain this.")
      await call.replies("resp-barge")
      for (let i = 0; i < 14; i += 1) call.session.handleRawMessage(loud)
      call.openai.send({ type: "input_audio_buffer.speech_started" })
      diagnostics.mark("waiting for clear")
      await vi.waitFor(() => expect(call.socket.sent.some((event) => event.event === "clear")).toBe(true))
      call.openai.send({ type: "response.done", response: { id: "resp-barge", status: "cancelled" } })
      diagnostics.mark("waiting for barge-in outcome")
      await vi.waitFor(() => expect(call.journal.outcome("local-audio-local-audio-room1-item-barge")).toMatchObject({
        outcome: "failed", detail: "someone in the room spoke before the reply was played",
      }))
      diagnostics.mark("barge-in outcome observed")

      // Response failure without audio settles as failed (not silent).
      diagnostics.mark("response failure started")
      await call.roomSays("item-err", "Slugger, try again.")
      call.openai.send({ type: "response.created", response: { id: "resp-err" } })
      call.openai.send({ type: "response.done", response: { id: "resp-err", status: "failed", output: [] } })
      diagnostics.mark("waiting for failed response outcome")
      await vi.waitFor(() => expect(call.journal.outcome("local-audio-local-audio-room1-item-err")).toMatchObject({
        outcome: "failed", detail: "the Realtime response failed before audio played",
      }))
      diagnostics.mark("failed response outcome observed")

      // Quiet leave settles unstarted utterances as silent and unplayed speech as failed.
      diagnostics.mark("quiet leave started")
      await call.roomSays("item-unplayed", "Slugger, one more thing.")
      await call.replies("resp-unplayed")
      call.openai.send({ type: "conversation.item.input_audio_transcription.completed", item_id: "item-waiting", transcript: "Actually never mind." })
      diagnostics.mark("waiting for unanswered transcript")
      await vi.waitFor(() => expect(call.journal.get("local-audio-local-audio-room1-item-waiting")).not.toBeNull())
      diagnostics.mark("leave called")
      call.session.leave("the local audio session left without a spoken reply")
      expect(call.journal.outcome("local-audio-local-audio-room1-item-unplayed")).toMatchObject({
        outcome: "failed", detail: "the local audio session ended before the reply was played",
      })
      expect(call.journal.outcome("local-audio-local-audio-room1-item-waiting")).toMatchObject({
        outcome: "silent", detail: "the local audio session left without a spoken reply",
      })
      diagnostics.mark("leave outcomes observed")

      // Disconnect before reply settles as failed.
      diagnostics.mark("disconnect started")
      const disconnected = await localAudioCall({ disclosure: "silent" }, diagnostics)
      await disconnected.roomSays("item-drop", "Slugger?")
      disconnected.openai.sockets[0]!.close()
      diagnostics.mark("waiting for disconnect outcome")
      await vi.waitFor(() => expect(disconnected.journal.outcome("local-audio-local-audio-room1-item-drop")).toMatchObject({
        outcome: "failed", detail: "the local audio session ended before this was answered",
      }))
      diagnostics.mark("disconnect outcome observed")
    } finally {
      diagnostics.finish()
    }
  })

  it("handles leave() cleanly even before a session has started", async () => {
    const { outputDir, agentRoot } = await outputFolder()
    const socket = twilioSocket()
    const identity: VoiceCallIdentity = {
      callSid: "local-audio-prestart", agentName: "slugger", direction: "inbound",
      from: "local-audio-room", to: "local-audio:slugger", engine: "openai-realtime",
      local: { mode: "conversation", ownerAlone: false, disclosure: "silent", consentStatement: "everyone agreed" },
    }
    const session = new TwilioOpenAIRealtimeMediaStreamSession(socket.socket, identity, baseOptions(outputDir, agentRoot, "ws://127.0.0.1:9"))
    expect(() => session.leave("the local audio session left without a spoken reply")).not.toThrow()
    expect(socket.socket.isOpen()).toBe(false)
  })
})
