// Shared per-turn pipeline for all senses.
// Senses are thin transport adapters; this module owns the common lifecycle:
//   resolve friend -> trust gate -> load session -> drain pending -> runAgent -> postTurn -> token accumulation.
//
// Transport-level concerns (BB API calls, Teams cards, readline) stay in sense adapters.

import type { ChatCompletionMessageParam } from "openai/resources/chat/completions"
import type { ApprovalSuspensionResult, ChannelCallbacks, CompletionMetadata, ProviderErrorClassification, RunAgentOptions, RunAgentOutcome } from "../heart/core"
import type { SessionTurnLease } from "../mind/session-transaction"
import type { PostTurnHooks, SessionContinuityState, UsageData } from "../mind/context"
import type { Channel, ChannelCapabilities, IdentityProvider, ResolvedContext, FriendStore } from "@ouro.bot/friends"
import type { TrustGateInput, TrustGateResult } from "./trust-gate"
import type { PendingClaim, PendingMessage } from "../mind/pending"
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../nerves/runtime"
import { parseSlashCommand, getSharedCommandRegistry } from "./commands"
import { resolveMustResolveBeforeHandoff } from "./continuity"
import { formatBridgeContext } from "../heart/bridges/manager"
import { getAgentName, getAgentRoot } from "../heart/identity"
import { readAgentConfigForAgent } from "../heart/auth/auth-flow"
import { writeAgentConfigFile } from "../heart/lane-keys"
import { buildActiveWorkFrame } from "../heart/active-work"
import { decideDelegation } from "../heart/delegation"
import { listActiveReturnObligationsForRoot, readPendingObligations } from "../arc/obligations"
import { listActivePonderPackets } from "../arc/packets"
import { listOpenEvolutionCases } from "../arc/evolution"
import {
  buildFailoverContext,
  formatCredentialProvenanceLabel,
  handleFailoverReply,
  runMachineProviderFailoverInventory,
  validateFailoverSwitchCandidate,
  type FailoverAction,
  type FailoverContext,
  type FailoverSwitchValidationResult,
} from "../heart/provider-failover"
import { refreshOpenAICodexProviderCredentials } from "../heart/providers/openai-codex-token"
import {
  appendRunLedgerRecordNonFatal,
  createRunLedgerRecord,
  runLedgerHash,
  usageMetadataFromUsageData,
  type RunLedgerLifecycle,
} from "../heart/run-ledger"
import type { ProviderLane } from "../heart/provider-lanes"
import { deriveTempo } from "../heart/tempo"
import { buildTemporalView } from "../heart/temporal-view"
import { buildStartOfTurnPacket, renderStartOfTurnPacket, buildCapabilitiesSection } from "../heart/start-of-turn-packet"
import { detectBundleState } from "../heart/bundle-state"
import { preTurnPull, postTurnPush, reconcileSyncNotices } from "../heart/sync"
import type { SyncConfig } from "../heart/config"
import { readAgentHomeElsewhere } from "../heart/daemon/agent-discovery"
import { describeSyncFailure, isBundlePushFailure, pushReason, pushStreak, readBundleSyncFailure, repeatsPushFailure, syncNoticeDir } from "../heart/sync-health"
import { getSyncConfig } from "../heart/config"
import { describeCurrentSessionTiming, stampIngressTime, type SessionEvent } from "../heart/session-events"
import { describeSessionActivityTiming, selectFreshestFriendFacingActivity } from "../heart/session-activity"
import { derivePresence, writePresence } from "../arc/presence"
import { emitEpisode } from "../arc/episodes"
import { buildTurnContext } from "../heart/turn-context"
import { formatAgentProviderVisibilityForStartOfTurn } from "../heart/provider-visibility"
import { buildOrientationFrame, withSpeakerTrust, type OrientationFrame } from "../heart/orientation-frame"
import type { StructuredOutput } from "../heart/structured-output"
import { readFlightRecorderResume, recordFlightRecorderEvent } from "../arc/flight-recorder"
import { refreshContextLossSentinel } from "../heart/context-loss-sentinel"
import { projectCareEvidence, type CareRecord } from "../arc/cares"
import { JobCrashedError, withTurnExecutionLease } from "../heart/turn-execution-lease"
import { beginTurnInFlight, isWatchedSense, watchTurnCallbacks } from "./turn-watch"
import { parseLinkCode, redeemLinkCode } from "../mind/friend-link-codes"
import { appendGatedObserve, askReplyGate, readReplyGateConfig, type ReplyGateVerdict } from "./reply-gate"
import { PENDING_MESSAGES_INTRO } from "../mind/prompt"

export interface FailoverState {
  pending: FailoverContext | null
}

export interface PrepareRunAgentOptionsInput {
  messages: ChatCompletionMessageParam[]
  currentUserMessages: ChatCompletionMessageParam[]
  resolvedContext: ResolvedContext
  runAgentOptions: RunAgentOptions
  activeCares: CareRecord[]
  careEvidenceNow: number
}

const VOICE_PENDING_MAX_AGE_MS = 15 * 60 * 1_000
const TELEGRAM_GENERIC_OUTREACH_PENDING_MAX_AGE_MS = 15 * 60 * 1_000
function renderHeldNoticeSummary(held: PendingMessage[]): PendingMessage {
  const lines = [...held]
    .sort((a, b) => a.timestamp - b.timestamp)
    .map((notice) => `- (${new Date(notice.timestamp).toISOString()}) ${notice.content}`)
  return {
    from: held[0]!.from,
    friendId: held[0]!.friendId,
    timestamp: Date.now(),
    content: `Routine notices held while they were away, not sent to them. Answer their message first, then give them one short summary of these in the same reply; do not send them as separate messages, and do not send this summary on its own.\n${lines.join("\n")}`,
  }
}

function pendingExpirationReason(channel: Channel, message: PendingMessage, now: number, agentName?: string): string | null {
  /* v8 ignore start -- pending expiry edge permutations are covered by the stale voice queue tests; this helper keeps defensive non-voice fallbacks @preserve */
  if (Number.isFinite(message.expiresAt) && Number(message.expiresAt) <= now) return "explicit_expiry"
  if (channel === "telegram"
    && agentName
    && message.from === agentName
    && !message.delegatedFrom
    && !message.obligationId
    && !message.requestId
    && Number.isFinite(message.timestamp)
    && now - message.timestamp > TELEGRAM_GENERIC_OUTREACH_PENDING_MAX_AGE_MS) {
    return "telegram_generic_outreach_freshness_window"
  }
  if (channel !== "voice") return null
  if (!Number.isFinite(message.timestamp)) return null
  return now - message.timestamp > VOICE_PENDING_MAX_AGE_MS ? "voice_freshness_window" : null
  /* v8 ignore stop */
}

function archiveExpiredPendingMessages(input: {
  agentRoot: string
  pendingDir: string
  channel: Channel
  expired: Array<{ message: PendingMessage; reason: string }>
  now: number
}): void {
  /* v8 ignore start -- archive path edge cases are defensive filesystem hygiene; stale voice expiry tests cover the normal archive path @preserve */
  if (input.expired.length === 0) return
  const pendingRoot = path.join(input.agentRoot, "state", "pending")
  const relativePendingDir = path.relative(pendingRoot, input.pendingDir)
  const archiveDir = relativePendingDir && !relativePendingDir.startsWith("..") && !path.isAbsolute(relativePendingDir)
    ? path.join(input.agentRoot, "state", "pending-expired", relativePendingDir)
    : path.join(input.agentRoot, "state", "pending-expired", input.channel)
  try {
    fs.mkdirSync(archiveDir, { recursive: true })
    input.expired.forEach(({ message, reason }, index) => {
      const stamp = Number.isFinite(message.timestamp) ? message.timestamp : input.now
      const filePath = path.join(archiveDir, `${stamp}-${index}.json`)
      fs.writeFileSync(filePath, `${JSON.stringify({
        ...message,
        expiredAt: input.now,
        expirationReason: reason,
        originalPendingDir: input.pendingDir,
      }, null, 2)}\n`, "utf-8")
    })
    /* v8 ignore stop */
    emitNervesEvent({
      component: "senses",
      event: "senses.pending_expired",
      message: "expired stale pending sense messages before model injection",
      meta: {
        channel: input.channel,
        pendingDir: input.pendingDir,
        archiveDir,
        count: String(input.expired.length),
      },
    })
  } catch (error) {
    /* v8 ignore next -- filesystem archive failures are defensive; stale voice expiry success path is covered @preserve */
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.pending_expire_archive_error",
      message: "failed to archive expired pending sense messages",
      meta: {
        channel: input.channel,
        pendingDir: input.pendingDir,
        count: String(input.expired.length),
        error: error instanceof Error ? error.message : String(error),
      },
    })
  }
}

function filterDeliverablePendingMessages(input: {
  pendingDir: string
  channel: Channel
  messages: PendingMessage[]
  now?: number
}): PendingMessage[] {
  if (input.messages.length === 0) return input.messages
  const now = input.now ?? Date.now()
  const agentName = (() => {
    try { return getAgentName() } catch { return undefined }
  })()
  const deliverable: PendingMessage[] = []
  const expired: Array<{ message: PendingMessage; reason: string }> = []
  for (const message of input.messages) {
    const reason = pendingExpirationReason(input.channel, message, now, agentName)
    if (reason) {
      expired.push({ message, reason })
    } else {
      deliverable.push(message)
    }
  }
  if (expired.length > 0) {
    try {
      archiveExpiredPendingMessages({ ...input, agentRoot: getAgentRoot(), expired, now })
    } catch (error) {
      /* v8 ignore next -- getAgentRoot failure is only reachable under broken runtime identity state @preserve */
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.pending_expire_archive_error",
        message: "failed to resolve agent root for expired pending sense message archive",
        meta: {
          channel: input.channel,
          pendingDir: input.pendingDir,
          count: String(expired.length),
          error: error instanceof Error ? error.message : String(error),
        },
      })
    }
  }
  return deliverable
}

