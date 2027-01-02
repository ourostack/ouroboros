import * as fs from "fs"
import * as path from "node:path"
import { createHash } from "node:crypto"
import { isDeepStrictEqual } from "node:util"
import type OpenAI from "openai"
import type { ApprovalRecord } from "./approval-store"
import type { ApprovalSuspensionCheckpoint } from "./tool-approval"
import { emitNervesEvent } from "../nerves/runtime"
import { readInboundOutcome } from "./session-path"
import type { InboundOutcome } from "../senses/inbound-journal"
import {
  extractStructuredOutputsFromEvents,
  extractVisibleTextFromAssistantToolCalls,
  type StructuredOutput,
} from "./structured-output"
import { imageIdentity, leaveOldImages, leaveOldImagesBeforeSave } from "./saved-images"

export interface SessionUsageData {
  input_tokens: number
  output_tokens: number
  reasoning_tokens: number
  total_tokens: number
}

export interface SessionContinuitySnapshot {
  mustResolveBeforeHandoff: boolean
  lastFriendActivityAt: string | null
}

export type SessionEventRole = "system" | "user" | "assistant" | "tool"
export type SessionEventTimeSource = "unknown" | "local" | "ingest" | "migration" | "save"
export type SessionEventCaptureKind = "live" | "synthetic" | "migration"

export interface SessionEventToolCall {
  id: string
  type: string
  function: {
    name: string
    arguments: string
  }
}

export interface SessionEventTime {
  authoredAt: string | null
  authoredAtSource: SessionEventTimeSource
  observedAt: string | null
  observedAtSource: SessionEventTimeSource
  recordedAt: string
  recordedAtSource: SessionEventTimeSource
}

export interface SessionEventRelations {
  replyToEventId: string | null
  threadRootEventId: string | null
  references: string[]
  toolCallId: string | null
  supersedesEventId: string | null
  redactsEventId: string | null
}

/**
 * What the transport says about an inbound message as it is saved: its reply bindings, and the transport's own id for
 * it, which lands on the event as `provenance.inbound` so a sense can tell its own saved copy from the same words.
 */
export type SessionIngressRelations = Pick<SessionEventRelations, "replyToEventId" | "threadRootEventId" | "references"> & {
  inboundMessageId?: string
}

/** Who sent a message the agent delivered outside a live turn, such as a Shepherd notice. */
export type OutboundOrigin = "shepherd" | "send_message" | "voice" | "reminder" | "proactive"
export const OUTBOUND_ORIGINS: readonly OutboundOrigin[] = ["shepherd", "send_message", "voice", "reminder", "proactive"]

export interface SessionEventOutbound {
  origin: OutboundOrigin
  deliveryId: string
}

export interface SessionEventProvenance {
  captureKind: SessionEventCaptureKind
  legacyVersion: number | null
  sourceMessageIndex: number | null
  /** Present on a message recorded after the agent sent it from outside this conversation's turn. */
  outbound?: SessionEventOutbound
  /** A transport id, and for A2A, how the journal settled it after the turn returned. */
  inbound?: SessionEventInbound
}

export interface SessionEventInbound {
  messageId: string
  answered?: true
  /** The transport sent its failure to the sender. A later answer can close it. */
  ended?: true
  /** The sender withdrew this request; it no longer needs an answer. */
  withdrawn?: true
}

/** Copy an A2A message's journal outcome onto its saved copy, so the chat outlives the journal's receipt. */
export function markInboundOutcome(inbound: SessionEventInbound, outcome: InboundOutcome | undefined, failureNotified = false): void {
  if (outcome === "answered") inbound.answered = true
  if (outcome === "failed" && failureNotified) inbound.ended = true
  if (outcome === "canceled") inbound.withdrawn = true
}

/**
 * A readable outbound marker. Any non-empty origin is kept, so a marker written by a newer harness with an origin this
 * one does not know still dedupes by its deliveryId; extra fields are dropped on normalization.
 */
function isSessionEventOutbound(value: unknown): value is SessionEventOutbound {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return false
  const record = value as Record<string, unknown>
  return typeof record.origin === "string" && record.origin.length > 0
    && typeof record.deliveryId === "string" && record.deliveryId.length > 0
}

export type SessionEventContentPart = Record<string, unknown>
export type SessionEventContent = string | SessionEventContentPart[] | null

export interface SessionEvent {
  id: string
  sequence: number
  role: SessionEventRole
  content: SessionEventContent
  name: string | null
  toolCallId: string | null
  toolCalls: SessionEventToolCall[]
  attachments: string[]
  time: SessionEventTime
  relations: SessionEventRelations
  provenance: SessionEventProvenance
}

export interface SessionProjection {
  /** Empty means all effective events unless trimmed is true, when it means none. */
  eventIds: string[]
  trimmed: boolean
  maxTokens: number | null
  contextMargin: number | null
  inputTokens: number | null
  projectedAt: string | null
}

export interface SessionEnvelope {
  version: 2
  events: SessionEvent[]
  projection: SessionProjection
  structuredOutputs?: StructuredOutput[]
  lastUsage: SessionUsageData | null
  state: SessionContinuitySnapshot
  approvalSuspensions?: SessionApprovalSuspensionCheckpoint[]
}

export interface SessionApprovalSuspensionCheckpoint {
  approvalId: string
  checkpointDigest: string
  baseSessionRevision: string
  suspendedSessionRevision: string
  argumentDigest: string
  schemaDigest: string
  toolDigest: string
  policyDigest: string
  preCallDigest: string
  preCallMessages: OpenAI.ChatCompletionMessageParam[]
  frozenAssistantMessage: Record<string, unknown>
}

export interface MaterializedApprovalTerminal {
  messages: OpenAI.ChatCompletionMessageParam[]
  materialized: boolean
  resumeProvider: boolean
  directNotice?: string
  severity?: "high"
  revision: string
}

export const APPROVAL_TERMINAL_TEXT: Readonly<Partial<Record<ApprovalRecord["state"], string>>> = {
  denied: "approval-denied: approval denied by requester; the protected action was not executed",
  expired: "approval expired before execution; the protected action was not executed",
  drifted: "approval became invalid before execution; the protected action was not executed",
  abandoned_before_attempt: "approval was abandoned before execution; the protected action was not executed; request a fresh approval",
  attempted_indeterminate: "execution may have occurred; do not retry automatically",
}

function messagesRevision(messages: OpenAI.ChatCompletionMessageParam[]): string {
  return createHash("sha256").update(JSON.stringify(messages), "utf8").digest("hex")
}

function hasExactMaterializedApprovalPair(
  messages: OpenAI.ChatCompletionMessageParam[],
  checkpoint: ApprovalSuspensionCheckpoint,
  toolCallId: string,
  content: string,
): boolean {
  if (messages.length < 2) return false
  const assistant = messages.at(-2)!
  const tool = messages.at(-1)!
  const expectedTool: OpenAI.ChatCompletionToolMessageParam = {
    role: "tool",
    tool_call_id: toolCallId,
    content,
  }
  return assistant.role === "assistant"
    && tool.role === "tool"
    && messageFingerprint(assistant) === messageFingerprint(
      checkpoint.frozenAssistantMessage as unknown as OpenAI.ChatCompletionAssistantMessageParam,
    )
    && messageFingerprint(tool) === messageFingerprint(expectedTool)
}

export function materializeApprovalTerminal(input: {
  messages: OpenAI.ChatCompletionMessageParam[]
  checkpoint: ApprovalSuspensionCheckpoint
  record: Pick<ApprovalRecord, "approvalId" | "toolCallId" | "state" | "result">
  currentSessionRevision: string
  materializedApprovalIds?: string[]
}): MaterializedApprovalTerminal {
  const messages = structuredClone(input.messages)
  if (input.record.state === "session_head_changed") {
    return {
      messages,
      materialized: false,
      resumeProvider: false,
      directNotice: "the session changed before this approval could be applied; the protected action was not executed",
      revision: messagesRevision(messages),
    }
  }
  const content = input.record.state === "failed" && input.record.result?.startsWith("[mcp error]")
    ? `error: ${input.record.result}`
    : input.record.state === "succeeded" || input.record.state === "failed"
      ? input.record.result
    : APPROVAL_TERMINAL_TEXT[input.record.state]
  if (!content) throw new Error(`approval state ${input.record.state} cannot be materialized`)
  const resumeProvider = input.record.state === "succeeded" || input.record.state === "failed" || input.record.state === "denied"
  // A denial materialized before the stable code was added still counts as materialized.
  const exactPair = hasExactMaterializedApprovalPair(messages, input.checkpoint, input.record.toolCallId, content)
    || (input.record.state === "denied" && hasExactMaterializedApprovalPair(messages, input.checkpoint, input.record.toolCallId, content.replace(/^approval-denied: /, "")))
    || (input.record.state === "failed" && !!input.record.result && hasExactMaterializedApprovalPair(messages, input.checkpoint, input.record.toolCallId, input.record.result))
  if (exactPair) {
    return {
      messages,
      materialized: false,
      resumeProvider,
      ...(resumeProvider ? {} : { directNotice: content }),
      ...(input.record.state === "attempted_indeterminate" ? { severity: "high" as const } : {}),
      revision: messagesRevision(messages),
    }
  }
  const advanced = input.currentSessionRevision !== input.checkpoint.suspendedSessionRevision
  if (advanced) {
    const notice = input.record.state === "succeeded"
      ? "the approved action completed, but the session changed; no model continuation was run"
      : input.record.state === "failed"
        ? "the approved action failed, but the session changed; no model continuation was run"
        : input.record.state === "attempted_indeterminate"
          ? `${APPROVAL_TERMINAL_TEXT.attempted_indeterminate}; the session changed`
          : "the session changed before this approval could be applied; the protected action was not executed"
    return {
      messages,
      materialized: false,
      resumeProvider: false,
      directNotice: notice,
      revision: messagesRevision(messages),
    }
  }
  if (input.materializedApprovalIds?.includes(input.record.approvalId)) {
    return {
      messages,
      materialized: false,
      resumeProvider,
      ...(resumeProvider ? {} : { directNotice: content }),
      ...(input.record.state === "attempted_indeterminate" ? { severity: "high" as const } : {}),
      revision: messagesRevision(messages),
    }
  }
  const frozen = structuredClone(input.checkpoint.frozenAssistantMessage) as unknown as OpenAI.ChatCompletionAssistantMessageParam
  messages.push(frozen, { role: "tool", tool_call_id: input.record.toolCallId, content })
  const directNotice = resumeProvider ? undefined : content
  emitNervesEvent({
    component: "mind",
    event: "mind.approval_terminal_materialized",
    message: "materialized approval terminal transcript pair",
    meta: { approvalId: input.record.approvalId, state: input.record.state, resumeProvider },
  })
  return {
    messages,
    materialized: true,
    resumeProvider,
    ...(directNotice ? { directNotice } : {}),
    ...(input.record.state === "attempted_indeterminate" ? { severity: "high" as const } : {}),
    revision: messagesRevision(messages),
  }
}

