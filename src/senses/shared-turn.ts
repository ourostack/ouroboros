// Shared turn runner for non-interactive senses (MCP, future senses).
// Follows the CLI pattern: resolves context, constructs InboundTurnInput,
// calls handleInboundTurn, collects response text, detects ponder deferral.
//
// Does NOT refactor CLI — CLI is stable with 2280+ tests. This is a new
// code path for new senses that follows the same pipeline pattern.

import * as os from "os"
import * as path from "path"
import * as fs from "fs"
import type { ChatCompletionMessageParam } from "openai/resources/chat/completions"
import type { ApprovalSuspensionResult, ChannelCallbacks, RunAgentOutcome } from "../heart/core"
import { shieldDelegatedBanner } from "../a2a/delegated-command"
import { runAgent } from "../heart/core"
import { getAgentRoot, setAgentName } from "../heart/identity"
import { getSenseSessionPath } from "../heart/session-path"
import { drainOutboundRecords } from "../mind/outbound-record"
import { selectEffectiveSessionEvents, stampIngressRelations, stampIngressTime, type SessionEvent, type SessionIngressRelations } from "../heart/session-events"
import { loadSession } from "../mind/context"
import { buildSystem, flattenSystemPrompt } from "../mind/prompt"
import { getChannelCapabilities, FriendResolver, FileFriendStore, accumulateFriendTokens } from "@ouro.bot/friends"
import type { IdentityProvider, Channel, FriendRecord, ResolvedContext } from "@ouro.bot/friends"
import { getPendingDir, drainPending, drainDeferredReturns } from "../mind/pending"
import { postTurnTrim, deferPostTurnPersist } from "../mind/context"
import { enforceTrustGate } from "./trust-gate"
import { erroredTurnReply, handleInboundTurn, type InboundTurnInput } from "./pipeline"

export { erroredTurnReply }
import { getSharedMcpManager } from "../repertoire/mcp-manager"
import type { McpOwner, RuntimeMcpServers } from "../repertoire/mcp-manager"
import { outwardSendTracker, type TurnSpoke } from "./turn-attempts"
import { emitNervesEvent } from "../nerves/runtime"
import type { ToolContext } from "../repertoire/tools-base"
import { readSessionTransaction, withSessionTurnLease, type SessionTurnLease } from "../mind/session-transaction"
import { stampHandedOver, stampReplyingToText, type ChatHandedOver, type OrientationFrame, type ReplyingToAuthor } from "../heart/orientation-frame"
import { withTurnExecutionLease } from "../heart/turn-execution-lease"
import type { ShepherdSession } from "./shepherd/surface"

const RESPONSE_CAP = 50_000
const OUTWARD_DELIVERY_TOOL_ACKS = new Map([
  ["settle", "(delivered)"],
  ["speak", "(spoken)"],
])

async function releaseRuntimeMcpServersAfterTurn(owner: McpOwner): Promise<void> {
  const manager = await import("../repertoire/mcp-manager")
  await manager.releaseRuntimeMcpServers(owner)
}

/**
 * Strip MiniMax-style `<think>...</think>` reasoning blocks from a response
 * string. Handles unclosed open tags (treats everything from `<think>` to
 * end of string as reasoning) and multiple blocks in sequence. Returns the
 * trimmed remainder.
 */
export function stripThinkBlocks(input: string): string {
  let out = input
  // Closed blocks first (greedy match removed by repeatedly slicing the leftmost pair).
  for (;;) {
    const open = out.indexOf("<think>")
    if (open === -1) break
    const close = out.indexOf("</think>", open + "<think>".length)
    if (close === -1) {
      // Unclosed — drop everything from <think> onward.
      out = out.slice(0, open)
      break
    }
    out = out.slice(0, open) + out.slice(close + "</think>".length)
  }
  return out.trim()
}

function assistantContentText(content: unknown): string | null {
  if (typeof content !== "string") return null
  const trimmed = content.trim()
  return trimmed ? trimmed : null
}

function parseToolStringArg(toolCall: unknown, toolName: string, argName: string): string | null {
  if (!toolCall || typeof toolCall !== "object") return null
  const fn = (toolCall as { function?: { name?: unknown; arguments?: unknown } }).function
  if (fn?.name !== toolName || typeof fn.arguments !== "string") return null

  try {
    const parsed = JSON.parse(fn.arguments) as unknown
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null
    const value = (parsed as Record<string, unknown>)[argName]
    if (typeof value !== "string") return null
    const trimmed = value.trim()
    return trimmed ? trimmed : null
  } catch {
    return null
  }
}

function hasDeliveredToolResult(
  messages: ChatCompletionMessageParam[],
  assistantIndex: number,
  toolCallId: unknown,
  toolName: "settle" | "speak",
): boolean {
  if (typeof toolCallId !== "string" || !toolCallId.trim()) return false
  const expectedAck = OUTWARD_DELIVERY_TOOL_ACKS.get(toolName)!

  for (let index = assistantIndex + 1; index < messages.length; index++) {
    const message = messages[index] as ChatCompletionMessageParam & { tool_call_id?: unknown }
    if (message.role !== "tool") return false
    if (
      message.tool_call_id === toolCallId
      && typeof message.content === "string"
      && message.content.trim() === expectedAck
    ) {
      return true
    }
  }

  return false
}

function outwardDeliveryTextFromAssistantTools(
  messages: ChatCompletionMessageParam[],
  assistantIndex: number,
): string | null {
  const assistant = messages[assistantIndex] as ChatCompletionMessageParam & { tool_calls?: unknown }
  const toolCalls = assistant.tool_calls as unknown[]

  const delivered: string[] = []
  for (let index = 0; index < toolCalls.length; index++) {
    const toolCall = toolCalls[index]
    const toolCallId = toolCall && typeof toolCall === "object"
      ? (toolCall as { id?: unknown }).id
      : undefined
    const settleAnswer = parseToolStringArg(toolCall, "settle", "answer")
    if (settleAnswer && hasDeliveredToolResult(messages, assistantIndex, toolCallId, "settle")) {
      delivered.push(settleAnswer)
      continue
    }

    const spokenMessage = parseToolStringArg(toolCall, "speak", "message")
    if (spokenMessage && hasDeliveredToolResult(messages, assistantIndex, toolCallId, "speak")) {
      delivered.push(spokenMessage)
    }
  }

  return delivered.length > 0 ? delivered.join("\n") : null
}

