import type OpenAI from "openai"
import { getContextConfig } from "../heart/config"
import {
  appendSyntheticAssistantEvent,
  buildCanonicalSessionEnvelope,
  getIngressRelations,
  getIngressTime,
  loadSessionEnvelopeFile,
  projectProviderMessages,
  projectedSessionEventIds,
  sanitizeProviderMessages,
  type SessionEnvelope,
  type SessionEvent,
  type SessionEventOutbound,
  type SessionIngressRelations,
} from "../heart/session-events"
import { leaveOldImagesBeforeSave } from "../heart/saved-images"
import type { StructuredOutput } from "../heart/structured-output"
import { emitNervesEvent } from "../nerves/runtime"
import * as fs from "fs"
import {
  assertSessionTurnLease,
  currentSessionTurnLease,
  deleteSessionTransaction,
  readSessionTransaction,
  withImmediateSessionTurnLease,
  writeSessionTransaction,
  type SessionTurnLease,
} from "./session-transaction"
import { estimateTokensForMessages, tokenScale } from "./token-estimate"

export { detectDuplicateToolCallIds, migrateToolNames, repairSessionMessages, validateSessionMessages } from "../heart/session-events"

export interface UsageData {
  input_tokens: number
  output_tokens: number
  reasoning_tokens: number
  total_tokens: number
}

export interface SessionContinuityState {
  mustResolveBeforeHandoff?: boolean
  lastFriendActivityAt?: string
}

export interface SessionData {
  messages: OpenAI.ChatCompletionMessageParam[]
  events: SessionEvent[]
  projectionEventIds: string[]
  structuredOutputs: StructuredOutput[]
  lastUsage?: UsageData
  state?: SessionContinuityState
}

export interface PostTurnHooks {
  beforeTrim?: (messages: OpenAI.ChatCompletionMessageParam[]) => void
}

type MessageBlock = {
  indices: number[]
  estimatedTokens: number
}

const IDLE_REST_ONLY_KEEP_TURNS = 20

function buildTrimmableBlocks(messages: OpenAI.ChatCompletionMessageParam[]): MessageBlock[] {
  const blocks: MessageBlock[] = []

  let i = 0
  while (i < messages.length) {
    const msg = messages[i]

    if (msg.role === "system") {
      i++
      continue
    }

    // Tool coherence block: assistant message with tool_calls + immediately following tool results
    if (msg.role === "assistant" && Array.isArray(msg.tool_calls) && msg.tool_calls.length > 0) {
      const indices = [i]
      i++
      while (i < messages.length) {
        const next = messages[i]
        if (next.role !== "tool") break
        indices.push(i)
        i++
      }

      const blockMsgs = indices.map((idx) => messages[idx])
      blocks.push({ indices, estimatedTokens: estimateTokensForMessages(blockMsgs) })
      continue
    }

    // Default: one message per block
    blocks.push({ indices: [i], estimatedTokens: estimateTokensForMessages([messages[i]]) })
    i++
  }

  return blocks
}

function getSystemMessageIndices(messages: OpenAI.ChatCompletionMessageParam[]): number[] {
  const indices: number[] = []
  for (let i = 0; i < messages.length; i++) {
    if (messages[i].role === "system") indices.push(i)
  }
  return indices
}

function buildTrimmedMessages(messages: OpenAI.ChatCompletionMessageParam[], kept: Set<number>): OpenAI.ChatCompletionMessageParam[] {
  return messages.filter((m, idx) => m.role === "system" || kept.has(idx))
}

function messageContentToText(content: unknown): string {
  if (typeof content === "string") return content
  if (!Array.isArray(content)) return ""
  return content
    .map((part) => {
      if (part && typeof part === "object" && "text" in part && typeof part.text === "string") {
        return part.text
      }
      return ""
    })
    .join("\n")
}

function toolCallName(toolCall: unknown): string {
  return (toolCall as { function: { name: string } }).function.name
}

function toolCallId(toolCall: unknown): string {
  return (toolCall as { id: string }).id
}

