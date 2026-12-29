import { createHash, createHmac, randomBytes as createRandomBytes, randomUUID as createRandomUUID, timingSafeEqual } from "node:crypto"
import * as fs from "node:fs"
import * as path from "node:path"

import { openDatabase } from "./sqlite"

import { emitNervesEvent } from "../nerves/runtime"

type JsonPrimitive = string | number | boolean | null
export type JsonValue = JsonPrimitive | JsonValue[] | { [key: string]: JsonValue }
export type JsonObject = { [key: string]: JsonValue }

export type ApprovalState =
  | "preparing"
  | "awaiting_prompt_binding"
  | "proposed"
  | "claimed"
  | "attempted"
  | "succeeded"
  | "failed"
  | "attempted_indeterminate"
  | "denied"
  | "expired"
  | "drifted"
  | "session_head_changed"
  | "abandoned_before_attempt"

export interface ApprovalOwnerBinding {
  friendId: string
  requestId: string
  sessionEventId: string
  sessionKey: string
  profileVersion: number
}

/** Ari answered through his primary agent's relay instead of tapping the card: who carried it, and which signed envelope. */
export interface ApprovalRelayDecision {
  actor: "owner-via-relay"
  senderDid: string
  envelopeBindingId: string
  decidedAt: string
}

export interface ApprovalRecord {
  approvalId: string
  state: ApprovalState
  toolCallId: string
  toolName: string
  arguments: JsonObject
  argumentDigest: string
  schemaDigest: string
  toolDigest: string
  policyDigest: string
  policyId: string
  sessionKey: string
  sessionPath: string
  baseSessionRevision: string
  suspendedSessionRevision: string | null
  checkpointDigest: string
  requesterId: string
  transport: string
  transportUserId: string
  transportChatId: string
  transportMessageId: string | null
  decisionTokenDigest: string
  expiresAt: string
  createdAt: string
  updatedAt: string
  ownerId: string | null
  epoch: number
  attemptedAt: string | null
  result: string | null
  reason: string | null
  frozenAssistantMessage: JsonObject
  ownerBinding?: ApprovalOwnerBinding
  /** Present only on a record denied through the relay. */
  relayDecision?: ApprovalRelayDecision
}

export interface PrepareApprovalInput {
  toolCallId: string
  toolName: string
  arguments: JsonObject
  schemaDigest: string
  toolDigest: string
  policyDigest: string
  policyId: string
  sessionKey: string
  sessionPath: string
  baseSessionRevision: string
  checkpointDigest: string
  requesterId: string
  transport: string
  transportUserId: string
  transportChatId: string
  expiresAt: string
  frozenAssistantMessage: JsonObject
  scenarioHandleDigest?: string
  ownerBinding?: ApprovalOwnerBinding
}

export interface ApprovalStoreOptions {
  databasePath: string
  now?: () => Date
  randomUUID?: () => string
  randomBytes?: (size: number) => Buffer
  hooks?: {
    beforeClaimCas?: () => void
    beforeAttemptCas?: () => void
    beforeClose?: () => void
  }
}

export interface ApprovalContinuationRecord {
  continuationOwnerId: string
  continuationOwnerPid: number
  continuationEpoch: number
  continuationState: "claimed" | "materialized" | "attempted" | "completed"
  continuationClaimedAt: string
  continuationMaterializedAt: string | null
  continuationAttemptedAt: string | null
  continuedAt: string | null
}

export interface ApprovalContinuationClaim {
  claimed: boolean
  interruptedAfterAttempt: boolean
  record: ApprovalRecord & ApprovalContinuationRecord
}

export interface ApprovalStore {
  prepare(input: PrepareApprovalInput): { record: ApprovalRecord; decisionToken: string }
  activate(input: { approvalId: string; checkpointDigest: string; suspendedSessionRevision: string }): ApprovalRecord
  bindPrompt(input: { approvalId: string; transport: string; transportChatId: string; transportMessageId: string; expiresAt?: string }): ApprovalRecord
  abandonPromptBinding(input: { approvalId: string; reason: string }): ApprovalRecord
  decide(input: {
    approvalId: string
    decisionToken: string
    decision: "approve" | "deny" | "abandon"
    requesterId: string
    transport: string
    transportUserId: string
    transportChatId: string
    transportMessageId: string
    sessionKey: string
    ownerId: string
    decisionAt?: number
  }): ApprovalRecord
  /**
   * Ari's answer relayed by his primary agent, checked by the caller (signature, sender, switch). Deny only: a relayed
   * approve is refused here whatever the caller passes. It needs the approval's own decision token, like a tap, but not
   * the tap's Telegram binding, and records the relay as its own actor. The time is always the store's own clock, never
   * the caller's or the envelope's, so a late answer can't be dated back inside the approval's window.
   */
  decideRelayed(input: {
    approvalId: string
    decisionToken: string
    decision: "deny"
    senderDid: string
    envelopeBindingId: string
  }): ApprovalRecord
  expire(input: { approvalId: string }): ApprovalRecord
  markAttempted(input: { approvalId: string; ownerId: string; epoch: number }): ApprovalRecord
  terminalizeBeforeAttempt(input: {
    approvalId: string
    ownerId: string
    epoch: number
    state: "drifted" | "session_head_changed"
    reason: string
  }): ApprovalRecord
  abandonBeforeAttempt(input: { approvalId: string; ownerId: string; epoch: number; reason: string }): ApprovalRecord
  complete(input: {
    approvalId: string
    ownerId: string
    epoch: number
    state: "succeeded" | "failed" | "attempted_indeterminate"
    result: string
  }): ApprovalRecord
  listPreparing(): ApprovalRecord[]
  recoverPreparing(input: {
    approvalId: string
    state: "abandoned_before_attempt" | "drifted"
    reason: string
  }): ApprovalRecord
  claimContinuation(input: { approvalId: string; ownerId: string; ownerPid?: number }): ApprovalContinuationClaim
  markContinuationMaterialized(input: { approvalId: string; ownerId: string; epoch: number }): ApprovalRecord & ApprovalContinuationRecord
  markContinuationAttempted(input: { approvalId: string; ownerId: string; epoch: number }): ApprovalRecord & ApprovalContinuationRecord
  completeContinuation(input: { approvalId: string; ownerId: string; epoch: number }): ApprovalRecord & ApprovalContinuationRecord
  read(approvalId: string): ApprovalRecord | null
  readByScenarioHandleDigest(scenarioHandleDigest: string): ApprovalRecord[]
  listTelegramIdentitySubjects?(): string[]
  migrateTelegramIdentity?(input: { legacyUserId: string; legacyChatId: string; subject: string }): number
  close(): void
}

