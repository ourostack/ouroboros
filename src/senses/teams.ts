import * as fs from "fs"
import OpenAI from "openai"
import { App } from "@microsoft/teams.apps"
import type { ChannelID, Client as TeamsApiClient, Entity, IMessageActivity } from "@microsoft/teams.api"
import { DevtoolsPlugin } from "@microsoft/teams.dev"
import { runAgent, ChannelCallbacks, RunAgentOptions, createSummarize, repairOrphanedToolCalls } from "../heart/core"
import type { ToolContext } from "../repertoire/tools"
import { getToolsForChannel } from "../repertoire/tools"
import { getChannelCapabilities, FileFriendStore, TRUSTED_LEVELS, type FriendRecord, FriendResolver, accumulateFriendTokens } from "@ouro.bot/friends"
import type { FriendStore } from "@ouro.bot/friends"
import { getOAuthConfig, resolveOAuthForTenant, getTeamsSecondaryConfig } from "../heart/config"
import { buildSystem, flattenSystemPrompt } from "../mind/prompt"
import { pickPhrase, getPhrases } from "../mind/phrases"
import { formatKick, formatError } from "../mind/format"
import { sessionPath, getTeamsConfig, getTeamsChannelConfig } from "../heart/config"
import { loadSession, deleteSession, postTurnTrim, deferPostTurnPersist } from "../mind/context"
import { statusAnswer } from "./app-sessions/digest"
import { applyPauseCommand, evaluateOutboundNotice, parsePauseCommand } from "./notice-guard"
import { createCommandRegistry, registerDefaultCommands, parseSlashCommand } from "./commands"
import { createTraceId } from "../nerves"
import { emitNervesEvent } from "../nerves/runtime"
import { renderChatInteraction, resolveChatMessageRef, type ChatMessageRef } from "../heart/chat-interaction"
import { recordSentMessage, sentMessageLookup } from "../heart/sent-message-ledger"
import { getProactiveInternalContentBlockReason, emitProactiveInternalContentBlocked, isHeldForReturnReason, isReturnToSenderReason, returnHeldProactiveMessage } from "./proactive-content-guard"
import { createTurnCoordinator, type SteeringFollowUp } from "../heart/turn-coordinator"
import { getAgentRoot, getAgentName } from "../heart/identity"
import { teamsInboundText, type TeamsActivityAttachment } from "./teams-attachments"
import { openTeamsInboundJournal, teamsReplayDecision, teamsTurnInbound, type TeamsInboundPayload, type TeamsTurnInbound } from "./teams-inbound"
import type { InboundJournal } from "./inbound-journal"
import { turnSpoke } from "./turn-attempts"
import { getSharedMcpManager } from "../repertoire/mcp-manager"
import { buildProgressStory, renderProgressStory } from "../heart/progress-story"
import { createToolActivityCallbacks } from "../heart/tool-activity-callbacks"
import { getDebugMode } from "./commands"
import * as http from "http"
import * as path from "path"
import { createHash, randomUUID } from "node:crypto"
import { drainOutboundRecords, OUTBOUND_ORIGIN_LABELS, recordOutboundInSession } from "../mind/outbound-record"
import type { OutboundOrigin } from "../heart/session-events"
import { enforceTrustGate } from "./trust-gate"
import { handleInboundTurn, type FailoverState } from "./pipeline"
import { stampReplyingToText, type ReplyingToAuthor } from "../heart/orientation-frame"
import { admitSessionActivity, SessionTransactionError, SessionTurnBusyError, withSessionTurnLease, type SessionTurnLease } from "../mind/session-transaction"

const teamsFailoverStates = new Map<string, FailoverState>()
import { claimHeldNotices, drainDeferredReturns, drainPending, getPendingDir, holdNoticeForReturn } from "../mind/pending"
import { classifySteeringFollowUpEffect, type SteeringFollowUpEffect } from "./continuity"
import { createTeamsImageSender, teamsImageFileSender, type TeamsImageAttachment } from "./teams-image"
import { repeatEvery } from "./repeat-while"
import { FeedbackReplyRefusal, resolveFeedbackReply } from "./shepherd/feedback-reply"

// Stream interface matching IStreamer from @microsoft/teams.apps
// emit() accepts string or object with text+entities+channelData (matches SDK's
// IStreamer.emit(activity: Partial<IMessageActivity | ITypingActivity> | string))
interface TeamsStream {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  emit(activity: string | Record<string, any>): void
  update(text: string): void
  close(): void
  /** True when `update()` sends a stateless typing activity (e.g. `{ type: "typing" }`), not an HttpStream informative bubble. */
  advisoryTyping?: boolean
}

// AIGeneratedContent entity and feedbackLoopEnabled channelData for all outbound
// Teams messages. Required by Teams AI UX best practices.
export function aiLabelEntities(): Array<{ type: string; "@type": string; "@context": string; additionalType: string[] }> {
  return [{
    type: "https://schema.org/Message",
    "@type": "Message",
    "@context": "https://schema.org",
    additionalType: ["AIGeneratedContent"],
  }]
}

// Strip @mention markup from incoming messages.
// Removes <at>...</at> tags and trims extra whitespace.
// Fallback safety net -- the SDK's activity.mentions.stripText should handle
// this automatically, but this utility is exported for testability.
export function stripMentions(text: string): string {
  if (!text) return ""
  return text.replace(/<at>[^<]*<\/at>/g, "").trim()
}

// Recovery chunk size for error-recovery splitting. When a full-text send fails
// (e.g. 413 from Teams), we split into chunks of this size and retry.
// Not used preemptively — the harness tries to send the full message first.
const RECOVERY_CHUNK_SIZE = 4000

// Default interval (ms) for the periodic flush timer in chunked streaming mode.
// Text is accumulated in textBuffer and flushed via safeEmit/safeSend at this
// interval. This replaces per-token streaming, which caused compounding latency:
//
// - Teams throttles streaming updates to 1 req/sec with exponential backoff
//   https://learn.microsoft.com/en-us/microsoftteams/platform/bots/streaming-ux
// - SDK debounces at 500ms internally and re-sends ALL cumulative text each chunk
// - Per-token streaming generates 100+ HTTP POSTs per response, each throttled
// - Copilot enforces a 15s timeout for the initial stream.emit()
//   https://learn.microsoft.com/en-us/answers/questions/2288017/m365-custom-engine-agents-timeout-message-after-15
//
// At 1000ms (1 req/sec), we stay at the Teams throttle floor while keeping the
// stream alive well within the 15s Copilot timeout. Tune up if 429s observed.
export const DEFAULT_FLUSH_INTERVAL_MS = 1_000
// Teams shows a typing indicator for only a few seconds. While a tool runs nothing else refreshes it, so a long
// shell or session call looked like silence; this repeats the current status until the tool ends.
export const TYPING_KEEPALIVE_MS = 3_000

// Split text into chunks that fit within maxLen, breaking at paragraph
// boundaries (\n\n), then line boundaries (\n), then word boundaries.
// Never loses content — all text is preserved across chunks.
export function splitMessage(text: string, maxLen: number): string[] {
  if (text.length <= maxLen) return [text]
  const chunks: string[] = []
  let remaining = text
  while (remaining.length > 0) {
    if (remaining.length <= maxLen) {
      chunks.push(remaining)
      break
    }
    // Find best split point: paragraph > line > word > hard cut
    const slice = remaining.slice(0, maxLen)
    let splitAt = slice.lastIndexOf("\n\n")
    if (splitAt <= 0) splitAt = slice.lastIndexOf("\n")
    if (splitAt <= 0) splitAt = slice.lastIndexOf(" ")
    if (splitAt <= 0) splitAt = maxLen // hard cut as last resort
    chunks.push(remaining.slice(0, splitAt))
    remaining = remaining.slice(splitAt).replace(/^[\n ]+/, "") // trim leading whitespace from next chunk
  }
  return chunks
}

// Sanitize user-provided feedback comments: truncate, strip control chars and newlines.
export function sanitizeFeedbackComment(comment: string): string {
  const cleaned = comment.replace(/[\x00-\x1f\n\r]/g, "")
  return cleaned.length > 200 ? cleaned.slice(0, 200) : cleaned
}

// Teams names its reactions; the agent reads the emoji the person tapped.
const TEAMS_REACTION_EMOJI: Record<string, string> = { like: "👍", dislike: "👎", heart: "❤️", laugh: "😆", surprised: "😮", sad: "😢", angry: "😠" }

function teamsReaction(type: string, removed: boolean, target: ChatMessageRef = { fromAgent: true }): string {
  return renderChatInteraction({ kind: "reaction", label: TEAMS_REACTION_EMOJI[type] ?? type, removed, target })
}

/** Where the agent's Teams messages are noted, so a reaction (which carries only the message id) can say what was reacted to. */
function teamsSentScope(conversationId: string) {
  return { agentRoot: getAgentRoot(), channel: "teams", conversationId }
}

/** Note a Teams message the agent sent, from the receipt Teams returned for it. */
export function noteTeamsSentMessage(conversationId: string, receipt: unknown, text: string): void {
  const id = receipt && typeof receipt === "object" && "id" in receipt && typeof receipt.id === "string" ? receipt.id : undefined
  if (id) recordSentMessage(() => teamsSentScope(conversationId), id, text)
}

// Build synthetic message text from a Teams feedback reaction (the thumbs on an AI-labeled reply).
export function buildFeedbackSyntheticText(reaction: string, comment?: string): string {
  const said = comment ? ` and commented: "${sanitizeFeedbackComment(comment)}"` : ""
  return `[${teamsReaction(reaction === "like" ? "like" : "dislike", false)}${said}]`
}

// Teams only tells a bot about reactions on the bot's own messages, so the target is always the agent's.
export function buildReactionSyntheticText(added: ReadonlyArray<{ type: string }> | undefined, removed: ReadonlyArray<{ type: string }> | undefined, target?: ChatMessageRef): string | null {
  const change = added?.[0] ? { type: added[0].type, removed: false } : removed?.[0] ? { type: removed[0].type, removed: true } : null
  return change ? `[${teamsReaction(change.type, change.removed, target)}]` : null
}

/** A Teams reaction names the message by id (`replyToId`); the shared resolver finds what the agent said in it. */
export async function resolveTeamsReactionText(activity: {
  reactionsAdded?: ReadonlyArray<{ type: string }>
  reactionsRemoved?: ReadonlyArray<{ type: string }>
  replyToId?: string
  conversation?: { id?: string }
}): Promise<string | null> {
  const conversationId = activity.conversation?.id
  if (!activity.replyToId || !conversationId) return buildReactionSyntheticText(activity.reactionsAdded, activity.reactionsRemoved)
  const target = await resolveChatMessageRef({ fromAgent: true }, sentMessageLookup(teamsSentScope(conversationId)), activity.replyToId)
  return buildReactionSyntheticText(activity.reactionsAdded, activity.reactionsRemoved, target)
}

export function buildEditSyntheticText(newText: string): string {
  return `[${renderChatInteraction({ kind: "edit", newText, target: { fromAgent: false } })}]`
}

// Build a welcome Adaptive Card with prompt starters for new bot installs.
export function buildWelcomeCard(): { type: string; version: string; body: Array<Record<string, unknown>>; actions: Array<{ type: string; title: string; data: Record<string, unknown> }> } {
  const promptStarters = [
    "What can you help me with?",
    "Tell me about yourself",
    "What's on my calendar today?",
    "Summarize my recent emails",
  ]
  return {
    type: "AdaptiveCard",
    version: "1.5",
    body: [
      {
        type: "TextBlock",
        text: "Hey! I'm here and ready to help. Try one of these to get started, or just ask me anything.",
        wrap: true,
        size: "Medium",
      },
    ],
    actions: promptStarters.map((prompt) => ({
      type: "Action.Submit",
      title: prompt,
      data: { msteams: { type: "messageBack", text: prompt, displayText: prompt } },
    })),
  }
}

// Options for createTeamsCallbacks controlling streaming behavior.
export interface TeamsCallbackOptions {
  flushIntervalMs?: number
  /** How often the typing indicator is refreshed while a tool runs. */
  typingKeepaliveMs?: number
  conversationId?: string
  /** When true, suppress the "(completed with tool calls only)" fallback in flush(). */
  suppressEmptyStreamMessage?: boolean
  /** When true, defer `stream.update()` until the stream holds text so an HttpStream is never opened without a final message. */
  deferUpdatesUntilContent?: boolean
}

// Extended callbacks type that includes flush() for chunked streaming.
// flush() is async (awaits sendMessage for content after the first emit).
// deliveryState() reports whether every reply chunk was acknowledged by the transport: "failed" when any chunk was lost,
// "unconfirmed" when a chunk had no acknowledgement to await (or none was sent), else "confirmed".
export type TeamsDeliveryState = "confirmed" | "failed" | "unconfirmed"
export type TeamsCallbacksWithFlush = ChannelCallbacks & {
  onClearText(): void
  stopTimers(): void
  flush(options?: { suppressEmptyFallback?: boolean }): void | Promise<void>
  deliveryState(): TeamsDeliveryState
}

// Create Teams-specific callbacks for the agent loop.
// The SDK handles cumulative text, debouncing (500ms), and the streaming
// protocol (streamSequence, streamId, informative/streaming/final types).
//
// Chunked streaming (unified mode):
// Text is always accumulated in textBuffer and flushed periodically (via a
// flush timer started on first onTextChunk) or at end-of-turn via flush().
// First flush goes to safeEmit (primary output), subsequent flushes go to
// safeSend (ctx.send). Tool results, kicks, and errors use safeUpdate
// (transient status) or safeSend (terminal errors). Reasoning is accumulated
// and periodically pushed via safeUpdate on the same flush timer tick.
function isTeamsSizeRejection(error: unknown): boolean {
  return typeof error === "object" && error !== null && "response" in error
    && typeof error.response === "object" && error.response !== null && "status" in error.response
    && error.response.status === 413
}

