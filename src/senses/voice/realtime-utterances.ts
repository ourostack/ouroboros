import { emitNervesEvent } from "../../nerves/runtime"
import { turnSpoke, turnSpokeForTool } from "../turn-attempts"
import { recordVoiceUtterance, type VoiceUtteranceTurn } from "./utterances"

/**
 * The OpenAI Realtime, SIP, and local audio engines' side of the voice utterance rule. OpenAI hears the caller or room
 * and speaks the reply itself, so there is no turn to wrap: the session's events say what happened instead. Each final
 * transcript is recorded before a reply is asked for. The next reply asked for it answers everything heard since the
 * last one, once some of its audio played. A reply that made no audio because it only called a tool hands its
 * utterances on to the next reply. In a local audio room, a completed reply with no audio and no tool call is
 * intentional room silence and settles as silent, while a failed, cancelled, or incomplete reply settles as failed.
 * Live audio is never replayed, so whatever is still waiting when the session ends is recorded as failed, or as silent
 * when the session chose to end without answering it.
 */
export interface RealtimeReplyDoneOptions {
  madeAudio?: boolean
  calledTool?: boolean
  status?: string
}

export interface RealtimeUtteranceLedger {
  /** The caller or room finished saying something. Recorded before a reply is asked for. */
  heard(itemId: string): void
  /**
   * A reply started. `answers` is false for one the session asked for itself, such as the greeting, opening
   * disclosure, or a holding phrase while a tool runs: those answer nobody.
   */
  replyStarted(responseId: string, answers: boolean): void
  /**
   * The reply's audio is about to reach the listener: noted once on what it answers, before it goes. Returns a promise
   * while that note is writing to disk, or undefined once it has landed or when the reply answers nobody.
   */
  speaking(responseId: string): Promise<void> | undefined
  /** Some of the reply's audio played to the listener, so what it answers is answered. */
  played(responseId: string): void
  /**
   * The reply finished. One that made no audio hands its utterances on to the next reply on phone calls or after a
   * tool call; in a local audio room, a completed no-audio, no-tool reply settles as silent and a non-completed one
   * settles as failed.
   */
  replyDone(responseId: string, options?: boolean | RealtimeReplyDoneOptions): void
  /** A tool is about to run. One that may message a person is noted on every utterance still waiting, before it runs. */
  toolSending(name: string, args: Record<string, unknown>): Promise<void>
  /**
   * Audio sent for a reply was cleared before it played; `reason` says what took its place. The reply may still
   * stream more audio afterwards, which can play, so it fails only once it finished with nothing left to play.
   */
  cutOff(reason: string): void
  /**
   * The session asked to hang up or leave cleanly. What was heard so far that no reply has spoken to gets no answer by
   * choice, so it is recorded as silent when the session ends; what was spoken to or heard after this is not.
   */
  hangingUp(reason?: string): void
  /**
   * The session ended. What is still waiting is recorded as failed, or as silent with `silent` as the reason when the
   * call ended because nobody was there to answer, such as a voicemail or fax machine.
   */
  ended(silent?: string): void
}

export interface RealtimeUtteranceCall {
  outputDir: string
  /** The bridge whose call this is, which its records carry. */
  bridge?: string
  engine: "openai-realtime" | "openai-sip" | "local-audio"
  callSid: string
  friendId: string
  sessionKey: string
}

interface Reply {
  utterances: VoiceUtteranceTurn[]
  /** Its speech was noted on what it answers (or its note is writing now). */
  spoke: boolean
  /** Resolves once its speech note has landed on disk for every utterance it answers. */
  speakingNote?: Promise<void>
  /** Some of its audio was sent and has neither played nor been cleared. */
  unheard: boolean
  /** OpenAI finished it. */
  done: boolean
  /** What cleared its audio before any played, until more of its audio is sent. */
  cut: string | null
}

function segment(input: string): string {
  return input.trim().replace(/[^A-Za-z0-9._-]+/g, "-").replace(/^-+|-+$/g, "")
}

/** Tool arguments as text: only text values can name who a send goes to or what it says. */
function textArgs(args: Record<string, unknown>): Record<string, string> {
  return Object.fromEntries(Object.entries(args).filter((entry): entry is [string, string] => typeof entry[1] === "string"))
}

function nonCompletedReplyReason(status: string): string {
  if (status === "failed") return "the Realtime response failed before audio played"
  if (status === "cancelled") return "the Realtime response was cancelled before audio played"
  return `the Realtime response ended ${status} before audio played`
}