export class ApprovalStoreError extends Error {
  readonly code: string

  constructor(code: string, message = code) {
    super(message)
    this.name = "ApprovalStoreError"
    this.code = code
  }
}

const HASH = /^[a-f0-9]{64}$/
const UUID = /^[a-f0-9]{8}-[a-f0-9]{4}-[1-5][a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i
const RECORD_KEYS: readonly (keyof ApprovalRecord)[] = [
  "approvalId", "state", "toolCallId", "toolName", "arguments", "argumentDigest", "schemaDigest",
  "toolDigest", "policyDigest", "policyId", "sessionKey", "sessionPath", "baseSessionRevision",
  "suspendedSessionRevision", "checkpointDigest", "requesterId", "transport", "transportUserId",
  "transportChatId", "transportMessageId", "decisionTokenDigest", "expiresAt", "createdAt", "updatedAt",
  "ownerId", "epoch", "attemptedAt", "result", "reason", "frozenAssistantMessage",
]
const STATES = new Set<ApprovalState>([
  "preparing", "awaiting_prompt_binding", "proposed", "claimed", "attempted", "succeeded", "failed",
  "attempted_indeterminate", "denied", "expired", "drifted", "session_head_changed", "abandoned_before_attempt",
])
const ATTEMPT_TERMINALS = new Set<ApprovalState>(["succeeded", "failed", "attempted_indeterminate"])

function fail(code: string): never {
  throw new ApprovalStoreError(code)
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

function isTimestamp(value: unknown): value is string {
  return typeof value === "string" && Number.isFinite(Date.parse(value)) && new Date(value).toISOString() === value
}

function isNonEmpty(value: unknown): value is string {
  return typeof value === "string" && value.length > 0
}

function processIsAlive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch {
    return false
  }
}

function assertJsonValue(value: unknown): asserts value is JsonValue {
  if (value === null || typeof value === "string" || typeof value === "boolean") return
  if (typeof value === "number" && Number.isFinite(value)) return
  if (Array.isArray(value)) {
    for (const item of value) assertJsonValue(item)
    return
  }
  if (isObject(value)) {
    for (const item of Object.values(value)) assertJsonValue(item)
    return
  }
  fail("invalid_json_value")
}

function canonicalize(value: JsonValue): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value)
  if (Array.isArray(value)) return `[${value.map(canonicalize).join(",")}]`
  return `{${Object.keys(value).sort().map((key) => `${JSON.stringify(key)}:${canonicalize(value[key]!)}`).join(",")}}`
}

function sha256(value: string): string {
  return createHash("sha256").update(value, "utf8").digest("hex")
}

export function canonicalApprovalArguments(value: JsonObject): { canonical: string; digest: string } {
  if (!isObject(value)) fail("arguments_not_object")
  assertJsonValue(value)
  const canonical = canonicalize(value)
  return { canonical, digest: sha256(canonical) }
}

function hasExactKeys(value: Record<string, unknown>): boolean {
  const actual = Object.keys(value).sort()
  const expected = [
    ...RECORD_KEYS, ...("ownerBinding" in value ? ["ownerBinding"] : []), ...("relayDecision" in value ? ["relayDecision"] : []),
  ].sort()
  return actual.length === expected.length && actual.every((key, index) => key === expected[index])
}

function validOwnerBinding(value: unknown): value is ApprovalOwnerBinding {
  return isObject(value) && Object.keys(value).length === 5
    && ["friendId", "requestId", "sessionEventId", "sessionKey"].every((key) => isNonEmpty(value[key]) && value[key] === value[key].trim())
    && typeof value.profileVersion === "number" && Number.isSafeInteger(value.profileVersion) && value.profileVersion > 0
}

function validRelayDecision(value: unknown): value is ApprovalRelayDecision {
  return isObject(value) && Object.keys(value).sort().join(",") === "actor,decidedAt,envelopeBindingId,senderDid"
    && value.actor === "owner-via-relay" && isNonEmpty(value.senderDid) && isNonEmpty(value.envelopeBindingId) && isTimestamp(value.decidedAt)
}

function validStateShape(record: ApprovalRecord): boolean {
  const hasOwner = isNonEmpty(record.ownerId)
  const hasAttempt = isTimestamp(record.attemptedAt)
  const hasSuspension = typeof record.suspendedSessionRevision === "string"
    && HASH.test(record.suspendedSessionRevision)
  const hasPromptBinding = isNonEmpty(record.transportMessageId)
  const hasValidOwnershipEpoch = hasOwner ? record.epoch > 0 : record.epoch === 0
  if (record.state === "preparing") {
    return record.suspendedSessionRevision === null && record.transportMessageId === null
      && !hasOwner && record.epoch === 0 && !hasAttempt && record.result === null && record.reason === null
  }
  if (record.state === "awaiting_prompt_binding") {
    return hasSuspension && record.transportMessageId === null
      && !hasOwner && record.epoch === 0 && !hasAttempt && record.result === null && record.reason === null
  }
  if (record.state === "proposed") {
    return hasSuspension && hasPromptBinding
      && !hasOwner && record.epoch === 0 && !hasAttempt && record.result === null && record.reason === null
  }
  if (record.state === "claimed") {
    return hasSuspension && hasPromptBinding && hasOwner && record.epoch > 0
      && !hasAttempt && record.result === null && record.reason === null
  }
  if (record.state === "attempted") {
    return hasSuspension && hasPromptBinding && hasOwner && record.epoch > 0
      && hasAttempt && record.result === null && record.reason === null
  }
  if (ATTEMPT_TERMINALS.has(record.state)) {
    return hasSuspension && hasPromptBinding && hasOwner && record.epoch > 0
      && hasAttempt && isNonEmpty(record.result) && record.reason === null
  }
  if (record.state === "abandoned_before_attempt") {
    const validPreparingRecovery = !hasOwner && record.epoch === 0
      && record.suspendedSessionRevision === null && record.transportMessageId === null
    const validPromptBindingRecovery = !hasOwner && record.epoch === 0
      && hasSuspension && record.transportMessageId === null
    const validClaimRecovery = hasOwner && record.epoch > 0 && hasSuspension && hasPromptBinding
    return (validPreparingRecovery || validPromptBindingRecovery || validClaimRecovery)
      && !hasAttempt && record.result === null && isNonEmpty(record.reason)
  }
  if (record.state === "drifted") {
    const validPreparingRecovery = !hasOwner && record.epoch === 0
      && record.suspendedSessionRevision === null && record.transportMessageId === null
    const validPostCheckpoint = !hasOwner && record.epoch === 0 && hasSuspension
      && (hasPromptBinding || record.transportMessageId === null)
    const validPostClaim = hasOwner && record.epoch > 0 && hasSuspension && hasPromptBinding
    return (validPreparingRecovery || validPostCheckpoint || validPostClaim)
      && !hasAttempt && record.result === null && isNonEmpty(record.reason)
  }
  if (record.state === "denied") {
    return hasValidOwnershipEpoch && hasSuspension && hasPromptBinding
      && !hasAttempt && record.result === null && record.reason === null
  }
  if (record.state === "expired") {
    return !hasOwner && record.epoch === 0 && hasSuspension
      && (hasPromptBinding || record.transportMessageId === null)
      && !hasAttempt && record.result === null && record.reason === null
  }
  if (record.state === "session_head_changed") {
    return hasValidOwnershipEpoch && hasSuspension && hasPromptBinding
      && !hasAttempt && record.result === null && isNonEmpty(record.reason)
  }
  return false
}

