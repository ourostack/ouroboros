import * as fs from "node:fs"
import * as http from "node:http"
import * as path from "node:path"
import { createHash, randomUUID, timingSafeEqual } from "node:crypto"
import OpenAI from "openai"
import { runAgent, type ChannelCallbacks, createSummarize } from "../../heart/core"
import { getBlueBubblesChannelConfig, getBlueBubblesConfig, sessionPath } from "../../heart/config"
import { getAgentName, getAgentRoot, loadAgentConfig } from "../../heart/identity"
import { loadOrCreateMachineIdentity } from "../../heart/machine-identity"
import { recoverRuntimeCwd } from "../../heart/runtime-cwd"
import { withSharedTurnLock } from "../../heart/turn-coordinator"
import {
  loadSession,
  postTurnPersist,
  postTurnTrim,
  saveSession,
  type PostTurnPrepared,
  type SessionContinuityState,
  type UsageData,
} from "../../mind/context"
import { accumulateFriendTokens, upsertGroupContextParticipants, FriendResolver, type FriendResolverParams, FileFriendStore, TRUSTED_LEVELS, type FriendRecord, getChannelCapabilities } from "@ouro.bot/friends"
import { getPendingDir, drainDeferredReturns, drainPending, holdNoticeForReturn, claimHeldNotices } from "../../mind/pending"
import { buildSystem, flattenSystemPrompt } from "../../mind/prompt"
import { getSharedMcpManager } from "../../repertoire/mcp-manager"
import { emitNervesEvent } from "../../nerves/runtime"
import { withSessionTurnLease, type SessionTurnLease } from "../../mind/session-transaction"
import { drainOutboundRecords, isRecordedOutboundText, OUTBOUND_ORIGIN_LABELS, recordOutboundInSession } from "../../mind/outbound-record"
import { resolveAlertKey } from "../../heart/awaiting/await-alert"
import { stampIngressRelations, type OutboundOrigin, type SessionEvent } from "../../heart/session-events"
import {
  buildOrientationFrame,
  type OrientationConversationKind,
  type OrientationSource,
  type ReplyingToAuthor,
} from "../../heart/orientation-frame"
import { getProactiveInternalContentBlockReason, emitProactiveInternalContentBlocked, isHeldForReturnReason, isReturnToSenderReason, returnHeldProactiveMessage } from "../proactive-content-guard"
import { containsInternalMetaMarkers, emitBluebubblesMetaBlocked } from "../bluebubbles-meta-guard"
import type { ReplyTargetSelection, ToolContext } from "../../repertoire/tools-base"
import {
  BlueBubblesIgnoredEventError,
  describeBlueBubblesReaction,
  normalizeBlueBubblesEvent,
  renderBlueBubblesEditText,
  renderBlueBubblesReactionText,
  blueBubblesReactionInteraction,
  type BlueBubblesChatRef,
  type BlueBubblesNormalizedEvent,
  type BlueBubblesNormalizedMessage,
} from "./model"
import { BlueBubblesSendError, createBlueBubblesClient, type BlueBubblesClient, type BlueBubblesMessageArrival, type BlueBubblesRepliedMessage } from "./client"
import { letterChatRefusal, tellAgentReplyRefused } from "./letter-guard"
import { renderChatInteraction, resolveChatInteractionTarget } from "../../heart/chat-interaction"
import { looksLikeAnswer } from "../../heart/letters/answer-command"
import { askDaemonToAnswerLetter, tellDaemonLetterSeen } from "./letter-answer-ingress"
import { reactInBlueBubbles } from "./reactions"
import { MAX_IMESSAGE_FILE_BYTES, sendFileInBlueBubbles } from "./send-file"
import { readChatFile, type ChatFile } from "../chat-file"
import { chatActionsForTurn } from "../../repertoire/tools-chat"
import { BlueBubblesHostAccountError, verifyBlueBubblesServerAccount } from "./host-account-verifier"
import { createBlueBubblesWebhookReconciler } from "./webhook-registration"
import {
  listRecordedBlueBubblesInbound,
  recordBlueBubblesInbound,
  type BlueBubblesInboundSource,
} from "./inbound-log"
import { listBlueBubblesRecoveryCandidates, recordBlueBubblesMutation } from "./mutation-log"
import { recordProcessedBlueBubblesMessage } from "./processed-log"
import type {
  BlueBubblesSemanticCaptureEvent,
  BlueBubblesSemanticCaptureV1,
} from "../ingress-evidence"
import {
  acquireBlueBubblesSemanticClaim,
  allocateBlueBubblesReactionCoordinate,
  buildBlueBubblesSemanticCapture,
  buildBlueBubblesSemanticIdentity,
  classifyBlueBubblesRecoveryRecord,
  compareBlueBubblesSemanticCaptureOrder,
  initializeBlueBubblesSemanticCutover,
  listPendingBlueBubblesSemanticCaptures,
  releaseBlueBubblesSemanticClaim,
  writeBlueBubblesSemanticCapture,
  writeBlueBubblesSemanticHandled,
  type BlueBubblesSemanticCaptureWriteResult,
  type BlueBubblesSemanticHandledOutcome,
} from "./semantic-receipts"
import { readBlueBubblesRuntimeState, touchBlueBubblesRuntimeHeartbeat, writeBlueBubblesRuntimeState, type BlueBubblesRuntimeState } from "./runtime-state"
import { findObsoleteBlueBubblesThreadSessions } from "./session-cleanup"
import {
  awaitDeliveryAdmission,
  awaitOlderObservations as awaitOlderLatestTurnObservations,
  beginObservationBatch,
  cancel as cancelLatestTurn,
  clearPending,
  finish as finishLatestTurn,
  isDeliveryAdmittedNow,
  listPendingObservationsForAudit,
  isCurrent as isLatestTurnCurrent,
  mergeObservationReservations,
  observationSchedulingKeys,
  promote as promoteLatestTurn,
  reactivateObservation,
  reserveObservation,
  reserveObservationFromBatch,
  type BlueBubblesLatestTurnCapability,
  type BlueBubblesObservationBatch,
  type BlueBubblesObservationReservation,
} from "./latest-turn"
import {
  BLUEBUBBLES_DELIVERY_ADMISSION_STALLED_MS,
  beginBlueBubblesActiveTurn,
  finishBlueBubblesActiveTurn,
  noteBlueBubblesActiveTurnAdmissionWait,
  noteBlueBubblesActiveTurnVisibleActivity,
  snapshotBlueBubblesActiveTurns,
} from "./active-turns"
import { enforceTrustGate } from "../trust-gate"
import { handleInboundTurn, type FailoverState } from "../pipeline"
import { openTurnAttempts, outwardSendTracker, turnSpoke, type TurnAttemptStore, type TurnSpoke } from "../turn-attempts"
import { writeSenseContextPacket } from "../context-packet-ledger"
import { buildBlueBubblesContextPacket } from "./context-packet"
import {
  recordAutonomyFailure,
  reserveAutonomyBudget,
  type AutonomyStormInput,
} from "../../heart/autonomy-budget"
import {
  markBlueBubblesOutboundAccepted,
  markBlueBubblesOutboundFailed,
  markBlueBubblesOutboundPendingManualVerification,
  blueBubblesOutboundTextMatches,
  readBlueBubblesOutboundRecordByIdempotencyKey,
  reserveBlueBubblesOutbound,
  type BlueBubblesAttachmentIdentityInput,
  type BlueBubblesOutboundRecord,
} from "./outbound-state"

const bbFailoverStates = new Map<string, FailoverState>()
const inFlightBlueBubblesWork = new Set<Promise<unknown>>()

function trackBlueBubblesTurn(work: Promise<unknown>): void {
  inFlightBlueBubblesWork.add(work)
  const forget = (): void => { inFlightBlueBubblesWork.delete(work) }
  void work.then(forget, forget)
}

/** Resolves once every queued webhook turn and recovery pass this process started has ended. */
export async function drainBlueBubblesTurns(): Promise<number> {
  const work = [...inFlightBlueBubblesWork]
  await Promise.allSettled(work)
  return work.length
}

interface BlueBubblesSemanticHandlingSlot {
  generation: BlueBubblesSemanticObservationGeneration
  reservation: BlueBubblesObservationReservation
  waiters: Array<(acquisition: BlueBubblesSemanticHandlingAcquisition) => void>
}

interface BlueBubblesSemanticObservationGeneration {
  reservation: BlueBubblesObservationReservation
  retry: boolean
  retainedAtMs: number | null
}

type BlueBubblesSemanticHandlingAcquisition =
  | {
      status: "owner"
      slot: BlueBubblesSemanticHandlingSlot
      reservation: BlueBubblesObservationReservation
      allowSameGenerationRetry: boolean
    }
  | { status: "handled_by_owner" }

const activeSemanticHandlingSlots = new Map<string, BlueBubblesSemanticHandlingSlot>()
const semanticObservationGenerations = new Map<string, BlueBubblesSemanticObservationGeneration>()
const BLUEBUBBLES_VISIBLE_OUTBOUND_STATUSES = new Set<BlueBubblesOutboundRecord["status"]>([
  "accepted",
  "enqueued",
  "local-visible",
  "delivered",
])
// A reply whose final send keeps failing stays pending for recovery this many
// times, then gets a terminal receipt so one message cannot drain the budget.
const BLUEBUBBLES_REPLY_DELIVERY_MAX_ATTEMPTS = 3
// A timed-out send may still land, so wait before checking the chat and retrying.
const BLUEBUBBLES_REPLY_RETRY_DELAY_MS = 10 * 60_000
export const BLUEBUBBLES_SEMANTIC_GENERATION_RETENTION_MS = 15 * 60_000

/**
 * A retained generation fences older replies in its chat only while its capture
 * still waits for recovery. Once the capture has an outcome (or after the
 * retention window), nothing owns the fence, so release it.
 */
export function pruneBlueBubblesSemanticObservationGenerations(
  nowMs = Date.now(),
  pendingKeyHashes?: ReadonlySet<string>,
): number {
  let pruned = 0
  for (const [keyHash, generation] of semanticObservationGenerations) {
    if (generation.retainedAtMs === null) continue
    const expired = nowMs - generation.retainedAtMs >= BLUEBUBBLES_SEMANTIC_GENERATION_RETENTION_MS
    const resolved = pendingKeyHashes !== undefined && !pendingKeyHashes.has(keyHash)
    if (!expired && !resolved) continue
    clearPending(generation.reservation)
    semanticObservationGenerations.delete(keyHash)
    pruned += 1
  }
  return pruned
}

/**
 * Owns the observation reservations one call makes. Every reservation is
 * settled when the scope closes unless a live semantic generation has taken it
 * over, so no code path can leave a fence behind by returning or throwing early.
 */
class BlueBubblesObservationScope {
  private readonly owned: BlueBubblesObservationReservation[] = []

  constructor() {
    openObservationScopes.add(this)
  }

  own(reservation: BlueBubblesObservationReservation): BlueBubblesObservationReservation {
    this.owned.push(reservation)
    return reservation
  }

  owns(reservation: BlueBubblesObservationReservation): boolean {
    return this.owned.includes(reservation)
  }

  close(): void {
    openObservationScopes.delete(this)
    for (const reservation of this.owned.splice(0)) {
      if (!isGenerationReservation(reservation)) clearPending(reservation)
    }
  }
}

const openObservationScopes = new Set<BlueBubblesObservationScope>()

/**
 * Runs `work` with a scope that settles its reservations once `work` ends.
 * Returns `work`'s own promise so callers see no extra await.
 */
function withObservationScope<T>(work: (scope: BlueBubblesObservationScope) => Promise<T>): Promise<T> {
  const scope = new BlueBubblesObservationScope()
  const running = work(scope)
  const close = (): void => scope.close()
  void running.then(close, close)
  return running
}

function isGenerationReservation(reservation: BlueBubblesObservationReservation): boolean {
  for (const generation of semanticObservationGenerations.values()) {
    if (generation.reservation === reservation) return true
  }
  return false
}

/**
 * Test and diagnostics audit: pending observations that nothing owns. A
 * reservation is owned while its scope is open, or while it is the reservation
 * of a generation that is in flight or whose capture still waits for recovery.
 */
export function auditBlueBubblesObservationOwnership(
  pendingKeyHashes: ReadonlySet<string>,
): BlueBubblesObservationReservation[] {
  const owners = new Map<BlueBubblesObservationReservation, string>()
  for (const [keyHash, generation] of semanticObservationGenerations) {
    owners.set(generation.reservation, keyHash)
  }
  return listPendingObservationsForAudit().filter((reservation) => {
    if ([...openObservationScopes].some((scope) => scope.owns(reservation))) return false
    const keyHash = owners.get(reservation)
    if (keyHash === undefined) return true
    return !activeSemanticHandlingSlots.has(keyHash) && !pendingKeyHashes.has(keyHash)
  })
}

function adoptBlueBubblesSemanticObservation(
  keyHash: string,
  observedReservation: BlueBubblesObservationReservation,
  activate: boolean,
): BlueBubblesSemanticObservationGeneration {
  pruneBlueBubblesSemanticObservationGenerations()
  const existing = semanticObservationGenerations.get(keyHash)
  if (!existing) {
    const generation = { reservation: observedReservation, retry: false, retainedAtMs: null }
    semanticObservationGenerations.set(keyHash, generation)
    return generation
  }
  mergeObservationReservations(existing.reservation, observedReservation)
  if (activate) {
    existing.retainedAtMs = null
    reactivateObservation(existing.reservation)
  }
  return existing
}

/**
 * A capture seeded at startup already holds its causal place. Fold the recovery pass's fresh reservation into it now, so
 * the lane schedules by the seeded order and a newer recovered turn never waits on an older capture's unfolded duplicate.
 */
function seededObservationReservation(
  keyHash: string,
  fresh: BlueBubblesObservationReservation,
): BlueBubblesObservationReservation {
  return semanticObservationGenerations.has(keyHash)
    ? adoptBlueBubblesSemanticObservation(keyHash, fresh, false).reservation
    : fresh
}

function suspendBlueBubblesSemanticObservation(
  generation: BlueBubblesSemanticObservationGeneration,
): void {
  generation.retry = true
  generation.retainedAtMs = Date.now()
  reactivateObservation(generation.reservation, { retained: true })
}

function completeBlueBubblesSemanticObservation(
  keyHash: string,
  generation: BlueBubblesSemanticObservationGeneration,
): void {
  clearPending(generation.reservation)
  semanticObservationGenerations.delete(keyHash)
  clearBlueBubblesTurnAttempts(keyHash)
}

/** Each capture's turn attempts and sends, kept on disk so a restart neither resets the count nor repeats a send. */
function blueBubblesTurnAttempts(): TurnAttemptStore {
  return openTurnAttempts(getAgentRoot(), "bluebubbles")
}

function clearBlueBubblesTurnAttempts(keyHash: string): void {
  try {
    blueBubblesTurnAttempts().clear(keyHash)
  /* v8 ignore start -- removing a file with force fails only on a broken folder; the capture already has its outcome @preserve */
  } catch (error) {
    // A leftover record is harmless: the capture has its outcome, so it is never handled again.
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_turn_attempts_clear_failed",
      message: "could not clear a bluebubbles capture's turn attempts after its outcome",
      meta: { keyHash, reason: error instanceof Error ? error.message : String(error) },
    })
  }
  /* v8 ignore stop */
}

async function acquireBlueBubblesSemanticHandlingSlot(
  keyHash: string,
  generation: BlueBubblesSemanticObservationGeneration,
): Promise<BlueBubblesSemanticHandlingAcquisition> {
  const active = activeSemanticHandlingSlots.get(keyHash)
  if (!active) {
    const slot: BlueBubblesSemanticHandlingSlot = {
      generation,
      reservation: generation.reservation,
      waiters: [],
    }
    activeSemanticHandlingSlots.set(keyHash, slot)
    return {
      status: "owner",
      slot,
      reservation: generation.reservation,
      allowSameGenerationRetry: generation.retry,
    }
  }
  return await new Promise<BlueBubblesSemanticHandlingAcquisition>((resolve) => {
    active.waiters.push(resolve)
  })
}

function releaseBlueBubblesSemanticHandlingSlot(
  keyHash: string,
  slot: BlueBubblesSemanticHandlingSlot,
  outcome: "terminal" | "retryable" | "retained",
): void {
  if (outcome === "retryable") {
    slot.generation.retry = true
    const next = slot.waiters.shift()
    if (next) {
      reactivateObservation(slot.reservation)
      next({
        status: "owner",
        slot,
        reservation: slot.reservation,
        allowSameGenerationRetry: true,
      })
      return
    }
  }
  activeSemanticHandlingSlots.delete(keyHash)
  if (outcome === "terminal") {
    completeBlueBubblesSemanticObservation(keyHash, slot.generation)
  } else {
    suspendBlueBubblesSemanticObservation(slot.generation)
  }
  for (const resolve of slot.waiters.splice(0)) {
    resolve({ status: "handled_by_owner" })
  }
}

/**
 * In-flight message tracker.
 *
 * Stores the timestamp (ms) when each (sessionKey, messageGuid) was claimed.
 * Stale entries (older than BB_IN_FLIGHT_MAX_AGE_MS) are treated as expired:
 * `isBlueBubblesMessageInFlight` returns false, and `beginBlueBubblesMessageInFlight`
 * is allowed to replace the stale marker.
 *
 * Rationale: `handleBlueBubblesNormalizedEvent` has many exit paths and a leak
 * on any one of them strands the marker forever (until BB sense process restart),
 * which silently halts forward progress on the recovery queue. A real
 * agent lost BlueBubbles inbound for 12+ hours on 2026-05-11 because of
 * exactly this.
 *
 * The TTL bounds the worst case: a leaked marker self-clears after
 * BB_IN_FLIGHT_MAX_AGE_MS, and the next recovery pass can retry. This is
 * defense-in-depth alongside auditing the explicit `endBlueBubblesMessageInFlight`
 * exit-path calls — the audit is still worthwhile, but the TTL guarantees the
 * class of bug can't wedge the queue indefinitely.
 */
const bbInFlightMessageClaims = new Map<string, number>()

/**
 * In-flight markers expire 50% beyond the longest expected turn (recovery turn
 * timeout = 10 min). 15 min gives normal turns full headroom while preventing
 * a leaked marker from blocking forward progress for hours.
 */
export const BB_IN_FLIGHT_MAX_AGE_MS = 15 * 60_000

export type BlueBubblesFinalTransportResult =
  | { status: "accepted" }
  | { status: "not_invoked"; reason: "closed" | "empty" | "blocked_meta" | "duplicate" | "not_current" | "durable_duplicate" }

type BlueBubblesCallbacks = ChannelCallbacks & {
  flush(options?: { signal?: AbortSignal }): Promise<BlueBubblesFinalTransportResult>
  finish(options?: { timeoutMs?: number }): Promise<void>
  cancelOutbound(reason: "turn_timeout" | "superseded" | "shutdown"): void
}

// ── Near-duplicate outward-text detection ────────────────────────
// Used by createBlueBubblesCallbacks to collapse mid-turn rephrasings of the
// same answer/status into a single delivery. Exposed for direct unit testing
// of the similarity behavior without spinning up the full callbacks closure.

const NEAR_DUPLICATE_JACCARD_THRESHOLD = 0.7
const NEAR_DUPLICATE_MIN_TOKENS = 5

export function tokenizeForDedupe(text: string): Set<string> {
  const matches = text.toLowerCase().match(/[a-z0-9']+/g)
  if (!matches) return new Set()
  return new Set(matches)
}

export function jaccardSimilarity(a: Set<string>, b: Set<string>): number {
  if (a.size === 0 || b.size === 0) return 0
  let intersection = 0
  for (const token of a) {
    if (b.has(token)) intersection += 1
  }
  const union = a.size + b.size - intersection
  return intersection / union
}

export interface BlueBubblesHandleResult {
  handled: boolean
  /** Legacy field name: true only when this inbound reached an accepted terminal transport. */
  notifiedAgent: boolean
  kind?: BlueBubblesNormalizedEvent["kind"]
  reason?: "from_me" | "mutation_state_only" | "already_processed" | "ignored" | "autonomy_budget_blocked" | "semantic_claim_timeout" | "superseded" | "turn_timeout" | "delivery_admission_timeout" | "delivery_failed" | "letter_guard" | "no_visible_reply" | "letter_answered" | "shutdown"
  /** True when the friend saw part of this turn before it ended, so a replay could repeat it. */
  spokeBeforeEnd?: boolean
}

function blueBubblesMessageKey(sessionKey: string, messageGuid: string): string {
  return `${sessionKey}:${messageGuid.trim()}`
}

function isClaimStale(claimedAtMs: number, nowMs: number = Date.now()): boolean {
  return nowMs - claimedAtMs >= BB_IN_FLIGHT_MAX_AGE_MS
}

/** Internal — exported only so unit tests can exercise the TTL semantics. */
export function isBlueBubblesMessageInFlight(sessionKey: string, messageGuid: string): boolean {
  if (!messageGuid.trim()) return false
  const claimedAtMs = bbInFlightMessageClaims.get(blueBubblesMessageKey(sessionKey, messageGuid))
  if (claimedAtMs === undefined) return false
  return !isClaimStale(claimedAtMs)
}

/** Internal — exported only so unit tests can exercise the TTL semantics. */
export function beginBlueBubblesMessageInFlight(sessionKey: string, messageGuid: string): boolean {
  if (!messageGuid.trim()) return true
  const key = blueBubblesMessageKey(sessionKey, messageGuid)
  const existing = bbInFlightMessageClaims.get(key)
  if (existing !== undefined && !isClaimStale(existing)) return false
  if (existing !== undefined && isClaimStale(existing)) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_in_flight_marker_expired",
      message: "in-flight marker expired by TTL; allowing re-claim",
      meta: {
        sessionKey,
        messageGuid,
        claimAgeMs: Date.now() - existing,
        ttlMs: BB_IN_FLIGHT_MAX_AGE_MS,
      },
    })
  }
  bbInFlightMessageClaims.set(key, Date.now())
  return true
}

/** Internal — exported only so unit tests can exercise the TTL semantics. */
export function endBlueBubblesMessageInFlight(sessionKey: string, messageGuid: string): void {
  bbInFlightMessageClaims.delete(blueBubblesMessageKey(sessionKey, messageGuid))
}

/**
 * Test-only: clear all in-flight markers. Production code must use begin/end pairs.
 * Exported so unit tests can reset cross-test state without resetting modules.
 */
export function __resetBlueBubblesInFlightForTests(): void {
  bbInFlightMessageClaims.clear()
}

interface RuntimeDeps {
  getAgentName: typeof getAgentName
  buildSystem: typeof buildSystem
  runAgent: typeof runAgent
  loadSession: typeof loadSession
  saveSession: typeof saveSession
  postTurnTrim: typeof postTurnTrim
  postTurnPersist: typeof postTurnPersist
  sessionPath: typeof sessionPath
  accumulateFriendTokens: typeof accumulateFriendTokens
  createClient: () => BlueBubblesClient
  recordMutation: typeof recordBlueBubblesMutation
  createFriendStore: () => FileFriendStore
  createFriendResolver: (store: FileFriendStore, params: FriendResolverParams) => FriendResolver
  createServer: typeof http.createServer
  getOwnHandles: () => readonly string[]
  promoteFailoverState: (sessionKey: string, state: FailoverState) => void
  recordProcessed: typeof recordProcessedBlueBubblesMessage
  withSessionTurnLease: <T>(sessionPath: string, work: (lease: SessionTurnLease) => Promise<T>) => Promise<T>
  /** Confirm the BlueBubbles server runs under the agent's declared macOS host account; throws when it cannot be confirmed. */
  verifyHostAccount: (options?: { recentConfirmationGraceMs?: number }) => Promise<void>
  /** Waits between checks for a send that timed out; a seam so tests don't wait. */
  waitMs: (ms: number) => Promise<void>
  /**
   * Asks the daemon whether a message answers one of the agent's letters. Only the GUID goes: the daemon reads the
   * message from the server itself, so nothing this process saw in the webhook decides the answer.
   */
  answerLetter: (agent: string, messageGuid: string) => Promise<boolean>
  /** A read receipt for a message this side sent, or the person's own message in a one-to-one chat; the daemon records `seen` for the letters it shows they have read. */
  letterSeen: (agent: string, messageGuid: string) => Promise<boolean>
}

export interface BlueBubblesReplyTargetController {
  getReplyToMessageGuid(): string | undefined
  setSelection(selection: ReplyTargetSelection): string
}

export interface ProactiveBlueBubblesSessionSendParams {
  friendId: string
  sessionKey: string
  text: string
  intent?: "generic_outreach" | "explicit_cross_chat"
  authorizingSession?: {
    friendId: string
    channel: string
    key: string
    trustLevel?: string
  }
  /** Identifies this delivery when it is saved into the chat's session; one is generated per send when absent. */
  deliveryId?: string
  /** Who is sending, for the `[you sent this via ...]` prefix the saved message carries. Defaults to `proactive`. */
  origin?: OutboundOrigin
  /** Absolute path of a local image sent just before the text; the text becomes its caption. */
  imagePath?: string
}

export interface ProactiveBlueBubblesSessionSendResult {
  delivered: boolean
  reason?: "friend_not_found" | "trust_skip" | "missing_target" | "send_error" | "group_blocked" | "internal_content_blocked" | "blocked_meta_content" | "host_account_refused" | "image_unsendable" | "letter_guard"
  /** For image_unsendable and letter_guard: why nothing was sent, in words the agent can act on. */
  detail?: string
  /** On send_error, present when the server got the send and did not refuse it, so it may have gone out. */
  delivery?: { state: "unknown" }
}

const defaultDeps: RuntimeDeps = {
  getAgentName,
  buildSystem,
  runAgent,
  loadSession,
  saveSession,
  postTurnTrim,
  postTurnPersist,
  sessionPath,
  accumulateFriendTokens,
  createClient: () => createBlueBubblesClient(),
  recordMutation: recordBlueBubblesMutation,
  createFriendStore: () => new FileFriendStore(path.join(getAgentRoot(), "friends")),
  createFriendResolver: (store, params) => new FriendResolver(store, params),
  createServer: http.createServer,
  getOwnHandles: () => [...getBlueBubblesConfig().ownHandles, ...discoveredOwnHandles],
  promoteFailoverState: (sessionKey, state) => {
    bbFailoverStates.set(sessionKey, structuredClone(state))
  },
  recordProcessed: recordProcessedBlueBubblesMessage,
  withSessionTurnLease,
  answerLetter: (agent, messageGuid) => askDaemonToAnswerLetter(agent, messageGuid),
  letterSeen: (agent, messageGuid) => tellDaemonLetterSeen(agent, messageGuid),
  // Incoming events recheck every time, like sends, so a server that takes over
  // the same URL under another account is refused immediately.
  verifyHostAccount: (options) => verifyBlueBubblesServerAccount({
    agent: getAgentName(),
    hostUsername: loadAgentConfig().senses?.bluebubbles.hostUsername,
    serverUrl: getBlueBubblesConfig().serverUrl,
    password: getBlueBubblesConfig().password,
    requestTimeoutMs: getBlueBubblesChannelConfig().requestTimeoutMs,
    fresh: true,
    ...options,
  }).then(() => undefined),
  /* v8 ignore next -- a real timer; tests pass their own waitMs @preserve */
  waitMs: (ms) => new Promise((resolve) => { setTimeout(resolve, ms).unref() }),
}