function isIdleHeartbeatRestUserMessage(message: OpenAI.ChatCompletionMessageParam): boolean {
  if (message.role !== "user") return false
  const text = messageContentToText(message.content)
  return text.includes("...time passing. anything stirring?")
    && !text.includes("[pending from ")
    && !text.includes("## task:")
}

function isEmptyRestOnlyAssistantMessage(message: OpenAI.ChatCompletionMessageParam): string | null {
  if (message.role !== "assistant") return null
  if (messageContentToText(message.content).trim()) return null
  if (!Array.isArray(message.tool_calls) || message.tool_calls.length !== 1) return null
  const onlyToolCall = message.tool_calls[0]
  if (toolCallName(onlyToolCall) !== "rest") return null
  return toolCallId(onlyToolCall)
}

function isMatchingToolResult(message: OpenAI.ChatCompletionMessageParam, toolId: string): boolean {
  return (message as { tool_call_id?: string }).tool_call_id === toolId
}

function compactIdleRestOnlyTurns(
  messages: OpenAI.ChatCompletionMessageParam[],
  keepTurns = IDLE_REST_ONLY_KEEP_TURNS,
): OpenAI.ChatCompletionMessageParam[] {
  const blocks: Array<{ start: number; end: number }> = []
  let i = 0
  while (i < messages.length - 2) {
    const userMessage = messages[i]
    const assistantMessage = messages[i + 1]
    const toolMessage = messages[i + 2]
    const restToolId = isIdleHeartbeatRestUserMessage(userMessage)
      ? isEmptyRestOnlyAssistantMessage(assistantMessage)
      : null

    if (restToolId && isMatchingToolResult(toolMessage, restToolId)) {
      blocks.push({ start: i, end: i + 2 })
      i += 3
      continue
    }
    i++
  }

  if (blocks.length <= keepTurns) return messages

  const drop = new Set<number>()
  for (const block of blocks.slice(0, blocks.length - keepTurns)) {
    for (let index = block.start; index <= block.end; index++) {
      drop.add(index)
    }
  }

  const compacted = messages.filter((_message, index) => !drop.has(index))
  emitNervesEvent({
    component: "mind",
    event: "mind.session_idle_rest_compaction",
    message: "compacted old idle rest-only private-runtime turns",
    meta: {
      removedTurns: blocks.length - keepTurns,
      keptTurns: keepTurns,
      removedMessages: drop.size,
      originalCount: messages.length,
      finalCount: compacted.length,
    },
  })
  return compacted
}