const APPROVAL_HASH = /^[a-f0-9]{64}$/

function normalizeApprovalSuspensions(value: unknown): SessionApprovalSuspensionCheckpoint[] {
  if (!Array.isArray(value)) return []
  return value.flatMap((item) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) return []
    const record = item as Record<string, unknown>
    if (
      typeof record.approvalId !== "string"
      || typeof record.checkpointDigest !== "string"
      || !APPROVAL_HASH.test(record.checkpointDigest)
      || typeof record.baseSessionRevision !== "string"
      || !APPROVAL_HASH.test(record.baseSessionRevision)
      || typeof record.suspendedSessionRevision !== "string"
      || !APPROVAL_HASH.test(record.suspendedSessionRevision)
      || typeof record.argumentDigest !== "string"
      || !APPROVAL_HASH.test(record.argumentDigest)
      || typeof record.schemaDigest !== "string"
      || !APPROVAL_HASH.test(record.schemaDigest)
      || typeof record.toolDigest !== "string"
      || !APPROVAL_HASH.test(record.toolDigest)
      || typeof record.policyDigest !== "string"
      || !APPROVAL_HASH.test(record.policyDigest)
      || typeof record.preCallDigest !== "string"
      || !APPROVAL_HASH.test(record.preCallDigest)
      || !Array.isArray(record.preCallMessages)
      || !record.frozenAssistantMessage
      || typeof record.frozenAssistantMessage !== "object"
      || Array.isArray(record.frozenAssistantMessage)
    ) return []
    return [{
      approvalId: record.approvalId,
      checkpointDigest: record.checkpointDigest,
      baseSessionRevision: record.baseSessionRevision,
      suspendedSessionRevision: record.suspendedSessionRevision,
      argumentDigest: record.argumentDigest,
      schemaDigest: record.schemaDigest,
      toolDigest: record.toolDigest,
      policyDigest: record.policyDigest,
      preCallDigest: record.preCallDigest,
      preCallMessages: structuredClone(record.preCallMessages) as OpenAI.ChatCompletionMessageParam[],
      frozenAssistantMessage: structuredClone(record.frozenAssistantMessage) as Record<string, unknown>,
    }]
  })
}

export function attachApprovalSuspensionCheckpoint(
  envelope: SessionEnvelope,
  checkpoint: SessionApprovalSuspensionCheckpoint,
): SessionEnvelope {
  const existing = envelope.approvalSuspensions ?? []
  const retained = existing.filter((item) => item.approvalId !== checkpoint.approvalId)
  emitNervesEvent({
    component: "engine",
    event: "engine.approval_checkpoint_attached",
    message: "approval suspension checkpoint attached outside provider projection",
    meta: { approvalId: checkpoint.approvalId },
  })
  return { ...envelope, approvalSuspensions: [...retained, structuredClone(checkpoint)] }
}

export function listApprovalSuspensionCheckpoints(envelope: SessionEnvelope): SessionApprovalSuspensionCheckpoint[] {
  return structuredClone(envelope.approvalSuspensions ?? [])
}

export function removeApprovalSuspensionCheckpoint(envelope: SessionEnvelope, approvalId: string): SessionEnvelope {
  const approvalSuspensions = (envelope.approvalSuspensions ?? []).filter((item) => item.approvalId !== approvalId)
  emitNervesEvent({
    component: "engine",
    event: "engine.approval_checkpoint_removed",
    message: "approval suspension checkpoint removed",
    meta: { approvalId },
  })
  return { ...envelope, approvalSuspensions }
}

interface SessionEnvelopeV1 {
  version?: 1
  messages?: unknown
  lastUsage?: unknown
  state?: unknown
}

export interface SessionEnvelopeBuildOptions {
  existing: SessionEnvelope | null
  /** Pre-sanitized previous messages (from projectProviderMessages). */
  previousMessages: OpenAI.ChatCompletionMessageParam[]
  /** Pre-sanitized current messages. */
  currentMessages: OpenAI.ChatCompletionMessageParam[]
  /** Pre-sanitized trimmed messages. */
  trimmedMessages: OpenAI.ChatCompletionMessageParam[]
  /** Pre-captured ingress times (index-aligned with currentMessages, before sanitization stripped _ingressAt). */
  currentIngressTimes?: (string | null)[]
  /** Pre-captured transport reply bindings, index-aligned with currentMessages. */
  currentIngressRelations?: (SessionIngressRelations | null)[]
  recordedAt: string
  lastUsage?: SessionUsageData | null
  state?: { mustResolveBeforeHandoff?: boolean; lastFriendActivityAt?: string } | null
  projectionBasis: {
    maxTokens: number | null
    contextMargin: number | null
    inputTokens: number | null
  }
}

export interface SessionEnvelopeParseOptions {
  recordedAt?: string
  fileMtimeAt?: string | null
}

export interface SessionChronology {
  lastInboundAt: string | null
  lastOutboundAt: string | null
  lastReplyAt: string | null
  lastActivityAt: string | null
  unansweredInboundCount: number
}

interface NormalizedProviderMessage {
  role: SessionEventRole
  content: SessionEventContent
  name: string | null
  toolCallId: string | null
  toolCalls: SessionEventToolCall[]
  hadToolCallsField: boolean
  sourceEventIds?: string[]
}

// Native origins survive replay normalization, but never enter serialized provider or session data.
const messageSourceEventIds = Symbol("messageSourceEventIds")
type SourceMappedMessage = OpenAI.ChatCompletionMessageParam & { [messageSourceEventIds]?: string[] }

function withMessageSourceEventIds(message: OpenAI.ChatCompletionMessageParam, eventIds: string[] | undefined): SourceMappedMessage {
  if (eventIds) Object.defineProperty(message, messageSourceEventIds, { value: eventIds })
  return message
}

export const EVENT_CONTENT_MAX_CHARS = 256 * 1024

export function truncateLargeEventContent(
  content: SessionEventContent,
  maxChars: number,
): { content: SessionEventContent; truncated: boolean; originalLength: number }
export function truncateLargeEventContent(
  content: unknown,
  maxChars: number,
): { content: unknown; truncated: boolean; originalLength: number }
export function truncateLargeEventContent(
  content: unknown,
  maxChars: number,
): { content: unknown; truncated: boolean; originalLength: number } {
  if (typeof content !== "string") {
    return { content, truncated: false, originalLength: 0 }
  }
  if (content.length <= maxChars) {
    return { content, truncated: false, originalLength: content.length }
  }
  const marker = `[truncated — event content exceeded ${maxChars} chars; original length ${content.length} chars]`
  const remainingBudget = Math.max(0, maxChars - marker.length)
  const headLength = Math.ceil(remainingBudget * 0.75)
  const tailLength = Math.max(0, remainingBudget - headLength)
  return {
    content: `${content.slice(0, headLength)}${marker}${tailLength > 0 ? content.slice(-tailLength) : ""}`,
    truncated: true,
    originalLength: content.length,
  }
}

export function capStructuredRecordString(value: string): string {
  return truncateLargeEventContent(value, EVENT_CONTENT_MAX_CHARS).content as string
}

export function capStructuredRecordStringArray(values: string[]): string[] {
  return values.map((value) => capStructuredRecordString(value))
}

export function capStructuredRecordStringLeaves<T>(value: T): T {
  if (typeof value === "string") {
    return capStructuredRecordString(value) as T
  }
  if (Array.isArray(value)) {
    return value.map((item) => capStructuredRecordStringLeaves(item)) as T
  }
  if (!value || typeof value !== "object") {
    return value
  }

  const capped: Record<string, unknown> = {}
  for (const [key, child] of Object.entries(value as Record<string, unknown>)) {
    capped[key] = capStructuredRecordStringLeaves(child)
  }
  return capped as T
}

function formatElapsed(ms: number): string {
  const minutes = Math.max(0, Math.floor(ms / 60000))
  if (minutes < 60) return `${minutes}m ago`
  const hours = Math.floor(minutes / 60)
  if (hours < 24) return `${hours}h ago`
  const days = Math.floor(hours / 24)
  return `${days}d ago`
}

const LEGACY_WRITTEN_NOTE_PREFIX = "mem" + "ory"

const TOOL_NAME_MIGRATIONS: Record<string, string> = {
  final_answer: "settle",
  no_response: "observe",
  go_inward: "ponder",
  descend: "ponder",
  [`${LEGACY_WRITTEN_NOTE_PREFIX}_save`]: "diary_write",
  [`${LEGACY_WRITTEN_NOTE_PREFIX}_search`]: "search_facts",
}

function normalizeUsage(usage: unknown): SessionUsageData | null {
  if (!usage || typeof usage !== "object") return null
  const record = usage as Record<string, unknown>
  if (
    typeof record.input_tokens !== "number"
    || typeof record.output_tokens !== "number"
    || typeof record.reasoning_tokens !== "number"
    || typeof record.total_tokens !== "number"
  ) {
    return null
  }
  return {
    input_tokens: record.input_tokens,
    output_tokens: record.output_tokens,
    reasoning_tokens: record.reasoning_tokens,
    total_tokens: record.total_tokens,
  }
}

export function normalizeContinuityState(state: unknown): SessionContinuitySnapshot {
  const record = state && typeof state === "object"
    ? state as { mustResolveBeforeHandoff?: unknown; lastFriendActivityAt?: unknown }
    : null
  return {
    mustResolveBeforeHandoff: record?.mustResolveBeforeHandoff === true,
    lastFriendActivityAt: typeof record?.lastFriendActivityAt === "string" ? record.lastFriendActivityAt : null,
  }
}

function normalizeContent(content: unknown): SessionEventContent {
  if (content == null) return null
  if (typeof content === "string") return content
  if (!Array.isArray(content)) return null
  return content
    .filter((part): part is Record<string, unknown> => part != null && typeof part === "object")
    .map((part) => ({ ...part }))
}

const SYNTHETIC_TIMESTAMP_PREFIX_RE = /^(?:(?:\[(?:just now|-\d+[mhd])\])\s*)+/i

function stripSyntheticTimestampPrefix(text: string): string {
  return text.replace(SYNTHETIC_TIMESTAMP_PREFIX_RE, "")
}

function sanitizeConversationContent(
  role: SessionEventRole,
  content: SessionEventContent,
): SessionEventContent {
  if (role !== "user" && role !== "assistant") return content
  if (typeof content === "string") return stripSyntheticTimestampPrefix(content)
  if (!Array.isArray(content)) return content
  return content.map((part) => {
    if (part.type === "text" && typeof part.text === "string") {
      return { ...part, text: stripSyntheticTimestampPrefix(part.text) }
    }
    return part
  })
}