export function parseApprovalRecord(value: unknown): ApprovalRecord {
  if (!isObject(value) || !hasExactKeys(value)) fail("corrupt_record")
  if ("ownerBinding" in value && !validOwnerBinding(value.ownerBinding)) fail("corrupt_record")
  if ("relayDecision" in value && (!validRelayDecision(value.relayDecision) || value.state !== "denied")) fail("corrupt_record")
  const record = value as unknown as ApprovalRecord
  if (!UUID.test(record.approvalId)) fail("corrupt_record")
  for (const field of [
    "toolCallId", "toolName", "policyId", "sessionKey", "sessionPath", "requesterId", "transport",
    "transportUserId", "transportChatId",
  ] as const) if (!isNonEmpty(record[field])) fail("corrupt_record")
  for (const field of [
    "argumentDigest", "schemaDigest", "toolDigest", "policyDigest", "baseSessionRevision", "checkpointDigest",
    "decisionTokenDigest",
  ] as const) if (typeof record[field] !== "string" || !HASH.test(record[field])) fail("corrupt_record")
  if (!isObject(record.arguments) || !isObject(record.frozenAssistantMessage)) fail("corrupt_record")
  assertJsonValue(record.arguments)
  assertJsonValue(record.frozenAssistantMessage)
  if (canonicalApprovalArguments(record.arguments).digest !== record.argumentDigest) fail("corrupt_record")
  if (!isTimestamp(record.expiresAt) || !isTimestamp(record.createdAt) || !isTimestamp(record.updatedAt)) fail("corrupt_record")
  if (record.ownerId !== null && !isNonEmpty(record.ownerId)) fail("corrupt_record")
  if (record.attemptedAt !== null && !isTimestamp(record.attemptedAt)) fail("corrupt_record")
  if (record.reason !== null && !isNonEmpty(record.reason)) fail("corrupt_record")
  if (record.result !== null && !isNonEmpty(record.result)) fail("corrupt_record")
  if (record.transportMessageId !== null && !isNonEmpty(record.transportMessageId)) fail("corrupt_record")
  if (record.suspendedSessionRevision !== null
    && (typeof record.suspendedSessionRevision !== "string" || !HASH.test(record.suspendedSessionRevision))) fail("corrupt_record")
  if (!Number.isInteger(record.epoch) || record.epoch < 0 || !validStateShape(record) || !STATES.has(record.state)) fail("corrupt_record")
  return structuredClone(record)
}

function assertHash(value: string, code: string): void {
  if (!HASH.test(value)) fail(code)
}

function assertPrepareInput(input: PrepareApprovalInput): void {
  if (input.ownerBinding !== undefined && !validOwnerBinding(input.ownerBinding)) fail("invalid_proposal")
  for (const value of [input.toolCallId, input.toolName, input.policyId, input.sessionKey, input.sessionPath,
    input.requesterId, input.transport, input.transportUserId, input.transportChatId]) {
    if (!isNonEmpty(value)) fail("invalid_proposal")
  }
  for (const value of [input.schemaDigest, input.toolDigest, input.policyDigest, input.baseSessionRevision, input.checkpointDigest]) {
    assertHash(value, "invalid_proposal")
  }
  if (!isTimestamp(input.expiresAt) || !isObject(input.arguments) || !isObject(input.frozenAssistantMessage)) fail("invalid_proposal")
  assertJsonValue(input.arguments)
  assertJsonValue(input.frozenAssistantMessage)
}

function tokenMatches(token: string, digest: string): boolean {
  const actual = Buffer.from(sha256(token), "hex")
  const expected = Buffer.from(digest, "hex")
  return actual.length === expected.length && timingSafeEqual(actual, expected)
}

function sameDecisionBinding(record: ApprovalRecord, input: Parameters<ApprovalStore["decide"]>[0]): boolean {
  return tokenMatches(input.decisionToken, record.decisionTokenDigest)
    && input.requesterId === record.requesterId
    && input.transport === record.transport
    && input.transportUserId === record.transportUserId
    && input.transportChatId === record.transportChatId
    && input.transportMessageId === record.transportMessageId
    && input.sessionKey === record.sessionKey
}

function operationErrorMeta(operation: string, error: unknown): Record<string, unknown> {
  return {
    operation,
    outcome: "error",
    code: error instanceof ApprovalStoreError ? error.code : "unexpected_error",
  }
}

function observePrepare<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_prepare", message: "approval store prepare completed", meta: { operation: "prepare", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_prepare", message: "approval store prepare failed", meta: operationErrorMeta("prepare", error) })
    throw error
  }
}