export function trimMessages(
  messages: OpenAI.ChatCompletionMessageParam[],
  maxTokens: number,
  contextMargin: number,
  actualTokenCount?: number,
): OpenAI.ChatCompletionMessageParam[] {
  const targetTokens = Math.floor(maxTokens * (1 - contextMargin / 100))
  const estimatedBefore = estimateTokensForMessages(messages)

  emitNervesEvent({
    event: "mind.step_start",
    component: "mind",
    message: "trimMessages started",
    meta: {
      maxTokens,
      contextMargin,
      targetTokens,
      messageCount: messages.length,
      actualTokenCount: actualTokenCount ?? null,
      estimated_before: estimatedBefore,
    },
  })

  const coldStart = actualTokenCount == null || actualTokenCount === 0
  const overTokens = actualTokenCount != null && actualTokenCount > targetTokens

  // We trim when the provider's measured count passes the target, so the margin is still free when history grows.
  // Waiting for the whole window never trims: a request over it fails and reports no count.
  // If actualTokenCount is missing/0, we treat it as a cold start and do not trim.
  if (coldStart || !overTokens) {
    emitNervesEvent({
      event: "mind.step_end",
      component: "mind",
      message: "trimMessages completed without trimming",
      meta: {
        trimmed: false,
        messageCount: messages.length,
        targetTokens,
        actualTokenCount: actualTokenCount ?? null,
        estimated_before: estimatedBefore,
        estimated_after: estimatedBefore,
      },
    })
    return [...messages]
  }

  const systemIndices = getSystemMessageIndices(messages)
  const systemMsgs = systemIndices.map((i) => messages[i])
  const estimatedSystem = estimateTokensForMessages(systemMsgs)

  const blocks = buildTrimmableBlocks(messages)

  // Approximate token contribution uniformly across messages, per contract tests.
  // Note: this is intentionally simple and does not attempt token-accurate attribution.
  const perMessageCost = actualTokenCount / Math.max(1, messages.length)
  let remaining = actualTokenCount

  const kept = new Set<number>()
  for (let i = 0; i < messages.length; i++) {
    if (messages[i].role !== "system") kept.add(i)
  }

  // Drop oldest blocks until we fall under target.
  for (let b = 0; b < blocks.length && remaining > targetTokens; b++) {
    const block = blocks[b]
    for (const idx of block.indices) {
      kept.delete(idx)
      remaining -= perMessageCost
    }
  }

  let trimmed = buildTrimmedMessages(messages, kept)

  // If we're still above budget after dropping everything trimmable, preserve system only.
  if (remaining > targetTokens) {
    trimmed = messages.filter((m) => m.role === "system")
  }

  const estimatedAfter = estimateTokensForMessages(trimmed)

  emitNervesEvent({
    event: "mind.step_end",
    component: "mind",
    message: "trimMessages completed with trimming",
    meta: {
      trimmed: true,
      originalCount: messages.length,
      finalCount: trimmed.length,
      targetTokens,
      actualTokenCount,
      estimated_before: estimatedBefore,
      estimated_after: estimatedAfter,
      estimated_system: estimatedSystem,
      blockCount: blocks.length,
      forcedDrop: true,
    },
  })

  return trimmed
}


/**
 * Checks session invariant: after system messages, sequence must be
 * user → assistant (with optional tool calls/results) → user → assistant...
 * Never assistant → assistant without a user in between.
 */
function denormalizeContinuityState(state: { mustResolveBeforeHandoff: boolean; lastFriendActivityAt: string | null }): SessionContinuityState | undefined {
  if (!state.mustResolveBeforeHandoff && typeof state.lastFriendActivityAt !== "string") return undefined
  return {
    ...(state.mustResolveBeforeHandoff ? { mustResolveBeforeHandoff: true } : {}),
    ...(typeof state.lastFriendActivityAt === "string" ? { lastFriendActivityAt: state.lastFriendActivityAt } : {}),
  }
}

function withMutationLease<T>(filePath: string, lease: SessionTurnLease | undefined, work: (owned: SessionTurnLease) => T): T {
  if (lease) {
    assertSessionTurnLease(filePath, lease)
    return work(lease)
  }
  const contextual = currentSessionTurnLease(filePath)
  if (contextual) return work(contextual)
  return withImmediateSessionTurnLease(filePath, work)
}

function writeSessionEnvelopeUnderLease(
  filePath: string,
  envelope: SessionEnvelope,
  lease: SessionTurnLease,
  expectedRevision?: string,
): void {
  const current = readSessionTransaction(filePath, lease)
  writeSessionTransaction(filePath, envelope, {
    lease,
    expectedRevision: expectedRevision ?? current.revision,
  })
}

export function saveSession(
  filePath: string,
  messages: OpenAI.ChatCompletionMessageParam[],
  lastUsage?: UsageData,
  state?: SessionContinuityState,
  lease?: SessionTurnLease,
): SessionEvent[] {
  return withMutationLease(filePath, lease, (owned) => {
    const existing = loadSessionEnvelopeFile(filePath)
    const previousMessages = existing ? projectProviderMessages(existing) : []
    const currentIngressTimes = messages.map(getIngressTime)
    const currentIngressRelations = messages.map(getIngressRelations)
    const sanitized = sanitizeProviderMessages(messages)
    const { envelope } = buildCanonicalSessionEnvelope({
      existing,
      previousMessages,
      currentMessages: sanitized,
      trimmedMessages: sanitized,
      currentIngressTimes,
      currentIngressRelations,
      recordedAt: new Date().toISOString(),
      lastUsage: lastUsage ?? null,
      state,
      projectionBasis: {
        maxTokens: null,
        contextMargin: null,
        inputTokens: lastUsage?.input_tokens ?? null,
      },
    })
    writeSessionEnvelopeUnderLease(filePath, envelope, owned)
    return envelope.events
  })
}