export function createTeamsCallbacks(
  stream: TeamsStream,
  controller: AbortController,
  sendMessage?: (text: string) => Promise<void>,
  options?: TeamsCallbackOptions,
): TeamsCallbacksWithFlush {
  const MIN_INITIAL_CHARS = 20
  let stopped = false // set when stream signals cancellation (403)
  let hadToolRun = false
  let hadRealOutput = false // true once reasoning/tool output shown; suppresses phrases
  let reasoningBuf = "" // accumulated reasoning text for status display
  let totalEmitted = 0 // cumulative chars emitted via safeEmit (for >4000 finalization)
  let streamFinalized = false // true after stream.close() — subsequent flushes go to safeSend
  let textBuffer = "" // accumulated text output for chunked streaming
  let streamHasContent = false // tracks whether primary output has received content
  let firstContentEmitted = false // true after first content push — disables MIN_INITIAL_CHARS threshold
  let phraseTimer: NodeJS.Timeout | null = null
  let lastPhrase = ""
  let flushTimer: NodeJS.Timeout | null = null
  const flushInterval = options?.flushIntervalMs ?? DEFAULT_FLUSH_INTERVAL_MS
  let stopKeepalive: (() => void) | null = null
  let toolsRunning = 0
  let toolStatus = ""
  const keepaliveInterval = options?.typingKeepaliveMs ?? TYPING_KEEPALIVE_MS

  function startTypingKeepalive(): void {
    if (stopKeepalive) return
    stopKeepalive = repeatEvery(() => safeUpdate(toolStatus || "working..."), keepaliveInterval)
  }

  function stopTypingKeepalive(): void {
    toolsRunning = 0
    if (stopKeepalive) { stopKeepalive(); stopKeepalive = null }
  }

  // The SDK merges every chunk's entities into the final message, and Teams rejects a final
  // message with more than one root message entity (400 BadSyntax), so only the first chunk
  // carries the AI label.
  let aiLabelAttached = false
  function streamChunk(text: string): { type: "message"; text: string; entities?: ReturnType<typeof aiLabelEntities>; channelData: { feedbackLoopEnabled: true } } {
    if (aiLabelAttached) return { type: "message", text, channelData: { feedbackLoopEnabled: true } }
    aiLabelAttached = true
    return { type: "message", text, entities: aiLabelEntities(), channelData: { feedbackLoopEnabled: true } }
  }

  // Track whether reasoning has changed since last flush (avoid redundant updates).
  let lastFlushedReasoningLen = 0
  let lastReasoningStatus = ""

  // Periodic tick: flush text buffer and push reasoning updates.
  function flushTick(): void {
    flushTextBuffer()
    if (reasoningBuf.length > lastFlushedReasoningLen) {
      lastFlushedReasoningLen = reasoningBuf.length
      const status = reasoningStatus(reasoningBuf)
      if (status && status !== lastReasoningStatus) {
        lastReasoningStatus = status
        safeUpdate(status)
      }
    }
  }

  // Start the periodic flush timer. Idempotent -- no-op if already running.
  function startFlushTimer(): void {
    if (flushTimer) return
    flushTimer = setInterval(flushTick, flushInterval)
  }

  // Stop the periodic flush timer. Idempotent.
  function stopFlushTimer(): void {
    if (flushTimer) { clearInterval(flushTimer); flushTimer = null }
  }

  // Stop all active background timers (phrase rotation, flush tick, typing keepalive). Idempotent.
  function stopTimers(): void {
    stopPhraseRotation()
    stopFlushTimer()
    stopTypingKeepalive()
  }

  // Mark stream as broken and abort the agent loop.
  function markStopped(where: string, err?: unknown): void {
    if (stopped) return
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "teams.stream_stopped",
      message: `teams stream stopped at ${where}`,
      meta: { where, error: err instanceof Error ? err.message : err === undefined ? null : String(err), conversationId: options?.conversationId ?? null },
    })
    stopped = true
    stopTimers()
    controller.abort()
  }

  // Clean up timers when the controller is aborted externally
  controller.signal.addEventListener("abort", stopTimers)

  // Handle the result of a stream call: if it returns a Promise (the Teams SDK
  // does async HTTP under the hood even though the interface types it as void),
  // catch its rejection so we detect a dead stream and abort the agent loop.
  // Delivery ledger: only a transport acknowledgement counts as delivered.
  let acked = 0
  let unacked = 0
  let lost = 0
  const inflight: Promise<unknown>[] = []
  function track(result: unknown): void {
    if (result && typeof (result as { then?: Function }).then === "function") {
      inflight.push((result as Promise<unknown>).then(() => { acked++ }, () => { lost++ }))
    } else {
      unacked++
    }
  }

  function catchAsync(result: unknown): void {
    if (result && typeof (result as { catch?: Function }).catch === "function") {
      (result as Promise<unknown>).catch((err) => markStopped("stream-async", err))
    }
  }

  // Safely emit a text delta to the stream with AI labels.
  // On error (e.g. 403 from Teams stop button), abort the controller.
  function safeEmit(text: string): void {
    if (stopped) { lost++; return }
    try {
      const emitted: unknown = stream.emit(streamChunk(text))
      catchAsync(emitted)
      track(emitted)
      streamHasContent = true
      totalEmitted += text.length
    } catch (err) {
      lost++
      markStopped("safeEmit", err)
    }
  }

  // Awaitable emit — returns true if the emit succeeded, false if it failed.
  // Used by flush() so it can fall back to sendMessage on async 413/failure.
  async function tryEmit(text: string): Promise<boolean> {
    /* v8 ignore next -- defensive guard: stopped set by prior error; tested via flush abort path @preserve */
    if (stopped) return false
    let awaitingTransport = false
    try {
      // stream.emit() is typed as void but the Teams SDK returns a Promise
      // internally (async HTTP). Cast to capture the result for awaiting.
      const result: unknown = stream.emit(streamChunk(text))
      streamHasContent = true
      if (result && typeof (result as { then?: Function }).then === "function") {
        awaitingTransport = true
        await (result as Promise<unknown>)
        acked++
      } else {
        unacked++
      }
      return true
    } catch (err) {
      markStopped("tryEmit", err)
      if (awaitingTransport && !isTeamsSizeRejection(err)) throw err
      return false
    }
  }

  // Non-aborting awaitable emit — returns true on success, false on failure WITHOUT
  // calling markStopped() / aborting the controller. Used by flushNow (speak) so a
  // primary-stream failure followed by a successful sendMessage fallback does NOT
  // poison the rest of the turn. tryEmit's abort-on-failure behavior is correct for
  // end-of-turn flush() (no fallback path forward) but wrong for mid-turn speak,
  // which has a sendMessage fallback that may still succeed. Caller (flushNow) is
  // responsible for the `!stopped` precondition; no defensive guard here.
  async function tryEmitNoAbort(text: string): Promise<boolean> {
    let awaitingTransport = false
    try {
      const result: unknown = stream.emit(streamChunk(text))
      streamHasContent = true
      if (result && typeof (result as { then?: Function }).then === "function") {
        awaitingTransport = true
        await (result as Promise<unknown>)
        acked++
      } else {
        unacked++
      }
      return true
    } catch (error) {
      if (awaitingTransport && !isTeamsSizeRejection(error)) {
        markStopped("speak-unknown", error)
        throw error
      }
      return false
    }
  }

  // Safely send a status update to the stream.
  // On error (e.g. 403 from Teams stop button), abort the controller.
  // The SDK opens a new stream for any update and can only close one that holds text. An update after the stream
  // was closed, or before any text on an informative stream or silent-capable turn, would leave a stream Teams shows as stopped.
  function safeUpdate(text: string): void {
    if (stopped || streamFinalized) return
    if ((options?.suppressEmptyStreamMessage || options?.deferUpdatesUntilContent) && !streamHasContent) return
    try {
      catchAsync(stream.update(text))
    } catch (err) {
      markStopped("safeUpdate", err)
    }
  }

  // Safely send a separate message via sendMessage (for content after first emit).
  // Serialized via promise chain -- concurrent calls execute sequentially.
  // If any send fails, the chain halts via markStopped().
  let sendChain = Promise.resolve()
  let sendChainBusy = false
  function safeSend(text: string): void {
    if (stopped || !sendMessage) { lost++; return }
    if (!sendChainBusy) {
      // Chain is idle -- start the send synchronously and mark busy
      sendChainBusy = true
      try {
        const sent = sendMessage(text)
        track(sent)
        sendChain = sent.catch((err) => markStopped("send", err)).finally(() => { sendChainBusy = false })
      } catch (err) {
        sendChainBusy = false
        lost++
        markStopped("send", err)
      }
    } else {
      // Chain is busy -- queue onto the existing chain
      sendChain = sendChain.then(() => {
        if (stopped) { lost++; return }
        let sent: Promise<void>
        try { sent = sendMessage(text) } catch (err) { lost++; throw err }
        track(sent)
        return sent
      }).catch((err) => markStopped("send-queued", err))
    }
  }

  // Flush accumulated text buffer via safeEmit. The Teams SDK accumulates
  // emitted text into a single streaming message (cumulative), so every
  // periodic flush appends to the same response — not separate messages.
  // No preemptive splitting — sends full text. Error recovery happens in flush().
  // Hybrid MIN_INITIAL_CHARS: hold back until >= MIN_INITIAL_CHARS accumulated
  // before the first content emit, so phrase rotation shows while real content
  // buffers. After first emit, flush normally (no threshold).
  function flushTextBuffer(): void {
    if (!textBuffer) return
    if (!firstContentEmitted && textBuffer.length < MIN_INITIAL_CHARS) return

    // Proactive >4000 finalization: if cumulative emitted + buffer >= RECOVERY_CHUNK_SIZE,
    // finalize the stream and send overflow via safeSend (follow-up message).
    if (!streamFinalized && totalEmitted + textBuffer.length >= RECOVERY_CHUNK_SIZE) {
      const remaining = RECOVERY_CHUNK_SIZE - totalEmitted
      /* v8 ignore next 2 -- defensive: remaining always > 0 because finalization runs once @preserve */
      if (remaining > 0) safeEmit(textBuffer.slice(0, remaining))
      try { stream.close() } catch { /* stream may already be dead */ }
      streamFinalized = true
      /* v8 ignore next -- defensive ternary: remaining always > 0 at first finalization @preserve */
      const overflow = textBuffer.slice(remaining > 0 ? remaining : 0)
      textBuffer = ""
      if (overflow) safeSend(overflow)
      if (!firstContentEmitted) {
        firstContentEmitted = true
        stopPhraseRotation()
      }
      return
    }

    if (streamFinalized) {
      // After finalization, all content goes to safeSend (follow-up messages)
      safeSend(textBuffer)
      textBuffer = ""
      return
    }

    safeEmit(textBuffer)
    textBuffer = ""
    if (!firstContentEmitted) {
      firstContentEmitted = true
      stopPhraseRotation()
    }
  }

  function startPhraseRotation(pool: readonly string[]): void {
    stopPhraseRotation()
    phraseTimer = setInterval(() => {
      const next = pickPhrase(pool, lastPhrase)
      lastPhrase = next
      safeUpdate(next + "...")
    }, 1500)
  }

  function stopPhraseRotation(): void {
    if (phraseTimer) { clearInterval(phraseTimer); phraseTimer = null }
  }

  return {
    settleOutputMode: "final_only",
    onModelStart: () => {
      if (hadRealOutput) return // real output already shown; don't overwrite with phrases
      const phrases = getPhrases()
      const pool = hadToolRun ? phrases.followup : phrases.thinking
      const first = pickPhrase(pool)
      lastPhrase = first
      safeUpdate(first + "...")
      startPhraseRotation(pool)
    },
    onModelStreamStart: () => {
      // No-op: don't stop rotation here — keep cycling phrases through
      // the reasoning phase until actual content arrives.
    },
    onReasoningChunk: (text: string) => {
      /* v8 ignore next -- defensive guard: stopped set by prior error @preserve */
      if (stopped) return
      reasoningBuf += text
      // Keep the friendly phrases until a reasoning heading can replace them.
      if (reasoningStatus(reasoningBuf)) {
        stopPhraseRotation()
        hadRealOutput = true
      }
      startFlushTimer()
    },
    onTextChunk: (text: string) => {
      if (stopped) return
      // Don't stop phrase rotation here — let it continue until first content
      // emit (handled in flushTextBuffer when MIN_INITIAL_CHARS threshold met).
      textBuffer += text
      startFlushTimer()
    },
    onClearText: () => {
      textBuffer = ""
    },
    flushNow: async () => {
      // The stream keeps the paragraph break the engine leads a message with; a separate fallback message does not.
      const paragraph = textBuffer.trimEnd()
      const trimmed = paragraph.trimStart()
      if (!trimmed) return
      // Cancel pending periodic flush — we're delivering now.
      stopFlushTimer()
      // The actual speak message replaces any "thinking..." phrase cycling.
      stopPhraseRotation()
      // Bypass MIN_INITIAL_CHARS threshold — speak delivers immediately.
      firstContentEmitted = true
      textBuffer = ""
      // Try the stream first via the NON-ABORTING variant; on failure, fall back
      // to sendMessage. Critical: do NOT call markStopped() / abort the controller
      // when only the primary stream fails — the sendMessage fallback may still
      // deliver the speak, and a successful fallback must not poison the rest of
      // the turn. Only abort when ALL delivery paths fail (handled below).
      // Contract: throws if the message could not be delivered through any available path.
      let delivered = false
      let lastError: Error | null = null
      if (!stopped) {
        const ok = await tryEmitNoAbort(paragraph)
        if (ok) delivered = true
        else lastError = new Error("stream emit failed")
      }
      if (!delivered && sendMessage) {
        try {
          await sendMessage(trimmed)
          acked++
          delivered = true
          lastError = null
        } catch (err) {
          lastError = err instanceof Error ? err : new Error(String(err))
        }
      }
      emitNervesEvent({
        component: "senses",
        event: "teams.speak_flush",
        message: "teams flushed mid-turn speak",
        meta: { messageLength: trimmed.length, delivered },
      })
      if (!delivered) {
        // All delivery paths exhausted — now it is correct to abort the turn.
        // markStopped() halts further stream activity and aborts the controller
        // so the engine catches up and ends the turn cleanly.
        markStopped("speak", lastError)
        throw new Error(
          `teams speak delivery failed: ${lastError?.message ?? "no fallback available"}`,
        )
      }
    },
    ...(() => {
      const toolCbs = createToolActivityCallbacks({
        onDescription: (text) => { toolStatus = text; safeUpdate(text) },
        /* v8 ignore next -- onResult only called in debug mode; tested via tool-activity-callbacks.test.ts @preserve */
        onResult: (text) => safeUpdate(text),
        /* v8 ignore next -- onFailure tested via onToolEnd failure test @preserve */
        onFailure: (text) => safeUpdate(text),
        isDebug: getDebugMode,
      })
      return {
        onToolStart: (name: string, args: Record<string, string>) => {
          // speak is flow-control: its visible output is the message itself
          // (delivered via onTextChunk + flushNow). Do NOT stop phrase rotation
          // here, do NOT post a tool-activity
          // status update \u2014 all of those would create UI churn right before the
          // actual speak content arrives.
          if (name === "speak") return
          stopPhraseRotation()
          // Force-flush any accumulated text, bypassing MIN_INITIAL_CHARS threshold
          firstContentEmitted = true
          flushTextBuffer()
          toolCbs.onToolStart(name, args)
          hadToolRun = true
          toolsRunning++
          startTypingKeepalive()
        },
        onToolEnd: (name: string, summary: string, success: boolean) => {
          // speak is flow-control: skip phrase-rotation stop and tool-activity end
          // callback (no safeUpdate for \u2713/\u2717). The flushNow call inside the engine
          // already emitted the actual message and stopped any rotation as part of
          // tryEmit's first-content-emitted flag.
          if (name === "speak") return
          stopPhraseRotation()
          toolCbs.onToolEnd(name, summary, success)
          toolsRunning = Math.max(0, toolsRunning - 1)
          if (toolsRunning === 0) stopTypingKeepalive()
        },
      }
    })(),
    onKick: () => {
      stopPhraseRotation()
      const msg = formatKick()
      safeUpdate(msg)
    },
    onError: (error: Error, severity: "transient" | "terminal") => {
      stopPhraseRotation()
      if (stopped) return
      const msg = renderProgressStory(buildProgressStory({
        scope: "shared-work",
        phase: "errored",
        outcomeText: formatError(error),
      }))
      if (severity === "transient") {
        safeUpdate(msg)
      } else {
        safeSend(msg)
      }
    },
    stopTimers,
    deliveryState: () => lost > 0 ? "failed" : unacked > 0 || acked === 0 ? "unconfirmed" : "confirmed",
    flush: async (flushOptions?: { suppressEmptyFallback?: boolean }) => {
      stopTimers()
      if (textBuffer) {
        // Bypass MIN_INITIAL_CHARS threshold — flush delivers all remaining content
        firstContentEmitted = true
        const text = textBuffer
        textBuffer = ""
        if (streamFinalized && sendMessage) {
          // Stream already finalized (>4000 path) — send remaining content as follow-up
          safeSend(text)
        } else if (!stopped) {
          // Stream is alive — await the emit so we can catch async 413/failure
          // and fall through to sendMessage recovery.
          const ok = await tryEmit(text)
          if (!ok) markStopped("flush")
        }
        if (stopped && !streamFinalized && sendMessage) {
          // Stream is dead (not from finalization) — fall back to sendMessage; split on failure as recovery.
          try {
            await sendMessage(text)
            acked++
          } catch (error) {
            // A lost acknowledgement is not a rejection. Only a definite size rejection permits a smaller retry.
            if (!isTeamsSizeRejection(error) || text.length <= RECOVERY_CHUNK_SIZE) throw error
            const chunks = splitMessage(text, RECOVERY_CHUNK_SIZE)
            for (const chunk of chunks) { await sendMessage(chunk); acked++ }
          }
        } else if (stopped && !sendMessage) {
          lost++
        }
      } else if (!streamHasContent && !options?.suppressEmptyStreamMessage && !flushOptions?.suppressEmptyFallback) {
        safeEmit("(completed with tool calls only — no text response)")
      }
      await sendChain
      await Promise.all(inflight)
      emitNervesEvent({
        component: "senses",
        event: "teams.flush_done",
        message: "teams end-of-turn flush finished",
        meta: { stopped, streamHasContent, streamFinalized, conversationId: options?.conversationId ?? null },
      })
    },
  }
}