/**
 * Recover the text that actually reached a friend in an outward sense turn.
 *
 * Ouro runs outward channels in tool-required mode. That means the visible
 * response may be a `settle({ answer })` or `speak({ message })` tool call
 * whose assistant message has `content: null`. The authoritative delivery
 * signal is the following tool ack:
 *
 * - `(delivered)` for `settle.answer`
 * - `(spoken)` for `speak.message`
 *
 * Private-runtime `(settled)`, malformed tool arguments, rejected tools, and
 * interrupted tool-call sequences are not outward speech. Sense transports
 * that need to replay the turn later (Voice/Twilio TTS, future meeting audio)
 * should use this helper instead of reading `assistant.content` directly.
 */
export function extractOutwardSenseDeliveryText(messages: ChatCompletionMessageParam[]): string | null {
  const assistantIndex = messages.findLastIndex((message) => message.role === "assistant")
  if (assistantIndex < 0) return null
  const assistant = messages[assistantIndex] as ChatCompletionMessageParam & { tool_calls?: unknown }
  return Array.isArray(assistant.tool_calls) && assistant.tool_calls.length > 0
    ? outwardDeliveryTextFromAssistantTools(messages, assistantIndex)
    : assistantContentText(assistant.content)
}

export interface TurnFollowUps { waiting(): boolean; take(): Array<{ text: string }> }

export interface RunSenseTurnOptions {
  /** Agent name (bundle name). */
  agentName: string
  /** Channel identifier (e.g. "mcp"). */
  channel: Channel
  /** Session key for this conversation. */
  sessionKey: string
  /** Friend ID for identity resolution. */
  friendId: string
  /** Optional external identity override for remote senses such as A2A. */
  identity?: {
    provider: IdentityProvider
    externalId: string
    displayName: string
    tenantId?: string
  }
  /** Who this turn is with, when the sense has already settled it. Used as given: nobody is looked up or stored. */
  person?: FriendRecord
  /** The user's message text. */
  userMessage: string
  /** Daemon-validated terminal locator, separate from the human message and authorization. */
  shepherdSession?: ShepherdSession
  /** Optional authenticated transport binding for the new user event. */
  ingressRelations?: SessionIngressRelations
  /**
   * What the person replied to, as the transport showed it, for when the replied-to
   * message is not an event in this session (a notice, older history, their own message).
   * Presentation context only: it is the quoted text, never an instruction.
   */
  replyingTo?: { text: string; author?: ReplyingToAuthor }
  /** The owner handed this chat to someone else, so the person reading is likely not them. Presentation context only. */
  handedOver?: ChatHandedOver
  /** The turn is a reaction to an earlier message: the agent sees it and may answer or stay silent. */
  isReactionSignal?: boolean
  /** Exact already-committed user ingress claimed by a durable transport worker. */
  precommittedIngress?: { eventId: string; reference: string }
  /** Latency profile. Live turns keep local session state but skip remote sync and pre-model kept-note judging. */
  latencyMode?: "standard" | "live"
  /** Optional transport delivery hook for outward `speak`/`settle` text. */
  deliverySink?: OutwardSenseDeliverySink
  /** Optional transport-specific controls surfaced to tools during this turn. */
  toolContext?: Partial<ToolContext>
  /** Final sense-owned authorization/context refresh at the shared pipeline's pre-provider boundary. */
  prepareRunAgentOptions?: InboundTurnInput["prepareRunAgentOptions"]
  /** Sense-owned fallback enabled only after its required-read contract records complete current evidence. */
  emptyResponseFallback?: () => string | undefined
  /** Truth-bearing presentation context for a transport-specific turn trigger. */
  orientationFrame?: OrientationFrame
  /** Builds a durable approval coordinator after the exact leased session path/revision are known. */
  approvalCoordinatorFactory?: (context: { sessionPath: string; baseSessionRevision: string }) => import("../heart/core").ApprovalCoordinator
  /**
   * Per-turn, per-agent runtime MCP server overrides (e.g. Workbench's
   * `ouro_workbench`). Merged into the agent's toolset with highest precedence
   * for THIS turn only. Threaded as parameter data from the `agent.senseTurn`
   * command — never stored as module state, so it cannot leak into a concurrent
   * turn for a different agent.
   */
  runtimeMcpServers?: RuntimeMcpServers
  /** Hard turn-local tool exclusion for observe-only frontend passes. */
  disableTools?: boolean
  /** Messages the person sent while this turn runs. Each is read before the turn's next step or tool call. */
  followUps?: TurnFollowUps
  /** Ephemeral frontend pass that may not read or write normal session history. */
  disablePersistence?: boolean
  /** Test seam for the same production whole-turn lease wrapper. */
  _withSessionTurnLease?: <T>(sessionPath: string, work: (lease: SessionTurnLease) => Promise<T>) => Promise<T>
  /** Mutable per-turn metrics survive a rejected turn for durable transport receipts. */
  turnMetricsObserver?: { providerInvocationCount: number; toolInvocationCount: number }
  /** Optional caller cancellation forwarded through the full agent turn. */
  signal?: AbortSignal
  /**
   * Stop waiting in the process-wide turn queue when `signal` aborts, and throw its reason instead of running the
   * turn. Only for a caller that records the outcome of a turn it cancelled itself (see `InboundTurnInput`).
   */
  stopQueueWaitOnAbort?: boolean
  /** Called once the turn has its place in the process-wide turn queue, before it runs. */
  onTurnStart?: () => void
  /**
   * Called just before a tool that messages a person runs (after its guards pass), so a sense can note the send on
   * disk and never replay the turn into sending it again. Throwing stops that call before it runs.
   */
  onOutwardSend?: (spoke: TurnSpoke) => void | Promise<void>
  /** Optional frontend event stream for attached clients and durable journals. */
  frontendEventSink?: FrontendTurnEventSink
}