/**
 * Appends an assistant message (or a call and its result) the agent did not produce in this session's own turn. With `createIfMissing`, a missing
 * session starts as an empty envelope. With `outbound`, a delivery already recorded here is not recorded again.
 */
export function appendSyntheticAssistantMessage(
  filePath: string,
  content: string | OpenAI.ChatCompletionMessageParam[],
  lease?: SessionTurnLease,
  options: { outbound?: SessionEventOutbound; createIfMissing?: boolean; sentAt?: string } = {},
): boolean {
  try {
    return withMutationLease(filePath, lease, (owned) => {
      const recordedAt = new Date().toISOString()
      const exists = fs.existsSync(filePath)
      if (!exists && !options.createIfMissing) return false
      const envelope = exists ? loadSessionEnvelopeFile(filePath) : emptySessionEnvelope(recordedAt)
      if (!envelope) return false
      const deliveryId = options.outbound?.deliveryId
      if (deliveryId && envelope.events.some((event) => event.provenance.outbound?.deliveryId === deliveryId)) return true
      const updated = appendSyntheticAssistantEvent(envelope, content, recordedAt, options.outbound, options.sentAt)
      writeSessionEnvelopeUnderLease(filePath, updated, owned)
      emitNervesEvent({
        component: "mind",
        event: "mind.session_synthetic_message_appended",
        message: "appended synthetic assistant message to session",
        meta: { path: filePath, contentLength: content.length },
      })
      return true
    })
  } catch {
    return false
  }
}

function emptySessionEnvelope(recordedAt: string): SessionEnvelope {
  return buildCanonicalSessionEnvelope({
    existing: null,
    previousMessages: [],
    currentMessages: [],
    trimmedMessages: [],
    recordedAt,
    lastUsage: null,
    state: null,
    projectionBasis: { maxTokens: null, contextMargin: null, inputTokens: null },
  }).envelope
}

export function loadSession(filePath: string): SessionData | null {
  try {
    const envelope = loadSessionEnvelopeFile(filePath)
    if (!envelope) return null
    return {
      messages: sanitizeProviderMessages(projectProviderMessages(envelope)),
      events: envelope.events,
      projectionEventIds: [...projectedSessionEventIds(envelope)],
      structuredOutputs: envelope.structuredOutputs ?? [],
      lastUsage: envelope.lastUsage ?? undefined,
      state: denormalizeContinuityState(envelope.state),
    }
  } catch {
    return null
  }
}

/**
 * Synchronous post-turn: sanitize, trim (mutates messages in place), and persist to disk.
 * For non-blocking persist, use postTurnTrim() + deferPostTurnPersist() instead.
 */
export function postTurn(
  messages: OpenAI.ChatCompletionMessageParam[],
  sessPath: string,
  usage?: UsageData,
  hooks?: PostTurnHooks,
  state?: SessionContinuityState,
): void {
  const prepared = postTurnTrim(messages, usage, hooks)
  postTurnPersist(sessPath, prepared, usage, state)
}

export interface PostTurnPrepared {
  currentMessages: OpenAI.ChatCompletionMessageParam[]
  trimmedMessages: OpenAI.ChatCompletionMessageParam[]
  currentIngressTimes: (string | null)[]
  currentIngressRelations: (SessionIngressRelations | null)[]
  maxTokens: number
  contextMargin: number
}

/**
 * Synchronous phase: run hooks, sanitize, trim, and mutate the messages array in place.
 * Returns the data needed by postTurnPersist / deferPostTurnPersist.
 */
