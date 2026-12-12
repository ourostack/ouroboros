import { createHash, randomUUID } from "node:crypto"
import { emitNervesEvent } from "../nerves/runtime"
import type {
  EncryptedPayload,
  MailDecisionAction,
  MailDecisionActor,
  MailDecisionRecord,
  MailPlacement,
  MailScreenerCandidate,
  MailScreenerCandidateStatus,
  ResolvedMailAddress,
  StoredMailMessage,
  StoredMailMessageEncrypted,
} from "./core"

export const ALL_MAIL_PLACEMENTS: readonly MailPlacement[] = [
  "imbox",
  "screener",
  "discarded",
  "quarantine",
  "draft",
  "sent",
]

export type MailMutationTransactionStage =
  | "decision-pending"
  | "decision-written"
  | "placement-pending"
  | "placement-written"

export interface MailPlacementRecord {
  schemaVersion: 1
  messageId: string
  agentId: string
  placement: MailPlacement
  revision: number
  updatedAt: string
  txId?: string
  decisionId?: string
}

export interface MailIngestTransactionRecord {
  schemaVersion: 1
  txId: string
  kind: "ingest"
  agentId: string
  messageId: string
  rawObject: string
  rawSha256: string
  rawSize: number
  initialPlacement: MailPlacement
  candidate?: MailScreenerCandidate
  updatedAt: string
}

export interface MailMutationTransactionRecord {
  schemaVersion: 1
  txId: string
  kind: "decision" | "placement"
  stage: MailMutationTransactionStage
  agentId: string
  messageId: string
  baseRevision: number
  targetPlacement: MailPlacement
  targetRevision?: number
  targetCandidateStatus?: MailScreenerCandidateStatus
  decision?: MailDecisionRecord
  updatedAt: string
}

export interface ApplyMailDecisionTransactionInput {
  agentId: string
  messageId: string
  action: MailDecisionAction
  actor: MailDecisionActor
  reason: string
  friendId?: string
  now?: Date
  decisionId?: string
}

export interface MailMessageRecoveryOptions {
  privateKeys?: Record<string, string>
}

export interface MailMessageRecoveryResult {
  messageId: string
  recovered: boolean
  message: StoredMailMessageEncrypted | null
  placement?: MailPlacement
  placementRevision?: number
}