export function realtimeUtteranceLedger(call: RealtimeUtteranceCall): RealtimeUtteranceLedger {
  const local = call.engine === "local-audio"
  const prefix = call.engine === "openai-sip" ? "sip" : local ? "local-audio" : "realtime"
  const sessionLabel = local ? "the local audio session" : "the call"
  let heardCount = 0
  let waiting: VoiceUtteranceTurn[] = []
  const replies = new Map<string, Reply>()
  /** What was heard before the session asked to end and no reply spoke to, with the silent reason to record. */
  const unansweredByChoice = new Map<VoiceUtteranceTurn, string>()
  const settleAll = (utterances: VoiceUtteranceTurn[], ...outcome: Parameters<VoiceUtteranceTurn["settle"]>): void => {
    for (const utterance of utterances) utterance.settle(...outcome)
  }

  return {
    heard(itemId) {
      heardCount += 1
      const fallback = local ? `room-${heardCount}` : `caller-${heardCount}`
      const id = `${prefix}-${segment(call.callSid)}-${segment(itemId) || fallback}`
      const record = recordVoiceUtterance(call.outputDir, id, {
        callSid: call.callSid, friendId: call.friendId, sessionKey: call.sessionKey, transport: call.engine,
      }, call.bridge)
      if (!record) return
      record.beginAttempt()
      waiting.push(record)
    },
    replyStarted(responseId, answers) {
      if (!answers || !responseId || waiting.length === 0) return
      replies.set(responseId, { utterances: waiting, spoke: false, unheard: false, done: false, cut: null })
      waiting = []
    },
    speaking(responseId) {
      const reply = replies.get(responseId)
      if (!reply) return undefined
      reply.unheard = true
      if (reply.spoke) return reply.speakingNote
      reply.spoke = true
      const spoke = turnSpoke("speech:audio", null)
      const note = Promise.all(reply.utterances.map((utterance) => utterance.noteSpoke(spoke))).then(() => {
        reply.speakingNote = undefined
      })
      reply.speakingNote = note
      return note
    },
    played(responseId) {
      const reply = replies.get(responseId)
      if (!reply) return
      replies.delete(responseId)
      settleAll(reply.utterances, "answered")
    },
    replyDone(responseId, options = false) {
      const reply = replies.get(responseId)
      if (!reply) return
      const { madeAudio = false, calledTool = false, status } = typeof options === "boolean" ? { madeAudio: options } : options
      // Audio still on its way to the listener may yet play.
      if (reply.unheard || (madeAudio && !reply.cut)) {
        reply.done = true
        return
      }
      replies.delete(responseId)
      if (reply.cut) {
        settleAll(reply.utterances, "failed", reply.cut)
        return
      }
      if (local && !calledTool) {
        if (status && status !== "completed") {
          settleAll(reply.utterances, "failed", nonCompletedReplyReason(status))
        } else {
          settleAll(reply.utterances, "silent", "stayed silent in the local audio room")
        }
        return
      }
      waiting = [...reply.utterances, ...waiting]
    },
    async toolSending(name, args) {
      const spoke = turnSpokeForTool(name, textArgs(args))
      if (!spoke) return
      const writes: Array<Promise<void>> = []
      for (const reply of replies.values()) for (const utterance of reply.utterances) writes.push(utterance.noteSpoke(spoke))
      for (const utterance of waiting) writes.push(utterance.noteSpoke(spoke))
      await Promise.all(writes)
    },
    hangingUp(reason) {
      const detail = reason || `${sessionLabel} was ended without a spoken reply`
      for (const reply of replies.values()) if (!reply.spoke) for (const utterance of reply.utterances) unansweredByChoice.set(utterance, detail)
      for (const utterance of waiting) unansweredByChoice.set(utterance, detail)
    },
    cutOff(reason) {
      for (const [responseId, reply] of replies) {
        if (!reply.unheard) continue
        reply.unheard = false
        reply.cut = reason
        if (!reply.done) continue
        replies.delete(responseId)
        settleAll(reply.utterances, "failed", reason)
      }
    },
    ended(silent) {
      const counts = { failed: 0, silent: 0 }
      const settle = (utterances: VoiceUtteranceTurn[], spoke: boolean, failure: string): void => {
        for (const utterance of utterances) {
          const chosen = !spoke ? unansweredByChoice.get(utterance) : undefined
          if (silent || chosen) {
            utterance.settle("silent", silent ?? chosen)
            counts.silent += 1
          } else {
            utterance.settle("failed", failure)
            counts.failed += 1
          }
        }
      }
      for (const reply of replies.values()) {
        settle(reply.utterances, reply.spoke, reply.cut && !reply.unheard ? reply.cut : `${sessionLabel} ended before the reply was played`)
      }
      replies.clear()
      settle(waiting, false, `${sessionLabel} ended before this was answered`)
      waiting = []
      if (counts.failed + counts.silent === 0) return
      emitNervesEvent({
        level: counts.failed > 0 ? "warn" : "info",
        component: "senses",
        event: "senses.voice_realtime_utterances_unanswered",
        message: local
          ? "a local audio session ended with utterances that no reply played to"
          : "a phone call ended with things the caller said that no reply played to",
        meta: { engine: call.engine, callSid: segment(call.callSid), ...counts },
      })
    },
  }
}

/** Whether a response content part is audio, as in `response.content_part.added` or a finished response's output. */
export function isAudioPart(part: unknown): boolean {
  const type = part && typeof part === "object" ? (part as { type?: unknown }).type : undefined
  return type === "output_audio" || type === "audio"
}

function responseObject(event: Record<string, unknown>): Record<string, unknown> | null {
  const response = event.response
  return response && typeof response === "object" && !Array.isArray(response) ? response as Record<string, unknown> : null
}

/** Whether a finished response's output held audio, from its `response.done` event. */
export function responseMadeAudio(event: Record<string, unknown>): boolean {
  const output = responseObject(event)?.output
  if (!Array.isArray(output)) return false
  return output.some((item) => {
    const content = item && typeof item === "object" ? (item as { content?: unknown }).content : undefined
    return Array.isArray(content) && content.some(isAudioPart)
  })
}

/** Whether a finished response's output held a tool call, from its `response.done` event. */
export function responseMadeToolCall(event: Record<string, unknown>): boolean {
  const output = responseObject(event)?.output
  if (!Array.isArray(output)) return false
  return output.some((item) => item && typeof item === "object" && (item as { type?: unknown }).type === "function_call")
}

/** A finished response's status from its `response.done` event, when present. */
export function responseStatus(event: Record<string, unknown>): string | undefined {
  const status = responseObject(event)?.status
  return typeof status === "string" && status.trim() ? status.trim() : undefined
}