function normalizeToolCalls(rawToolCalls: unknown): SessionEventToolCall[] {
  if (!Array.isArray(rawToolCalls)) return []
  return rawToolCalls
    .filter((call): call is Record<string, unknown> => call != null && typeof call === "object")
    .map((call) => {
      const fn = call.function as Record<string, unknown> | undefined
      const originalName = typeof fn?.name === "string" ? fn.name : "unknown"
      const migratedName = TOOL_NAME_MIGRATIONS[originalName] ?? originalName
      return {
        id: typeof call.id === "string" ? call.id : "",
        type: typeof call.type === "string" ? call.type : "function",
        function: {
          name: migratedName,
          arguments: typeof fn?.arguments === "string" ? fn.arguments : JSON.stringify(fn?.arguments ?? ""),
        },
      }
    })
}

function normalizeRole(role: unknown): SessionEventRole {
  if (role === "developer") return "system"
  return role === "system" || role === "user" || role === "assistant" || role === "tool"
    ? role
    : "user"
}

function normalizeMessage(message: SourceMappedMessage): NormalizedProviderMessage {
  const record = message as {
    role?: unknown
    content?: unknown
    name?: unknown
    tool_call_id?: unknown
    tool_calls?: unknown
  }
  const role = normalizeRole(record.role)
  const normalizedContent = sanitizeConversationContent(role, normalizeContent(record.content))
  const sourceEventIds = message[messageSourceEventIds]

  if (role === "assistant") {
    return {
      role,
      content: normalizedContent,
      name: typeof record.name === "string" ? record.name : null,
      toolCallId: null,
      toolCalls: normalizeToolCalls(record.tool_calls),
      hadToolCallsField: Array.isArray(record.tool_calls),
      sourceEventIds,
    }
  }

  if (role === "tool") {
    return {
      role,
      content: typeof record.content === "string" ? record.content : "",
      name: null,
      toolCallId: typeof record.tool_call_id === "string" ? record.tool_call_id : null,
      toolCalls: [],
      hadToolCallsField: false,
      sourceEventIds,
    }
  }

  return {
    role,
    content: normalizedContent ?? "",
    name: typeof record.name === "string" ? record.name : null,
    toolCallId: null,
    toolCalls: [],
    hadToolCallsField: false,
    sourceEventIds,
  }
}

function contentText(content: SessionEventContent): string {
  if (typeof content === "string") return content
  if (!Array.isArray(content)) return ""
  return content
    .map((part) => (
      part.type === "text" && typeof part.text === "string"
        ? part.text
        : ""
    ))
    .filter((text) => text.length > 0)
    .join("")
}

function toProviderMessage(message: NormalizedProviderMessage): OpenAI.ChatCompletionMessageParam {
  if (message.role === "assistant") {
    const assistant: {
      role: "assistant"
      content: OpenAI.ChatCompletionAssistantMessageParam["content"]
      tool_calls?: OpenAI.ChatCompletionAssistantMessageParam["tool_calls"]
      name?: string
    } = {
      role: "assistant",
      content: message.content as OpenAI.ChatCompletionAssistantMessageParam["content"],
    }
    if (message.name) assistant.name = message.name
    if (message.hadToolCallsField || message.toolCalls.length > 0) {
      assistant.tool_calls = message.toolCalls.map((call) => ({
        id: call.id,
        type: call.type as "function",
        function: {
          name: call.function.name,
          arguments: call.function.arguments,
        },
      }))
    }
    return withMessageSourceEventIds(assistant as OpenAI.ChatCompletionAssistantMessageParam & { name?: string }, message.sourceEventIds)
  }

  if (message.role === "tool") {
    return withMessageSourceEventIds({
      role: "tool",
      content: typeof message.content === "string" ? message.content : contentText(message.content),
      tool_call_id: message.toolCallId ?? "",
    }, message.sourceEventIds)
  }

  if (message.role === "system") {
    return withMessageSourceEventIds({
      role: "system",
      content: typeof message.content === "string" ? message.content : contentText(message.content),
      ...(message.name ? { name: message.name } : {}),
    }, message.sourceEventIds)
  }

  return withMessageSourceEventIds({
    role: "user",
    content: (typeof message.content === "string" || Array.isArray(message.content) ? message.content : "") as OpenAI.ChatCompletionUserMessageParam["content"],
    ...(message.name ? { name: message.name } : {}),
  }, message.sourceEventIds)
}

function messageSourcesAgree(left: SourceMappedMessage, right: SourceMappedMessage): boolean {
  const leftIds = left[messageSourceEventIds]
  const rightIds = right[messageSourceEventIds]
  return !leftIds || !rightIds || leftIds.length === rightIds.length && leftIds.every((id, index) => id === rightIds[index])
}

function messageFingerprint(message: OpenAI.ChatCompletionMessageParam, captureContent = false): string {
  const normalized = normalizeMessage(message)
  const content = Array.isArray(normalized.content)
    ? normalized.content.map((part) => {
      const image = imageIdentity(part)
      return image === null ? part : { image }
    })
    : normalized.content
  return JSON.stringify({
    role: normalized.role,
    content: captureContent ? truncateLargeEventContent(content, EVENT_CONTENT_MAX_CHARS).content : content,
    name: normalized.name,
    tool_call_id: normalized.toolCallId,
    tool_calls: normalized.toolCalls,
  })
}

function makeEventId(sequence: number): string {
  return `evt-${String(sequence).padStart(6, "0")}`
}

/**
 * Collapse duplicate event ids to a single entry, last-occurrence-wins.
 *
 * Concurrent writers in older versions of postTurnPersist could each load the
 * envelope, compute `events.length + 1` for the next sequence, and both write
 * an event with the same id. The duplicates would persist in the saved JSON
 * and confuse downstream replay (the same outbound message could appear to
 * have been sent twice from the agent's perspective without the agent knowing
 * it sent it). We dedupe defensively on every load so corrupted sessions
 * self-heal on the next save and so any future race produces a consistent
 * view.
 */
function dedupeEventsByIdLastWins(events: SessionEvent[]): SessionEvent[] {
  // Index id → last position so we can preserve original order while
  // collapsing duplicates to their final occurrence.
  const lastIndexById = new Map<string, number>()
  for (let i = 0; i < events.length; i++) {
    lastIndexById.set(events[i]!.id, i)
  }
  return events.filter((event, index) => lastIndexById.get(event.id) === index)
}

/**
 * The next sequence to assign for a freshly-built event. Uses max(existing
 * sequences) + 1 rather than `events.length + 1` so that gaps from earlier
 * pruning, archive replay, or self-heal dedup never produce a colliding id.
 */
function nextEventSequence(existing: SessionEvent[]): number {
  return existing.reduce((max, event) => Math.max(max, event.sequence), 0) + 1
}

export function validateSessionMessages(messages: OpenAI.ChatCompletionMessageParam[]): string[] {
  const violations: string[] = []
  let prevNonToolRole: string | null = null
  let prevAssistantHadToolCalls = false
  let sawToolResultSincePrevAssistant = false

  for (let i = 0; i < messages.length; i++) {
    const msg = normalizeMessage(messages[i]!)
    if (msg.role === "system") continue

    if (msg.role === "tool") {
      sawToolResultSincePrevAssistant = true
      continue
    }

    if (msg.role === "assistant" && prevNonToolRole === "assistant") {
      if (!(prevAssistantHadToolCalls && sawToolResultSincePrevAssistant)) {
        violations.push(`back-to-back assistant at index ${i}`)
      }
    }

    prevAssistantHadToolCalls = msg.role === "assistant" && msg.toolCalls.length > 0
    sawToolResultSincePrevAssistant = false
    prevNonToolRole = msg.role
  }

  for (const collision of detectDuplicateToolCallIds(messages)) {
    violations.push(
      `duplicate tool_call_id '${collision.id}' across assistant messages at indices ${collision.indices.join(", ")} — provider may reject (MiniMax canonicalizes call_function_<hash>_<n> across turns)`,
    )
  }

  return violations
}

export interface ToolCallIdCollision {
  id: string
  indices: number[]
}

/**
 * Detect tool_call_ids that appear in more than one assistant message
 * within the conversation. MiniMax-M2.7 in particular emits canonical
 * ids of the form `call_function_<hash>_<n>` and reuses the same id
 * across turns when the same function is called — which causes provider
 * rejections on replay because tool_call_id is supposed to be unique
 * per request. We don't (yet) rewrite these here; this function exists
 * so the sanitize pipeline can surface the collision through nerves
 * (`mind.session_invariant_violation`) and operators can decide.
 *
 * Same-message duplicates (one assistant calling the same id twice)
 * are not collisions — they're a legitimate parallel call shape and
 * would be handled by the assistant's own emit logic. We only flag
 * cross-message reuse.
 */
export function detectDuplicateToolCallIds(
  messages: OpenAI.ChatCompletionMessageParam[],
): ToolCallIdCollision[] {
  const idsByFirstIndex = new Map<string, number[]>()
  for (let i = 0; i < messages.length; i++) {
    const msg = normalizeMessage(messages[i]!)
    if (msg.role !== "assistant") continue
    const seenInThisMessage = new Set<string>()
    for (const call of msg.toolCalls) {
      if (!call.id || seenInThisMessage.has(call.id)) continue
      seenInThisMessage.add(call.id)
      const indices = idsByFirstIndex.get(call.id) ?? []
      indices.push(i)
      idsByFirstIndex.set(call.id, indices)
    }
  }
  const collisions: ToolCallIdCollision[] = []
  for (const [id, indices] of idsByFirstIndex) {
    if (indices.length > 1) collisions.push({ id, indices })
  }
  return collisions
}

export function repairSessionMessages(messages: OpenAI.ChatCompletionMessageParam[]): OpenAI.ChatCompletionMessageParam[] {
  const normalized = messages.map(normalizeMessage)
  const violations = validateSessionMessages(messages)
  if (violations.length === 0) return normalized.map(toProviderMessage)

  const result: NormalizedProviderMessage[] = []
  let duplicateAssistantsDropped = 0
  for (const msg of normalized) {
    if (msg.role === "assistant" && result.length > 0) {
      const prev = result[result.length - 1]
      if (prev.role === "assistant" && prev.toolCalls.length === 0) {
        if (prev.sourceEventIds) prev.sourceEventIds = [...new Set([...prev.sourceEventIds, ...(msg.sourceEventIds ?? [])])]
        const prevContent = contentText(prev.content)
        const curContent = contentText(msg.content)
        // Drop the second of two consecutive assistants when the content is
        // byte-identical (after trim) — that's a retry/double-persist artifact,
        // not legitimate continuation. Concatenating them produced visible
        // duplicate text in surfaces. Empty strings still concatenate (could
        // be "" + real content).
        if (prevContent.trim().length > 0 && prevContent.trim() === curContent.trim() && msg.toolCalls.length === 0) {
          duplicateAssistantsDropped += 1
          continue
        }
        prev.content = `${prevContent}\n\n${curContent}`
        prev.toolCalls = msg.toolCalls
        continue
      }
    }
    result.push(msg)
  }
  if (duplicateAssistantsDropped > 0) {
    emitNervesEvent({
      level: "info",
      event: "mind.session_duplicate_assistant_dropped",
      component: "mind",
      message: "dropped consecutive assistant messages with identical content (retry/double-persist artifact)",
      meta: { count: duplicateAssistantsDropped },
    })
  }

  emitNervesEvent({
    level: "info",
    event: "mind.session_invariant_repair",
    component: "mind",
    message: "repaired session invariant violations",
    meta: { violations },
  })

  return result.map(toProviderMessage)
}