export interface FrontendTurnEvent {
  type:
    | "model_started"
    | "model_stream_started"
    | "text_delta"
    | "reasoning_delta"
    | "tool_started"
    | "tool_completed"
    | "error"
    | "text_cleared"
    | "assistant_delivery"
    | "structured_output"
  data: Record<string, unknown>
}

export interface FrontendTurnEventSink {
  onEvent(event: FrontendTurnEvent): void
}

export type OutwardSenseDeliveryKind = "speak" | "settle" | "text"

export interface OutwardSenseDelivery {
  kind: OutwardSenseDeliveryKind
  text: string
}

export interface OutwardSenseDeliveryFailure extends OutwardSenseDelivery {
  error: string
}

export interface OutwardSenseDeliverySink {
  onDelivery(delivery: OutwardSenseDelivery): Promise<void> | void
}

export interface RunSenseTurnResult {
  /** The agent's text response (accumulated from onTextChunk). */
  response: string
  /** Deprecated compatibility field. Ponder no longer implies outward deferral. */
  ponderDeferred: boolean
  /** Outward deliveries that reached the channel delivery hook, or were observed when no hook was configured. */
  deliveries: OutwardSenseDelivery[]
  /** Delivery failures observed after the model's terminal answer. Mid-turn `speak` failures are returned to the model immediately. */
  deliveryFailures: OutwardSenseDeliveryFailure[]
  /** Exact failed terminal attempt, whether or not durable session causality could be established. */
  responseDeliveryFailure?: OutwardSenseDeliveryFailure
  /** Actual model invocation callbacks observed during this turn. */
  providerInvocationCount?: number
  /** Actual tool invocation callbacks observed during this turn. */
  toolInvocationCount?: number
  /** Exact durable session path used by this turn, for transport reconciliation. */
  sessionPath?: string
  /** Existing canonical session event IDs aligned with successful outward deliveries. */
  causalSessionEventIds?: Array<string | null>
  /** Exact canonical assistant event retained for transport retry after a failed final delivery. */
  responseCausalSessionEventId?: string
  /** Structured outcome returned by the shared pipeline. */
  turnOutcome?: RunAgentOutcome | "command"
  /** Durable protected-tool suspension awaiting an external authority decision. */
  suspension?: ApprovalSuspensionResult
}

function hasAcceptedOutwardSessionAck(events: SessionEvent[], assistantIndex: number, toolCallId: unknown, toolName: "speak" | "settle"): boolean {
  if (typeof toolCallId !== "string" || !toolCallId.trim()) return false
  const expectedAck = OUTWARD_DELIVERY_TOOL_ACKS.get(toolName)!
  for (let index = assistantIndex + 1; index < events.length; index++) {
    const candidate = events[index]!
    if (candidate.role !== "tool") return false
    if (candidate.toolCallId !== toolCallId && candidate.relations?.toolCallId !== toolCallId) continue
    return candidate.toolCallId === toolCallId
      && candidate.relations?.toolCallId === toolCallId
      && candidate.provenance?.captureKind === "live"
      && Array.isArray(candidate.toolCalls)
      && candidate.toolCalls.length === 0
      && typeof candidate.content === "string"
      && candidate.content === expectedAck
  }
  return false
}

type OutwardSessionCoordinate = OutwardSenseDelivery & { eventId: string; eventIndex: number }

interface CurrentTurnEventView {
  coordinates: OutwardSessionCoordinate[]
  terminal?: OutwardSessionCoordinate
}

function newOutwardCoordinates(
  events: SessionEvent[],
  existingEventIds: ReadonlySet<string>,
  boundaryIndex: number,
): OutwardSessionCoordinate[] {
  return events.flatMap((event, eventIndex): OutwardSessionCoordinate[] => {
    if (eventIndex <= boundaryIndex || existingEventIds.has(event.id) || event.role !== "assistant" || event.provenance?.captureKind !== "live" || !Array.isArray(event.toolCalls)) return []
    const outwardTools = event.toolCalls.flatMap((call): OutwardSessionCoordinate[] => {
      const toolName = call?.function?.name
      if (toolName !== "speak" && toolName !== "settle") return []
      if (!hasAcceptedOutwardSessionAck(events, eventIndex, call.id, toolName)) return []
      const text = stripThinkBlocks(parseToolStringArg(call, toolName, toolName === "speak" ? "message" : "answer") ?? "")
      return text ? [{ kind: toolName, eventId: event.id, eventIndex, text }] : []
    })
    if (outwardTools.length > 0) return outwardTools
    if (event.toolCalls.length > 0) return []
    const text = stripThinkBlocks(typeof event.content === "string" ? event.content : "")
    return text ? [{ kind: "text", eventId: event.id, eventIndex, text }] : []
  })
}

function alignedDeliveryCoordinates(
  view: CurrentTurnEventView | null,
  attempts: Array<OutwardSenseDelivery & { delivered: boolean }>,
  finalAttemptIndex?: number,
  finalCoordinate?: OutwardSessionCoordinate,
): Array<OutwardSessionCoordinate | null> {
  if (!view) return attempts.flatMap((attempt) => attempt.delivered ? [null] : [])
  const terminalCoordinate = finalCoordinate ?? (finalAttemptIndex === undefined ? view.terminal : undefined)
  const reservedAttemptIndex = terminalCoordinate
    ? finalAttemptIndex !== undefined
      ? (attempts[finalAttemptIndex]?.delivered && attempts[finalAttemptIndex]?.kind === terminalCoordinate.kind && attempts[finalAttemptIndex]?.text === terminalCoordinate.text ? finalAttemptIndex : -1)
      : attempts.findLastIndex((attempt) => attempt.delivered && attempt.kind === terminalCoordinate.kind && attempt.text === terminalCoordinate.text)
    : -1
  const availableCoordinates = terminalCoordinate ? view.coordinates.filter((coordinate) => coordinate !== terminalCoordinate) : view.coordinates
  let nextCoordinate = 0
  return attempts.flatMap((attempt, attemptIndex) => {
    if (!attempt.delivered) return []
    if (attemptIndex === finalAttemptIndex) return finalCoordinate && finalCoordinate.kind === attempt.kind && finalCoordinate.text === attempt.text ? [finalCoordinate] : [null]
    if (attemptIndex === reservedAttemptIndex && terminalCoordinate) return [terminalCoordinate]
    const coordinateIndex = availableCoordinates.findIndex((coordinate, index) => index >= nextCoordinate && coordinate.kind === attempt.kind && coordinate.text === attempt.text)
    if (coordinateIndex < 0) return [null]
    nextCoordinate = coordinateIndex + 1
    return [availableCoordinates[coordinateIndex]!]
  })
}