/**
 * Emit episodes for obligation state transitions detected during a turn.
 * Exported for direct testability (avoids v8 coverage merge issues in multi-file test suites).
 */
export function emitObligationTransitionEpisodes(
  agentRoot: string,
  preTurnObligationIds: Set<string>,
  postTurnObligations: import("../arc/obligations").Obligation[],
  preTurnObligations: import("../arc/obligations").Obligation[],
): void {
  const postTurnObligationIds = new Set(postTurnObligations.map((ob) => `${ob.id}:${ob.status}`))
  for (const key of preTurnObligationIds) {
    if (!postTurnObligationIds.has(key)) {
      const [obId] = key.split(":")
      const matchedOb = postTurnObligations.find((ob) => ob.id === obId) ?? preTurnObligations.find((ob) => ob.id === obId)
      emitEpisode(agentRoot, {
        kind: "obligation_shift",
        summary: `obligation "${matchedOb?.content ?? obId}" status changed`,
        whyItMattered: "obligation state transition detected during turn",
        relatedEntities: [`obligation:${obId}`, ...(matchedOb ? [`friend:${matchedOb.origin.friendId}`] : [])],
        salience: "medium",
      })
    }
  }
}

function providerLaneForChannel(channel: Channel): ProviderLane {
  return channel === "inner" ? "inner" : "outward"
}

function latestUserAuthoredText(messages: ChatCompletionMessageParam[], continuityIngressTexts: string[] | undefined): string | undefined {
  const ingress = continuityIngressTexts?.map((entry) => entry.trim()).filter(Boolean)
  if (ingress?.length) return ingress[ingress.length - 1]
  const userMessages = messages
    .filter((message) => message.role === "user")
    .map((message) => typeof message.content === "string" ? message.content.trim() : "")
    .filter(Boolean)
  return userMessages[userMessages.length - 1]
}

export function selectCheckpointCurrentAsk(input: {
  currentUserMessage?: string
  orientationFrame?: OrientationFrame
  /** A habit turn's message is the habit's own prompt (it embeds the Arc resume), not an ask. */
  habitTurn?: boolean
}): string | null | undefined {
  // undefined leaves the recorded ask as it was, so a heartbeat neither nests its prompt into
  // the Arc nor revives an ask an earlier turn already finished.
  if (input.habitTurn) return undefined
  const frameSpeech = input.orientationFrame?.currentUserSpeech
    .map((speech) => speech.trim())
    .filter(Boolean)
    .at(-1) ?? null
  if (input.orientationFrame?.speechKind === "reaction") return frameSpeech

  const currentUtterance = input.currentUserMessage?.trim()
  return currentUtterance || frameSpeech
}

function sessionRefForFlightRecorder(session: { friendId: string; channel: Channel; key: string }): string {
  return `${session.friendId}/${session.channel}/${session.key}`
}

/** A turn that ended in one of these finished what it was asked: it replied, chose not to, or rested. */
function turnHandledItsAsk(outcome: RunAgentOutcome): boolean {
  return outcome === "settled" || outcome === "observed" || outcome === "rested"
}

function isTerminalWithoutContinuation(outcome: RunAgentOutcome, hasActiveContinuation: boolean): boolean {
  return !hasActiveContinuation && (
    outcome === "settled"
    || outcome === "observed"
    || outcome === "rested"
    || outcome === "superseded"
  )
}

function selectPostTurnContinuityState(input: {
  outcome: RunAgentOutcome
  mustResolveBeforeHandoff: boolean
  lastFriendActivityAt?: string
}): SessionContinuityState | undefined {
  const continuingState: SessionContinuityState = {
    ...(input.mustResolveBeforeHandoff ? { mustResolveBeforeHandoff: true } : {}),
    ...(typeof input.lastFriendActivityAt === "string" ? { lastFriendActivityAt: input.lastFriendActivityAt } : {}),
  }
  const clearsMustResolveBeforeHandoff = input.outcome === "settled"
    || input.outcome === "blocked"
    || input.outcome === "superseded"
    || input.outcome === "observed"
  if (!clearsMustResolveBeforeHandoff) {
    return Object.keys(continuingState).length > 0 ? continuingState : undefined
  }
  return typeof input.lastFriendActivityAt === "string"
    ? { lastFriendActivityAt: input.lastFriendActivityAt }
    : undefined
}

interface FlightRecorderArcSnapshot {
  activeObligationIds: string[]
  activeReturnObligationIds: string[]
  activePacketIds: string[]
  openEvolutionCaseIds: string[]
  recentClaimIds: string[]
  unverifiedClaimIds: string[]
}

function readPostTurnFlightRecorderArcSnapshot(agentRoot: string): FlightRecorderArcSnapshot {
  const latest = readFlightRecorderResume(agentRoot)
  return {
    activeObligationIds: readPendingObligations(agentRoot).map((obligation) => obligation.id),
    activeReturnObligationIds: listActiveReturnObligationsForRoot(agentRoot).map((obligation) => obligation.id),
    activePacketIds: listActivePonderPackets(agentRoot).map((packet) => packet.id),
    openEvolutionCaseIds: listOpenEvolutionCases(agentRoot).map((evolutionCase) => evolutionCase.id),
    recentClaimIds: latest.recentClaimIds,
    unverifiedClaimIds: latest.unverifiedClaimIds,
  }
}

function recordTurnFlightRecorderCheckpoint(input: {
  agentRoot: string
  currentSession: { friendId: string; channel: Channel; key: string; sessionPath: string }
  currentAsk: string | null | undefined
  nextSafeAction: string | null
  outcome: RunAgentOutcome
  sessionPersisted: boolean
  mustResolveBeforeHandoff: boolean
  activeObligationIds: string[]
  activeReturnObligationIds: string[]
  activePacketIds: string[]
  openEvolutionCaseIds: string[]
  recentClaimIds: string[]
  unverifiedClaimIds: string[]
}): void {
  const hasActiveContinuation = input.mustResolveBeforeHandoff
    || input.activeObligationIds.length > 0
    || input.activeReturnObligationIds.length > 0
    || input.activePacketIds.length > 0
    || input.openEvolutionCaseIds.length > 0
  const blockedBecause = [
    ...(input.outcome === "blocked" ? ["agent reported a blocker in this turn"] : []),
    ...(input.outcome === "errored" ? ["turn errored before a safe continuation was reached"] : []),
    ...(input.outcome === "aborted" ? ["turn aborted before a safe continuation was reached"] : []),
    ...(isTerminalWithoutContinuation(input.outcome, hasActiveContinuation) ? [`turn outcome ${input.outcome}; wait for new input before acting`] : []),
  ]
  const nextSafeAction = input.nextSafeAction
    ?? (blockedBecause.length > 0
      ? "inspect the latest session and wait for new input before acting"
      : "continue the current held work and update Arc/Desk with the next checkpoint")

  recordFlightRecorderEvent(input.agentRoot, {
    kind: input.sessionPersisted ? "post_turn_persisted" : "blocker_detected",
    sessionRef: sessionRefForFlightRecorder(input.currentSession),
    summary: input.sessionPersisted
      ? `persisted ${input.currentSession.channel}/${input.currentSession.key} turn with outcome ${input.outcome}`
      : `runAgent threw before session persistence for ${input.currentSession.channel}/${input.currentSession.key}`,
    currentAsk: input.currentAsk,
    ...(input.currentAsk && turnHandledItsAsk(input.outcome) ? { currentAskHandled: true } : {}),
    nextSafeAction,
    blockedBecause,
    stopBefore: blockedBecause.length > 0 ? ["acting on stale context"] : [],
    activeObligationIds: input.activeObligationIds,
    activeReturnObligationIds: input.activeReturnObligationIds,
    activePacketIds: input.activePacketIds,
    openEvolutionCaseIds: input.openEvolutionCaseIds,
    recentClaimIds: input.recentClaimIds,
    unverifiedClaimIds: input.unverifiedClaimIds,
    meta: {
      outcome: input.outcome,
      sessionPersisted: input.sessionPersisted,
      mustResolveBeforeHandoff: input.mustResolveBeforeHandoff,
      sessionPath: input.currentSession.sessionPath,
    },
  })
}

async function refreshContextLossSentinelNonFatal(input: {
  agentName: string
  agentRoot: string
  trigger: "post_turn" | "provider_failover"
}): Promise<void> {
  try {
    await refreshContextLossSentinel(input.agentName, input.agentRoot, { trigger: input.trigger })
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.context_loss_sentinel_refresh_error",
      message: `failed to refresh context-loss Sentinel for ${input.trigger}`,
      meta: {
        agentName: input.agentName,
        trigger: input.trigger,
        error: error instanceof Error ? error.message : String(error),
      },
    })
  }
}

function resolveCurrentFailoverBinding(agentName: string, lane: ProviderLane): { provider: import("../heart/identity").AgentProvider; model: string } {
  const agentRoot = getAgentRoot()
  const { config: agentConfig } = readAgentConfigForAgent(agentName, path.dirname(agentRoot))
  const fallback = lane === "inner" ? agentConfig.agentFacing : agentConfig.humanFacing
  return { provider: fallback.provider, model: fallback.model }
}

type FailoverSwitchOutcome =
  | { ok: true }
  | { ok: false; refused: true; classification: import("../heart/core").ProviderErrorClassification; message: string }

/**
 * Apply an agent-driven failover switch to agent.json, but only after
 * re-pinging the candidate. The inventory ping that produced the candidate
 * may be stale by the time the agent replies — without this preflight, a
 * "switch to <provider>" reply can move the lane onto an unreachable provider.
 *
 * Returns:
 *   { ok: true }              — preflight passed, state mutated
 *   { ok: false, refused }    — preflight failed, state untouched, caller should
 *                                surface the refusal to the agent
 * Throws on disk errors only (caught by caller as before).
 */