function isLostResultPlaceholder(content: unknown): boolean {
  return typeof content === "string" && content.startsWith("error: this tool call's result was lost")
}

function repairToolCallSequences(
  messages: OpenAI.ChatCompletionMessageParam[],
  inlineReasoningStrippedCallIds: Set<string> = new Set(),
): OpenAI.ChatCompletionMessageParam[] {
  const normalized = messages.map(normalizeMessage)

  // Position-aware orphan detection. A tool result is orphaned if there is
  // no preceding assistant message in the array whose tool_calls contain the
  // matching id. (The previous logic checked all assistant messages
  // globally, which kept tool results that appeared BEFORE their matching
  // assistant — invalid order — and triggered MiniMax error 2013 on replay.)
  let removed = 0
  const seenCallIds = new Set<string>()
  const repaired = normalized.filter((msg) => {
    if (msg.role === "assistant") {
      for (const tc of msg.toolCalls) seenCallIds.add(tc.id)
      return true
    }
    if (msg.role !== "tool") return true
    const keep = msg.toolCallId !== null && seenCallIds.has(msg.toolCallId)
    if (!keep) removed++
    return keep
  })

  if (removed > 0) {
    emitNervesEvent({
      level: "info",
      event: "mind.session_orphan_tool_result_repair",
      component: "mind",
      message: "removed orphaned tool results from session history",
      meta: { removed },
    })
  }

  // One result per tool call. Parallel tool calls can leave a call answered twice (a "result was lost"
  // placeholder written while it was still running, then its real result), and providers reject that with
  // HTTP 400 on every replay. Keep the real result when there is one, else the first.
  const duplicates = new Set<number>()
  for (let i = 0; i < repaired.length; i++) {
    if (repaired[i]!.role !== "assistant") continue
    const resultsById = new Map<string, number[]>()
    for (let j = i + 1; j < repaired.length && repaired[j]!.role !== "assistant" && repaired[j]!.role !== "user"; j++) {
      const following = repaired[j]!
      if (following.role !== "tool") continue
      const id = following.toolCallId!
      resultsById.set(id, [...(resultsById.get(id) ?? []), j])
    }
    for (const indices of resultsById.values()) {
      if (indices.length < 2) continue
      const keep = indices.find((j) => !isLostResultPlaceholder(repaired[j]!.content)) ?? indices[0]!
      for (const j of indices) if (j !== keep) duplicates.add(j)
    }
  }
  if (duplicates.size > 0) {
    emitNervesEvent({
      level: "info",
      event: "mind.session_duplicate_tool_result_repair",
      component: "mind",
      message: "kept one result per tool call; dropped duplicates that providers reject",
      meta: { removed: duplicates.size },
    })
    for (const j of [...duplicates].sort((x, y) => y - x)) repaired.splice(j, 1)
  }

  let injected = 0
  for (let i = 0; i < repaired.length; i++) {
    const msg = repaired[i]!
    if (msg.role !== "assistant" || msg.toolCalls.length === 0) continue

    const resultIds = new Set<string>()
    for (let j = i + 1; j < repaired.length; j++) {
      const following = repaired[j]!
      if (following.role === "tool" && following.toolCallId !== null) {
        resultIds.add(following.toolCallId)
        continue
      }
      if (following.role === "assistant" || following.role === "user") break
    }

    const missing = msg.toolCalls.filter((toolCall) => !resultIds.has(toolCall.id))
    if (missing.length === 0) continue

    const syntheticResults: NormalizedProviderMessage[] = missing.map((toolCall) => ({
      role: "tool",
      content: buildSyntheticToolResultMessage(toolCall.id, inlineReasoningStrippedCallIds),
      name: null,
      toolCallId: toolCall.id,
      toolCalls: [],
      hadToolCallsField: false,
    }))
    let insertAt = i + 1
    while (insertAt < repaired.length && repaired[insertAt]!.role === "tool") insertAt++
    repaired.splice(insertAt, 0, ...syntheticResults)
    injected += syntheticResults.length
  }

  if (injected > 0) {
    emitNervesEvent({
      level: "info",
      event: "mind.session_orphan_tool_call_repair",
      component: "mind",
      message: "injected synthetic tool results for orphaned tool calls",
      meta: { injected },
    })
  }

  return repaired.map(toProviderMessage)
}

function canonicalizeSystemMessageSequence(
  messages: OpenAI.ChatCompletionMessageParam[],
): OpenAI.ChatCompletionMessageParam[] {
  const normalized = messages.map(normalizeMessage)
  const firstSystemIndex = normalized.findIndex((msg) => msg.role === "system")
  if (firstSystemIndex === -1) return normalized.map(toProviderMessage)

  const extraSystemCount = normalized.filter((msg) => msg.role === "system").length - 1
  if (firstSystemIndex === 0 && extraSystemCount === 0) {
    return normalized.map(toProviderMessage)
  }

  const primarySystem = normalized[firstSystemIndex]!
  const nonSystemMessages = normalized.filter((msg) => msg.role !== "system")
  const repaired = [primarySystem, ...nonSystemMessages].map(toProviderMessage)

  emitNervesEvent({
    level: "info",
    event: "mind.session_system_prompt_repair",
    component: "mind",
    message: "canonicalized session system prompt sequence",
    meta: {
      firstSystemIndex,
      extraSystemCount,
      finalMessageCount: repaired.length,
    },
  })

  return repaired
}

export function migrateToolNames(messages: OpenAI.ChatCompletionMessageParam[]): OpenAI.ChatCompletionMessageParam[] {
  const safeMessages = messages.filter((message): message is OpenAI.ChatCompletionMessageParam => Boolean(message) && typeof message === "object")
  let migrated = 0
  for (const message of safeMessages) {
    const record = message as {
      role?: unknown
      tool_calls?: unknown
    }
    if (record.role !== "assistant" || !Array.isArray(record.tool_calls)) continue
    for (const toolCall of record.tool_calls) {
      if (!toolCall || typeof toolCall !== "object") continue
      const toolRecord = toolCall as {
        type?: unknown
        function?: { name?: unknown }
      }
      if (toolRecord.type !== "function") continue
      const originalName = toolRecord.function?.name
      if (typeof originalName !== "string") continue
      if (TOOL_NAME_MIGRATIONS[originalName]) migrated += 1
    }
  }

  if (migrated > 0) {
    emitNervesEvent({
      level: "info",
      event: "mind.session_tool_name_migration",
      component: "mind",
      message: "migrated deprecated tool names in session history",
      meta: { migrated },
    })
  }

  return safeMessages.map(normalizeMessage).map(toProviderMessage)
}

/**
 * Strip inline `<think>...</think>` blocks from a string. Mirrors the
 * helper at senses/shared-turn.ts (operator-facing) and core.ts
 * (live-turn) — kept inline here because session-events.ts is the load-
 * time repair path and needs its own copy to avoid sense/heart import
 * cycles. If the close tag is missing, drops everything from the open
 * tag onward.
 */
function stripInlineThinkBlocks(input: string): string {
  let out = input
  for (;;) {
    const open = out.indexOf("<think>")
    if (open === -1) break
    const close = out.indexOf("</think>", open + "<think>".length)
    if (close === -1) {
      out = out.slice(0, open)
      break
    }
    out = out.slice(0, open) + out.slice(close + "</think>".length)
  }
  return out.trim()
}

/**
 * Strip inline `<think>` content from any assistant message that ALSO has
 * tool_calls. MiniMax-style models persist think-content + tool_calls on
 * the same assistant turn; replaying that combination triggers MiniMax
 * error 2013 ("tool result's tool id not found") and stalls the session.
 *
 * AX requirement: the agent MUST see that this happened. We don't silently
 * paper over their previous turn — we strip for replay correctness AND
 * collect the affected tool_call_ids in `inlineReasoningStrippedCallIds`
 * so the downstream synthetic-tool-result repair can produce an
 * explanatory message addressed to those specific calls. The agent sees:
 * "your previous tool call's result was lost because the assistant message
 * had inline reasoning blocks the provider couldn't replay — here's what
 * happened, retry if needed." Full awareness, no silent corrections.
 *
 * This load-time repair self-heals existing sessions that were saved
 * before the persist-time strip in core.ts landed.
 */
function repairInlineReasoningOnReplay(
  messages: OpenAI.ChatCompletionMessageParam[],
  inlineReasoningStrippedCallIds: Set<string>,
): OpenAI.ChatCompletionMessageParam[] {
  let repaired = 0
  const result = messages.map((msg) => {
    if (msg.role !== "assistant") return msg
    const a = msg as OpenAI.ChatCompletionAssistantMessageParam
    if (!a.tool_calls || a.tool_calls.length === 0) return msg
    if (typeof a.content !== "string") return msg
    if (!a.content.includes("<think>")) return msg
    const stripped = stripInlineThinkBlocks(a.content)
    repaired++
    for (const tc of a.tool_calls) inlineReasoningStrippedCallIds.add(tc.id)
    return withMessageSourceEventIds({ ...a, content: stripped.length > 0 ? stripped : null }, (msg as SourceMappedMessage)[messageSourceEventIds])
  })
  if (repaired > 0) {
    emitNervesEvent({
      level: "info",
      event: "mind.session_inline_reasoning_repair",
      component: "mind",
      message: "stripped inline <think> blocks from assistant messages with tool_calls so replay is valid; agent will see explanatory tool-result messages",
      meta: { repaired, affectedCallIds: inlineReasoningStrippedCallIds.size },
    })
  }
  return result
}

/**
 * Compose the synthetic tool-result message the agent sees when their
 * previous turn's tool call has no matching tool result. The default
 * message tells the agent what happened (turn ended early, result lost)
 * and what to do (retry if the work isn't done). When the parent
 * assistant message had inline `<think>` reasoning that the provider
 * rejected, the message is more specific so the agent can adjust.
 *
 * AX rule: every repair must produce a message the agent can read and
 * act on. Silent strips are never OK.
 */