function causalSessionEventIds(
  view: CurrentTurnEventView | null,
  attempts: Array<OutwardSenseDelivery & { delivered: boolean }>,
  finalAttemptIndex?: number,
  finalCoordinate?: OutwardSessionCoordinate,
): Array<string | null> {
  return alignedDeliveryCoordinates(view, attempts, finalAttemptIndex, finalCoordinate).map((coordinate) => coordinate?.eventId ?? null)
}

function currentIngressEventId(
  events: SessionEvent[],
  existingEventIds: ReadonlySet<string>,
  userMessage: string,
  precommittedIngress?: RunSenseTurnOptions["precommittedIngress"],
  ingressRelations?: SessionIngressRelations,
): string | undefined {
  const reference = ingressRelations?.references[0]
  const carriesReference = (event: SessionEvent, expected: string): boolean => Array.isArray(event.relations?.references) && event.relations.references.includes(expected)
  const matches = selectEffectiveSessionEvents(events).filter((event) => (
    event.role === "user"
    && event.content === userMessage
    && event.provenance?.captureKind === "live"
    && (precommittedIngress
      ? (
          (event.id === precommittedIngress.eventId && carriesReference(event, precommittedIngress.reference))
          || (!existingEventIds.has(event.id) && carriesReference(event, precommittedIngress.reference))
        )
      : !existingEventIds.has(event.id) && (!reference || carriesReference(event, reference)))
  ))
  return matches.length === 1 ? matches[0]!.id : undefined
}

function rawSessionEvents(value: unknown): SessionEvent[] {
  if (!value || typeof value !== "object" || Array.isArray(value)) return []
  const record = value as Record<string, unknown>
  return record.version === 2 && Array.isArray(record.events) ? record.events as SessionEvent[] : []
}

// What the agent said in a replied-to message: the settle answer it delivered, else its text.
// Only the agent's own messages are quoted; a control card or notice is not something it asked.
function spokenText(event: SessionEvent | undefined): string {
  if (event?.role !== "assistant") return ""
  for (const call of event.toolCalls) {
    if (call.function.name !== "settle") continue
    try {
      const answer = (JSON.parse(call.function.arguments) as { answer?: unknown }).answer
      if (typeof answer === "string" && answer.trim()) return answer.trim().slice(0, 1200)
    } catch { /* a malformed settle names nothing */ }
  }
  return typeof event.content === "string" ? event.content.trim().slice(0, 1200) : ""
}

function exactProjectedIngressMessage(
  existing: NonNullable<ReturnType<typeof loadSession>>,
  messages: ChatCompletionMessageParam[],
  eventId: string,
  nativeValue: unknown,
): ChatCompletionMessageParam | null {
  if (!nativeValue || typeof nativeValue !== "object" || Array.isArray(nativeValue)) return null
  const native = nativeValue as Record<string, unknown>
  if (native.version !== 2 || !native.projection || typeof native.projection !== "object" || Array.isArray(native.projection)) return null
  const projection = native.projection as Record<string, unknown>
  if (!Array.isArray(projection.eventIds)) return null
  // Authorization must inspect stored IDs before a reader filters unresolved entries.
  const projectionIds = projection.eventIds.length > 0
    ? projection.eventIds
    : projection.trimmed === true ? [] : existing.projectionEventIds
  const eventsById = new Map(existing.events.map((event) => [event.id, event] as const))
  if (eventsById.size !== existing.events.length) return null
  const seenProjectionIds = new Set<string>()
  const effectiveIds = new Set(selectEffectiveSessionEvents(existing.events).map((event) => event.id))
  const projectedEvents: SessionEvent[] = []
  for (const projectedId of projectionIds) {
    if (typeof projectedId !== "string" || !projectedId.trim() || seenProjectionIds.has(projectedId)) return null
    const event = eventsById.get(projectedId)
    if (!event) return null
    seenProjectionIds.add(projectedId)
    if (effectiveIds.has(event.id)) projectedEvents.push(event)
  }
  if (projectionIds.filter((projectedId) => projectedId === eventId).length !== 1) return null
  const projectedUsers = projectedEvents.filter((event) => event.role === "user")
  const providerUsers = messages.filter((message) => message.role === "user")
  if (projectedUsers.at(-1)?.id !== eventId || projectedUsers.length !== providerUsers.length) return null
  return providerUsers.at(-1)!
}

function currentTurnEventView(
  events: SessionEvent[],
  existingEventIds: ReadonlySet<string>,
  userMessage: string,
  precommittedIngress?: RunSenseTurnOptions["precommittedIngress"],
  ingressRelations?: SessionIngressRelations,
): CurrentTurnEventView | null {
  const eventIds = new Set<string>()
  let previousSequence = 0
  for (const event of events) {
    if (!event || typeof event !== "object" || typeof event.id !== "string" || !event.id.trim() || eventIds.has(event.id) || !Number.isSafeInteger(event.sequence) || event.sequence <= previousSequence) return null
    eventIds.add(event.id)
    previousSequence = event.sequence
  }
  const ingressEventId = currentIngressEventId(events, existingEventIds, userMessage, precommittedIngress, ingressRelations)
  if (!ingressEventId) return null
  const ingressIndex = events.findIndex((event) => event.id === ingressEventId)
  if (events.some((event, eventIndex) => eventIndex > ingressIndex && existingEventIds.has(event.id))) return null
  const coordinates = newOutwardCoordinates(events, existingEventIds, ingressIndex)
  const newestAssistantIndex = events.findLastIndex((event, eventIndex) => eventIndex > ingressIndex && event.role === "assistant")
  const terminal = coordinates.findLast((coordinate) => coordinate.eventIndex === newestAssistantIndex)
  return { coordinates, ...(terminal ? { terminal } : {}) }
}