const BLUEBUBBLES_RUNTIME_SYNC_INTERVAL_MS = 30_000
const BLUEBUBBLES_WEBHOOK_HOST_CONFIRMATION_GRACE_MS = 10 * 60_000
const BLUEBUBBLES_PROACTIVE_ARRIVAL_CHECK_MS = 30_000
const BLUEBUBBLES_PROACTIVE_ARRIVAL_CHECKS = 10
/** After a failed sync, the next one comes sooner than the interval: 5 s, then 10 s, then 20 s. */
const BLUEBUBBLES_RUNTIME_SYNC_RETRY_BASE_MS = 5_000
/**
 * A sync that makes no progress (no probe answer, catch-up page or capture) for this long is abandoned so the next
 * one can start. Every request times out in 30 s, so only a hang gets here; a slow catch-up that keeps going finishes.
 */
const BLUEBUBBLES_RUNTIME_SYNC_STALL_MS = 2 * 60_000
const BLUEBUBBLES_RECOVERY_PASS_DELAY_MS = 1_000
const BLUEBUBBLES_RECOVERY_PASS_INTERVAL_MS = 30_000
// A turn that is still thinking after this long is treated as hung. It is generous on purpose: a slow reply that
// arrives is worth far more than a dropped one, and a newer message from the person still supersedes an older turn.
const BLUEBUBBLES_TURN_TIMEOUT_MS = 10 * 60_000
const BLUEBUBBLES_LIVE_TURN_STALLED_MS = 5 * 60_000
const BLUEBUBBLES_CALLBACK_CLEANUP_TIMEOUT_MS = 2_000
const BLUEBUBBLES_ACTIVITY_OPERATION_TIMEOUT_MS = 20_000
const BLUEBUBBLES_CATCHUP_PAGE_SIZE = 50
const BLUEBUBBLES_ARRIVAL_PAGE_SIZE = 100
const BLUEBUBBLES_CATCHUP_MAX_PAGES = 20
const BLUEBUBBLES_HEALTHY_CATCHUP_OVERLAP_MS = 90_000
const BLUEBUBBLES_RECOVERY_CATCHUP_LOOKBACK_MS = 24 * 60 * 60 * 1000
/**
 * How long after an outage every catch-up keeps the outage lookback. Messages iMessage held while the Mac or
 * BlueBubbles was down land minutes after the server answers, dated when they were sent, and BlueBubbles sends no
 * webhook for a row older than its last poll, so one pass at the moment of recovery misses them (2026-11-25).
 */
const BLUEBUBBLES_RECOVERY_SETTLE_MS = 30 * 60 * 1000
const BLUEBUBBLES_FIRST_CATCHUP_LOOKBACK_MS = 10 * 60 * 1000

interface BlueBubblesHandleOptions {
  timeoutMs?: number
  autonomyBudgetTrigger?: "recovery"
  semanticRecovery?: boolean
  observationReservation?: BlueBubblesObservationReservation
  lifecycleSignal?: AbortSignal
}

type CurrentBlueBubblesIngressEvidence = NonNullable<ToolContext["currentIngressEvidence"]>

interface CapturedBlueBubblesHandleOptions extends BlueBubblesHandleOptions {
  currentIngressEvidence: CurrentBlueBubblesIngressEvidence
  orientationEvidence: BlueBubblesSemanticCaptureEvent
  orientationConversationKind: OrientationConversationKind
  latestTurnCapability: BlueBubblesLatestTurnCapability
  /**
   * A newer message had the chat before this one was promoted (recovery runs a chat newest first, and a parked capture
   * keeps its old place), so every message still waiting after the last reply is newer and this one goes before them.
   */
  overtaken?: boolean
  publishAcceptedReceipt: () => void
  /**
   * Record that a turn the friend already heard from ended without its final
   * reply. Called as soon as the deadline or shutdown ends it, before the
   * turn's cleanup, so a process that exits during cleanup does not replay it.
   */
  publishSpokenTurnEnded: (reason: "turn_timeout" | "shutdown") => void
  /** The turn answers a reaction, so the agent may choose to stay silent. */
  isReactionSignal?: boolean
}

class BlueBubblesRecoveryTurnTimeoutError extends Error {
  constructor(timeoutMs: number) {
    super(`bluebubbles recovery turn timed out after ${timeoutMs}ms`)
    this.name = "BlueBubblesRecoveryTurnTimeoutError"
  }
}

class BlueBubblesActivityTimeoutError extends Error {
  constructor(operation: string, timeoutMs: number) {
    super(`bluebubbles ${operation} activity timed out after ${timeoutMs}ms`)
    this.name = "BlueBubblesActivityTimeoutError"
  }
}

function withBlueBubblesActivityTimeout<T>(
  operation: string,
  timeoutMs: number,
  controller: AbortController,
  task: (signal: AbortSignal) => Promise<T>,
): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | null = null
  controller.signal.throwIfAborted()
  let removeAbortListener!: () => void
  const aborted = new Promise<never>((_, reject) => {
    const rejectFromAbort = (): void => {
      reject(controller.signal.reason)
    }
    controller.signal.addEventListener("abort", rejectFromAbort, { once: true })
    removeAbortListener = () => controller.signal.removeEventListener("abort", rejectFromAbort)
  })
  return Promise.race([
    Promise.resolve().then(() => task(controller.signal)),
    aborted,
    new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        const error = new BlueBubblesActivityTimeoutError(operation, timeoutMs)
        controller.abort(error)
        reject(error)
      }, timeoutMs)
      /* v8 ignore next -- timer handles expose unref only in some runtimes @preserve */
      if (typeof (timer as { unref?: () => void }).unref === "function") {
        (timer as { unref: () => void }).unref()
      }
    }),
  ]).finally(() => {
    removeAbortListener()
    /* v8 ignore next -- timer is assigned unless a callback task throws synchronously; callback tasks are async @preserve */
    if (timer !== null) clearTimeout(timer)
  })
}

async function waitForBlueBubblesCallbackCleanup(
  queue: Promise<void>,
  timeoutMs: number,
  meta: Record<string, unknown>,
): Promise<boolean> {
  let timer: ReturnType<typeof setTimeout> | null = null
  let timedOut = false
  await Promise.race([
    queue,
    new Promise<void>((resolve) => {
      timer = setTimeout(() => {
        timedOut = true
        resolve()
      }, timeoutMs)
      /* v8 ignore next -- timer handles expose unref only in some runtimes @preserve */
      if (typeof (timer as { unref?: () => void }).unref === "function") {
        (timer as { unref: () => void }).unref()
      }
    }),
  ]).finally(() => {
    /* v8 ignore next -- timer is assigned for the cleanup race; null only protects unusual synchronous construction failure @preserve */
    if (timer !== null) clearTimeout(timer)
  })
  if (!timedOut) return true
  emitNervesEvent({
    level: "warn",
    component: "senses",
    event: "senses.bluebubbles_activity_cleanup_timeout",
    message: "bluebubbles callback cleanup timed out; releasing live turn lane",
    meta: { ...meta, timeoutMs },
  })
  return false
}

function resolveFriendParams(event: CanonicalBlueBubblesDirectionObservedMessage): FriendResolverParams {
  if (event.chat.isGroup) {
    return {
      provider: "imessage-handle",
      externalId: `group:${event.chat.chatGuid}`,
      displayName: event.chat.displayName ?? "Unknown Group",
      channel: "bluebubbles",
    }
  }

  return {
    provider: "imessage-handle",
    externalId: event.sender.externalId,
    displayName: event.sender.displayName,
    channel: "bluebubbles",
  }
}

function resolveGroupExternalId(event: CanonicalBlueBubblesDirectionObservedMessage): string {
  return `group:${event.chat.chatGuid}`
}

/**
 * Check if any participant in a group chat is a known family member.
 * Looks up each participant handle in the friend store.
 */
async function checkGroupHasFamilyMember(
  store: FileFriendStore,
  event: CanonicalBlueBubblesDirectionObservedMessage,
): Promise<boolean> {
  if (!event.chat.isGroup) return false
  for (const handle of event.chat.participantHandles) {
    const friend = await store.findByExternalId("imessage-handle", handle)
    if (friend?.trustLevel === "family") return true
  }
  return false
}

/**
 * Check if an acquaintance shares any group chat with a family member.
 * Compares group-prefixed externalIds between the acquaintance and all family members.
 */
async function checkHasExistingGroupWithFamily(
  store: FileFriendStore,
  senderFriend: FriendRecord,
): Promise<boolean> {
  const trustLevel = senderFriend.trustLevel ?? "friend"
  if (trustLevel !== "acquaintance") return false

  const acquaintanceGroups = new Set(
    (senderFriend.externalIds ?? [])
      .filter((eid) => eid.externalId.startsWith("group:"))
      .map((eid) => eid.externalId),
  )
  if (acquaintanceGroups.size === 0) return false

  const allFriends = await (store.listAll?.() ?? Promise.resolve([]))
  for (const friend of allFriends) {
    if (friend.trustLevel !== "family") continue
    const friendGroups = (friend.externalIds ?? [])
      .filter((eid) => eid.externalId.startsWith("group:"))
      .map((eid) => eid.externalId)
    for (const group of friendGroups) {
      if (acquaintanceGroups.has(group)) return true
    }
  }
  return false
}

function extractMessageText(content: OpenAI.ChatCompletionMessageParam["content"] | undefined): string {
  if (typeof content === "string") return content
  if (!Array.isArray(content)) return ""
  return content
    .map((part) => {
      if (part && typeof part === "object" && "type" in part && part.type === "text" && typeof part.text === "string") {
        return part.text
      }
      return ""
    })
    .filter(Boolean)
    .join("\n")
}

type HistoricalLaneSummary = {
  label: string
  key: string
  snippet: string
}

function isHistoricalLaneMetadataLine(line: string): boolean {
  return /^\[(conversation scope|recent active lanes|routing control):?/i.test(line)
    || /^- (top_level|thread:[^:]+):/i.test(line)
}

function extractHistoricalLaneSummary(
  messages: OpenAI.ChatCompletionMessageParam[],
): HistoricalLaneSummary[] {
  const seen = new Set<string>()
  const summaries: HistoricalLaneSummary[] = []
  for (let index = messages.length - 1; index >= 0; index--) {
    const message = messages[index]
    if (message.role !== "user") continue
    const text = extractMessageText(message.content)
    if (!text) continue
    const firstLine = text.split("\n")[0].trim()
    const threadMatch = firstLine.match(/thread id: ([^\]|]+)/i)
    const laneKey = threadMatch
      ? `thread:${threadMatch[1].trim()}`
      : /top[-_]level/i.test(firstLine)
        ? "top_level"
        : null
    if (!laneKey || seen.has(laneKey)) continue
    seen.add(laneKey)
    const snippet = text
      .split("\n")
      .slice(1)
      .map((line) => line.trim())
      .find((line) => line.length > 0 && !isHistoricalLaneMetadataLine(line))
      ?.slice(0, 80) ?? "(no recent text)"
    summaries.push({
      key: laneKey,
      label: laneKey === "top_level" ? "top_level" : laneKey,
      snippet,
    })
    if (summaries.length >= 5) break
  }
  return summaries
}

// Whose words the replied-to message was: the agent's own account, the person replying, or someone else.
function repliedMessageAuthor(replied: BlueBubblesRepliedMessage, actorExternalId: string): ReplyingToAuthor {
  if (replied.fromMe) return "agent"
  return replied.senderAddress && replied.senderAddress === actorExternalId ? "person" : "other"
}

function buildBlueBubblesOrientationSource(
  event: BlueBubblesNormalizedMessage,
  existingMessages: OpenAI.ChatCompletionMessageParam[],
  evidence: BlueBubblesSemanticCaptureEvent,
  conversationKind: OrientationConversationKind,
  repliedToText?: string | null,
  repliedToAuthor?: ReplyingToAuthor,
): OrientationSource {
  const repairNotice = event.repairNotice?.trim()
  const actor = evidence.actor
  const participants = evidence.participants
    .filter((participant) => !(
      participant.provider === actor.provider
      && participant.externalId === actor.externalId
    ))
    .map((participant) => ({
      role: "group_participant_only" as const,
      provider: participant.provider,
      externalId: participant.externalId,
      displayName: participant.displayName,
    }))
  const presentation = {
    authority: "presentation_only" as const,
    conversationKind,
    event: {
      provider: evidence.provider,
      kind: evidence.kind,
      sourceEventType: evidence.sourceEventType,
      fromMe: evidence.fromMe,
    },
    actor: {
      role: "observed_actor" as const,
      provider: actor.provider,
      externalId: actor.externalId,
      displayName: actor.displayName,
    },
    participants,
  }

  const summaries = extractHistoricalLaneSummary(existingMessages)
  const threadId = event.threadOriginatorGuid?.trim() || undefined
  const hasThreadRoute = !!threadId || summaries.some((summary) => summary.key.startsWith("thread:"))
  return {
    kind: "bluebubbles",
    ...presentation,
    lane: threadId ? "thread" : "top_level",
    defaultReplyTarget: threadId ? "current_lane" : "top_level",
    ...(threadId ? { threadId } : {}),
    ...(repliedToText ? { replyingToText: repliedToText, ...(repliedToAuthor ? { replyingToAuthor: repliedToAuthor } : {}) } : {}),
    ...(repairNotice ? { repairNotice } : {}),
    ...(summaries.length > 0 ? { recentLanes: summaries } : {}),
    ...(hasThreadRoute
      ? { routingHint: "use set_reply_target to choose current_lane, top_level, or a listed thread before sending BlueBubbles-specific replies." }
      : {}),
  }
}

function buildInboundText(
  event: BlueBubblesNormalizedMessage,
): string {
  const baseText = event.textForAgent
  if (!event.chat.isGroup) {
    return baseText
  }
  return `${event.sender.displayName}: ${baseText}`
}

function buildInboundContent(
  event: BlueBubblesNormalizedMessage,
): OpenAI.ChatCompletionUserMessageParam["content"] {
  const text = buildInboundText(event)
  if (!event.inputPartsForAgent || event.inputPartsForAgent.length === 0) {
    return text
  }

  return [
    { type: "text", text },
    ...event.inputPartsForAgent,
  ]
}

function sessionUserMessageIndex(
  event: BlueBubblesNormalizedMessage,
  existingMessages: OpenAI.ChatCompletionMessageParam[],
): number {
  const fragment = event.textForAgent.trim()
  if (!fragment) return -1
  return existingMessages.findLastIndex((message) => (
    message.role === "user" && extractMessageText(message.content).includes(fragment)
  ))
}

/**
 * A turn saves the friend's message before the model runs, so the text alone
 * does not prove the message was answered. Only a later assistant reply does;
 * a proactive send recorded in the session afterwards does not count.
 */
function sessionAlreadyAnsweredMessage(
  event: BlueBubblesNormalizedMessage,
  existingMessages: OpenAI.ChatCompletionMessageParam[],
): boolean {
  const index = sessionUserMessageIndex(event, existingMessages)
  return index >= 0 && existingMessages.slice(index + 1).some((message) => (
    message.role === "assistant" && !isRecordedOutboundText(extractMessageText(message.content))
  ))
}

/**
 * A superseded message's own earlier attempt may have saved it before its turn timed out or was shut down. That copy
 * carries its capture key, which is one per inbound event (an edit has its own, apart from the message it edits); the
 * same words in another message ("ok", "ok") do not.
 */
function sessionHoldsCapture(captureKeyHash: string, events: SessionEvent[] | undefined): boolean {
  return (events ?? []).some((saved) => saved.provenance.inbound?.messageId === captureKeyHash)
}

/** Puts an overtaken message before the newer messages still waiting after the last reply, so they keep the order they were sent in. */
function beforeUnansweredMessages(
  messages: OpenAI.ChatCompletionMessageParam[],
  message: OpenAI.ChatCompletionMessageParam,
): OpenAI.ChatCompletionMessageParam[] {
  let index = messages.length
  while (index > 0 && messages[index - 1]!.role === "user") index--
  return [...messages.slice(0, index), message, ...messages.slice(index)]
}

/** Drop the unanswered copy a dead turn left at the tail, so the replay adds the message once. */
function withoutUnansweredTail(
  event: BlueBubblesNormalizedMessage,
  messages: OpenAI.ChatCompletionMessageParam[],
): OpenAI.ChatCompletionMessageParam[] {
  return sessionUserMessageIndex(event, messages) === messages.length - 1
    ? messages.slice(0, -1)
    : messages
}

function getBlueBubblesContinuityIngressTexts(event: CanonicalBlueBubblesDirectionObservedMessage): string[] {
  const text = event.textForAgent.trim()
  if (text.length > 0) return [text]

  const fallbackText = (event.inputPartsForAgent ?? [])
    .map((part) => {
      if (part.type === "text" && typeof part.text === "string") {
        return part.text.trim()
      }
      return ""
    })
    .filter(Boolean)
    .join("\n")

  return fallbackText ? [fallbackText] : []
}

function sha256Hex(input: string): string {
  return createHash("sha256").update(input).digest("hex")
}

function blueBubblesAutonomyTarget(event: BlueBubblesNormalizedEvent): Record<string, string | undefined> {
  return {
    messageGuid: event.messageGuid,
    sessionKeyHash: sha256Hex(event.chat.sessionKey),
    chatGuidHash: event.chat.chatGuid ? sha256Hex(event.chat.chatGuid) : undefined,
    chatIdentifierHash: event.chat.chatIdentifier ? sha256Hex(event.chat.chatIdentifier) : undefined,
  }
}

function blueBubblesRecoveryStormInput(
  agentName: string,
  event: BlueBubblesNormalizedEvent,
  source: BlueBubblesInboundSource,
): AutonomyStormInput {
  return {
    agent: agentName,
    triggerType: "recovery",
    sourceKind: "sense",
    senseOrHabit: "bluebubbles",
    provider: "bluebubbles-recovery",
    target: blueBubblesAutonomyTarget(event),
    normalizedErrorName: "BlueBubblesRecoveryError",
    normalizedErrorCode: "RECOVERY_FAILED",
    codeLocation: `senses/bluebubbles/${source}`,
    idempotencyBucket: `bluebubbles-recovery:${source}`,
  }
}

function shouldUseBlueBubblesRecoveryBudget(
  source: BlueBubblesInboundSource,
  options: BlueBubblesHandleOptions,
): boolean {
  return options.autonomyBudgetTrigger === "recovery"
    || source === "mutation-recovery"
    || source === "upstream-catchup"
    || source === "recovery-bootstrap"
}

function shouldCountBlueBubblesRecoveryResultAsSkipped(reason: BlueBubblesHandleResult["reason"]): boolean {
  return reason === "already_processed"
    || reason === "autonomy_budget_blocked"
    || reason === "mutation_state_only"
    || reason === "from_me"
}

function recordBlueBubblesRecoveryFailureForBudget(
  agentName: string,
  event: BlueBubblesNormalizedEvent,
  source: BlueBubblesInboundSource,
): void {
  try {
    recordAutonomyFailure(getAgentRoot(agentName), {
      ...blueBubblesRecoveryStormInput(agentName, event, source),
    })
  } catch {
    // Autonomy failure accounting must not turn a recovery error into a broader sense outage.
  }
}

function insertEphemeralContextMessages(
  messages: OpenAI.ChatCompletionMessageParam[],
  contextMessages: OpenAI.ChatCompletionMessageParam[],
  currentUserMessage?: OpenAI.ChatCompletionMessageParam,
): OpenAI.ChatCompletionMessageParam[] {
  if (contextMessages.length === 0) return messages
  const requiredCurrentIndex = currentUserMessage ? messages.indexOf(currentUserMessage) : -1
  const insertionIndex = requiredCurrentIndex >= 0 ? requiredCurrentIndex : Math.max(0, messages.length - 1)
  return [
    ...messages.slice(0, insertionIndex),
    ...contextMessages,
    ...messages.slice(insertionIndex),
  ]
}

interface PreparedBlueBubblesContextMessages {
  messages: OpenAI.ChatCompletionMessageParam[]
  contextPacketIds: string[]
  verifiedPredecessorMessage?: OpenAI.ChatCompletionMessageParam
}

function knownProviderMessageTexts(messages: OpenAI.ChatCompletionMessageParam[]): string[] {
  return messages
    .map((message) => extractMessageText(message.content))
    .map((text) => text.trim())
    .filter((text) => text.length > 0)
}

async function buildBlueBubblesContextMessages(input: {
  agentName: string
  agentRoot: string
  client: BlueBubblesClient
  event: CanonicalBlueBubblesDirectionObservedMessage
  knownMessages: OpenAI.ChatCompletionMessageParam[]
}): Promise<PreparedBlueBubblesContextMessages> {
  const event = input.event
  if (!Number.isFinite(event.timestamp)) return { messages: [], contextPacketIds: [] }
  let result: Awaited<ReturnType<typeof buildBlueBubblesContextPacket>>
  try {
    result = await buildBlueBubblesContextPacket({
      agentName: input.agentName,
      client: input.client,
      event,
      knownMessageTexts: knownProviderMessageTexts(input.knownMessages),
    })
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_context_packet_error",
      message: "failed to build live bluebubbles context packet",
      meta: {
        messageGuid: event.messageGuid,
        reason: error instanceof Error ? error.message : String(error),
      },
    })
    return { messages: [], contextPacketIds: [] }
  }
  if (!result) return { messages: [], contextPacketIds: [] }
  const { packet, optionalRendered, verifiedPredecessorMessage, historyCount } = result
  const prepared = {
    messages: optionalRendered
      ? [{ role: "system" as const, content: optionalRendered.text }]
      : [],
    verifiedPredecessorMessage,
  }
  try {
    writeSenseContextPacket(input.agentRoot, packet)
    emitNervesEvent({
      component: "senses",
      event: "senses.bluebubbles_context_packet_injected",
      message: "injected bluebubbles same-chat context packet",
      meta: {
        packetId: packet.packetId,
        messageGuid: event.messageGuid,
        contextMessages: historyCount,
      },
    })
    return {
      ...prepared,
      contextPacketIds: [packet.packetId],
    }
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_context_packet_error",
      message: "failed to build live bluebubbles context packet",
      meta: {
        messageGuid: event.messageGuid,
        reason: error instanceof Error ? error.message : String(error),
      },
    })
    return { ...prepared, contextPacketIds: [] }
  }
}

function createReplyTargetController(event: CanonicalBlueBubblesDirectionObservedMessage): BlueBubblesReplyTargetController {
  const defaultTargetLabel = event.threadOriginatorGuid?.trim() ? "current_lane" : "top_level"
  let selection: ReplyTargetSelection =
    event.threadOriginatorGuid?.trim()
      ? { target: "current_lane" }
      : { target: "top_level" }

  return {
    getReplyToMessageGuid(): string | undefined {
      if (selection.target === "top_level") return undefined
      if (selection.target === "thread") return selection.messageId.trim()
      return event.threadOriginatorGuid?.trim() ? event.messageGuid : undefined
    },
    setSelection(next: ReplyTargetSelection): string {
      selection = next
      if (next.target === "top_level") {
        return "bluebubbles reply target override: top_level"
      }
      if (next.target === "thread") {
        return `bluebubbles reply target override: thread:${next.messageId}`
      }
      return `bluebubbles reply target: using default for this turn (${defaultTargetLabel})`
    },
  }
}

function emitBlueBubblesMarkReadWarning(chat: BlueBubblesChatRef, error: unknown): void {
  emitNervesEvent({
    level: "warn",
    component: "senses",
    event: "senses.bluebubbles_mark_read_error",
    message: "failed to mark bluebubbles chat as read",
    meta: {
      chatGuid: chat.chatGuid ?? null,
      reason: error instanceof Error ? error.message : String(error),
    },
  })
}