function buildSyntheticToolResultMessage(
  toolCallId: string,
  inlineReasoningStrippedCallIds: Set<string>,
): string {
  if (inlineReasoningStrippedCallIds.has(toolCallId)) {
    return [
      "error: this tool call's result was lost.",
      "your previous assistant turn included inline `<think>...</think>` reasoning alongside tool_calls,",
      "and the provider (likely MiniMax) rejects that combination on replay (error 2013).",
      "the harness has stripped the inline reasoning from the persisted content so the next replay is valid;",
      "your reasoning trace itself is preserved out-of-band and not lost.",
      "if the underlying work still needs to be done, retry the tool call now —",
      "the call may not have run, or it ran but the result didn't reach you.",
    ].join(" ")
  }
  return [
    "error: this tool call's result was lost — the previous turn ended before the tool finished",
    "(provider rejection, daemon interrupt, or the tool itself errored).",
    "if the work needs to be done, retry the tool call now.",
  ].join(" ")
}

export function sanitizeProviderMessages(messages: OpenAI.ChatCompletionMessageParam[]): OpenAI.ChatCompletionMessageParam[] {
  const safeMessages = messages.filter((message): message is OpenAI.ChatCompletionMessageParam => Boolean(message) && typeof message === "object")
  const normalized = safeMessages.map(normalizeMessage)
  const violations = validateSessionMessages(safeMessages)
  if (violations.length > 0) {
    emitNervesEvent({
      level: "info",
      event: "mind.session_invariant_violation",
      component: "mind",
      message: "session invariant violated",
      meta: { violations },
    })
  }
  // Track which tool_call_ids belonged to assistant messages whose inline
  // reasoning we just stripped. The synthetic-tool-result repair downstream
  // uses this set to produce an explanatory message for those calls so the
  // agent has full awareness of what happened.
  const inlineReasoningStrippedCallIds = new Set<string>()
  return canonicalizeSystemMessageSequence(
    migrateToolNames(
      repairToolCallSequences(
        repairInlineReasoningOnReplay(
          repairSessionMessages(normalized.map(toProviderMessage)),
          inlineReasoningStrippedCallIds,
        ),
        inlineReasoningStrippedCallIds,
      ),
    ),
  )
}

/** What the harness used to save, as a user message, to carry a turn on past its step limit. Saved chats still hold it. */
export const STEP_LIMIT_AUTO_CONTINUE_PROMPT =
  "Continue your work in progress from where the previous turn reached its step limit."

/** How the notes open that `pipeline.ts` saves in place of a person's "switch to X" or "refresh X" after a provider failed. */
export const PROVIDER_NOTE = /^\[provider (?:switch(?: refused)?|refresh(?: failed)?): /

export function stampIngressTime(msg: OpenAI.ChatCompletionMessageParam): void {
  (msg as unknown as Record<string, unknown>)._ingressAt = new Date().toISOString()
}

export function getIngressTime(msg: OpenAI.ChatCompletionMessageParam): string | null {
  const value = (msg as unknown as Record<string, unknown>)._ingressAt
  return typeof value === "string" ? value : null
}

export function stampIngressRelations(msg: OpenAI.ChatCompletionMessageParam, relations: SessionIngressRelations): void {
  ;(msg as unknown as Record<string, unknown>)._ingressRelations = structuredClone(relations)
}

export function getIngressRelations(msg: OpenAI.ChatCompletionMessageParam): SessionIngressRelations | null {
  const value = (msg as unknown as Record<string, unknown>)._ingressRelations
  if (!value || typeof value !== "object" || Array.isArray(value)) return null
  const relations = value as Record<string, unknown>
  return {
    replyToEventId: typeof relations.replyToEventId === "string" ? relations.replyToEventId : null,
    threadRootEventId: typeof relations.threadRootEventId === "string" ? relations.threadRootEventId : null,
    references: Array.isArray(relations.references) ? relations.references.filter((item): item is string => typeof item === "string") : [],
    ...(typeof relations.inboundMessageId === "string" && relations.inboundMessageId.length > 0
      ? { inboundMessageId: relations.inboundMessageId }
      : {}),
  }
}

function createEventTime(
  role: SessionEventRole,
  recordedAt: string,
  captureKind: SessionEventCaptureKind,
  ingressAt?: string | null,
): SessionEventTime {
  if (captureKind === "migration") {
    return {
      authoredAt: null,
      authoredAtSource: "migration",
      observedAt: null,
      observedAtSource: "migration",
      recordedAt,
      recordedAtSource: "migration",
    }
  }

  if (role === "user") {
    return {
      authoredAt: null,
      authoredAtSource: "unknown",
      observedAt: ingressAt ?? recordedAt,
      observedAtSource: "ingest",
      recordedAt,
      recordedAtSource: "save",
    }
  }

  return {
    authoredAt: recordedAt,
    authoredAtSource: "local",
    observedAt: recordedAt,
    observedAtSource: "local",
    recordedAt,
    recordedAtSource: "save",
  }
}

/**
 * Who the transport says this message is, for `provenance.inbound`. A Telegram message is known by its own reference.
 * One saved without it is from a version whose answers didn't always say which message they were for.
 */
export function inboundProvenance(relations: Pick<SessionIngressRelations, "references" | "inboundMessageId"> | null | undefined): Pick<SessionEventProvenance, "inbound"> {
  const messageId = relations?.inboundMessageId ?? relations?.references.find((ref) => ref.startsWith("telegram-inbound:"))
  return messageId ? { inbound: { messageId } } : {}
}

function buildEventFromMessage(
  message: OpenAI.ChatCompletionMessageParam,
  sequence: number,
  recordedAt: string,
  captureKind: SessionEventCaptureKind,
  sourceMessageIndex: number | null,
  legacyVersion: number | null,
  ingressAt?: string | null,
  ingressRelations?: SessionIngressRelations | null,
): SessionEvent {
  const normalized = normalizeMessage(message)
  const role = normalized.role
  const cappedContent = truncateLargeEventContent(normalized.content, EVENT_CONTENT_MAX_CHARS).content

  return {
    id: makeEventId(sequence),
    sequence,
    role,
    content: cappedContent,
    name: normalized.name,
    toolCallId: role === "tool" ? normalized.toolCallId : null,
    toolCalls: role === "assistant" ? normalized.toolCalls : [],
    attachments: [],
    time: createEventTime(role, recordedAt, captureKind, ingressAt),
    relations: {
      replyToEventId: ingressRelations?.replyToEventId ?? null,
      threadRootEventId: ingressRelations?.threadRootEventId ?? null,
      references: ingressRelations?.references ?? [],
      toolCallId: role === "tool" ? normalized.toolCallId : null,
      supersedesEventId: null,
      redactsEventId: null,
    },
    provenance: {
      captureKind,
      legacyVersion,
      sourceMessageIndex,
      ...(role === "user" ? inboundProvenance(ingressRelations) : {}),
    },
  }
}

export function projectedSessionEventIds(envelope: SessionEnvelope): string[] {
  return providerProjectionEvents(envelope).map((event) => event.id)
}

/** A proactive notice this old is no longer news. It stays in the durable history but is not replayed to the model. */
export const PROACTIVE_REPLAY_MAX_AGE_MS = 6 * 60 * 60_000

function isDeadProactiveNotice(event: SessionEvent, nowMs: number): boolean {
  if (event.provenance.outbound?.origin !== "proactive") return false
  return nowMs - Date.parse(bestEventTimestamp(event)) > PROACTIVE_REPLAY_MAX_AGE_MS
}

function providerProjectionEvents(envelope: SessionEnvelope, nowMs = Date.now()): SessionEvent[] {
  const events = selectEffectiveSessionEvents(envelope.events).filter((event) => !isDeadProactiveNotice(event, nowMs))
  if (envelope.projection.eventIds.length === 0) return envelope.projection.trimmed ? [] : events
  const byId = new Map(events.map((event) => [event.id, event] as const))
  return envelope.projection.eventIds
    .map((id) => byId.get(id))
    .filter((event): event is SessionEvent => Boolean(event))
}

function providerMessageFromEvent(event: SessionEvent): OpenAI.ChatCompletionMessageParam {
  return toProviderMessage({
    role: event.role,
    content: event.content,
    name: event.name,
    toolCallId: event.toolCallId,
    toolCalls: event.toolCalls,
    hadToolCallsField: event.toolCalls.length > 0,
    sourceEventIds: [event.id],
  })
}

export function projectProviderMessages(envelope: SessionEnvelope): OpenAI.ChatCompletionMessageParam[] {
  return providerProjectionEvents(envelope).map(providerMessageFromEvent)
}

/**
 * Annotate user and assistant messages with a relative time offset tag.
 * System and tool messages are untouched.
 */
export function annotateMessageTimestamps(
  envelope: SessionEnvelope,
  messages: OpenAI.ChatCompletionMessageParam[],
  nowMs = Date.now(),
): OpenAI.ChatCompletionMessageParam[] {
  const events = providerProjectionEvents(envelope)

  return messages.map((msg, i) => {
    const event = events[i]
    if (!event) return msg
    if (event.role !== "user" && event.role !== "assistant") return msg
    const ts = bestEventTimestamp(event)
    const elapsed = nowMs - Date.parse(ts)
    if (elapsed < 0) return msg
    const tag = elapsed < 60000 ? "[just now]" : `[-${formatElapsedCompact(elapsed)}]`
    if (typeof msg.content === "string" && msg.content.length > 0) {
      return { ...msg, content: `${tag} ${msg.content}` }
    }
    return msg
  })
}

/** Compact elapsed format for message annotations: "3m", "2h", "1d". */
function formatElapsedCompact(ms: number): string {
  const minutes = Math.max(1, Math.floor(ms / 60000))
  if (minutes < 60) return `${minutes}m`
  const hours = Math.floor(minutes / 60)
  if (hours < 24) return `${hours}h`
  const days = Math.floor(hours / 24)
  return `${days}d`
}

export function bestEventTimestamp(event: SessionEvent): string {
  return event.time.authoredAt ?? event.time.observedAt ?? event.time.recordedAt
}

export function formatSessionEventTimestamp(event: SessionEvent): string {
  const iso = bestEventTimestamp(event)
  const date = new Date(iso)
  const year = date.getUTCFullYear()
  const month = String(date.getUTCMonth() + 1).padStart(2, "0")
  const day = String(date.getUTCDate()).padStart(2, "0")
  const hour = String(date.getUTCHours()).padStart(2, "0")
  const minute = String(date.getUTCMinutes()).padStart(2, "0")
  return `${year}-${month}-${day} ${hour}:${minute}`
}

export function extractEventText(event: SessionEvent): string {
  return contentText(event.content)
}

export const DIRECT_REPLY_DELIVERED = "direct reply delivered. resume the unresolved obligation now and keep working until you can finish or clearly report that you are blocked."

function terminalResponse(event: SessionEvent, result: SessionEvent | undefined): "reply" | "silent" | "prepared" | null {
  const [call] = event.toolCalls
  // Terminal calls run alone. Call ids can recur on later turns, so only their own next result counts.
  if (event.toolCalls.length !== 1 || !call || call.type !== "function" || !call.id.trim()
    || result?.role !== "tool" || result.toolCallId !== call.id
    || (result.relations.toolCallId !== null && result.relations.toolCallId !== call.id)
    || typeof result.content !== "string") return null
  if (call.function.name === "observe" && result.content === "(silenced)") return "silent"
  if (call.function.name !== "settle" || !extractVisibleTextFromAssistantToolCalls(event.toolCalls)) return null
  const ack = result.content
  if (ack === DIRECT_REPLY_DELIVERED || /^\(delivered(?:; check-back \S+ filed for [^)]+)?\)$/.test(ack)) return "reply"
  if (/^\(reply prepared; delivery unconfirmed(?:; check-back \S+ filed for [^)]+)?\)$/.test(ack)) return "prepared"
  return null
}

