import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { spawnSync } from "node:child_process"
import { afterEach, describe, expect, it, vi } from "vitest"
import { voiceTestOptions, waitForVoice } from "./voice-waits"
import { buildVoiceTranscript, closeTwilioPhoneBridgeServer } from "../../../senses/voice"
import * as nerves from "../../../nerves/runtime"
import type { VoiceCallIdentity } from "../../../senses/voice/call-auth"
import { TwilioAudioStreamJobStore, TwilioMediaStreamSession, computeTwilioSignature, startTwilioPhoneBridgeServer, type TwilioPhoneBridge, type VoiceSessionSocket } from "../../../senses/voice/twilio-phone"
import { recordVoiceUtterance, voiceUtterances } from "../../../senses/voice/utterances"
import { AUTH_TOKEN, BASE_URL, CALLER, LINE, cleanupFixtures, fixture, start } from "./twilio-auth-fixture"

afterEach(async () => {
  vi.restoreAllMocks()
  await cleanupFixtures()
})

const recording = (recordingSid: string) => ({
  CallSid: "CAone", RecordingSid: recordingSid, RecordingUrl: `https://api.twilio.com/Recordings/${recordingSid}`, From: CALLER, To: LINE,
})

function fakeSocket() {
  const state = { open: true }
  const sent: string[] = []
  const socket: VoiceSessionSocket = {
    send: (data: string) => { sent.push(data) },
    close: () => { state.open = false },
    isOpen: () => state.open,
    on: (() => undefined) as VoiceSessionSocket["on"],
  }
  return { socket, sent }
}

function media(byte: number): string {
  return JSON.stringify({ event: "media", media: { payload: Buffer.alloc(160, byte).toString("base64") } })
}

const identity = (overrides: Partial<VoiceCallIdentity> = {}): VoiceCallIdentity => ({
  callSid: "CAone", agentName: "slugger", direction: "inbound", from: CALLER, to: LINE, engine: "cascade", ...overrides,
})

/** Speak one utterance into a session: a few voiced frames, then silence. */
function speak(session: TwilioMediaStreamSession): void {
  for (let i = 0; i < 4; i += 1) session.handleRawMessage(media(0x00))
  for (let i = 0; i < 4; i += 1) session.handleRawMessage(media(0xff))
}

/** Post a Twilio-signed webhook to a bridge. */
function signedPost(bridge: TwilioPhoneBridge, route: string, params: Record<string, string>) {
  return bridge.handle({
    method: "POST", path: route, body: new URLSearchParams(params).toString(),
    headers: { "x-twilio-signature": computeTwilioSignature({ authToken: AUTH_TOKEN, url: new URL(route, BASE_URL).toString(), params }) },
  })
}

function emitted(name: string): unknown[] {
  return vi.mocked(nerves.emitNervesEvent).mock.calls.map(([event]) => event).filter((event) => event.event === name)
}