export function createBlueBubblesCallbacks(
  client: BlueBubblesClient,
  chat: BlueBubblesChatRef,
  replyTarget: BlueBubblesReplyTargetController,
  isGroupChat: boolean,
  onVisibleActivity?: () => void,
  options: {
    enableActivitySignals?: boolean
    admitOutbound?: () => Promise<boolean>
    isOutboundCurrent?: () => boolean
    isOutboundAdmittedNow?: () => boolean
    onFinalTransportInvoked?: () => void
    onFinalTransportAccepted?: () => void
    durableOutbound?: {
      agentRoot: string
      idempotencyKey: string
      attachment: BlueBubblesAttachmentIdentityInput
      /** Gives each mid-turn message its own outbound record, keyed under this prefix. */
      speakIdempotencyKeyPrefix?: string
    }
    /**
     * Note a send before it can reach anyone: a mid-turn message, or a tool that messages a person. It writes to
     * disk, so a turn cut off by a crash is not replayed into sending it again.
     */
    noteSend?: (spoke: TurnSpoke) => void
  } = {},
): BlueBubblesCallbacks {
  let textBuffer = ""
  let typingActive = false
  let typingCouldBeActive = false
  let queue = Promise.resolve()
  let outboundClosed = false
  let nextCleanupToken = 0
  const activeCleanupTokens = new Set<number>()
  const activeActivityControllers = new Set<AbortController>()
  // Per-turn outward-send dedupe. A single createBlueBubblesCallbacks lifetime
  // serves one inbound turn, so collapsing identical outward bodies inside
  // this closure is scoped tightly: each fresh inbound turn starts with an
  // empty set. Mid-turn settle/proof retry loops historically caused the
  // agent to re-emit the same answer through multiple speak calls and a
  // final flush, surfacing as 4 near-identical iMessages from one ask
  // (2026-05-08 06:18 incident). The guard lets the engine retry harmlessly
  // without duplicating outward delivery to the friend.
  //
  // PR #699 used exact whitespace+case-normalized match. Post-#699 evidence
  // (2026-05-09 05:25 UTC, evt-001814 + evt-001818) showed two answers that
  // start "yep — I looked it up… Assuming you mean AMC's The Audacity…" with
  // substantially the same content but slight rephrasing — the LLM rewrites
  // the same answer on a retry/recovery loop and bypasses an exact-match
  // guard. We now also keep the original token sets so a fuzzy (Jaccard)
  // check catches near-duplicates from the same turn.
  const sentOutwardTextNorms = new Set<string>()
  const sentOutwardTokenSets: Array<Set<string>> = []
  let midTurnSpeakCount = 0
  const toolSends = options.noteSend ? outwardSendTracker(options.noteSend) : null

  /** Reserve a mid-turn message's own outbound record, so the send leaves a `bbout_*` record like the final reply. */
  function reserveMidTurnSpeak(text: string, replyToMessageGuid: string | undefined): BlueBubblesOutboundRecord | null | "duplicate" {
    const durableOutbound = options.durableOutbound
    if (!durableOutbound?.speakIdempotencyKeyPrefix) return null
    midTurnSpeakCount += 1
    const idempotencyKey = `${durableOutbound.speakIdempotencyKeyPrefix}:speak-${midTurnSpeakCount}`
    const reservation = reserveBlueBubblesOutbound({
      agentRoot: durableOutbound.agentRoot,
      idempotencyKey,
      chat,
      attachment: durableOutbound.attachment,
      text,
      tempGuid: `ouro-speak-${createHash("sha256").update(idempotencyKey).digest("hex").slice(0, 32)}`,
      ...(replyToMessageGuid ? { replyToMessageGuid } : {}),
    })
    /* v8 ignore next -- each turn has its own random key prefix and counter, so a key is never reserved twice @preserve */
    if (reservation.status !== "reserved") return "duplicate"
    return reservation.record
  }

  function recordMidTurnSpeakState(record: BlueBubblesOutboundRecord | null, update: (recordId: string, at: string) => void): void {
    if (!record) return
    try {
      update(record.recordId, new Date().toISOString())
    /* v8 ignore start -- the send is already noted in the turn's attempts; a failed status write loses only the status @preserve */
    } catch (stateError) {
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.bluebubbles_outbound_state_error",
        message: "failed to record a bluebubbles mid-turn message's transport state",
        meta: { recordId: record.recordId, reason: String(stateError) },
      })
    }
    /* v8 ignore stop */
  }

  async function canRunOutbound(): Promise<boolean> {
    if (outboundClosed) return false
    if (options.isOutboundCurrent && !options.isOutboundCurrent()) return false
    if (options.admitOutbound && !await options.admitOutbound()) return false
    if (outboundClosed) return false
    if (options.isOutboundCurrent && !options.isOutboundCurrent()) return false
    return true
  }

  function enqueue(
    operation: string,
    task: (signal: AbortSignal) => Promise<void>,
    enqueueOptions: { cleanupToken?: number } = {},
  ): void {
    const cleanupToken = enqueueOptions.cleanupToken
    const controller = new AbortController()
    activeActivityControllers.add(controller)
    queue = queue
      .then(async () => {
        if (cleanupToken === undefined) {
          if (!await canRunOutbound()) return
        } else if (!activeCleanupTokens.has(cleanupToken)) {
          return
        }
        await withBlueBubblesActivityTimeout(
          operation,
          BLUEBUBBLES_ACTIVITY_OPERATION_TIMEOUT_MS,
          controller,
          task,
        )
      })
      .catch((error) => {
        if (controller.signal.aborted && !(error instanceof BlueBubblesActivityTimeoutError)) return
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_activity_error",
          message: "bluebubbles activity transport failed",
          meta: { operation, reason: error instanceof Error ? error.message : String(error) },
        })
      })
      .finally(() => {
        activeActivityControllers.delete(controller)
      })
  }

  function abortActiveActivity(reason: string): void {
    for (const controller of activeActivityControllers) {
      controller.abort(new Error(reason))
    }
  }

  function enqueueTypingStop(): void {
    typingActive = false
    const cleanupToken = ++nextCleanupToken
    activeCleanupTokens.add(cleanupToken)
    enqueue("typing_stop", async (signal) => {
      try {
        await client.setTyping(chat, false, signal)
        typingCouldBeActive = false
      } finally {
        activeCleanupTokens.delete(cleanupToken)
      }
    }, { cleanupToken })
  }

  function startTypingNow(): void {
    /* v8 ignore next -- defensive guard: callers already check typingActive @preserve */
    if (typingActive) return
    /* v8 ignore next -- defensive guard: public callback entrypoints already drop after outbound close @preserve */
    if (outboundClosed) return
    typingActive = true
    typingCouldBeActive = true
    enqueue("typing_start", async (signal) => {
      const [markReadResult, typingResult] = await Promise.allSettled([
        client.markChatRead(chat, signal),
        client.setTyping(chat, true, signal),
      ])
      if (markReadResult.status === "rejected") {
        emitBlueBubblesMarkReadWarning(chat, markReadResult.reason)
      }
      if (typingResult.status === "rejected") {
        throw typingResult.reason
      }
    })
  }

  function recordVisibleActivity(): void {
    onVisibleActivity?.()
  }

  function isDuplicateOutwardText(trimmed: string): boolean {
    const norm = trimmed.replace(/\s+/g, " ").trim().toLowerCase()
    if (sentOutwardTextNorms.has(norm)) return true
    // Fuzzy near-duplicate: when the same answer is rephrased between speak
    // and settle (or across two speak calls in a recovery loop), the exact
    // norm differs but token overlap is very high. We compare against every
    // already-sent body's token set; if any has Jaccard overlap >= the
    // threshold, treat as a duplicate. We require a minimum token count on
    // the new body so single-word replies ("yes", "ok") don't get suppressed
    // against any previous short one with shared tokens.
    const newTokens = tokenizeForDedupe(trimmed)
    if (newTokens.size >= NEAR_DUPLICATE_MIN_TOKENS) {
      for (const prevTokens of sentOutwardTokenSets) {
        if (prevTokens.size < NEAR_DUPLICATE_MIN_TOKENS) continue
        if (jaccardSimilarity(newTokens, prevTokens) >= NEAR_DUPLICATE_JACCARD_THRESHOLD) {
          return true
        }
      }
    }
    sentOutwardTextNorms.add(norm)
    sentOutwardTokenSets.push(newTokens)
    return false
  }

  function emitDuplicateOutwardSuppressed(site: "flushNow" | "flush", messageLength: number): void {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "bluebubbles.duplicate_outward_suppressed",
      message: "suppressed near-identical outward send within single inbound turn",
      meta: {
        site,
        chatGuid: chat.chatGuid ?? null,
        messageLength,
      },
    })
  }

  return {
    settleOutputMode: "retractable_buffer",
    onModelStart(): void {
      if (outboundClosed) return
      if (options.enableActivitySignals !== false && !isGroupChat) startTypingNow()
      emitNervesEvent({
        component: "senses",
        event: "senses.bluebubbles_turn_start",
        message: "bluebubbles turn started",
        meta: { chatGuid: chat.chatGuid ?? null },
      })
    },

    onModelStreamStart(): void {
      emitNervesEvent({
        component: "senses",
        event: "senses.bluebubbles_stream_start",
        message: "bluebubbles non-streaming response started",
        meta: {},
      })
    },

    onTextChunk(text: string): void {
      if (outboundClosed) return
      if (options.enableActivitySignals !== false && isGroupChat && !typingActive) startTypingNow()
      textBuffer += text
    },

    onReasoningChunk(_text: string): void {},

    onToolStart(name: string, _args: Record<string, string>): void {
      if (outboundClosed) return
      // Tool activity is a reply commitment, but iMessage is not a tool-progress
      // console. Keep the human-facing thread quiet until the agent has real
      // text, while preserving native read/typing signals and nerves telemetry
      // for debugging.
      if (options.enableActivitySignals !== false && !typingActive && name !== "observe" && name !== "speak") startTypingNow()
      toolSends?.started(name, _args)
      emitNervesEvent({
        component: "senses",
        event: "senses.bluebubbles_tool_start",
        message: "bluebubbles tool execution started",
        meta: { name },
      })
    },

    onToolDispatch(name: string): void {
      // Just before the handler runs: a tool that messages a person is noted on disk first, or does not run.
      toolSends?.dispatched(name)
    },

    onToolEnd(name: string, summary: string, success: boolean): void {
      emitNervesEvent({
        component: "senses",
        event: "senses.bluebubbles_tool_end",
        message: "bluebubbles tool execution completed",
        meta: { name, success, summary },
      })
    },

    onError(error: Error, severity: "transient" | "terminal"): void {
      emitNervesEvent({
        level: severity === "terminal" ? "error" : "warn",
        component: "senses",
        event: "senses.bluebubbles_turn_error",
        message: "bluebubbles turn callback error",
        meta: { severity, reason: error.message },
      })
    },

    onClearText(): void {
      textBuffer = ""
    },

    async flushNow(): Promise<void> {
      if (outboundClosed) {
        textBuffer = ""
        return
      }
      // Contract: throws if delivery fails. We deliberately let `client.sendText`
      // rejections propagate so the engine's speak interception can mark the
      // tool call as failed and tell the agent the message did not reach the
      // friend (rather than silently logging and pretending success).
      const trimmed = textBuffer.trim()
      if (!trimmed) return
      textBuffer = ""
      if (containsInternalMetaMarkers(trimmed)) {
        emitBluebubblesMetaBlocked({
          site: "flushNow",
          message: "bluebubbles speak text blocked: internal meta markers",
          meta: {
            chatGuid: chat.chatGuid ?? null,
            messageLength: trimmed.length,
          },
        })
        return
      }
      if (isDuplicateOutwardText(trimmed)) {
        emitDuplicateOutwardSuppressed("flushNow", trimmed.length)
        return
      }
      if (!await canRunOutbound()) return
      // Checked before the speak is reserved or counted as seen, since a refused speak never leaves.
      const letterRefusal = letterChatRefusal({ what: "message", chat, text: trimmed }, getAgentRoot)
      if (letterRefusal) throw new BlueBubblesSendError({ message: letterRefusal, httpStatus: null, errorCode: "letter_guard", transportInvoked: false })
      const replyToMessageGuid = replyTarget.getReplyToMessageGuid()
      const speakRecord = reserveMidTurnSpeak(trimmed, replyToMessageGuid)
      /* v8 ignore next 4 -- see reserveMidTurnSpeak: a fresh key is never already reserved @preserve */
      if (speakRecord === "duplicate") {
        emitDuplicateOutwardSuppressed("flushNow", trimmed.length)
        return
      }
      // Written to disk first: if this throws, nothing was sent and the speak call fails.
      try {
        options.noteSend?.(turnSpoke("speak", trimmed, speakRecord?.recordId ?? null))
      } catch (error) {
        recordMidTurnSpeakState(speakRecord, (recordId, failedAt) => markBlueBubblesOutboundFailed({
          agentRoot: options.durableOutbound!.agentRoot,
          recordId,
          failedAt,
          reason: `not sent: ${error instanceof Error ? error.message : String(error)}`,
        }))
        throw error
      }
      // Count the message as seen once it is handed to the transport: a send
      // still in flight, or one that timed out, may reach the friend anyway, and
      // a turn that ends now must not be replayed into repeating it.
      recordVisibleActivity()
      let speakResponse: Awaited<ReturnType<BlueBubblesClient["sendText"]>>
      try {
        speakResponse = await client.sendText({
          chat,
          text: trimmed,
          replyToMessageGuid,
          ...(speakRecord ? { tempGuid: speakRecord.tempGuid } : {}),
        })
      } catch (error) {
        recordMidTurnSpeakState(speakRecord, (recordId, failedAt) => markBlueBubblesOutboundFailed({
          agentRoot: options.durableOutbound!.agentRoot,
          recordId,
          failedAt,
          reason: error instanceof Error ? error.message : String(error),
        }))
        throw error
      }
      recordMidTurnSpeakState(speakRecord, (recordId, acceptedAt) => markBlueBubblesOutboundAccepted({
        agentRoot: options.durableOutbound!.agentRoot,
        recordId,
        acceptedAt,
        ...(speakResponse?.messageGuid ? { messageGuid: speakResponse.messageGuid } : {}),
      }))
      // The agent is still mid-turn, so typing stays on. iMessage clears the dots when a message lands, so a one-to-one
      // chat gets them back: the person sees the agent is still working after its ack.
      if (typingActive && !isGroupChat) {
        enqueue("typing_resume", async (signal) => { await client.setTyping(chat, true, signal) })
      }
      emitNervesEvent({
        component: "senses",
        event: "bluebubbles.speak_flush",
        message: "bluebubbles flushed mid-turn speak",
        meta: { messageLength: trimmed.length },
      })
    },

    async flush(flushOptions: { signal?: AbortSignal } = {}): Promise<BlueBubblesFinalTransportResult> {
      if (outboundClosed) {
        textBuffer = ""
        await waitForBlueBubblesCallbackCleanup(queue, BLUEBUBBLES_CALLBACK_CLEANUP_TIMEOUT_MS, {
          operation: "flush_after_close",
          chatGuid: chat.chatGuid ?? null,
        })
        return { status: "not_invoked", reason: "closed" }
      }
      await queue
      const trimmed = textBuffer.trim()
      if (!trimmed) {
        if (typingActive) {
          enqueueTypingStop()
          await queue
        }
        return { status: "not_invoked", reason: "empty" }
      }
      textBuffer = ""
      /* v8 ignore next 4 -- branch: typing may already be stopped before flush @preserve */
      if (typingActive) {
        enqueueTypingStop()
        await queue
      }
      if (containsInternalMetaMarkers(trimmed)) {
        emitBluebubblesMetaBlocked({
          site: "flush",
          message: "bluebubbles outbound text blocked: internal meta markers",
          meta: {
            chatGuid: chat.chatGuid ?? null,
            messageLength: trimmed.length,
          },
        })
        return { status: "not_invoked", reason: "blocked_meta" }
      }
      if (isDuplicateOutwardText(trimmed)) {
        emitDuplicateOutwardSuppressed("flush", trimmed.length)
        return { status: "not_invoked", reason: "duplicate" }
      }
      if (!await canRunOutbound()) return { status: "not_invoked", reason: "not_current" }
      const replyToMessageGuid = replyTarget.getReplyToMessageGuid()
      const durableOutbound = options.durableOutbound
      const durableTempGuid = durableOutbound
        ? `ouro-inbound-${createHash("sha256")
            .update(durableOutbound.idempotencyKey)
            .digest("hex")
            .slice(0, 32)}`
        : null
      const boundaryState: {
        durableRecord: BlueBubblesOutboundRecord | null
        denialReason: "not_current" | "durable_duplicate"
      } = { durableRecord: null, denialReason: "not_current" }
      const admitFinalTransport = (): boolean => {
        if (
          outboundClosed
          || (options.isOutboundCurrent && !options.isOutboundCurrent())
          || (options.isOutboundAdmittedNow && !options.isOutboundAdmittedNow())
        ) {
          boundaryState.denialReason = "not_current"
          return false
        }
        if (!durableOutbound || boundaryState.durableRecord) return true
        const reservation = reserveBlueBubblesOutbound({
          agentRoot: durableOutbound.agentRoot,
          idempotencyKey: durableOutbound.idempotencyKey,
          chat,
          attachment: durableOutbound.attachment,
          text: trimmed,
          tempGuid: durableTempGuid!,
          ...(replyToMessageGuid ? { replyToMessageGuid } : {}),
        })
        if (reservation.status !== "reserved") {
          boundaryState.denialReason = "durable_duplicate"
          return false
        }
        boundaryState.durableRecord = reservation.record
        return true
      }

      const markDurableFailure = (error: unknown): void => {
        const durableRecord = boundaryState.durableRecord
        if (!durableRecord || !durableOutbound) return
        try {
          markBlueBubblesOutboundFailed({
            agentRoot: durableOutbound.agentRoot,
            recordId: durableRecord.recordId,
            failedAt: new Date().toISOString(),
            reason: error instanceof Error ? error.message : String(error),
          })
        } catch (stateError) {
          emitNervesEvent({
            level: "error",
            component: "senses",
            event: "senses.bluebubbles_outbound_state_error",
            message: "failed to record bluebubbles outbound transport failure",
            meta: {
              recordId: durableRecord.recordId,
              reason: String(stateError),
            },
          })
        }
      }
      let response: Awaited<ReturnType<BlueBubblesClient["sendText"]>>
      while (true) {
        try {
          flushOptions.signal?.throwIfAborted()
          response = await client.sendText({
            chat,
            text: trimmed,
            replyToMessageGuid,
            ...(durableTempGuid ? { tempGuid: durableTempGuid } : {}),
            ...(flushOptions.signal ? { signal: flushOptions.signal } : {}),
            beforeTransportInvocation: admitFinalTransport,
            onTransportInvocation: options.onFinalTransportInvoked,
          })
          break
        } catch (error) {
          if (
            error instanceof BlueBubblesSendError
            && error.transportInvoked === false
            && error.errorCode === "admission_denied"
          ) {
            if (boundaryState.denialReason === "durable_duplicate") {
              return { status: "not_invoked", reason: "durable_duplicate" }
            }
            // A newer observation may be only a temporary fence (duplicate,
            // audit-only, or otherwise non-promoting). Re-await admission and
            // retry the same durable reservation if this turn remains current.
            if (!await canRunOutbound()) {
              markDurableFailure(error)
              return { status: "not_invoked", reason: "not_current" }
            }
            continue
          }
          markDurableFailure(error)
          throw error
        }
      }
      const durableRecord = boundaryState.durableRecord
      if (durableRecord && durableOutbound) {
        try {
          markBlueBubblesOutboundAccepted({
            agentRoot: durableOutbound.agentRoot,
            recordId: durableRecord.recordId,
            acceptedAt: new Date().toISOString(),
            ...(response.messageGuid ? { messageGuid: response.messageGuid } : {}),
          })
        } catch (stateError) {
          emitNervesEvent({
            level: "error",
            component: "senses",
            event: "senses.bluebubbles_outbound_state_error",
            message: "failed to record accepted bluebubbles outbound transport",
            meta: {
              recordId: durableRecord.recordId,
              reason: String(stateError),
            },
          })
        }
      }
      options.onFinalTransportAccepted?.()
      recordVisibleActivity()
      return { status: "accepted" }
    },

    async finish(options: { timeoutMs?: number } = {}): Promise<void> {
      const cleanupTimeoutMs = options.timeoutMs ?? BLUEBUBBLES_CALLBACK_CLEANUP_TIMEOUT_MS
      const needsTypingStop = typingActive
      if (needsTypingStop) {
        enqueueTypingStop()
      }
      const drained = await waitForBlueBubblesCallbackCleanup(queue, cleanupTimeoutMs, {
        operation: "finish",
        chatGuid: chat.chatGuid ?? null,
      })
      if (!drained) {
        // The queued start/read request may outlive this turn's bounded lane.
        // Invalidate its deferred stop, then issue one stop request now while A
        // still owns the canonical lock so B cannot start typing ahead of it.
        activeCleanupTokens.clear()
        abortActiveActivity("bluebubbles activity superseded by bounded cleanup")
        await waitForBlueBubblesCallbackCleanup(queue, cleanupTimeoutMs, {
          operation: "finish_after_activity_abort",
          chatGuid: chat.chatGuid ?? null,
        })
      }
      if (typingCouldBeActive) {
        const fallbackController = new AbortController()
        try {
          await withBlueBubblesActivityTimeout(
            "typing_stop_fallback",
            cleanupTimeoutMs,
            fallbackController,
            (signal) => client.setTyping(chat, false, signal),
          )
          typingCouldBeActive = false
        } catch (error) {
          emitNervesEvent({
            level: "warn",
            component: "senses",
            event: "senses.bluebubbles_activity_error",
            message: "bluebubbles activity transport failed",
            meta: {
              operation: "typing_stop_fallback",
              reason: error instanceof Error ? error.message : String(error),
            },
          })
        }
      }
      activeCleanupTokens.clear()
    },

    cancelOutbound(reason: "turn_timeout" | "superseded" | "shutdown"): void {
      outboundClosed = true
      textBuffer = ""
      abortActiveActivity(`bluebubbles outbound ${reason}`)
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_outbound_closed",
        message: "bluebubbles outbound callbacks closed for timed-out turn",
        meta: { chatGuid: chat.chatGuid ?? null, reason },
      })
    },
  }
}

async function readRequestBody(req: http.IncomingMessage): Promise<string> {
  let body = ""
  for await (const chunk of req) {
    body += chunk.toString()
  }
  return body
}

function writeJson(res: http.ServerResponse, statusCode: number, payload: unknown): void {
  res.statusCode = statusCode
  res.setHeader("Content-Type", "application/json; charset=utf-8")
  res.end(JSON.stringify(payload))
}

function writeSemanticCaptureFailure(res: http.ServerResponse): void {
  res.statusCode = 503
  res.setHeader("Content-Type", "application/json")
  res.end('{"ok":false,"error":"semantic_capture_failed"}')
}

/** The webhook takes a post only with the server's password; one without it is refused, not let through. */
function isWebhookPasswordValid(url: URL, expectedPassword: string): boolean {
  const provided = Buffer.from(url.searchParams.get("password") ?? "", "utf8")
  const expected = Buffer.from(expectedPassword, "utf8")
  return expected.length > 0 && provided.length === expected.length && timingSafeEqual(provided, expected)
}

function normalizeHandleForSelfMatch(handle: string): string {
  const trimmed = handle.trim().toLowerCase()
  if (!trimmed) return ""
  // Phone-shaped: strip everything but digits so +1 (415) 555-... matches 14155550000.
  if (/[+\d]/.test(trimmed) && !trimmed.includes("@")) {
    const digits = trimmed.replace(/\D/g, "")
    if (digits.length >= 7) return digits
  }
  return trimmed
}

export function isAgentSelfHandle(senderExternalId: string | undefined, ownHandles: readonly string[]): boolean {
  if (!senderExternalId || !senderExternalId.trim()) return false
  const target = normalizeHandleForSelfMatch(senderExternalId)
  /* v8 ignore start -- target is non-empty by construction since senderExternalId was just verified non-whitespace */
  if (!target) return false
  /* v8 ignore stop */
  for (const own of ownHandles) {
    if (normalizeHandleForSelfMatch(own) === target) return true
  }
  return false
}

/**
 * In-memory store of agent iMessage handles auto-discovered from group-chat
 * `event.fromMe === true` events. Bluebubbles can attribute the peer's handle
 * as `event.sender.externalId` on 1:1 outbound messages, so discovery is
 * intentionally limited to the group echo bug that motivated
 * `bluebubbles.ownHandles` originally.
 *
 * Per-process. A daemon restart re-learns from the next outbound. The
 * accompanying nerves event (`senses.bluebubbles_own_handle_discovered`)
 * tells the operator what to add to `bluebubbles.ownHandles` for cross-
 * restart durability.
 */
const discoveredOwnHandles = new Set<string>()

export function getDiscoveredOwnHandles(): readonly string[] {
  return [...discoveredOwnHandles]
}

export function clearDiscoveredOwnHandles(): void {
  discoveredOwnHandles.clear()
}

export function recordDiscoveredOwnHandle(senderExternalId: string | undefined): boolean {
  if (!senderExternalId || !senderExternalId.trim()) return false
  const trimmed = senderExternalId.trim()
  const normalized = normalizeHandleForSelfMatch(trimmed)
  /* v8 ignore next -- defensive: normalizeHandleForSelfMatch only returns falsy for empty input, already guarded above @preserve */
  if (!normalized) return false
  for (const existing of discoveredOwnHandles) {
    if (normalizeHandleForSelfMatch(existing) === normalized) return false
  }
  discoveredOwnHandles.add(trimmed)
  emitNervesEvent({
    level: "info",
    component: "senses",
    event: "senses.bluebubbles_own_handle_discovered",
    message: "captured a new agent-owned bluebubbles handle from an isFromMe outbound — add to bluebubbles.ownHandles for cross-restart durability",
    meta: { handle: trimmed, totalDiscovered: discoveredOwnHandles.size },
  })
  return true
}

function isSelfFriendRecord(friend: FriendRecord | null, agentName: string): boolean {
  if (!friend || friend.kind !== "agent") return false
  const normalizedAgent = agentName.trim().toLowerCase()
  const name = friend.name?.trim().toLowerCase()
  const bundleName = friend.agentMeta?.bundleName?.trim().toLowerCase()
  return name === normalizedAgent || bundleName === normalizedAgent
}

async function shouldFilterAgentSelfHandle(
  event: BlueBubblesNormalizedEvent,
  resolvedDeps: RuntimeDeps,
): Promise<boolean> {
  if (!event.chat.isGroup) return false
  if (!isAgentSelfHandle(event.sender.externalId, resolvedDeps.getOwnHandles())) return false

  const store = resolvedDeps.createFriendStore()
  const knownFriend = await store
    .findByExternalId("imessage-handle", event.sender.externalId)
    .catch(() => null)

  if (knownFriend && !isSelfFriendRecord(knownFriend, resolvedDeps.getAgentName())) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_self_handle_bypassed_known_friend",
      message: "did not filter bluebubbles sender even though it matched ownHandles because it resolves to a known non-self friend",
      meta: {
        messageGuid: event.messageGuid,
        kind: event.kind,
        senderExternalId: event.sender.externalId,
        friendId: knownFriend.id,
      },
    })
    return false
  }

  return true
}

type BlueBubblesDirectionObservedEvent = BlueBubblesNormalizedEvent & { fromMe: boolean }
type BlueBubblesDirectionObservedMessage = BlueBubblesNormalizedMessage & { fromMe: boolean }
type CanonicalBlueBubblesDirectionObservedMessage = BlueBubblesDirectionObservedMessage & {
  chat: BlueBubblesChatRef & {
    chatGuid: string
    sendTarget: { kind: "chat_guid"; value: string }
  }
}

interface BlueBubblesStagedPostTurn {
  sessionPath: string
  prepared: PostTurnPrepared
  usage?: UsageData
  state?: SessionContinuityState
}

interface BlueBubblesStagedTokenPromotion {
  store: Parameters<typeof accumulateFriendTokens>[0]
  friendId: string
  usage?: UsageData
}

interface BlueBubblesTurnStage {
  postTurn?: BlueBubblesStagedPostTurn
  tokens?: BlueBubblesStagedTokenPromotion
  failoverState: FailoverState
}

function createBlueBubblesTurnStage(sessionKey: string): BlueBubblesTurnStage {
  return {
    failoverState: structuredClone(bbFailoverStates.get(sessionKey) ?? { pending: null }),
  }
}

function persistAcceptedBlueBubblesProjection(input: {
  stage: BlueBubblesTurnStage
  deps: RuntimeDeps
  event: CanonicalBlueBubblesDirectionObservedMessage
}): void {
  const { stage, deps, event } = input
  if (stage.postTurn) {
    try {
      deps.postTurnPersist(
        stage.postTurn.sessionPath,
        stage.postTurn.prepared,
        stage.postTurn.usage,
        stage.postTurn.state,
      )
    } catch (error) {
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.bluebubbles_accepted_projection_failed",
        message: "accepted bluebubbles reply could not be projected into canonical session history",
        meta: {
          messageGuid: event.messageGuid,
          sessionKey: event.chat.sessionKey,
          reason: error instanceof Error ? error.message : String(error),
        },
      })
    }
  }
}

function promoteAcceptedBlueBubblesAncillaryState(input: {
  stage: BlueBubblesTurnStage
  deps: RuntimeDeps
  agentName: string
  event: CanonicalBlueBubblesDirectionObservedMessage
  source: BlueBubblesInboundSource
  processedOutcome: "turn-complete" | "trust-gated"
}): void {
  const { stage, deps, agentName, event, source } = input
  try {
    deps.promoteFailoverState(event.chat.sessionKey, stage.failoverState)
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_failover_state_promotion_failed",
      message: "accepted bluebubbles reply could not promote staged failover state",
      meta: {
        messageGuid: event.messageGuid,
        sessionKey: event.chat.sessionKey,
        reason: error instanceof Error ? error.message : String(error),
      },
    })
  }

  if (stage.tokens) {
    const emitTokenPromotionFailure = (error: unknown): void => {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_token_promotion_failed",
        message: "accepted bluebubbles reply could not promote staged token usage",
        meta: {
          messageGuid: event.messageGuid,
          sessionKey: event.chat.sessionKey,
          reason: error instanceof Error ? error.message : String(error),
        },
      })
    }
    try {
      void deps.accumulateFriendTokens(
        stage.tokens.store,
        stage.tokens.friendId,
        stage.tokens.usage,
      ).catch(emitTokenPromotionFailure)
    } catch (error) {
      emitTokenPromotionFailure(error)
    }
  }

  try {
    deps.recordProcessed(agentName, event, source, input.processedOutcome)
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_processed_promotion_failed",
      message: "accepted bluebubbles reply could not promote processed sidecar state",
      meta: {
        messageGuid: event.messageGuid,
        sessionKey: event.chat.sessionKey,
        reason: error instanceof Error ? error.message : String(error),
      },
    })
  }
}

function hasObservedBlueBubblesDirection(
  event: BlueBubblesNormalizedEvent,
): event is BlueBubblesDirectionObservedEvent {
  return typeof event.fromMe === "boolean"
}

/**
 * Waits for permission to send. After a minute it marks the live turn as
 * stalled, so `ouro status` reports it, and clears the mark once it resumes.
 */
async function awaitBlueBubblesDeliveryAdmission(
  agentName: string,
  turnId: string,
  event: CanonicalBlueBubblesDirectionObservedMessage,
  capability: BlueBubblesLatestTurnCapability,
  signal: AbortSignal,
): Promise<boolean> {
  const waitingSince = Date.now()
  let stalled = false
  const stalledTimer = setTimeout(() => {
    stalled = true
    noteBlueBubblesActiveTurnAdmissionWait(agentName, turnId, new Date(waitingSince).toISOString())
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_delivery_admission_stalled",
      message: "bluebubbles reply has waited over a minute for permission to send",
      meta: {
        messageGuid: event.messageGuid,
        sessionKey: event.chat.sessionKey,
        waitedMs: Date.now() - waitingSince,
      },
    })
  }, BLUEBUBBLES_DELIVERY_ADMISSION_STALLED_MS)
  /* v8 ignore next -- timer handles expose unref only in some runtimes @preserve */
  if (typeof (stalledTimer as { unref?: () => void }).unref === "function") {
    (stalledTimer as { unref: () => void }).unref()
  }
  try {
    return await awaitDeliveryAdmission(capability, signal)
  } finally {
    clearTimeout(stalledTimer)
    if (stalled) noteBlueBubblesActiveTurnAdmissionWait(agentName, turnId, null)
  }
}

