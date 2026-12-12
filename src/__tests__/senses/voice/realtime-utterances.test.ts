import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"
import * as nerves from "../../../nerves/runtime"
import { isAudioPart, realtimeUtteranceLedger, responseMadeAudio, responseMadeToolCall, responseStatus } from "../../../senses/voice/realtime-utterances"
import { voiceUtterances } from "../../../senses/voice/utterances"

const dirs: string[] = []
afterEach(() => {
  vi.restoreAllMocks()
  for (const dir of dirs.splice(0)) fs.rmSync(dir, { recursive: true, force: true })
})

function ledger(engine: "openai-realtime" | "openai-sip" | "local-audio" = "openai-realtime") {
  const outputDir = fs.mkdtempSync(path.join(os.tmpdir(), "voice-realtime-utterances-"))
  dirs.push(outputDir)
  const calls = realtimeUtteranceLedger({ outputDir, engine, callSid: "CA/one", friendId: "ari", sessionKey: "twilio-phone-ari" })
  const journal = voiceUtterances(outputDir)
  return { calls, journal, outcome: (id: string) => journal.outcome(id), pending: (id: string) => journal.get(id) }
}

/** What each call that ended with something unanswered reported. */
function unanswered() {
  return vi.mocked(nerves.emitNervesEvent).mock.calls.map(([event]) => event)
    .filter((event) => event.event === "senses.voice_realtime_utterances_unanswered")
    .map((event) => event.meta)
}