export function deriveSessionChronology(events: SessionEvent[]): SessionChronology {
  events = selectEffectiveSessionEvents(events)
  let lastInboundAt: string | null = null
  let lastOutboundAt: string | null = null
  let lastReplyAt: string | null = null
  let lastActivityAt: string | null = null
  let waiting: SessionEvent[] = []
  let currentInbound: SessionEvent | undefined
  let telegramRequest: string | undefined
  /** Waiting Telegram requests, oldest first, and whether an older version saved each. */
  const pendingTelegram = new Map<string, { legacy: boolean }>()

  for (const [index, event] of events.entries()) {
    if (event.role === "system") continue
    const at = bestEventTimestamp(event)
    lastActivityAt = at
    if (event.role === "user") {
      lastInboundAt = at
      currentInbound = event
      telegramRequest = event.relations.references.find((ref) => ref.startsWith("telegram-inbound:"))
      if (telegramRequest) pendingTelegram.set(telegramRequest, { legacy: !event.provenance.inbound })
      else if (!event.provenance.inbound?.withdrawn) waiting.push(event)
    }
    if (event.role !== "assistant") continue
    // A notice restarts the quiet period without answering a waiting sender.
    if (event.provenance.outbound) {
      lastOutboundAt = at
      continue
    }
    const response = event.toolCalls.length ? terminalResponse(event, events[index + 1]) : null
    if (response === "silent") {
      // Silence handles this message only. It cannot answer an earlier request.
      if (telegramRequest) pendingTelegram.delete(telegramRequest)
      else waiting = waiting.filter((request) => request !== currentInbound)
      telegramRequest = undefined
      currentInbound = undefined
      continue
    }
    if (event.toolCalls.length && !response) {
      if (event.toolCalls.some((call) => call.function.name === "speak")) lastOutboundAt = at
      continue
    }
    if (!response && !contentText(event.content).trim() && event.attachments.length === 0) continue
    // Both transports save the model's answer before they send it. Neither the text nor the engine's
    // acknowledgment proves delivery. Only a confirmed request can leave the waiting list.
    const inbound = currentInbound?.provenance.inbound
    const a2a = inbound?.messageId.startsWith("a2a:")
    if (response === "prepared" && !a2a) continue
    if (a2a && !inbound?.answered) continue
    // A recovered reply can arrive after another request. A notice also has an artifact, but no answer binding.
    const synthetic = event.provenance.captureKind === "synthetic"
    const answerTo = synthetic
      ? event.relations.references.find((ref) => ref.startsWith("answer:telegram-inbound:"))?.slice("answer:".length)
      : telegramRequest
    if (answerTo) {
      if (!event.relations.references.some((ref) => ref.startsWith("telegram-artifact:")) || !pendingTelegram.has(answerTo)) continue
      // An older version could answer a request without saying so. A later answer is the only sign it was handled.
      for (const [request, { legacy }] of pendingTelegram) {
        if (request === answerTo) break
        if (legacy) pendingTelegram.delete(request)
      }
      pendingTelegram.delete(answerTo)
      lastOutboundAt = lastReplyAt = at
      if (answerTo === telegramRequest) {
        currentInbound = undefined
        telegramRequest = undefined
      }
      continue
    }
    if (synthetic && (!currentInbound || telegramRequest)) {
      lastOutboundAt = at
      continue
    }
    lastOutboundAt = at
    lastReplyAt = at
    // Only failures the sender heard about can close on a later answer.
    if (currentInbound) {
      waiting = waiting.filter((request) => a2a
        ? request !== currentInbound && !request.provenance.inbound?.ended
        : request.provenance.inbound?.messageId.startsWith("a2a:"))
    }
    currentInbound = undefined
  }

  return {
    lastInboundAt,
    lastOutboundAt,
    lastReplyAt,
    lastActivityAt,
    unansweredInboundCount: waiting.length + pendingTelegram.size,
  }
}

export function describeCurrentSessionTiming(events: SessionEvent[], nowMs = Date.now()): string {
  const chronology = deriveSessionChronology(events)
  const parts: string[] = []
  if (chronology.lastInboundAt) {
    parts.push(`last inbound ${formatElapsed(nowMs - Date.parse(chronology.lastInboundAt))}`)
  }
  if (chronology.lastReplyAt) {
    parts.push(`i last replied ${formatElapsed(nowMs - Date.parse(chronology.lastReplyAt))}`)
  }
  if (chronology.unansweredInboundCount > 0) {
    const count = chronology.unansweredInboundCount
    parts.push(`${count} unanswered inbound message${count === 1 ? "" : "s"}`)
  }
  return parts.length > 0 ? `current thread: ${parts.join("; ")}` : ""
}

export function migrateLegacySessionEnvelope(
  raw: unknown,
  options: Required<SessionEnvelopeParseOptions>,
): SessionEnvelope | null {
  if (!raw || typeof raw !== "object") return null
  const legacy = raw as SessionEnvelopeV1
  const looksLegacy = legacy.version === 1
    || (legacy.version == null && ("messages" in legacy || "lastUsage" in legacy || "state" in legacy))
  if (!looksLegacy) return null

  const messages = Array.isArray(legacy.messages)
    ? sanitizeProviderMessages(legacy.messages as OpenAI.ChatCompletionMessageParam[])
    : []
  const recordedAt = options.fileMtimeAt ?? options.recordedAt
  const events = messages.map((message, index) =>
    buildEventFromMessage(message, index + 1, recordedAt, "migration", index, 1),
  )

  return {
    version: 2,
    events,
    projection: {
      eventIds: events.map((event) => event.id),
      trimmed: false,
      maxTokens: null,
      contextMargin: null,
      inputTokens: null,
      projectedAt: recordedAt,
    },
    structuredOutputs: extractStructuredOutputsFromEvents(events, { emitTelemetry: false }),
    lastUsage: normalizeUsage(legacy.lastUsage),
    state: normalizeContinuityState(legacy.state),
  }
}

function normalizeSessionEvent(event: Record<string, unknown>, index: number, recordedAt: string): SessionEvent {
  const role = normalizeRole(event.role)
  const time = event.time as Record<string, unknown> | undefined
  const relations = event.relations as Record<string, unknown> | undefined
  const provenance = event.provenance as Record<string, unknown> | undefined
  const inbound = provenance?.inbound as Record<string, unknown> | undefined
  const inboundMessageId = typeof inbound?.messageId === "string" && inbound.messageId.length > 0 ? inbound.messageId : null
  const content = sanitizeConversationContent(role, normalizeContent(event.content))
  return {
    id: typeof event.id === "string" ? event.id : makeEventId(index + 1),
    sequence: typeof event.sequence === "number" ? event.sequence : index + 1,
    role,
    content,
    name: typeof event.name === "string" ? event.name : null,
    toolCallId: typeof event.toolCallId === "string" ? event.toolCallId : null,
    toolCalls: normalizeToolCalls(event.toolCalls),
    attachments: Array.isArray(event.attachments) ? event.attachments.filter((item): item is string => typeof item === "string") : [],
    time: {
      authoredAt: typeof time?.authoredAt === "string" ? time.authoredAt : null,
      authoredAtSource: typeof time?.authoredAtSource === "string" ? time.authoredAtSource as SessionEventTimeSource : "unknown",
      observedAt: typeof time?.observedAt === "string" ? time.observedAt : null,
      observedAtSource: typeof time?.observedAtSource === "string" ? time.observedAtSource as SessionEventTimeSource : "unknown",
      recordedAt: typeof time?.recordedAt === "string" ? time.recordedAt : recordedAt,
      recordedAtSource: typeof time?.recordedAtSource === "string" ? time.recordedAtSource as SessionEventTimeSource : "save",
    },
    relations: {
      replyToEventId: typeof relations?.replyToEventId === "string" ? relations.replyToEventId : null,
      threadRootEventId: typeof relations?.threadRootEventId === "string" ? relations.threadRootEventId : null,
      references: Array.isArray(relations?.references) ? relations.references.filter((item): item is string => typeof item === "string") : [],
      toolCallId: typeof relations?.toolCallId === "string" ? relations.toolCallId : null,
      supersedesEventId: typeof relations?.supersedesEventId === "string" ? relations.supersedesEventId : null,
      redactsEventId: typeof relations?.redactsEventId === "string" ? relations.redactsEventId : null,
    },
    provenance: {
      captureKind: typeof provenance?.captureKind === "string" ? provenance.captureKind as SessionEventCaptureKind : "live",
      legacyVersion: typeof provenance?.legacyVersion === "number" ? provenance.legacyVersion : null,
      sourceMessageIndex: typeof provenance?.sourceMessageIndex === "number" ? provenance.sourceMessageIndex : null,
      ...(isSessionEventOutbound(provenance?.outbound)
        ? { outbound: { origin: provenance.outbound.origin, deliveryId: provenance.outbound.deliveryId } }
        : {}),
      ...(inboundMessageId ? { inbound: { messageId: inboundMessageId, ...(inbound?.answered === true ? { answered: true as const } : {}), ...(inbound?.ended === true ? { ended: true as const } : {}), ...(inbound?.withdrawn === true ? { withdrawn: true as const } : {}) } } : {}),
    },
  }
}

function exactKeys(value: unknown, keys: readonly string[]): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    && Reflect.ownKeys(value).length === keys.length
    && keys.every((key) => Object.prototype.hasOwnProperty.call(value, key))
}

function nonblank(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0
}

function exactIsoTime(value: unknown): value is string {
  return typeof value === "string" && Number.isFinite(Date.parse(value)) && new Date(value).toISOString() === value
}