function emitBlueBubblesDeliveryAdmissionTimeout(
  event: CanonicalBlueBubblesDirectionObservedMessage,
  source: BlueBubblesInboundSource,
): void {
  emitNervesEvent({
    level: "error",
    component: "senses",
    event: "senses.bluebubbles_delivery_admission_timeout",
    message: "bluebubbles turn gave up waiting for permission to send; the message stays pending for recovery",
    meta: {
      messageGuid: event.messageGuid,
      sessionKey: event.chat.sessionKey,
      source,
    },
  })
}

async function handleBlueBubblesNormalizedEvent(
  event: CanonicalBlueBubblesDirectionObservedMessage,
  resolvedDeps: RuntimeDeps,
  source: BlueBubblesInboundSource,
  options: CapturedBlueBubblesHandleOptions,
): Promise<BlueBubblesHandleResult> {
  options.lifecycleSignal?.throwIfAborted()
  const client = resolvedDeps.createClient()
  const agentName = resolvedDeps.getAgentName()
  recoverRuntimeCwd()

  let activeTurnId: string | null = null

  // The budget holds back recovery turns. A message a newer one has overtaken only goes into its session, so it spends none.
  if (shouldUseBlueBubblesRecoveryBudget(source, options) && isLatestTurnCurrent(options.latestTurnCapability)) {
    const decision = reserveAutonomyBudget(getAgentRoot(agentName), {
      agent: agentName,
      triggerType: "recovery",
      sourceKind: "sense",
      senseOrHabit: "bluebubbles",
      target: blueBubblesAutonomyTarget(event),
      idempotencyKey: `bluebubbles-recovery:${source}:${event.messageGuid}`,
      storm: blueBubblesRecoveryStormInput(agentName, event, source),
    })
    if (!decision.allowed) {
      return { handled: true, notifiedAgent: false, kind: event.kind, reason: "autonomy_budget_blocked" }
    }
  }

  try {
    // Reserve the canonical chat lane before any asynchronous adapter setup.
    // Every admitted inbound is projected in observation order even when a
    // newer turn supersedes its inference before provider work begins.
    return await withSharedTurnLock("bluebubbles", `${agentName}:${event.chat.sessionKey}`, async () => {
      options.lifecycleSignal?.throwIfAborted()
      // Fallback self-detection: BlueBubbles sometimes broadcasts a group-chat
      // outbound message back through the webhook with `isFromMe` missing/false.
      // Keep this group-only: stale ownHandles entries must not hide real DMs.
      if (await shouldFilterAgentSelfHandle(event, resolvedDeps)) {
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_self_handle_filtered",
          message: "filtered bluebubbles event whose sender matched an agent-owned handle (isFromMe was missing/false)",
          meta: {
            messageGuid: event.messageGuid,
            kind: event.kind,
            senderExternalId: event.sender.externalId,
          },
        })
        return { handled: true, notifiedAgent: false, kind: event.kind, reason: "from_me" }
      }
      options.lifecycleSignal?.throwIfAborted()

      // Any message the person sends in a one-to-one chat shows they have had the letters that landed there on screen,
      // even with their read receipts off; the daemon checks it against the server's copy. Nothing waits on it.
      if (event.eventType === "new-message" && !event.chat.isGroup && event.fromMe !== true) {
        const messageGuid = event.messageGuid
        resolvedDeps.letterSeen(agentName, messageGuid).catch((error: Error) => {
          emitNervesEvent({ level: "warn", component: "senses", event: "senses.bluebubbles_letter_seen_unchecked", message: "couldn't tell the daemon a message was read", meta: { messageGuid, reason: error.message } })
        })
      }

      // A message in answer form ("L7 2") from a one-to-one chat may answer a letter. The daemon decides from the
      // server's copy; a recorded answer is the harness's, so it doesn't become a chat turn, and the daemon tells
      // the agent. Anything else, or a daemon that can't be asked, runs the turn as usual.
      if (event.eventType === "new-message" && !event.chat.isGroup && event.fromMe !== true && looksLikeAnswer(event.text)) {
        try {
          if (await resolvedDeps.answerLetter(agentName, event.messageGuid)) {
            emitNervesEvent({ component: "senses", event: "senses.bluebubbles_letter_answered", message: "a message answered a letter, so it is not a chat turn", meta: { messageGuid: event.messageGuid } })
            return { handled: true, notifiedAgent: false, kind: event.kind, reason: "letter_answered" }
          }
        } catch (error) {
          emitNervesEvent({ level: "warn", component: "senses", event: "senses.bluebubbles_letter_answer_unchecked", message: "couldn't ask the daemon whether a message answers a letter; it is a chat turn", meta: { messageGuid: event.messageGuid, reason: (error as Error).message } })
        }
      }

      // ── Adapter setup: friend, session, content, callbacks ────────
      const store = resolvedDeps.createFriendStore()
      const resolver = resolvedDeps.createFriendResolver(store, resolveFriendParams(event))
      const baseContext = await resolver.resolve()
      options.lifecycleSignal?.throwIfAborted()
      const context = { ...baseContext, isGroupChat: event.chat.isGroup }
      const replyTarget = createReplyTargetController(event)
      const friendId = context.friend.id
      const sessPath = resolvedDeps.sessionPath(friendId, "bluebubbles", event.chat.sessionKey)
      return await resolvedDeps.withSessionTurnLease(sessPath, async (sessionTurnLease) => {
      // Messages sent into this chat while another turn held it wait outside the session; they go in first, and again when this turn ends.
      drainOutboundRecords(getAgentRoot(), friendId, "bluebubbles", event.chat.sessionKey, sessionTurnLease)
      try {
      try {
        findObsoleteBlueBubblesThreadSessions(sessPath)
      } catch (error) {
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_thread_lane_cleanup_error",
          message: "failed to inspect obsolete bluebubbles thread-lane sessions",
          meta: {
            sessionPath: sessPath,
            reason: error instanceof Error ? error.message : String(error),
          },
        })
      }

      // Pre-load session inside the canonical turn lock so same-chat
      // deliveries cannot race on stale trunk state.
      const existing = resolvedDeps.loadSession(sessPath)
      // A newer message in this chat took it before this one's turn, so this one only goes into the session. Matching it
      // by contained text would take it for a newer message that contains it ("call" in "call me"); it is matched exactly.
      const superseded = !isLatestTurnCurrent(options.latestTurnCapability)
      const replay = options.semanticRecovery === true || source !== "webhook"
      const replaying = replay && !superseded
      const sessionMessages: OpenAI.ChatCompletionMessageParam[] =
        existing?.messages && existing.messages.length > 0
          ? structuredClone(replaying ? withoutUnansweredTail(event, existing.messages) : existing.messages)
          : [{ role: "system", content: flattenSystemPrompt(await resolvedDeps.buildSystem("bluebubbles", {}, context)) }]

      // Record EARLY for audit and crash recovery. This is capture truth, not
      // a claim that the agent turn completed successfully.
      // Only a replay can find its own earlier copy; a first arrival never has one.
      const alreadySaved = replay && (superseded
        ? sessionHoldsCapture(options.currentIngressEvidence.captureKeyHash, existing?.events)
        : sessionAlreadyAnsweredMessage(event, existing?.messages ?? sessionMessages))
      const inboundSource: BlueBubblesInboundSource = alreadySaved ? "recovery-bootstrap" : source
      recordBlueBubblesInbound(agentName, event, inboundSource)

      if (inboundSource === "recovery-bootstrap") {
        emitNervesEvent({
          component: "senses",
          event: "senses.bluebubbles_recovery_skip",
          message: "skipped bluebubbles recovery because the session already contains the message text",
          meta: {
            messageGuid: event.messageGuid,
            sessionKey: event.chat.sessionKey,
            source,
          },
        })
        recordProcessedBlueBubblesMessage(agentName, event, inboundSource, "session-bootstrap")
        return { handled: true, notifiedAgent: false, kind: event.kind, reason: "already_processed" }
      }

      // The inbound event is canonical truth as soon as its canonical lane is
      // reserved. Persist it before any supersedable orientation/provider work.
      const priorMessages = sessionMessages
      const userMessage: OpenAI.ChatCompletionMessageParam = {
        role: "user",
        content: buildInboundContent(event),
      }
      stampIngressRelations(userMessage, { replyToEventId: null, threadRootEventId: null, references: [], inboundMessageId: options.currentIngressEvidence.captureKeyHash })
      resolvedDeps.saveSession(
        sessPath,
        options.overtaken
          ? beforeUnansweredMessages(structuredClone(sessionMessages), structuredClone(userMessage))
          : [...structuredClone(sessionMessages), structuredClone(userMessage)],
        existing?.lastUsage,
        existing?.state,
      )
      const liveTurnId = beginBlueBubblesActiveTurn(agentName, event)
      activeTurnId = liveTurnId
      // Waiting for permission to send is bounded by the turn deadline and shutdown.
      const admissionDeadline = new AbortController()
      const admissionDeadlineTimer = setTimeout(() => {
        admissionDeadline.abort(new Error("delivery_admission_timeout"))
      }, options.timeoutMs ?? BLUEBUBBLES_TURN_TIMEOUT_MS)
      let admitted: boolean
      try {
        admitted = await awaitBlueBubblesDeliveryAdmission(
          agentName,
          liveTurnId,
          event,
          options.latestTurnCapability,
          options.lifecycleSignal
            ? AbortSignal.any([options.lifecycleSignal, admissionDeadline.signal])
            : admissionDeadline.signal,
        )
      } catch (error) {
        if (options.lifecycleSignal?.aborted) throw error
        emitBlueBubblesDeliveryAdmissionTimeout(event, source)
        return { handled: true, notifiedAgent: false, kind: event.kind, reason: "delivery_admission_timeout" }
      } finally {
        clearTimeout(admissionDeadlineTimer)
      }
      if (!admitted || !isLatestTurnCurrent(options.latestTurnCapability)) {
        return { handled: true, notifiedAgent: false, kind: event.kind, reason: "superseded" }
      }
      options.lifecycleSignal?.throwIfAborted()

      const mcpOwner = { agentName, agentRoot: getAgentRoot(agentName) }
      const mcpManager = await getSharedMcpManager(mcpOwner) ?? undefined

      if (event.chat.isGroup) {
        await upsertGroupContextParticipants({
          store,
          participants: event.chat.participantHandles.map((externalId) => ({
            provider: "imessage-handle" as const,
            externalId,
          })),
          groupExternalId: resolveGroupExternalId(event),
        })
      }

      // Fetch the text of the message being replied to (if this is a threaded reply)
      const threadGuid = event.threadOriginatorGuid?.trim()
      let repliedToText: string | null = null
      let repliedToAuthor: ReplyingToAuthor | undefined
      if (threadGuid) {
        if (client.getRepliedMessage) {
          const replied = await client.getRepliedMessage(threadGuid).catch(() => null)
          repliedToText = replied?.text ?? null
          repliedToAuthor = replied ? repliedMessageAuthor(replied, options.orientationEvidence.actor.externalId) : undefined
        } else {
          repliedToText = await client.getMessageText(threadGuid).catch(() => null)
        }
        emitNervesEvent({
          component: "senses",
          event: "senses.bluebubbles_reply_context",
          message: repliedToText ? "fetched replied-to message text" : "could not fetch replied-to message text",
          meta: { threadGuid, hasText: !!repliedToText },
        })
      }
      // Shutdown can land during MCP/group/reply-context awaits above. Recheck
      // before the remaining synchronous setup installs its lifecycle listener.
      options.lifecycleSignal?.throwIfAborted()

      const orientationFrame = buildOrientationFrame({
        channel: "bluebubbles",
        messages: [...priorMessages, userMessage],
        structuredOutputs: existing?.structuredOutputs ?? [],
        source: buildBlueBubblesOrientationSource(
          event,
          priorMessages,
          options.orientationEvidence,
          options.orientationConversationKind,
          repliedToText,
          repliedToAuthor,
        ),
      })
      if (!isLatestTurnCurrent(options.latestTurnCapability)) {
        return { handled: true, notifiedAgent: false, kind: event.kind, reason: "superseded" }
      }

      const turnStage = createBlueBubblesTurnStage(event.chat.sessionKey)

    let finalTransportInvoked = false
    let finalTransportAccepted = false
    let spokeBeforeFinalTransport = false
    const outboundRuntimeConfig = getBlueBubblesConfig()
    // Aborted on the turn deadline, supersession and shutdown before the final send.
    const controller = new AbortController()
    const callbacks = createBlueBubblesCallbacks(
      client,
      event.chat,
      replyTarget,
      event.chat.isGroup,
      () => {
        spokeBeforeFinalTransport = true
        noteBlueBubblesActiveTurnVisibleActivity(agentName, liveTurnId)
      },
      {
        admitOutbound: async () => (
          !options.lifecycleSignal?.aborted
          && await awaitBlueBubblesDeliveryAdmission(
            agentName,
            liveTurnId,
            event,
            options.latestTurnCapability,
            controller.signal,
          )
          && !options.lifecycleSignal?.aborted
        ),
        isOutboundCurrent: () => (
          !options.lifecycleSignal?.aborted
          && isLatestTurnCurrent(options.latestTurnCapability)
        ),
        isOutboundAdmittedNow: () => (
          !options.lifecycleSignal?.aborted
          && isDeliveryAdmittedNow(options.latestTurnCapability)
        ),
        onFinalTransportInvoked: () => {
          finalTransportInvoked = true
        },
        onFinalTransportAccepted: () => {
          finalTransportAccepted = true
        },
        durableOutbound: {
          agentRoot: getAgentRoot(),
          idempotencyKey: blueBubblesInboundReplyIdempotencyKey(
            options.currentIngressEvidence.captureKeyHash,
          ),
          attachment: {
            serverUrl: outboundRuntimeConfig.serverUrl,
            accountId: outboundRuntimeConfig.accountId,
          },
          speakIdempotencyKeyPrefix: `${blueBubblesInboundReplyIdempotencyKey(
            options.currentIngressEvidence.captureKeyHash,
          )}:turn-${randomUUID()}`,
        },
        noteSend: (spoke) => {
          // Set first, so this process never replays a turn whose send may have gone out. If the write below fails,
          // the send is stopped, and the turn errs toward a recorded outcome over a replay.
          spokeBeforeFinalTransport = true
          blueBubblesTurnAttempts().noteSpoke(options.currentIngressEvidence.captureKeyHash, spoke)
        },
      },
    )
    const lifecycleSignal = options.lifecycleSignal
    let rejectLifecycle!: (reason: unknown) => void
    const lifecyclePromise = new Promise<never>((_resolve, reject) => {
      rejectLifecycle = reject
    })
    let resolveSupersession!: (result: BlueBubblesHandleResult) => void
    const supersessionPromise = new Promise<BlueBubblesHandleResult>((resolve) => {
      resolveSupersession = resolve
    })
    const cancelForSupersession = (): void => {
      callbacks.cancelOutbound("superseded")
      if (!finalTransportInvoked) {
        controller.abort(options.latestTurnCapability.signal.reason)
        resolveSupersession({
          handled: true,
          notifiedAgent: false,
          kind: event.kind,
          reason: "superseded",
        })
      }
    }
    options.latestTurnCapability.signal.addEventListener("abort", cancelForSupersession, { once: true })
    const cancelForShutdown = (): void => {
      callbacks.cancelOutbound("shutdown")
      if (!finalTransportInvoked) {
        const reason = lifecycleSignal!.reason
        controller.abort(reason)
        // A turn the friend already heard from must not replay in the next
        // process; end it with a result so it is recorded instead.
        if (spokeBeforeFinalTransport && resolveTimeout) {
          options.publishSpokenTurnEnded("shutdown")
          resolveTimeout({ handled: true, notifiedAgent: false, kind: event.kind, reason: "shutdown", spokeBeforeEnd: true })
        } else {
          rejectLifecycle(reason)
        }
      }
    }
    lifecycleSignal?.addEventListener("abort", cancelForShutdown, { once: true })
    let timeoutTimer!: ReturnType<typeof setTimeout>
    let timeoutPromise!: Promise<BlueBubblesHandleResult>
    let resolveTimeout: ((result: BlueBubblesHandleResult) => void) | undefined
    let recoveryTimedOut = false
    let activeRunTurn: Promise<BlueBubblesHandleResult> | null = null
    // Held notices ride this turn's reply; they are settled only once the final send was accepted, else released.
    let heldNoticeDelivery: Awaited<ReturnType<typeof handleInboundTurn>>["heldNoticeDelivery"]
    let heldNoticesConfirmed = false

    // BB-specific tool context wrappers
    const summarize = createSummarize("human")

    const bbCapabilities = getChannelCapabilities("bluebubbles")
    const pendingDir = getPendingDir(resolvedDeps.getAgentName(), friendId, "bluebubbles", event.chat.sessionKey)

    // Buffer terminal errors so failover can suppress them.
    // If failover produces a message, the buffered error is skipped.
    // If failover doesn't fire, the buffered error is replayed.
    let bufferedTerminalError: Error | null = null
    /* v8 ignore start -- failover-aware error buffering @preserve */
    const failoverAwareCallbacks: typeof callbacks = {
      ...callbacks,
      onError(error: Error, severity: "transient" | "terminal"): void {
        if (severity === "terminal") {
          bufferedTerminalError = error
          return
        }
        callbacks.onError(error, severity)
      },
    }
    /* v8 ignore stop */

    try {
      // ── Compute trust gate context for group/acquaintance rules ─────
      // These store reads can block on filesystem I/O. Race them against the
      // runtime lifecycle before constructing the shared pipeline so a closed
      // worker cannot begin new durable or outward work after the read settles.
      const trustContext = await Promise.race([
        Promise.all([
          checkGroupHasFamilyMember(store, event),
          event.chat.isGroup
            ? Promise.resolve(false)
            : checkHasExistingGroupWithFamily(store, context.friend),
        ]),
        lifecyclePromise,
        supersessionPromise.then(() => null),
      ])
      if (trustContext === null) {
        return {
          handled: true,
          notifiedAgent: false,
          kind: event.kind,
          reason: "superseded",
        }
      }
      const [groupHasFamilyMember, hasExistingGroupWithFamily] = trustContext
      lifecycleSignal?.throwIfAborted()

      // ── Call shared pipeline ────────────────────────────────────────
      const timeoutMs = options.timeoutMs ?? BLUEBUBBLES_TURN_TIMEOUT_MS
      timeoutPromise = new Promise<BlueBubblesHandleResult>((resolve) => {
        resolveTimeout = resolve
      })
      timeoutTimer = setTimeout(() => {
        const reason = new BlueBubblesRecoveryTurnTimeoutError(timeoutMs)
        recoveryTimedOut = true
        if (!finalTransportInvoked) {
          if (spokeBeforeFinalTransport) options.publishSpokenTurnEnded("turn_timeout")
          resolveTimeout?.({
            handled: true,
            notifiedAgent: false,
            kind: event.kind,
            reason: "turn_timeout",
            spokeBeforeEnd: spokeBeforeFinalTransport,
          })
        }
        callbacks.cancelOutbound("turn_timeout")
        cancelLatestTurn(options.latestTurnCapability, "turn_timeout")
        if (!finalTransportInvoked) controller.abort(reason)
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_turn_timeout",
          message: "bluebubbles turn timed out",
          meta: {
            messageGuid: event.messageGuid,
            sessionKey: event.chat.sessionKey,
            source,
            timeoutMs,
          },
        })
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_timeout_notice_suppressed",
          message: "bluebubbles timeout notice suppressed from iMessage",
          meta: {
            messageGuid: event.messageGuid,
            sessionKey: event.chat.sessionKey,
            source,
            timeoutMs,
          },
        })
      }, timeoutMs)
      /* v8 ignore next -- timer handles expose unref only in some runtimes @preserve */
      if (typeof (timeoutTimer as { unref?: () => void }).unref === "function") {
        (timeoutTimer as { unref: () => void }).unref()
      }

      let preparedBlueBubblesContext: PreparedBlueBubblesContextMessages = {
        messages: [],
        contextPacketIds: [],
      }
      const turnPromise = handleInboundTurn({
        channel: "bluebubbles",
        sessionKey: event.chat.sessionKey,
        capabilities: bbCapabilities,
        messages: [userMessage],
        continuityIngressTexts: getBlueBubblesContinuityIngressTexts(event),
        friendResolver: { resolve: () => Promise.resolve(context) },
        sessionLoader: {
          loadOrCreate: () => Promise.resolve({
            messages: sessionMessages,
            sessionPath: sessPath,
            state: existing?.state,
            events: existing?.events,
            structuredOutputs: existing?.structuredOutputs,
          }),
        },
        pendingDir,
        friendStore: store,
        provider: "imessage-handle",
        externalId: event.sender.externalId,
        isGroupChat: event.chat.isGroup,
        groupHasFamilyMember,
        hasExistingGroupWithFamily,
        enforceTrustGate,
        drainPending,
        drainDeferredReturns: (deferredFriendId) => drainDeferredReturns(resolvedDeps.getAgentName(), deferredFriendId),
        claimHeldNotices: (heldFriendId) => claimHeldNotices(resolvedDeps.getAgentName(), heldFriendId),
        confirmHeldNoticeDelivery: true,
        prepareRunAgentOptions: async ({ messages = [], currentUserMessages = [], runAgentOptions }) => {
          preparedBlueBubblesContext = await buildBlueBubblesContextMessages({
            agentName,
            agentRoot: getAgentRoot(),
            client,
            event,
            knownMessages: messages,
          })
          const currentUserMessage = currentUserMessages.findLast((message) => message.role === "user")
            ?? messages.findLast((message) => message.role === "user")
          if (!currentUserMessage) return undefined
          Object.freeze(currentUserMessage)
          const { verifiedPredecessorMessage } = preparedBlueBubblesContext
          return {
            ...(preparedBlueBubblesContext.contextPacketIds.length > 0 ? {
              contextPacketIds: [
                ...(runAgentOptions.contextPacketIds ?? []),
                ...preparedBlueBubblesContext.contextPacketIds,
              ],
            } : {}),
            ...(preparedBlueBubblesContext.messages.length > 0 ? {
              promptOnlyEvidenceMessages: preparedBlueBubblesContext.messages,
            } : {}),
            requiredPromptEvidence: {
              currentUserMessage,
              ...(verifiedPredecessorMessage ? { verifiedPredecessorMessage } : {}),
            },
          }
        },
        runAgent: async (msgs, cb, channel, sig, opts) => {
          const { codingFeedback: _omittedCodingFeedback, ...safeToolContext } = opts?.toolContext ?? {}
          const requiredCurrent = opts?.requiredPromptEvidence?.currentUserMessage
          const providerMessages = insertEphemeralContextMessages(
            msgs.map((message) => message === requiredCurrent ? message : structuredClone(message)),
            [
              ...preparedBlueBubblesContext.messages,
              ...(preparedBlueBubblesContext.verifiedPredecessorMessage
                ? [preparedBlueBubblesContext.verifiedPredecessorMessage]
                : []),
            ],
            requiredCurrent,
          )
          let generatedMessages: OpenAI.ChatCompletionMessageParam[] = []
          const agentResult = await resolvedDeps.runAgent(providerMessages, cb, channel, sig, {
            ...opts,
            captureGeneratedMessages: (generated) => {
              opts?.captureGeneratedMessages?.(generated)
              generatedMessages = structuredClone(generated)
            },
            toolContext: {
              /* v8 ignore next -- default no-op signin; pipeline provides the real one @preserve */
              signin: async () => undefined,
              ...safeToolContext,
              ...mcpOwner,
              turnOrigin: "sense-ingress",
              summarize,
              chatActions: chatActionsForTurn({
                setReplyTarget: (selection: ReplyTargetSelection) => replyTarget.setSelection(selection),
                react: (emoji: string, messageId: string) => reactInBlueBubbles(client, event.chat, emoji, messageId),
                sendFile: (filePath: string, caption: string) => sendFileInBlueBubbles(client, event.chat, filePath, caption, getAgentRoot),
              }, event.messageGuid),
            },
          })
          if (generatedMessages.length > 0) {
            msgs.push(...generatedMessages)
          }
          return agentResult
        },
        postTurn: (turnMessages, sessionPathArg, usage, hooks, state) => {
          const prepared = resolvedDeps.postTurnTrim(turnMessages, usage, hooks)
          turnStage.postTurn = {
            sessionPath: sessionPathArg,
            prepared,
            usage,
            state,
          }
        },
        accumulateFriendTokens: async (tokenStore, tokenFriendId, usage) => {
          turnStage.tokens = {
            store: tokenStore,
            friendId: tokenFriendId,
            usage,
          }
        },
        signal: controller.signal,
        // The deadline, supersession and shutdown handlers record this
        // turn's outcome, so a turn they cancel need not wait its turn.
        stopQueueWaitOnAbort: true,
        runAgentOptions: {
          mcpManager,
          orientationFrame,
          toolContext: {
            signin: async () => undefined,
            ...mcpOwner,
            turnOrigin: "sense-ingress",
            currentIngressEvidence: options.currentIngressEvidence,
          },
          ...(options.isReactionSignal ? { isReactionSignal: true } : {}),
        },
        callbacks: failoverAwareCallbacks,
        sessionTurnLease,
        failoverState: turnStage.failoverState,
      })
      /* v8 ignore start -- detached late-rejection telemetry is asserted in timeout tests, but V8 does not reliably attribute Promise.catch callbacks @preserve */
      void turnPromise
        .catch((error) => {
          if (!recoveryTimedOut) return
          emitNervesEvent({
            level: "warn",
            component: "senses",
            event: "senses.bluebubbles_recovery_error",
            message: "bluebubbles recovery turn rejected after timeout",
            meta: {
              messageGuid: event.messageGuid,
              sessionKey: event.chat.sessionKey,
              source,
              reason: error instanceof Error ? error.message : String(error),
            },
          })
        })
      /* v8 ignore stop */
      const runTurn = (async (): Promise<BlueBubblesHandleResult> => {
        const result = await turnPromise
        heldNoticeDelivery = result.heldNoticeDelivery
        if (recoveryTimedOut && !finalTransportInvoked) {
          emitNervesEvent({
            level: "warn",
            component: "senses",
            event: "senses.bluebubbles_timed_out_turn_suppressed",
            message: "suppressed late bluebubbles turn result after timeout",
            meta: {
              messageGuid: event.messageGuid,
              sessionKey: event.chat.sessionKey,
              source,
              reason: "turn completed after its final-transport boundary closed",
            },
          })
          return {
            handled: true,
            notifiedAgent: false,
            kind: event.kind,
            reason: "turn_timeout",
          }
        }

        /* v8 ignore start -- failover display + error replay @preserve */
        if (result.failoverMessage) {
          callbacks.onClearText?.()
          callbacks.onTextChunk(result.failoverMessage)
          bufferedTerminalError = null
        } else if (bufferedTerminalError) {
          callbacks.onError(bufferedTerminalError, "terminal")
          bufferedTerminalError = null
        }
        /* v8 ignore stop */

        // ── Handle gate result ────────────────────────────────────────

        let processedOutcome: "turn-complete" | "trust-gated" = "turn-complete"
        if (!result.gateResult.allowed) {
          callbacks.onClearText?.()
          if ("autoReply" in result.gateResult && result.gateResult.autoReply) {
            callbacks.onTextChunk(result.gateResult.autoReply)
          }
          processedOutcome = "trust-gated"
        }

        let delivery: BlueBubblesFinalTransportResult
        try {
          delivery = await callbacks.flush({ signal: controller.signal })
        } catch (error) {
          // Aborted before the transport ran: the deadline, supersession or
          // shutdown handler already decided this turn's result.
          if (controller.signal.aborted && !finalTransportInvoked) throw error
          if (error instanceof BlueBubblesSendError && error.errorCode === "letter_guard") {
            // The reply named a letter code in the person's letters chat. Nothing left, and a retry would be refused
            // the same way, so the turn ends here and the agent hears why, to say it again by the letter's subject.
            tellAgentReplyRefused(resolvedDeps.getAgentName(), getAgentRoot(), event.messageGuid, error.message)
            return { handled: true, notifiedAgent: false, kind: event.kind, reason: "letter_guard" }
          }
          emitNervesEvent({
            level: "warn",
            component: "senses",
            event: "senses.bluebubbles_final_transport_failed",
            message: "bluebubbles final transport failed after invocation",
            meta: {
              messageGuid: event.messageGuid,
              sessionKey: event.chat.sessionKey,
              reason: error instanceof Error ? error.message : String(error),
            },
          })
          if (spokeBeforeFinalTransport) {
            // The friend already saw part of this turn; a retry would repeat it.
            const failed = readBlueBubblesOutboundRecordByIdempotencyKey(
              getAgentRoot(),
              blueBubblesInboundReplyIdempotencyKey(options.currentIngressEvidence.captureKeyHash),
            )
            if (failed) {
              markBlueBubblesOutboundPendingManualVerification({
                agentRoot: getAgentRoot(),
                recordId: failed.recordId,
                decidedAt: new Date().toISOString(),
                reason: "part of the turn reached someone before the final send failed",
              })
            }
          }
          return {
            handled: true,
            notifiedAgent: false,
            kind: event.kind,
            reason: "delivery_failed",
          }
        }

        if (delivery.status !== "accepted" || !finalTransportAccepted) {
          return {
            handled: true,
            notifiedAgent: false,
            kind: event.kind,
            reason: !isLatestTurnCurrent(options.latestTurnCapability)
              ? "superseded"
              : "no_visible_reply",
          }
        }

        const finalReply = result.messages?.findLast((message) => message.role === "assistant")
        const replyText = typeof finalReply?.content === "string" ? finalReply.content.trim() : ""
        if (heldNoticeDelivery && replyText.length > 0 && heldNoticeDelivery.includedIn(replyText)) {
          heldNoticeDelivery.confirm()
          heldNoticesConfirmed = true
        }

        // Acceptance is the visibility boundary. Publish the terminal dedupe
        // receipt first, then project the private generated tail while this
        // chat's canonical lock remains held. Even if receipt publication
        // fails, make the best possible canonical projection before surfacing
        // the retained-claim failure. Ancillary accounting follows both.
        let receiptFailed = false
        let receiptFailure: unknown
        try {
          options.publishAcceptedReceipt()
        } catch (error) {
          receiptFailed = true
          receiptFailure = error
        }
        persistAcceptedBlueBubblesProjection({
          stage: turnStage,
          deps: resolvedDeps,
          event,
        })
        if (receiptFailed) throw receiptFailure
        promoteAcceptedBlueBubblesAncillaryState({
          stage: turnStage,
          deps: resolvedDeps,
          agentName,
          event,
          source,
          processedOutcome,
        })

        emitNervesEvent({
          component: "senses",
          event: "senses.bluebubbles_turn_end",
          message: "bluebubbles event handled",
          meta: {
            messageGuid: event.messageGuid,
            kind: event.kind,
            sessionKey: event.chat.sessionKey,
          },
        })

        return {
          handled: true,
          notifiedAgent: true,
          kind: event.kind,
        }
      })()
      activeRunTurn = runTurn
      /* v8 ignore start -- detached post-timeout suppression telemetry @preserve */
      void runTurn.catch((error) => {
        if (!recoveryTimedOut) return
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_timed_out_turn_suppressed",
          message: "suppressed late bluebubbles turn result after timeout",
          meta: {
            messageGuid: event.messageGuid,
            sessionKey: event.chat.sessionKey,
            source,
            reason: error instanceof Error ? error.message : String(error),
          },
        })
      })
      /* v8 ignore stop */
      return await Promise.race([runTurn, timeoutPromise, supersessionPromise, lifecyclePromise])
    } finally {
      // A timed-out/superseded provider may ignore abort briefly. Never release
      // the cross-process session lease until that work has actually quiesced.
      if (activeRunTurn) await activeRunTurn.catch(() => undefined)
      if (!heldNoticesConfirmed) heldNoticeDelivery?.release()
      // If a terminal error was buffered and never replayed (e.g., handleInboundTurn threw),
      // replay it now so the user still sees the error.
      /* v8 ignore start -- error replay on throw: tested via BB error test @preserve */
      if (bufferedTerminalError) {
        callbacks.onError(bufferedTerminalError, "terminal")
        bufferedTerminalError = null
      }
      /* v8 ignore stop */
      clearTimeout(timeoutTimer)
      options.latestTurnCapability.signal.removeEventListener("abort", cancelForSupersession)
      lifecycleSignal?.removeEventListener("abort", cancelForShutdown)
      finishBlueBubblesActiveTurn(agentName, liveTurnId)
      activeTurnId = null
      await callbacks.finish({ timeoutMs: BLUEBUBBLES_CALLBACK_CLEANUP_TIMEOUT_MS })
    }
      } finally {
        drainOutboundRecords(getAgentRoot(), friendId, "bluebubbles", event.chat.sessionKey, sessionTurnLease)
      }
    })
    })
  } finally {
    if (activeTurnId) finishBlueBubblesActiveTurn(agentName, activeTurnId)
  }
}