export interface PendingTransactionsRecoveryResult {
  scanned: number
  recovered: number
  messageIds: string[]
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.length > 0
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

function messageDestinationMatches(message: StoredMailMessage, resolved: ResolvedMailAddress): boolean {
  return message.agentId === resolved.agentId &&
    message.mailboxId === resolved.mailboxId &&
    message.recipient.toLowerCase() === resolved.address.toLowerCase()
}

export function isValidMailPlacement(value: unknown): value is MailPlacement {
  return typeof value === "string" && (ALL_MAIL_PLACEMENTS as readonly string[]).includes(value)
}

export function isEncryptedPayload(value: unknown): value is EncryptedPayload {
  if (!isRecord(value)) return false
  const payload = value as Partial<EncryptedPayload>
  return payload.algorithm === "RSA-OAEP-SHA256+A256GCM" &&
    isNonEmptyString(payload.keyId) &&
    isNonEmptyString(payload.wrappedKey) &&
    isNonEmptyString(payload.iv) &&
    isNonEmptyString(payload.authTag) &&
    isNonEmptyString(payload.ciphertext)
}

export function validateStoredEncryptedMessage(
  value: unknown,
  expectedId: string,
  label: "committed message" | "committed winner",
  resolved?: ResolvedMailAddress,
): StoredMailMessageEncrypted {
  if (!isRecord(value)) {
    throw new Error(`${label} ${expectedId} is invalid: expected an object`)
  }
  const message = value as Partial<StoredMailMessageEncrypted>
  if (message.schemaVersion !== 1 || message.id !== expectedId) {
    throw new Error(`${label} ${expectedId} is invalid: message identity does not match its committed path`)
  }
  if (!isNonEmptyString(message.agentId) || !isNonEmptyString(message.mailboxId) || !isNonEmptyString(message.recipient)) {
    throw new Error(`${label} ${expectedId} is invalid: resolved destination metadata is incomplete`)
  }
  if (resolved && !messageDestinationMatches(message as StoredMailMessage, resolved)) {
    throw new Error(`${label} ${expectedId} belongs to a different resolved destination`)
  }
  if (message.compartmentKind !== "native" || !isValidMailPlacement(message.placement) || !isNonEmptyString(message.receivedAt)) {
    throw new Error(`${label} ${expectedId} is invalid: compartment, placement, or timestamp metadata is invalid`)
  }
  if (message.bodyForm !== "encrypted" || !isEncryptedPayload(message.privateEnvelope) || "private" in message) {
    throw new Error(`${label} ${expectedId} is invalid: committed body is not a coherent encrypted payload`)
  }
  const rawPrefix = `raw/${expectedId}.`
  const rawFingerprint = isNonEmptyString(message.rawObject) && message.rawObject.startsWith(rawPrefix) && message.rawObject.endsWith(".json")
    ? message.rawObject.slice(rawPrefix.length, -".json".length)
    : ""
  if (!/^[a-f0-9]{64}$/.test(rawFingerprint) ||
    !isNonEmptyString(message.rawSha256) || !/^[a-f0-9]{64}$/.test(message.rawSha256) ||
    typeof message.rawSize !== "number" || !Number.isSafeInteger(message.rawSize) || message.rawSize < 0) {
    throw new Error(`${label} ${expectedId} is invalid: encrypted raw metadata is incoherent`)
  }
  return message as StoredMailMessageEncrypted
}

export function verifyCommittedRawPayloadMatch(
  committed: Pick<StoredMailMessageEncrypted, "id" | "rawSha256" | "rawSize">,
  expected: Pick<StoredMailMessageEncrypted, "rawSha256" | "rawSize">,
  label: "committed message" | "committed winner",
): void {
  if (committed.rawSha256 === expected.rawSha256 && committed.rawSize === expected.rawSize) return
  emitNervesEvent({
    level: "error",
    component: "senses",
    event: "senses.mail_recovery_payload_mismatch",
    message: "committed mail message raw payload does not match incoming payload",
    meta: {
      id: committed.id,
      label,
      committedSha256: committed.rawSha256,
      expectedSha256: expected.rawSha256,
      committedSize: committed.rawSize,
      expectedSize: expected.rawSize,
    },
  })
  throw new Error(
    `${label} ${committed.id} raw payload mismatch: committed ${committed.rawSha256} (${committed.rawSize} bytes) does not match ${expected.rawSha256} (${expected.rawSize} bytes)`,
  )
}

export function verifyDecryptedRawMatchesCommitted(
  committed: Pick<StoredMailMessageEncrypted, "id" | "rawSha256" | "rawSize">,
  decryptedRaw: Buffer,
): void {
  const actualSha256 = createHash("sha256").update(decryptedRaw).digest("hex")
  const actualSize = decryptedRaw.byteLength
  verifyCommittedRawPayloadMatch(committed, { rawSha256: actualSha256, rawSize: actualSize }, "committed message")
}

export function parseMailPlacementRecord(value: unknown, expectedMessageId: string): MailPlacementRecord | null {
  if (!isRecord(value)) return null
  const record = value as Partial<MailPlacementRecord>
  if (
    record.schemaVersion !== 1 ||
    record.messageId !== expectedMessageId ||
    !isNonEmptyString(record.agentId) ||
    !isValidMailPlacement(record.placement) ||
    typeof record.revision !== "number" ||
    !Number.isSafeInteger(record.revision) ||
    record.revision < 1 ||
    !isNonEmptyString(record.updatedAt)
  ) {
    return null
  }
  return {
    schemaVersion: 1,
    messageId: record.messageId,
    agentId: record.agentId,
    placement: record.placement,
    revision: record.revision,
    updatedAt: record.updatedAt,
    ...(isNonEmptyString(record.txId) ? { txId: record.txId } : {}),
    ...(isNonEmptyString(record.decisionId) ? { decisionId: record.decisionId } : {}),
  }
}

export function parseMailIngestTransaction(value: unknown, expectedMessageId: string): MailIngestTransactionRecord | null {
  if (!isRecord(value)) return null
  const tx = value as Partial<MailIngestTransactionRecord>
  if (
    tx.schemaVersion !== 1 ||
    tx.kind !== "ingest" ||
    !isNonEmptyString(tx.txId) ||
    !isNonEmptyString(tx.agentId) ||
    tx.messageId !== expectedMessageId ||
    !isNonEmptyString(tx.rawObject) ||
    !isNonEmptyString(tx.rawSha256) ||
    typeof tx.rawSize !== "number" ||
    !Number.isSafeInteger(tx.rawSize) ||
    tx.rawSize < 0 ||
    !isValidMailPlacement(tx.initialPlacement) ||
    !isNonEmptyString(tx.updatedAt)
  ) {
    return null
  }
  return tx as MailIngestTransactionRecord
}

function isValidMutationStage(value: unknown): value is MailMutationTransactionStage {
  return value === "decision-pending" ||
    value === "decision-written" ||
    value === "placement-pending" ||
    value === "placement-written"
}

export function parseMailMutationTransaction(value: unknown, expectedMessageId: string): MailMutationTransactionRecord | null {
  if (!isRecord(value)) return null
  const tx = value as Partial<MailMutationTransactionRecord>
  if (
    tx.schemaVersion !== 1 ||
    (tx.kind !== "decision" && tx.kind !== "placement") ||
    !isValidMutationStage(tx.stage) ||
    !isNonEmptyString(tx.txId) ||
    !isNonEmptyString(tx.agentId) ||
    tx.messageId !== expectedMessageId ||
    typeof tx.baseRevision !== "number" ||
    !Number.isSafeInteger(tx.baseRevision) ||
    tx.baseRevision < 0 ||
    !isValidMailPlacement(tx.targetPlacement) ||
    !isNonEmptyString(tx.updatedAt)
  ) {
    return null
  }
  if (tx.kind === "decision" && (!isRecord(tx.decision) || tx.decision.messageId !== expectedMessageId)) {
    return null
  }
  return tx as MailMutationTransactionRecord
}

export function buildIngestTransactionRecord(input: {
  message: StoredMailMessageEncrypted
  candidate?: MailScreenerCandidate
  updatedAt: string
}): MailIngestTransactionRecord {
  const tx: MailIngestTransactionRecord = {
    schemaVersion: 1,
    txId: `tx_ingest_${randomUUID()}`,
    kind: "ingest",
    agentId: input.message.agentId,
    messageId: input.message.id,
    rawObject: input.message.rawObject,
    rawSha256: input.message.rawSha256,
    rawSize: input.message.rawSize,
    initialPlacement: input.message.placement,
    ...(input.candidate ? { candidate: input.candidate } : {}),
    updatedAt: input.updatedAt,
  }
  emitNervesEvent({
    component: "senses",
    event: "senses.mail_transaction_created",
    message: "mail ingest transaction created",
    meta: { txId: tx.txId, kind: tx.kind, agentId: tx.agentId, messageId: tx.messageId },
  })
  return tx
}

export function buildDecisionTransactionRecord(input: {
  decision: MailDecisionRecord
  baseRevision: number
  targetCandidateStatus: MailScreenerCandidateStatus
  updatedAt: string
}): MailMutationTransactionRecord {
  const tx: MailMutationTransactionRecord = {
    schemaVersion: 1,
    txId: `tx_decision_${randomUUID()}`,
    kind: "decision",
    stage: "decision-pending",
    agentId: input.decision.agentId,
    messageId: input.decision.messageId,
    baseRevision: input.baseRevision,
    targetPlacement: input.decision.nextPlacement,
    targetCandidateStatus: input.targetCandidateStatus,
    decision: input.decision,
    updatedAt: input.updatedAt,
  }
  emitNervesEvent({
    component: "senses",
    event: "senses.mail_transaction_created",
    message: "mail decision transaction created",
    meta: { txId: tx.txId, kind: tx.kind, agentId: tx.agentId, messageId: tx.messageId, decisionId: input.decision.id },
  })
  return tx
}

export function buildPlacementTransactionRecord(input: {
  agentId: string
  messageId: string
  baseRevision: number
  targetPlacement: MailPlacement
  updatedAt: string
}): MailMutationTransactionRecord {
  const tx: MailMutationTransactionRecord = {
    schemaVersion: 1,
    txId: `tx_placement_${randomUUID()}`,
    kind: "placement",
    stage: "placement-pending",
    agentId: input.agentId,
    messageId: input.messageId,
    baseRevision: input.baseRevision,
    targetPlacement: input.targetPlacement,
    updatedAt: input.updatedAt,
  }
  emitNervesEvent({
    component: "senses",
    event: "senses.mail_transaction_created",
    message: "mail placement transaction created",
    meta: { txId: tx.txId, kind: tx.kind, agentId: tx.agentId, messageId: tx.messageId, targetPlacement: tx.targetPlacement },
  })
  return tx
}

function stableActorKey(actor: MailDecisionActor): string {
  return JSON.stringify({
    kind: actor.kind,
    agentId: actor.agentId ?? null,
    friendId: actor.friendId ?? null,
    trustLevel: actor.trustLevel ?? null,
    channel: actor.channel ?? null,
    sessionId: actor.sessionId ?? null,
  })
}

export function decisionIntentMatches(
  existing: MailDecisionRecord,
  input: ApplyMailDecisionTransactionInput,
): boolean {
  if (input.decisionId !== undefined && existing.id === input.decisionId) {
    return existing.agentId === input.agentId && existing.messageId === input.messageId
  }
  return existing.agentId === input.agentId &&
    existing.messageId === input.messageId &&
    existing.action === input.action &&
    existing.reason === input.reason &&
    existing.friendId === input.friendId &&
    stableActorKey(existing.actor) === stableActorKey(input.actor)
}