// The status bubble shows the latest reasoning heading (models write "**Heading**"
// before each reasoning step), never the raw reasoning text itself.
export function reasoningStatus(reasoning: string): string | null {
  const headings = [...reasoning.matchAll(/\*\*([^*\n]+)\*\*/g)]
  const last = headings.at(-1)?.[1]?.trim()
  return last ? `${last}…` : null
}

const _turnCoordinator = createTurnCoordinator()

function teamsTurnKey(conversationId: string): string {
  return `teams:${conversationId}`
}

function teamsAdmissionKey(conversationId: string): string {
  return `teams-admission:${conversationId}`
}

interface QueuedTeamsTurn {
  actorKey: string
  steering?: SteeringFollowUp
  run: () => Promise<void>
  resolve: () => void
  reject: (error: unknown) => void
}
const queuedTeamsTurns = new Map<string, QueuedTeamsTurn[]>()
const activeTeamsActors = new Map<string, string>()
const consumingTeamsSteering = new Set<string>()
/** The journal entries of the message turn running in each conversation, so steering it takes in shares its outcome. */
const activeTeamsInbound = new Map<string, TeamsTurnInbound>()
/** The journal entry of each message queued as steering. */
const steeringInboundIds = new WeakMap<SteeringFollowUp, string>()

let teamsJournal: { agentRoot: string; journal: InboundJournal<TeamsInboundPayload> } | null = null
function teamsInboundJournal(): InboundJournal<TeamsInboundPayload> {
  const agentRoot = getAgentRoot()
  if (teamsJournal?.agentRoot !== agentRoot) teamsJournal = { agentRoot, journal: openTeamsInboundJournal(agentRoot) }
  return teamsJournal.journal
}

function drainTeamsSteering(key: string): SteeringFollowUp[] {
  const followUps = _turnCoordinator.drainFollowUps(key)
  for (const followUp of followUps) {
    const inboundId = steeringInboundIds.get(followUp)
    if (!inboundId) continue
    // Message, replay, reaction and edit turns all register before they run, so the running turn is there.
    activeTeamsInbound.get(key)?.absorb(inboundId)
  }
  const consumed = new Set(followUps)
  const queue = queuedTeamsTurns.get(key)
  if (queue) queuedTeamsTurns.set(key, queue.filter(turn => !turn.steering || !consumed.has(turn.steering)))
  return followUps
}

/** Context-bearing replies cannot steer an already-running tool loop. Keep the
 * original SDK context/transport alive until a fresh handleTeamsMessage lease.
 * Ordinary same-actor steering still uses the existing coordinator buffer. */
async function coordinateTeamsTurn(
  conversationId: string,
  text: string,
  identity: { aadObjectId?: string; tenantId?: string; userId?: string; replyToId?: string; inboundId?: string },
  run: () => Promise<void>,
): Promise<void> {
  const key = teamsTurnKey(conversationId)
  const actorKey = JSON.stringify([identity.aadObjectId || identity.userId || "", identity.tenantId ?? ""])
  if (!_turnCoordinator.tryBeginTurn(key)) {
    if (!identity.replyToId && !/\bfeedback:/i.test(text) && consumingTeamsSteering.has(key) &&
      activeTeamsActors.get(key) === actorKey && !queuedTeamsTurns.get(key)?.some(turn => !turn.steering)) {
      const steering = { conversationId, text, receivedAt: Date.now(), effect: classifySteeringFollowUpEffect(text) }
      if (identity.inboundId) steeringInboundIds.set(steering, identity.inboundId)
      _turnCoordinator.enqueueFollowUp(key, steering)
      const queue = queuedTeamsTurns.get(key) ?? []
      queue.push({ actorKey, run, steering, resolve: () => {}, reject: () => {} })
      queuedTeamsTurns.set(key, queue)
      return
    }
    await new Promise<void>((resolve, reject) => {
      const queue = queuedTeamsTurns.get(key) ?? []
      queue.push({ actorKey, run, resolve, reject })
      queuedTeamsTurns.set(key, queue)
    })
    return
  }
  let next: QueuedTeamsTurn | undefined = { actorKey, run, resolve: () => {}, reject: () => {} }
  let initialError: unknown
  let first = true
  try {
    while (next) {
      activeTeamsActors.set(key, next.actorKey)
      if (next.steering) {
        for (const followUp of _turnCoordinator.drainFollowUps(key)) {
          if (followUp !== next.steering) _turnCoordinator.enqueueFollowUp(key, followUp)
        }
      }
      try {
        await next.run()
        next.resolve()
      } catch (error) {
        if (first) initialError = error
        next.reject(error)
      }
      first = false
      // Preserve received order while identity/admission I/O finishes, without holding admission through a model turn.
      await _turnCoordinator.withTurnLock(teamsAdmissionKey(conversationId), async () => {})
      next = queuedTeamsTurns.get(key)?.shift()
    }
  } finally {
    queuedTeamsTurns.delete(key)
    activeTeamsActors.delete(key)
    _turnCoordinator.endTurn(key)
  }
  if (initialError !== undefined) throw initialError
}

export async function withConversationLock(convId: string, fn: () => Promise<void>): Promise<void> {
  await _turnCoordinator.withTurnLock(teamsTurnKey(convId), fn)
}

// Create a fresh friend store per request so mkdirSync re-runs if directories
// are deleted while the process is alive.
function getFriendStore(): InstanceType<typeof FileFriendStore> {
  const friendsPath = path.join(getAgentRoot(), "friends")
  return new FileFriendStore(friendsPath)
}

export interface TeamsQuotedReply {
  text: string
  author?: ReplyingToAuthor
}

function decodeHtmlText(html: string): string {
  return html
    .replace(/<br\s*\/?>/giu, "\n")
    .replace(/<[^>]*>/gu, "")
    .replace(/&nbsp;/gu, " ")
    .replace(/&lt;/gu, "<")
    .replace(/&gt;/gu, ">")
    .replace(/&quot;/gu, '"')
    .replace(/&#39;/gu, "'")
    .replace(/&amp;/gu, "&")
    .replace(/\s+/gu, " ")
    .trim()
}

/**
 * Teams carries a quoted reply as a text/html attachment holding a
 * schema.skype.com/Reply blockquote: the quoted author's id (itemprop="mri")
 * and a preview of their words (itemprop="preview"). Ids compare without the
 * "28:"/"29:" channel prefixes, so the bot's own words read as the agent's.
 */
// The person's message, with the quote they replied to stamped on it for the orientation frame.
function teamsUserMessage(content: string, quotedReply: TeamsQuotedReply | undefined): OpenAI.ChatCompletionMessageParam {
  const message: OpenAI.ChatCompletionMessageParam = { role: "user", content }
  if (quotedReply) stampReplyingToText(message, quotedReply.text, quotedReply.author)
  return message
}

export function parseTeamsQuotedReply(
  attachments: ReadonlyArray<{ contentType?: string; content?: unknown }> | undefined,
  ids: { botId?: string; userId?: string },
): TeamsQuotedReply | undefined {
  for (const attachment of attachments ?? []) {
    if (attachment.contentType !== "text/html" || typeof attachment.content !== "string") continue
    const quote = /<blockquote[^>]*itemtype="http:\/\/schema\.skype\.com\/Reply"[^>]*>([\s\S]*?)<\/blockquote>/iu.exec(attachment.content)
    if (!quote) continue
    const preview = /<p[^>]*itemprop="preview"[^>]*>([\s\S]*?)<\/p>/iu.exec(quote[1])
    const text = decodeHtmlText(preview ? preview[1] : quote[1]).slice(0, 1200)
    if (!text) continue
    const mri = /itemprop="mri"[^>]*itemid="([^"]+)"/iu.exec(quote[1])?.[1]
    const bare = (id: string | undefined) => id?.replace(/^\d+:/u, "")
    const author: ReplyingToAuthor | undefined = !mri ? undefined
      : bare(mri) === bare(ids.botId) ? "agent"
        : bare(mri) === bare(ids.userId) ? "person" : "other"
    return { text, ...(author ? { author } : {}) }
  }
  return undefined
}

// Context from the Teams activity that carries OAuth tokens and signin ability
/** Only Teams' explicit "personal" conversation type proves a one-to-one chat. */
export function teamsIsGroupChat(conversationType: unknown): boolean | undefined {
  return conversationType === undefined ? undefined : conversationType !== "personal"
}

export interface TeamsMessageContext {
  /** The incoming activity itself, distinct from a quoted reply target. */
  inboundActivityId?: string
  /** Actual incoming quote target, never the incoming activity's own id. */
  replyToId?: string
  /** The quoted message Teams showed above the person's reply, when they quoted one. */
  quotedReply?: TeamsQuotedReply
  graphToken?: string
  adoToken?: string
  githubToken?: string
  /** Logical connections (graph, ado, github) whose sign-in is known not to start, with the reason. */
  oauthUnavailable?: Readonly<Record<string, string>>
  signin: (connectionName: string) => Promise<string | undefined>
  /** Whether other people share this conversation (a group chat or channel), from Teams' own conversation type. */
  isGroupChat?: boolean
  // AAD identity fields (extracted from bot activity)
  aadObjectId?: string
  tenantId?: string
  displayName?: string
  // Resolved OAuth connection names for this tenant
  graphConnectionName?: string
  adoConnectionName?: string
  githubConnectionName?: string
  // Bot Framework API client for proactive messaging
  botApi?: ToolContext["botApi"]
  teamsSendImage?: (attachment: TeamsImageAttachment, caption: string) => Promise<string>
  /** The journal entries this turn answers for; tools that message a person are noted there before they run. */
  inbound?: TeamsTurnInbound
}