interface CapturedBlueBubblesSemanticEvent {
  status: "captured"
  capture: BlueBubblesSemanticCaptureV1
  normalized: BlueBubblesDirectionObservedEvent
  writeResult: BlueBubblesSemanticCaptureWriteResult
}

interface AuditOnlyBlueBubblesSemanticEvent {
  status: "audit_only"
  normalized: BlueBubblesNormalizedEvent
}

type BlueBubblesSemanticCaptureResult =
  | CapturedBlueBubblesSemanticEvent
  | AuditOnlyBlueBubblesSemanticEvent

function recordBlueBubblesAuditSidecar(
  agentName: string,
  event: BlueBubblesNormalizedEvent,
  source: BlueBubblesInboundSource,
  resolvedDeps: RuntimeDeps,
): void {
  if (event.kind === "message") {
    if (event.fromMe !== true) recordBlueBubblesInbound(agentName, event, source)
    return
  }
  try {
    resolvedDeps.recordMutation(agentName, event)
  } catch (error) {
    emitNervesEvent({
      level: "error",
      component: "senses",
      event: "senses.bluebubbles_mutation_log_error",
      message: "failed recording bluebubbles mutation sidecar",
      meta: {
        messageGuid: event.messageGuid,
        mutationType: event.mutationType,
        reason: error instanceof Error ? error.message : String(error),
      },
    })
  }
}

async function captureBlueBubblesSemanticEvent(
  normalized: BlueBubblesNormalizedEvent,
  resolvedDeps: RuntimeDeps,
  source: BlueBubblesInboundSource,
  observationReservation: BlueBubblesObservationReservation,
): Promise<BlueBubblesSemanticCaptureResult> {
  const agentName = resolvedDeps.getAgentName()
  const capturedAt = new Date().toISOString()
  if (!hasObservedBlueBubblesDirection(normalized)) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_direction_unobserved",
      message: "kept bluebubbles event audit-only because message direction was unobserved",
      meta: {
        messageGuid: normalized.messageGuid,
        kind: normalized.kind,
        source,
      },
    })
    recordBlueBubblesAuditSidecar(agentName, normalized, source, resolvedDeps)
    return { status: "audit_only", normalized }
  }
  const observed = normalized
  const cutover = initializeBlueBubblesSemanticCutover(agentName)

  let coordinateGeneration: number | undefined
  if (
    observed.kind === "mutation"
    && observed.mutationType === "reaction"
    && observed.reaction
    && !observed.revision
    && !Number.isFinite(observed.effectiveTimestamp)
    && observed.sender.observed === true
  ) {
    const identity = buildBlueBubblesSemanticIdentity({
      providerNamespace: cutover.providerNamespace,
      kind: "reaction",
      eventGuid: observed.messageGuid,
      targetGuid: observed.targetMessageGuid,
      actorExternalId: observed.sender.externalId,
      canonicalValue: observed.reaction.canonicalValue,
      canonicalAction: observed.reaction.action,
      coordinateGeneration: 0,
    })
    if (identity?.coordinateKey && identity.coordinateHash) {
      const coordinate = await allocateBlueBubblesReactionCoordinate(agentName, {
        coordinateKey: identity.coordinateKey,
        coordinateHash: identity.coordinateHash,
        canonicalAction: observed.reaction.action,
      })
      coordinateGeneration = coordinate.generation
    }
  }

  const capture = buildBlueBubblesSemanticCapture({
    cutover,
    capturedAt,
    observationEpoch: observationReservation.observationEpoch,
    observationOrdinal: observationReservation.ordinal,
    event: observed,
    targetAuthorship: null,
    coordinateGeneration,
  })
  if (!capture) {
    classifyBlueBubblesRecoveryRecord(observed, cutover)
    recordBlueBubblesAuditSidecar(agentName, observed, source, resolvedDeps)
    return { status: "audit_only", normalized: observed }
  }

  const writeResult = writeBlueBubblesSemanticCapture(agentName, capture)
  if (writeResult === "semantic_identity_collision") {
    throw new Error("semantic_capture_failed")
  }
  recordBlueBubblesAuditSidecar(agentName, observed, source, resolvedDeps)
  return {
    status: "captured",
    capture,
    normalized: observed,
    writeResult,
  }
}

function semanticCaptureChat(
  capture: BlueBubblesSemanticCaptureV1,
): BlueBubblesChatRef | null {
  const event = capture.event
  const sessionKey = event.sessionKey?.trim()
  const chatGuid = event.chatGuid?.trim() || undefined
  const chatIdentifier = event.chatIdentifier?.trim() || undefined
  if (!sessionKey) return null
  const fallbackSendTarget = sessionKey.startsWith("chat:")
    ? { kind: "chat_guid" as const, value: sessionKey.slice("chat:".length).trim() }
    : sessionKey.startsWith("chat_identifier:")
      ? { kind: "chat_identifier" as const, value: sessionKey.slice("chat_identifier:".length).trim() }
      : null
  const sendTarget = chatGuid
    ? { kind: "chat_guid" as const, value: chatGuid }
    : chatIdentifier
      ? { kind: "chat_identifier" as const, value: chatIdentifier }
      : fallbackSendTarget
  if (!sendTarget?.value) return null
  return {
    chatGuid,
    chatIdentifier,
    isGroup: Boolean(chatGuid?.includes(";+;") || event.participants.length > 1),
    sessionKey,
    sendTarget,
    participantHandles: event.participants.map((participant) => participant.externalId),
  }
}

function semanticCaptureRequiresRoutingRepair(capture: BlueBubblesSemanticCaptureV1): boolean {
  return !capture.event.chatGuid?.trim() && !capture.event.chatIdentifier?.trim()
}

function hasResolvedBlueBubblesRouting(event: BlueBubblesNormalizedEvent): boolean {
  return Boolean(event.chat.chatGuid?.trim() || event.chat.chatIdentifier?.trim())
}

function reserveBlueBubblesObservation(
  event: BlueBubblesNormalizedEvent,
  options: { live?: boolean } = {},
): BlueBubblesObservationReservation {
  return reserveObservation({
    chatGuid: event.chat.chatGuid,
    chatIdentifier: event.chat.chatIdentifier,
  }, options)
}

function groupBlueBubblesObservationsByLane<T extends {
  observationReservation: BlueBubblesObservationReservation
}>(candidates: readonly T[]): T[][] {
  let groups: Array<{ keys: Set<string>; candidates: T[] }> = []
  for (const candidate of candidates) {
    const keys = new Set(observationSchedulingKeys(candidate.observationReservation))
    const destination = { keys: new Set(keys), candidates: [candidate] }
    const independentGroups: typeof groups = []
    for (const group of groups) {
      const intersects = (
        keys.has("unresolved:*")
        || group.keys.has("unresolved:*")
        || [...keys].some((key) => group.keys.has(key))
      )
      if (!intersects) {
        independentGroups.push(group)
        continue
      }
      destination.candidates.push(...group.candidates)
      for (const key of group.keys) destination.keys.add(key)
    }
    groups = [...independentGroups, destination]
  }
  return groups.map((group) => group.candidates.sort((left, right) => (
    right.observationReservation.ordinal - left.observationReservation.ordinal
  )))
}

function canonicalizeBlueBubblesEvent(
  event: BlueBubblesDirectionObservedMessage,
  capability: BlueBubblesLatestTurnCapability,
): CanonicalBlueBubblesDirectionObservedMessage {
  const canonical = capability.canonicalChat
  const { chatIdentifier: _observedIdentifier, ...observedChat } = event.chat
  return {
    ...event,
    chat: {
      ...observedChat,
      chatGuid: canonical.chatGuid,
      ...(canonical.chatIdentifier ? { chatIdentifier: canonical.chatIdentifier } : {}),
      sessionKey: canonical.sessionKey,
      sendTarget: { kind: "chat_guid", value: canonical.chatGuid },
    },
  }
}

function isCaptureOnlyBlueBubblesMutation(
  capture: BlueBubblesSemanticCaptureV1,
): boolean {
  return capture.event.kind === "unsend"
}

/** A reaction or an edit is speech to the agent: it arrives as a message carrying the shared rendering, aimed at the message it changes. */
/**
 * A tapback names only the guid it points at. Ask the BlueBubbles server for that message (the agent's own sent
 * history and the person's), through the reaction resolver every sense shares, so the agent reads what was reacted to.
 */
export async function nameBlueBubblesReactionTarget(
  event: Extract<BlueBubblesDirectionObservedEvent, { kind: "mutation" }>,
  client: Pick<BlueBubblesClient, "getMessageText" | "getRepliedMessage">,
): Promise<Extract<BlueBubblesDirectionObservedEvent, { kind: "mutation" }>> {
  if (event.mutationType !== "reaction" || !event.reaction || !event.targetMessageGuid) return event
  const interaction = blueBubblesReactionInteraction(event.reaction, { guid: event.targetMessageGuid })
  const named = await resolveChatInteractionTarget(interaction, async (guid) => {
    if (client.getRepliedMessage) {
      const replied = await client.getRepliedMessage(guid)
      return replied ? { text: replied.text, fromAgent: replied.fromMe } : null
    }
    const text = await client.getMessageText(guid)
    return text ? { text } : null
  }, event.targetMessageGuid)
  return named === interaction ? event : { ...event, textForAgent: renderChatInteraction(named) }
}

function blueBubblesInteractionAsMessage(event: Extract<BlueBubblesDirectionObservedEvent, { kind: "mutation" }>): BlueBubblesDirectionObservedMessage {
  return {
    kind: "message",
    eventType: event.eventType,
    messageGuid: event.messageGuid,
    timestamp: event.timestamp,
    fromMe: event.fromMe,
    sender: event.sender,
    chat: event.chat,
    text: event.textForAgent,
    textForAgent: event.textForAgent,
    attachments: [],
    hasPayloadData: false,
    requiresRepair: false,
    ...(event.targetMessageGuid ? { replyToGuid: event.targetMessageGuid } : {}),
  }
}

function isAuditOnlySemanticCapture(capture: BlueBubblesSemanticCaptureV1): boolean {
  return capture.event.kind === "read" || capture.event.kind === "delivery"
}

function semanticCaptureToNormalizedEvent(
  capture: BlueBubblesSemanticCaptureV1,
): BlueBubblesDirectionObservedEvent | null {
  const event = capture.event
  const messageGuid = event.eventGuid?.trim()
  const chat = semanticCaptureChat(capture)
  if (!messageGuid || !chat) return null
  const sender = {
    provider: "imessage-handle" as const,
    externalId: event.actor.externalId,
    rawId: event.actor.externalId,
    displayName: event.actor.displayName ?? event.actor.externalId,
    observed: true,
  }
  const timestamp = Date.parse(event.effectiveAt ?? capture.capturedAt)
  if (event.kind === "message") {
    const text = event.text ?? ""
    return {
      kind: "message",
      eventType: event.sourceEventType,
      messageGuid,
      timestamp,
      fromMe: event.fromMe,
      sender,
      chat,
      text,
      textForAgent: text,
      attachments: [],
      hasPayloadData: false,
      requiresRepair: true,
    }
  }

  const shouldNotifyAgent = event.kind === "reaction" || event.kind === "edit" || event.kind === "unsend"
  const targetMessageGuid = event.targetGuid ?? undefined
  const reaction = event.kind === "reaction" && event.canonicalAction && event.canonicalValue
    ? {
        ...describeBlueBubblesReaction(
          event.rawTransportValue ?? event.canonicalValue,
          event.rawTransportValue ?? event.canonicalValue,
        ),
        canonicalValue: event.canonicalValue,
        action: event.canonicalAction,
      }
    : undefined
  const textForAgent = reaction
    ? renderBlueBubblesReactionText(reaction, { guid: targetMessageGuid })
    : event.kind === "edit"
      ? renderBlueBubblesEditText(event.text)
      : event.kind === "unsend"
        ? "unsent a message"
        : event.kind === "read"
          ? "message marked as read"
          : "message marked as delivered"
  return {
    kind: "mutation",
    eventType: event.sourceEventType,
    mutationType: event.kind,
    messageGuid,
    targetMessageGuid,
    timestamp,
    fromMe: event.fromMe,
    sender,
    chat,
    shouldNotifyAgent,
    textForAgent,
    requiresRepair: true,
    ...(reaction ? { reaction } : {}),
    ...(event.kind === "edit" && event.text !== null ? { editedText: event.text } : {}),
    ...(event.revision ? { revision: event.revision } : {}),
    ...(event.effectiveAt ? { effectiveTimestamp: Date.parse(event.effectiveAt) } : {}),
    ...(event.kind === "unsend" && event.effectiveAt
      ? { retractionTimestamp: Date.parse(event.effectiveAt) }
      : {}),
  }
}

export function seedBlueBubblesStartupSemanticObservations(
  deps: Partial<RuntimeDeps> = {},
): number {
  const resolvedDeps = { ...defaultDeps, ...deps }
  const agentName = resolvedDeps.getAgentName()
  const cutover = initializeBlueBubblesSemanticCutover(agentName)
  let seeded = 0

  for (const capture of listPendingBlueBubblesSemanticCaptures(agentName)
    .sort(compareBlueBubblesSemanticCaptureOrder)) {
    const disposition = classifyBlueBubblesRecoveryRecord(capture, cutover)
    if (disposition.disposition === "audit_only") continue
    const normalized = semanticCaptureToNormalizedEvent(capture)
    if (!normalized) continue

    const generation = adoptBlueBubblesSemanticObservation(
      capture.keyHash,
      reserveBlueBubblesObservation(normalized),
      false,
    )
    // Startup seeding runs synchronously before listen. Retain each fence so
    // persisted pre-restart observations remain causally older than any live
    // webhook accepted by this process and can reuse the same generation when
    // the delayed recovery pass begins.
    suspendBlueBubblesSemanticObservation(generation)
    seeded += 1
  }
  return seeded
}

interface BlueBubblesSemanticHandledDisposition {
  outcome: BlueBubblesSemanticHandledOutcome
  detailCode: string | null
}

/** Only an unsend is kept without a turn: it takes words back and adds none for the agent to answer. */
function captureOnlyHandledDisposition(): BlueBubblesSemanticHandledDisposition {
  return { outcome: "unsend_capture_only", detailCode: null }
}

function auditOnlyHandledOutcome(
  kind: "read" | "delivery",
): BlueBubblesSemanticHandledOutcome {
  return kind === "read" ? "read_audit_only" : "delivery_audit_only"
}

function writeCapturedBlueBubblesHandled(
  agentName: string,
  capture: BlueBubblesSemanticCaptureV1,
  outcome: BlueBubblesSemanticHandledOutcome,
  detailCode: string | null = null,
): void {
  const handledResult = writeBlueBubblesSemanticHandled(agentName, {
    schemaVersion: 1,
    canonicalKey: capture.canonicalKey,
    keyHash: capture.keyHash,
    handledAt: new Date().toISOString(),
    outcome,
    detailCode,
  })
  if (handledResult === "semantic_handled_collision") {
    throw new Error("semantic_handled_collision")
  }
}

function blueBubblesInboundReplyIdempotencyKey(captureKeyHash: string): string {
  return `bluebubbles-inbound-reply:${captureKeyHash}`
}

async function blueBubblesFailedReplyIsVisible(
  deps: RuntimeDeps,
  chat: BlueBubblesChatRef,
  record: BlueBubblesOutboundRecord,
): Promise<boolean> {
  const since = Date.parse(record.createdAt)
  const recent = await deps.createClient().listRecentMessages?.({
    chatGuid: chat.chatGuid,
    limit: 25,
  }) ?? []
  return recent.some((message) => (
    message.kind === "message"
    && message.fromMe
    && message.timestamp >= since
    && message.chat.chatGuid === chat.chatGuid
    && blueBubblesOutboundTextMatches(record, message.text)
  ))
}

function blueBubblesRecoveredOutboundOutcome(
  record: BlueBubblesOutboundRecord,
): BlueBubblesSemanticHandledOutcome {
  return BLUEBUBBLES_VISIBLE_OUTBOUND_STATUSES.has(record.status)
    ? "message_completed"
    : "message_observed"
}