async function writeFailoverAgentConfigSwitch(
  agentName: string,
  action: Extract<FailoverAction, { action: "switch" }>,
): Promise<FailoverSwitchOutcome> {
  const validation: FailoverSwitchValidationResult = await validateFailoverSwitchCandidate(
    agentName,
    { provider: action.provider, model: action.model },
  )
  if (!validation.ok) {
    return { ok: false, refused: true, classification: validation.classification, message: validation.message }
  }

  const agentRoot = getAgentRoot()
  const { configPath, config } = readAgentConfigForAgent(agentName, path.dirname(agentRoot))
  const facingKey = action.lane === "inner" ? "agentFacing" : "humanFacing"
  const nextConfig = {
    ...config,
    [facingKey]: {
      ...config[facingKey],
      provider: action.provider,
      model: action.model,
    },
  }
  writeAgentConfigFile(configPath, nextConfig)
  return { ok: true }
}

function formatFailoverSwitchLabel(action: Extract<FailoverAction, { action: "switch" }>): string {
  const provenance = formatCredentialProvenanceLabel(action)
  return `${action.provider} (${action.model}${provenance ? `; ${provenance}` : ""})`
}

/**
 * Build the operational refusal context message handed back to the agent when
 * a failover switch is rejected by the preflight ping. Field-tested format:
 * lead with the refusal + reason, restate the lane that's still standing, then
 * list remaining ready alternatives so the next turn doesn't have to re-enter
 * discovery mode.
 */
function buildFailoverSwitchRefusedMessage(
  pendingContext: FailoverContext,
  refusedAction: Extract<FailoverAction, { action: "switch" }>,
  refusal: { classification: import("../heart/core").ProviderErrorClassification; message: string },
): string {
  const refusedLabel = formatFailoverSwitchLabel(refusedAction)
  const remaining = pendingContext.readyProviders.filter((candidate) => candidate.provider !== refusedAction.provider)
  const alternativesLine = remaining.length > 0
    ? `available verified alternatives right now: ${remaining.map((c) => `${c.provider} (${c.model})`).join(", ")}.`
    : "no other verified alternatives are ready right now."
  const nextMove = remaining.length > 0
    ? `next move: reply "switch to <provider>" picking one of the alternatives above, or tell the user you cannot continue and why.`
    : `next move: ask the operator to repair credentials for ${refusedAction.provider} (or another provider), or tell the user you cannot continue and why.`
  return [
    `[provider switch refused: tried to switch ${refusedAction.lane} lane to ${refusedLabel}.`,
    `reason: preflight ping failed (${refusal.classification}: ${refusal.message}).`,
    `current lane unchanged: ${pendingContext.currentProvider} / ${pendingContext.currentModel} on the ${pendingContext.currentLane} lane.`,
    alternativesLine,
    nextMove + "]",
  ].join(" ")
}


// ── Input / Output types ──────────────────────────────────────────

export interface InboundTurnInput {
  /** Which channel this turn arrives on (used for runAgent channel param). */
  channel: Channel
  /** Latency profile for synchronous transports. Live turns keep durable local state but skip remote sync and kept-note judging. */
  latencyMode?: "standard" | "live"
  /** Canonical session key for this inbound turn (defaults to "session"). */
  sessionKey?: string
  /** Capabilities of the channel (carries senseType). */
  capabilities: ChannelCapabilities
  /** The inbound user message(s) to append to the session. */
  messages: ChatCompletionMessageParam[]
  /** Raw external-user-authored text used for continuity classification before wrappers are applied. */
  continuityIngressTexts?: string[]
  /** Streaming / display callbacks for the channel adapter. */
  callbacks: ChannelCallbacks
  /** Resolves external identity into a FriendRecord + channel capabilities. */
  friendResolver: { resolve(): Promise<ResolvedContext> }
  /** Loads an existing session or creates a fresh one. */
  sessionLoader: { loadOrCreate(): Promise<{ messages: ChatCompletionMessageParam[]; sessionPath: string; state?: SessionContinuityState; events?: SessionEvent[]; structuredOutputs?: StructuredOutput[] }> }
  /** Outer adapter-owned lease spanning load, provider work, persistence, and delivery. */
  sessionTurnLease?: SessionTurnLease
  /** Directory to drain pending messages from. */
  pendingDir: string
  /** Friend store used for token accumulation. */
  friendStore: FriendStore
  /** Optional abort signal forwarded to runAgent. */
  signal?: AbortSignal
  /**
   * Stop waiting in the process-wide turn queue when `signal` aborts, and throw
   * its reason instead of running the turn. Only for a caller that records the
   * outcome of a turn it cancelled itself; without it a cancelled queued turn
   * waits its turn and then ends with turnOutcome "aborted".
   */
  stopQueueWaitOnAbort?: boolean
  /** Optional runAgent options (traceId, toolContext overrides, etc). */
  runAgentOptions?: RunAgentOptions
  /** Optional sense hook for post-gate, post-session, pre-run evidence/context augmentation. */
  prepareRunAgentOptions?: (
    input: PrepareRunAgentOptionsInput,
  ) => Promise<RunAgentOptions | void> | RunAgentOptions | void

  // ── Trust gate context (optional, defaults to safe values) ──
  /** Identity provider for trust gate. Defaults to "local". */
  provider?: IdentityProvider
  /** External ID for trust gate. Defaults to "". */
  externalId?: string
  /** Tenant ID for trust gate. */
  tenantId?: string
  /** Whether this message is from a group chat. Defaults to false. */
  isGroupChat?: boolean
  /** Whether a family member is present in the group. Defaults to false. */
  groupHasFamilyMember?: boolean
  /** Whether the sender has an existing group with family. Defaults to false. */
  hasExistingGroupWithFamily?: boolean

  // ── Dependency injection for testability ──
  enforceTrustGate: (input: TrustGateInput) => TrustGateResult
  drainPending: (pendingDir: string) => PendingMessage[]
  /**
   * When given, pending messages are claimed instead of drained: they stay on disk until a turn has handled them.
   * A turn handled them when it finished and its postTurn ran, was suspended for approval, or reached a tool call,
   * even one that was then refused (a retry could repeat what it did). Any other turn puts them back for the next one.
   */
  claimPending?: typeof import("../mind/pending").claimPending
  drainDeferredReturns?: (friendId: string) => PendingMessage[]
  /**
   * Routine notices held for the friend's return summary. They reach the turn once, as context for one summary, and
   * are deleted only when the turn finished and its postTurn ran; any other end puts them back.
   */
  claimHeldNotices?: (friendId: string) => PendingClaim
  /**
   * The sense confirms the reply reached the person: held notices stay claimed past the turn and the result carries
   * `heldNoticeDelivery`, which the sense settles once delivery is confirmed or releases when it is not.
   */
  confirmHeldNoticeDelivery?: boolean
  runAgent: (
    messages: ChatCompletionMessageParam[],
    callbacks: ChannelCallbacks,
    channel?: Channel,
    signal?: AbortSignal,
    options?: RunAgentOptions,
  ) => Promise<{ usage?: UsageData; outcome: RunAgentOutcome; completion?: CompletionMetadata; suspension?: ApprovalSuspensionResult; error?: Error; errorClassification?: ProviderErrorClassification; endedAtStepLimitWithProgress?: boolean }>
  /** Process-local failover state for this session. Channel owns this, pipeline reads/writes it. */
  failoverState?: FailoverState
  /** Set by the pipeline during failover switch — signals that a provider switch occurred this turn. */
  switchedProvider?: string
  postTurn: (
    messages: ChatCompletionMessageParam[],
    sessPath: string,
    usage?: UsageData,
    hooks?: PostTurnHooks,
    state?: SessionContinuityState,
  ) => void | Promise<unknown>
  accumulateFriendTokens: (
    store: FriendStore,
    friendId: string,
    usage?: UsageData,
  ) => Promise<unknown>
  /** Optional callback invoked after pending messages are drained. Returns prefix sections to inject before pending. */
  onPendingDrained?: (drained: PendingMessage[]) => string[]
}

export interface InboundTurnResult {
  /** The resolved context (friend + channel capabilities). Always present. */
  resolvedContext: ResolvedContext
  /** Trust gate result. Always present. */
  gateResult: TrustGateResult
  /** Usage data from runAgent. Undefined when gate rejects. */
  usage?: UsageData
  /** Structured turn outcome from runAgent, or "command" for intercepted slash commands. Undefined when gate rejects. */
  turnOutcome?: RunAgentOutcome | "command"
  /** Explicit completion metadata from runAgent when available. */
  completion?: CompletionMetadata
  /** Durable approval suspension committed by the approval coordinator. */
  suspension?: ApprovalSuspensionResult
  /** Session file path. Undefined when gate rejects. */
  sessionPath?: string
  /** The final messages array after the turn. Undefined when gate rejects. */
  messages?: ChatCompletionMessageParam[]
  /** Pending envelopes drained at turn start, including deferred returns. */
  drainedPending?: PendingMessage[]
  /** Held notices carried in this turn's return summary, awaiting the sense's delivery confirmation. */
  heldNoticeDelivery?: { confirm(): void; release(): void }
  /** If set, the turn errored and this message should be shown to the user for failover. */
  failoverMessage?: string
  /** If set, a provider switch was executed via failover reply. */
  switchedProvider?: string
  /** If turnOutcome is "command", the action from the dispatched command (exit, new, response). */
  commandAction?: "exit" | "new" | "response"
  /** Number of automatic continuation turns started after hitting the step ceiling with progress. */
  autoContinuations?: number
}

/** Default maximum automatic continuation turns after a turn hits the hard step ceiling with progress. */
export const DEFAULT_MAX_AUTO_CONTINUATIONS = 2