/** The parts of an incoming message activity a turn reads; a replay rebuilds them from the journal. */
type TeamsInboundActivity = Partial<Pick<IMessageActivity, "id" | "text" | "replyToId" | "channelId" | "attachments">> & {
  conversation?: Partial<IMessageActivity["conversation"]>
  from?: Partial<IMessageActivity["from"]>
  recipient?: Partial<IMessageActivity["recipient"]>
}

interface AdmittedTeamsTurn {
  activity: TeamsInboundActivity
  api: TeamsApiClient
  /** The live activity's sign-in; a replay has none, since it has no activity to send a card from. */
  signin?: (options: { connectionName: string }) => Promise<string | undefined>
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  send: (activity: any) => Promise<unknown>
  text: string
  convId: string
  userId: string
  channelId: ChannelID
  sendText: (text: string) => Promise<void>
  stream: TeamsStream
  requestContext: Parameters<typeof reportTeamsRequest>[2]
  /** The journal entries this turn answers for; it has none when the message could not be journaled. */
  inbound: TeamsTurnInbound
  inboundId?: string
  /** Run again for a message a dead process left, rather than for a live activity. */
  replay?: boolean
}

/** A turn that threw has its one outcome: failed, naming what already went out when something did. */
function settleFailedTeamsTurn(inbound: TeamsTurnInbound, error: unknown): void {
  const message = error instanceof Error ? error.message : String(error)
  try {
    inbound.settle("failed", `the turn failed: ${message.slice(0, 200)}`)
  } catch (settleError) {
    emitNervesEvent({
      level: "error", component: "senses", event: "senses.teams_inbound_settle_failed",
      message: "could not record a failed Teams turn; the next process records it",
      meta: { error: String(settleError) },
    })
  }
}

const OAUTH_SERVICE_LABELS: Record<string, string> = { graph: "Microsoft Graph", ado: "Azure DevOps", github: "GitHub" }
const OAUTH_UNAVAILABLE_TTL_MS = 60 * 60 * 1000
// Sign-ins that could not start, by OAuth connection name. Kept for an hour so every turn in between can say why
// instead of promising a prompt, and so the person hears about it once, not on every turn.
const oauthSigninUnavailable = new Map<string, { reason: string; until: number }>()

/** Why sign-in for this connection can't start, when a recent attempt showed it; undefined when it may work. */
export function oauthSigninUnavailableReason(connectionName: string, now = Date.now()): string | undefined {
  const entry = oauthSigninUnavailable.get(connectionName)
  if (!entry) return undefined
  if (entry.until <= now) {
    oauthSigninUnavailable.delete(connectionName)
    return undefined
  }
  return entry.reason
}

/** Records a sign-in that failed to start and returns the reason in words the person can act on. */
export function recordOAuthSigninFailure(connectionName: string, error: unknown, now = Date.now()): string {
  const message = error instanceof Error ? error.message : String(error)
  const reason = /status code 400\b/.test(message)
    ? `Bot Service rejected the sign-in request (HTTP 400). The usual cause is that this bot registration has no OAuth connection named "${connectionName}"; it has to be added on the Azure Bot before sign-in can work.`
    : `the sign-in request failed (${message.slice(0, 160)}).`
  oauthSigninUnavailable.set(connectionName, { reason, until: now + OAUTH_UNAVAILABLE_TTL_MS })
  emitNervesEvent({
    level: "warn", component: "channels", event: "channel.oauth_signin_unavailable",
    message: "OAuth sign-in cannot start for this connection", meta: { connectionName, reason },
  })
  return reason
}

/** The one-line notice the person gets when a sign-in they needed could not start. */
export function oauthSigninUnavailableNotice(service: string, reason: string): string {
  const label = OAUTH_SERVICE_LABELS[service] ?? service
  return `I couldn't start the ${label} sign-in, so I can't use ${label} here: ${reason}`
}

/** For tests: forget every recorded sign-in failure. */
export function resetOAuthSigninFailures(): void {
  oauthSigninUnavailable.clear()
}

function reportTeamsRequest(
  stage: "admitted" | "duplicate_held" | "running" | "reply_emitted" | "replied" | "failed",
  conversationId: string,
  context: Pick<TeamsMessageContext, "inboundActivityId" | "tenantId" | "botApi"> | undefined,
  details: Record<string, unknown> = {},
): void {
  if (!context?.inboundActivityId) return
  emitNervesEvent({
    component: "channels", event: "channel.teams_request_stage", message: "Teams conversational request stage",
    meta: { stage, inboundActivityId: context.inboundActivityId, conversationId, tenantId: context.tenantId, botId: context.botApi?.id, ...details },
  })
}

function createTeamsCommandRegistry() {
  const registry = createCommandRegistry()
  registerDefaultCommands(registry)
  return registry
}

/** Whether a message is a command Teams handles itself, such as /new, rather than text that starts with "/" or a CLI-only command. */
function isTeamsCommand(text: string): boolean {
  const parsed = parseSlashCommand(text)
  return parsed !== null && createTeamsCommandRegistry().get(parsed.command)?.channels.includes("teams") === true
}

/* v8 ignore start -- superseding follow-up slash command handler; tested via startTeamsApp integration tests @preserve */
function handleTeamsSlashCommand(
  text: string,
  registry: ReturnType<typeof createCommandRegistry>,
  friendId: string,
  conversationId: string,
  stream: TeamsStream,
  emitResponse = true,
): "new" | "response" | null {
  const parsed = parseSlashCommand(text)
  if (!parsed) return null

  const dispatchResult = registry.dispatch(parsed.command, { channel: "teams" })
  if (!dispatchResult.handled || !dispatchResult.result) {
    return null
  }

  if (dispatchResult.result.action === "new") {
    deleteSession(sessionPath(friendId, "teams", conversationId))
    if (emitResponse) {
      stream.emit("session cleared")
    }
    return "new"
  }

  if (dispatchResult.result.action === "response") {
    if (emitResponse) {
      stream.emit(dispatchResult.result.message || "")
    }
    return "response"
  }

  return null
}
/* v8 ignore stop */

// Outcomes where the agent intentionally chose not to reply or was halted before replying.
// Teams must not fabricate a "(completed with tool calls only)" fallback for these.
const SILENT_TURN_OUTCOMES = new Set(["observed", "rested", "aborted", "suspended"])