async function handleCapturedBlueBubblesSemanticEvent(
  captured: CapturedBlueBubblesSemanticEvent,
  resolvedDeps: RuntimeDeps,
  source: BlueBubblesInboundSource,
  options: BlueBubblesHandleOptions & {
    observationReservation: BlueBubblesObservationReservation
  },
): Promise<BlueBubblesHandleResult> {
  options.lifecycleSignal?.throwIfAborted()
  const agentName = resolvedDeps.getAgentName()
  const identity = {
    canonicalKey: captured.capture.canonicalKey,
    keyHash: captured.capture.keyHash,
  }
  const generation = adoptBlueBubblesSemanticObservation(
    identity.keyHash,
    options.observationReservation,
    true,
  )
  const semanticHandling = await acquireBlueBubblesSemanticHandlingSlot(
    identity.keyHash,
    generation,
  )
  if (semanticHandling.status === "handled_by_owner") {
    return {
      handled: true,
      notifiedAgent: false,
      kind: captured.normalized.kind,
      reason: "already_processed",
    }
  }
  const reservation = semanticHandling.reservation
  let claim: Awaited<ReturnType<typeof acquireBlueBubblesSemanticClaim>>
  try {
    options.lifecycleSignal?.throwIfAborted()
    claim = await acquireBlueBubblesSemanticClaim(agentName, identity)
  } catch (error) {
    releaseBlueBubblesSemanticHandlingSlot(identity.keyHash, semanticHandling.slot, "retryable")
    throw error
  }
  if (claim.status === "already_handled") {
    releaseBlueBubblesSemanticHandlingSlot(identity.keyHash, semanticHandling.slot, "terminal")
    return {
      handled: true,
      notifiedAgent: false,
      kind: captured.normalized.kind,
      reason: "already_processed",
    }
  }
  if (claim.status === "timeout") {
    releaseBlueBubblesSemanticHandlingSlot(identity.keyHash, semanticHandling.slot, "retryable")
    return {
      handled: false,
      notifiedAgent: false,
      kind: captured.normalized.kind,
      reason: "semantic_claim_timeout",
    }
  }

  let latestTurnCapability: BlueBubblesLatestTurnCapability | null = null
  let semanticHandlingCompleted = false
  let retainSemanticClaim = false
  let acceptedReceiptPublished = false
  const publishTerminalReceipt = (
    outcome: BlueBubblesSemanticHandledOutcome,
    detailCode: string | null = null,
  ): void => {
    try {
      writeCapturedBlueBubblesHandled(
        agentName,
        captured.capture,
        outcome,
        detailCode,
      )
    } catch (error) {
      // A missing terminal receipt must never reopen this semantic event. Keep
      // the durable claim live so recovery cannot resurrect a canceled turn or
      // duplicate a reply whose transport is already externally visible.
      retainSemanticClaim = true
      semanticHandlingCompleted = true
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.bluebubbles_terminal_receipt_failed",
        message: "bluebubbles event could not publish its terminal semantic receipt",
        meta: {
          messageGuid: captured.normalized.messageGuid,
          keyHash: captured.capture.keyHash,
          outcome,
          reason: error instanceof Error ? error.message : String(error),
        },
      })
      throw error
    }
  }
  const publishAcceptedReceipt = (): void => {
    if (acceptedReceiptPublished) return
    publishTerminalReceipt("message_completed")
    acceptedReceiptPublished = true
  }
  let spokenTurnEndPublished = false
  const publishSpokenTurnEnded = (reason: string): void => {
    if (spokenTurnEndPublished) return
    spokenTurnEndPublished = true
    semanticHandlingCompleted = true
    try {
      publishTerminalReceipt("message_observed", `${reason}_after_visible_speech`)
    /* v8 ignore start -- a failed write already kept the claim live and was logged, which also stops a replay @preserve */
    } catch {
      // Nothing more to do here.
    }
    /* v8 ignore stop */
  }
  try {
    options.lifecycleSignal?.throwIfAborted()
    if (captured.capture.event.fromMe) {
      emitNervesEvent({
        component: "senses",
        event: "senses.bluebubbles_from_me_ignored",
        message: "ignored from-me bluebubbles event",
        meta: {
          messageGuid: captured.normalized.messageGuid,
          kind: captured.normalized.kind,
        },
      })
      if (captured.normalized.chat.isGroup) {
        recordDiscoveredOwnHandle(captured.normalized.sender.externalId)
      }
      // The person read a message this side sent in a one-to-one chat; if it delivered a letter, the daemon records
      // that they've seen it, from the server's copy. Nothing waits on it, and a failure only loses the "seen".
      if (captured.capture.event.kind === "read" && !captured.normalized.chat.isGroup) {
        const messageGuid = captured.normalized.messageGuid
        resolvedDeps.letterSeen(agentName, messageGuid).catch((error: Error) => {
          emitNervesEvent({ level: "warn", component: "senses", event: "senses.bluebubbles_letter_seen_unchecked", message: "couldn't tell the daemon a message was read", meta: { messageGuid, reason: error.message } })
        })
      }
      const result: BlueBubblesHandleResult = {
        handled: true,
        notifiedAgent: false,
        kind: captured.normalized.kind,
        reason: "from_me",
      }
      publishTerminalReceipt("ignored_self")
      semanticHandlingCompleted = true
      return result
    }

    const durableOutbound = readBlueBubblesOutboundRecordByIdempotencyKey(
      getAgentRoot(),
      blueBubblesInboundReplyIdempotencyKey(captured.capture.keyHash),
    )
    const retryFailedReply = durableOutbound?.status === "failed"
      && (durableOutbound.failedAttempts ?? 0) < BLUEBUBBLES_REPLY_DELIVERY_MAX_ATTEMPTS
    const completeVisibleFailedReply = (): BlueBubblesHandleResult => {
      // The send that timed out reached the chat after all; do not reply twice.
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_inbound_reply_recovery_suppressed",
        message: "suppressed bluebubbles reply retry because a reply is already in the chat",
        meta: { messageGuid: captured.normalized.messageGuid, recordId: durableOutbound!.recordId },
      })
      publishTerminalReceipt("message_completed", "reply_visible_after_failed_send")
      semanticHandlingCompleted = true
      return { handled: true, notifiedAgent: false, kind: captured.normalized.kind, reason: "already_processed" }
    }
    if (
      retryFailedReply
      && Date.now() < Date.parse(durableOutbound.failedAt ?? durableOutbound.updatedAt) + BLUEBUBBLES_REPLY_RETRY_DELAY_MS
    ) {
      // A send that timed out may still arrive. Close the message as soon as the
      // reply shows up in the chat; only a retry waits out the delay.
      const visible = await blueBubblesFailedReplyIsVisible(resolvedDeps, captured.normalized.chat, durableOutbound)
        .catch(() => false)
      if (visible) return completeVisibleFailedReply()
      return { handled: true, notifiedAgent: false, kind: captured.normalized.kind, reason: "delivery_failed" }
    }
    if (durableOutbound && !retryFailedReply) {
      const outcome = blueBubblesRecoveredOutboundOutcome(durableOutbound)
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_inbound_reply_recovery_suppressed",
        message: "suppressed bluebubbles inbound reply recovery at its durable send boundary",
        meta: {
          messageGuid: captured.normalized.messageGuid,
          recordId: durableOutbound.recordId,
          outboundStatus: durableOutbound.status,
          outcome,
        },
      })
      publishTerminalReceipt(outcome)
      semanticHandlingCompleted = true
      return {
        handled: true,
        notifiedAgent: false,
        kind: captured.normalized.kind,
        reason: "already_processed",
      }
    }

    let handledOutcome: BlueBubblesSemanticHandledOutcome = "message_observed"
    let result: BlueBubblesHandleResult
    if (isAuditOnlySemanticCapture(captured.capture)) {
      handledOutcome = auditOnlyHandledOutcome(captured.capture.event.kind as "read" | "delivery")
      result = {
        handled: true,
        notifiedAgent: false,
        kind: captured.normalized.kind,
        reason: "mutation_state_only",
      }
    } else {
      const captureOnlyMutation = isCaptureOnlyBlueBubblesMutation(captured.capture)
      // A reaction, edit or unsend carries what the turn needs in the webhook itself; only a routed message is re-fetched.
      const repaired = captured.normalized.kind === "mutation" && captured.normalized.chat.chatGuid?.trim()
        ? captured.normalized
        : await resolvedDeps.createClient().repairEvent(captured.normalized)
      options.lifecycleSignal?.throwIfAborted()
      if (
        semanticCaptureRequiresRoutingRepair(captured.capture)
        && !hasResolvedBlueBubblesRouting(repaired)
      ) {
        throw new Error("semantic_capture_routing_invalid")
      }
      const identityGroundedRepaired: BlueBubblesDirectionObservedEvent = {
        ...repaired,
        fromMe: captured.normalized.fromMe,
        sender: captured.normalized.sender,
      }
      await awaitOlderLatestTurnObservations(reservation, {
        chatGuid: identityGroundedRepaired.chat.chatGuid,
        chatIdentifier: identityGroundedRepaired.chat.chatIdentifier,
      }, options.lifecycleSignal)
      const promotion = promoteLatestTurn(reservation, {
        chatGuid: identityGroundedRepaired.chat.chatGuid,
        chatIdentifier: identityGroundedRepaired.chat.chatIdentifier,
      }, {
        allowSameGenerationRetry: semanticHandling.allowSameGenerationRetry,
      })
      if (promotion.status === "unresolved") {
        if (!captureOnlyMutation) throw new Error("semantic_capture_routing_invalid")
        const disposition = captureOnlyHandledDisposition()
        publishTerminalReceipt(disposition.outcome, disposition.detailCode)
        semanticHandlingCompleted = true
        return { handled: true, notifiedAgent: false, kind: captured.normalized.kind, reason: "mutation_state_only" }
      }
      // A newer message took the chat first (recovery runs newest first, and a parked capture keeps its old place).
      // A stale capability carries this message into its session in order, then leaves as superseded without a turn.
      latestTurnCapability = promotion.capability
      const overtaken = promotion.status === "stale"
      if (captureOnlyMutation) {
        const disposition = captureOnlyHandledDisposition()
        publishTerminalReceipt(disposition.outcome, disposition.detailCode)
        semanticHandlingCompleted = true
        return {
          handled: true,
          notifiedAgent: false,
          kind: captured.normalized.kind,
          reason: "mutation_state_only",
        }
      }
      const interaction = identityGroundedRepaired.kind === "mutation"
        && (identityGroundedRepaired.mutationType === "reaction" || identityGroundedRepaired.mutationType === "edit")
        ? identityGroundedRepaired
        : null
      const turnEvent = interaction
        ? blueBubblesInteractionAsMessage(await nameBlueBubblesReactionTarget(interaction, resolvedDeps.createClient()))
        : identityGroundedRepaired
      if (turnEvent.kind === "mutation") {
        const outcome = auditOnlyHandledOutcome(turnEvent.mutationType as "read" | "delivery")
        publishTerminalReceipt(outcome)
        semanticHandlingCompleted = true
        return {
          handled: true,
          notifiedAgent: false,
          kind: captured.normalized.kind,
          reason: "mutation_state_only",
        }
      }
      const canonicalEvent = canonicalizeBlueBubblesEvent(
        turnEvent,
        latestTurnCapability,
      )

      const capturedOptions: CapturedBlueBubblesHandleOptions = {
        ...options,
        latestTurnCapability,
        ...(overtaken ? { overtaken: true } : {}),
        currentIngressEvidence: Object.freeze({
          schemaVersion: 1,
          provider: "bluebubbles",
          captureKeyHash: captured.capture.keyHash,
        }),
        orientationEvidence: captured.capture.event,
        orientationConversationKind: canonicalEvent.chat.isGroup ? "group" : "one_to_one",
        publishAcceptedReceipt,
        publishSpokenTurnEnded,
        ...(interaction?.mutationType === "reaction" ? { isReactionSignal: true } : {}),
      }
      let failedReplyVisible = false
      if (retryFailedReply) {
        try {
          failedReplyVisible = await blueBubblesFailedReplyIsVisible(resolvedDeps, canonicalEvent.chat, durableOutbound)
        } catch (error) {
          // Without the chat history a retry could reply twice; try again later.
          emitNervesEvent({
            level: "warn",
            component: "senses",
            event: "senses.bluebubbles_reply_retry_deferred",
            message: "deferred a bluebubbles reply retry because recent chat messages could not be read",
            meta: {
              messageGuid: captured.normalized.messageGuid,
              reason: error instanceof Error ? error.message : String(error),
            },
          })
          return { handled: true, notifiedAgent: false, kind: captured.normalized.kind, reason: "delivery_failed" }
        }
      }
      if (failedReplyVisible) return completeVisibleFailedReply()
      // Attempts and sends are on disk, so a process that died mid-turn neither resets the count nor repeats a send.
      const turnAttempts = blueBubblesTurnAttempts()
      const earlier = turnAttempts.get(identity.keyHash)
      if (earlier && earlier.spoke.length > 0) {
        // An earlier process's turn sent part of its reply and never ended. Running it again would send that twice.
        emitNervesEvent({
          level: "error",
          component: "senses",
          event: "senses.bluebubbles_turn_abandoned",
          message: "did not replay a bluebubbles turn that sent part of its reply before its process stopped",
          meta: {
            messageGuid: captured.normalized.messageGuid,
            reason: "replay",
            attempts: earlier.attempts,
            spokeBeforeEnd: true,
            sends: earlier.spoke.map((spoke) => ({ kind: spoke.kind, sentAt: spoke.sentAt, outboundRecordId: spoke.outboundRecordId })),
          },
        })
        publishSpokenTurnEnded("replay")
        return { handled: true, notifiedAgent: false, kind: captured.normalized.kind, reason: "already_processed", spokeBeforeEnd: true }
      }
      if (earlier && earlier.attempts >= BLUEBUBBLES_REPLY_DELIVERY_MAX_ATTEMPTS) {
        // Every attempt so far died with its process or threw: stop, rather than replay it forever.
        emitNervesEvent({
          level: "error",
          component: "senses",
          event: "senses.bluebubbles_turn_abandoned",
          message: "gave up replaying a bluebubbles turn that used up its attempts without ending",
          meta: { messageGuid: captured.normalized.messageGuid, reason: "replay", attempts: earlier.attempts, spokeBeforeEnd: false },
        })
        publishTerminalReceipt("message_observed", "turn_retries_exhausted")
        semanticHandlingCompleted = true
        return { handled: true, notifiedAgent: false, kind: captured.normalized.kind, reason: "turn_timeout" }
      }
      const turnAttempt = turnAttempts.beginAttempt(identity.keyHash)
      try {
        result = await handleBlueBubblesNormalizedEvent(canonicalEvent, resolvedDeps, source, capturedOptions)
      } catch (error) {
        // A clean shutdown is not the turn failing, so it gives its attempt back; only crashes and failures use them up.
        if (options.lifecycleSignal?.aborted) turnAttempts.refundAttempt(identity.keyHash)
        throw error
      }
      // A budget or storm-breaker block defers the message; it was never seen.
      // Leave it pending so a later recovery pass retries it once the block lifts.
      if (result.reason === "autonomy_budget_blocked") {
        turnAttempts.refundAttempt(identity.keyHash)
        return result
      }
      if (result.reason === "turn_timeout" || result.reason === "delivery_admission_timeout" || result.reason === "shutdown") {
        // The turn ended without a reply or a chosen silence. Leave it pending so
        // recovery replays it, unless the friend already saw part of it or it
        // keeps failing; then record a visible failure instead.
        const attempts = turnAttempt
        if (!result.spokeBeforeEnd && attempts < BLUEBUBBLES_REPLY_DELIVERY_MAX_ATTEMPTS) return result
        emitNervesEvent({
          level: "error",
          component: "senses",
          event: "senses.bluebubbles_turn_abandoned",
          message: "gave up replaying a bluebubbles turn that kept ending without a reply",
          meta: {
            messageGuid: captured.normalized.messageGuid,
            reason: result.reason,
            attempts,
            spokeBeforeEnd: result.spokeBeforeEnd === true,
          },
        })
        if (result.spokeBeforeEnd) {
          publishSpokenTurnEnded(result.reason)
        } else {
          publishTerminalReceipt("message_observed", `${result.reason}_retries_exhausted`)
          semanticHandlingCompleted = true
        }
        return result
      }
      if (result.reason === "delivery_failed") {
        // The reply never reached the chat. Leave the message pending so a later
        // recovery pass sends it, until the per-message attempt cap is reached.
        let failed = readBlueBubblesOutboundRecordByIdempotencyKey(
          getAgentRoot(),
          blueBubblesInboundReplyIdempotencyKey(captured.capture.keyHash),
        )
        if (failed?.status === "failed") {
          if (retryFailedReply && failed.failedAttempts === durableOutbound.failedAttempts) {
            // The retry failed before it reached the transport; count it anyway.
            failed = markBlueBubblesOutboundFailed({
              agentRoot: getAgentRoot(),
              recordId: failed.recordId,
              failedAt: new Date().toISOString(),
              reason: "retry failed before the final transport",
            })
          }
          /* v8 ignore next -- a failed record re-read after a send always carries its count @preserve */
          const failedAttempts = failed.failedAttempts ?? 0
          if (failedAttempts < BLUEBUBBLES_REPLY_DELIVERY_MAX_ATTEMPTS) return result
          emitNervesEvent({
            level: "error",
            component: "senses",
            event: "senses.bluebubbles_reply_delivery_abandoned",
            message: "gave up sending a bluebubbles reply after repeated transport failures",
            meta: { messageGuid: captured.normalized.messageGuid, failedAttempts },
          })
          publishTerminalReceipt("message_observed", "reply_delivery_retries_exhausted")
          semanticHandlingCompleted = true
          return result
        }
      }
      handledOutcome = result.notifiedAgent ? "message_completed" : "message_observed"
    }
    if (result.notifiedAgent) {
      publishAcceptedReceipt()
    } else {
      publishTerminalReceipt(handledOutcome)
    }
    semanticHandlingCompleted = true
    return result
  } finally {
    if (latestTurnCapability) finishLatestTurn(latestTurnCapability)
    try {
      if (!retainSemanticClaim) {
        releaseBlueBubblesSemanticClaim(agentName, claim)
      }
    } finally {
      releaseBlueBubblesSemanticHandlingSlot(
        identity.keyHash,
        semanticHandling.slot,
        retainSemanticClaim
          ? "retained"
          : semanticHandlingCompleted ? "terminal" : "retryable",
      )
    }
  }
}

export async function handleBlueBubblesEvent(
  payload: unknown,
  deps: Partial<RuntimeDeps> = {},
): Promise<BlueBubblesHandleResult> {
  const resolvedDeps = { ...defaultDeps, ...deps }
  let normalized: BlueBubblesNormalizedEvent
  try {
    normalized = normalizeBlueBubblesEvent(payload)
  } catch (error) {
    if (error instanceof BlueBubblesIgnoredEventError) {
      emitNervesEvent({
        component: "senses",
        event: "senses.bluebubbles_event_skipped",
        message: "skipped ignorable bluebubbles event",
        meta: {
          eventType: error.eventType,
        },
      })
      return {
        handled: true,
        notifiedAgent: false,
        reason: "ignored",
      }
    }
    throw error
  }

  const scope = new BlueBubblesObservationScope()
  try {
    const observationReservation = scope.own(reserveBlueBubblesObservation(normalized, { live: true }))
    const captured = await captureBlueBubblesSemanticEvent(
      normalized,
      resolvedDeps,
      "webhook",
      observationReservation,
    )
    if (captured.status === "audit_only") {
      return { handled: true, notifiedAgent: false, kind: normalized.kind, reason: "ignored" }
    }
    return await handleCapturedBlueBubblesSemanticEvent(captured, resolvedDeps, "webhook", {
      observationReservation,
    })
  } finally {
    scope.close()
  }
}

export interface BlueBubblesRecoveryResult {
  recovered: number
  skipped: number
  pending: number
  failed: number
}

export interface BlueBubblesCatchUpResult {
  inspected: number
  recovered: number
  skipped: number
  queued?: number
  failed: number
  lastRecoveredMessageGuid?: string
  /** The highest ROWID this pass saw, set only when the whole pass succeeded, so the next one starts after it. */
  arrivalCursor?: number
  /**
   * The sent time of the oldest late arrival this pass could not finish (a turn failed or the scan hit its page limit),
   * carried so the next pass reaches back to it after the cursor has moved on. Unset when there is nothing to carry.
   */
  lateSince?: string
}

function parseTimestampMs(value: string | undefined): number | null {
  if (!value) return null
  const parsed = Date.parse(value)
  return Number.isFinite(parsed) ? parsed : null
}

type BlueBubblesCatchUpMode = "recovery" | "settling" | "healthy" | "first"

function resolveBlueBubblesCatchUpWindow(
  previousState: BlueBubblesRuntimeState,
  nowMs = Date.now(),
): { since: number; mode: BlueBubblesCatchUpMode } {
  if (previousState.upstreamStatus === "error") {
    return { since: nowMs - BLUEBUBBLES_RECOVERY_CATCHUP_LOOKBACK_MS, mode: "recovery" }
  }
  const settleUntil = parseTimestampMs(previousState.recoveryLookbackUntil)
  const settleSince = parseTimestampMs(previousState.recoveryLookbackSince)
  if (settleUntil !== null && settleSince !== null && nowMs < settleUntil) {
    return { since: settleSince, mode: "settling" }
  }
  const since = resolveBlueBubblesCatchUpSince(previousState, nowMs)
  return { since, mode: parseTimestampMs(previousState.catchUpThrough ?? previousState.lastCheckedAt) === null ? "first" : "healthy" }
}

function resolveBlueBubblesCatchUpSince(previousState: BlueBubblesRuntimeState, nowMs = Date.now()): number {
  if (previousState.upstreamStatus === "error") {
    return nowMs - BLUEBUBBLES_RECOVERY_CATCHUP_LOOKBACK_MS
  }

  // A sync abandoned partway through catch-up has moved lastCheckedAt but not the cursor.
  const lastCheckedAt = parseTimestampMs(previousState.catchUpThrough ?? previousState.lastCheckedAt)
  if (lastCheckedAt !== null) {
    return Math.max(0, lastCheckedAt - BLUEBUBBLES_HEALTHY_CATCHUP_OVERLAP_MS)
  }

  return nowMs - BLUEBUBBLES_FIRST_CATCHUP_LOOKBACK_MS
}

function formatBlueBubblesRuntimeDetail(
  pending: ReturnType<typeof blueBubblesPendingRecoverySnapshot>,
  failed: number,
  active: ReturnType<typeof snapshotBlueBubblesActiveTurns>,
): string {
  const queued = pending.pendingRecoveryCount
  if (active.admissionStalledTurnCount > 0) {
    return `iMessage reply stalled; ${active.admissionStalledTurnCount} turn(s) waiting for permission to send for ${Math.round(active.oldestAdmissionWaitAgeMs! / 1000)}s`
  }
  if (active.stalledTurnCount > 0) {
    return `iMessage live turn appears stalled; ${active.stalledTurnCount} active turn(s) older than ${BLUEBUBBLES_LIVE_TURN_STALLED_MS}ms`
  }
  if (active.activeTurnCount > 0) return `upstream reachable; ${active.activeTurnCount} live turn(s) active`
  if (queued > 0) {
    /* v8 ignore next -- every capture this sense writes carries a parseable capturedAt @preserve */
    return `upstream reachable but iMessage is not caught up; ${queued} message(s) without a reply or recorded outcome, oldest ${Math.round((pending.oldestPendingRecoveryAgeMs ?? 0) / 1000)}s`
  }
  if (failed > 0) return `${failed} message(s) unrecoverable this cycle; upstream ok`
  return "upstream reachable"
}

function blueBubblesPendingRecoverySnapshot(agentName: string, nowMs = Date.now()): {
  pendingRecoveryCount: number
  oldestPendingRecoveryAt?: string
  oldestPendingRecoveryAgeMs?: number
} {
  const pendingEntries = listPendingBlueBubblesSemanticCaptures(agentName)
  const pendingRecordedAt = pendingEntries
    .map((entry) => entry.capturedAt)
    .map((value) => ({ value, ms: Date.parse(value) }))
    .filter((entry): entry is { value: string; ms: number } => Number.isFinite(entry.ms))
    .sort((left, right) => left.ms - right.ms)

  const oldest = pendingRecordedAt[0]
  return {
    pendingRecoveryCount: pendingEntries.length,
    oldestPendingRecoveryAt: oldest?.value,
    oldestPendingRecoveryAgeMs: oldest ? Math.max(0, nowMs - oldest.ms) : undefined,
  }
}

/** ok: the probe passed and the state was written. error: an error state was written. aborted: shutdown or abandonment. */
type BlueBubblesRuntimeSyncOutcome = "ok" | "error" | "aborted"

async function syncBlueBubblesRuntime(
  deps: Partial<RuntimeDeps> = {},
  options: {
    catchUpObservationBatch?: BlueBubblesObservationBatch
    lifecycleSignal?: AbortSignal
    onProgress?: () => void
  } = {},
): Promise<BlueBubblesRuntimeSyncOutcome> {
  options.lifecycleSignal?.throwIfAborted()
  const resolvedDeps = { ...defaultDeps, ...deps }
  const agentName = resolvedDeps.getAgentName()
  const checkedAt = new Date().toISOString()
  const previousState = readBlueBubblesRuntimeState(agentName)
  let probeStarted = false
  let probePassed = false

  try {
    // Setup failures land in the catch below too, so they write an error proof like any failed sync.
    // Allocate before the first health-probe await. Any live webhook accepted
    // while that probe is pending must remain causally newer than this pass.
    const catchUpObservationBatch = options.catchUpObservationBatch ?? beginObservationBatch(
      BLUEBUBBLES_CATCHUP_PAGE_SIZE * BLUEBUBBLES_CATCHUP_MAX_PAGES,
    )
    pruneBlueBubblesSemanticObservationGenerations(
      Date.now(),
      new Set(listPendingBlueBubblesSemanticCaptures(agentName).map((capture) => capture.keyHash)),
    )
    const client = resolvedDeps.createClient()
    probeStarted = true
    await client.checkHealth()
    options.lifecycleSignal?.throwIfAborted()
    probePassed = true
    options.onProgress?.()
    // The listener logs at warn, so a healthy pass is silent; a recovery must not be.
    if (previousState.upstreamStatus === "error") {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_upstream_recovered",
        message: "bluebubbles upstream answered again after a failed sync",
        meta: { previousDetail: previousState.detail, previousCheckedAt: previousState.lastCheckedAt },
      })
    }
    // Open the settling window in the same write that marks upstream ok: a recovery pass cut short by a restart
    // must still leave later catch-ups reaching back to the outage.
    const recoveryLookback = previousState.upstreamStatus === "error"
      ? {
          recoveryLookbackSince: new Date(resolveBlueBubblesCatchUpSince(previousState, Date.parse(checkedAt))).toISOString(),
          recoveryLookbackUntil: new Date(Date.parse(checkedAt) + BLUEBUBBLES_RECOVERY_SETTLE_MS).toISOString(),
        }
      : {}
    const pendingBeforeCatchup = blueBubblesPendingRecoverySnapshot(agentName)
    const activeBeforeCatchup = snapshotBlueBubblesActiveTurns(agentName, BLUEBUBBLES_LIVE_TURN_STALLED_MS)
    writeBlueBubblesRuntimeState(agentName, {
      upstreamStatus: "ok",
      detail: "upstream reachable; recovery pass running",
      lastCheckedAt: checkedAt,
      ...recoveryLookback,
      proofMethod: "bluebubbles.checkHealth",
      ...pendingBeforeCatchup,
      ...activeBeforeCatchup,
      lastRecoveredAt: previousState.lastRecoveredAt,
      lastRecoveredMessageGuid: previousState.lastRecoveredMessageGuid,
    })
    const catchUp = await catchUpMissedBlueBubblesMessages(resolvedDeps, previousState, {
      processTurns: false,
      observationBatch: catchUpObservationBatch,
      lifecycleSignal: options.lifecycleSignal,
      onProgress: options.onProgress,
    })
    options.lifecycleSignal?.throwIfAborted()
    const failed = catchUp.failed
    const pendingAfterCatchup = blueBubblesPendingRecoverySnapshot(agentName)
    const activeAfterCatchup = snapshotBlueBubblesActiveTurns(agentName, BLUEBUBBLES_LIVE_TURN_STALLED_MS)
    const queued = pendingAfterCatchup.pendingRecoveryCount
    // upstreamStatus reflects whether BlueBubbles itself and the local bridge
    // can answer webhook traffic. The daemon status layer treats
    // pendingRecoveryCount as unhealthy for user-facing iMessage reachability,
    // while this field stays scoped to upstream transport reachability.
    writeBlueBubblesRuntimeState(agentName, {
      upstreamStatus: "ok",
      detail: formatBlueBubblesRuntimeDetail(pendingAfterCatchup, failed, activeAfterCatchup),
      lastCheckedAt: checkedAt,
      catchUpThrough: checkedAt,
      catchUpRowId: catchUp.arrivalCursor,
      catchUpLateSince: catchUp.lateSince ?? null,
      ...recoveryLookback,
      proofMethod: "bluebubbles.checkHealth",
      ...pendingAfterCatchup,
      ...activeAfterCatchup,
      pendingRecoveryCount: queued,
      failedRecoveryCount: failed,
      lastRecoveredAt: previousState.lastRecoveredAt,
      lastRecoveredMessageGuid: previousState.lastRecoveredMessageGuid,
    })
    return "ok"
  } catch (error) {
    if (options.lifecycleSignal?.aborted) return "aborted"
    const detail = error instanceof Error ? error.message : String(error)
    // A failed probe logs itself, so a streak of them adds only the line that starts it. Anything else logs here.
    if (!probeStarted || probePassed || previousState.upstreamStatus !== "error") {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_runtime_sync_failed",
        message: "bluebubbles runtime sync failed; recorded upstream error",
        meta: { reason: detail, probePassed },
      })
    }
    writeBlueBubblesRuntimeState(agentName, {
      upstreamStatus: "error",
      detail,
      lastCheckedAt: checkedAt,
      proofMethod: "bluebubbles.checkHealth",
      ...blueBubblesPendingRecoverySnapshot(agentName),
      ...snapshotBlueBubblesActiveTurns(agentName, BLUEBUBBLES_LIVE_TURN_STALLED_MS),
      failedRecoveryCount: 0,
    })
    return "error"
  }
}

export interface BlueBubblesQueuedRecoveryResult {
  recovered: number
  skipped: number
  failed: number
  pendingRecoveryCount: number
}

export async function recoverQueuedBlueBubblesMessages(
  deps: Partial<RuntimeDeps> = {},
  options: { lifecycleSignal?: AbortSignal } = {},
): Promise<BlueBubblesQueuedRecoveryResult> {
  options.lifecycleSignal?.throwIfAborted()
  const resolvedDeps = { ...defaultDeps, ...deps }
  const agentName = resolvedDeps.getAgentName()
  const previousState = readBlueBubblesRuntimeState(agentName)
  const initialPending = blueBubblesPendingRecoverySnapshot(agentName).pendingRecoveryCount
  if (initialPending === 0) {
    return { recovered: 0, skipped: 0, failed: 0, pendingRecoveryCount: 0 }
  }
  // Recovery re-reads queued messages from the server, so it only runs against
  // a server confirmed to be under the agent's own host account. Queued work
  // stays queued (not failed) until it is.
  try {
    await resolvedDeps.verifyHostAccount()
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_recovery_host_refused",
      message: "skipped bluebubbles recovery because the server's host account is not confirmed",
      meta: { pendingRecoveryCount: initialPending, reason: error instanceof Error ? error.message : String(error) },
    })
    return { recovered: 0, skipped: 0, failed: 0, pendingRecoveryCount: initialPending }
  }

  const captured = await recoverCapturedBlueBubblesInboundMessages(resolvedDeps, options)
  options.lifecycleSignal?.throwIfAborted()
  const recovery = await recoverMissedBlueBubblesMessages(resolvedDeps)
  options.lifecycleSignal?.throwIfAborted()
  const pendingSnapshot = blueBubblesPendingRecoverySnapshot(agentName)
  const pendingRecoveryCount = pendingSnapshot.pendingRecoveryCount
  const failed = captured.failed + recovery.failed
  const recovered = captured.recovered + recovery.recovered
  const skipped = captured.skipped + recovery.skipped
  const checkedAt = new Date().toISOString()

  try {
    await resolvedDeps.createClient().checkHealth()
    options.lifecycleSignal?.throwIfAborted()
    const activeSnapshot = snapshotBlueBubblesActiveTurns(agentName, BLUEBUBBLES_LIVE_TURN_STALLED_MS)
    writeBlueBubblesRuntimeState(agentName, {
      upstreamStatus: "ok",
      detail: formatBlueBubblesRuntimeDetail(pendingSnapshot, failed, activeSnapshot),
      lastCheckedAt: checkedAt,
      proofMethod: "bluebubbles.checkHealth",
      ...pendingSnapshot,
      ...activeSnapshot,
      failedRecoveryCount: failed,
      lastRecoveredAt: recovered > 0 ? checkedAt : previousState.lastRecoveredAt,
      lastRecoveredMessageGuid: previousState.lastRecoveredMessageGuid,
    })
  } catch (error) {
    if (options.lifecycleSignal?.aborted) throw options.lifecycleSignal.reason
    writeBlueBubblesRuntimeState(agentName, {
      upstreamStatus: "error",
      detail: error instanceof Error ? error.message : String(error),
      lastCheckedAt: checkedAt,
      proofMethod: "bluebubbles.checkHealth",
      ...pendingSnapshot,
      ...snapshotBlueBubblesActiveTurns(agentName, BLUEBUBBLES_LIVE_TURN_STALLED_MS),
      failedRecoveryCount: failed,
      lastRecoveredAt: recovered > 0 ? checkedAt : previousState.lastRecoveredAt,
      lastRecoveredMessageGuid: previousState.lastRecoveredMessageGuid,
    })
  }

  return { recovered, skipped, failed, pendingRecoveryCount }
}