describe("Twilio recording outcomes", voiceTestOptions, () => {
  it("records a recording's turn as answered, and runs a repeated callback for it only once", async () => {
    const f = await fixture({ transportMode: "record-play" })
    vi.spyOn(nerves, "emitNervesEvent")
    await f.post("/voice/twilio/recording", recording("REone"))
    expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REone")).toMatchObject({ outcome: "answered", attempts: 1 })
    const turns = f.runSenseTurn.mock.calls.length

    const again = await f.post("/voice/twilio/recording", recording("REone"))
    expect(f.runSenseTurn).toHaveBeenCalledTimes(turns)
    expect(String(again.body)).toContain("<Redirect")
    expect(String(again.body)).not.toContain("<Play>")
    expect(emitted("senses.voice_twilio_recording_duplicate")).toEqual([expect.objectContaining({ meta: expect.objectContaining({ inFlight: false }) })])
  })

  it("answers a callback Twilio repeats while the first is still running with the first one's reply, running the turn once", async () => {
    const f = await fixture({ transportMode: "record-play" })
    vi.spyOn(nerves, "emitNervesEvent")
    const release = Promise.withResolvers<void>()
    const turn = f.runSenseTurn.getMockImplementation()!
    f.runSenseTurn.mockImplementationOnce(async (request) => {
      await release.promise
      return turn(request)
    })
    const first = f.post("/voice/twilio/recording", recording("REslow"))
    const retry = f.post("/voice/twilio/recording", recording("REslow"))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalledTimes(1))
    release.resolve()
    const [firstReply, retryReply] = await Promise.all([first, retry])
    expect(f.runSenseTurn).toHaveBeenCalledTimes(1)
    expect(String(firstReply.body)).toContain("<Play>")
    expect(retryReply.body).toEqual(firstReply.body)
    expect(emitted("senses.voice_twilio_recording_duplicate")).toEqual([expect.objectContaining({ meta: expect.objectContaining({ inFlight: true }) })])
    expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REslow")).toMatchObject({ outcome: "answered", attempts: 1 })
  })

  it("gives a streamed recording's retry the same play link while its stream is still there", async () => {
    const f = await fixture({ transportMode: "record-play", playbackMode: "stream" })
    const release = Promise.withResolvers<void>()
    const turn = f.runSenseTurn.getMockImplementation()!
    f.runSenseTurn.mockImplementationOnce(async (request) => {
      await release.promise
      return turn(request)
    })
    const first = await f.post("/voice/twilio/recording", recording("REstreamed"))
    expect(String(first.body)).toContain("<Play>")
    const duringTurn = await f.post("/voice/twilio/recording", recording("REstreamed"))
    expect(duringTurn.body).toEqual(first.body)
    release.resolve()
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REstreamed")).toMatchObject({ outcome: "answered" }))
    const afterTurn = await f.post("/voice/twilio/recording", recording("REstreamed"))
    expect(afterTurn.body).toEqual(first.body)
    expect(f.runSenseTurn).toHaveBeenCalledTimes(1)
  })

  it("records a buffered reply whose playback file could not be written as failed", async () => {
    const f = await fixture({ transportMode: "record-play" })
    fs.mkdirSync(path.join(f.outputDir, "CAone", "twilio-caone-reunwritable.mp3"), { recursive: true })
    const reply = await f.post("/voice/twilio/recording", recording("REunwritable"))
    expect(String(reply.body)).toContain("I could not process that audio")
    expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REunwritable")).toMatchObject({ outcome: "failed", detail: expect.stringMatching(/^the turn failed: .*EISDIR/) })

    fs.mkdirSync(path.join(f.outputDir, "CAone", "twilio-caone-renothing-nospeech.mp3"), { recursive: true })
    vi.mocked(f.options.transcriber.transcribe).mockResolvedValueOnce(buildVoiceTranscript({ utteranceId: "x", text: "[BLANK_AUDIO]", source: "whisper.cpp" }))
    await f.post("/voice/twilio/recording", recording("REnothing"))
    expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REnothing")).toMatchObject({ outcome: "failed", detail: expect.stringMatching(/EISDIR/) })
  })

  it("records a buffered reply that could not be spoken as failed", async () => {
    const f = await fixture({ transportMode: "record-play" })
    vi.mocked(f.options.tts.synthesize).mockRejectedValueOnce(new Error("tts down"))
    const reply = await f.post("/voice/twilio/recording", recording("REmute"))
    expect(String(reply.body)).toContain("voice output failed")
    expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REmute")).toMatchObject({ outcome: "failed", detail: "the reply could not be spoken: tts down" })
  })

  it("records a streamed recording's turn, and one that could not be downloaded as failed", async () => {
    const f = await fixture({ transportMode: "record-play", playbackMode: "stream" })
    await f.post("/voice/twilio/recording", recording("REstream"))
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REstream")).toMatchObject({ outcome: "answered" }))

    vi.mocked(f.options.downloadRecording!).mockRejectedValueOnce(new Error("twilio 404"))
    await f.post("/voice/twilio/recording", recording("REgone"))
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REgone")).toMatchObject({
      outcome: "failed", detail: "the turn failed: twilio 404",
    }))
  })

  it("records a buffered recording that could not be downloaded as failed, and one with no speech as answered by the prompt", async () => {
    const f = await fixture({ transportMode: "record-play" })
    vi.mocked(f.options.downloadRecording!).mockRejectedValueOnce(new Error("twilio 500"))
    await f.post("/voice/twilio/recording", recording("REfail"))
    expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REfail")).toMatchObject({ outcome: "failed", detail: "the turn failed: twilio 500" })

    vi.mocked(f.options.transcriber.transcribe).mockResolvedValueOnce(buildVoiceTranscript({ utteranceId: "x", text: "[BLANK_AUDIO]", source: "whisper.cpp" }))
    await f.post("/voice/twilio/recording", recording("REquiet"))
    expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-REquiet")).toMatchObject({ outcome: "answered" })
  })
})