function observeActivate<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_activate", message: "approval store activation completed", meta: { operation: "activate", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_activate", message: "approval store activation failed", meta: operationErrorMeta("activate", error) })
    throw error
  }
}

function observeBindPrompt<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_bind_prompt", message: "approval prompt binding completed", meta: { operation: "bind_prompt", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_bind_prompt", message: "approval prompt binding failed", meta: operationErrorMeta("bind_prompt", error) })
    throw error
  }
}

function observeDecide<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_decide", message: "approval decision completed", meta: { operation: "decide", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_decide", message: "approval decision failed", meta: operationErrorMeta("decide", error) })
    throw error
  }
}

function observeDecideRelayed<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_decide_relayed", message: "relayed approval decision completed", meta: { operation: "decide_relayed", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_decide_relayed", message: "relayed approval decision failed", meta: operationErrorMeta("decide_relayed", error) })
    throw error
  }
}

function observeExpire<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_expire", message: "approval expiry completed", meta: { operation: "expire", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_expire", message: "approval expiry failed", meta: operationErrorMeta("expire", error) })
    throw error
  }
}

function observeMarkAttempted<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_mark_attempted", message: "approval attempt marker completed", meta: { operation: "mark_attempted", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_mark_attempted", message: "approval attempt marker failed", meta: operationErrorMeta("mark_attempted", error) })
    throw error
  }
}

function observeTerminalizeBeforeAttempt<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_terminalize_before_attempt", message: "approval pre-attempt terminalization completed", meta: { operation: "terminalize_before_attempt", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_terminalize_before_attempt", message: "approval pre-attempt terminalization failed", meta: operationErrorMeta("terminalize_before_attempt", error) })
    throw error
  }
}

function observeAbandonBeforeAttempt<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_abandon_before_attempt", message: "approval abandonment completed", meta: { operation: "abandon_before_attempt", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_abandon_before_attempt", message: "approval abandonment failed", meta: operationErrorMeta("abandon_before_attempt", error) })
    throw error
  }
}

function observeComplete<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_complete", message: "approval completion completed", meta: { operation: "complete", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_complete", message: "approval completion failed", meta: operationErrorMeta("complete", error) })
    throw error
  }
}

function observeClaimContinuation<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_claim_continuation", message: "approval continuation claim completed", meta: { operation: "claim_continuation", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_claim_continuation", message: "approval continuation claim failed", meta: operationErrorMeta("claim_continuation", error) })
    throw error
  }
}

function observeCompleteContinuation<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_complete_continuation", message: "approval continuation completion completed", meta: { operation: "complete_continuation", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_complete_continuation", message: "approval continuation completion failed", meta: operationErrorMeta("complete_continuation", error) })
    throw error
  }
}

function observeMaterializeContinuation<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_materialize_continuation", message: "approval continuation materialization completed", meta: { operation: "materialize_continuation", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_materialize_continuation", message: "approval continuation materialization failed", meta: operationErrorMeta("materialize_continuation", error) })
    throw error
  }
}

function observeAttemptContinuation<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_attempt_continuation", message: "approval continuation attempt completed", meta: { operation: "attempt_continuation", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_attempt_continuation", message: "approval continuation attempt failed", meta: operationErrorMeta("attempt_continuation", error) })
    throw error
  }
}

function observeRead<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_read", message: "approval store read completed", meta: { operation: "read", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_read", message: "approval store read failed", meta: operationErrorMeta("read", error) })
    throw error
  }
}

function observeListPreparing<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_list_preparing", message: "preparing approval listing completed", meta: { operation: "list_preparing", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_list_preparing", message: "preparing approval listing failed", meta: operationErrorMeta("list_preparing", error) })
    throw error
  }
}

function observeRecoverPreparing<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_recover_preparing", message: "preparing approval recovery completed", meta: { operation: "recover_preparing", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_recover_preparing", message: "preparing approval recovery failed", meta: operationErrorMeta("recover_preparing", error) })
    throw error
  }
}

function observeClose<T>(operation: () => T): T {
  try {
    const result = operation()
    emitNervesEvent({ component: "heart", event: "approval.store_close", message: "approval store close completed", meta: { operation: "close", outcome: "success" } })
    return result
  } catch (error) {
    emitNervesEvent({ level: "error", component: "heart", event: "approval.store_close", message: "approval store close failed", meta: operationErrorMeta("close", error) })
    throw error
  }
}