interface BlueBubblesArrivalRead {
  arrivals: BlueBubblesMessageArrival[]
  /** Every ROWID up to here has been read; undefined only when the server has no rows to start a cursor from. */
  cursor?: number
  /** Set when no row sits at or just below the cursor and none above it, as after the Messages database is rebuilt. */
  resetFromRowId?: number
}

function highestArrivalRowId(arrivals: BlueBubblesMessageArrival[]): number | undefined {
  return arrivals.length === 0 ? undefined : arrivals.reduce((highest, arrival) => Math.max(highest, arrival.rowId), -1)
}

/**
 * Reads the rows past the cursor. A short first page is all of them. A longer backlog is read oldest first, in ROWID
 * windows a page wide, so a pass that reaches the page limit has read a contiguous run and the next pass carries on
 * from where it stopped.
 */
async function readBlueBubblesArrivalsSince(
  client: BlueBubblesClient,
  afterRowId: number | undefined,
  options: BlueBubblesCatchUpOptions,
): Promise<BlueBubblesArrivalRead> {
  /* v8 ignore next -- older injected test doubles may omit the arrival query method */
  if (!client.listArrivalsAfter) return { arrivals: [], cursor: afterRowId }
  const list = async (params: { afterRowId?: number; throughRowId?: number }): Promise<BlueBubblesMessageArrival[]> => {
    const rows = await client.listArrivalsAfter!({ ...params, limit: BLUEBUBBLES_ARRIVAL_PAGE_SIZE, offset: 0 })
    options.lifecycleSignal?.throwIfAborted()
    options.onProgress?.()
    return rows
  }
  if (afterRowId === undefined) {
    // With no cursor yet, the newest rows start one, and nothing counts as late.
    return { arrivals: [], cursor: highestArrivalRowId(await list({})) }
  }
  const first = await list({ afterRowId })
  if (first.length === 0) {
    // A quiet pass, unless the rows near the cursor are gone too. The newest page is by sent time, not ROWID, so it is
    // no test of where the cursor stands; it only picks a lower restart point, and a lower cursor only reads rows again.
    const nearCursor = await list({ afterRowId: Math.max(afterRowId - BLUEBUBBLES_ARRIVAL_PAGE_SIZE, 0), throughRowId: afterRowId })
    if (nearCursor.length > 0) return { arrivals: [], cursor: afterRowId }
    const newest = highestArrivalRowId(await list({}))
    if (newest !== undefined) return { arrivals: [], cursor: newest, resetFromRowId: afterRowId }
    return { arrivals: [], cursor: afterRowId }
  }
  if (first.length < BLUEBUBBLES_ARRIVAL_PAGE_SIZE) return { arrivals: first, cursor: highestArrivalRowId(first) }

  const arrivals: BlueBubblesMessageArrival[] = []
  let cursor = afterRowId
  for (let page = 1; page < BLUEBUBBLES_CATCHUP_MAX_PAGES; page++) {
    const windowEnd = cursor + BLUEBUBBLES_ARRIVAL_PAGE_SIZE
    const rows = await list({ afterRowId: cursor, throughRowId: windowEnd })
    arrivals.push(...rows)
    if (rows.length > 0) {
      cursor = highestArrivalRowId(rows)!
      continue
    }
    // An empty window is a run of deleted rows when a later row exists (new rows only ever get higher ROWIDs), or the end.
    if ((await list({ afterRowId: windowEnd })).length === 0) break
    cursor = windowEnd
  }
  return { arrivals, cursor }
}

interface BlueBubblesCatchUpOptions {
  processTurns?: boolean
  observationBatch?: BlueBubblesObservationBatch
  lifecycleSignal?: AbortSignal
  /** Called after each page and each capture, so a slow catch-up that keeps going is not taken for a hung one. */
  onProgress?: () => void
}

export function catchUpMissedBlueBubblesMessages(
  deps: Partial<RuntimeDeps> = {},
  previousState?: BlueBubblesRuntimeState,
  options: BlueBubblesCatchUpOptions = {},
): Promise<BlueBubblesCatchUpResult> {
  return withObservationScope((scope) => catchUpMissedBlueBubblesMessagesInScope(scope, deps, previousState, options))
}

async function catchUpMissedBlueBubblesMessagesInScope(
  scope: BlueBubblesObservationScope,
  deps: Partial<RuntimeDeps>,
  previousState: BlueBubblesRuntimeState | undefined,
  options: BlueBubblesCatchUpOptions,
): Promise<BlueBubblesCatchUpResult> {
  options.lifecycleSignal?.throwIfAborted()
  const resolvedDeps = { ...defaultDeps, ...deps }
  const agentName = resolvedDeps.getAgentName()
  const client = resolvedDeps.createClient()
  const result: BlueBubblesCatchUpResult = { inspected: 0, recovered: 0, skipped: 0, failed: 0 }
  const state = previousState ?? readBlueBubblesRuntimeState(agentName)
  const cutover = initializeBlueBubblesSemanticCutover(agentName)
  const catchUpWindow = resolveBlueBubblesCatchUpWindow(state)
  /* v8 ignore next -- older injected test doubles may omit the catch-up query method */
  if (!client.listRecentMessages) return result
  // The window below is in sent time, but iMessage can deliver a message minutes after it was sent, and BlueBubbles
  // sends no webhook for some of those (2026-11-27: 3 to 8 minutes late, four times in one afternoon). Rows that
  // arrived since the last pass are found by ROWID, and the window reaches back to the oldest one's sent time.
  let catchUpQueryFailed = false
  let reachedPageLimit = false
  const arrivalRead = await readBlueBubblesArrivalsSince(client, state.catchUpRowId, options).catch((error: unknown) => {
    if (options.lifecycleSignal?.aborted) throw options.lifecycleSignal.reason
    catchUpQueryFailed = true
    result.failed++
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_catchup_error",
      message: "bluebubbles upstream arrival query failed",
      meta: { stage: "arrivals", reason: error instanceof Error ? error.message : String(error) },
    })
    return null
  })
  if (arrivalRead?.resetFromRowId !== undefined) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_arrival_cursor_reset",
      message: "every bluebubbles message row sits below the arrival cursor; starting it again from the newest",
      meta: { fromRowId: arrivalRead.resetFromRowId, toRowId: arrivalRead.cursor },
    })
  }
  const nowMs = Date.now()
  const lateArrivalSentAt = (arrivalRead?.arrivals ?? [])
    .filter((arrival) => !arrival.fromMe && arrival.sentAt !== null)
    .reduce((oldest, arrival) => Math.min(oldest, arrival.sentAt!), Number.POSITIVE_INFINITY)
  // A late arrival an earlier pass could not finish is carried in state, since the cursor has already moved past it.
  // It is dropped once older than the day-long lookback, so one message that keeps failing cannot widen every pass.
  const lookbackFloor = nowMs - BLUEBUBBLES_RECOVERY_CATCHUP_LOOKBACK_MS
  const carriedLateSince = parseTimestampMs(state.catchUpLateSince ?? undefined)
  const unfinishedLateSince = Math.min(
    lateArrivalSentAt,
    carriedLateSince !== null && carriedLateSince >= lookbackFloor ? carriedLateSince : Number.POSITIVE_INFINITY,
  )
  const catchUpSince = Math.max(
    Math.min(catchUpWindow.since, Math.max(unfinishedLateSince, lookbackFloor)),
    Date.parse(cutover.effectiveAt),
  )
  if (lateArrivalSentAt < catchUpWindow.since) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_late_arrival_seen",
      message: "a bluebubbles message reached the Messages database long after it was sent",
      meta: {
        sentAt: new Date(lateArrivalSentAt).toISOString(),
        lateByMs: nowMs - lateArrivalSentAt,
        mode: catchUpWindow.mode,
      },
    })
  }
  // Healthy passes run every 30 s and stay at info; outage passes are logged, so a miss leaves evidence.
  const catchUpLogLevel = catchUpWindow.mode === "recovery" || catchUpWindow.mode === "settling" ? "warn" : "info"
  const processTurns = options.processTurns !== false
  let pendingKeyHashes: ReadonlySet<string> | null = null
  const pendingCaptureKeyHashes = (): ReadonlySet<string> => {
    pendingKeyHashes ??= new Set(listPendingBlueBubblesSemanticCaptures(agentName).map((capture) => capture.keyHash))
    return pendingKeyHashes
  }

  emitNervesEvent({
    level: catchUpWindow.mode === "recovery" ? "warn" : "info",
    component: "senses",
    event: "senses.bluebubbles_catchup_start",
    message: "bluebubbles upstream catch-up pass started",
    meta: {
      since: new Date(catchUpSince).toISOString(),
      mode: catchUpWindow.mode,
      pageSize: BLUEBUBBLES_CATCHUP_PAGE_SIZE,
      maxPages: BLUEBUBBLES_CATCHUP_MAX_PAGES,
    },
  })

  type PreparedCatchUpCandidate =
    | { status: "skip"; event: BlueBubblesNormalizedMessage }
    | {
        status: "ready"
        event: BlueBubblesNormalizedMessage
        observationReservation: BlueBubblesObservationReservation
      }
  const preparedCandidates: PreparedCatchUpCandidate[] = []
  const seenMessageGuids = new Set<string>()
  const observationBatch = options.observationBatch ?? beginObservationBatch(
    BLUEBUBBLES_CATCHUP_PAGE_SIZE * BLUEBUBBLES_CATCHUP_MAX_PAGES,
  )
  for (let page = 0; page < BLUEBUBBLES_CATCHUP_MAX_PAGES; page++) {
    let pageEvents: BlueBubblesNormalizedEvent[]
    try {
      pageEvents = await client.listRecentMessages({
        limit: BLUEBUBBLES_CATCHUP_PAGE_SIZE,
        offset: page * BLUEBUBBLES_CATCHUP_PAGE_SIZE,
        beforeTimestamp: observationBatch.beforeTimestamp,
      })
    } catch (error) {
      if (options.lifecycleSignal?.aborted) throw options.lifecycleSignal.reason
      catchUpQueryFailed = true
      result.failed++
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_catchup_error",
        message: "bluebubbles upstream catch-up query failed",
        meta: {
          offset: page * BLUEBUBBLES_CATCHUP_PAGE_SIZE,
          reason: error instanceof Error ? error.message : String(error),
        },
      })
      break
    }
    options.lifecycleSignal?.throwIfAborted()
    options.onProgress?.()

    const pageMessages = pageEvents
      .filter((event): event is BlueBubblesNormalizedMessage => event.kind === "message")
      .sort((left, right) => right.timestamp - left.timestamp)
    for (let pageIndex = 0; pageIndex < pageMessages.length; pageIndex++) {
      const event = pageMessages[pageIndex]
      if (seenMessageGuids.has(event.messageGuid)) continue
      seenMessageGuids.add(event.messageGuid)
      if (
        event.fromMe
        || event.timestamp < catchUpSince
        || (Number.isFinite(event.timestamp) && event.timestamp > observationBatch.beforeTimestamp)
      ) {
        preparedCandidates.push({ status: "skip", event })
        continue
      }
      // The bounded ordinal range and upstream snapshot were fixed before the
      // first query. Each returned page can therefore publish its fences
      // before the next await, while later ingress stays outside this pass.
      preparedCandidates.push({
        status: "ready",
        event,
        observationReservation: scope.own(reserveObservationFromBatch(
          observationBatch,
          page * BLUEBUBBLES_CATCHUP_PAGE_SIZE + pageIndex,
          {
            chatGuid: event.chat.chatGuid,
            chatIdentifier: event.chat.chatIdentifier,
          },
        )),
      })
    }
    if (pageEvents.length < BLUEBUBBLES_CATCHUP_PAGE_SIZE) break

    const oldestMessageTimestamp = pageMessages
      .reduce((oldest, event) => Math.min(oldest, event.timestamp), Number.POSITIVE_INFINITY)
    if (oldestMessageTimestamp <= catchUpSince) break

    if (page === BLUEBUBBLES_CATCHUP_MAX_PAGES - 1) {
      reachedPageLimit = true
      result.failed++
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_catchup_error",
        message: "bluebubbles upstream catch-up reached the bounded page limit",
        meta: {
          inspectedPages: BLUEBUBBLES_CATCHUP_MAX_PAGES,
          reason: "catch-up page limit reached before the outage window cutoff",
        },
      })
    }
  }

  for (const prepared of preparedCandidates) {
    result.inspected++
    if (prepared.status === "skip") {
      result.skipped++
    }
  }
  const readyCandidates = preparedCandidates.filter((prepared): prepared is Extract<
    PreparedCatchUpCandidate,
    { status: "ready" }
  > => prepared.status === "ready")
  let lastRecoveredOrdinal = -1

  await Promise.all(groupBlueBubblesObservationsByLane(readyCandidates).map(async (lane) => {
    for (const prepared of lane) {
      const { event, observationReservation } = prepared

      try {
        options.lifecycleSignal?.throwIfAborted()
        const captured = await captureBlueBubblesSemanticEvent(
          event,
          resolvedDeps,
          "upstream-catchup",
          observationReservation,
        )
        options.onProgress?.()
        if (captured.status === "audit_only") {
          result.skipped++
          continue
        }

        if (!processTurns) {
          if (
            captured.writeResult === "semantic_capture_duplicate"
            && !semanticObservationGenerations.has(captured.capture.keyHash)
            && !pendingCaptureKeyHashes().has(captured.capture.keyHash)
          ) {
            // Already has an outcome. Fencing it again would hold every older
            // reply in this chat behind a message nobody will process.
            result.skipped++
            continue
          }
          const generation = adoptBlueBubblesSemanticObservation(
            captured.capture.keyHash,
            observationReservation,
            false,
          )
          if (captured.writeResult === "semantic_capture_duplicate") {
            if (!activeSemanticHandlingSlots.has(captured.capture.keyHash)) {
              suspendBlueBubblesSemanticObservation(generation)
            }
            result.skipped++
          } else {
            // Runtime sync only captures work for the delayed recovery pass,
            // but its original generation must revoke older work now and be
            // reused by the queued recovery pass after any intervening turn.
            const promotion = promoteLatestTurn(generation.reservation, {
              chatGuid: event.chat.chatGuid,
              chatIdentifier: event.chat.chatIdentifier,
            })
            if (promotion.status === "promoted") finishLatestTurn(promotion.capability)
            suspendBlueBubblesSemanticObservation(generation)
            result.queued = (result.queued ?? 0) + 1
          }
          continue
        }

        const handled = await handleCapturedBlueBubblesSemanticEvent(captured, resolvedDeps, "upstream-catchup", {
          timeoutMs: BLUEBUBBLES_TURN_TIMEOUT_MS,
          autonomyBudgetTrigger: "recovery",
          observationReservation,
          lifecycleSignal: options.lifecycleSignal,
        })
        if (handled.reason === "semantic_claim_timeout") {
          continue
        }
        if (shouldCountBlueBubblesRecoveryResultAsSkipped(handled.reason) || !handled.notifiedAgent) {
          result.skipped++
        } else {
          result.recovered++
          if (observationReservation.ordinal > lastRecoveredOrdinal) {
            lastRecoveredOrdinal = observationReservation.ordinal
            result.lastRecoveredMessageGuid = event.messageGuid
          }
        }
      } catch (error) {
        if (options.lifecycleSignal?.aborted) throw options.lifecycleSignal.reason
        recordBlueBubblesRecoveryFailureForBudget(agentName, event, "upstream-catchup")
        result.failed++
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_catchup_error",
          message: "bluebubbles upstream catch-up message failed",
          meta: {
            messageGuid: event.messageGuid,
            reason: error instanceof Error ? error.message : String(error),
          },
        })
      }
    }
  }))

  // The cursor holds only when a query failed, so those arrivals are read again. Any other failure, such as a failed
  // turn, moves the cursor on but carries the oldest late sent time forward, so the next pass reaches it again. The page
  // limit alone carries nothing: the next pass would stop at the same limit, so it would only fail every pass for a day.
  if (!catchUpQueryFailed) result.arrivalCursor = arrivalRead?.cursor
  const unfinishedFailures = result.failed - (reachedPageLimit ? 1 : 0)
  if (unfinishedFailures > 0 && Number.isFinite(unfinishedLateSince)) result.lateSince = new Date(unfinishedLateSince).toISOString()
  const foundWork = result.recovered > 0 || (result.queued ?? 0) > 0 || result.failed > 0
  if (result.inspected > 0 || foundWork || catchUpWindow.mode === "recovery") {
    emitNervesEvent({
      // Work a healthy pass finds is a message the webhook missed, so it is logged like an outage pass's.
      level: foundWork ? "warn" : catchUpWindow.mode === "recovery" ? catchUpLogLevel : "info",
      component: "senses",
      event: "senses.bluebubbles_catchup_complete",
      message: "bluebubbles upstream catch-up pass completed",
      meta: { ...result, mode: catchUpWindow.mode },
    })
  }

  return result
}

export interface BlueBubblesCapturedRecoveryResult {
  recovered: number
  skipped: number
  failed: number
}

export function recoverCapturedBlueBubblesInboundMessages(
  deps: Partial<RuntimeDeps> = {},
  options: { lifecycleSignal?: AbortSignal } = {},
): Promise<BlueBubblesCapturedRecoveryResult> {
  return withObservationScope((scope) => recoverCapturedBlueBubblesInboundMessagesInScope(scope, deps, options))
}

async function recoverCapturedBlueBubblesInboundMessagesInScope(
  scope: BlueBubblesObservationScope,
  deps: Partial<RuntimeDeps>,
  options: { lifecycleSignal?: AbortSignal },
): Promise<BlueBubblesCapturedRecoveryResult> {
  options.lifecycleSignal?.throwIfAborted()
  const resolvedDeps = { ...defaultDeps, ...deps }
  const agentName = resolvedDeps.getAgentName()
  const cutover = initializeBlueBubblesSemanticCutover(agentName)
  const result: BlueBubblesCapturedRecoveryResult = { recovered: 0, skipped: 0, failed: 0 }
  const seenKeyHashes = new Set<string>()
  const candidates = listPendingBlueBubblesSemanticCaptures(agentName)
    .sort(compareBlueBubblesSemanticCaptureOrder)

  type PreparedCapturedRecoveryCandidate =
    | { status: "skip"; capture: BlueBubblesSemanticCaptureV1 }
    | { status: "invalid"; capture: BlueBubblesSemanticCaptureV1 }
    | {
        status: "ready"
        capture: BlueBubblesSemanticCaptureV1
        normalized: BlueBubblesDirectionObservedEvent
        observationReservation: BlueBubblesObservationReservation
      }
  const preparedCandidates: PreparedCapturedRecoveryCandidate[] = []
  for (const capture of candidates) {
    options.lifecycleSignal?.throwIfAborted()
    if (seenKeyHashes.has(capture.keyHash)) {
      preparedCandidates.push({ status: "skip", capture })
      continue
    }
    seenKeyHashes.add(capture.keyHash)

    const disposition = classifyBlueBubblesRecoveryRecord(capture, cutover)
    if (disposition.disposition === "audit_only" && disposition.reason !== "audit_event") {
      preparedCandidates.push({ status: "skip", capture })
      continue
    }
    const normalized = semanticCaptureToNormalizedEvent(capture)
    if (!normalized) {
      preparedCandidates.push({ status: "invalid", capture })
      continue
    }
    preparedCandidates.push({
      status: "ready",
      capture,
      normalized,
      observationReservation: seededObservationReservation(capture.keyHash, scope.own(reserveBlueBubblesObservation(normalized))),
    })
  }

  for (const prepared of preparedCandidates) {
    const { capture } = prepared
    if (prepared.status === "skip") {
      result.skipped++
      continue
    }
    if (prepared.status === "invalid") {
      result.failed++
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_capture_recovery_error",
        message: "captured bluebubbles message recovery failed",
        meta: {
          messageGuid: capture.event.eventGuid,
          sessionKey: capture.event.sessionKey,
          reason: "semantic_capture_routing_invalid",
        },
      })
    }
  }
  const readyCandidates = preparedCandidates.filter((prepared): prepared is Extract<
    PreparedCapturedRecoveryCandidate,
    { status: "ready" }
  > => prepared.status === "ready")

  await Promise.all(groupBlueBubblesObservationsByLane(readyCandidates).map(async (lane) => {
    for (const prepared of lane) {
      const { capture, normalized, observationReservation } = prepared
      try {
        options.lifecycleSignal?.throwIfAborted()
        const handled = await handleCapturedBlueBubblesSemanticEvent({
          status: "captured",
          capture,
          normalized,
          writeResult: "semantic_capture_duplicate",
        }, resolvedDeps, "webhook", {
          timeoutMs: BLUEBUBBLES_TURN_TIMEOUT_MS,
          autonomyBudgetTrigger: "recovery",
          semanticRecovery: true,
          observationReservation,
          lifecycleSignal: options.lifecycleSignal,
        })
        if (handled.reason === "semantic_claim_timeout") {
          continue
        }
        if (shouldCountBlueBubblesRecoveryResultAsSkipped(handled.reason) || !handled.notifiedAgent) {
          result.skipped++
        } else {
          result.recovered++
        }
      } catch (error) {
        if (options.lifecycleSignal?.aborted) throw options.lifecycleSignal.reason
        recordBlueBubblesRecoveryFailureForBudget(agentName, normalized, "webhook")
        result.failed++
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_capture_recovery_error",
          message: "captured bluebubbles message recovery failed",
          meta: {
            messageGuid: capture.event.eventGuid,
            sessionKey: capture.event.sessionKey,
            reason: error instanceof Error ? error.message : String(error),
          },
        })
      }
    }
  }))

  const semanticEventGuids = new Set(
    candidates
      .map((capture) => capture.event.eventGuid)
      .filter((eventGuid): eventGuid is string => typeof eventGuid === "string")
      .map((eventGuid) => eventGuid.trim().toLowerCase()),
  )
  for (const legacyEntry of listRecordedBlueBubblesInbound(agentName)) {
    if (semanticEventGuids.has(legacyEntry.messageGuid.trim().toLowerCase())) continue
    classifyBlueBubblesRecoveryRecord(legacyEntry, cutover)
    result.skipped++
  }

  return result
}

export async function recoverMissedBlueBubblesMessages(
  deps: Partial<RuntimeDeps> = {},
): Promise<BlueBubblesRecoveryResult> {
  const resolvedDeps = { ...defaultDeps, ...deps }
  const agentName = resolvedDeps.getAgentName()
  const cutover = initializeBlueBubblesSemanticCutover(agentName)
  const result: BlueBubblesRecoveryResult = { recovered: 0, skipped: 0, pending: 0, failed: 0 }

  for (const candidate of listBlueBubblesRecoveryCandidates(agentName)) {
    classifyBlueBubblesRecoveryRecord(candidate, cutover)
    result.skipped++
  }

  if (result.recovered > 0 || result.skipped > 0 || result.pending > 0 || result.failed > 0) {
    emitNervesEvent({
      component: "senses",
      event: "senses.bluebubbles_recovery_complete",
      message: "bluebubbles backlog recovery pass completed",
      meta: { ...result },
    })
  }

  return result
}

interface BlueBubblesWebhookHandlerOptions {
  lifecycleSignal?: AbortSignal
}

export function createBlueBubblesWebhookHandler(
  deps: Partial<RuntimeDeps> = {},
  options: BlueBubblesWebhookHandlerOptions = {},
): (req: http.IncomingMessage, res: http.ServerResponse) => Promise<void> {
  return async (req, res) => {
    const url = new URL(req.url ?? "/", "http://127.0.0.1")

    if (url.pathname === "/health") {
      if (req.method === "GET" || req.method === "HEAD") {
        writeJson(res, 200, { status: "ok", uptime: process.uptime() })
        return
      }
      writeJson(res, 405, { error: "Method not allowed" })
      return
    }

    const channelConfig = getBlueBubblesChannelConfig()
    const runtimeConfig = getBlueBubblesConfig()

    if (url.pathname !== channelConfig.webhookPath) {
      writeJson(res, 404, { error: "Not found" })
      return
    }
    if (req.method !== "POST") {
      writeJson(res, 405, { error: "Method not allowed" })
      return
    }

    if (!isWebhookPasswordValid(url, runtimeConfig.password)) {
      // Seen in the logs, so a webhook registered without the password (or a stray post) shows up.
      emitNervesEvent({ level: "warn", component: "senses", event: "senses.bluebubbles_webhook_unauthorized", message: "bluebubbles webhook post refused: wrong or missing password", meta: { hasPassword: url.searchParams.has("password") } })
      writeJson(res, 401, { error: "Unauthorized" })
      return
    }

    // Only take in messages from the agent's own Apple ID: a server running
    // under another macOS account would hand the agent that person's iMessages.
    try {
      // BlueBubbles doesn't send a webhook again, so a server too busy to answer server info right now (as while
      // Messages restarts) gets the benefit of a recent confirmation; a mismatch still refuses.
      await { ...defaultDeps, ...deps }.verifyHostAccount({ recentConfirmationGraceMs: BLUEBUBBLES_WEBHOOK_HOST_CONFIRMATION_GRACE_MS })
    } catch (error) {
      writeJson(res, 403, { handled: false, notifiedAgent: false, error: error instanceof Error ? error.message : String(error) })
      return
    }

    let payload: unknown
    try {
      const rawBody = await readRequestBody(req)
      payload = JSON.parse(rawBody) as unknown
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_webhook_bad_json",
        message: "failed to parse bluebubbles webhook body",
        meta: {
          reason: error instanceof Error ? error.message : String(error),
        },
      })
      writeJson(res, 400, { error: "Invalid JSON body" })
      return
    }

    let normalized: BlueBubblesNormalizedEvent
    try {
      normalized = normalizeBlueBubblesEvent(payload)
    } catch (error) {
      if (error instanceof BlueBubblesIgnoredEventError) {
        emitNervesEvent({
          component: "senses",
          event: "senses.bluebubbles_event_skipped",
          message: "skipped ignorable bluebubbles event",
          meta: {
            eventType: error.eventType,
          },
        })
        writeJson(res, 200, {
          handled: true,
          notifiedAgent: false,
          reason: "ignored",
        })
        return
      }
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.bluebubbles_webhook_error",
        message: "bluebubbles webhook handling failed",
        meta: {
          /* v8 ignore next -- normalizeBlueBubblesEvent throws Error subclasses; String fallback is defensive @preserve */
          reason: error instanceof Error ? error.message : String(error),
        },
      })
      writeJson(res, 500, {
        /* v8 ignore next -- normalizeBlueBubblesEvent throws Error subclasses; String fallback is defensive @preserve */
        error: error instanceof Error ? error.message : String(error),
      })
      return
    }

    const resolvedDeps = { ...defaultDeps, ...deps }
    // The scope outlives this request: it closes when the queued turn ends.
    const scope = new BlueBubblesObservationScope()
    const observationReservation = scope.own(reserveBlueBubblesObservation(normalized, { live: true }))
    let captured: BlueBubblesSemanticCaptureResult
    try {
      captured = await captureBlueBubblesSemanticEvent(
        normalized,
        resolvedDeps,
        "webhook",
        observationReservation,
      )
    } catch (error) {
      scope.close()
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.bluebubbles_webhook_error",
        message: "bluebubbles semantic capture failed before acknowledgement",
        meta: {
          messageGuid: normalized.messageGuid,
          reason: error instanceof Error ? error.message : String(error),
        },
      })
      writeSemanticCaptureFailure(res)
      return
    }

    if (captured.status === "audit_only") {
      scope.close()
      writeJson(res, 200, {
        handled: true,
        notifiedAgent: false,
        kind: normalized.kind,
        queued: false,
        reason: "ignored",
      })
      return
    }

    writeJson(res, 200, {
      handled: true,
      notifiedAgent: false,
      kind: normalized.kind,
      queued: true,
      reason: "queued",
    })

    setTimeout(() => {
      if (options.lifecycleSignal?.aborted) {
        scope.close()
        return
      }
      trackBlueBubblesTurn(handleCapturedBlueBubblesSemanticEvent(captured, resolvedDeps, "webhook", {
        observationReservation,
        lifecycleSignal: options.lifecycleSignal,
      }).catch((error) => {
        if (options.lifecycleSignal?.aborted) return
        emitNervesEvent({
          level: "error",
          component: "senses",
          event: "senses.bluebubbles_webhook_async_error",
          message: "bluebubbles webhook async handling failed after durable capture",
          meta: {
            reason: error instanceof Error ? error.message : String(error),
          },
        })
      }).finally(() => scope.close()))
    }, 0)
  }
}