describe("Twilio Media Stream utterance outcomes", voiceTestOptions, () => {
  it("records what the caller said as answered once the reply is spoken", async () => {
    const f = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const fake = fakeSocket()
    const session = new TwilioMediaStreamSession(fake.socket, identity(), f.options, new TwilioAudioStreamJobStore())
    session.attach()
    session.handleRawMessage(start("CAone", {}))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
    speak(session)
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-1")).toMatchObject({ outcome: "answered", attempts: 1 }))
    expect(voiceUtterances(f.outputDir).pending()).toEqual([])
  })

  it("records an utterance as failed when the call ends before its turn, or its transcription fails", async () => {
    const f = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const fake = fakeSocket()
    const release = Promise.withResolvers<void>()
    const transcribe = vi.mocked(f.options.transcriber.transcribe)
    transcribe.mockImplementationOnce(async (request) => {
      await release.promise
      return buildVoiceTranscript({ utteranceId: request.utteranceId, text: "hello?", source: "whisper.cpp" })
    })
    const session = new TwilioMediaStreamSession(fake.socket, identity(), f.options, new TwilioAudioStreamJobStore())
    session.attach()
    session.handleRawMessage(start("CAone", {}))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
    speak(session)
    await waitForVoice(() => expect(transcribe).toHaveBeenCalled())
    session.handleRawMessage(JSON.stringify({ event: "stop" }))
    release.resolve()
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-1")).toMatchObject({
      outcome: "failed", detail: "the call ended before this was answered",
    }))

    const second = new TwilioMediaStreamSession(fakeSocket().socket, identity({ callSid: "CAtwo" }), f.options, new TwilioAudioStreamJobStore())
    second.attach()
    second.handleRawMessage(start("CAtwo", {}))
    await waitForVoice(() => expect(f.runSenseTurn.mock.calls.length).toBeGreaterThanOrEqual(2))
    transcribe.mockRejectedValueOnce(new Error("whisper crashed"))
    speak(second)
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAtwo-1")).toMatchObject({
      outcome: "failed", detail: "the turn failed: whisper crashed",
    }))
  })

  it("records an utterance as failed when the caller hung up before its reply played", async () => {
    const f = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const fake = fakeSocket()
    const session = new TwilioMediaStreamSession(fake.socket, identity(), f.options, new TwilioAudioStreamJobStore())
    session.attach()
    session.handleRawMessage(start("CAone", {}))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
    const release = Promise.withResolvers<void>()
    const turn = f.runSenseTurn.getMockImplementation()!
    f.runSenseTurn.mockImplementationOnce(async (request) => {
      await release.promise
      return turn(request)
    })
    const greetingTurns = f.runSenseTurn.mock.calls.length
    speak(session)
    await waitForVoice(() => expect(f.runSenseTurn.mock.calls.length).toBe(greetingTurns + 1))
    session.handleRawMessage(JSON.stringify({ event: "stop" }))
    release.resolve()
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-1")).toMatchObject({
      outcome: "failed", detail: "the call ended before the reply was played",
    }))
  })

  it("records an utterance as failed when the caller talked over it before its reply played, or its turn threw", async () => {
    const f = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const session = new TwilioMediaStreamSession(fakeSocket().socket, identity(), f.options, new TwilioAudioStreamJobStore())
    session.attach()
    session.handleRawMessage(start("CAone", {}))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
    const release = Promise.withResolvers<void>()
    const turn = f.runSenseTurn.getMockImplementation()!
    f.runSenseTurn.mockImplementationOnce(async (request) => {
      await release.promise
      return turn(request)
    })
    const greetingTurns = f.runSenseTurn.mock.calls.length
    speak(session)
    await waitForVoice(() => expect(f.runSenseTurn.mock.calls.length).toBe(greetingTurns + 1))
    for (let i = 0; i < 4; i += 1) session.handleRawMessage(media(0x00))
    release.resolve()
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-1")).toMatchObject({
      outcome: "failed", detail: "the caller spoke again before the reply was played",
    }))

    const before = f.runSenseTurn.mock.calls.length
    const second = new TwilioMediaStreamSession(fakeSocket().socket, identity({ callSid: "CAtwo" }), f.options, new TwilioAudioStreamJobStore())
    second.attach()
    second.handleRawMessage(start("CAtwo", {}))
    await waitForVoice(() => expect(f.runSenseTurn.mock.calls.length).toBe(before + 1))
    f.runSenseTurn.mockRejectedValueOnce(new Error("provider down"))
    speak(second)
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAtwo-1")).toMatchObject({
      outcome: "failed", detail: "the turn failed: provider down",
    }))
  })

  it("records a reply the caller heard part of as answered, even when they talked over the rest or hung up", async () => {
    const f = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const session = new TwilioMediaStreamSession(fakeSocket().socket, identity(), f.options, new TwilioAudioStreamJobStore())
    session.attach()
    session.handleRawMessage(start("CAone", {}))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
    const firstChunk = Promise.withResolvers<void>()
    const release = Promise.withResolvers<void>()
    const synthesize = f.options.tts.synthesize
    vi.mocked(synthesize).mockImplementationOnce(async (request) => {
      request.onAudioChunk?.(Buffer.alloc(160, 0x7f))
      firstChunk.resolve()
      await release.promise
      return { utteranceId: request.utteranceId, audio: Buffer.alloc(160, 0x7f), byteLength: 160, chunkCount: 1, modelId: "m", voiceId: "v", mimeType: "audio/x-mulaw" }
    })
    speak(session)
    await firstChunk.promise
    for (let i = 0; i < 4; i += 1) session.handleRawMessage(media(0x00))
    release.resolve()
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-1")).toMatchObject({ outcome: "answered" }))
  })

  it("records a reply a tool's audio took the place of as failed, naming the tool audio", async () => {
    const f = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const session = new TwilioMediaStreamSession(fakeSocket().socket, identity(), f.options, new TwilioAudioStreamJobStore())
    session.attach()
    session.handleRawMessage(start("CAone", {}))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
    f.runSenseTurn.mockImplementationOnce(async (request: { toolContext?: { voiceCall?: { playAudio?: (r: unknown) => Promise<unknown> } } }) => {
      await request.toolContext!.voiceCall!.playAudio!({ source: "tone", durationMs: 40 })
      return { response: "That was the tone.", ponderDeferred: false }
    })
    speak(session)
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-1")).toMatchObject({
      outcome: "failed", detail: "audio a tool played took its place before the reply was played",
    }))
  })

  it("records a reply that made no audio as failed, saying it could not be sent down the call", async () => {
    const f = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const session = new TwilioMediaStreamSession(fakeSocket().socket, identity(), f.options, new TwilioAudioStreamJobStore())
    session.attach()
    session.handleRawMessage(start("CAone", {}))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
    vi.mocked(f.options.tts.synthesize).mockImplementation(async (request) => ({
      utteranceId: request.utteranceId, audio: Buffer.alloc(0), byteLength: 0, chunkCount: 0, modelId: "m", voiceId: "v", mimeType: "audio/x-mulaw",
    }))
    speak(session)
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-1")).toMatchObject({
      outcome: "failed", detail: "the reply could not be sent down the call",
    }))
  })

  it("records an outbound call's utterance as silent when a voicemail menu answered", async () => {
    const f = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const fake = fakeSocket()
    const session = new TwilioMediaStreamSession(fake.socket, identity({ direction: "outbound" }), f.options, new TwilioAudioStreamJobStore())
    session.attach()
    session.handleRawMessage(start("CAone", {}))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalled())
    vi.mocked(f.options.transcriber.transcribe).mockResolvedValueOnce(buildVoiceTranscript({
      utteranceId: "twilio-CAone-1", text: "If you are satisfied with the message, press 1.", source: "whisper.cpp",
    }))
    speak(session)
    await waitForVoice(() => expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-1")).toMatchObject({
      outcome: "silent", detail: "a voicemail menu answered the call, so it was ended",
    }))
  })

  it("records cascade utterances as silent when async AMD ends the call for a voicemail or fax machine", async () => {
    const machineReason = "a voicemail or fax machine answered the call, so it was ended"

    // Case 1: ended while transcription is in flight, even when socket.close() fires "close" synchronously.
    const f1 = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const closeHandlers: Array<() => void> = []
    const syncCloseSocket: VoiceSessionSocket = {
      send: () => undefined,
      close: () => { for (const cb of closeHandlers) cb() },
      isOpen: () => true,
      on: ((event: string, cb: () => void) => { if (event === "close") closeHandlers.push(cb) }) as VoiceSessionSocket["on"],
    }
    const releaseTranscribe = Promise.withResolvers<void>()
    vi.mocked(f1.options.transcriber.transcribe).mockImplementationOnce(async (request) => {
      await releaseTranscribe.promise
      return buildVoiceTranscript({ utteranceId: request.utteranceId, text: "please leave a message", source: "whisper.cpp" })
    })
    const session1 = new TwilioMediaStreamSession(syncCloseSocket, identity({ callSid: "CAamd1", direction: "outbound" }), f1.options, new TwilioAudioStreamJobStore())
    session1.attach()
    session1.handleRawMessage(start("CAamd1", {}))
    await waitForVoice(() => expect(f1.runSenseTurn).toHaveBeenCalled())
    speak(session1)
    await waitForVoice(() => expect(f1.options.transcriber.transcribe).toHaveBeenCalledOnce())
    session1.end(machineReason)
    releaseTranscribe.resolve()
    await waitForVoice(() => expect(voiceUtterances(f1.outputDir).outcome("twilio-CAamd1-1")).toMatchObject({
      outcome: "silent", detail: machineReason,
    }))

    // Case 2: ended while the turn is running before any audio played, and while more machine speech is mid-frame.
    const f2 = await fixture({ mediaMinSpeechMs: 20, mediaSilenceEndMs: 40 })
    const session2 = new TwilioMediaStreamSession(fakeSocket().socket, identity({ callSid: "CAamd2", direction: "outbound" }), f2.options, new TwilioAudioStreamJobStore())
    session2.attach()
    session2.handleRawMessage(start("CAamd2", {}))
    await waitForVoice(() => expect(f2.runSenseTurn).toHaveBeenCalled())
    const releaseTurn = Promise.withResolvers<void>()
    const realTurn = f2.runSenseTurn.getMockImplementation()!
    f2.runSenseTurn.mockImplementationOnce(async (request) => {
      await releaseTurn.promise
      return realTurn(request)
    })
    const greetingTurns = f2.runSenseTurn.mock.calls.length
    speak(session2)
    await waitForVoice(() => expect(f2.runSenseTurn.mock.calls.length).toBe(greetingTurns + 1))
    // Feed voiced frames without trailing silence so `inSpeech` is true when async AMD ends the call.
    for (let i = 0; i < 4; i += 1) session2.handleRawMessage(media(0x00))
    session2.end(machineReason)
    releaseTurn.resolve()
    await waitForVoice(() => expect(voiceUtterances(f2.outputDir).outcome("twilio-CAamd2-1")).toMatchObject({
      outcome: "silent", detail: machineReason,
    }))
    // The mid-flight voicemail audio did not enqueue a second utterance.
    expect(voiceUtterances(f2.outputDir).get("twilio-CAamd2-2")).toBeNull()
    expect(voiceUtterances(f2.outputDir).outcome("twilio-CAamd2-2")).toBeNull()
  })
})