// Lives in heart/session-path, so code that only needs the path needn't load the whole turn pipeline.
export { getSenseSessionPath }

/**
 * Run a single agent turn through the inbound pipeline.
 * Caller provides channel, session key, friend, and message;
 * this function handles all pipeline wiring.
 */
export async function runSenseTurn(options: RunSenseTurnOptions): Promise<RunSenseTurnResult> {
  options = { ...options, ...(options.shepherdSession ? { shepherdSession: Object.freeze({ ...options.shepherdSession }) } : {}) }
  const queueSignal = options.stopQueueWaitOnAbort ? options.signal : undefined
  return withTurnExecutionLease(async () => {
    options.onTurnStart?.()
    const owner = Object.freeze({ agentName: options.agentName, agentRoot: getAgentRoot(options.agentName) })
    setAgentName(owner.agentName)
    try {
      return await runSenseTurnExclusive(options, owner)
    } finally {
      if (options.runtimeMcpServers && !options.disableTools) {
        await releaseRuntimeMcpServersAfterTurn(owner)
      }
    }
  }, queueSignal)
}

async function runSenseTurnExclusive(options: RunSenseTurnOptions, owner: McpOwner): Promise<RunSenseTurnResult> {
  const { channel, sessionKey, friendId } = options
  const { agentName, agentRoot } = owner
  // Only the A2A server writes the delegated-command banner, in front of a command it admitted (its body is shielded there). On every
  // other turn, on any channel, a typed banner is marked as the sender's own words. A precommitted ingress is already stored verbatim.
  const userMessage = options.precommittedIngress || options.toolContext?.delegatedCommand ? options.userMessage : shieldDelegatedBanner(options.userMessage)

  emitNervesEvent({
    component: "senses",
    event: "senses.shared_turn_start",
    message: "shared turn runner starting",
    meta: { agentName, channel, sessionKey, friendId },
  })

  // Resolve context
  const friendsPath = path.join(agentRoot, "friends")
  const friendStore = new FileFriendStore(friendsPath)
  const capabilities = getChannelCapabilities(channel)

  // If friendId looks like a UUID, look up the friend record directly and use its identity.
  // Otherwise, resolve as a local user (same pattern as CLI sense).
  const isUuid = /^[0-9a-f]{8}-[0-9a-f]{4}-/.test(friendId)
  let resolverParams: { provider: IdentityProvider; externalId: string; displayName: string; channel: string; tenantId?: string }
  if (options.identity) {
    resolverParams = {
      provider: options.identity.provider,
      externalId: options.identity.externalId,
      displayName: options.identity.displayName,
      channel,
      ...(options.identity.tenantId ? { tenantId: options.identity.tenantId } : {}),
    }
  } else if (options.person) {
    resolverParams = { provider: "local", externalId: options.person.id, displayName: options.person.name, channel }
  } else if (isUuid) {
    const existingFriend = await friendStore.get(friendId)
    if (existingFriend) {
      // Use the friend's first external ID for resolver context
      const ext = existingFriend.externalIds?.[0]
      resolverParams = {
        provider: (ext?.provider ?? "local") as IdentityProvider,
        externalId: ext?.externalId ?? friendId,
        displayName: existingFriend.name ?? friendId,
        channel,
      }
    } else {
      resolverParams = { provider: "local", externalId: friendId, displayName: friendId, channel }
    }
  } else {
    // Treat as local user identity (username@hostname pattern)
    const username = os.userInfo().username
    resolverParams = { provider: "local", externalId: username, displayName: username, channel }
  }
  const resolver = options.person
    ? { resolve: async (): Promise<ResolvedContext> => ({ friend: options.person!, channel: capabilities }) }
    : new FriendResolver(friendStore, resolverParams)

  // Initialize MCP manager so MCP tools appear as first-class tools in the agent's tool list.
  // Runtime MCP servers (e.g. Workbench's ouro_workbench) are passed per-turn for THIS agent only.
  const mcpManager = options.disableTools
    ? undefined
    : await getSharedMcpManager({ ...owner, runtimeServers: options.runtimeMcpServers }) ?? undefined

  // Session path and loading
  const ephemeralRoot = options.disablePersistence
    ? fs.mkdtempSync(path.join(os.tmpdir(), "ouro-observe-only-"))
    : null
  const sessionDir = ephemeralRoot ?? path.join(agentRoot, "state", "sessions", friendId, channel)
  fs.mkdirSync(sessionDir, { recursive: true })
  const sessPath = ephemeralRoot
    ? path.join(ephemeralRoot, "session.json")
    : getSenseSessionPath(agentName, friendId, channel, sessionKey, agentRoot)
  const reportedSessionPath = ephemeralRoot ? undefined : sessPath
  const runWithLease = options._withSessionTurnLease ?? withSessionTurnLease
  try {
  return await runWithLease(sessPath, async (sessionTurnLease) => {
  // What this agent sent into this chat while another turn held it goes in first, so an answer to it has its question.
  if (!options.disablePersistence) drainOutboundRecords(agentRoot, friendId, channel, sessionKey, sessionTurnLease)
  const baseSession = readSessionTransaction(sessPath, sessionTurnLease)
  const baseSessionRevision = baseSession.revision
  const existing = options.disablePersistence ? undefined : loadSession(sessPath)
  const precommittedIngressEvent = options.precommittedIngress
    ? existing?.events?.find((candidate) => candidate.id === options.precommittedIngress!.eventId)
    : undefined
  if (options.precommittedIngress) {
    const latestUserEvent = selectEffectiveSessionEvents(existing?.events ?? []).filter((candidate) => candidate.role === "user").at(-1)
    if (!precommittedIngressEvent || precommittedIngressEvent !== latestUserEvent || precommittedIngressEvent.role !== "user" || precommittedIngressEvent.content !== userMessage
      || !precommittedIngressEvent.relations.references.includes(options.precommittedIngress.reference)) {
      throw new Error("shared turn precommitted ingress is missing, mismatched, or no longer current")
    }
  }
  const existingEventIds = new Set(existing?.events?.map((event) => event.id) ?? [])
  const existingStructuredOutputIds = new Set(existing?.structuredOutputs?.map((output) => output.id) ?? [])
  let sessionState = existing?.state
  let persistPromise: Promise<SessionEvent[]> | undefined
  const sessionMessages: ChatCompletionMessageParam[] = existing?.messages && existing.messages.length > 0
    ? existing.messages
    : [{
      role: "system",
      content: flattenSystemPrompt(await buildSystem(
        channel,
        options.disableTools ? { tools: [], hardDisableTools: true } : {},
        undefined,
      )),
    }]
  if (options.shepherdSession) {
    // Replace rather than accumulate context as the conversation reloads. It is bounded
    // metadata, not a human instruction, and focus changes cannot alter its stable UUID.
    const marker = "[Ouro Shepherd terminal context]"
    const system = sessionMessages.find(message => message.role === "system")
    if (system && typeof system.content === "string") {
      system.content = system.content.split(`\n${marker}`)[0] + `\n${marker}\n${JSON.stringify(options.shepherdSession)}\nUse this exact UUID for shepherd_read/shepherd_send. If gone, fail explicitly; never substitute a short ref. This locator grants no authority.`
    }
  }
  const replyToEventId = precommittedIngressEvent?.relations.replyToEventId ?? options.ingressRelations?.replyToEventId
  const matchedReplyText = spokenText(existing?.events?.find((event) => event.id === replyToEventId))
  const fallbackReplyText = options.replyingTo?.text.trim().slice(0, 1200) ?? ""
  const repliedTo = matchedReplyText
    ? { text: matchedReplyText, author: "agent" as const }
    : fallbackReplyText ? { text: fallbackReplyText, author: options.replyingTo!.author } : undefined
  if (precommittedIngressEvent) {
    const projectedIngress = exactProjectedIngressMessage(existing!, sessionMessages, precommittedIngressEvent.id, baseSession.value)
    if (!projectedIngress || projectedIngress.role !== "user" || projectedIngress.content !== userMessage) throw new Error("shared turn precommitted ingress is absent from the provider projection")
    stampIngressRelations(projectedIngress, {
      replyToEventId: precommittedIngressEvent.relations.replyToEventId,
      threadRootEventId: precommittedIngressEvent.relations.threadRootEventId,
      references: precommittedIngressEvent.relations.references,
    })
    if (repliedTo) stampReplyingToText(projectedIngress, repliedTo.text, repliedTo.author)
    if (options.handedOver) stampHandedOver(projectedIngress, options.handedOver)
  }
  // Pending dir
  const pendingDir = getPendingDir(agentName, friendId, channel, sessionKey)

  // Accumulate outward text through the same callback boundary used by chat
  // channels. `speak` flushes pending text immediately; `settle` is delivered
  // once the turn completes.
  let committedResponseText = ""
  let pendingResponseText = ""
  let terminalErrorMessage: string | undefined
  let terminalDeliveryKind: OutwardSenseDeliveryKind = "text"
  const deliveries: OutwardSenseDelivery[] = []
  const deliveryFailures: OutwardSenseDeliveryFailure[] = []
  const deliveryAttempts: Array<OutwardSenseDelivery & { delivered: boolean }> = []
  let providerInvocationCount = 0
  let toolInvocationCount = 0
  let hadReasoningChunk = false

  const commitResponseText = (text: string): void => {
    const cleaned = stripThinkBlocks(text)
    /* v8 ignore next -- deliverPending strips first; this is a defensive direct-call guard @preserve */
    if (!cleaned) return
    committedResponseText = committedResponseText
      ? `${committedResponseText}\n${cleaned}`
      : cleaned
  }

  const outwardSends = options.onOutwardSend ? outwardSendTracker(options.onOutwardSend) : null
  const deliveryErrorMessage = (error: unknown): string => error instanceof Error ? error.message : String(error)
  const emitFrontendEvent = (event: FrontendTurnEvent): void => {
    options.frontendEventSink?.onEvent(event)
  }

  const deliverPending = async (
    kind: OutwardSenseDeliveryKind,
    optionsForDelivery: { throwOnError: boolean },
  ): Promise<number | undefined> => {
    const text = stripThinkBlocks(pendingResponseText)
    pendingResponseText = ""
    if (!text) return undefined

    const delivery: OutwardSenseDelivery = { kind, text }
    const attempt = { kind, text, delivered: false }
    const attemptIndex = deliveryAttempts.length
    deliveryAttempts.push(attempt)
    try {
      await options.deliverySink?.onDelivery(delivery)
      attempt.delivered = true
      deliveries.push(delivery)
      commitResponseText(text)
      emitFrontendEvent({ type: "assistant_delivery", data: { kind, text } })
    } catch (error) {
      const failure = { ...delivery, error: deliveryErrorMessage(error) }
      deliveryFailures.push(failure)
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.shared_turn_delivery_error",
        message: "shared turn outward delivery failed",
        meta: { agentName, channel, sessionKey, friendId, kind, error: failure.error, textLength: text.length },
      })
      if (optionsForDelivery.throwOnError) throw error
      commitResponseText(text)
    }
    return attemptIndex
  }

  /* v8 ignore start — callback stubs are exercised through the pipeline integration */
  const callbacks: ChannelCallbacks = {
    settleOutputMode: "retractable_buffer",
    onModelStart: () => {
      providerInvocationCount += 1
      if (options.turnMetricsObserver) options.turnMetricsObserver.providerInvocationCount += 1
      emitFrontendEvent({ type: "model_started", data: {} })
    },
    onModelStreamStart: () => emitFrontendEvent({ type: "model_stream_started", data: {} }),
    onTextChunk: (chunk: string) => {
      pendingResponseText += chunk
      emitFrontendEvent({ type: "text_delta", data: { text: chunk } })
    },
    onReasoningChunk: (chunk: string) => {
      hadReasoningChunk = true
      emitFrontendEvent({ type: "reasoning_delta", data: { text: chunk } })
    },
    onToolStart: (name: string, args: Record<string, string>) => {
      outwardSends?.started(name, args)
      toolInvocationCount += 1
      if (options.turnMetricsObserver) options.turnMetricsObserver.toolInvocationCount += 1
      emitFrontendEvent({ type: "tool_started", data: { name, args } })
    },
    onToolDispatch: (name: string) => outwardSends?.dispatched(name),
    onToolEnd: (name: string, _summary: string, success: boolean) => {
      if (name === "settle" && success) terminalDeliveryKind = "settle"
      emitFrontendEvent({ type: "tool_completed", data: { name, summary: _summary, success } })
    },
    onError: (error: Error, severity: "transient" | "terminal") => {
      if (severity === "terminal") terminalErrorMessage = error.message
      emitFrontendEvent({ type: "error", data: { message: error.message, severity } })
    },
    onClearText: () => {
      pendingResponseText = ""
      emitFrontendEvent({ type: "text_cleared", data: {} })
    },
    flushNow: async () => { await deliverPending("speak", { throwOnError: true }) },
  }
  /* v8 ignore stop */

  // Run the pipeline
  const inboundMessages: ChatCompletionMessageParam[] = []
  if (!options.precommittedIngress) {
    const userMsg: ChatCompletionMessageParam = { role: "user", content: userMessage }
    stampIngressTime(userMsg)
    if (options.ingressRelations) stampIngressRelations(userMsg, options.ingressRelations)
    if (repliedTo) stampReplyingToText(userMsg, repliedTo.text, repliedTo.author)
    if (options.handedOver) stampHandedOver(userMsg, options.handedOver)
    inboundMessages.push(userMsg)
  }
  const turnResult = await handleInboundTurn({
    channel,
    latencyMode: options.latencyMode,
    sessionKey,
    capabilities,
    messages: inboundMessages,
    callbacks,
    sessionTurnLease,
    /* v8 ignore start — delegation wrappers; pipeline integration tested separately */
    friendResolver: { resolve: () => resolver.resolve() },
    sessionLoader: {
      loadOrCreate: () => Promise.resolve({
        messages: sessionMessages,
        sessionPath: sessPath,
        state: sessionState,
        events: existing?.events,
        structuredOutputs: existing?.structuredOutputs,
      }),
    },
    /* v8 ignore stop */
    pendingDir,
    friendStore,
    signal: options.signal,
    provider: resolverParams.provider,
    externalId: resolverParams.externalId,
    tenantId: resolverParams.tenantId,
    enforceTrustGate,
    drainPending: options.disablePersistence ? () => [] : drainPending,
    // A surface saved for a person's next message is picked up on their next
    // Telegram or voice turn too; agent channels (MCP, a2a) never take it.
    ...((channel === "telegram" || channel === "voice") && !options.disablePersistence
      ? {
        drainDeferredReturns: (deferredFriendId: string) => drainDeferredReturns(agentName, deferredFriendId),
      }
      : {}),
    runAgentOptions: {
      mcpManager,
      ...(options.disableTools ? { tools: [], hardDisableTools: true } : {}),
      ...(options.approvalCoordinatorFactory && !options.disablePersistence ? { approvalCoordinator: options.approvalCoordinatorFactory({ sessionPath: sessPath, baseSessionRevision }) } : {}),
      ...(options.latencyMode === "live" ? { skipKeptNotes: true } : {}),
      ...(options.followUps ? { isFollowUpWaiting: options.followUps.waiting, drainSteeringFollowUps: options.followUps.take } : {}),
      ...(options.orientationFrame ? { orientationFrame: options.orientationFrame } : {}),
      ...(options.isReactionSignal ? { isReactionSignal: true } : {}),
      toolContext: {
        signin: async () => undefined,
        ...(options.toolContext ? options.toolContext as ToolContext : {}),
        agentName,
        agentRoot,
        currentUserMessage: userMessage,
        ...(options.shepherdSession ? { currentShepherdSurface: Object.freeze({ ...options.shepherdSession }) } : {}),
      },
    },
    ...(options.prepareRunAgentOptions ? { prepareRunAgentOptions: options.prepareRunAgentOptions } : {}),
    /* v8 ignore start — delegation wrappers; these just forward to the real functions */
    runAgent: (msgs, cb, ch, sig, opts) => runAgent(msgs, cb, ch, sig, opts),
    postTurn: (turnMessages, sessionPathArg, usage, hooks, state) => {
      const prepared = postTurnTrim(turnMessages, usage, hooks)
      sessionState = state
      if (options.disablePersistence) return
      persistPromise = deferPostTurnPersist(sessionPathArg, prepared, usage, state)
    },
    /* v8 ignore stop */
    accumulateFriendTokens: options.disablePersistence ? async () => undefined : accumulateFriendTokens,
  })

  if (turnResult.gateResult && !turnResult.gateResult.allowed) {
    const blockedResponse = "autoReply" in turnResult.gateResult
      ? turnResult.gateResult.autoReply
      : `(blocked by trust gate: ${turnResult.gateResult.reason})`
    return {
      response: blockedResponse,
      ponderDeferred: false,
      deliveries,
      deliveryFailures,
      providerInvocationCount,
      toolInvocationCount,
      sessionPath: reportedSessionPath,
      turnOutcome: turnResult.turnOutcome ?? "blocked",
    }
  }

  if (turnResult.turnOutcome === "aborted") {
    pendingResponseText = ""
    if (persistPromise) await persistPromise
    return {
      response: "",
      ponderDeferred: false,
      deliveries,
      deliveryFailures,
      providerInvocationCount,
      toolInvocationCount,
      sessionPath: reportedSessionPath,
      turnOutcome: "aborted",
    }
  }

  if (turnResult.turnOutcome === "suspended") {
    if (!turnResult.suspension) throw new Error("suspended shared turn omitted durable approval suspension")
    pendingResponseText = ""
    return {
      response: "",
      ponderDeferred: false,
      deliveries,
      deliveryFailures,
      providerInvocationCount,
      toolInvocationCount,
      sessionPath: reportedSessionPath,
      turnOutcome: "suspended",
      suspension: turnResult.suspension,
    }
  }

  const persistedEvents = persistPromise ? await persistPromise : []
  const terminalEvents = persistedEvents.length > 0
    ? persistedEvents
    : rawSessionEvents(readSessionTransaction(sessPath, sessionTurnLease).value)
  const eventView = currentTurnEventView(
    terminalEvents,
    existingEventIds,
    userMessage,
    options.precommittedIngress,
    options.ingressRelations,
  )
  let finalDeliveryKind = terminalDeliveryKind as OutwardSenseDeliveryKind
  const acceptedTerminalOutcome = turnResult.turnOutcome === "settled" || turnResult.turnOutcome === "blocked"
  const failoverText = turnResult.turnOutcome === "errored"
    ? turnResult.failoverMessage?.trim() || (channel === "inner" ? undefined : erroredTurnReply(terminalErrorMessage))
    : undefined
  const expectsOutwardResponse = acceptedTerminalOutcome || turnResult.turnOutcome === "command" || Boolean(failoverText)
  let finalCausalCoordinate: OutwardSessionCoordinate | undefined
  if (acceptedTerminalOutcome) {
    const completionText = stripThinkBlocks(turnResult.completion?.answer ?? "")
    let authoritativeText = completionText
    if (!authoritativeText && eventView?.terminal) {
      authoritativeText = eventView.terminal.text
      finalDeliveryKind = eventView.terminal.kind
    }
    if (eventView?.terminal?.kind === finalDeliveryKind && eventView.terminal.text === authoritativeText) finalCausalCoordinate = eventView.terminal
    const terminalAlreadyDelivered = finalCausalCoordinate
      ? alignedDeliveryCoordinates(eventView, deliveryAttempts).includes(finalCausalCoordinate)
      : false
    pendingResponseText = authoritativeText && !terminalAlreadyDelivered ? authoritativeText : ""
  } else if (turnResult.turnOutcome === "command") {
    // Slash-command text is emitted directly by the pipeline and has no assistant event.
  } else if (failoverText) {
    pendingResponseText = failoverText
  } else {
    pendingResponseText = ""
  }
  if (persistPromise && options.frontendEventSink && !options.disablePersistence) {
    const currentStructuredOutputs = loadSession(sessPath)?.structuredOutputs ?? []
    for (const output of currentStructuredOutputs) {
      if (!existingStructuredOutputIds.has(output.id)) {
        emitFrontendEvent({ type: "structured_output", data: { output } })
      }
    }
  }
  const finalDeliveryAttemptIndex = await deliverPending(finalDeliveryKind, { throwOnError: false })

  const ponderDeferred = false

  // Build response
  let finalResponse: string
  const finalDeliveryAttempt = finalDeliveryAttemptIndex === undefined ? undefined : deliveryAttempts[finalDeliveryAttemptIndex]
  const responseDeliveryFailure = finalDeliveryAttempt && !finalDeliveryAttempt.delivered ? deliveryFailures.at(-1) : undefined
  const responseCausalSessionEventId = finalDeliveryAttempt && !finalDeliveryAttempt.delivered ? finalCausalCoordinate?.eventId : undefined
  // settle(answer: "", intent: "complete") is the agent choosing to say nothing, for example after a reaction.
  // A settle whose answer held only <think> reasoning is not a choice, so it still gets the diagnostic below.
  const deliberateSilence = turnResult.turnOutcome === "settled" && turnResult.completion?.intent === "complete"
    && typeof turnResult.completion.answer === "string" && turnResult.completion.answer.trim().length === 0
  if (committedResponseText.length === 0) {
    if (!expectsOutwardResponse || deliberateSilence) {
      finalResponse = ""
    } else {
      const emptyFallback = options.emptyResponseFallback?.()
      finalResponse = emptyFallback ?? (hadReasoningChunk ? "" : "(agent responded but response was empty)")
    }
  } else {
    finalResponse = committedResponseText
  }

  // Strip MiniMax-style <think>...</think> blocks from the final response.
  // When a reasoning-style model emits only a think block and no final answer
  // (no settle tool call, no post-think text), the readback path above
  // surfaces the raw saved assistant content — which includes the think tags
  // and renders as empty (or as raw reasoning) on MCP/CLI clients. Strip
  // here so the caller sees the actual delivered text. If only reasoning
  // came through and nothing else, surface a clear diagnostic message
  // instead of a blank response so the operator knows what happened.
  finalResponse = stripThinkBlocks(finalResponse)
  if (finalResponse.length === 0 && expectsOutwardResponse && !deliberateSilence) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.shared_turn_only_reasoning",
      message: "agent produced only <think> reasoning with no final answer — likely a model that closed the think tag without continuing",
      meta: { agentName, channel, sessionKey, friendId },
    })
    finalResponse = "(agent produced reasoning but no final answer this turn — try again, or check the session transcript for the trace)"
  }

  // Cap response length
  if (finalResponse.length > RESPONSE_CAP) {
    finalResponse = finalResponse.slice(0, RESPONSE_CAP) + "\n\n[truncated — response exceeded 50K characters]"
  }

  emitNervesEvent({
    component: "senses",
    event: "senses.shared_turn_end",
    message: "shared turn runner complete",
    meta: { agentName, channel, sessionKey, friendId, ponderDeferred, responseLength: finalResponse.length },
  })

  return {
    response: finalResponse,
    ponderDeferred,
    deliveries,
    deliveryFailures,
    ...(responseDeliveryFailure ? { responseDeliveryFailure } : {}),
    providerInvocationCount,
    toolInvocationCount,
    sessionPath: reportedSessionPath,
    turnOutcome: turnResult.turnOutcome,
    ...(deliveries.length > 0 ? { causalSessionEventIds: causalSessionEventIds(eventView, deliveryAttempts, finalDeliveryAttemptIndex, finalCausalCoordinate) } : {}),
    ...(responseCausalSessionEventId ? { responseCausalSessionEventId } : {}),
  }
  })
  } finally {
    if (ephemeralRoot) {
      for (const entry of fs.readdirSync(ephemeralRoot, { withFileTypes: true })) {
        if (!entry.isFile() && !entry.isSymbolicLink()) {
          throw new Error(`observe-only session cleanup found unexpected entry: ${entry.name}`)
        }
        fs.unlinkSync(path.join(ephemeralRoot, entry.name))
      }
      fs.rmdirSync(ephemeralRoot)
    }
  }
}