// Handle an incoming Teams message
export async function handleTeamsMessage(text: string, stream: TeamsStream, conversationId: string, teamsContext?: TeamsMessageContext, sendMessage?: (text: string) => Promise<void>, reactionOverrides?: {
  isReactionSignal?: boolean
  suppressEmptyStreamMessage?: boolean
  /** A replay finding the conversation busy leaves the message for later instead of telling the person. */
  quietWhenBusy?: boolean
}, runtimeOverrides?: {
  _withSessionTurnLease?: <T>(sessionPath: string, work: (lease: SessionTurnLease) => Promise<T>) => Promise<T>
}): Promise<"busy" | undefined> {
  const turnKey = teamsTurnKey(conversationId)
  const agentName = getAgentName()
  const owner = { agentName, agentRoot: getAgentRoot(agentName) }
  // NOTE: Confirmation resolution is handled in the app.on("message") handler
  // BEFORE the conversation lock.  By the time we get here, any pending
  // confirmation has already been resolved and the reply consumed.

  // Resolve identity provider early for friend resolution + slash command session path
  const store = getFriendStore()
  const provider = teamsContext?.aadObjectId ? "aad" as const : "teams-conversation" as const
  const externalId = teamsContext?.aadObjectId || conversationId

  // Build FriendResolver for the pipeline
  const resolver = new FriendResolver(store, {
    provider,
    externalId,
    tenantId: teamsContext?.tenantId,
    displayName: teamsContext?.displayName || "Unknown",
    channel: "teams",
  })

  // Pre-resolve friend for session path + slash commands (pipeline will re-use the cached result)
  const resolvedContext = { ...await resolver.resolve(), isGroupChat: teamsContext?.isGroupChat }
  const friendId = resolvedContext.friend.id

  // Pause and resume are honored with no model turn, so they work while a provider is out of quota.
  if (resolvedContext.friend.trustLevel === "family") {
    const pauseCommand = parsePauseCommand(text)
    if (pauseCommand) {
      await stream.emit(applyPauseCommand(owner.agentRoot, pauseCommand))
      return
    }
  }

  // The owner's "how's it going?" is answered from the status digest with no model turn.
  if (resolvedContext.friend.trustLevel === "family") {
    const status = statusAnswer(text, owner.agentRoot, Date.now())
    if (status !== null) {
      await stream.emit(status)
      return
    }
  }

  // ── Teams adapter concerns: controller, callbacks, session path ──────────
  const controller = new AbortController()
  const channelConfig = getTeamsChannelConfig()
  const traceId = createTraceId()
  const observedStream: TeamsStream = {
    advisoryTyping: stream.advisoryTyping,
    emit(activity) {
      const result = stream.emit(activity)
      reportTeamsRequest("reply_emitted", conversationId, teamsContext, { traceId, delivery: "unconfirmed_stream" })
      return result
    },
    update(text) { return stream.update(text) },
    close: stream.close.bind(stream),
  }
  const callbacks = createTeamsCallbacks(observedStream, controller, sendMessage, {
    conversationId,
    flushIntervalMs: channelConfig.flushIntervalMs,
    ...(reactionOverrides?.suppressEmptyStreamMessage ? { suppressEmptyStreamMessage: true } : {}),
    ...(!stream.advisoryTyping ? { deferUpdatesUntilContent: true } : {}),
  })
  const inbound = teamsContext?.inbound
  if (inbound) {
    // A tool that messages a person is noted just before it runs; a failed note stops it.
    const onToolStart = callbacks.onToolStart
    callbacks.onToolStart = (name, args) => {
      inbound.tools.started(name, args)
      onToolStart(name, args)
    }
    callbacks.onToolDispatch = (name) => inbound.tools.dispatched(name)
  }
  const sessPath = sessionPath(friendId, "teams", conversationId)
  const teamsCapabilities = getChannelCapabilities("teams")
  const pendingDir = getPendingDir(agentName, friendId, "teams", conversationId)
  const withLease = runtimeOverrides?._withSessionTurnLease ?? withSessionTurnLease
  // A message sent into this conversation while this turn held it waits outside the session; it goes in when the turn ends.
  const runWithLease = <T>(sessionPath: string, work: (lease: SessionTurnLease) => Promise<T>): Promise<T> => withLease(sessionPath, async lease => {
    try {
      return await work(lease)
    } finally {
      drainOutboundRecords(owner.agentRoot, friendId, "teams", conversationId, lease)
    }
  })

  try {
  await runWithLease(sessPath, async (sessionTurnLease) => {
  try {
  reportTeamsRequest("running", conversationId, teamsContext, { traceId, friendId })
  // Messages sent into this conversation while another turn held it wait outside the session; they go in first.
  drainOutboundRecords(owner.agentRoot, friendId, "teams", conversationId, sessionTurnLease)
  // Proactive feedback acknowledgements are not magically in this model session's
  // history. Recover their frozen packet only after identity and lease ownership.
  let feedbackReply
  try {
    feedbackReply = resolveFeedbackReply({ agentRoot: owner.agentRoot, friendId,
      conversationId, replyToId: teamsContext?.replyToId, text })
  } catch (error) {
    if (!(error instanceof FeedbackReplyRefusal)) throw error
    await stream.emit(error.message)
    return
  }
  // Build Teams-specific toolContext fields for injection into the pipeline
  const teamsToolContext: Partial<ToolContext> = { ...owner, ...(teamsContext ? {
    graphToken: teamsContext.graphToken,
    adoToken: teamsContext.adoToken,
    githubToken: teamsContext.githubToken,
    oauthAvailable: ([
      ["graph", teamsContext.graphConnectionName], ["ado", teamsContext.adoConnectionName], ["github", teamsContext.githubConnectionName],
    ] as const).filter(([service, name]) => name && !teamsContext.oauthUnavailable?.[service]).map(([service]) => service),
    ...(teamsContext.oauthUnavailable ? { oauthUnavailable: teamsContext.oauthUnavailable } : {}),
    signin: teamsContext.signin,
    summarize: createSummarize("human"),
    tenantId: teamsContext.tenantId,
    botApi: teamsContext.botApi,
    ...(teamsContext.teamsSendImage ? { chatActions: { sendFile: teamsImageFileSender(teamsContext.teamsSendImage, agentName, owner.agentRoot) } } : {}),
  } : {}) }

  let currentText = text
  let initialThinkingSent = false
  const mcpManager = await getSharedMcpManager(owner) ?? undefined

  while (true) {
    let drainedSteeringFollowUps: Array<{ text: string; effect?: SteeringFollowUpEffect }> = []

    // Build runAgentOptions with Teams-specific fields
    const agentOptions: RunAgentOptions = {
      traceId,
      toolContext: {
        ...teamsToolContext,
        ...(feedbackReply ? { currentShepherdSurface: feedbackReply.source } : {}),
      } as ToolContext,
      mcpManager,
      drainSteeringFollowUps: () => {
        drainedSteeringFollowUps = drainTeamsSteering(turnKey)
          .map(({ text: followUpText, effect }) => ({ text: followUpText, effect }))
        return drainedSteeringFollowUps
      },
      ...(reactionOverrides?.isReactionSignal ? { isReactionSignal: true } : {}),
    }

    // ── Call shared pipeline ──────────────────────────────────────────

    // Capture terminal errors — failover message replaces the error card if it triggers
    let capturedTerminalError: Error | null = null
    const teamsFailoverState = (() => {
      if (!teamsFailoverStates.has(conversationId)) {
        teamsFailoverStates.set(conversationId, { pending: null })
      }
      return teamsFailoverStates.get(conversationId)!
    })()
    /* v8 ignore start -- failover-aware callback wrapper: tested via pipeline integration @preserve */
    const failoverAwareCallbacks: typeof callbacks = {
      ...callbacks,
      onError: (error: Error, severity: "transient" | "terminal") => {
        if (severity === "terminal" && teamsFailoverState) {
          capturedTerminalError = error
          return
        }
        callbacks.onError(error, severity)
      },
    }
    /* v8 ignore stop */

    const result = await handleInboundTurn({
      channel: "teams",
      sessionKey: conversationId,
      capabilities: teamsCapabilities,
      messages: [teamsUserMessage(currentText, currentText === text ? teamsContext?.quotedReply : undefined)],
      continuityIngressTexts: [currentText],
      callbacks: failoverAwareCallbacks,
      sessionTurnLease,
      friendResolver: { resolve: () => Promise.resolve(resolvedContext) },
      sessionLoader: {
        loadOrCreate: async () => {
          const existing = loadSession(sessPath)
          const messages: OpenAI.ChatCompletionMessageParam[] = existing?.messages && existing.messages.length > 0
            ? existing.messages
            : [{ role: "system", content: flattenSystemPrompt(await buildSystem("teams", {}, resolvedContext)) }]
          repairOrphanedToolCalls(messages)
          return {
            messages,
            sessionPath: sessPath,
            state: existing?.state,
            events: existing?.events,
            structuredOutputs: existing?.structuredOutputs,
          }
        },
      },
      pendingDir,
      friendStore: store,
      provider,
      externalId,
      tenantId: teamsContext?.tenantId,
      isGroupChat: teamsContext?.isGroupChat ?? false,
      groupHasFamilyMember: false,
      hasExistingGroupWithFamily: false,
      enforceTrustGate,
      drainPending,
      drainDeferredReturns: (deferredFriendId) => drainDeferredReturns(agentName, deferredFriendId),
      claimHeldNotices: (heldFriendId) => claimHeldNotices(agentName, heldFriendId),
      confirmHeldNoticeDelivery: true,
      runAgent: async (msgs, cb, channel, sig, opts) => {
        // Send initial thinking only after commands, trust gate, and session load pass, and only on a
        // stateless typing transport — calling HttpStream.update() before text opens a bubble Teams shows
        // as "This response was stopped" if the turn later observes, is superseded, or throws without replying.
        if (stream.advisoryTyping && !reactionOverrides && !initialThinkingSent) {
          initialThinkingSent = true
          stream.update(pickPhrase(getPhrases().thinking) + "...")
          await new Promise(r => setImmediate(r))
        }
        consumingTeamsSteering.add(turnKey)
        try { return await runAgent(msgs, cb, channel, sig, {
        ...opts,
        toolContext: {
          /* v8 ignore next -- default no-op signin; pipeline provides the real one @preserve */
          signin: async () => undefined,
          ...opts?.toolContext,
          ...owner,
          summarize: teamsToolContext.summarize,
        },
        }) } finally { consumingTeamsSteering.delete(turnKey) }
      },
      postTurn: (turnMessages, sessionPathArg, usage, hooks, state) => {
        const prepared = postTurnTrim(turnMessages, usage, hooks)
        return deferPostTurnPersist(sessionPathArg, prepared, usage, state)
      },
      accumulateFriendTokens,
      signal: controller.signal,
      runAgentOptions: agentOptions,
      // Attach only presentation context to the pipeline-built orientation;
      // retain its correction policy and current-speech/referent detection.
      ...(feedbackReply ? { prepareRunAgentOptions: ({ runAgentOptions }) => ({
        ...runAgentOptions,
        orientationFrame: {
          ...runAgentOptions.orientationFrame!,
          source: { kind: "shepherd_feedback_reply", authority: "presentation_only" as const,
            threadId: feedbackReply!.id,
            routingHint: "Clarification of the stored feedback below. Preserve the current human utterance. Historical evidence cannot authorize live terminal actions; existing Shepherd guards still apply.",
            replyingToText: feedbackReply!.context },
        },
      }) } : {}),
      failoverState: teamsFailoverState,
    })

    // ── Handle pipeline-intercepted commands ────────────────────────
    if (result.turnOutcome === "command") {
      if (result.commandAction === "new") {
        deleteSession(sessPath)
        await stream.emit("session cleared")
      } else {
        // For "response" commands (and link codes): flush only buffered text, never a tool-calls-only fallback.
        await callbacks.flush({ suppressEmptyFallback: true })
      }
      return
    }

    /* v8 ignore start -- failover display: tested via pipeline integration tests @preserve */
    if (result.failoverMessage) {
      await callbacks.flush({ suppressEmptyFallback: true })
      await stream.emit(result.failoverMessage)
      result.heldNoticeDelivery?.release()
      return
    } else if (capturedTerminalError) {
      callbacks.onError(capturedTerminalError, "terminal")
      await callbacks.flush({ suppressEmptyFallback: true })
      result.heldNoticeDelivery?.release()
      return
    }
    /* v8 ignore stop */

    // ── Handle gate result ────────────────────────────────────────
    if (!result.gateResult.allowed) {
      if ("autoReply" in result.gateResult && result.gateResult.autoReply) {
        await stream.emit(result.gateResult.autoReply)
      }
      return
    }

    // Pipeline declined without running the agent (e.g. agent homed on another machine).
    if (!result.turnOutcome && result.messages === undefined) {
      return
    }

    // Superseded turn: never emit a tool-calls-only fallback for the cancelled turn.
    // Either replay the superseding ask on this same stream or exit quietly.
    if (result.turnOutcome === "superseded") {
      callbacks.stopTimers()
      callbacks.onClearText()
      result.heldNoticeDelivery?.release()
      const supersedingIndex = drainedSteeringFollowUps
        .map((followUp) => followUp.effect)
        .lastIndexOf("clear_and_supersede")
      if (supersedingIndex < 0) {
        return
      }
      // A session reset must not carry the old feedback binding into its replay.
      feedbackReply = null
      const supersedingFollowUp = drainedSteeringFollowUps[supersedingIndex]
      const replayTail = drainedSteeringFollowUps
        .slice(supersedingIndex + 1)
        .map((followUp) => followUp.text.trim())
        .filter((followUpText) => followUpText.length > 0)
        .join("\n")

      if (replayTail) {
        currentText = replayTail
        continue
      }

      if (handleTeamsSlashCommand(supersedingFollowUp.text, createTeamsCommandRegistry(), friendId, conversationId, stream, false)) {
        return
      }

      currentText = supersedingFollowUp.text
      continue
    }

    // Flush any remaining accumulated text at end of turn. The held notices are settled only once this reached the
    // person with a reply that the transport acknowledged; anything less puts them back.
    const suppressEmptyFallback = Boolean(result.turnOutcome && SILENT_TURN_OUTCOMES.has(result.turnOutcome))
    let delivered = false
    try {
      await callbacks.flush(suppressEmptyFallback ? { suppressEmptyFallback: true } : undefined)
      const finalReply = result.messages?.findLast((message) => message.role === "assistant")
      const replyText = typeof finalReply?.content === "string" ? finalReply.content.trim() : ""
      delivered = callbacks.deliveryState() === "confirmed" && replyText.length > 0
    } finally {
      if (delivered) result.heldNoticeDelivery?.confirm()
      else result.heldNoticeDelivery?.release()
    }

    // After the agent loop, check if any tool returned AUTH_REQUIRED and trigger signin.
    // This must happen after the stream is done so the OAuth card renders properly.
    if (teamsContext && result.messages) {
      const allContent = result.messages.map(m => typeof m.content === "string" ? m.content : "").join("\n")
      if (allContent.includes("AUTH_REQUIRED:graph") && teamsContext.graphConnectionName) await teamsContext.signin(teamsContext.graphConnectionName)
      if (allContent.includes("AUTH_REQUIRED:ado") && teamsContext.adoConnectionName) await teamsContext.signin(teamsContext.adoConnectionName)
      if (allContent.includes("AUTH_REQUIRED:github") && teamsContext.githubConnectionName) await teamsContext.signin(teamsContext.githubConnectionName)
    }

    return
  }
  } finally {
    callbacks.stopTimers()
  }
  })
  } catch (error) {
    if (error instanceof SessionTurnBusyError || (error instanceof Error && error.name === "SessionTurnBusyError")) {
      reportTeamsRequest("failed", conversationId, teamsContext, { traceId, reason: "lease_busy" })
      if (!reactionOverrides?.quietWhenBusy) await stream.emit("this conversation is busy finishing another turn; please try again")
      return "busy"
    }
    reportTeamsRequest("failed", conversationId, teamsContext, { traceId, reason: "turn_failed" })
    throw error
  }
}

// Internal port for the secondary bot App (not exposed externally).
// The primary app proxies /api/messages-secondary → localhost:SECONDARY_PORT/api/messages.
const SECONDARY_INTERNAL_PORT = 3979

// Collect all unique OAuth connection names across top-level config and tenant overrides.
/* v8 ignore start -- runtime Teams SDK config; no unit-testable surface @preserve */
function allOAuthConnectionNames(): string[] {
  const oauthConfig = getOAuthConfig()
  const names = new Set<string>()
  if (oauthConfig.graphConnectionName) names.add(oauthConfig.graphConnectionName)
  if (oauthConfig.adoConnectionName) names.add(oauthConfig.adoConnectionName)
  if (oauthConfig.githubConnectionName) names.add(oauthConfig.githubConnectionName)
  if (oauthConfig.tenantOverrides) {
    for (const ov of Object.values(oauthConfig.tenantOverrides)) {
      if (ov.graphConnectionName) names.add(ov.graphConnectionName)
      if (ov.adoConnectionName) names.add(ov.adoConnectionName)
      if (ov.githubConnectionName) names.add(ov.githubConnectionName)
    }
  }
  return [...names]
}

// Create an App instance from a TeamsConfig. Returns { app, mode }.
function createBotApp(teamsConfig: { clientId: string, clientSecret: string, tenantId: string, managedIdentityClientId: string }): { app: InstanceType<typeof App>, mode: string } {
  const mentionStripping = { activity: { mentions: { stripText: true as const } } }
  const oauthConfig = getOAuthConfig()

  if (teamsConfig.clientId && teamsConfig.clientSecret) {
    return {
      app: new App({
        clientId: teamsConfig.clientId,
        clientSecret: teamsConfig.clientSecret,
        tenantId: teamsConfig.tenantId,
        oauth: { defaultConnectionName: oauthConfig.graphConnectionName },
        ...mentionStripping,
        logger: createTeamsSdkLogger(),
      }),
      mode: "Bot Service (client secret)",
    }
  } else if (teamsConfig.clientId) {
    return {
      app: new App({
        clientId: teamsConfig.clientId,
        tenantId: teamsConfig.tenantId,
        ...(teamsConfig.managedIdentityClientId ? { managedIdentityClientId: teamsConfig.managedIdentityClientId } : {}),
        oauth: { defaultConnectionName: oauthConfig.graphConnectionName },
        ...mentionStripping,
        logger: createTeamsSdkLogger(),
      }),
      mode: "Bot Service (managed identity)",
    }
  } else {
    // With no credentials the Teams SDK validates no sender, so anyone who can reach the port can
    // talk to the agent. That is only acceptable when a developer asks for it on their own machine.
    if (process.env.OURO_TEAMS_DEVTOOLS !== "1") {
      throw new Error("Teams bot credentials are missing (teams.clientId), so the Teams sense will not start: without them it would accept messages from anyone. Run `ouro connect teams`, or set OURO_TEAMS_DEVTOOLS=1 for local development with no real bot.")
    }
    return {
      app: new App({
        plugins: [new DevtoolsPlugin()],
        ...mentionStripping,
        logger: createTeamsSdkLogger(),
      }),
      mode: "DevtoolsPlugin",
    }
  }
}
/* v8 ignore stop */

// Route the Teams SDK's own logger into nerves. Its stream reports why a reply was never
// finalized (no stream id, queue timeout, cancellation) only through this logger.
type SdkLogLevel = "error" | "warn" | "info" | "debug" | "trace"
export function createTeamsSdkLogger(name = "teams-sdk"): import("@microsoft/teams.common").ILogger {
  const verbose = /stream/i.test(name)
  const write = (level: SdkLogLevel, msg: unknown[]): void => {
    if ((level === "debug" || level === "trace" || level === "info") && !verbose) return
    emitNervesEvent({
      level: level === "error" ? "error" : level === "warn" ? "warn" : "info",
      component: "senses",
      event: "teams.sdk_log",
      message: `[${name}] ${msg.map((m) => (m instanceof Error ? m.message : typeof m === "string" ? m : JSON.stringify(m))).join(" ").slice(0, 300)}`,
      meta: { logger: name, sdkLevel: level },
    })
  }
  return {
    debug: (...m: unknown[]) => write("debug", m),
    info: (...m: unknown[]) => write("info", m),
    warn: (...m: unknown[]) => write("warn", m),
    error: (...m: unknown[]) => write("error", m),
    trace: (...m: unknown[]) => write("trace", m),
    log: (level: string, ...m: unknown[]) => write(level as SdkLogLevel, m),
    child: (child: string) => createTeamsSdkLogger(`${name}/${child}`),
  }
}