describe("voice utterances a stopped process left", voiceTestOptions, () => {
  it("records them as failed once the bridge is listening, and its own unanswered ones when it shuts down", async () => {
    const outputDir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-voice-leftover-"))
    const release = Promise.withResolvers<void>()
    try {
      const stopped = spawnSync(process.execPath, ["-e", ""]).pid!
      const payload = { callSid: "CAold", friendId: "ari", sessionKey: "phone", transport: "recording" as const }
      voiceUtterances(outputDir).record("twilio-CAold-REstopped", { ...payload, owner: { pid: stopped, bridge: "gone" } })
      const { options } = await fixture({ transportMode: "record-play" })
      const server = await startTwilioPhoneBridgeServer({ ...options, outputDir })
      expect(voiceUtterances(outputDir).outcome("twilio-CAold-REstopped")).toMatchObject({
        outcome: "failed", detail: "the voice sense restarted before this was answered; live audio is not replayed",
      })
      const turn = vi.mocked(options.runSenseTurn!).getMockImplementation()!
      vi.mocked(options.runSenseTurn!).mockImplementationOnce(async (request) => {
        await release.promise
        return turn(request)
      })
      void signedPost(server.bridge, "/voice/twilio/recording", recording("REheld"))
      await waitForVoice(() => expect(voiceUtterances(outputDir).get("twilio-CAone-REheld")).not.toBeNull())
      await closeTwilioPhoneBridgeServer(server)
      expect(voiceUtterances(outputDir).outcome("twilio-CAone-REheld")).toMatchObject({
        outcome: "failed", detail: "the voice sense shut down before this was answered; live audio is not replayed",
      })
    } finally {
      release.resolve()
      await new Promise((resolve) => setTimeout(resolve, 50))
      fs.rmSync(outputDir, { recursive: true, force: true })
    }
  })

  it("leaves a running bridge's call alone when a second bridge starts and stops with the same folder on another port", async () => {
    const f = await fixture({ transportMode: "record-play" })
    const release = Promise.withResolvers<void>()
    const turn = f.runSenseTurn.getMockImplementation()!
    f.runSenseTurn.mockImplementationOnce(async (request) => {
      await release.promise
      return turn(request)
    })
    const call = f.post("/voice/twilio/recording", recording("RElive"))
    await waitForVoice(() => expect(f.runSenseTurn).toHaveBeenCalledTimes(1))
    const second = await startTwilioPhoneBridgeServer({ ...f.options, port: 0, host: "127.0.0.1" })
    expect(voiceUtterances(f.outputDir).get("twilio-CAone-RElive")).not.toBeNull()
    await closeTwilioPhoneBridgeServer(second)
    expect(voiceUtterances(f.outputDir).get("twilio-CAone-RElive")).not.toBeNull()
    release.resolve()
    await call
    expect(voiceUtterances(f.outputDir).outcome("twilio-CAone-RElive")).toMatchObject({ outcome: "answered" })
  })

  it("leaves another process's utterances alone when this bridge cannot take the port", async () => {
    const f = await fixture()
    const live = recordVoiceUtterance(f.outputDir, "twilio-CAlive-RElive", { callSid: "CAlive", friendId: "ari", sessionKey: "phone", transport: "recording" })
    const port = Number(new URL(f.server.localUrl).port)
    await expect(startTwilioPhoneBridgeServer({ ...f.options, port, host: "127.0.0.1" })).rejects.toThrow(/EADDRINUSE/)
    expect(live).not.toBeNull()
    expect(voiceUtterances(f.outputDir).get("twilio-CAlive-RElive")).toMatchObject({ attempts: 0 })
  })
})