export function postTurnTrim(
  messages: OpenAI.ChatCompletionMessageParam[],
  usage?: UsageData,
  hooks?: PostTurnHooks,
): PostTurnPrepared {
  const preTrimMessages = [...messages]
  if (hooks?.beforeTrim) {
    try {
      hooks.beforeTrim(preTrimMessages)
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        event: "mind.post_turn_hook_error",
        component: "mind",
        message: "postTurn beforeTrim hook failed",
        meta: {
          reason: error instanceof Error ? error.message : String(error),
        },
      })
    }
  }
  const { maxTokens, contextMargin } = getContextConfig()
  const currentIngressTimes = preTrimMessages.map(getIngressTime)
  const currentIngressRelations = preTrimMessages.map(getIngressRelations)
  const currentMessages = sanitizeProviderMessages(messages)
  leaveOldImagesBeforeSave(currentMessages)
  let tokenTrimmedMessages = trimMessages(currentMessages, maxTokens, contextMargin, usage?.input_tokens)
  const estimatedTokens = estimateTokensForMessages(tokenTrimmedMessages)
  // The measured count above covers only what was sent, which may be a trimmed request; the saved history is judged by
  // its own estimate, scaled by what the provider measured an estimated token to be worth.
  const scale = tokenScale()
  const targetTokens = Math.floor(maxTokens * (1 - contextMargin / 100) / scale)
  if (estimatedTokens > targetTokens) {
    const lastUser = tokenTrimmedMessages.findLastIndex((message) => message.role === "user")
    const lastAssistant = tokenTrimmedMessages.findLastIndex((message) => message.role === "assistant")
    const dropped = new Set<number>()
    let remaining = estimatedTokens
    for (const block of buildTrimmableBlocks(tokenTrimmedMessages)) {
      if (remaining <= targetTokens) break
      if (block.indices.includes(lastUser) || lastAssistant > lastUser && block.indices.includes(lastAssistant)) continue
      for (const index of block.indices) dropped.add(index)
      remaining -= block.estimatedTokens
    }
    tokenTrimmedMessages = remaining > maxTokens / scale ? [] : tokenTrimmedMessages.filter((_message, index) => !dropped.has(index))
    emitNervesEvent({
      level: tokenTrimmedMessages.length === 0 ? "warn" : "info",
      event: "mind.step_end",
      component: "mind",
      message: "bounded post-turn projection using canonical token estimates",
      meta: {
        maxTokens, targetTokens, scale, estimated_before: estimatedTokens,
        estimated_after: estimateTokensForMessages(tokenTrimmedMessages),
        reported_input_tokens: usage?.input_tokens ?? null,
        emptyProjection: tokenTrimmedMessages.length === 0,
      },
    })
  }
  const trimmedMessages = compactIdleRestOnlyTurns(tokenTrimmedMessages)
  messages.splice(0, messages.length, ...trimmedMessages)
  return { currentMessages, trimmedMessages, currentIngressTimes, currentIngressRelations, maxTokens, contextMargin }
}

/**
 * Synchronous persist: load existing envelope, build canonical envelope, write to disk.
 */
export function postTurnPersist(
  sessPath: string,
  prepared: PostTurnPrepared,
  usage?: UsageData,
  state?: SessionContinuityState,
  lease?: SessionTurnLease,
  expectedRevision?: string,
): SessionEvent[] {
  return withMutationLease(sessPath, lease, (owned) => {
    const existing = loadSessionEnvelopeFile(sessPath)
    const previousMessages = existing ? projectProviderMessages(existing) : []
    const { envelope } = buildCanonicalSessionEnvelope({
      existing,
      previousMessages,
      currentMessages: prepared.currentMessages,
      trimmedMessages: prepared.trimmedMessages,
      currentIngressTimes: prepared.currentIngressTimes,
      currentIngressRelations: prepared.currentIngressRelations,
      recordedAt: new Date().toISOString(),
      lastUsage: usage ?? null,
      state,
      projectionBasis: {
        maxTokens: prepared.maxTokens,
        contextMargin: prepared.contextMargin,
        inputTokens: usage?.input_tokens ?? null,
      },
    })
    writeSessionEnvelopeUnderLease(sessPath, envelope, owned, expectedRevision)
    return envelope.events
  })
}