// Register message, verify-state, and error handlers on an App instance.
// eslint-disable-next-line @typescript-eslint/no-explicit-any
function registerBotHandlers(app: InstanceType<typeof App> & { id?: string; api?: any }, label: string): { replayPending: () => Promise<void> } {
  const connectionNames = allOAuthConnectionNames()

  // Override default OAuth verify-state handler.  The SDK's built-in handler
  // uses a single defaultConnectionName, which breaks multi-connection setups
  // (graph + ado + github).  The verifyState activity only carries a `state`
  // code with no connectionName, so we try each configured connection until
  // one succeeds.
  app.on("signin.verify-state", (async (ctx: any) => {
    const { api, activity } = ctx
    if (!activity.value?.state) return { status: 404 }
    for (const cn of connectionNames) {
      try {
        await api.users.token.get({
          channelId: activity.channelId,
          userId: activity.from.id,
          connectionName: cn,
          code: activity.value.state,
        })
        emitNervesEvent({ level: "info", event: "channel.verify_state", component: "channels", message: `[${label}] verify-state succeeded for connection "${cn}"`, meta: { connectionName: cn } })
        return { status: 200 }
      } catch { /* try next */ }
    }
    emitNervesEvent({ level: "warn", event: "channel.verify_state", component: "channels", message: `[${label}] verify-state failed for all connections`, meta: {} })
    return { status: 412 }
  }) as any)

  // Edits, reactions and the thumbs feedback all reach the agent as a turn about an earlier message.
  // A reaction runs with isReactionSignal: the agent sees it and decides whether to answer.
  /* v8 ignore start -- Teams SDK activity handlers; require live SDK context @preserve */
  const runInteractionTurn = async (ctx: any, syntheticText: string, isReactionSignal: boolean): Promise<void> => {
    const { stream, activity } = ctx
    const convId = activity.conversation?.id || "unknown"
    await coordinateTeamsTurn(convId, syntheticText, {
      aadObjectId: activity.from?.aadObjectId, userId: activity.from?.id,
      tenantId: activity.conversation?.tenantId, replyToId: activity.replyToId,
    }, async () => {
    // A turn about a reaction or edit has no journal entry of its own, but a message it takes in as steering shares
    // its outcome, so its sends are noted for that message.
    const turnKey = teamsTurnKey(convId)
    const inbound = teamsTurnInbound(teamsInboundJournal)
    activeTeamsInbound.set(turnKey, inbound)
    try {
      const teamsContext: TeamsMessageContext = {
        replyToId: activity.replyToId,
        signin: async () => undefined,
        isGroupChat: teamsIsGroupChat(activity.conversation?.conversationType),
        aadObjectId: activity.from?.aadObjectId,
        tenantId: activity.conversation?.tenantId,
        displayName: activity.from?.name,
        inbound,
      }

      const noted = async (text: string, send: () => unknown): Promise<void> => {
        inbound.noteSpoke(turnSpoke("speak", text))
        try {
          await send()
          inbound.noteSent(true)
        } catch (error) {
          inbound.noteSent(false)
          throw error
        }
      }
      const ctxSend = (t: string) => {
        const sending = noted(t, async () => noteTeamsSentMessage(convId, await ctx.send({ type: "message", text: t, replyToId: activity.replyToId, entities: aiLabelEntities() as Entity[], channelData: { feedbackLoopEnabled: true } }), t))
        inbound.track(sending)
        return sending
      }
      const notedStream: TeamsStream = {
        advisoryTyping: true,
        // The SDK stream queues an emit and returns at once, so the hand-off is what is counted.
        emit: (value) => {
          inbound.noteSpoke(turnSpoke("speak", typeof value === "string" ? value : typeof value.text === "string" ? value.text : null))
          stream.emit(value)
          inbound.noteSent(true)
        },
        // Plain typing never opens an HttpStream informative bubble that Teams would show as stopped if no text follows.
        update: async () => {
          try {
            await ctx.send({ type: "typing" })
          } catch (error) {
            emitNervesEvent({
              level: "warn", component: "channels", event: "channel.teams_typing_failed",
              message: "Teams rejected an advisory typing update; the reply is still pending",
              meta: { conversationId: convId, inboundActivityId: activity.id,
                error: error instanceof Error ? error.message : String(error) },
            })
          }
        },
        close: () => stream.close(),
      }
      await handleTeamsMessage(syntheticText, notedStream, convId, teamsContext, ctxSend, isReactionSignal ? { isReactionSignal: true, suppressEmptyStreamMessage: true } : {})
      await inbound.finish()
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : String(err)
      settleFailedTeamsTurn(inbound, msg)
      emitNervesEvent({ level: "error", event: "channel.feedback_handler_error", component: "channels", message: msg.slice(0, 200), meta: { conversationId: convId } })
    } finally {
      if (activeTeamsInbound.get(turnKey) === inbound) activeTeamsInbound.delete(turnKey)
    }
    })
  }

  // SDK routes message/submitAction with actionName "feedback" to this event.
  app.on("message.submit.feedback" as any, async (ctx: any) => {
    const reaction = ctx.activity.value?.actionValue?.reaction
    // Validate payload — graceful no-op for malformed invocations
    if (ctx.activity.value?.actionName !== "feedback" || !reaction) return undefined
    await runInteractionTurn(ctx, buildFeedbackSyntheticText(reaction, ctx.activity.value?.actionValue?.feedback), true)
    return undefined
  })

  app.on("messageReaction" as any, async (ctx: any) => {
    const text = await resolveTeamsReactionText(ctx.activity)
    if (text) await runInteractionTurn(ctx, text, true)
    return undefined
  })

  app.on("messageUpdate" as any, async (ctx: any) => {
    // Teams also sends an update when a message is undeleted; only an edit carries new words.
    if (ctx.activity.channelData?.eventType !== "editMessage" || !ctx.activity.text) return undefined
    await runInteractionTurn(ctx, buildEditSyntheticText(ctx.activity.text), false)
    return undefined
  })
  /* v8 ignore stop */

  // Handle bot install — send welcome Adaptive Card with prompt starters.
  /* v8 ignore start -- Teams SDK install handler; requires live SDK context @preserve */
  app.on("install.add" as any, async (ctx: any) => {
    try {
      const card = buildWelcomeCard()
      await ctx.send({
        type: "message",
        attachments: [{
          contentType: "application/vnd.microsoft.card.adaptive",
          content: card,
        }],
        entities: aiLabelEntities() as Entity[],
        channelData: { feedbackLoopEnabled: true },
      })
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : String(err)
      emitNervesEvent({ level: "error", event: "channel.welcome_handler_error", component: "channels", message: msg.slice(0, 200), meta: {} })
    }
    return undefined
  })
  /* v8 ignore stop */

  // Replies go out one awaited send at a time. HttpStream queues void emits and retries unknown HTTP failures
  // internally; the SDK's single-attempt send avoids that hidden retry loop.
  const teamsReplyTransport = (
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    send: (activity: any) => Promise<unknown>,
    inboundActivityId: string | undefined,
    convId: string,
    requestContext: Parameters<typeof reportTeamsRequest>[2],
    inbound: () => TeamsTurnInbound,
  ): { sendText: (text: string) => Promise<void>; stream: TeamsStream } => {
    const sendText = (text: string): Promise<void> => {
      // Noted before it reaches Teams, so a replay after a crash never sends it again.
      inbound().noteSpoke(turnSpoke("speak", text))
      const sending = deliverText(text)
      inbound().track(sending)
      return sending
    }
    const deliverText = async (text: string) => {
      try {
        const receipt = await send({ type: "message", text, replyToId: inboundActivityId, entities: aiLabelEntities() as Entity[], channelData: { feedbackLoopEnabled: true } })
        inbound().noteSent(true)
        noteTeamsSentMessage(convId, receipt, text)
        const messageId = receipt && typeof receipt === "object" && "id" in receipt && typeof receipt.id === "string" ? receipt.id : undefined
        reportTeamsRequest(messageId ? "replied" : "reply_emitted", convId, requestContext, { delivery: messageId ? "accepted" : "unconfirmed", ...(messageId ? { outboundActivityId: messageId } : {}) })
      } catch (error) {
        inbound().noteSent(false)
        reportTeamsRequest("failed", convId, requestContext, { reason: "send_unknown" })
        throw error
      }
    }
    // HttpStream queues void emits and retries unknown HTTP failures internally.
    // Use the SDK's single-attempt, awaitable send instead of that hidden retry loop.
    const stream: TeamsStream = {
      advisoryTyping: true,
      emit: value => sendText(typeof value === "string" ? value : value.text),
      update: async () => {
        try {
          await send({ type: "typing" })
        } catch (error) {
          emitNervesEvent({
            level: "warn", component: "channels", event: "channel.teams_typing_failed",
            message: "Teams rejected an advisory typing update; the reply is still pending",
            meta: { conversationId: convId, inboundActivityId: inboundActivityId,
              error: error instanceof Error ? error.message : String(error) },
          })
        }
      },
      close: async () => undefined,
    }
    return { sendText, stream }
  }

  // One admitted message's turn: a live activity's, or the replay of one whose process died before it finished.
  const runAdmittedTeamsMessage = async (turn: AdmittedTeamsTurn): Promise<void> => {
    const { activity, api, signin, text, convId, userId, channelId, sendText, stream, requestContext, inbound, inboundId } = turn
    const turnKey = teamsTurnKey(convId)
    try {
      // 0 means another turn already recorded its outcome, such as a second replay of it in this process.
      if (inboundId && teamsInboundJournal().beginAttempt(inboundId) === 0) {
        emitNervesEvent({ component: "senses", event: "senses.teams_inbound_already_settled",
          message: "a Teams message already has its outcome, so its turn is not run again",
          meta: { conversationId: convId, inboundActivityId: activity.id } })
        return
      }
      activeTeamsInbound.set(turnKey, inbound)
      // Resolve OAuth connection names for this user's tenant (supports per-tenant overrides).
      const tenantId = activity.conversation?.tenantId
      const tenantOAuth = resolveOAuthForTenant(tenantId)

      // Fetch tokens for both OAuth connections independently.
      // Failures are silently caught -- the tool handler will request signin if needed.
      let graphToken: string | undefined
      let adoToken: string | undefined
      let githubToken: string | undefined
      try {
        const graphRes = await api.users.token.get({ userId, connectionName: tenantOAuth.graphConnectionName, channelId })
        graphToken = graphRes?.token
      } catch { /* no token yet — tool handler will trigger signin */ }
      try {
        const adoRes = await api.users.token.get({ userId, connectionName: tenantOAuth.adoConnectionName, channelId })
        adoToken = adoRes?.token
      } catch { /* no token yet — tool handler will trigger signin */ }
      try {
        const githubRes = await api.users.token.get({ userId, connectionName: tenantOAuth.githubConnectionName, channelId })
        githubToken = githubRes?.token
      } catch { /* no token yet — tool handler will trigger signin */ }
      emitNervesEvent({ level: "info", event: "channel.token_status", component: "channels", message: "oauth token availability", meta: { graph: !!graphToken, ado: !!adoToken, github: !!githubToken, tenantId } })
      const unavailableEntries = ([["graph", tenantOAuth.graphConnectionName], ["ado", tenantOAuth.adoConnectionName], ["github", tenantOAuth.githubConnectionName]] as const)
        .map(([service, cn]) => [service, oauthSigninUnavailableReason(cn)] as const)
        .filter((entry): entry is readonly [typeof entry[0], string] => entry[1] !== undefined)
      const oauthUnavailable = unavailableEntries.length > 0 ? Object.fromEntries(unavailableEntries) : undefined

      const teamsContext: TeamsMessageContext = {
        inboundActivityId: activity.id,
        replyToId: activity.replyToId,
        isGroupChat: teamsIsGroupChat(activity.conversation?.conversationType),
        quotedReply: parseTeamsQuotedReply(activity.attachments, { botId: activity.recipient?.id ?? app.id, userId }),
        graphToken,
        adoToken,
        githubToken,
        ...(oauthUnavailable ? { oauthUnavailable } : {}),
        signin: async (cn: string) => {
          // Already known not to start: don't send the person another card that can't appear.
          if (oauthSigninUnavailableReason(cn) || !signin) return undefined
          // A sign-in can send the person a card, so it counts as having spoken. Noted outside the try: a failed
          // write is not a failed sign-in.
          inbound.noteSpoke(turnSpoke("signin", null))
          try {
            const result = await signin({ connectionName: cn })
            emitNervesEvent({ level: "info", event: "channel.signin_result", component: "channels", message: `signin(${cn}): ${result ? "token received" : "no token"}`, meta: { connectionName: cn, hasToken: !!result } })
            return result
          } catch (e: unknown) {
            const msg = e instanceof Error ? e.message : String(e)
            emitNervesEvent({ level: "error", event: "channel.signin_error", component: "channels", message: `signin(${cn}) failed`, meta: { connectionName: cn, reason: msg.slice(0, 100) } })
            const reason = recordOAuthSigninFailure(cn, e)
            const service = Object.entries(tenantOAuth).find(([, name]) => name === cn)?.[0]?.replace(/ConnectionName$/, "") ?? cn
            try { await sendText(oauthSigninUnavailableNotice(service, reason)) } catch { /* the failure is already logged */ }
            return undefined
          }
        },
        aadObjectId: activity.from?.aadObjectId,
        tenantId: activity.conversation?.tenantId,
        displayName: activity.from?.name,
        graphConnectionName: tenantOAuth.graphConnectionName,
        adoConnectionName: tenantOAuth.adoConnectionName,
        githubConnectionName: tenantOAuth.githubConnectionName,
        /* v8 ignore next -- bot API availability branch; requires live SDK context @preserve */
        botApi: app.id && api ? { id: app.id, conversations: api.conversations } : undefined,
        inbound,
        teamsSendImage: createTeamsImageSender((message) => turn.send(message), activity.id, aiLabelEntities() as Entity[]),
      }

      const agentName = getAgentName()
      const inboundText = await teamsInboundText(text, {
        agentName,
        agentRoot: getAgentRoot(agentName),
        attachments: activity.attachments,
        /* v8 ignore next -- live SDK token manager; ingestTeamsAttachments tests cover the token use @preserve */
        getBotToken: async () => (await app.tokenManager.getBotToken())?.toString(),
      })
      const status = await handleTeamsMessage(inboundText, stream, convId, teamsContext, sendText, turn.replay ? { quietWhenBusy: true } : undefined)
      if (status !== "busy") await inbound.finish()
      else if (turn.replay) {
        // Another live process is running a turn here; this message waits for a later start, its try given back.
        teamsInboundJournal().refundAttempt(inboundId!)
        emitNervesEvent({ level: "warn", component: "senses", event: "senses.teams_inbound_replay_deferred",
          message: "a replayed Teams message found its conversation busy and waits for the next start",
          meta: { conversationId: convId, inboundActivityId: activity.id } })
      } else inbound.settle("failed", "the conversation was busy finishing another turn")
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : String(err)
      // Recorded first: reporting the failure can itself fail.
      settleFailedTeamsTurn(inbound, msg)
      reportTeamsRequest("failed", convId, requestContext, { reason: "handler_failed" })
      emitNervesEvent({ level: "error", event: "channel.handler_error", component: "channels", message: msg.slice(0, 200), meta: { conversationId: convId, inboundActivityId: activity.id, botId: app.id } })
    } finally {
      if (activeTeamsInbound.get(turnKey) === inbound) activeTeamsInbound.delete(turnKey)
    }
  }

  app.on("message", async (ctx) => {
    const { activity, api, signin } = ctx
    const text = activity.text || ""
    const convId = activity.conversation?.id || "unknown"
    const turnKey = teamsTurnKey(convId)
    const userId = activity.from?.id || ""
    const channelId = activity.channelId || "msteams"
    const requestContext = {
      inboundActivityId: activity.id, tenantId: activity.conversation?.tenantId,
      botApi: app.id && api ? { id: app.id, conversations: api.conversations } : undefined,
    }
    // Replaced by the message's own entries once it is journaled; a message that cannot be has none.
    let turnInbound = teamsTurnInbound(teamsInboundJournal)
    let inboundId: string | undefined
    const { sendText, stream } = teamsReplyTransport(value => ctx.send(value), activity.id, convId, requestContext, () => turnInbound)
    const settleUnfinished = (error: unknown): void => settleFailedTeamsTurn(turnInbound, error)

    emitNervesEvent({ level: "info", event: "channel.message_received", component: "channels", message: `[${label}] incoming teams message`, meta: { stage: "received", inboundActivityId: activity.id, botId: app.id, tenantId: requestContext.tenantId, userId: userId.slice(0, 12), conversationId: convId } })

    let work: Promise<void> | undefined
    await _turnCoordinator.withTurnLock(teamsAdmissionKey(convId), async () => {
    try {
      if (process.env.OURO_TEAMS_DEVTOOLS !== "1" && [
        app.id, activity.id, activity.channelId, activity.conversation?.id,
        activity.conversation?.tenantId, activity.from?.aadObjectId || activity.from?.id,
      ].some(value => typeof value !== "string" || !value.trim())) {
        throw new SessionTransactionError("Teams activity identity is incomplete")
      }
      if (activity.id) {
        const store = getFriendStore()
        const identity = await new FriendResolver(store, {
          provider: activity.from?.aadObjectId ? "aad" : "teams-conversation",
          externalId: activity.from?.aadObjectId || convId,
          tenantId: activity.conversation?.tenantId,
          displayName: activity.from?.name || "Unknown",
          channel: "teams",
        }).resolve()
        const admission = admitSessionActivity(sessionPath(identity.friend.id, "teams", convId), {
          namespace: JSON.stringify(["teams.message", channelId, app.id?.toLowerCase() ?? null,
            activity.conversation?.tenantId?.toLowerCase() ?? null,
            activity.from?.aadObjectId?.toLowerCase() || userId, convId]),
          activityId: activity.id,
          payloadDigest: createHash("sha256").update(JSON.stringify([text, activity.replyToId ?? null])).digest("hex"),
        })
        if (admission.state === "duplicate") {
          reportTeamsRequest("duplicate_held", convId, requestContext, { receiptId: admission.receiptId, outcome: "not_replayed" })
          return
        }
        // Written before the turn, so a process that dies mid-turn leaves it for the next one to answer or fail.
        try {
          const journal = teamsInboundJournal()
          journal.record(admission.receiptId, {
            label, activityId: activity.id, conversationId: convId, conversationType: activity.conversation?.conversationType as string | undefined,
            text, replyToId: activity.replyToId, userId, aadObjectId: activity.from?.aadObjectId,
            tenantId: activity.conversation?.tenantId, displayName: activity.from?.name, channelId: String(channelId),
            attachments: activity.attachments as TeamsActivityAttachment[] | undefined,
          })
          inboundId = admission.receiptId
          turnInbound = teamsTurnInbound(() => journal, inboundId)
        } catch (error) {
          // The admission already holds Teams' redelivery, so the message is answered now rather than lost; only a
          // crash during this turn goes unrecorded.
          emitNervesEvent({ level: "error", component: "senses", event: "senses.teams_inbound_record_failed",
            message: "could not journal an admitted Teams message; answering it without crash recovery",
            meta: { conversationId: convId, inboundActivityId: activity.id, error: String(error) } })
        }
      }
      reportTeamsRequest("admitted", convId, requestContext)
    } catch (error) {
      settleUnfinished(error)
      reportTeamsRequest("failed", convId, requestContext, { reason: "activity_admission_failed" })
      emitNervesEvent({
        level: "error", component: "channels", event: "channel.activity_admission_error",
        message: "Teams activity was not safely admitted; no new turn or steering was started",
        meta: { conversationId: convId, inboundActivityId: activity.id, reason: "activity_admission_failed" },
      })
      throw error
    }

    const commandRegistry = createTeamsCommandRegistry()
    const parsedSlashCommand = parseSlashCommand(text)
    // A command that throws, such as /new while a turn holds the session, has failed; it is never replayed.
    if (parsedSlashCommand) {
      try {
        const dispatchResult = commandRegistry.dispatch(parsedSlashCommand.command, { channel: "teams" })
        if (dispatchResult.handled && dispatchResult.result) {
          if (dispatchResult.result.action === "response") {
            await stream.emit(dispatchResult.result.message || "")
            await turnInbound.finish()
            return
          }
          if (dispatchResult.result.action === "new") {
            const commandStore = getFriendStore()
            const commandProvider = activity.from?.aadObjectId ? "aad" as const : "teams-conversation" as const
            const commandExternalId = activity.from?.aadObjectId || convId
            const commandResolver = new FriendResolver(commandStore, {
              provider: commandProvider,
              externalId: commandExternalId,
              tenantId: activity.conversation?.tenantId,
              displayName: activity.from?.name || "Unknown",
              channel: "teams",
            })
            const commandContext = await commandResolver.resolve()
            deleteSession(sessionPath(commandContext.friend.id, "teams", convId))
            await stream.emit("session cleared")
            await turnInbound.finish()
            if (_turnCoordinator.isTurnActive(turnKey)) {
              _turnCoordinator.enqueueFollowUp(turnKey, {
                conversationId: convId,
                text,
                receivedAt: Date.now(),
                effect: "clear_and_supersede",
              })
            }
            return
          }
        }
      } catch (error) {
        settleUnfinished(error)
        throw error
      }
    }

    work = coordinateTeamsTurn(convId, text, {
      aadObjectId: activity.from?.aadObjectId, userId, tenantId: activity.conversation?.tenantId,
      replyToId: activity.replyToId, inboundId,
    }, () => runAdmittedTeamsMessage({
      activity, api, signin, send: value => ctx.send(value), text, convId, userId, channelId, sendText, stream,
      requestContext, inbound: turnInbound, inboundId,
    }))
    })
    await work
  })

  app.event("error", ({ error }: { error: unknown }) => {
    const msg = error instanceof Error ? error.message : String(error)
    emitNervesEvent({ level: "error", event: "channel.app_error", component: "channels", message: `[${label}] ${msg}`, meta: { botId: app.id, label } })
  })

  // Messages a dead process admitted but never answered: each is answered with a proactive send into its own
  // conversation, or, when part of a reply already went out or its tries are used up, recorded as failed.
  const replayPending = async (): Promise<void> => {
    try {
      const journal = teamsInboundJournal()
      for (const entry of journal.pending()) {
        if (entry.payload.label !== label) continue
        const decision = teamsReplayDecision(entry, isTeamsCommand)
        if (decision.action === "fail") {
          journal.settle(entry.id, "failed", decision.detail)
          emitNervesEvent({ level: "warn", component: "senses", event: "senses.teams_inbound_not_replayed",
            message: "recorded a Teams message whose turn never finished as failed instead of running it again",
            meta: { inboundActivityId: entry.payload.activityId, conversationId: entry.payload.conversationId, attempts: entry.attempts, detail: decision.detail } })
          continue
        }
        const payload = entry.payload
        const convId = payload.conversationId
        const activity: TeamsInboundActivity = {
          id: payload.activityId, text: payload.text, replyToId: payload.replyToId, channelId: payload.channelId as ChannelID,
          attachments: payload.attachments as IMessageActivity["attachments"],
          conversation: { id: convId, tenantId: payload.tenantId, conversationType: payload.conversationType as IMessageActivity["conversation"]["conversationType"] },
          from: { id: payload.userId, aadObjectId: payload.aadObjectId, name: payload.displayName },
          recipient: { id: app.id },
        }
        const requestContext = {
          inboundActivityId: payload.activityId, tenantId: payload.tenantId,
          // A replay sends with app.send, which already needs the app's id.
          botApi: { id: app.id!, conversations: app.api.conversations },
        }
        const inbound = teamsTurnInbound(() => journal, entry.id)
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        const send = (value: any) => app.send(convId, value)
        const { sendText, stream } = teamsReplyTransport(send, payload.activityId, convId, requestContext, () => inbound)
        emitNervesEvent({ component: "senses", event: "senses.teams_inbound_replayed",
          message: "answering a Teams message whose turn a dead process never finished",
          meta: { inboundActivityId: payload.activityId, conversationId: convId, attempts: entry.attempts } })
        await coordinateTeamsTurn(convId, payload.text, {
          aadObjectId: payload.aadObjectId, userId: payload.userId, tenantId: payload.tenantId, replyToId: payload.replyToId, inboundId: entry.id,
        }, () => runAdmittedTeamsMessage({
          activity, api: app.api, send, text: payload.text, convId, userId: payload.userId,
          channelId: payload.channelId as ChannelID, sendText, stream, requestContext, inbound, inboundId: entry.id, replay: true,
        }))
      }
    } catch (error) {
      emitNervesEvent({ level: "error", component: "senses", event: "senses.teams_inbound_replay_failed",
        message: "could not finish answering Teams messages a dead process left; the next start tries again",
        meta: { label, error: String(error) } })
    }
  }
  return { replayPending }
}