function exactRawEvent(value: unknown, index: number): value is SessionEvent {
  if (!exactKeys(value, ["id", "sequence", "role", "content", "name", "toolCallId", "toolCalls", "attachments", "time", "relations", "provenance"])) return false
  if (!nonblank(value.id) || !Number.isSafeInteger(value.sequence) || Number(value.sequence) <= 0
    || typeof value.role !== "string" || !["system", "user", "assistant", "tool"].includes(value.role)
    || !(value.name === null || typeof value.name === "string") || !(value.toolCallId === null || typeof value.toolCallId === "string")
    || !(value.content === null || typeof value.content === "string" || Array.isArray(value.content))
    || !Array.isArray(value.attachments) || !value.attachments.every((item) => typeof item === "string")
    || !Array.isArray(value.toolCalls)) return false
  for (const call of value.toolCalls) {
    if (!exactKeys(call, ["id", "type", "function"]) || !nonblank(call.id) || call.type !== "function"
      || !exactKeys(call.function, ["name", "arguments"]) || !nonblank(call.function.name) || typeof call.function.arguments !== "string") return false
  }
  const time = value.time
  if (!exactKeys(time, ["authoredAt", "authoredAtSource", "observedAt", "observedAtSource", "recordedAt", "recordedAtSource"])
    || !(time.authoredAt === null || exactIsoTime(time.authoredAt))
    || !(time.observedAt === null || exactIsoTime(time.observedAt)) || !exactIsoTime(time.recordedAt)) return false
  for (const key of ["authoredAtSource", "observedAtSource", "recordedAtSource"]) {
    if (typeof time[key] !== "string" || !["unknown", "local", "ingest", "migration", "save"].includes(time[key])) return false
  }
  const relations = value.relations
  if (!exactKeys(relations, ["replyToEventId", "threadRootEventId", "references", "toolCallId", "supersedesEventId", "redactsEventId"])
    || !Array.isArray(relations.references) || !relations.references.every((item) => typeof item === "string")) return false
  for (const key of ["replyToEventId", "threadRootEventId", "toolCallId", "supersedesEventId", "redactsEventId"]) {
    if (relations[key] !== null && typeof relations[key] !== "string") return false
  }
  const provenance = value.provenance
  const provenanceKeys = provenance && typeof provenance === "object" && "inbound" in provenance
    ? ["captureKind", "legacyVersion", "sourceMessageIndex", "inbound"]
    : ["captureKind", "legacyVersion", "sourceMessageIndex"]
  if (!exactKeys(provenance, provenanceKeys)
    || typeof provenance.captureKind !== "string" || !["live", "synthetic", "migration"].includes(provenance.captureKind)
    || !(provenance.legacyVersion === null || Number.isSafeInteger(provenance.legacyVersion) && Number(provenance.legacyVersion) > 0)
    || !(provenance.sourceMessageIndex === null || Number.isSafeInteger(provenance.sourceMessageIndex) && Number(provenance.sourceMessageIndex) >= 0)) return false
  return isDeepStrictEqual(value, normalizeSessionEvent(value, index, time.recordedAt))
}

export function isExactRawSessionRedactionMarker(candidate: unknown, rawEvents: unknown[]): candidate is SessionEvent {
  if (!candidate || typeof candidate !== "object" || (candidate as Record<string, unknown>).role !== "system"
    || !exactRawEvent(candidate, 0) || candidate.content !== null || candidate.name !== null || candidate.toolCallId !== null
    || candidate.toolCalls.length !== 0 || candidate.attachments.length !== 0
    || candidate.time.authoredAt !== null || candidate.time.observedAt !== null
    || candidate.time.authoredAtSource !== "migration" || candidate.time.observedAtSource !== "migration" || candidate.time.recordedAtSource !== "migration"
    || candidate.provenance.captureKind !== "migration" || candidate.provenance.legacyVersion !== 2 || candidate.provenance.sourceMessageIndex !== null
    || candidate.relations.replyToEventId !== null || candidate.relations.threadRootEventId !== null || candidate.relations.references.length !== 0
    || candidate.relations.toolCallId !== null || candidate.relations.supersedesEventId !== null || !nonblank(candidate.relations.redactsEventId)
    || !Array.isArray(rawEvents)) return false
  const ids = new Set<string>()
  let previousSequence = 0
  for (const raw of rawEvents) {
    if (!raw || typeof raw !== "object") return false
    const event = raw as Record<string, unknown>
    if (!nonblank(event.id) || ids.has(event.id) || !Number.isSafeInteger(event.sequence) || Number(event.sequence) <= previousSequence) return false
    ids.add(event.id)
    previousSequence = Number(event.sequence)
  }
  const candidateIndex = rawEvents.findIndex((raw) => (raw as Record<string, unknown>).id === candidate.id)
  if (candidateIndex < 0 || !isDeepStrictEqual(rawEvents[candidateIndex], candidate)) return false
  const targetIndex = rawEvents.findIndex((raw) => (raw as Record<string, unknown>).id === candidate.relations.redactsEventId)
  if (targetIndex < 0 || targetIndex >= candidateIndex) return false
  const target = rawEvents[targetIndex]
  if (!exactRawEvent(target, targetIndex) || target.role !== "user" || target.relations.redactsEventId !== null) return false
  const attempts = rawEvents.map((raw) => (raw as { relations?: { redactsEventId?: unknown } }).relations?.redactsEventId)
  return attempts.filter((id) => id === target.id).length === 1 && !attempts.includes(candidate.id)
}

export function selectEffectiveSessionEvents(events: SessionEvent[]): SessionEvent[] {
  const hidden = new Set<string>()
  for (const event of events) {
    if (isExactRawSessionRedactionMarker(event, events)) {
      hidden.add(event.id)
      hidden.add(event.relations.redactsEventId!)
    }
  }
  return events.filter((event) => !hidden.has(event.id))
}

export function parseSessionEnvelope(raw: unknown, options: SessionEnvelopeParseOptions = {}): SessionEnvelope | null {
  const recordedAt = options.recordedAt ?? new Date().toISOString()
  const fileMtimeAt = options.fileMtimeAt ?? null
  const migrated = migrateLegacySessionEnvelope(raw, { recordedAt, fileMtimeAt })
  if (migrated) return migrated
  if (!raw || typeof raw !== "object") return null

  const record = raw as Record<string, unknown>
  if (record.version !== 2 || !Array.isArray(record.events) || !record.projection || typeof record.projection !== "object") {
    return null
  }

  const validMarkers = new Set<unknown>(record.events.filter((event) => isExactRawSessionRedactionMarker(event, record.events as unknown[])))
  let invalidMarkers = 0
  const rawEvents = record.events
    .filter((event): event is Record<string, unknown> => event != null && typeof event === "object")
    .map((event, index) => {
      const normalized = normalizeSessionEvent(event, index, recordedAt)
      const attempted = (event.relations as Record<string, unknown> | undefined)?.redactsEventId
      if (attempted !== undefined && attempted !== null && !validMarkers.has(event)) {
        normalized.relations.redactsEventId = null
        invalidMarkers++
      }
      return normalized
    })
  if (invalidMarkers > 0) emitNervesEvent({
    level: "warn", component: "heart", event: "session.redaction_marker_invalid",
    message: "invalid raw redaction authority ignored", meta: { count: invalidMarkers },
  })

  // Self-heal duplicate event ids that may have been written by concurrent
  // writers in older harness versions. Last-occurrence-wins by id (later
  // entries in the persisted file are the more recent state for that id).
  // We preserve the original document order otherwise, so projection.eventIds
  // still resolves predictably.
  const events = dedupeEventsByIdLastWins(rawEvents)
  // Before anything copies them: a session saved with hundreds of screenshots ran Node out of memory at the next save.
  leaveOldImages(events)

  const projection = record.projection as Record<string, unknown>

  const envelope: SessionEnvelope = {
    version: 2,
    events,
    projection: {
      eventIds: Array.isArray(projection.eventIds) ? projection.eventIds.filter((item): item is string => typeof item === "string") : [],
      trimmed: projection.trimmed === true,
      maxTokens: typeof projection.maxTokens === "number" ? projection.maxTokens : null,
      contextMargin: typeof projection.contextMargin === "number" ? projection.contextMargin : null,
      inputTokens: typeof projection.inputTokens === "number" ? projection.inputTokens : null,
      projectedAt: typeof projection.projectedAt === "string" ? projection.projectedAt : null,
    },
    lastUsage: normalizeUsage(record.lastUsage),
    state: normalizeContinuityState(record.state),
    approvalSuspensions: normalizeApprovalSuspensions(record.approvalSuspensions),
  }
  envelope.structuredOutputs = extractStructuredOutputsFromEvents(providerProjectionEvents(envelope), { emitTelemetry: false })
  return envelope
}

export function loadSessionEnvelopeFile(filePath: string): SessionEnvelope | null {
  try {
    const raw = fs.readFileSync(filePath, "utf-8")
    let mtime: string
    try {
      mtime = fs.statSync(filePath).mtime.toISOString()
    } catch {
      mtime = new Date().toISOString()
    }
    const envelope = parseSessionEnvelope(JSON.parse(raw), {
      recordedAt: mtime,
      fileMtimeAt: mtime,
    })
    // A busy session may not yet hold its receipt. The journal is authoritative across that gap.
    if (envelope && path.basename(path.dirname(filePath)) === "a2a") {
      const root = path.resolve(path.dirname(filePath), "../../../..")
      for (const event of envelope.events) {
        const inbound = event.provenance.inbound
        if (!inbound?.messageId.startsWith("a2a:") || inbound.answered || inbound.withdrawn) continue
        const id = inbound.messageId.slice("a2a:".length)
        const receipt = readInboundOutcome(root, "a2a", id)
        if (receipt?.id === id && receipt.sense === "a2a") markInboundOutcome(inbound, receipt.withdrawn ? "canceled" : receipt.answerRetrieved ? "answered" : receipt.outcome, receipt.failureNotified)
      }
    }
    return envelope
  } catch {
    return null
  }
}

function messageRole(msg: OpenAI.ChatCompletionMessageParam): SessionEventRole {
  return normalizeRole((msg as unknown as Record<string, unknown>).role)
}

function filterNonSystem(messages: OpenAI.ChatCompletionMessageParam[]): OpenAI.ChatCompletionMessageParam[] {
  return messages.filter((msg) => messageRole(msg) !== "system")
}

/**
 * Compare two message arrays by their non-system messages only.
 * Returns the number of matching non-system messages from the start.
 * System messages (whose content changes every turn due to live world-state)
 * are excluded so that prefix matching is not defeated by system prompt updates.
 */
function findCommonPrefixLength(a: OpenAI.ChatCompletionMessageParam[], b: OpenAI.ChatCompletionMessageParam[], captureContent = false): number {
  const aNonSys = filterNonSystem(a)
  const bNonSys = filterNonSystem(b)
  const max = Math.min(aNonSys.length, bNonSys.length)
  for (let i = 0; i < max; i++) {
    if (!messageSourcesAgree(aNonSys[i]!, bNonSys[i]!)) return i
    if (messageFingerprint(aNonSys[i]!, captureContent) !== messageFingerprint(bNonSys[i]!, captureContent)) return i
  }
  return max
}