/**
 * Per-sessPath serialization queue. Without this, two concurrent
 * `deferPostTurnPersist` calls (e.g. two BlueBubbles webhooks for the same
 * chat firing back-to-back, or a CLI postTurn racing the private-runtime turn
 * for the same MCP session) would each load the envelope, both compute the
 * same "next sequence", and write events with colliding ids. The session
 * file would silently accumulate duplicates and replay would diverge from
 * what was actually sent on the wire.
 *
 * The queue is in-process only — it does not protect against multiple Node
 * processes writing to the same file. The dedup-on-load behaviour in
 * parseSessionEnvelope keeps cross-process races from leaving permanent
 * corruption; this serializer just keeps the common (single-process) case
 * race-free in the first place.
 */
const sessionPersistQueues = new Map<string, Promise<unknown>>()

function enqueueSessionPersist<T>(sessPath: string, fn: () => Promise<T>): Promise<T> {
  const previous = sessionPersistQueues.get(sessPath) ?? Promise.resolve()
  // Chain on the previous tail. fn runs whether previous resolved or rejected,
  // so one failed turn cannot block subsequent turns on the same session.
  const next: Promise<T> = previous.then(fn, fn)
  // Save a swallowed-rejection sentinel as the new tail so the next caller's
  // `previous.then(fn, fn)` sees a clean resolution; the original `next` still
  // propagates rejection to its own caller as expected.
  /* v8 ignore start -- the swallow only matters when fn rejects, which is the failure path covered separately */
  const sentinel = next.then(() => undefined, () => undefined)
  /* v8 ignore stop */
  sessionPersistQueues.set(sessPath, sentinel)
  return next
}

/**
 * Deferred persist: same as postTurnPersist but runs on the next event loop
 * tick AND serializes against any other deferred persist for the same
 * sessPath, so concurrent turns cannot race and produce duplicate event ids
 * in the saved session.
 */
export function deferPostTurnPersist(
  sessPath: string,
  prepared: PostTurnPrepared,
  usage?: UsageData,
  state?: SessionContinuityState,
  lease?: SessionTurnLease,
  expectedRevision?: string,
): Promise<SessionEvent[]> {
  return deferPersist(sessPath, () => postTurnPersist(sessPath, prepared, usage, state, lease, expectedRevision), "resolve")
}

/**
 * Deferred persist that rejects when the persist fails, for a caller that must know the turn was saved before it
 * lets go of what the turn read (the private runtime's claimed pending notices).
 */
export function deferPostTurnPersistOrThrow(
  sessPath: string,
  prepared: PostTurnPrepared,
  usage?: UsageData,
  state?: SessionContinuityState,
): Promise<SessionEvent[]> {
  return deferPersist(sessPath, () => postTurnPersist(sessPath, prepared, usage, state), "reject")
}

function deferPersist(sessPath: string, persist: () => SessionEvent[], onError: "resolve" | "reject"): Promise<SessionEvent[]> {
  return enqueueSessionPersist(sessPath, () => new Promise<SessionEvent[]>((resolve, reject) => {
    setImmediate(() => {
      try {
        resolve(persist())
      } catch (err) {
        emitNervesEvent({
          level: "warn",
          component: "mind",
          event: "mind.deferred_persist_error",
          message: "deferred session persist failed",
          meta: { error: err instanceof Error ? err.message : String(err) },
        })
        if (onError === "reject") reject(err)
        else resolve([])
      }
    })
  }))
}

export function deleteSession(filePath: string, lease?: SessionTurnLease): void {
  withMutationLease(filePath, lease, (owned) => deleteSessionTransaction(filePath, owned))
}