describe("realtime utterance ledger", () => {
  it("records what the caller said before a reply is asked for, and answers it once the reply's audio played", async () => {
    const { calls, outcome, pending } = ledger()
    calls.heard("item-1")
    expect(pending("realtime-CA-one-item-1")).toMatchObject({
      attempts: 1, spoke: false, payload: { callSid: "CA/one", friendId: "ari", sessionKey: "twilio-phone-ari", transport: "openai-realtime" },
    })
    calls.replyStarted("resp-1", true)
    const first = calls.speaking("resp-1")
    const second = calls.speaking("resp-1")
    expect(first).toBeInstanceOf(Promise)
    expect(second).toBe(first)
    await first
    expect(calls.speaking("resp-1")).toBeUndefined()
    expect(pending("realtime-CA-one-item-1")).toMatchObject({ spoke: true, spokeRecords: [expect.objectContaining({ kind: "speech:audio" })] })
    calls.played("resp-1")
    calls.played("resp-1")
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "answered", attempts: 1 })
  })

  it("names SIP utterances apart, and numbers one with no item id", () => {
    const { calls, pending } = ledger("openai-sip")
    calls.heard("")
    calls.heard("")
    expect(pending("sip-CA-one-caller-1")).toMatchObject({ payload: { transport: "openai-sip" } })
    expect(pending("sip-CA-one-caller-2")).not.toBeNull()
  })

  it("lets one reply answer everything the caller said since the last one, and not a reply the call asked for itself", async () => {
    const { calls, outcome } = ledger()
    calls.heard("item-1")
    calls.replyStarted("greeting", false)
    await calls.speaking("greeting")
    calls.played("greeting")
    expect(outcome("realtime-CA-one-item-1")).toBeNull()
    calls.heard("item-2")
    calls.replyStarted("", true)
    calls.replyStarted("resp-1", true)
    calls.replyStarted("resp-2", true)
    await calls.speaking("resp-1")
    calls.played("resp-1")
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "answered" })
    expect(outcome("realtime-CA-one-item-2")).toMatchObject({ outcome: "answered" })
  })

  it("gives a reply's utterances back to the next reply when it made no audio, such as one that only called a tool", async () => {
    const { calls, outcome } = ledger()
    calls.heard("item-1")
    calls.replyStarted("tool-call", true)
    calls.replyDone("tool-call")
    calls.replyDone("unknown")
    calls.replyStarted("follow-up", true)
    await calls.speaking("follow-up")
    calls.replyDone("follow-up")
    expect(outcome("realtime-CA-one-item-1")).toBeNull()
    calls.played("follow-up")
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "answered" })
  })

  it("takes the engine's word on whether a finished reply made audio", () => {
    const { calls, outcome } = ledger("openai-sip")
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    calls.replyDone("resp-1", false)
    calls.replyStarted("resp-2", true)
    calls.replyDone("resp-2", true)
    calls.replyStarted("resp-3", true)
    calls.played("resp-2")
    expect(outcome("sip-CA-one-item-1")).toMatchObject({ outcome: "answered" })
  })

  it("records a reply whose sent audio was cleared before any played as failed once it finished with nothing more to play", async () => {
    const { calls, outcome } = ledger()
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    calls.heard("item-2")
    calls.replyStarted("resp-2", true)
    calls.cutOff("the caller spoke again before the reply was played")
    await calls.speaking("resp-1")
    calls.cutOff("the caller spoke again before the reply was played")
    expect(outcome("realtime-CA-one-item-1")).toBeNull()
    calls.replyDone("resp-1")
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "failed", detail: "the caller spoke again before the reply was played" })
    expect(outcome("realtime-CA-one-item-2")).toBeNull()
    await calls.speaking("resp-2")
    calls.played("resp-2")
    expect(outcome("realtime-CA-one-item-2")).toMatchObject({ outcome: "answered" })
  })

  it("records a finished reply as failed as soon as its last audio is cleared", async () => {
    const { calls, outcome } = ledger()
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    await calls.speaking("resp-1")
    calls.replyDone("resp-1")
    expect(outcome("realtime-CA-one-item-1")).toBeNull()
    calls.cutOff("audio a tool played took its place before the reply was played")
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "failed", detail: "audio a tool played took its place before the reply was played" })
  })

  it("answers a reply whose later audio played after its first was cleared", async () => {
    const { calls, outcome, pending } = ledger()
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    await calls.speaking("resp-1")
    calls.cutOff("the caller spoke again before the reply was played")
    await calls.speaking("resp-1")
    calls.replyDone("resp-1")
    expect(pending("realtime-CA-one-item-1")?.spokeRecords).toHaveLength(1)
    calls.played("resp-1")
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "answered", attempts: 1 })
  })

  it("says what cleared a reply when the call ends before more of it was sent", async () => {
    const { calls, outcome } = ledger()
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    await calls.speaking("resp-1")
    calls.cutOff("the caller spoke again before the reply was played")
    calls.heard("item-2")
    calls.replyStarted("resp-2", true)
    await calls.speaking("resp-2")
    calls.cutOff("the caller spoke again before the reply was played")
    await calls.speaking("resp-2")
    calls.ended()
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "failed", detail: "the caller spoke again before the reply was played" })
    expect(outcome("realtime-CA-one-item-2")).toMatchObject({ outcome: "failed", detail: "the call ended before the reply was played" })
  })

  it("notes a tool that may message a person on every utterance still waiting, before it runs", async () => {
    const { calls, pending } = ledger()
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    calls.heard("item-2")
    await calls.toolSending("web_search", { query: "weather" })
    await calls.toolSending("send_message", { friendId: "self", content: "later" })
    expect(pending("realtime-CA-one-item-1")).toMatchObject({ spoke: false })
    await calls.toolSending("send_message", { friendId: "ari", content: "on my way", urgent: true })
    expect(pending("realtime-CA-one-item-1")).toMatchObject({ spokeRecords: [expect.objectContaining({ kind: "tool:send_message", textLength: 9 })] })
    expect(pending("realtime-CA-one-item-2")).toMatchObject({ spokeRecords: [expect.objectContaining({ kind: "tool:send_message" })] })
  })

  it("records everything still waiting as failed when the call ends, or silent when a voicemail menu answered", async () => {
    const { calls, outcome } = ledger()
    vi.spyOn(nerves, "emitNervesEvent")
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    calls.heard("item-2")
    calls.ended()
    expect(unanswered()).toEqual([{ engine: "openai-realtime", callSid: "CA-one", failed: 2, silent: 0 }])
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "failed", detail: "the call ended before the reply was played" })
    expect(outcome("realtime-CA-one-item-2")).toMatchObject({ outcome: "failed", detail: "the call ended before this was answered" })

    const voicemail = ledger("openai-sip")
    voicemail.calls.heard("item-1")
    voicemail.calls.replyStarted("resp-1", true)
    voicemail.calls.heard("item-2")
    voicemail.calls.ended("a voicemail menu answered the call, so it was ended")
    expect(unanswered().at(-1)).toEqual({ engine: "openai-sip", callSid: "CA-one", failed: 0, silent: 2 })
    // A call that answered everything has nothing to report.
    const answered = ledger()
    answered.calls.heard("item-1")
    answered.calls.replyStarted("resp-1", true)
    await answered.calls.speaking("resp-1")
    answered.calls.played("resp-1")
    answered.calls.ended()
    expect(unanswered()).toHaveLength(2)
    expect(voicemail.outcome("sip-CA-one-item-1")).toMatchObject({ outcome: "silent", detail: "a voicemail menu answered the call, so it was ended" })
    expect(voicemail.outcome("sip-CA-one-item-2")).toMatchObject({ outcome: "silent" })
  })

  it("records what the call chose to end without speaking to as silent, and anything it spoke to or heard later as failed", async () => {
    const { calls, outcome } = ledger()
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    calls.replyDone("resp-1")
    calls.heard("item-2")
    calls.replyStarted("resp-2", true)
    calls.heard("item-3")
    calls.replyStarted("resp-3", true)
    await calls.speaking("resp-3")
    calls.hangingUp()
    calls.heard("item-4")
    calls.ended()
    const ended = { outcome: "silent", detail: "the call was ended without a spoken reply" }
    expect(outcome("realtime-CA-one-item-1")).toMatchObject(ended)
    expect(outcome("realtime-CA-one-item-2")).toMatchObject(ended)
    expect(outcome("realtime-CA-one-item-3")).toMatchObject({ outcome: "failed", detail: "the call ended before the reply was played" })
    expect(outcome("realtime-CA-one-item-4")).toMatchObject({ outcome: "failed", detail: "the call ended before this was answered" })
  })

  it("skips an utterance that already has an outcome", () => {
    const { calls, outcome } = ledger()
    calls.heard("item-1")
    calls.ended()
    calls.heard("item-1")
    calls.replyStarted("resp-1", true)
    calls.speaking("resp-1")
    calls.played("resp-1")
    expect(outcome("realtime-CA-one-item-1")).toMatchObject({ outcome: "failed" })
  })

  it("records local audio utterances with local-audio transport, room silence as silent, and non-completed replies as failed", async () => {
    const { calls, outcome, pending } = ledger("local-audio")
    calls.heard("")
    expect(pending("local-audio-CA-one-room-1")).toMatchObject({
      attempts: 1, spoke: false, payload: { callSid: "CA/one", friendId: "ari", sessionKey: "twilio-phone-ari", transport: "local-audio" },
    })
    // A completed reply with no audio and no tool call is intentional room silence and does not carry over.
    calls.replyStarted("resp-silent", true)
    calls.replyDone("resp-silent", { calledTool: false, status: "completed" })
    expect(outcome("local-audio-CA-one-room-1")).toMatchObject({ outcome: "silent", detail: "stayed silent in the local audio room" })

    // A tool-calling reply hands its utterance on to the follow-up reply, which answers once played.
    calls.heard("item-tool")
    calls.replyStarted("resp-tool", true)
    calls.replyDone("resp-tool", { calledTool: true, status: "completed" })
    expect(outcome("local-audio-CA-one-item-tool")).toBeNull()
    calls.replyStarted("resp-followup", true)
    await calls.speaking("resp-followup")
    calls.replyDone("resp-followup", { calledTool: false, status: "completed" })
    expect(outcome("local-audio-CA-one-item-tool")).toBeNull()
    calls.played("resp-followup")
    expect(outcome("local-audio-CA-one-item-tool")).toMatchObject({ outcome: "answered", attempts: 1 })

    // Non-completed no-audio replies fail honestly instead of being treated as intentional silence.
    calls.heard("item-failed")
    calls.replyStarted("resp-failed", true)
    calls.replyDone("resp-failed", { calledTool: false, status: "failed" })
    expect(outcome("local-audio-CA-one-item-failed")).toMatchObject({
      outcome: "failed", detail: "the Realtime response failed before audio played",
    })

    calls.heard("item-cancelled")
    calls.replyStarted("resp-cancelled", true)
    calls.replyDone("resp-cancelled", { calledTool: false, status: "cancelled" })
    expect(outcome("local-audio-CA-one-item-cancelled")).toMatchObject({
      outcome: "failed", detail: "the Realtime response was cancelled before audio played",
    })

    calls.heard("item-incomplete")
    calls.replyStarted("resp-incomplete", true)
    calls.replyDone("resp-incomplete", { calledTool: false, status: "incomplete" })
    expect(outcome("local-audio-CA-one-item-incomplete")).toMatchObject({
      outcome: "failed", detail: "the Realtime response ended incomplete before audio played",
    })
  })

  it("distinguishes quiet local-audio leave and disconnect, and emits local-audio unanswered events", async () => {
    vi.spyOn(nerves, "emitNervesEvent")
    const split = ledger("local-audio")
    split.calls.heard("item-1")
    split.calls.replyStarted("resp-1", true)
    await split.calls.speaking("resp-1")
    split.calls.heard("item-2")
    split.calls.hangingUp("the local audio session left without a spoken reply")
    split.calls.ended()
    expect(split.outcome("local-audio-CA-one-item-1")).toMatchObject({
      outcome: "failed", detail: "the local audio session ended before the reply was played",
    })
    expect(split.outcome("local-audio-CA-one-item-2")).toMatchObject({
      outcome: "silent", detail: "the local audio session left without a spoken reply",
    })
    expect(unanswered().at(-1)).toEqual({ engine: "local-audio", callSid: "CA-one", failed: 1, silent: 1 })

    const defaultHangup = ledger("local-audio")
    defaultHangup.calls.heard("item-1")
    defaultHangup.calls.hangingUp()
    defaultHangup.calls.heard("item-2")
    defaultHangup.calls.ended()
    expect(defaultHangup.outcome("local-audio-CA-one-item-1")).toMatchObject({
      outcome: "silent", detail: "the local audio session was ended without a spoken reply",
    })
    expect(defaultHangup.outcome("local-audio-CA-one-item-2")).toMatchObject({
      outcome: "failed", detail: "the local audio session ended before this was answered",
    })
  })
})