export interface TeamsDrainAndSendResult {
  sent: number
  skipped: number
  failed: number
}

export interface TeamsBotApi {
  id: string
  conversations: unknown
}

export interface ProactiveTeamsSessionSendParams {
  friendId: string
  sessionKey: string
  text: string
  /** "plain" asks Teams not to read the text as markdown, for text that carries untrusted fields. */
  textFormat?: "plain"
  /** Request transport receipts without changing the historical result shape for other callers. */
  captureReceipt?: boolean
  intent?: "generic_outreach" | "explicit_cross_chat"
  authorizingSession?: {
    friendId: string
    channel: string
    key: string
    trustLevel?: string
  }
  /** Identifies this delivery when it is saved into the conversation's session; one is generated per send when absent. */
  deliveryId?: string
  /** Who is sending, for the `[you sent this via ...]` prefix the saved message carries. Defaults to `proactive`. */
  origin?: OutboundOrigin
}

export interface ProactiveTeamsSessionSendResult {
  delivered: boolean
  reason?: "friend_not_found" | "trust_skip" | "missing_target" | "send_error" | "internal_content_blocked"
  /** Set with `delivered: true` when the notice guard dropped or held the send on purpose. */
  suppressed?: "duplicate" | "backoff" | "paused"
  delivery?: {
    state: "accepted" | "not_sent" | "unknown"
    conversationId?: string
    messageId?: string
  }
}

interface ProactiveTeamsSessionSendDeps {
  botApi: TeamsBotApi
  store?: FriendStore
  createFriendStore?: () => FriendStore
  agentRoot?: string
}

function resolveProactiveAgentRoot(deps: ProactiveTeamsSessionSendDeps): string | null {
  if (deps.agentRoot) return deps.agentRoot
  try {
    return getAgentRoot()
  } catch {
    return null
  }
}

function resolveProactiveAgentName(deps: ProactiveTeamsSessionSendDeps): string {
  return deps.agentRoot ? path.basename(deps.agentRoot, ".ouro") : getAgentName()
}

function findAadObjectId(friend: FriendRecord): { aadObjectId: string; tenantId?: string } | undefined {
  for (const ext of friend.externalIds) {
    if (ext.provider === "aad" && !ext.externalId.startsWith("group:")) {
      return { aadObjectId: ext.externalId, tenantId: ext.tenantId }
    }
  }
  return undefined
}

function resolveTeamsFriendStore(deps: ProactiveTeamsSessionSendDeps): FriendStore {
  return deps.store
    ?? deps.createFriendStore?.()
    ?? new FileFriendStore(path.join(deps.agentRoot ?? getAgentRoot(), "friends"))
}

function getTeamsConversations(botApi: TeamsBotApi): {
  create(params: Record<string, unknown>): Promise<{ id: string }>
  activities(conversationId: string): { create(params: Record<string, unknown>): Promise<unknown> }
} {
  return botApi.conversations as {
    create(params: Record<string, unknown>): Promise<{ id: string }>
    activities(conversationId: string): { create(params: Record<string, unknown>): Promise<unknown> }
  }
}

// A transient gateway error on creating the 1:1 conversation is retried once. A message post is never retried: a
// gateway error can follow a post that already landed.
const TRANSIENT_RETRY_DELAY_MS = 1_000

function errorStatus(error: unknown): number | undefined {
  if (!error || typeof error !== "object") return undefined
  if ("statusCode" in error && typeof error.statusCode === "number") return error.statusCode
  if ("status" in error && typeof error.status === "number") return error.status
  return undefined
}

async function createProactiveConversation(
  conversations: ReturnType<typeof getTeamsConversations>,
  params: Record<string, unknown>,
): Promise<{ id: string }> {
  try {
    return await conversations.create(params)
  } catch (error) {
    const status = errorStatus(error)
    if (status === undefined || status < 500 || status > 504) throw error
    await new Promise((resolve) => setTimeout(resolve, TRANSIENT_RETRY_DELAY_MS))
    return conversations.create(params)
  }
}

function hasExplicitCrossChatAuthorization(params: ProactiveTeamsSessionSendParams): boolean {
  return params.intent === "explicit_cross_chat"
    && TRUSTED_LEVELS.has((params.authorizingSession?.trustLevel as any) ?? "stranger")
}