export const STEP_LIMIT_AUTO_CONTINUE_PROMPT =
  "Continue your work in progress from where the previous turn reached its step limit."

function shouldAutoContinueStepLimit(
  result: Awaited<ReturnType<InboundTurnInput["runAgent"]>>,
  channel: Channel,
  signal?: AbortSignal,
): boolean {
  return result.endedAtStepLimitWithProgress === true
    && (result.outcome === "settled" || result.outcome === "rested")
    && channel !== "voice"
    && !signal?.aborted
}

async function resolveMaxAutoContinuations(): Promise<number> {
  try {
    const { getContextConfig } = await import("../heart/config")
    const configured = getContextConfig().maxAutoContinuations
    if (Number.isInteger(configured)) return Math.max(0, configured as number)
  } catch {
    // Config may be unavailable when no agent bundle is loaded.
  }
  return DEFAULT_MAX_AUTO_CONTINUATIONS
}

async function hasNewPendingWork(pendingDir: string): Promise<boolean> {
  const { hasNewMessages } = await import("../mind/pending")
  return hasNewMessages(pendingDir)
}

function prependTurnSections(
  message: ChatCompletionMessageParam,
  sections: string[],
): ChatCompletionMessageParam {
  /* v8 ignore next -- defensive: only user messages with non-empty sections reach here @preserve */
  if (message.role !== "user" || sections.length === 0) return message
  const prefix = sections.join("\n\n")

  /* v8 ignore start -- defensive: multipart content branch; non-string user messages are rare @preserve */
  if (typeof message.content === "string") {
    return {
      ...message,
      content: `${prefix}\n\n${message.content}`,
    }
  }

  return {
    ...message,
    content: [
      { type: "text" as const, text: `${prefix}\n\n` },
      ...message.content,
    ],
  }
  /* v8 ignore stop */
}

// ── Pipeline ──────────────────────────────────────────────────────

let _lastSessionKey: string | null = null

function runAgentOptionContextPacketIds(options: RunAgentOptions): string[] {
  return Array.isArray(options.contextPacketIds) ? options.contextPacketIds : []
}

function mergeRunAgentContextPacketIds(
  left: string[] | undefined,
  right: string[] | undefined,
): string[] | undefined {
  const merged = [
    ...(Array.isArray(left) ? left : []),
    ...(Array.isArray(right) ? right : []),
  ].filter((value) => typeof value === "string" && value.trim().length > 0)
  return merged.length > 0 ? [...new Set(merged)] : undefined
}

function mergePreparedRunAgentOptions(base: RunAgentOptions, prepared: RunAgentOptions | void): RunAgentOptions {
  if (!prepared) return base
  const contextPacketIds = mergeRunAgentContextPacketIds(base.contextPacketIds, prepared.contextPacketIds)
  const { contextPacketIds: _baseContextPacketIds, ...baseOptions } = base
  const { contextPacketIds: _preparedContextPacketIds, ...preparedOptions } = prepared
  const merged: RunAgentOptions = {
    ...baseOptions,
    ...preparedOptions,
    ...(contextPacketIds ? { contextPacketIds } : {}),
  }
  if (prepared.toolContext) {
    const toolContext = {
      ...base.toolContext,
      ...prepared.toolContext,
    }
    merged.toolContext = {
      ...toolContext,
      signin: toolContext.signin ?? (async () => undefined),
    }
  }
  return merged
}

function buildInboundRunLedgerInput(input: {
  agentName: string
  channel: Channel
  senseType: string
  sessionKey: string
  sessionPath: string
  friendId: string
  currentUserMessage?: string
  startedAt: string
  runAgentOptions: RunAgentOptions
}) {
  const target = {
    channel: input.channel,
    senseType: input.senseType,
    sessionKey: input.sessionKey,
    sessionPath: input.sessionPath,
    friendId: input.friendId,
    currentUserHash: input.currentUserMessage ? runLedgerHash(input.currentUserMessage) : null,
    traceId: input.runAgentOptions.traceId ?? null,
  }
  return {
    agent: input.agentName,
    triggerType: "inbound" as const,
    sourceKind: "sense" as const,
    senseOrHabit: String(input.channel),
    startedAt: input.startedAt,
    target,
    idempotencyScope: {
      channel: input.channel,
      sessionKey: input.sessionKey,
      friendId: input.friendId,
      currentUserHash: target.currentUserHash,
      traceId: input.runAgentOptions.traceId ?? null,
    },
    provider: "unknown",
    model: "unknown",
    sessionRef: {
      channel: String(input.channel),
      keyHash: runLedgerHash(input.sessionKey),
    },
    contextPacketIds: runAgentOptionContextPacketIds(input.runAgentOptions),
  }
}

function prepareInboundRunLedger(input: Omit<Parameters<typeof buildInboundRunLedgerInput>[0], "agentName">): {
  agentRoot: string
  recordInput: ReturnType<typeof buildInboundRunLedgerInput>
} | null {
  try {
    return {
      agentRoot: getAgentRoot(),
      recordInput: buildInboundRunLedgerInput({
        ...input,
        agentName: getAgentName(),
      }),
    }
  } catch {
    return null
  }
}

/**
 * Commit the turn's edits now, then let the push run without awaiting it, so
 * the reply is not held for the network. A later edit is not in this commit;
 * the next turn commits it whole.
 */
async function askGroupReplyGate(messages: ChatCompletionMessageParam[], signal?: AbortSignal): Promise<ReplyGateVerdict> {
  let agentName
  let config
  try {
    agentName = getAgentName()
    config = readReplyGateConfig(agentName)
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.reply_gate_config_error",
      message: "could not read replyGate from agent.json, so the turn runs without the gate",
      meta: { error: error instanceof Error ? error.message : String(error) },
    })
    return { reply: true, reason: "failed" }
  }
  return askReplyGate({ agentName, config, messages, signal })
}

export function startPostTurnSync(agentRoot: string, config: SyncConfig): void {
  let result: ReturnType<typeof postTurnPush>
  try {
    result = postTurnPush(agentRoot, config)
  } catch (err) {
    // In the turn's `finally`: a throw here would replace the turn's result.
    emitNervesEvent({
      level: "error",
      component: "senses",
      event: "senses.post_turn_sync_error",
      message: "post-turn sync threw",
      meta: { agentRoot, error: err instanceof Error ? err.message : String(err) },
    })
    return
  }
  result.push?.catch((err: unknown) => {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.post_turn_push_rejected",
      message: "post-turn push rejected",
      meta: { agentRoot, error: err instanceof Error ? err.message : String(err) },
    })
  })
}

/**
 * What every outward sense says when a turn errors and provider failover has nothing to say.
 * Such turns used to end in silence: the owner saw no reply, prodded, and later got
 * the late answer followed by a greeting to a prod (D-004); the step-limit stop was the
 * observed cause (D-007). The engine still refuses to answer without evidence.
 */
export function erroredTurnReply(errorMessage: string | undefined): string {
  return /iteration limit exhausted/u.test(errorMessage ?? "")
    ? "I hit my step limit in the middle of that job and couldn't finish it. Tell me to continue and I'll pick up from where I stopped."
    : "I couldn't finish that one: something went wrong before I had an answer. Ask me again and I'll retry."
}

export async function handleInboundTurn(input: InboundTurnInput): Promise<InboundTurnResult> {
  return withTurnExecutionLease(
    () => handleWatchedInboundTurn(input),
    input.stopQueueWaitOnAbort ? input.signal : undefined,
  )
}

/**
 * Records the turn while it runs, so status can show a sense whose turn has stopped moving. The caller's input keeps
 * its identity (the turn writes back to it); only its callbacks are swapped for the watched ones, and put back after.
 */
async function handleWatchedInboundTurn(input: InboundTurnInput): Promise<InboundTurnResult> {
  if (!isWatchedSense(input.channel)) return handleInboundTurnExclusive(input)
  let agentRoot: string
  try {
    agentRoot = getAgentRoot()
  } catch {
    // No agent named in this process, so there is nowhere to record the turn. Watching must never stop a turn.
    return handleInboundTurnExclusive(input)
  }
  const watch = beginTurnInFlight(agentRoot, input.channel, input.sessionKey ?? "session")
  const callbacks = input.callbacks
  input.callbacks = watchTurnCallbacks(callbacks, watch)
  try {
    return await handleInboundTurnExclusive(input)
  } finally {
    input.callbacks = callbacks
    watch.finish()
  }
}