export interface DrainAndSendPendingResult {
  sent: number
  skipped: number
  failed: number
}


function findImessageHandle(friend: FriendRecord): string | undefined {
  for (const ext of friend.externalIds) {
    if (ext.provider === "imessage-handle" && !ext.externalId.startsWith("group:")) {
      return ext.externalId
    }
  }
  return undefined
}

function normalizeBlueBubblesSessionKey(sessionKey: string): string {
  const trimmed = sessionKey.trim()
  if (trimmed.startsWith("chat_identifier_")) {
    return `chat_identifier:${trimmed.slice("chat_identifier_".length)}`
  }
  if (trimmed.startsWith("chat_")) {
    return `chat:${trimmed.slice("chat_".length)}`
  }
  return trimmed
}

function extractChatIdentifierFromSessionKey(sessionKey: string): string | undefined {
  const normalizedKey = normalizeBlueBubblesSessionKey(sessionKey)
  if (normalizedKey.startsWith("chat:")) {
    const chatGuid = normalizedKey.slice("chat:".length).trim()
    const parts = chatGuid.split(";")
    return parts.length >= 3 ? parts[2]?.trim() || undefined : undefined
  }
  if (normalizedKey.startsWith("chat_identifier:")) {
    const identifier = normalizedKey.slice("chat_identifier:".length).trim()
    return identifier || undefined
  }
  return undefined
}

function buildChatRefForSessionKey(friend: FriendRecord, sessionKey: string): BlueBubblesChatRef | null {
  const normalizedKey = normalizeBlueBubblesSessionKey(sessionKey)
  if (normalizedKey.startsWith("chat:")) {
    const chatGuid = normalizedKey.slice("chat:".length).trim()
    if (!chatGuid) return null
    return {
      chatGuid,
      chatIdentifier: extractChatIdentifierFromSessionKey(sessionKey) ?? findImessageHandle(friend),
      isGroup: chatGuid.includes(";+;"),
      sessionKey,
      sendTarget: { kind: "chat_guid", value: chatGuid },
      participantHandles: [],
    }
  }

  const chatIdentifier = extractChatIdentifierFromSessionKey(sessionKey) ?? findImessageHandle(friend)
  if (!chatIdentifier) return null
  return {
    chatIdentifier,
    isGroup: false,
    sessionKey,
    sendTarget: { kind: "chat_identifier", value: chatIdentifier },
    participantHandles: [],
  }
}

/**
 * The session a proactive send is saved into: the chat key it was sent on, else the friend's existing DM session, else
 * the DM key an inbound message from their handle would use (`chat:any;-;<handle>`), so their reply loads it.
 */
function proactiveRecordKey(friend: FriendRecord, sessionKey: string, chat: BlueBubblesChatRef, sentChatGuid?: string): string | null {
  if (normalizeBlueBubblesSessionKey(sessionKey).startsWith("chat:")) return sessionKey
  // The DM the server actually sent into is where the friend's reply will be keyed.
  if (sentChatGuid?.includes(";-;")) return `chat:${sentChatGuid}`
  const existing = resolveAlertKey(getAgentRoot(), friend.id, "bluebubbles")
  if (existing?.includes(";-;")) return existing
  /* v8 ignore start -- a non-chat key is routed by the friend's handle, so a delivered send always had one @preserve */
  const handle = findImessageHandle(friend) ?? chat.chatIdentifier
  return handle ? `chat:any;-;${handle}` : null
  /* v8 ignore stop */
}

/** Saves a delivered message into its chat. Never throws: recording never changes the result of a send that went out. */
function recordBlueBubblesProactiveSend(friend: FriendRecord, params: ProactiveBlueBubblesSessionSendParams, chat: BlueBubblesChatRef, sentChatGuid?: string): void {
  try {
    const key = proactiveRecordKey(friend, params.sessionKey, chat, sentChatGuid)
    /* v8 ignore next -- a delivered send always had a chat GUID or identifier to send to @preserve */
    if (!key) return
    const origin = params.origin ?? "proactive"
    recordOutboundInSession({
      agentRoot: getAgentRoot(), friendId: friend.id, channel: "bluebubbles", key, content: params.text, origin,
      deliveryId: params.deliveryId ?? `proactive:${randomUUID()}`, originLabel: OUTBOUND_ORIGIN_LABELS[origin],
    })
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "senses", event: "senses.bluebubbles_proactive_record_error",
      message: "the BlueBubbles message was sent, but could not be saved into its chat",
      meta: { friendId: friend.id, error: error instanceof Error ? error.message : String(error) } })
  }
}

function sameMessageText(a: string, b: string): boolean {
  const normalize = (value: string) => value.trim().replace(/\s+/g, " ")
  return normalize(a) === normalize(b)
}

/**
 * A proactive send that timed out may still go out: BlueBubbles retries after restarting Messages. Look in the chat
 * every 30 seconds for 5 minutes, and once the message is there save it into its chat as sent, so the agent knows it
 * went out and doesn't send it again.
 */
async function watchForTimedOutProactiveSend(
  deps: RuntimeDeps, client: BlueBubblesClient, friend: FriendRecord, params: ProactiveBlueBubblesSessionSendParams,
  chat: BlueBubblesChatRef, sentAt: number,
): Promise<void> {
  const chatGuid = chat.chatGuid
  if (!chatGuid || !client.listRecentMessages) return
  for (let checks = 1; checks <= BLUEBUBBLES_PROACTIVE_ARRIVAL_CHECKS; checks++) {
    await deps.waitMs(BLUEBUBBLES_PROACTIVE_ARRIVAL_CHECK_MS)
    const recent = await client.listRecentMessages({ chatGuid, limit: 25 }).catch(() => [])
    const arrived = recent.find((message) => message.kind === "message" && message.fromMe && message.timestamp >= sentAt
      && sameMessageText(message.text, params.text))
    if (arrived) {
      emitNervesEvent({ level: "warn", component: "senses", event: "senses.bluebubbles_proactive_send_arrived",
        message: "a proactive bluebubbles send that timed out showed up in the chat, so it was saved as sent",
        meta: { friendId: friend.id, sessionKey: params.sessionKey, messageGuid: arrived.messageGuid, checks } })
      recordBlueBubblesProactiveSend(friend, params, chat, chatGuid)
      return
    }
  }
  emitNervesEvent({ level: "warn", component: "senses", event: "senses.bluebubbles_proactive_send_not_seen",
    message: "a proactive bluebubbles send that timed out never showed up in the chat",
    meta: { friendId: friend.id, sessionKey: params.sessionKey, checks: BLUEBUBBLES_PROACTIVE_ARRIVAL_CHECKS } })
}

/** An image to send off-turn, read before anything goes out so an unreadable one sends nothing. */
async function readProactiveImage(client: BlueBubblesClient, imagePath: string): Promise<ChatFile | { unsendable: string }> {
  if (!client.sendAttachment) return { unsendable: "this iMessage connection can't send files" }
  try {
    const file = await readChatFile(imagePath, MAX_IMESSAGE_FILE_BYTES)
    return file.contentType.startsWith("image/") ? file : { unsendable: `${file.name} is not an image` }
  } catch (error) {
    return { unsendable: (error as Error).message }
  }
}

export async function sendProactiveBlueBubblesMessageToSession(
  params: ProactiveBlueBubblesSessionSendParams,
  deps: Partial<RuntimeDeps> = {},
): Promise<ProactiveBlueBubblesSessionSendResult> {
  if (containsInternalMetaMarkers(params.text)) {
    emitBluebubblesMetaBlocked({
      site: "proactive",
      message: "bluebubbles proactive send blocked: internal meta markers",
      meta: {
        friendId: params.friendId,
        sessionKey: params.sessionKey,
      },
    })
    return { delivered: false, reason: "blocked_meta_content" }
  }

  const resolvedDeps = { ...defaultDeps, ...deps }
  const client = resolvedDeps.createClient()
  const store = resolvedDeps.createFriendStore()

  let friend: FriendRecord | null
  try {
    friend = await store.get(params.friendId)
  } catch {
    friend = null
  }

  // Direct filesystem fallback — store.get() with name resolution wasn't working in production
  // despite correct compiled code. Bypass the entire store abstraction.
  /* v8 ignore start -- direct filesystem name resolution @preserve */
  if (!friend) {
    try {
      const friendsDir = path.join(getAgentRoot(), "friends")
      const files = fs.readdirSync(friendsDir).filter((f: string) => f.endsWith(".json"))
      for (const file of files) {
        const raw = JSON.parse(fs.readFileSync(path.join(friendsDir, file), "utf-8")) as FriendRecord
        if (raw.name?.toLowerCase() === params.friendId.toLowerCase()) {
          friend = raw
          emitNervesEvent({
            component: "senses",
            event: "senses.bluebubbles_proactive_name_resolved",
            message: "resolved friend by name via direct filesystem scan",
            meta: { friendId: params.friendId, resolvedId: raw.id, name: raw.name },
          })
          break
        }
      }
    } catch (err) {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_proactive_name_resolve_error",
        message: "direct filesystem name resolution failed",
        meta: { friendId: params.friendId, error: err instanceof Error ? err.message : String(err) },
      })
    }
  }
  /* v8 ignore stop */

  if (!friend) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_proactive_no_friend",
      message: "proactive send skipped: friend not found",
      meta: { friendId: params.friendId, sessionKey: params.sessionKey },
    })
    return { delivered: false, reason: "friend_not_found" }
  }

  const explicitCrossChatAuthorized = params.intent === "explicit_cross_chat"
    && TRUSTED_LEVELS.has((params.authorizingSession?.trustLevel as any) ?? "stranger")

  if (!explicitCrossChatAuthorized && !TRUSTED_LEVELS.has(friend.trustLevel ?? "stranger")) {
    emitNervesEvent({
      component: "senses",
      event: "senses.bluebubbles_proactive_trust_skip",
      message: "proactive send skipped: trust level not allowed",
      meta: {
        friendId: params.friendId,
        sessionKey: params.sessionKey,
        trustLevel: friend.trustLevel ?? "unknown",
        intent: params.intent ?? "generic_outreach",
        authorizingTrustLevel: params.authorizingSession?.trustLevel ?? null,
      },
    })
    return { delivered: false, reason: "trust_skip" }
  }

  const chat = buildChatRefForSessionKey(friend, params.sessionKey)
  if (!chat) {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_proactive_no_handle",
      message: "proactive send skipped: no iMessage handle found",
      meta: { friendId: params.friendId, sessionKey: params.sessionKey },
    })
    return { delivered: false, reason: "missing_target" }
  }

  // Proactive outreach to individuals must go to DMs, never group chats.
  // Explicit cross-chat responses (bridge completions, delegation returns) ARE allowed to groups
  // because the request originated from that group.
  /* v8 ignore start -- group gate: only fires when proactive send targets a group session @preserve */
  if (chat.isGroup && params.intent !== "explicit_cross_chat") {
    emitNervesEvent({
      level: "warn",
      component: "senses",
      event: "senses.bluebubbles_proactive_group_blocked",
      message: "proactive send blocked: would route to group chat",
      meta: { friendId: params.friendId, sessionKey: params.sessionKey, chatGuid: chat.chatGuid ?? null, intent: params.intent ?? null },
    })
    return { delivered: false, reason: "group_blocked" }
  }
  /* v8 ignore stop */

  const internalContentBlockReason = getProactiveInternalContentBlockReason(params.text)
  if (internalContentBlockReason) {
    emitProactiveInternalContentBlocked({
      friendId: params.friendId,
      sessionKey: params.sessionKey,
      reason: internalContentBlockReason,
      source: "session_send",
      intent: params.intent ?? "generic_outreach",
    })
        if (isHeldForReturnReason(internalContentBlockReason)) {
      try {
        holdNoticeForReturn(getAgentName(), params.friendId, params.text)
      } catch {
        return { delivered: false, reason: "send_error" }
      }
    }
    return { delivered: false, reason: "internal_content_blocked" }
  }

  let image: ChatFile | undefined
  if (params.imagePath) {
    const read = await readProactiveImage(client, params.imagePath)
    if ("unsendable" in read) {
      emitNervesEvent({ level: "warn", component: "senses", event: "senses.bluebubbles_proactive_image_refused",
        message: "proactive bluebubbles image not sent, so nothing was sent", meta: { friendId: params.friendId, sessionKey: params.sessionKey, why: read.unsendable } })
      return { delivered: false, reason: "image_unsendable", detail: read.unsendable }
    }
    image = read
  }

  // The text is checked before the image goes, so a refused caption never leaves half a message.
  const letterRefusal = letterChatRefusal({ what: "message", chat, text: params.text }, getAgentRoot)
  if (letterRefusal) return { delivered: false, reason: "letter_guard", detail: letterRefusal }

  const sentAt = Date.now()
  let imageSent = false
  try {
    if (image) {
      await client.sendAttachment!({ chat, file: image })
      imageSent = true
    }
    const sent = await client.sendText({ chat, text: params.text })
    emitNervesEvent({
      component: "senses",
      event: "senses.bluebubbles_proactive_sent",
      message: "proactive bluebubbles message sent",
      meta: {
        friendId: params.friendId,
        sessionKey: params.sessionKey,
        chatGuid: chat.chatGuid ?? null,
        chatIdentifier: chat.chatIdentifier ?? null,
      },
    })
    recordBlueBubblesProactiveSend(friend, params, chat, sent?.chatGuid)
    return { delivered: true }
  } catch (error) {
    if (error instanceof BlueBubblesSendError && error.errorCode === "chat_unresolved") {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_proactive_no_chat",
        message: "no BlueBubbles chat matched this friend, so nothing was sent",
        meta: { friendId: params.friendId, sessionKey: params.sessionKey },
      })
      return { delivered: false, reason: "missing_target" }
    }
    if (error instanceof BlueBubblesHostAccountError) {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_proactive_host_account_refused",
        message: "proactive bluebubbles send refused: the server is signed in to another account",
        meta: { friendId: params.friendId, sessionKey: params.sessionKey, reason: error.message },
      })
      return { delivered: false, reason: "host_account_refused" }
    }
    emitNervesEvent({
      level: "error",
      component: "senses",
      event: "senses.bluebubbles_proactive_send_error",
      message: "proactive bluebubbles send failed",
      meta: {
        friendId: params.friendId,
        sessionKey: params.sessionKey,
        reason: error instanceof Error ? error.message : String(error),
      },
    })
    const refused = error instanceof BlueBubblesSendError && error.httpStatus !== null && error.httpStatus >= 400 && error.httpStatus < 500 && error.httpStatus !== 408 && error.httpStatus !== 409
    const mayHaveGoneOut = imageSent || (error instanceof BlueBubblesSendError && error.transportInvoked && !refused)
    if (mayHaveGoneOut && !imageSent) void watchForTimedOutProactiveSend(resolvedDeps, client, friend, params, chat, sentAt)
    return { delivered: false, reason: "send_error", ...(mayHaveGoneOut ? { delivery: { state: "unknown" as const } } : {}) }
  }
}

function scanPendingBlueBubblesFiles(pendingRoot: string): Array<{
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
    const bbDir = path.join(pendingRoot, friendId, "bluebubbles")
    let keys: string[]
    try {
      keys = fs.readdirSync(bbDir)
    } catch {
      continue
    }

    for (const key of keys) {
      const keyDir = path.join(bbDir, key)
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

export async function drainAndSendPendingBlueBubbles(
  deps: Partial<RuntimeDeps> = {},
  pendingRoot?: string,
): Promise<DrainAndSendPendingResult> {
  const resolvedDeps = { ...defaultDeps, ...deps }
  const root = pendingRoot ?? path.join(getAgentRoot(), "state", "pending")
  const client = resolvedDeps.createClient()
  const store = resolvedDeps.createFriendStore()

  const pendingFiles = scanPendingBlueBubblesFiles(root)
  const result: DrainAndSendPendingResult = { sent: 0, skipped: 0, failed: 0 }

  for (const { friendId, filePath, content } of pendingFiles) {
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

    if (containsInternalMetaMarkers(messageText)) {
      result.skipped++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      emitBluebubblesMetaBlocked({
        site: "drain",
        message: "bluebubbles drain blocked: internal meta markers",
        meta: {
          friendId,
          filePath,
        },
      })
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

    let friend: FriendRecord | null
    try {
      friend = await store.get(friendId)
    } catch {
      friend = null
    }

    if (!friend) {
      result.skipped++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_proactive_no_friend",
        message: "proactive send skipped: friend not found",
        meta: { friendId },
      })
      continue
    }

    if (!TRUSTED_LEVELS.has(friend.trustLevel ?? "stranger")) {
      result.skipped++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      emitNervesEvent({
        component: "senses",
        event: "senses.bluebubbles_proactive_trust_skip",
        message: "proactive send skipped: trust level not allowed",
        meta: { friendId, trustLevel: friend.trustLevel ?? "unknown" },
      })
      continue
    }

    const handle = findImessageHandle(friend)
    if (!handle) {
      result.skipped++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_proactive_no_handle",
        message: "proactive send skipped: no iMessage handle found",
        meta: { friendId },
      })
      continue
    }

    const chat: BlueBubblesChatRef = {
      chatIdentifier: handle,
      isGroup: false,
      sessionKey: friendId,
      sendTarget: { kind: "chat_identifier", value: handle },
      participantHandles: [],
    }

    try {
      await client.sendText({ chat, text: messageText })
      result.sent++
      try { fs.unlinkSync(filePath) } catch { /* ignore */ }

      emitNervesEvent({
        component: "senses",
        event: "senses.bluebubbles_proactive_sent",
        message: "proactive bluebubbles message sent",
        meta: { friendId, handle },
      })
    } catch (error) {
      if (error instanceof BlueBubblesSendError && error.errorCode === "letter_guard") {
        // Refused before anything left: sending it again is refused again, so it goes, and the agent hears why.
        result.skipped++
        try { fs.unlinkSync(filePath) } catch { /* ignore */ }
        tellAgentReplyRefused(resolvedDeps.getAgentName(), getAgentRoot(), path.basename(filePath), error.message)
        continue
      }
      result.failed++
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.bluebubbles_proactive_send_error",
        message: "proactive bluebubbles send failed",
        meta: {
          friendId,
          handle,
          reason: error instanceof Error ? error.message : String(error),
        },
      })
    }
  }

  if (result.sent > 0 || result.skipped > 0 || result.failed > 0) {
    emitNervesEvent({
      component: "senses",
      event: "senses.bluebubbles_proactive_drain_complete",
      message: "bluebubbles proactive drain complete",
      meta: { sent: result.sent, skipped: result.skipped, failed: result.failed },
    })
  }

  return result
}

const runningBlueBubblesApps = new WeakMap<http.Server, () => void>()

/**
 * Stop the sense now. Aborting first ends every in-flight turn (each leaves its
 * inbound pending for the next process to replay) instead of letting
 * server.close() wait on them. Resolves with how many turns were still running.
 */
export async function stopBlueBubblesApp(server: http.Server): Promise<number> {
  runningBlueBubblesApps.get(server)?.()
  server.close()
  server.closeAllConnections()
  return drainBlueBubblesTurns()
}

export function startBlueBubblesApp(deps: Partial<RuntimeDeps> = {}): http.Server {
  const resolvedDeps = { ...defaultDeps, ...deps }
  const lifecycleController = new AbortController()
  initializeBlueBubblesSemanticCutover(resolvedDeps.getAgentName())
  resolvedDeps.createClient()
  seedBlueBubblesStartupSemanticObservations(resolvedDeps)
  const startupCatchUpObservationBatch = beginObservationBatch(
    BLUEBUBBLES_CATCHUP_PAGE_SIZE * BLUEBUBBLES_CATCHUP_MAX_PAGES,
  )
  const channelConfig = getBlueBubblesChannelConfig()
  const server = resolvedDeps.createServer(createBlueBubblesWebhookHandler(deps, {
    lifecycleSignal: lifecycleController.signal,
  }))
  let recoveryPassRunning = false
  let runtimeSync: { startedAt: number; lastProgressAt: number; controller: AbortController } | null = null
  let runtimeSyncFailures = 0
  let runtimeSyncRetryTimer: ReturnType<typeof setTimeout> | null = null
  let recoveryDelayTimer: ReturnType<typeof setTimeout> | null = null
  let webhookReconciler: ReturnType<typeof createBlueBubblesWebhookReconciler> | null = null
  let closed = false

  function triggerRecoveryPass(): void {
    /* v8 ignore next -- close clears both recovery timers; guard covers an already-queued host callback @preserve */
    if (closed) return
    /* v8 ignore next -- re-entrant timer guard; difficult to force deterministically without timing the turn lock @preserve */
    if (recoveryPassRunning) return
    recoveryPassRunning = true
    trackBlueBubblesTurn(recoverQueuedBlueBubblesMessages(resolvedDeps, {
      lifecycleSignal: lifecycleController.signal,
    })
      /* v8 ignore start -- defensive wrapper; expected per-message failures are handled inside recovery helpers @preserve */
      .catch((error) => {
        if (closed || lifecycleController.signal.aborted) return
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_recovery_error",
          message: "bluebubbles queued recovery pass failed",
          meta: { reason: error instanceof Error ? error.message : String(error) },
        })
      })
      /* v8 ignore stop */
      .finally(() => {
        recoveryPassRunning = false
      }))
  }

  function scheduleRecoveryPass(): void {
    if (closed) return
    /* v8 ignore next -- duplicate scheduling guard for overlapping health sync completions @preserve */
    if (recoveryDelayTimer !== null) return
    recoveryDelayTimer = setTimeout(() => {
      recoveryDelayTimer = null
      triggerRecoveryPass()
    }, BLUEBUBBLES_RECOVERY_PASS_DELAY_MS)
  }

  function scheduleRuntimeSyncRetry(): void {
    runtimeSyncFailures += 1
    const delayMs = BLUEBUBBLES_RUNTIME_SYNC_RETRY_BASE_MS * 2 ** (runtimeSyncFailures - 1)
    // From here the 30 s interval retries soon enough.
    if (closed || delayMs >= BLUEBUBBLES_RUNTIME_SYNC_INTERVAL_MS) return
    runtimeSyncRetryTimer = setTimeout(() => {
      runtimeSyncRetryTimer = null
      triggerRuntimeSync()
    }, delayMs)
  }

  function triggerRuntimeSync(
    catchUpObservationBatch?: BlueBubblesObservationBatch,
  ): void {
    /* v8 ignore next -- close clears the interval and the retry timer; guard covers an already-queued host callback @preserve */
    if (closed) return
    if (runtimeSync) {
      const runningMs = Date.now() - runtimeSync.startedAt
      const idleMs = Date.now() - runtimeSync.lastProgressAt
      if (idleMs < BLUEBUBBLES_RUNTIME_SYNC_STALL_MS) {
        // A slow pass is still a live loop; say so, so the daemon does not take it for a stopped one.
        touchBlueBubblesRuntimeHeartbeat(resolvedDeps.getAgentName())
        return
      }
      // A sync that never finishes must not stop every later one, which would leave the proof to go stale.
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.bluebubbles_runtime_sync_timeout",
        message: "abandoned a bluebubbles runtime sync that did not finish",
        meta: { runningMs, idleMs },
      })
      runtimeSync.controller.abort(new Error("bluebubbles_runtime_sync_timeout"))
      runtimeSync = null
    }
    if (runtimeSyncRetryTimer !== null) {
      clearTimeout(runtimeSyncRetryTimer)
      runtimeSyncRetryTimer = null
    }
    const sync = { startedAt: Date.now(), lastProgressAt: Date.now(), controller: new AbortController() }
    runtimeSync = sync
    void syncBlueBubblesRuntime(resolvedDeps, {
      ...(catchUpObservationBatch ? { catchUpObservationBatch } : {}),
      lifecycleSignal: AbortSignal.any([lifecycleController.signal, sync.controller.signal]),
      onProgress: () => { sync.lastProgressAt = Date.now() },
    })
      .then((outcome) => {
        if (runtimeSync !== sync) return
        runtimeSync = null
        if (outcome === "error") scheduleRuntimeSyncRetry()
        else runtimeSyncFailures = 0
        scheduleRecoveryPass()
      })
      /* v8 ignore start -- defensive: every failure of the sync itself is caught inside it and written as an error proof @preserve */
      .catch((error) => {
        if (runtimeSync === sync) runtimeSync = null
        if (closed) return
        emitNervesEvent({
          level: "warn",
          component: "senses",
          event: "senses.bluebubbles_recovery_error",
          message: "bluebubbles runtime sync failed",
          meta: { reason: error instanceof Error ? error.message : String(error) },
        })
        scheduleRuntimeSyncRetry()
      })
      /* v8 ignore stop */
  }

  const runtimeTimer = setInterval(() => {
    /* v8 ignore next -- close clears this interval; guard covers an already-queued host callback @preserve */
    if (closed) return
    triggerRuntimeSync()
  }, BLUEBUBBLES_RUNTIME_SYNC_INTERVAL_MS)
  const recoveryTimer = setInterval(triggerRecoveryPass, BLUEBUBBLES_RECOVERY_PASS_INTERVAL_MS)
  function shutdown(): void {
    if (closed) return
    closed = true
    webhookReconciler?.close()
    webhookReconciler = null
    lifecycleController.abort(new Error("bluebubbles_runtime_shutdown"))
    clearInterval(runtimeTimer)
    clearInterval(recoveryTimer)
    if (runtimeSyncRetryTimer !== null) {
      clearTimeout(runtimeSyncRetryTimer)
      runtimeSyncRetryTimer = null
    }
    if (recoveryDelayTimer !== null) {
      clearTimeout(recoveryDelayTimer)
      recoveryDelayTimer = null
    }
  }
  server.on?.("close", shutdown)
  runningBlueBubblesApps.set(server, shutdown)
  // Loopback only: the reconciler registers the webhook at http://127.0.0.1 (webhook-registration.ts), so nothing
  // off this Mac has a reason to reach it.
  server.listen(channelConfig.port, "127.0.0.1", () => {
    const blueBubblesConfig = getBlueBubblesConfig()
    webhookReconciler = createBlueBubblesWebhookReconciler({
      serverUrl: blueBubblesConfig.serverUrl,
      password: blueBubblesConfig.password,
      callbackPort: channelConfig.port,
      callbackPath: channelConfig.webhookPath,
      agentName: resolvedDeps.getAgentName(),
      machineId: loadOrCreateMachineIdentity().machineId,
      requestTimeoutMs: channelConfig.requestTimeoutMs,
      listenerReady: true,
      hostUsername: loadAgentConfig().senses?.bluebubbles.hostUsername,
    })
    emitNervesEvent({
      component: "channels",
      event: "channel.app_started",
      message: "BlueBubbles sense started",
      meta: { port: channelConfig.port, webhookPath: channelConfig.webhookPath },
    })
  })
  triggerRuntimeSync(startupCatchUpObservationBatch)
  return server
}