export async function sendProactiveTeamsMessageToSession(
  params: ProactiveTeamsSessionSendParams,
  deps: ProactiveTeamsSessionSendDeps,
): Promise<ProactiveTeamsSessionSendResult> {
  const store = resolveTeamsFriendStore(deps)
  const conversations = getTeamsConversations(deps.botApi)

  let friend: FriendRecord | null
  try {
    friend = await store.get(params.friendId)
  } catch {
    friend = null
  }

  if (!friend) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.teams_proactive_no_friend",
      message: "proactive send skipped: friend not found",
      meta: { friendId: params.friendId, sessionKey: params.sessionKey },
    })
    return { delivered: false, reason: "friend_not_found" }
  }

  if (!hasExplicitCrossChatAuthorization(params) && !TRUSTED_LEVELS.has(friend.trustLevel ?? "stranger")) {
    emitNervesEvent({
      component: "senses",
      event: "senses.teams_proactive_trust_skip",
      message: "proactive send skipped: trust level not allowed",
      meta: {
        friendId: params.friendId,
        trustLevel: friend.trustLevel ?? "unknown",
        intent: params.intent ?? "generic_outreach",
        authorizingTrustLevel: params.authorizingSession?.trustLevel ?? null,
      },
    })
    return { delivered: false, reason: "trust_skip" }
  }

  const aadInfo = findAadObjectId(friend)
  if (!aadInfo) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.teams_proactive_no_aad_id",
      message: "proactive send skipped: no AAD object ID found",
      meta: { friendId: params.friendId, sessionKey: params.sessionKey },
    })
    return { delivered: false, reason: "missing_target" }
  }

  const internalContentBlockReason = getProactiveInternalContentBlockReason(params.text)
  if (internalContentBlockReason) {
    emitProactiveInternalContentBlocked({
      friendId: params.friendId,
      sessionKey: params.sessionKey,
      reason: internalContentBlockReason,
      source: "session_send",
    })
        if (isHeldForReturnReason(internalContentBlockReason)) {
      try {
        holdNoticeForReturn(resolveProactiveAgentName(deps), params.friendId, params.text)
      } catch {
        return { delivered: false, reason: "send_error" }
      }
    }
    return { delivered: false, reason: "internal_content_blocked" }
  }

  const guardRoot = resolveProactiveAgentRoot(deps)
  if (guardRoot) {
    const notice = evaluateOutboundNotice({ agentRoot: guardRoot, channel: `teams:${params.friendId}`, text: params.text })
    if (notice.action !== "send") {
      if (notice.action === "hold") {
        try { holdNoticeForReturn(resolveProactiveAgentName(deps), params.friendId, params.text) } catch { return { delivered: false, reason: "send_error" } }
      }
      return { delivered: true, suppressed: notice.action === "hold" ? "paused" : notice.reason }
    }
    params = { ...params, text: notice.text }
  }

  let conversationId: string | undefined
  let activityAttempted = false
  let step: "conversation" | "activity" = "conversation"
  try {
    const conversation = await createProactiveConversation(conversations, {
      bot: { id: deps.botApi.id },
      members: [{ id: aadInfo.aadObjectId, role: "user", name: friend.name || aadInfo.aadObjectId }],
      tenantId: aadInfo.tenantId,
      isGroup: false,
    })
    conversationId = conversation.id
    activityAttempted = true
    step = "activity"
    const activity = await conversations.activities(conversation.id).create({
      type: "message",
      text: params.text,
      ...(params.textFormat ? { textFormat: params.textFormat } : {}),
    })

    emitNervesEvent({
      component: "senses",
      event: "senses.teams_proactive_sent",
      message: "proactive teams message sent",
      meta: { friendId: params.friendId, aadObjectId: aadInfo.aadObjectId, sessionKey: params.sessionKey },
    })
    const messageId = activity && typeof activity === "object" && "id" in activity && typeof activity.id === "string" ? activity.id : undefined
    noteTeamsSentMessage(conversation.id, activity, params.text)
    // Saved into the conversation it was sent into, so the friend's reply there carries it.
    const origin = params.origin ?? "proactive"
    // Recording never changes the result of a send that already went out.
    try {
      recordOutboundInSession({
        agentRoot: deps.agentRoot ?? getAgentRoot(), friendId: friend.id, channel: "teams", key: conversation.id, content: params.text, origin,
        deliveryId: params.deliveryId ?? `proactive:${randomUUID()}`, originLabel: OUTBOUND_ORIGIN_LABELS[origin],
      })
    } catch (error) {
      emitNervesEvent({ level: "warn", component: "senses", event: "senses.teams_proactive_record_error",
        message: "the Teams message was sent, but could not be saved into its conversation",
        meta: { friendId: friend.id, error: error instanceof Error ? error.message : String(error) } })
    }
    return {
      delivered: true,
      ...(params.captureReceipt ? { delivery: { state: "accepted" as const, conversationId, ...(messageId ? { messageId } : {}) } } : {}),
    }
  } catch (error) {
    const status = errorStatus(error)
    emitNervesEvent({
      level: "error",
      component: "senses",
      event: "senses.teams_proactive_send_error",
      message: "proactive teams send failed",
      meta: {
        friendId: params.friendId,
        aadObjectId: aadInfo.aadObjectId,
        sessionKey: params.sessionKey,
        step,
        ...(status !== undefined ? { status } : {}),
        reason: error instanceof Error ? error.message : String(error),
      },
    })
    const rejected = status !== undefined && status >= 400 && status < 500 && status !== 408 && status !== 409
    const state = !activityAttempted || rejected ? "not_sent" : "unknown"
    return {
      delivered: false, reason: "send_error",
      ...(params.captureReceipt ? { delivery: { state, ...(conversationId ? { conversationId } : {}) } } : {}),
    }
  }
}

function scanPendingTeamsFiles(pendingRoot: string): Array<{
  friendId: string
  key: string
  filePath: string
  content: string
}> {
  const results: Array<{ friendId: string; key: string; filePath: string; content: string }> = []

  let friendIds: string[]
  try {
    friendIds = fs.readdirSync(pendingRoot)
  } catch {
    return results
  }

  for (const friendId of friendIds) {
    const teamsDir = path.join(pendingRoot, friendId, "teams")
    let keys: string[]
    try {
      keys = fs.readdirSync(teamsDir)
    } catch {
      continue
    }

    for (const key of keys) {
      const keyDir = path.join(teamsDir, key)
      let files: string[]
      try {
        files = fs.readdirSync(keyDir)
      } catch {
        continue
      }

      for (const file of files.filter((f) => f.endsWith(".json")).sort()) {
        const filePath = path.join(keyDir, file)
        try {
          const content = fs.readFileSync(filePath, "utf-8")
          results.push({ friendId, key, filePath, content })
        } catch {
          // skip unreadable files
        }
      }
    }
  }

  return results
}

/** Matches the forwarded-outbox expiry in teams-outbox.ts. */
export const TEAMS_PENDING_MAX_AGE_MS = 6 * 60 * 60_000

export async function drainAndSendPendingTeams(
  store: FriendStore,
  botApi: TeamsBotApi,
  pendingRoot?: string,
): Promise<TeamsDrainAndSendResult> {
  const root = pendingRoot ?? path.join(getAgentRoot(), "state", "pending")

  const pendingFiles = scanPendingTeamsFiles(root)
  const result: TeamsDrainAndSendResult = { sent: 0, skipped: 0, failed: 0 }

  for (const { friendId, key, filePath, content } of pendingFiles) {
    // A pending message that has failed to send for hours is dead news; sending it now would replay it into the session.
    if (Date.now() - fs.statSync(filePath).mtimeMs > TEAMS_PENDING_MAX_AGE_MS) {
      result.skipped++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.teams_pending_expired",
        message: "dropped a pending Teams message too old to send",
        meta: { friendId },
      })
      continue
    }
    let parsed: { content?: string }
    try {
      parsed = JSON.parse(content) as { content?: string }
    } catch {
      result.failed++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      continue
    }

    const messageText = typeof parsed.content === "string" ? parsed.content : ""
    if (!messageText.trim()) {
      result.skipped++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      continue
    }

    const internalBlockReason = getProactiveInternalContentBlockReason(messageText)
    if (internalBlockReason) {
      if (isHeldForReturnReason(internalBlockReason)) {
        // The pending file is the only copy: it goes only once the notice is kept.
        try {
          holdNoticeForReturn(getAgentName(), friendId, messageText)
        } catch {
          result.failed++
          continue
        }
      }
      result.skipped++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      emitProactiveInternalContentBlocked({
        friendId,
        reason: internalBlockReason,
        source: "pending_drain",
      })
      if (isReturnToSenderReason(internalBlockReason)) {
        await returnHeldProactiveMessage({ agentName: getAgentName(), friendId, text: messageText, reason: internalBlockReason })
      }
      continue
    }

    const sendResult = await sendProactiveTeamsMessageToSession({
      friendId,
      sessionKey: key,
      text: messageText,
      intent: "generic_outreach",
      // Stable per file: a pending file that reappears (a restored checkout, a failed unlink) is recognised by the
      // session and not recorded into the conversation a second time.
      deliveryId: `pending:${createHash("sha256").update(path.relative(root, filePath)).digest("hex").slice(0, 32)}`,
    }, {
      botApi,
      store,
    })

    if (sendResult.delivered) {
      result.sent++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      continue
    }

    if (sendResult.reason === "friend_not_found" || sendResult.reason === "trust_skip" || sendResult.reason === "missing_target") {
      result.skipped++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      continue
    }

    result.failed++
  }

  if (result.sent > 0 || result.skipped > 0 || result.failed > 0) {
    emitNervesEvent({
      component: "senses",
      event: "senses.teams_proactive_drain_complete",
      message: "teams proactive drain complete",
      meta: { sent: result.sent, skipped: result.skipped, failed: result.failed },
    })
  }

  return result
}

// Start the Teams app in DevtoolsPlugin mode (local dev) or Bot Service mode (real Teams).
// Mode is determined by getTeamsConfig().clientId.
// Text is always accumulated in textBuffer and flushed periodically (chunked streaming).
//
// Dual-bot support: if teamsSecondary is configured with a clientId, a second App
// instance starts on an internal port and the primary app proxies requests from
// /api/messages-secondary to it. This lets a single App Service serve two bot
// registrations (e.g. one per tenant) without SDK modifications.
export function startTeamsApp(): void {
  const teamsConfig = getTeamsConfig()
  const { app, mode } = createBotApp(teamsConfig)
  const primary = registerBotHandlers(app, "primary")

  // Prevent SDK internal stream errors (e.g. "Content stream is not allowed
  // on a already completed streamed message") from crashing the process.
  // Guard: only register once even if startTeamsApp is called multiple times.
  interface AgentHandler { (...args: unknown[]): void; __agentHandler?: boolean }
  if (!process.listeners("unhandledRejection").some((l) => (l as AgentHandler).__agentHandler)) {
    const handler: AgentHandler = (err: unknown) => {
      const msg = err instanceof Error ? err.message : String(err)
      emitNervesEvent({ level: "error", event: "channel.unhandled_rejection", component: "channels", message: msg.slice(0, 200), meta: {} })
    }
    handler.__agentHandler = true
    process.on("unhandledRejection", handler)
  }

  /* v8 ignore next -- PORT env branch; runtime-only @preserve */
  const port = process.env.PORT ? Number(process.env.PORT) : getTeamsChannelConfig().port
  app.start(port)
  // Diagnostic: log tool count at startup to verify deploy
  const startupTools = getToolsForChannel(getChannelCapabilities("teams"))
  const toolNames = startupTools.map((t) => t.function.name)
  emitNervesEvent({ level: "info", event: "channel.app_started", component: "channels", message: `Teams bot started on port ${port} with ${mode} (chunked streaming)`, meta: { port, mode, toolCount: toolNames.length, hasProactive: toolNames.includes("teams_send_message") } })
  void primary.replayPending()

  // --- Secondary bot (dual-bot support) ---
  // If teamsSecondary has a clientId, start a second App on an internal port
  // and proxy /api/messages-secondary on the primary app to it.
  /* v8 ignore start -- dual-bot proxy wiring; requires live Teams SDK + HTTP @preserve */
  const secondaryConfig = getTeamsSecondaryConfig()
  if (secondaryConfig.clientId) {
    const { app: secondaryApp, mode: secondaryMode } = createBotApp(secondaryConfig)
    const secondary = registerBotHandlers(secondaryApp, "secondary")
    secondaryApp.start(SECONDARY_INTERNAL_PORT)
    void secondary.replayPending()
    emitNervesEvent({ level: "info", event: "channel.app_started", component: "channels", message: `Secondary bot started on internal port ${SECONDARY_INTERNAL_PORT} with ${secondaryMode}`, meta: { port: SECONDARY_INTERNAL_PORT, mode: secondaryMode } })

    // Proxy: forward /api/messages-secondary on the primary app's Express
    // to localhost:SECONDARY_INTERNAL_PORT/api/messages.
    // The SDK's HttpPlugin exposes .post() bound to its Express instance.
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const httpPlugin = (app as any).http as { post: (...args: unknown[]) => void }
    httpPlugin.post("/api/messages-secondary", (req: { headers: Record<string, string>, body: unknown }, res: http.ServerResponse) => {
      const body = JSON.stringify(req.body)
      const proxyReq = http.request({
        hostname: "127.0.0.1",
        port: SECONDARY_INTERNAL_PORT,
        path: "/api/messages",
        method: "POST",
        headers: {
          ...req.headers,
          "content-length": Buffer.byteLength(body).toString(),
        },
      }, (proxyRes) => {
        res.writeHead(proxyRes.statusCode ?? 200, proxyRes.headers as Record<string, string | string[]>)
        proxyRes.pipe(res)
      })
      proxyReq.on("error", (err) => {
        emitNervesEvent({ level: "error", event: "channel.proxy_error", component: "channels", message: `secondary proxy error: ${err.message}`, meta: {} })
        if (!res.headersSent) {
          res.writeHead(502)
          res.end("Bad Gateway")
        }
      })
      proxyReq.write(body)
      proxyReq.end()
    })
    emitNervesEvent({ level: "info", event: "channel.proxy_ready", component: "channels", message: "proxy /api/messages-secondary → secondary bot ready", meta: {} })
  }
  /* v8 ignore stop */
}