async function handleInboundTurnExclusive(input: InboundTurnInput): Promise<InboundTurnResult> {
  // Continuity resumption is structured caller intent. Never infer it from the
  // current message or from similarity to prior obligations.
  const resumePriorWork = input.runAgentOptions?.resumePriorWork === true

  // Reset session-scoped state when the session changes
  const sessionKey = `${input.channel}/${input.sessionKey ?? "session"}`
  if (sessionKey !== _lastSessionKey) {
    _lastSessionKey = sessionKey
    // Reset file-state cache and scrutiny tracking for the new session
    const { fileStateCache } = await import("../mind/file-state")
    const { resetSessionModifiedFiles } = await import("../mind/scrutiny")
    fileStateCache.clear()
    resetSessionModifiedFiles()
  }

  // Step 0: Check for pending failover reply
  if (input.failoverState?.pending) {
    const userText = input.messages
      .filter((m) => m.role === "user")
      .map((m) => typeof m.content === "string" ? m.content : /* v8 ignore next -- defensive: multipart content fallback @preserve */ "")
      .join(" ")
      .trim()
    const pendingContext = input.failoverState.pending
    const failoverAction = handleFailoverReply(userText, pendingContext)
    const failoverAgentName = pendingContext.agentName
    input.failoverState.pending = null // always clear before acting
    if (failoverAction.action === "switch") {
      let switchOutcome: FailoverSwitchOutcome | null = null
      try {
        switchOutcome = await writeFailoverAgentConfigSwitch(failoverAgentName, failoverAction)
      /* v8 ignore start -- defensive: write failure during provider switch @preserve */
      } catch (switchError) {
        emitNervesEvent({
          level: "error",
          component: "senses",
          event: "senses.failover_switch_error",
          message: `failed to switch ${failoverAction.lane} provider lane to ${failoverAction.provider}`,
          meta: { agentName: failoverAgentName, lane: failoverAction.lane, provider: failoverAction.provider, model: failoverAction.model, error: switchError instanceof Error ? switchError.message : String(switchError) },
        })
      }
      /* v8 ignore stop */
      if (switchOutcome?.ok) {
        emitNervesEvent({
          component: "senses",
          event: "senses.failover_switch",
          message: `switched ${failoverAction.lane} provider lane to ${failoverAction.provider} via failover`,
          meta: {
            agentName: failoverAgentName,
            lane: failoverAction.lane,
            provider: failoverAction.provider,
            model: failoverAction.model,
            credentialRevision: failoverAction.credentialRevision,
            source: failoverAction.source,
          },
        })
        // Replace "switch to <provider>" with a context message for the agent.
        // The session already has the user's original question from the failed turn.
        // The agent needs to know what happened so it can respond appropriately.
        const newProviderLabel = formatFailoverSwitchLabel(failoverAction)
        input.messages = [{
          role: "user" as const,
          content: `[provider switch: ${pendingContext.errorSummary}. switched ${failoverAction.lane} lane to ${newProviderLabel}. your conversation history is intact — respond to the user's last message.]`,
        }]
        input.switchedProvider = failoverAction.provider
      } else if (switchOutcome && !switchOutcome.ok) {
        // Preflight refused the switch — the candidate provider is not actually
        // reachable right now. Keep the existing lane intact and tell the agent
        // what happened so it can pick something else next turn.
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.failover_switch_refused",
          message: `refused failover switch of ${failoverAction.lane} lane to ${failoverAction.provider}: ${switchOutcome.message}`,
          meta: {
            agentName: failoverAgentName,
            lane: failoverAction.lane,
            provider: failoverAction.provider,
            model: failoverAction.model,
            classification: switchOutcome.classification,
            error: switchOutcome.message,
          },
        })
        input.messages = [{
          role: "user" as const,
          content: buildFailoverSwitchRefusedMessage(pendingContext, failoverAction, switchOutcome),
        }]
      }
      // Switch failed OR succeeded — either way, fall through to normal processing.
    } else if (failoverAction.action === "refresh") {
      const refresh = failoverAction.provider === "openai-codex"
        ? await refreshOpenAICodexProviderCredentials(failoverAgentName, {
            force: true,
            reason: "failover-reply",
          })
        : { ok: false as const, actor: "human-required" as const, message: `provider ${failoverAction.provider} does not support chat-driven refresh` }
      if (refresh.ok) {
        emitNervesEvent({
          component: "senses",
          event: "senses.failover_refresh",
          message: `refreshed ${failoverAction.provider} provider credentials via failover`,
          meta: {
            agentName: failoverAgentName,
            lane: failoverAction.lane,
            provider: failoverAction.provider,
            refreshed: refresh.refreshed,
          },
        })
        input.messages = [{
          role: "user" as const,
          content: `[provider refresh: ${pendingContext.errorSummary}. refreshed ${failoverAction.provider} credentials for the ${failoverAction.lane} lane. your conversation history is intact — respond to the user's last message.]`,
        }]
      } else {
        emitNervesEvent({
          level: refresh.actor === "human-required" ? "warn" : "error",
          component: "senses",
          event: "senses.failover_refresh_error",
          message: `failed to refresh ${failoverAction.provider} provider credentials via failover`,
          meta: {
            agentName: failoverAgentName,
            lane: failoverAction.lane,
            provider: failoverAction.provider,
            actor: refresh.actor,
            error: refresh.message,
          },
        })
        input.messages = [{
          role: "user" as const,
          content: `[provider refresh failed: tried to refresh ${failoverAction.provider} for the ${failoverAction.lane} lane. actor: ${refresh.actor}. reason: ${refresh.message}. current lane unchanged: ${pendingContext.currentProvider} / ${pendingContext.currentModel}. If ready alternatives are listed in the prior failover message, switch to one; otherwise tell the user the concrete human-required auth step.]`,
        }]
      }
    }
  }

  const firstUserMsg = input.messages.find((m) => m.role === "user")
  const userText = firstUserMsg
    ? (typeof firstUserMsg.content === "string"
      ? firstUserMsg.content
      : Array.isArray(firstUserMsg.content)
        ? (firstUserMsg.content.find((p: any) => p.type === "text") as any)?.text ?? ""
        : /* v8 ignore next -- defensive: content is always string or array @preserve */ "")
    : ""

  // Step 0b: Slash command interception (before friend resolution / agent turn)
  {
    const parsed = parseSlashCommand(userText)
    if (parsed) {
      const registry = getSharedCommandRegistry()
      const dispatchResult = registry.dispatch(parsed.command, { channel: input.channel })
      if (dispatchResult.handled && dispatchResult.result) {
        emitNervesEvent({
          component: "senses",
          event: "senses.pipeline_command",
          message: `slash command intercepted: /${parsed.command}`,
          meta: { command: parsed.command, channel: input.channel },
        })
        if (dispatchResult.result.message) {
          input.callbacks.onTextChunk(dispatchResult.result.message)
        }
        // Return a minimal result — no agent turn, no session write
        const resolvedContext = await input.friendResolver.resolve()
        return {
          resolvedContext,
          gateResult: { allowed: true },
          turnOutcome: "command",
          commandAction: dispatchResult.result.action,
        }
      }
    }
  }

  // Step 1: Resolve friend
  const resolvedContext = await input.friendResolver.resolve()

  emitNervesEvent({
    component: "senses",
    event: "senses.pipeline_start",
    message: "inbound turn pipeline started",
    meta: {
      channel: input.channel,
      friendId: resolvedContext.friend.id,
      senseType: input.capabilities.senseType,
    },
  })

  // Step 1b: Identity link code. Runs before the trust gate so an identity the agent
  // does not trust yet can prove it belongs to someone it does. Never a model turn.
  if (input.channel !== "inner" && parseLinkCode(userText)) {
    const agentRoot = getAgentRoot()
    const redemption = (await redeemLinkCode({
      agentRoot,
      friendsDir: path.join(agentRoot, "friends"),
      store: input.friendStore,
      text: userText,
      claimant: resolvedContext.friend,
      channel: input.channel,
      isGroupChat: input.isGroupChat ?? false,
    }))!
    input.callbacks.onTextChunk(redemption.reply)
    return {
      resolvedContext: redemption.status === "linked" ? { ...resolvedContext, friend: redemption.friend } : resolvedContext,
      gateResult: { allowed: true },
      turnOutcome: "command",
      commandAction: "response",
    }
  }

  // Step 2: Trust gate
  const gateInput: TrustGateInput = {
    friend: resolvedContext.friend,
    provider: input.provider ?? "local",
    externalId: input.externalId ?? "",
    tenantId: input.tenantId,
    channel: input.channel,
    senseType: input.capabilities.senseType,
    isGroupChat: input.isGroupChat ?? false,
    groupHasFamilyMember: input.groupHasFamilyMember ?? false,
    hasExistingGroupWithFamily: input.hasExistingGroupWithFamily ?? false,
  }

  const gateResult = input.enforceTrustGate(gateInput)

  // Gate rejection: return early, no agent turn
  if (!gateResult.allowed) {
    emitNervesEvent({
      component: "senses",
      event: "senses.pipeline_gate_reject",
      message: "trust gate rejected inbound turn",
      meta: {
        channel: input.channel,
        friendId: resolvedContext.friend.id,
        reason: gateResult.reason,
      },
    })

    return {
      resolvedContext,
      gateResult,
    }
  }

  // Step 3: Load/create session
  const session = await input.sessionLoader.loadOrCreate()
  if (input.sessionTurnLease && path.resolve(session.sessionPath) !== input.sessionTurnLease.sessionPath) {
    throw new Error(`leased session path mismatch: expected ${input.sessionTurnLease.sessionPath}, loaded ${path.resolve(session.sessionPath)}`)
  }
  const sessionMessages = session.messages
  const sessionEvents = session.events ?? []
  let mustResolveBeforeHandoff = resolveMustResolveBeforeHandoff(
    session.state?.mustResolveBeforeHandoff === true,
    input.continuityIngressTexts,
  )
  const lastFriendActivityAt = input.channel === "inner"
    ? session.state?.lastFriendActivityAt
    : new Date().toISOString()
  const currentObligation = input.continuityIngressTexts
    ?.map((text) => text.trim())
    .filter((text) => text.length > 0)
    .at(-1)
  const currentSession = {
    friendId: resolvedContext.friend.id,
    channel: input.channel,
    key: input.sessionKey ?? "session",
    sessionPath: session.sessionPath,
  }
  const currentSessionTiming = describeCurrentSessionTiming(sessionEvents)

  // Step 3b: Pre-turn sync pull (opt-in) — MUST happen before any continuity state reads
  // so that obligations, episodes, cares, etc. reflect the latest remote state.
  let syncFailure: string | undefined
  let pendingPush: string | undefined
  let syncConfig: import("../heart/config").SyncConfig = { enabled: false, remote: "origin" }
  const liveLatencyMode = input.latencyMode === "live"
  let declinedForHome = false
  let pendingClaim: PendingClaim | undefined
  let syncClaim: PendingClaim | undefined
  let heldNoticeClaim: PendingClaim | undefined
  let handedOffHeldNotices = false
  let turnActed = false
  let turnThrew = false
  try { syncConfig = getSyncConfig() } catch { /* config not available */ }

  // Wrap the turn body in try/finally so postTurnPush always runs — even on
  // error or early-return failover paths.
  try {
  if (syncConfig.enabled && !liveLatencyMode) {
    const agentRoot = getAgentRoot()
    const pullResult = await preTurnPull(agentRoot, syncConfig)
    if (!pullResult.ok) {
      syncFailure = pullResult.error
    }
    // A matching fetch failure is already covered by the private push incident.
    if (fs.existsSync(path.join(agentRoot, "state", "pending-sync.json"))) {
      const failure = readBundleSyncFailure(agentRoot)
      const push = pushStreak(failure)
      if (failure && push && syncFailure && repeatsPushFailure(syncFailure, failure)) syncFailure = undefined
      if (failure && push && isBundlePushFailure(failure)) {
        pendingPush = pushReason(push)
      } else if (!syncFailure) {
        syncFailure = failure ? `bundle ${describeSyncFailure(failure)}` : "bundle sync failed earlier; state/pending-sync.json is unreadable"
      }
    }
  }

  // Each agent runs on one machine. If the (just pulled) lease names another
  // machine, this machine must not act for the agent, even before its daemon
  // has noticed and stopped it. Nothing is written, so nothing is pushed.
  // Leases travel only through bundle sync, so only synced bundles can move.
  const homeElsewhere = syncConfig.enabled ? readAgentHomeElsewhere(getAgentRoot()) : null
  if (homeElsewhere) {
    declinedForHome = true
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.turn_declined_homed_elsewhere",
      message: "declined a turn for an agent homed on another machine",
      meta: { channel: input.channel, homeMachineId: homeElsewhere.machineId, homeMachineName: homeElsewhere.machineName },
    })
    return { resolvedContext, gateResult }
  }

  // Build the turn context snapshot — centralizes all state reads
  const ctx = await buildTurnContext({
    currentSession,
    channel: input.channel,
    friendStore: input.friendStore,
  })
  // A stale daemon socket isn't evidence that the private runtime is running. The local CLI keeps its status hint.
  if (input.channel === "cli" && !syncFailure) syncFailure = pendingPush
  ctx.syncFailure = syncFailure
  const { activeBridges, sessionActivity, pendingObligations, codingSessions, otherCodingSessions, backgroundOperations } = ctx
  const bridgeContext = formatBridgeContext(activeBridges) || undefined
  const activeWorkFrame = buildActiveWorkFrame({
    currentSession,
    currentObligation,
    mustResolveBeforeHandoff,
    inner: ctx.innerWorkState,
    bridges: activeBridges,
    codingSessions,
    backgroundOperations,
    otherCodingSessions,
    pendingObligations,
    friendActivity: sessionActivity,
    targetCandidates: ctx.targetCandidates,
    innerReturnObligations: ctx.returnObligations,
  })
  const friendContactTiming = describeSessionActivityTiming(
    selectFreshestFriendFacingActivity(sessionActivity),
    { prefix: "freshest friend-facing contact" },
  )
  const delegationDecision = decideDelegation({
    channel: input.channel,
    ingressTexts: input.continuityIngressTexts ?? [],
    activeWork: activeWorkFrame,
    mustResolveBeforeHandoff,
  })

  // Step 4: Drain deferred friend returns, then ordinary per-session pending.
  const deferredReturns = input.channel === "inner"
    ? []
    : (input.drainDeferredReturns?.(resolvedContext.friend.id) ?? [])
  heldNoticeClaim = input.channel === "inner" ? undefined : input.claimHeldNotices?.(resolvedContext.friend.id)
  const heldNoticeSummary = heldNoticeClaim && heldNoticeClaim.messages.length > 0
    ? [renderHeldNoticeSummary(heldNoticeClaim.messages)]
    : []
  pendingClaim = input.claimPending?.(input.pendingDir)
  // Scoped prompts omit pending messages. Never claim or charge a retry for an advisory they cannot see.
  if (input.channel === "inner" && !input.runAgentOptions?.toolContext?.relationshipAuthorization) {
    // A transient outage can outlast its grace period between health checks, including across a restart.
    if (syncConfig.enabled && !liveLatencyMode && input.claimPending && !input.runAgentOptions?.habitSession) {
      const agentRoot = getAgentRoot()
      if (fs.existsSync(path.join(agentRoot, "state", "pending-sync.json"))) reconcileSyncNotices(agentRoot, "turn")
    }
    const notices = syncNoticeDir(input.pendingDir)
    if (fs.existsSync(notices)) syncClaim = input.claimPending?.(notices, { advisory: true })
  }
  const sessionPending = pendingClaim ? pendingClaim.messages : input.drainPending(input.pendingDir)
  // A deferred return was saved for the friend's next message, whenever that comes, so a
  // sense's freshness window for its own pending never drops it.
  const pending = [
    ...heldNoticeSummary,
    ...deferredReturns,
    ...filterDeliverablePendingMessages({
      pendingDir: input.pendingDir,
      channel: input.channel,
      messages: sessionPending,
    }),
  ]
  // Expired messages were archived just now; reading them again next turn would archive them again.
  const expiredPending = sessionPending.filter((message) => !pending.includes(message))
  if (expiredPending.length > 0) pendingClaim?.settle(expiredPending)
  // A turn whose tool call reaches its handler may act on its pending messages, so they are marked just before it runs:
  // if the turn dies, the next one is told that part may be done. A call refused before its handler, or a find_tools
  // lookup, has done nothing, so it marks nothing.
  const turnCallbacks: ChannelCallbacks = pendingClaim
    ? {
      ...input.callbacks,
      onToolDispatch(name: string) {
        // The sense's own hook goes first: when it stops the call (it could not note a send), nothing was acted on.
        const noted = input.callbacks.onToolDispatch?.(name)
        const finish = (): void => {
          if (!turnActed) {
            turnActed = true
            pendingClaim?.acting()
          }
        }
        if (noted instanceof Promise) return noted.then(finish)
        finish()
      },
    }
    : input.callbacks

  const promotedPendingUserMessages = input.channel === "inner"
    ? pending
      .filter((message) => message.from === "ouro-cli" && message.content.trim().length > 0)
      .map((message): ChatCompletionMessageParam => ({ role: "user", content: message.content }))
    : []
  const backgroundPendingMessages = promotedPendingUserMessages.length > 0
    ? pending.filter((message) => message.from !== "ouro-cli")
    : pending
  const promptMessages = [
    ...backgroundPendingMessages.map(({ from, content }) => ({ from, content })),
    ...(syncClaim?.messages ?? []).map(({ from, content }) => ({ from, content, advisory: true })),
  ]

  // Assemble messages: session messages + pending + inbound user messages
  // NOTE: live world-state checkpoint and pending messages are rendered via buildSystem (system prompt sections)
  const extraPrefixSections = input.onPendingDrained?.(pending) ?? []
  // extraPrefixSections from onPendingDrained still prepend to user message (e.g., private-runtime wakes)
  if (extraPrefixSections.length > 0 && input.messages.length > 0) {
    input.messages[0] = prependTurnSections(input.messages[0], extraPrefixSections)
  }

  // The orientation frame quotes what was said, so it reads the messages without their label.
  const spokenMessages = [...sessionMessages, ...input.messages, ...promotedPendingUserMessages]
  // Placed bare under the wake-up text, an `ouro msg` message reads as more of the agent's own notes and is ignored.
  const labelledPendingUserMessages = promotedPendingUserMessages.map((message, index): ChatCompletionMessageParam => ({
    role: "user",
    content: `${index === 0 ? `${PENDING_MESSAGES_INTRO}\n` : ""}- sent with \`ouro msg\`: ${message.content as string}`,
  }))

  // Append user messages from the inbound turn
  for (const msg of [...input.messages, ...labelledPendingUserMessages]) {
    stampIngressTime(msg)
    sessionMessages.push(msg)
  }
  const currentUserMessages = [...input.messages, ...promotedPendingUserMessages].filter((message) => message.role === "user")
  const familySpeaker = resolvedContext.friend.trustLevel === "family"
  const suppliedOrientationFrame = input.runAgentOptions?.orientationFrame
  const orientationFrame = suppliedOrientationFrame
    ? withSpeakerTrust(suppliedOrientationFrame, familySpeaker)
    : (currentUserMessages.length > 0
      ? buildOrientationFrame({
          channel: input.channel,
          // Current speech is every message they sent since the last reply, so a burst reads as all of its lines.
          messages: spokenMessages,
          structuredOutputs: session.structuredOutputs ?? [],
          familySpeaker,
        })
      : undefined)

  // Step 4b: Continuity pipeline — derive tempo, build start-of-turn packet, snapshot obligations
  let renderedStartOfTurnPacket: string | undefined
  const careEvidenceNow = Date.now()
  const activeCaresSnapshot = ctx.activeCares
  const preTurnObligationIds = new Set(pendingObligations.map((ob) => `${ob.id}:${ob.status}`))
  try {
    const agentRoot = getAgentRoot()
    const agentName = getAgentName()
    const { recentEpisodes } = ctx
    const projectedCares = activeCaresSnapshot.map((care) => projectCareEvidence(care, careEvidenceNow))
    const tempoState = deriveTempo({
      activeSessions: sessionActivity.length + 1,
      openObligations: pendingObligations.length,
      recentEpisodeCount: recentEpisodes.length,
      lastActivityAgeMs: sessionActivity.length > 0
        ? Date.now() - new Date(sessionActivity[0].lastActivityAt).getTime()
        : 0,
      hasBlockers: false, // obligations use specific statuses, not "blocked"
      highSalienceEpisodes: recentEpisodes.filter((ep) => ep.salience === "high" || ep.salience === "critical").length,
      activeCareCount: activeCaresSnapshot.length,
      atRiskCareCount: projectedCares.filter((care) => !("recheckRequired" in care) && care.currentRisk != null).length,
    })
    const temporalView = buildTemporalView(agentRoot, {
      tempo: tempoState.mode,
      preloaded: {
        recentEpisodes,
        activeObligations: pendingObligations,
        activeCares: activeCaresSnapshot,
      },
    })
    const startOfTurnPacket = buildStartOfTurnPacket(temporalView, {
      canonicalObligations: {
        primary: activeWorkFrame.primaryObligation,
        all: activeWorkFrame.pendingObligations,
      },
      currentSessionTiming,
      friendContactTiming,
      flightRecorderResume: ctx.flightRecorderResume,
      recoverySentinel: ctx.recoverySentinel,
      careEvidenceNow,
    })
    if (syncFailure) {
      startOfTurnPacket.syncFailure = syncFailure
    }
    if (ctx.providerVisibility) {
      startOfTurnPacket.providerSelection = formatAgentProviderVisibilityForStartOfTurn(ctx.providerVisibility)
    }
    startOfTurnPacket.bundleState = detectBundleState(agentRoot).filter((issue) =>
      !pendingPush || (issue !== "pending_sync_exists" && issue !== "remote_push_failed"),
    )
    const capabilities = buildCapabilitiesSection(agentRoot)
    if (capabilities) {
      startOfTurnPacket.capabilities = capabilities
    }
    renderedStartOfTurnPacket = renderStartOfTurnPacket(startOfTurnPacket, { resumePriorWork })
    if (!renderedStartOfTurnPacket) renderedStartOfTurnPacket = undefined

    // Update self-presence
    const presence = derivePresence(agentRoot, agentName, {
      activeSessions: sessionActivity.length + 1,
      openObligations: pendingObligations.length,
      activeBridges: activeBridges.length,
      codingLanes: codingSessions.length,
      currentTempo: tempoState.mode,
    })
    writePresence(agentRoot, agentName, presence)
  } catch (continuityError) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.continuity_error",
      message: "continuity pipeline failed, continuing without start-of-turn packet",
      meta: { error: continuityError instanceof Error ? continuityError.message : String(continuityError) },
    })
  }

  // Step 5: runAgent
  const existingToolContext = input.runAgentOptions?.toolContext
  const promotedCurrentUserMessage = latestUserAuthoredText(promotedPendingUserMessages, undefined)
  const currentUserMessage = promotedCurrentUserMessage
    ?? existingToolContext?.currentUserMessage
    ?? latestUserAuthoredText([...input.messages, ...promotedPendingUserMessages], input.continuityIngressTexts)
  let runAgentOptions: RunAgentOptions = {
    ...input.runAgentOptions,
    resumePriorWork,
    ...(orientationFrame ? { orientationFrame } : {}),
    ...(liveLatencyMode ? { skipKeptNotes: true } : {}),
    bridgeContext,
    activeWorkFrame,
    delegationDecision,
    startOfTurnPacket: renderedStartOfTurnPacket,
    pendingMessages: promptMessages.length ? promptMessages : undefined,
    ...(syncClaim?.messages.length ? { onAdvisoriesDelivered: () => syncClaim?.settle() } : {}),
    currentSessionKey: currentSession.key,
    currentObligation,
    mustResolveBeforeHandoff,
    setMustResolveBeforeHandoff: (value) => {
      mustResolveBeforeHandoff = value
    },
    // Pre-read state from TurnContext for prompt assembly
    daemonRunning: ctx.daemonRunning,
    senseStatusLines: ctx.senseStatusLines,
    bundleMeta: ctx.bundleMeta,
    daemonHealth: ctx.daemonHealth,
    flightRecorderResume: ctx.flightRecorderResume,
    ...(ctx.providerVisibility ? { providerVisibility: ctx.providerVisibility } : {}),
    toolContext: {
      /* v8 ignore next -- default no-op signin satisfies interface; real signin injected by sense adapter @preserve */
      signin: async () => undefined,
      ...existingToolContext,
      ...(currentUserMessage ? { currentUserMessage } : {}),
      context: resolvedContext,
      friendStore: input.friendStore,
      currentSession,
      activeBridges,
      ...(orientationFrame ? { orientationFrame } : {}),
    },
  }

  runAgentOptions = mergePreparedRunAgentOptions(
    runAgentOptions,
    await input.prepareRunAgentOptions?.({
      messages: sessionMessages,
      currentUserMessages,
      resolvedContext,
      runAgentOptions,
      activeCares: activeCaresSnapshot,
      careEvidenceNow,
    }),
  )
  const checkpointCurrentAsk = selectCheckpointCurrentAsk({
    currentUserMessage: runAgentOptions.toolContext?.currentUserMessage ?? currentUserMessage,
    orientationFrame: runAgentOptions.orientationFrame,
    habitTurn: Boolean(runAgentOptions.toolContext?.habitSession),
  })

  const runLedger = prepareInboundRunLedger({
    channel: input.channel,
    senseType: input.capabilities.senseType,
    sessionKey: currentSession.key,
    sessionPath: session.sessionPath,
    friendId: resolvedContext.friend.id,
    currentUserMessage,
    startedAt: new Date().toISOString(),
    runAgentOptions,
  })
  if (runLedger) appendRunLedgerRecordNonFatal(runLedger.agentRoot, createRunLedgerRecord({
    ...runLedger.recordInput,
    lifecycle: "started",
  }))

  let result: Awaited<ReturnType<InboundTurnInput["runAgent"]>>
  let continuationCount = 0
  try {
    // Step 5a: Reply gate (opt-in, group chats only). A decision model says whether a reply is worth a model turn.
    // Never when something is queued for this turn (pending messages, deferred returns, wake sections): only the
    // model turn delivers those, and a quiet turn would settle them unseen. Never in Teams, where a bot in a group
    // hears only messages that @mention it, so every Teams group turn is someone talking to the agent.
    const replyGate = input.isGroupChat === true
      && input.channel !== "teams"
      && pending.length === 0
      && extraPrefixSections.length === 0
      ? await askGroupReplyGate(sessionMessages, input.signal)
      : undefined
    if (replyGate && !replyGate.reply) {
      appendGatedObserve(sessionMessages, replyGate.value)
      result = { outcome: "observed" }
    } else {
      result = await input.runAgent(
        sessionMessages,
        turnCallbacks,
        input.channel,
        input.signal,
        runAgentOptions,
      )
      while (shouldAutoContinueStepLimit(result, input.channel, input.signal)) {
        const maxAutoContinuations = await resolveMaxAutoContinuations()
        if (continuationCount >= maxAutoContinuations) {
          emitNervesEvent({
            component: "senses",
            event: "senses.turn_step_limit_auto_continue_capped",
            message: "stopped step-limit auto-continuation at the configured cap",
            meta: {
              channel: input.channel,
              continuationCount,
              maxAutoContinuations,
            },
          })
          break
        }
        if (await hasNewPendingWork(input.pendingDir)) {
          emitNervesEvent({
            component: "senses",
            event: "senses.turn_step_limit_auto_continue_deferred",
            message: "deferred step-limit auto-continuation because new pending work arrived",
            meta: {
              channel: input.channel,
              continuationCount,
              maxAutoContinuations,
            },
          })
          break
        }
        continuationCount += 1
        emitNervesEvent({
          component: "senses",
          event: "senses.turn_step_limit_auto_continue",
          message: "starting automatic continuation turn after hitting the step ceiling with progress",
          meta: {
            channel: input.channel,
            continuationIndex: continuationCount,
            maxAutoContinuations,
          },
        })
        turnCallbacks.onClearText?.()
        const continuationMessage: ChatCompletionMessageParam = {
          role: "user",
          content: STEP_LIMIT_AUTO_CONTINUE_PROMPT,
        }
        stampIngressTime(continuationMessage)
        sessionMessages.push(continuationMessage)
        result = await input.runAgent(
          sessionMessages,
          turnCallbacks,
          input.channel,
          input.signal,
          {
            ...runAgentOptions,
            pendingMessages: undefined,
          },
        )
      }
    }
  } catch (error) {
    if (runLedger) appendRunLedgerRecordNonFatal(runLedger.agentRoot, createRunLedgerRecord({
      ...runLedger.recordInput,
      lifecycle: "error",
      endedAt: new Date().toISOString(),
      usage: usageMetadataFromUsageData(undefined, "reported-unavailable"),
      errorName: error instanceof Error ? error.name : "NonErrorThrown",
    }))
    try {
      const agentRoot = getAgentRoot()
      const postTurnArc = readPostTurnFlightRecorderArcSnapshot(agentRoot)
      recordTurnFlightRecorderCheckpoint({
        agentRoot,
        currentSession,
        currentAsk: checkpointCurrentAsk,
        nextSafeAction: activeWorkFrame.resumeHandle?.nextAction
          ?? activeWorkFrame.primaryObligation?.nextAction?.trim()
          ?? null,
        outcome: "errored",
        sessionPersisted: false,
        mustResolveBeforeHandoff,
        activeObligationIds: postTurnArc.activeObligationIds,
        activeReturnObligationIds: postTurnArc.activeReturnObligationIds,
        activePacketIds: postTurnArc.activePacketIds,
        openEvolutionCaseIds: postTurnArc.openEvolutionCaseIds,
        recentClaimIds: postTurnArc.recentClaimIds,
        unverifiedClaimIds: postTurnArc.unverifiedClaimIds,
      })
      await refreshContextLossSentinelNonFatal({ agentName: getAgentName(), agentRoot, trigger: "post_turn" })
    } catch (checkpointError) {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.flight_recorder_checkpoint_error",
        message: "failed to record thrown-turn flight recorder checkpoint",
        meta: { error: checkpointError instanceof Error ? checkpointError.message : String(checkpointError) },
      })
    }
    throw error
  }

  const autoContinuations = continuationCount > 0 ? { autoContinuations: continuationCount } : {}

  const runLedgerLifecycle: RunLedgerLifecycle = result.outcome === "errored" ? "error" : "completed"
  if (runLedger) appendRunLedgerRecordNonFatal(runLedger.agentRoot, createRunLedgerRecord({
    ...runLedger.recordInput,
    lifecycle: runLedgerLifecycle,
    endedAt: new Date().toISOString(),
    usage: usageMetadataFromUsageData(result.usage, result.usage ? "provider" : "none"),
    ...(result.error ? { errorName: result.error.name } : {}),
    ...(result.errorClassification ? { errorCode: result.errorClassification } : {}),
  }))

  // Stopped for its own stray error: end as if the process had died. Saving the turn would put the message that caused it
  // into the agent's history, and every later turn would read it again.
  if (result.outcome === "aborted" && input.signal?.reason instanceof JobCrashedError) throw input.signal.reason

  // The turn reached its end: once postTurn has run, its pending messages are handled. A turn that errored, was
  // aborted or was superseded (a provider outage, a shutdown, a newer message) never got to them unless it acted.
  const turnFinished = result.outcome !== "errored" && result.outcome !== "aborted" && result.outcome !== "superseded"
  const persistTurn = async (...args: Parameters<InboundTurnInput["postTurn"]>): Promise<void> => {
    await input.postTurn(...args)
    if (turnFinished) {
      pendingClaim?.settle()
      if (!input.confirmHeldNoticeDelivery) heldNoticeClaim?.settle()
    }
  }

  if (result.outcome === "suspended") {
    if (!result.suspension) throw new Error("suspended agent turn omitted durable approval suspension")
    // The suspension checkpoint holds the turn, pending messages included.
    pendingClaim?.settle()
    emitNervesEvent({
      component: "senses",
      event: "senses.pipeline_approval_suspended",
      message: "pipeline returned a durably checkpointed approval suspension without duplicate post-turn persistence",
      meta: { approvalId: result.suspension.approvalId, sessionPath: session.sessionPath },
    })
    return {
      resolvedContext,
      gateResult,
      usage: result.usage,
      turnOutcome: result.outcome,
      suspension: result.suspension,
      sessionPath: session.sessionPath,
      messages: sessionMessages,
      drainedPending: pending,
      ...autoContinuations,
    }
  }

  // Step 5b: Failover on terminal error
  if (result.outcome === "errored" && input.failoverState) {
    try {
      const agentName = getAgentName()
      const currentLane = providerLaneForChannel(input.channel)
      const currentBinding = resolveCurrentFailoverBinding(agentName, currentLane)
      const currentProvider = currentBinding.provider
      /* v8 ignore next -- defensive: errorClassification always set when errored @preserve */
      const classification = result.errorClassification ?? "unknown"
      const inventory = await runMachineProviderFailoverInventory(agentName, currentProvider)
      const failoverContext = buildFailoverContext(
        /* v8 ignore next -- defensive: error always set when errored @preserve */
        result.error?.message ?? "unknown error",
        classification,
        currentProvider,
        currentBinding.model,
        agentName,
        inventory,
        {},
        { currentLane },
      )
      input.failoverState.pending = failoverContext
      const failoverNextState = selectPostTurnContinuityState({
        outcome: "errored",
        mustResolveBeforeHandoff,
        lastFriendActivityAt,
      })
      await persistTurn(sessionMessages, session.sessionPath, result.usage, undefined, failoverNextState)
      try {
        const agentRoot = getAgentRoot()
        const postTurnArc = readPostTurnFlightRecorderArcSnapshot(agentRoot)
        recordTurnFlightRecorderCheckpoint({
          agentRoot,
          currentSession,
          currentAsk: checkpointCurrentAsk,
          nextSafeAction: failoverContext.userMessage,
          outcome: "errored",
          sessionPersisted: true,
          mustResolveBeforeHandoff,
          activeObligationIds: postTurnArc.activeObligationIds,
          activeReturnObligationIds: postTurnArc.activeReturnObligationIds,
          activePacketIds: postTurnArc.activePacketIds,
          openEvolutionCaseIds: postTurnArc.openEvolutionCaseIds,
          recentClaimIds: postTurnArc.recentClaimIds,
          unverifiedClaimIds: postTurnArc.unverifiedClaimIds,
        })
        await refreshContextLossSentinelNonFatal({ agentName, agentRoot, trigger: "provider_failover" })
      } catch (checkpointError) {
        /* v8 ignore next -- best-effort recorder write must not hide provider-failover guidance @preserve */
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.flight_recorder_checkpoint_error",
          message: "failed to record provider-failover flight recorder checkpoint",
          meta: { error: checkpointError instanceof Error ? checkpointError.message : String(checkpointError) },
        })
      }
      return {
        resolvedContext,
        gateResult,
        usage: result.usage,
        turnOutcome: result.outcome,
        sessionPath: session.sessionPath,
        messages: sessionMessages,
        drainedPending: pending,
        failoverMessage: failoverContext.userMessage,
        ...autoContinuations,
      }
    /* v8 ignore start -- failover catch: tested via pipeline failover sequence throws test but v8 under-reports catch coverage @preserve */
    } catch (failoverError) {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.failover_error",
        message: "failover sequence failed, falling through",
        meta: { error: failoverError instanceof Error ? failoverError.message : String(failoverError) },
      })
    }
    /* v8 ignore stop */
  }

  // Step 5c: Emit episodes for obligation state transitions
  try {
    const agentRoot = getAgentRoot()
    const postTurnObligations = readPendingObligations(agentRoot)
    emitObligationTransitionEpisodes(agentRoot, preTurnObligationIds, postTurnObligations, pendingObligations)
  } catch {
    // Episode emission is non-fatal
  }

  // Step 6: postTurn
  const nextState = selectPostTurnContinuityState({
    outcome: result.outcome,
    mustResolveBeforeHandoff,
    lastFriendActivityAt,
  })
  await persistTurn(sessionMessages, session.sessionPath, result.usage, undefined, nextState)

  try {
    const agentRoot = getAgentRoot()
    const postTurnArc = readPostTurnFlightRecorderArcSnapshot(agentRoot)
    recordTurnFlightRecorderCheckpoint({
      agentRoot,
      currentSession,
      currentAsk: checkpointCurrentAsk,
      nextSafeAction: activeWorkFrame.resumeHandle?.nextAction
        ?? activeWorkFrame.primaryObligation?.nextAction?.trim()
        ?? null,
      outcome: result.outcome ?? "observed",
      sessionPersisted: true,
      mustResolveBeforeHandoff,
      activeObligationIds: postTurnArc.activeObligationIds,
      activeReturnObligationIds: postTurnArc.activeReturnObligationIds,
      activePacketIds: postTurnArc.activePacketIds,
      openEvolutionCaseIds: postTurnArc.openEvolutionCaseIds,
      recentClaimIds: postTurnArc.recentClaimIds,
      unverifiedClaimIds: postTurnArc.unverifiedClaimIds,
    })
    await refreshContextLossSentinelNonFatal({ agentName: getAgentName(), agentRoot, trigger: "post_turn" })
  } catch (error) {
    /* v8 ignore next -- defensive recorder failures are non-fatal to already-persisted user turns @preserve */
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.flight_recorder_checkpoint_error",
      message: "failed to record post-turn flight recorder checkpoint",
      meta: { error: error instanceof Error ? error.message : String(error) },
    })
  }

  // Step 7: Token accumulation
  await input.accumulateFriendTokens(input.friendStore, resolvedContext.friend.id, result.usage)

  emitNervesEvent({
    component: "senses",
    event: "senses.pipeline_end",
    message: "inbound turn pipeline completed",
    meta: {
      channel: input.channel,
      friendId: resolvedContext.friend.id,
    },
  })

  const heldClaimForDelivery = heldNoticeClaim
  handedOffHeldNotices = Boolean(input.confirmHeldNoticeDelivery && turnFinished && heldClaimForDelivery && heldClaimForDelivery.messages.length > 0)
  return {
    resolvedContext,
    gateResult,
    usage: result.usage,
    turnOutcome: result.outcome,
    completion: result.completion,
    sessionPath: session.sessionPath,
    messages: sessionMessages,
    drainedPending: pending,
    ...autoContinuations,
    ...(handedOffHeldNotices && heldClaimForDelivery ? {
      heldNoticeDelivery: { confirm: () => heldClaimForDelivery.settle(), release: () => heldClaimForDelivery.release() },
    } : {}),
    ...(input.switchedProvider ? { switchedProvider: input.switchedProvider } : {}),
    // Every chat sense answers an errored turn. The inner channel stays silent, and the CLI keeps showing its operator the raw error.
    ...(result.outcome === "errored" && input.channel !== "inner" && input.channel !== "cli" ? { failoverMessage: erroredTurnReply(result.error?.message) } : {}),
  }
  } catch (error) {
    turnThrew = true
    throw error
  } finally {
    // Pending messages a turn did not handle go back for the next turn. Only a throw counts against them: a provider
    // error fails the whole turn, whatever the batch holds, and must not use up every message in it.
    // Once a tool has started, only a throw puts them back, marked; any other ending was saved, so they are done.
    pendingClaim?.release({ failed: turnThrew })
    syncClaim?.release()
    if (!(handedOffHeldNotices && !turnThrew)) heldNoticeClaim?.release()
    // Step 6b: Post-turn sync (opt-in). The commit is synchronous, so the
    // turn's edits are recorded before the reply goes out; the push runs on
    // without being awaited, holding the lock, and records its own failure.
    if (syncConfig.enabled && !liveLatencyMode && !declinedForHome) {
      startPostTurnSync(getAgentRoot(), syncConfig)
    }
  }
}