describe("responseMadeAudio, responseMadeToolCall, and responseStatus", () => {
  it("finds audio, tool calls, and status in a finished response's output", () => {
    expect(responseMadeAudio({ response: { output: [{ type: "message", content: [{ type: "output_audio" }] }] } })).toBe(true)
    expect(responseMadeAudio({ response: { output: [{ type: "message", content: [{ type: "audio" }] }] } })).toBe(true)
    expect(responseMadeAudio({ response: { output: [{ type: "function_call" }, { type: "message", content: [{ type: "output_text" }] }] } })).toBe(false)
    expect(responseMadeAudio({ response: { output: [null, "x", { content: "x" }, { content: [null] }] } })).toBe(false)
    expect(responseMadeAudio({ response: { output: "x" } })).toBe(false)
    expect(responseMadeAudio({ response: [] })).toBe(false)
    expect(responseMadeAudio({})).toBe(false)
    expect(isAudioPart({ type: "output_audio" })).toBe(true)
    expect(isAudioPart({ type: "output_text" })).toBe(false)
    expect(isAudioPart(undefined)).toBe(false)

    expect(responseMadeToolCall({ response: { output: [{ type: "function_call" }] } })).toBe(true)
    expect(responseMadeToolCall({ response: { output: [null, "x", { type: "message" }] } })).toBe(false)
    expect(responseMadeToolCall({ response: { output: "x" } })).toBe(false)
    expect(responseMadeToolCall({})).toBe(false)

    expect(responseStatus({ response: { status: "completed" } })).toBe("completed")
    expect(responseStatus({ response: { status: "  failed  " } })).toBe("failed")
    expect(responseStatus({ response: { status: "   " } })).toBeUndefined()
    expect(responseStatus({ response: { status: 42 } })).toBeUndefined()
    expect(responseStatus({})).toBeUndefined()
  })
})