export function openApprovalStore(options: ApprovalStoreOptions): ApprovalStore {
  fs.mkdirSync(path.dirname(options.databasePath), { recursive: true })
  const database = openDatabase(options.databasePath)
  database.pragma("journal_mode = WAL")
  database.pragma("busy_timeout = 5000")
  database.exec(`
    CREATE TABLE IF NOT EXISTS approval_actions (
      approval_id TEXT PRIMARY KEY,
      state TEXT NOT NULL,
      epoch INTEGER NOT NULL,
      record_json TEXT NOT NULL
    )
    ;
    CREATE TABLE IF NOT EXISTS approval_continuations (
      approval_id TEXT PRIMARY KEY,
      owner_id TEXT NOT NULL,
      owner_pid INTEGER NOT NULL,
      epoch INTEGER NOT NULL,
      state TEXT NOT NULL,
      claimed_at TEXT NOT NULL,
      materialized_at TEXT,
      attempted_at TEXT,
      continued_at TEXT
    )
    ;
    CREATE TABLE IF NOT EXISTS approval_acceptance_scenarios (
      approval_id TEXT PRIMARY KEY,
      scenario_handle_digest TEXT NOT NULL,
      FOREIGN KEY (approval_id) REFERENCES approval_actions(approval_id)
    )
    ;
    CREATE INDEX IF NOT EXISTS approval_acceptance_scenario_digest
      ON approval_acceptance_scenarios (scenario_handle_digest)
  `)
  const now = options.now ?? (() => new Date())
  const randomUUID = options.randomUUID ?? createRandomUUID
  const randomBytes = options.randomBytes ?? createRandomBytes

  const rawRead = (approvalId: string): ApprovalRecord | null => {
    const row = database.prepare("SELECT record_json FROM approval_actions WHERE approval_id = ?")
      .get(approvalId) as { record_json: string } | undefined
    if (!row) return null
    try {
      return parseApprovalRecord(JSON.parse(row.record_json))
    } catch (error) {
      if (error instanceof ApprovalStoreError) throw error
      fail("corrupt_record")
    }
  }

  const insert = (record: ApprovalRecord, scenarioHandleDigest?: string): void => {
    const transaction = database.transaction(() => {
      database.prepare("INSERT INTO approval_actions (approval_id, state, epoch, record_json) VALUES (?, ?, ?, ?)")
        .run(record.approvalId, record.state, record.epoch, JSON.stringify(record))
      if (scenarioHandleDigest) database.prepare("INSERT INTO approval_acceptance_scenarios (approval_id, scenario_handle_digest) VALUES (?, ?)")
        .run(record.approvalId, scenarioHandleDigest)
    })
    transaction()
    if (scenarioHandleDigest) emitNervesEvent({ component: "heart", event: "approval.acceptance_transition", message: "acceptance-bound approval transitioned", meta: { approvalId: record.approvalId, scenarioHandleDigest, toolName: record.toolName, argumentDigest: record.argumentDigest, state: record.state } })
  }

  const acceptanceDigest = (approvalId: string): string | null => {
    const row = database.prepare("SELECT scenario_handle_digest FROM approval_acceptance_scenarios WHERE approval_id = ?")
      .get(approvalId) as { scenario_handle_digest: string } | undefined
    return row?.scenario_handle_digest ?? null
  }

  const cas = (previous: ApprovalRecord, next: ApprovalRecord): ApprovalRecord => {
    const changed = database.prepare(`
      UPDATE approval_actions SET state = ?, epoch = ?, record_json = ?
      WHERE approval_id = ? AND state = ? AND epoch = ? AND record_json = ?
    `).run(next.state, next.epoch, JSON.stringify(next), previous.approvalId, previous.state, previous.epoch, JSON.stringify(previous))
    if (changed.changes !== 1) fail("transition_conflict")
    const scenarioHandleDigest = acceptanceDigest(next.approvalId)
    if (scenarioHandleDigest) emitNervesEvent({ component: "heart", event: "approval.acceptance_transition", message: "acceptance-bound approval transitioned", meta: { approvalId: next.approvalId, scenarioHandleDigest, toolName: next.toolName, argumentDigest: next.argumentDigest, state: next.state } })
    return structuredClone(next)
  }

  const requireRecord = (approvalId: string): ApprovalRecord => rawRead(approvalId) ?? fail("approval_not_found")
  const timestamp = (): string => now().toISOString()
  type ContinuationRow = {
    owner_id: string
    owner_pid: number
    epoch: number
    state: ApprovalContinuationRecord["continuationState"]
    claimed_at: string
    materialized_at: string | null
    attempted_at: string | null
    continued_at: string | null
  }
  const readContinuationRow = (approvalId: string): ContinuationRow => database.prepare(`
    SELECT owner_id, owner_pid, epoch, state, claimed_at, materialized_at, attempted_at, continued_at
    FROM approval_continuations WHERE approval_id = ?
  `).get(approvalId) as ContinuationRow
  const combineContinuation = (approval: ApprovalRecord, row: ContinuationRow): ApprovalRecord & ApprovalContinuationRecord => ({
    ...approval,
    continuationOwnerId: row.owner_id,
    continuationOwnerPid: row.owner_pid,
    continuationEpoch: row.epoch,
    continuationState: row.state,
    continuationClaimedAt: row.claimed_at,
    continuationMaterializedAt: row.materialized_at,
    continuationAttemptedAt: row.attempted_at,
    continuedAt: row.continued_at,
  })
  const transitionContinuation = (
    input: { approvalId: string; ownerId: string; epoch: number },
    from: ApprovalContinuationRecord["continuationState"],
    to: ApprovalContinuationRecord["continuationState"],
    timestampColumn: "materialized_at" | "attempted_at",
  ): ApprovalRecord & ApprovalContinuationRecord => {
    const approval = requireRecord(input.approvalId)
    const changed = database.prepare(`
      UPDATE approval_continuations SET state = ?, ${timestampColumn} = ?
      WHERE approval_id = ? AND owner_id = ? AND epoch = ? AND state = ?
    `).run(to, timestamp(), input.approvalId, input.ownerId, input.epoch, from)
    if (changed.changes !== 1) fail(`continuation_${to}_not_eligible`)
    const scenarioHandleDigest = acceptanceDigest(input.approvalId)
    if (scenarioHandleDigest) emitNervesEvent({ component: "heart", event: "approval.acceptance_continuation_transition", message: "acceptance-bound approval continuation transitioned", meta: { approvalId: approval.approvalId, scenarioHandleDigest, toolName: approval.toolName, argumentDigest: approval.argumentDigest, state: to } })
    return combineContinuation(approval, readContinuationRow(input.approvalId))
  }

  return {
    prepare(input) {
      return observePrepare(() => {
        assertPrepareInput(input)
        const approvalId = randomUUID()
        if (!UUID.test(approvalId)) fail("invalid_approval_id")
        const tokenBytes = randomBytes(32)
        if (tokenBytes.length !== 32) fail("invalid_token_entropy")
        const decisionToken = tokenBytes.toString("base64url")
        const createdAt = timestamp()
        const record: ApprovalRecord = {
          approvalId,
          state: "preparing",
          toolCallId: input.toolCallId,
          toolName: input.toolName,
          arguments: structuredClone(input.arguments),
          argumentDigest: canonicalApprovalArguments(input.arguments).digest,
          schemaDigest: input.schemaDigest,
          toolDigest: input.toolDigest,
          policyDigest: input.policyDigest,
          policyId: input.policyId,
          sessionKey: input.sessionKey,
          sessionPath: input.sessionPath,
          baseSessionRevision: input.baseSessionRevision,
          suspendedSessionRevision: null,
          checkpointDigest: input.checkpointDigest,
          requesterId: input.requesterId,
          transport: input.transport,
          transportUserId: input.transportUserId,
          transportChatId: input.transportChatId,
          transportMessageId: null,
          decisionTokenDigest: sha256(decisionToken),
          expiresAt: input.expiresAt,
          createdAt,
          updatedAt: createdAt,
          ownerId: null,
          epoch: 0,
          attemptedAt: null,
          result: null,
          reason: null,
          frozenAssistantMessage: structuredClone(input.frozenAssistantMessage),
          ...(input.ownerBinding ? { ownerBinding: structuredClone(input.ownerBinding) } : {}),
        }
        if (input.scenarioHandleDigest !== undefined) assertHash(input.scenarioHandleDigest, "invalid_proposal")
        insert(parseApprovalRecord(record), input.scenarioHandleDigest)
        return { record: structuredClone(record), decisionToken }
      })
    },

    activate(input) {
      return observeActivate(() => {
        const previous = requireRecord(input.approvalId)
        if (previous.state !== "preparing" || input.checkpointDigest !== previous.checkpointDigest) fail("invalid_activation")
        assertHash(input.suspendedSessionRevision, "invalid_activation")
        return cas(previous, { ...previous, state: "awaiting_prompt_binding", suspendedSessionRevision: input.suspendedSessionRevision, updatedAt: timestamp() })
      })
    },

    bindPrompt(input) {
      return observeBindPrompt(() => {
        const previous = requireRecord(input.approvalId)
        if (previous.state !== "awaiting_prompt_binding" || input.transport !== previous.transport
          || input.transportChatId !== previous.transportChatId || !isNonEmpty(input.transportMessageId)
          || (input.expiresAt !== undefined && !isTimestamp(input.expiresAt))) fail("invalid_prompt_binding")
        return cas(previous, { ...previous, state: "proposed", transportMessageId: input.transportMessageId, expiresAt: input.expiresAt ?? previous.expiresAt, updatedAt: timestamp() })
      })
    },

    abandonPromptBinding(input) {
      return observeAbandonBeforeAttempt(() => {
        const previous = requireRecord(input.approvalId)
        if (previous.state === "abandoned_before_attempt" && previous.ownerId === null
          && previous.epoch === 0 && previous.reason === input.reason) return previous
        if (previous.state !== "awaiting_prompt_binding" || !isNonEmpty(input.reason)) fail("prompt_abandon_not_eligible")
        return cas(previous, {
          ...previous,
          state: "abandoned_before_attempt",
          reason: input.reason,
          updatedAt: timestamp(),
        })
      })
    },

    decide(input) {
      return observeDecide(() => {
        const previous = requireRecord(input.approvalId)
        const decisionAt = input.decisionAt ?? now().getTime()
        if (!Number.isSafeInteger(decisionAt)) fail("invalid_decision_time")
        if (!sameDecisionBinding(previous, input)) fail("decision_binding_mismatch")
        if (previous.state === "denied" && input.decision === "deny") return previous
        if (previous.state !== "proposed") fail("decision_not_eligible")
        if (decisionAt >= Date.parse(previous.expiresAt)) {
          return cas(previous, { ...previous, state: "expired", updatedAt: timestamp() })
        }
        if (input.decision === "deny") {
          return cas(previous, { ...previous, state: "denied", updatedAt: timestamp() })
        }
        if (input.decision === "abandon") {
          // Without the question it was bound to, the record is one that older releases can read too.
          return cas(previous, { ...previous, state: "abandoned_before_attempt", transportMessageId: null, reason: "frontend approval interrupted", updatedAt: timestamp() })
        }
        if (input.decision !== "approve") fail("invalid_decision")
        if (!isNonEmpty(input.ownerId)) fail("invalid_owner")
        options.hooks?.beforeClaimCas?.()
        if ((input.decisionAt ?? now().getTime()) >= Date.parse(previous.expiresAt)) {
          return cas(previous, { ...previous, state: "expired", updatedAt: timestamp() })
        }
        return cas(previous, { ...previous, state: "claimed", ownerId: input.ownerId, epoch: previous.epoch + 1, updatedAt: timestamp() })
      })
    },

    decideRelayed(input) {
      return observeDecideRelayed(() => {
        if ((input as { decision: unknown }).decision !== "deny") fail("relay_decision_not_allowed")
        if (!isNonEmpty(input.senderDid) || !isNonEmpty(input.envelopeBindingId)) fail("invalid_relay_decision")
        const previous = requireRecord(input.approvalId)
        const decisionAt = now().getTime()
        if (!tokenMatches(input.decisionToken, previous.decisionTokenDigest)) fail("decision_binding_mismatch")
        if (previous.state === "denied" && previous.relayDecision?.envelopeBindingId === input.envelopeBindingId
          && previous.relayDecision.senderDid === input.senderDid) return previous
        if (previous.state !== "proposed") fail("decision_not_eligible")
        if (decisionAt >= Date.parse(previous.expiresAt)) {
          return cas(previous, { ...previous, state: "expired", updatedAt: timestamp() })
        }
        const relayDecision: ApprovalRelayDecision = {
          actor: "owner-via-relay", senderDid: input.senderDid, envelopeBindingId: input.envelopeBindingId, decidedAt: timestamp(),
        }
        return cas(previous, { ...previous, state: "denied", relayDecision, updatedAt: timestamp() })
      })
    },

    expire(input) {
      return observeExpire(() => {
        const previous = requireRecord(input.approvalId)
        if (previous.state === "expired") return previous
        if ((previous.state !== "proposed" && previous.state !== "awaiting_prompt_binding")
          || now().getTime() < Date.parse(previous.expiresAt)) fail("expiry_not_eligible")
        return cas(previous, { ...previous, state: "expired", updatedAt: timestamp() })
      })
    },

    markAttempted(input) {
      return observeMarkAttempted(() => {
        const previous = requireRecord(input.approvalId)
        if (previous.state !== "claimed" || previous.ownerId !== input.ownerId || previous.epoch !== input.epoch) fail("attempt_not_eligible")
        options.hooks?.beforeAttemptCas?.()
        return cas(previous, { ...previous, state: "attempted", attemptedAt: timestamp(), updatedAt: timestamp() })
      })
    },

    terminalizeBeforeAttempt(input) {
      return observeTerminalizeBeforeAttempt(() => {
        const previous = requireRecord(input.approvalId)
        if (previous.state !== "claimed" || previous.ownerId !== input.ownerId || previous.epoch !== input.epoch
          || (input.state !== "drifted" && input.state !== "session_head_changed") || !isNonEmpty(input.reason)) {
          fail("pre_attempt_terminalization_not_eligible")
        }
        return cas(previous, { ...previous, state: input.state, reason: input.reason, updatedAt: timestamp() })
      })
    },

    abandonBeforeAttempt(input) {
      return observeAbandonBeforeAttempt(() => {
        const previous = requireRecord(input.approvalId)
        if (previous.state === "abandoned_before_attempt" && previous.ownerId === input.ownerId
          && previous.epoch === input.epoch && previous.reason === input.reason) return previous
        if (previous.state !== "claimed" || previous.ownerId !== input.ownerId || previous.epoch !== input.epoch
          || !isNonEmpty(input.reason)) fail("abandon_not_eligible")
        return cas(previous, { ...previous, state: "abandoned_before_attempt", reason: input.reason, updatedAt: timestamp() })
      })
    },

    complete(input) {
      return observeComplete(() => {
        const previous = requireRecord(input.approvalId)
        if (ATTEMPT_TERMINALS.has(previous.state)) {
          if (previous.state === input.state && previous.ownerId === input.ownerId && previous.epoch === input.epoch
            && previous.result === input.result) return previous
          fail("completion_conflict")
        }
        if (previous.state !== "attempted" || previous.ownerId !== input.ownerId || previous.epoch !== input.epoch
          || !ATTEMPT_TERMINALS.has(input.state) || !isNonEmpty(input.result)) fail("completion_not_eligible")
        return cas(previous, { ...previous, state: input.state, result: input.result, updatedAt: timestamp() })
      })
    },

    listPreparing() {
      return observeListPreparing(() => {
        const rows = database.prepare("SELECT record_json FROM approval_actions WHERE state = ? ORDER BY approval_id")
          .all("preparing") as { record_json: string }[]
        return rows.map((row) => {
          try {
            return parseApprovalRecord(JSON.parse(row.record_json))
          } catch (error) {
            if (error instanceof ApprovalStoreError) throw error
            return fail("corrupt_record")
          }
        })
      })
    },

    recoverPreparing(input) {
      return observeRecoverPreparing(() => {
        const previous = requireRecord(input.approvalId)
        if (!isNonEmpty(input.reason)) fail("recovery_not_eligible")
        if (previous.state === input.state && previous.ownerId === null && previous.epoch === 0
          && previous.attemptedAt === null && previous.reason === input.reason) return previous
        if (previous.state !== "preparing") fail("recovery_not_eligible")
        return cas(previous, { ...previous, state: input.state, reason: input.reason, updatedAt: timestamp() })
      })
    },

    claimContinuation(input) {
      return observeClaimContinuation(() => {
        if (!isNonEmpty(input.ownerId)) fail("invalid_continuation_owner")
        const approval = requireRecord(input.approvalId)
        if (!["succeeded", "failed", "denied", "expired", "drifted", "session_head_changed", "abandoned_before_attempt", "attempted_indeterminate"].includes(approval.state)) {
          fail("continuation_not_eligible")
        }
        const ownerPid = input.ownerPid ?? process.pid
        const claimedAt = timestamp()
        const inserted = database.prepare(`
          INSERT OR IGNORE INTO approval_continuations
            (approval_id, owner_id, owner_pid, epoch, state, claimed_at, materialized_at, attempted_at, continued_at)
          VALUES (?, ?, ?, 1, 'claimed', ?, NULL, NULL, NULL)
        `).run(input.approvalId, input.ownerId, ownerPid, claimedAt)
        let row = readContinuationRow(input.approvalId)
        let claimed = inserted.changes === 1
        let interruptedAfterAttempt = false
        if (!claimed && (row.state === "claimed" || row.state === "materialized") && !processIsAlive(row.owner_pid)) {
          const reclaimed = database.prepare(`
            UPDATE approval_continuations
            SET owner_id = ?, owner_pid = ?, epoch = epoch + 1, claimed_at = ?
            WHERE approval_id = ? AND owner_id = ? AND owner_pid = ? AND epoch = ? AND state = ?
          `).run(input.ownerId, ownerPid, claimedAt, input.approvalId, row.owner_id, row.owner_pid, row.epoch, row.state)
          claimed = reclaimed.changes === 1
          row = readContinuationRow(input.approvalId)
        }
        if (!claimed && row.state === "attempted" && !processIsAlive(row.owner_pid)) {
          const terminalized = database.prepare(`
            UPDATE approval_continuations
            SET owner_id = ?, owner_pid = ?, epoch = epoch + 1, state = 'completed', claimed_at = ?, continued_at = ?
            WHERE approval_id = ? AND owner_id = ? AND owner_pid = ? AND epoch = ? AND state = 'attempted'
          `).run(input.ownerId, ownerPid, claimedAt, claimedAt, input.approvalId, row.owner_id, row.owner_pid, row.epoch)
          interruptedAfterAttempt = terminalized.changes === 1
          row = readContinuationRow(input.approvalId)
        }
        const scenarioHandleDigest = acceptanceDigest(input.approvalId)
        if (scenarioHandleDigest) emitNervesEvent({ component: "heart", event: "approval.acceptance_continuation_transition", message: "acceptance-bound approval continuation transitioned", meta: { approvalId: approval.approvalId, scenarioHandleDigest, toolName: approval.toolName, argumentDigest: approval.argumentDigest, state: row.state } })
        return {
          claimed,
          interruptedAfterAttempt,
          record: combineContinuation(approval, row),
        }
      })
    },

    markContinuationMaterialized(input) {
      return observeMaterializeContinuation(() => transitionContinuation(input, "claimed", "materialized", "materialized_at"))
    },

    markContinuationAttempted(input) {
      return observeAttemptContinuation(() => transitionContinuation(input, "materialized", "attempted", "attempted_at"))
    },

    completeContinuation(input) {
      return observeCompleteContinuation(() => {
        const approval = requireRecord(input.approvalId)
        const completedAt = timestamp()
        const changed = database.prepare(`
          UPDATE approval_continuations SET state = 'completed', continued_at = ?
          WHERE approval_id = ? AND owner_id = ? AND epoch = ?
            AND state IN ('materialized', 'attempted') AND continued_at IS NULL
        `).run(completedAt, input.approvalId, input.ownerId, input.epoch)
        if (changed.changes !== 1) fail("continuation_completion_not_eligible")
        const scenarioHandleDigest = acceptanceDigest(input.approvalId)
        if (scenarioHandleDigest) emitNervesEvent({ component: "heart", event: "approval.acceptance_continuation_transition", message: "acceptance-bound approval continuation transitioned", meta: { approvalId: approval.approvalId, scenarioHandleDigest, toolName: approval.toolName, argumentDigest: approval.argumentDigest, state: "completed" } })
        return combineContinuation(approval, readContinuationRow(input.approvalId))
      })
    },

    read(approvalId) { return observeRead(() => rawRead(approvalId)) },
    readByScenarioHandleDigest(scenarioHandleDigest) {
      assertHash(scenarioHandleDigest, "invalid_scenario_handle_digest")
      const rows = database.prepare(`
        SELECT a.record_json
        FROM approval_actions a
        INNER JOIN approval_acceptance_scenarios s ON s.approval_id = a.approval_id
        WHERE s.scenario_handle_digest = ?
        ORDER BY a.approval_id
      `).all(scenarioHandleDigest) as Array<{ record_json: string }>
      return rows.map((row) => parseApprovalRecord(JSON.parse(row.record_json) as unknown))
    },
    listTelegramIdentitySubjects() {
      const subjects = new Set<string>()
      const add = (value: string): void => {
        if (/^tg_[A-Za-z0-9_-]{43}$/u.test(value)) subjects.add(value)
      }
      const rows = database.prepare("SELECT record_json FROM approval_actions ORDER BY approval_id")
        .all() as Array<{ record_json: string }>
      for (const row of rows) {
        const record = parseApprovalRecord(JSON.parse(row.record_json))
        if (record.transport !== "telegram") continue
        add(record.requesterId)
        add(record.transportUserId)
        add(record.transportChatId)
        if (record.sessionKey.startsWith("telegram:")) add(record.sessionKey.slice("telegram:".length))
        for (const match of record.sessionPath.matchAll(/tg_[A-Za-z0-9_-]{43}/gu)) add(match[0])
      }
      return [...subjects].sort()
    },
    migrateTelegramIdentity(input) {
      if (!isNonEmpty(input.legacyUserId) || !isNonEmpty(input.legacyChatId) || !/^tg_[A-Za-z0-9_-]{43}$/u.test(input.subject)) {
        fail("invalid_telegram_identity_migration")
      }
      const rows = database.prepare("SELECT approval_id, record_json FROM approval_actions ORDER BY approval_id")
        .all() as Array<{ approval_id: string; record_json: string }>
      const migrate = database.transaction(() => {
        let migrated = 0
        for (const row of rows) {
          const previous = parseApprovalRecord(JSON.parse(row.record_json))
          if (previous.transport !== "telegram") continue
          const next: ApprovalRecord = {
            ...previous,
            sessionKey: previous.sessionKey === `telegram:${input.legacyChatId}` ? `telegram:${input.subject}` : previous.sessionKey,
            sessionPath: previous.sessionPath
              .replace(`telegram-user:${input.legacyUserId}`, `telegram-user:${input.subject}`)
              .replace(`telegram_${input.legacyChatId}.json`, `telegram_${input.subject}.json`),
            requesterId: previous.requesterId === input.legacyUserId ? input.subject : previous.requesterId,
            transportUserId: previous.transportUserId === input.legacyUserId ? input.subject : previous.transportUserId,
            transportChatId: previous.transportChatId === input.legacyChatId ? input.subject : previous.transportChatId,
            transportMessageId: previous.transportMessageId && !previous.transportMessageId.startsWith("tgm_")
              ? `tgm_${createHmac("sha256", input.subject).update(`message:${previous.transportMessageId}`, "utf8").digest("base64url")}`
              : previous.transportMessageId,
          }
          const nextJson = JSON.stringify(parseApprovalRecord(next))
          if (nextJson === row.record_json) continue
          const changed = database.prepare("UPDATE approval_actions SET record_json = ? WHERE approval_id = ? AND record_json = ?")
            .run(nextJson, row.approval_id, row.record_json)
          if (changed.changes !== 1) fail("telegram_identity_migration_conflict")
          migrated += 1
        }
        return migrated
      })
      const migrated = migrate()
      if (migrated > 0) database.exec("VACUUM")
      return migrated
    },
    close() {
      return observeClose(() => {
        options.hooks?.beforeClose?.()
        database.close()
      })
    },
  }
}