function selectProjectedEventIds(
  currentMessages: OpenAI.ChatCompletionMessageParam[],
  currentEventIds: string[][],
  trimmedMessages: OpenAI.ChatCompletionMessageParam[],
): string[] {
  if (trimmedMessages.length === 0) return []
  const result: string[] = []
  const currentIdentities = new Set(currentMessages)
  let needle = 0
  let trimmedFingerprint: string | null = null

  for (let i = 0; i < currentMessages.length && needle < trimmedMessages.length; i++) {
    const currentMessage = currentMessages[i]!
    const trimmedMessage = trimmedMessages[needle]!

    if (currentMessage !== trimmedMessage) {
      if (currentIdentities.has(trimmedMessage)) continue
      if (!messageSourcesAgree(currentMessage, trimmedMessage)) continue
      trimmedFingerprint ??= messageFingerprint(trimmedMessage)
      if (messageFingerprint(currentMessage) !== trimmedFingerprint) continue
    }

    result.push(...currentEventIds[i]!)
    needle++
    trimmedFingerprint = null
  }

  return result
}

export interface SessionEnvelopeBuildResult {
  envelope: SessionEnvelope
  /** Effective retained events outside the projection, not deleted or archived records. */
  evictedEvents: SessionEvent[]
}

function retainedSourceEventIds(
  message: SourceMappedMessage,
  existing: ReadonlyMap<string, SessionEvent>,
  used: ReadonlySet<string>,
): string[] | null {
  const ids = message[messageSourceEventIds]
  if (!ids?.length || ids.some((id) => !existing.has(id) || used.has(id))) return null
  const originals = ids.map((id) => providerMessageFromEvent(existing.get(id)!))
  const fingerprint = messageFingerprint(message, true)
  const matches = (candidate: SourceMappedMessage): boolean => (
    candidate[messageSourceEventIds] !== undefined
    && messageSourcesAgree(candidate, message)
    && messageFingerprint(candidate, true) === fingerprint
  )
  return originals.some(matches) || sanitizeProviderMessages(originals).some(matches) ? ids : null
}

/**
 * The system prompt is rebuilt every turn (it carries live world state), so each turn used to add
 * a full copy to native history: one long-running private-runtime session held 3,773 of them (329 MB of
 * 357 MB) and parsing it ran Node out of memory. A system prompt the projection no longer uses is
 * not conversation, so it is dropped once superseded. System records without text (redaction
 * markers), events anything refers to, and the newest event (so sequence numbers never repeat)
 * are always kept.
 */
function dropSupersededSystemPrompts(
  events: SessionEvent[],
  projectionEventIds: string[],
  approvalSuspensions: SessionApprovalSuspensionCheckpoint[] | undefined,
): SessionEvent[] {
  if (projectionEventIds.length === 0) return events
  const keep = new Set(projectionEventIds)
  for (const event of events) {
    const relations = event.relations
    for (const id of [relations.replyToEventId, relations.threadRootEventId, relations.supersedesEventId, relations.redactsEventId, ...relations.references]) {
      if (id) keep.add(id)
    }
  }
  for (const id of JSON.stringify(approvalSuspensions ?? []).match(/evt-\d+/g) ?? []) keep.add(id)
  const newestSequence = events.reduce((max, event) => Math.max(max, event.sequence), -Infinity)
  const kept = events.filter((event) =>
    event.role !== "system"
    || typeof event.content !== "string"
    || keep.has(event.id)
    || event.sequence === newestSequence)
  if (kept.length < events.length) {
    emitNervesEvent({
      component: "mind",
      event: "mind.session_system_prompts_dropped",
      message: "dropped superseded system prompts from session history",
      meta: { dropped: events.length - kept.length, kept: kept.length },
    })
  }
  return kept
}

export function buildCanonicalSessionEnvelope(options: SessionEnvelopeBuildOptions): SessionEnvelopeBuildResult {
  const existing = options.existing
  // Callers pass pre-sanitized messages + pre-captured ingress times.
  const currentIngressTimes = options.currentIngressTimes ?? options.currentMessages.map(getIngressTime)
  const currentIngressRelations = options.currentIngressRelations ?? options.currentMessages.map(getIngressRelations)
  let previousMessages = options.previousMessages
  const currentMessages = options.currentMessages
  const trimmedMessages = options.trimmedMessages
  let previousProjectionGroups = existing ? providerProjectionEvents(existing).map((event) => [event.id]) : []

  // Compare only non-system messages to find the common prefix.
  // System messages change every turn (live world-state in system prompt)
  // and must not defeat prefix matching of the actual conversation.
  let nonSystemPrefix = findCommonPrefixLength(previousMessages, currentMessages, true)
  // A repaired provider message can represent several original native records.
  const repairedPrevious = sanitizeProviderMessages(previousMessages.map((message, index) =>
    withMessageSourceEventIds({ ...message }, previousProjectionGroups[index]),
  ))
  const repairedPrefix = findCommonPrefixLength(repairedPrevious, currentMessages)
  if (repairedPrefix > nonSystemPrefix) {
    previousMessages = repairedPrevious
    previousProjectionGroups = repairedPrevious.map((message: SourceMappedMessage) => message[messageSourceEventIds] ?? [])
    nonSystemPrefix = repairedPrefix
  }

  // Build a lookup of non-system previous projection IDs.
  const prevNonSystemIds: string[][] = []
  for (let i = 0; i < previousMessages.length; i++) {
    if (messageRole(previousMessages[i]!) !== "system") {
      prevNonSystemIds.push(previousProjectionGroups[i]!)
    }
  }

  // Walk currentMessages and build currentEventIds + new events.
  // Non-system messages within the prefix reuse old event IDs.
  // Other messages reuse a matching native origin or create a new event.
  const events = [...(existing?.events ?? [])]
  const sourceEvents = new Map(selectEffectiveSessionEvents(events).map((event) => [event.id, event] as const))
  const excludedSourceIds = new Set(events.filter((event) => !sourceEvents.has(event.id)).map((event) => event.id))
  const usedEventIds = new Set<string>()
  const currentEventIds: string[][] = []
  let nonSystemSeen = 0

  for (let i = 0; i < currentMessages.length; i++) {
    const sourceIds = (currentMessages[i] as SourceMappedMessage)[messageSourceEventIds]
    if (sourceIds?.some((id) => excludedSourceIds.has(id))) {
      throw new Error("cannot persist messages derived from redacted session events")
    }
    const role = messageRole(currentMessages[i]!)
    const isSystem = role === "system"
    const inPrefix = !isSystem && nonSystemSeen < nonSystemPrefix

    if (inPrefix && prevNonSystemIds[nonSystemSeen]!.every((id) => !usedEventIds.has(id))) {
      // Reuse existing event ID for this matched non-system message
      currentEventIds.push(prevNonSystemIds[nonSystemSeen]!)
      nonSystemSeen++
    } else if (isSystem && i < previousMessages.length
      && messageRole(previousMessages[i]!) === "system"
      && messageSourcesAgree(currentMessages[i]!, previousMessages[i]!)
      && previousProjectionGroups[i]!.every((id) => !usedEventIds.has(id))
      && messageFingerprint(currentMessages[i]!, true) === messageFingerprint(previousMessages[i]!, true)) {
      // System message at same position with identical content -- reuse event ID
      currentEventIds.push(previousProjectionGroups[i]!)
    } else {
      if (!isSystem) nonSystemSeen++
      const retainedIds = retainedSourceEventIds(currentMessages[i]!, sourceEvents, usedEventIds)
      if (retainedIds) {
        currentEventIds.push(retainedIds)
        for (const id of retainedIds) usedEventIds.add(id)
        continue
      }
      // Create a new event. Use nextEventSequence(events) instead of
      // `events.length + 1` so that any gap (from pruning, archive replay,
      // or self-heal dedup) cannot collide with an existing id.
      const event = buildEventFromMessage(
        currentMessages[i]!,
        nextEventSequence(events),
        options.recordedAt,
        "live",
        null,
        null,
        currentIngressTimes[i],
        currentIngressRelations[i],
      )
      events.push(event)
      currentEventIds.push([event.id])
    }
    for (const id of currentEventIds.at(-1)!) usedEventIds.add(id)
  }

  const projectionEventIds = selectProjectedEventIds(currentMessages, currentEventIds, trimmedMessages)
  const keptEvents = dropSupersededSystemPrompts(events, projectionEventIds, existing?.approvalSuspensions)

  leaveOldImagesBeforeSave(keptEvents)

  // Projection omissions are not authority to delete native history.
  const projectionIdSet = new Set(projectionEventIds)
  const effectiveEvents = selectEffectiveSessionEvents(keptEvents)
  const effectiveIds = new Set(effectiveEvents.map((event) => event.id))
  const evictedEvents = effectiveEvents.filter((event) => !projectionIdSet.has(event.id))
  const envelope: SessionEnvelope = {
    version: 2,
    events: keptEvents,
    projection: {
      eventIds: projectionEventIds.filter((id) => effectiveIds.has(id)),
      trimmed: evictedEvents.length > 0,
      maxTokens: options.projectionBasis.maxTokens,
      contextMargin: options.projectionBasis.contextMargin,
      inputTokens: options.projectionBasis.inputTokens,
      projectedAt: options.recordedAt,
    },
    lastUsage: normalizeUsage(options.lastUsage),
    state: normalizeContinuityState(options.state),
    approvalSuspensions: structuredClone(options.existing?.approvalSuspensions ?? []),
  }
  envelope.structuredOutputs = extractStructuredOutputsFromEvents(providerProjectionEvents(envelope))
  return { envelope, evictedEvents }
}

export function appendSyntheticAssistantEvent(
  envelope: SessionEnvelope,
  /** Plain assistant text, or the messages to append in order (a send_message call and its result). */
  content: string | OpenAI.ChatCompletionMessageParam[],
  recordedAt: string,
  outbound?: SessionEventOutbound,
  /** When the message was really sent, when that is earlier than now: a record that waited out another turn. */
  sentAt?: string,
): SessionEnvelope {
  // Use nextEventSequence(events) instead of `events.length + 1` so any gap
  // (from pruning, archive replay, or self-heal dedup) cannot collide with
  // an existing event id. Same fix pattern as line 1046.
  const sequence = nextEventSequence(envelope.events)
  const messages: OpenAI.ChatCompletionMessageParam[] = typeof content === "string" ? [{ role: "assistant", content }] : content
  const appended = messages.map((message, index) => {
    const event = buildEventFromMessage(message, sequence + index, recordedAt, "synthetic", null, null)
    if (outbound) event.provenance = { ...event.provenance, outbound: { origin: outbound.origin, deliveryId: outbound.deliveryId } }
    if (sentAt) event.time = { ...event.time, authoredAt: sentAt, observedAt: sentAt }
    return event
  })
  const priorIds = projectedSessionEventIds(envelope)
  const updated: SessionEnvelope = {
    ...envelope,
    events: [...envelope.events, ...appended],
    projection: {
      ...envelope.projection,
      eventIds: [...priorIds, ...appended.map((event) => event.id)],
      projectedAt: recordedAt,
      trimmed: new Set(priorIds).size < selectEffectiveSessionEvents(envelope.events).length,
    },
  }
  updated.structuredOutputs = extractStructuredOutputsFromEvents(providerProjectionEvents(updated))
  return updated
}