export interface ApprovalAcceptanceProjection {
  approval: ApprovalRecord
  continuation: ApprovalContinuationRecord | null
}

export function readApprovalsByScenarioHandleDigest(databasePath: string, scenarioHandleDigest: string): ApprovalAcceptanceProjection[] {
  assertHash(scenarioHandleDigest, "invalid_scenario_handle_digest")
  const database = openDatabase(databasePath, { readonly: true, fileMustExist: true })
  try {
    const rows = database.prepare(`
      SELECT a.record_json, c.owner_id, c.owner_pid, c.epoch AS continuation_epoch, c.state AS continuation_state,
        c.claimed_at, c.materialized_at, c.attempted_at AS continuation_attempted_at, c.continued_at
      FROM approval_actions a
      INNER JOIN approval_acceptance_scenarios s ON s.approval_id = a.approval_id
      LEFT JOIN approval_continuations c ON c.approval_id = a.approval_id
      WHERE s.scenario_handle_digest = ?
      ORDER BY a.approval_id
    `).all(scenarioHandleDigest) as Array<{ record_json: string; owner_id: string | null; owner_pid: number | null; continuation_epoch: number | null; continuation_state: ApprovalContinuationRecord["continuationState"] | null; claimed_at: string | null; materialized_at: string | null; continuation_attempted_at: string | null; continued_at: string | null }>
    return rows.map((row) => ({
      approval: parseApprovalRecord(JSON.parse(row.record_json) as unknown),
      continuation: row.continuation_state === null ? null : {
        continuationOwnerId: row.owner_id!, continuationOwnerPid: row.owner_pid!, continuationEpoch: row.continuation_epoch!,
        continuationState: row.continuation_state, continuationClaimedAt: row.claimed_at!, continuationMaterializedAt: row.materialized_at,
        continuationAttemptedAt: row.continuation_attempted_at, continuedAt: row.continued_at,
      },
    }))
  } finally {
    database.close()
  }
}
