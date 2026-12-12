import { BlobServiceClient } from "@azure/storage-blob"
import { createHash } from "node:crypto"
import { emitNervesEvent } from "../nerves/runtime"
import {
  buildEncryptedStoredMailMessage,
  decryptMailJson,
  decryptMailPayload,
  readDecryptedMailMessage,
  type DecryptedMailMessage,
  type EncryptedPayload,
  type MailClassification,
  type MailDecisionRecord,
  type MailEnvelopeInput,
  type MailIngestProvenance,
  type MailOutboundRecord,
  type MailPlacement,
  type PrivateMailEnvelope,
  type ResolvedMailAddress,
  type MailScreenerCandidate,
  type MailScreenerCandidateStatus,
  type StoredMailMessage,
  type StoredMailMessageEncrypted,
} from "./core"
import type { MailAccessLogEntry, MailAccessLogListing, MailListFilters, MailMessageIndexRecord, MailroomStore, MailScreenerCandidateFilters } from "./file-store"
import {
  ALL_MAIL_PLACEMENTS,
  buildDecisionTransactionRecord,
  buildIngestTransactionRecord,
  buildPlacementTransactionRecord,
  decisionIntentMatches,
  isEncryptedPayload,
  parseMailIngestTransaction,
  parseMailMutationTransaction,
  parseMailPlacementRecord,
  validateStoredEncryptedMessage,
  verifyCommittedRawPayloadMatch,
  verifyDecryptedRawMatchesCommitted,
  type ApplyMailDecisionTransactionInput,
  type MailIngestTransactionRecord,
  type MailMessageRecoveryOptions,
  type MailMessageRecoveryResult,
  type MailMutationTransactionRecord,
  type MailPlacementRecord,
  type PendingTransactionsRecoveryResult,
} from "./ingest-recovery"
import { mailDecisionCandidateStatus, mailDecisionPlacement } from "./policy"
import { syncMailSearchCacheMetadata, upsertMailSearchCacheDocument, type MailSearchCacheOptions } from "./search-cache"

export type {
  ApplyMailDecisionTransactionInput,
  MailIngestTransactionRecord,
  MailMessageRecoveryOptions,
  MailMessageRecoveryResult,
  MailMutationTransactionRecord,
  MailPlacementRecord,
  PendingTransactionsRecoveryResult,
}

const MESSAGE_INDEX_PREFIX = "message-index"
const MESSAGE_INDEX_SORT_MAX_MS = 9_999_999_999_999
const MESSAGE_INDEX_SORT_WIDTH = 13
const MESSAGE_INDEX_NO_SOURCE = "~"
// Bumped from 20s after real HEY-corpus validation revealed that
// real-world mail bodies (HTML-heavy booking confirmations, forwarded
// large messages) regularly exceed the original 20s ceiling. 60s with 2
// attempts = 120s max wait, which is closer to what Azure Blob actually
// needs for cold reads of a few-MB message body. Index reads still fit
// comfortably in this budget.
const DEFAULT_BLOB_OPERATION_TIMEOUT_MS = 60_000
const DEFAULT_BLOB_DOWNLOAD_ATTEMPTS = 2
const DEFAULT_MESSAGE_FETCH_CONCURRENCY = 20
const DEFAULT_MESSAGE_INDEX_BACKFILL_CONCURRENCY = 8
const MESSAGE_LIST_SCAN_CONCURRENCY = 32
// An encrypted raw object is uploaded before its message commits, so a young unreferenced object may be in flight.
const DEFAULT_ORPHAN_RAW_MIN_AGE_MS = 24 * 60 * 60 * 1000
const ENCRYPTED_RAW_OBJECT_PATTERN = /^raw\/([^/]+)\.[a-f0-9]{64}\.json$/
const TRANSACTION_BLOB_PATTERN = /^transactions\/([^/]+)\.(?:ingest|mutation)\.json$/
const MAX_PLACEMENT_CAS_ATTEMPTS = 5
const MAX_CONVERGENCE_PASSES = 4

export interface EncryptedRawSweepResult {
  scanned: number
  referenced: number
  orphaned: number
  deletable: number
  deleted: number
  skippedYoung: number
  dryRun: boolean
}

export interface AzureBlobMailroomStoreOptions {
  serviceClient: BlobServiceClient
  containerName: string
  mailSearchCache?: MailSearchCacheOptions
  blobOperationTimeoutMs?: number
  messageFetchConcurrency?: number
  backfillConcurrency?: number
}

export interface MailIndexRecordSnapshot {
  visibleMessageCount: number
  messageIndexFingerprint: string
  oldestReceivedAt?: string
  newestReceivedAt?: string
}

export interface HostedMailIndexAuthorityObservation {
  totalNameCount: number
  parsedRecordCount: number
  parseFailureCount: number
  duplicateIds: string[]
  records: MailMessageIndexRecord[]
  snapshot: MailIndexRecordSnapshot
}

export interface HostedMailIndexAuthorityReader {
  observeMessageIndexAuthority(agentId: string): Promise<HostedMailIndexAuthorityObservation>
}

interface DownloadBlobClientLike {
  name?: string
  exists(): Promise<boolean>
  downloadToBuffer(offset?: number, count?: number, options?: { abortSignal?: AbortSignal }): Promise<Buffer>
  getProperties?: (options?: { abortSignal?: AbortSignal }) => Promise<{ etag?: string; contentLength?: number }>
}

interface UploadBlobClientLike {
  name?: string
  uploadData(data: Buffer, options?: {
    abortSignal?: AbortSignal
    conditions?: { ifNoneMatch?: string; ifMatch?: string }
  }): Promise<unknown>
}

function compareNewestFirst(left: StoredMailMessage, right: StoredMailMessage): number {
  return Date.parse(right.receivedAt) - Date.parse(left.receivedAt)
}

function compareCandidatesNewestFirst(left: MailScreenerCandidate, right: MailScreenerCandidate): number {
  return Date.parse(right.lastSeenAt) - Date.parse(left.lastSeenAt)
}

function blobText(value: unknown): Buffer {
  return Buffer.from(`${JSON.stringify(value, null, 2)}\n`, "utf-8")
}

function applyOptionalLimit<T>(items: T[], limit: number | undefined): T[] {
  return typeof limit === "number" ? items.slice(0, limit) : items
}

function positiveInteger(value: number | undefined, fallback: number): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback
  const normalized = Math.floor(value)
  return normalized > 0 ? normalized : fallback
}

function blobClientName(blob: { name?: string }): string {
  return typeof blob.name === "string" && blob.name.trim().length > 0 ? blob.name : "<unknown-blob>"
}

function timeoutSignal(timeoutMs: number): { signal: AbortSignal; dispose(): void } {
  if (typeof AbortSignal.timeout === "function") {
    return {
      signal: AbortSignal.timeout(timeoutMs),
      dispose() {
        return undefined
      },
    }
  }
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(new Error(`The operation timed out after ${timeoutMs}ms`)), timeoutMs)
  return {
    signal: controller.signal,
    dispose() {
      clearTimeout(timer)
    },
  }
}

async function withBlobOperationTimeout<T>(timeoutMs: number, operation: (abortSignal: AbortSignal) => Promise<T>): Promise<T> {
  const timeout = timeoutSignal(timeoutMs)
  try {
    return await operation(timeout.signal)
  } finally {
    timeout.dispose()
  }
}

function normalizeBlobOperationError(action: "download" | "upload" | "list", blob: { name?: string }, timeoutMs: number, error: unknown): Error {
  const message = error instanceof Error ? error.message : String(error)
  if ((error instanceof Error && error.name === "AbortError") || message.toLowerCase().includes("aborted")) {
    return new Error(`${action} ${blobClientName(blob)} timed out after ${timeoutMs}ms`)
  }
  return new Error(`${action} ${blobClientName(blob)} failed: ${message}`)
}

function isRetryableBlobDownloadError(error: unknown): boolean {
  const message = (error instanceof Error ? error.message : String(error)).toLowerCase()
  return message.includes("timed out") ||
    message.includes("abort") ||
    message.includes("econnreset") ||
    message.includes("etimedout") ||
    message.includes("socket closed")
}

function isBlobNotFoundError(error: unknown): boolean {
  const maybeStatus = typeof error === "object" && error !== null && "statusCode" in error
    ? (error as { statusCode?: unknown }).statusCode
    : undefined
  if (maybeStatus === 404) return true
  const message = (error instanceof Error ? error.message : String(error)).toLowerCase()
  return message.includes("blobnotfound") ||
    message.includes("the specified blob does not exist") ||
    message.includes("missing blob")
}

function isPreconditionFailedError(error: unknown): boolean {
  return (error as { statusCode?: unknown } | null)?.statusCode === 412
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.length > 0
}

async function downloadJson<T>(blob: DownloadBlobClientLike, timeoutMs: number): Promise<T | null> {
  if (!await blob.exists()) return null
  let lastError: unknown = null
  for (let attempt = 1; attempt <= DEFAULT_BLOB_DOWNLOAD_ATTEMPTS; attempt += 1) {
    try {
      const buffer = await withBlobOperationTimeout(timeoutMs, (abortSignal) => {
        return blob.downloadToBuffer(undefined, undefined, { abortSignal })
      })
      return JSON.parse(buffer.toString("utf-8")) as T
    } catch (error) {
      lastError = error
      if (attempt >= DEFAULT_BLOB_DOWNLOAD_ATTEMPTS || !isRetryableBlobDownloadError(error)) break
    }
  }
  throw normalizeBlobOperationError("download", blob, timeoutMs, lastError)
}

async function downloadJsonWithEtag<T>(
  blob: DownloadBlobClientLike,
  timeoutMs: number,
): Promise<{ value: T | null; etag?: string }> {
  if (typeof blob.getProperties !== "function") {
    return { value: await downloadJson<T>(blob, timeoutMs) }
  }
  let etag: string | undefined
  try {
    const properties = await withBlobOperationTimeout(timeoutMs, (abortSignal) => blob.getProperties!({ abortSignal }))
    etag = properties.etag
  } catch (error) {
    if (isBlobNotFoundError(error)) return { value: null }
    throw normalizeBlobOperationError("download", blob, timeoutMs, error)
  }
  const value = await downloadJson<T>(blob, timeoutMs)
  return { value, etag }
}

async function downloadIndexedJson<T>(blob: DownloadBlobClientLike, timeoutMs: number): Promise<T | null> {
  let lastError: unknown = null
  for (let attempt = 1; attempt <= DEFAULT_BLOB_DOWNLOAD_ATTEMPTS; attempt += 1) {
    try {
      const buffer = await withBlobOperationTimeout(timeoutMs, (abortSignal) => {
        return blob.downloadToBuffer(undefined, undefined, { abortSignal })
      })
      return JSON.parse(buffer.toString("utf-8")) as T
    } catch (error) {
      if (isBlobNotFoundError(error)) return null
      lastError = error
      if (attempt >= DEFAULT_BLOB_DOWNLOAD_ATTEMPTS || !isRetryableBlobDownloadError(error)) break
    }
  }
  throw normalizeBlobOperationError("download", blob, timeoutMs, lastError)
}

async function uploadJson(blob: UploadBlobClientLike, value: unknown, timeoutMs: number): Promise<void> {
  try {
    await withBlobOperationTimeout(timeoutMs, (abortSignal) => {
      return blob.uploadData(blobText(value), { abortSignal })
    })
  } catch (error) {
    throw normalizeBlobOperationError("upload", blob, timeoutMs, error)
  }
}

async function mapWithConcurrency<T, R>(
  items: readonly T[],
  concurrency: number,
  worker: (item: T, index: number) => Promise<R>,
): Promise<R[]> {
  const results = new Array<R>(items.length)
  let nextIndex = 0
  const workerLoop = async () => {
    while (true) {
      const current = nextIndex
      nextIndex += 1
      if (current >= items.length) return
      results[current] = await worker(items[current]!, current)
    }
  }
  await Promise.all(
    Array.from({ length: Math.min(concurrency, items.length) }, async () => workerLoop()),
  )
  return results
}

function parseSortMs(receivedAt: string): number {
  const parsed = Date.parse(receivedAt)
  if (!Number.isFinite(parsed)) return 0
  return Math.max(0, Math.min(MESSAGE_INDEX_SORT_MAX_MS, parsed))
}

function messageIndexPrefix(agentId: string): string {
  return `${MESSAGE_INDEX_PREFIX}/${agentId}/`
}

function messageIndexBlobName(message: Pick<StoredMailMessage, "id" | "agentId" | "compartmentKind" | "placement" | "receivedAt">): string {
  const sortKey = String(MESSAGE_INDEX_SORT_MAX_MS - parseSortMs(message.receivedAt)).padStart(MESSAGE_INDEX_SORT_WIDTH, "0")
  return `${messageIndexPrefix(message.agentId)}${sortKey}__${message.compartmentKind}__${message.placement}__${MESSAGE_INDEX_NO_SOURCE}__${message.id}.json`
}

function messageIndexRecord(message: Pick<StoredMailMessage, "id" | "agentId" | "compartmentKind" | "placement" | "receivedAt">): MailMessageIndexRecord {
  return {
    schemaVersion: 1,
    id: message.id,
    agentId: message.agentId,
    compartmentKind: message.compartmentKind,
    placement: message.placement,
    receivedAt: message.receivedAt,
  }
}

function parseMessageIndexBlobName(name: string): MailMessageIndexRecord | null {
  if (!name.startsWith(`${MESSAGE_INDEX_PREFIX}/`) || !name.endsWith(".json")) return null
  const parts = name.split("/")
  if (parts.length !== 3) return null
  const agentId = parts[1]
  const stem = parts[2]!.slice(0, -5)
  const [sortKey, compartmentKind, placement, sourceToken, ...idParts] = stem.split("__")
  const id = idParts.join("__")
  if (!agentId || !sortKey || !compartmentKind || !placement || !sourceToken || !id) return null
  if (!/^\d{13}$/.test(sortKey)) return null
  // Only the agent's own (native) mail is listed; records from the retired delegated compartment stay unread.
  if (compartmentKind !== "native") return null
  if (!(["imbox", "screener", "discarded", "quarantine", "draft", "sent"] as const).includes(placement as MailPlacement)) return null
  const receivedAtMs = MESSAGE_INDEX_SORT_MAX_MS - Number(sortKey)
  return {
    schemaVersion: 1,
    id,
    agentId,
    compartmentKind,
    placement: placement as MailPlacement,
    receivedAt: new Date(receivedAtMs).toISOString(),
  }
}

function canonicalIndexRecord(record: MailMessageIndexRecord) {
  return {
    id: record.id,
    receivedAt: record.receivedAt,
    placement: record.placement,
    compartmentKind: record.compartmentKind,
  }
}

export function canonicalMailIndexRecordSnapshot(records: readonly MailMessageIndexRecord[]): MailIndexRecordSnapshot {
  const normalizedRecords = records
    .map(canonicalIndexRecord)
    .sort((left, right) => JSON.stringify(left).localeCompare(JSON.stringify(right)))
  const receivedTimes = records
    .map((record) => record.receivedAt)
    .sort((left, right) => Date.parse(left) - Date.parse(right))
  return {
    visibleMessageCount: records.length,
    messageIndexFingerprint: createHash("sha256").update(JSON.stringify(normalizedRecords)).digest("hex"),
    ...(receivedTimes[0] ? { oldestReceivedAt: receivedTimes[0] } : {}),
    ...(receivedTimes.at(-1) ? { newestReceivedAt: receivedTimes.at(-1) } : {}),
  }
}

function canonicalMailIndexRecordOrder(left: MailMessageIndexRecord, right: MailMessageIndexRecord): number {
  return JSON.stringify(canonicalIndexRecord(left)).localeCompare(JSON.stringify(canonicalIndexRecord(right)))
}

function nativeMessage(message: StoredMailMessage | null): StoredMailMessage | null {
  return message?.compartmentKind === "native" ? message : null
}

function messageMatchesFilters<T extends Pick<MailMessageIndexRecord, "agentId" | "placement" | "compartmentKind">>(message: T, filters: MailListFilters): boolean {
  return message.agentId === filters.agentId &&
    message.compartmentKind === "native" &&
    (filters.placement ? message.placement === filters.placement : true)
}

export class AzureBlobMailroomStore implements MailroomStore {
  private readonly serviceClient: BlobServiceClient
  private readonly containerName: string
  private readonly mailSearchCache: MailSearchCacheOptions | null
  private readonly blobOperationTimeoutMs: number
  private readonly messageFetchConcurrency: number
  private readonly backfillConcurrency: number
  private containerReady: Promise<void> | null = null

  constructor(options: AzureBlobMailroomStoreOptions) {
    this.serviceClient = options.serviceClient
    this.containerName = options.containerName
    this.mailSearchCache = options.mailSearchCache ?? null
    this.blobOperationTimeoutMs = positiveInteger(options.blobOperationTimeoutMs, DEFAULT_BLOB_OPERATION_TIMEOUT_MS)
    this.messageFetchConcurrency = positiveInteger(options.messageFetchConcurrency, DEFAULT_MESSAGE_FETCH_CONCURRENCY)
    this.backfillConcurrency = positiveInteger(options.backfillConcurrency, DEFAULT_MESSAGE_INDEX_BACKFILL_CONCURRENCY)
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_init",
      message: "azure blob mailroom store initialized",
      meta: { containerName: this.containerName },
    })
  }

  private get container() {
    return this.serviceClient.getContainerClient(this.containerName)
  }

  private async ensureContainer(): Promise<void> {
    if (!this.containerReady) {
      this.containerReady = this.container.createIfNotExists().then(() => undefined)
    }
    await this.containerReady
  }

  private messageBlob(id: string) {
    return this.container.getBlockBlobClient(`messages/${id}.json`)
  }

  private messageIndexBlob(name: string) {
    return this.container.getBlockBlobClient(name)
  }

  private candidateBlob(id: string) {
    return this.container.getBlockBlobClient(`candidates/${id}.json`)
  }

  private placementBlob(id: string) {
    return this.container.getBlockBlobClient(`placements/${id}.json`)
  }

  private ingestTransactionBlob(id: string) {
    return this.container.getBlockBlobClient(`transactions/${id}.ingest.json`)
  }

  private mutationTransactionBlob(id: string) {
    return this.container.getBlockBlobClient(`transactions/${id}.mutation.json`)
  }

  private rawBlob(objectName: string) {
    return this.container.getBlockBlobClient(objectName)
  }

  mailSearchCacheOptions(): MailSearchCacheOptions {
    return this.mailSearchCache ?? {}
  }

  private decisionsBlob(agentId: string) {
    return this.container.getBlockBlobClient(`decisions/${agentId}.json`)
  }

  private accessLogBlob(agentId: string) {
    return this.container.getBlockBlobClient(`access-log/${agentId}.jsonl`)
  }

  private outboundBlob(id: string) {
    return this.container.getBlockBlobClient(`outbound/${id}.json`)
  }

  private async putMessageIndex(message: StoredMailMessage): Promise<void> {
    await uploadJson(this.messageIndexBlob(messageIndexBlobName(message)), messageIndexRecord(message), this.blobOperationTimeoutMs)
  }

  private async removeMessageIndex(message: StoredMailMessage): Promise<void> {
    await (this.messageIndexBlob(messageIndexBlobName(message)) as { deleteIfExists(): Promise<unknown> }).deleteIfExists()
  }

  private upsertMailSearchCache(message: StoredMailMessage, privateEnvelope: PrivateMailEnvelope): void {
    if (!this.mailSearchCache) return
    upsertMailSearchCacheDocument(message, privateEnvelope, this.mailSearchCache)
  }

  private syncMailSearchCache(message: StoredMailMessage): void {
    if (!this.mailSearchCache) return
    syncMailSearchCacheMetadata(message, this.mailSearchCache)
  }

  private async listMessagesLegacy(filters: MailListFilters): Promise<StoredMailMessage[]> {
    const messageBlobNames: string[] = []
    for await (const item of this.container.listBlobsFlat({ prefix: "messages/" })) {
      messageBlobNames.push(item.name)
    }
    const matches: StoredMailMessage[] = []
    let nextIndex = 0
    const worker = async () => {
      while (nextIndex < messageBlobNames.length) {
        const current = messageBlobNames[nextIndex]
        nextIndex += 1
        const message = await downloadJson<StoredMailMessage>(this.container.getBlockBlobClient(current), this.blobOperationTimeoutMs)
        if (!message || !messageMatchesFilters(message, filters)) continue
        matches.push(message)
        matches.sort(compareNewestFirst)
        if (typeof filters.limit === "number" && matches.length > filters.limit) matches.length = filters.limit
      }
    }
    await Promise.all(
      Array.from({ length: Math.min(MESSAGE_LIST_SCAN_CONCURRENCY, Math.max(messageBlobNames.length, 1)) }, async () => worker()),
    )
    return applyOptionalLimit(matches.sort(compareNewestFirst), filters.limit)
  }

  async listMessageIndexRecords(filters: MailListFilters): Promise<MailMessageIndexRecord[] | null> {
    await this.ensureContainer()
    const records: MailMessageIndexRecord[] = []
    let sawIndex = false
    for await (const item of this.container.listBlobsFlat({ prefix: messageIndexPrefix(filters.agentId) })) {
      sawIndex = true
      const parsed = parseMessageIndexBlobName(item.name)
      if (!parsed || !messageMatchesFilters(parsed, filters)) continue
      records.push(parsed)
      if (typeof filters.limit === "number" && records.length >= filters.limit) break
    }
    if (!sawIndex) return null
    const sorted = records.sort((left, right) => Date.parse(right.receivedAt) - Date.parse(left.receivedAt))
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_message_indexes_listed",
      message: "azure blob mailroom store listed message indexes",
      meta: { agentId: filters.agentId, count: sorted.length },
    })
    return applyOptionalLimit(sorted, filters.limit)
  }

  async observeMessageIndexAuthority(agentId: string): Promise<HostedMailIndexAuthorityObservation> {
    const prefix = messageIndexPrefix(agentId)
    const operationTimeout = timeoutSignal(this.blobOperationTimeoutMs)
    const records: MailMessageIndexRecord[] = []
    let totalNameCount = 0
    let parseFailureCount = 0
    try {
      for await (const item of this.container.listBlobsFlat({ prefix, abortSignal: operationTimeout.signal })) {
        totalNameCount += 1
        const parsed = parseMessageIndexBlobName(item.name)
        if (!parsed) {
          parseFailureCount += 1
          continue
        }
        records.push(parsed)
      }
    } catch (error) {
      const message = (error instanceof Error ? error.message : String(error)).toLowerCase()
      if ((error instanceof Error && error.name === "AbortError") || message.includes("aborted")) {
        throw normalizeBlobOperationError("list", { name: prefix }, this.blobOperationTimeoutMs, error)
      }
      throw error
    } finally {
      operationTimeout.dispose()
    }

    records.sort(canonicalMailIndexRecordOrder)
    const counts = new Map<string, number>()
    for (const record of records) counts.set(record.id, (counts.get(record.id) ?? 0) + 1)
    const duplicateIds = [...counts.entries()]
      .filter(([, count]) => count > 1)
      .map(([id]) => id)
      .sort((left, right) => left.localeCompare(right))
    const observation = {
      totalNameCount,
      parsedRecordCount: records.length,
      parseFailureCount,
      duplicateIds,
      records,
      snapshot: canonicalMailIndexRecordSnapshot(records),
    }
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_authority_observed",
      message: "azure blob mailroom index authority observed",
      meta: {
        agentId,
        totalNameCount,
        parsedRecordCount: records.length,
        parseFailureCount,
        duplicateIdCount: duplicateIds.length,
      },
    })
    return observation
  }

  private async listMessagesFromIndexes(filters: MailListFilters): Promise<StoredMailMessage[] | null> {
    const records = await this.listMessageIndexRecords(filters)
    if (records === null) return null
    const messageIds = records.map((record) => record.id)
    const messages = (await mapWithConcurrency(messageIds, this.messageFetchConcurrency, async (id) => {
      return downloadJson<StoredMailMessage>(this.messageBlob(id), this.blobOperationTimeoutMs)
    }))
      .filter((message): message is StoredMailMessage => message !== null)
      .filter((message) => messageMatchesFilters(message, filters))
      .sort(compareNewestFirst)
    return applyOptionalLimit(messages, filters.limit)
  }

  async backfillMessageIndexes(
    agentId?: string,
    onProgress?: (progress: { scanned: number; indexed: number; failures: number; total: number }) => void,
  ): Promise<number> {
    await this.ensureContainer()
    const messageBlobNames: string[] = []
    for await (const item of this.container.listBlobsFlat({ prefix: "messages/" })) {
      messageBlobNames.push(item.name)
    }
    let indexed = 0
    const failures: string[] = []
    let scanned = 0
    let nextIndex = 0
    const worker = async () => {
      while (nextIndex < messageBlobNames.length) {
        const current = messageBlobNames[nextIndex]
        nextIndex += 1
        try {
          const message = await downloadJson<StoredMailMessage>(this.container.getBlockBlobClient(current), this.blobOperationTimeoutMs)
          if (!message) continue
          if (agentId && message.agentId !== agentId) continue
          await uploadJson(this.messageIndexBlob(messageIndexBlobName(message)), messageIndexRecord(message), this.blobOperationTimeoutMs)
          indexed += 1
        } catch (error) {
          failures.push(error instanceof Error ? error.message : String(error))
        } finally {
          scanned += 1
          onProgress?.({ scanned, indexed, failures: failures.length, total: messageBlobNames.length })
        }
      }
    }
    await Promise.all(
      Array.from({ length: Math.min(this.backfillConcurrency, Math.max(messageBlobNames.length, 1)) }, async () => worker()),
    )
    if (failures.length > 0) {
      const sample = failures.slice(0, 3).join("; ")
      throw new Error(
        `hosted message index backfill incomplete after indexing ${indexed} message(s); ${failures.length} blob operation(s) failed. first failure(s): ${sample}. rerun the command to retry remaining messages.`,
      )
    }
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_index_backfilled",
      message: "azure blob mailroom message indexes backfilled",
      meta: { agentId: agentId ?? null, indexed },
    })
    return indexed
  }

  /**
   * Deletes encrypted raw objects that no committed message references. Fails closed: if any committed
   * message cannot be read, nothing is deleted. Young objects (possibly mid-ingest) and objects a
   * message still references at delete time are always kept.
   */
  async sweepOrphanedEncryptedRaw(options: { minAgeMs?: number; now?: Date; dryRun?: boolean } = {}): Promise<EncryptedRawSweepResult> {
    await this.ensureContainer()
    const minAgeMs = options.minAgeMs ?? DEFAULT_ORPHAN_RAW_MIN_AGE_MS
    const nowMs = (options.now ?? new Date()).getTime()
    const dryRun = options.dryRun === true
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_raw_sweep_start",
      message: "azure blob mailroom store started encrypted raw orphan sweep",
      meta: { minAgeMs, dryRun },
    })
    try {
      const messageNames: string[] = []
      for await (const item of this.container.listBlobsFlat({ prefix: "messages/" })) messageNames.push(item.name)
      const referenced = new Set<string>()
      await mapWithConcurrency(messageNames, this.messageFetchConcurrency, async (name) => {
        const message = await downloadJson<{ rawObject?: unknown }>(this.container.getBlockBlobClient(name), this.blobOperationTimeoutMs)
        if (!isNonEmptyString(message?.rawObject)) throw new Error(`committed message blob ${name} has no raw reference; refusing to sweep`)
        referenced.add(message.rawObject)
      })

      const txNames: string[] = []
      for await (const item of this.container.listBlobsFlat({ prefix: "transactions/" })) txNames.push(item.name)
      await mapWithConcurrency(txNames, this.messageFetchConcurrency, async (name) => {
        const tx = await downloadJson<{ rawObject?: unknown }>(this.container.getBlockBlobClient(name), this.blobOperationTimeoutMs)
        if (isNonEmptyString(tx?.rawObject)) referenced.add(tx.rawObject)
      })

      const candidates: Array<{ name: string; messageId: string; ageMs: number | null }> = []
      let scanned = 0
      for await (const item of this.container.listBlobsFlat({ prefix: "raw/" })) {
        const match = ENCRYPTED_RAW_OBJECT_PATTERN.exec(item.name)
        if (!match) continue
        scanned += 1
        if (referenced.has(item.name)) continue
        const modified = item.properties?.lastModified
        candidates.push({ name: item.name, messageId: match[1], ageMs: modified ? nowMs - modified.getTime() : null })
      }

      let deleted = 0
      let skippedYoung = 0
      for (const candidate of candidates) {
        if (candidate.ageMs === null || candidate.ageMs < minAgeMs) {
          skippedYoung += 1
          continue
        }
        // Re-read the owner and any in-flight ingest transaction at delete time: a commit may have landed since the scan.
        const owner = await downloadJson<{ rawObject?: unknown }>(this.messageBlob(candidate.messageId), this.blobOperationTimeoutMs)
        if (owner?.rawObject === candidate.name) continue
        const ingestTx = await downloadJson<{ rawObject?: unknown }>(this.ingestTransactionBlob(candidate.messageId), this.blobOperationTimeoutMs)
        if (ingestTx?.rawObject === candidate.name) continue
        if (!dryRun) await this.rawBlob(candidate.name).deleteIfExists()
        deleted += 1
      }
      const result = {
        scanned,
        referenced: scanned - candidates.length,
        orphaned: candidates.length,
        deletable: deleted,
        deleted: dryRun ? 0 : deleted,
        skippedYoung,
        dryRun,
      }
      emitNervesEvent({
        component: "senses",
        event: "senses.mail_blob_store_raw_sweep_end",
        message: "azure blob mailroom store finished encrypted raw orphan sweep",
        meta: { ...result },
      })
      return result
    } catch (error) {
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.mail_blob_store_raw_sweep_error",
        message: "azure blob mailroom store encrypted raw orphan sweep failed",
        meta: { error: error instanceof Error ? error.message : String(error) },
      })
      throw error
    }
  }

  private async readIngestTransaction(messageId: string): Promise<MailIngestTransactionRecord | null> {
    const raw = await downloadJson<unknown>(this.ingestTransactionBlob(messageId), this.blobOperationTimeoutMs)
    return parseMailIngestTransaction(raw, messageId)
  }

  private async readMutationTransaction(messageId: string): Promise<MailMutationTransactionRecord | null> {
    const raw = await downloadJson<unknown>(this.mutationTransactionBlob(messageId), this.blobOperationTimeoutMs)
    return parseMailMutationTransaction(raw, messageId)
  }

  private async saveMutationTransactionIfMatching(tx: MailMutationTransactionRecord): Promise<boolean> {
    const current = await this.readMutationTransaction(tx.messageId)
    if (current?.txId !== tx.txId) return false
    await uploadJson(this.mutationTransactionBlob(tx.messageId), tx, this.blobOperationTimeoutMs)
    return true
  }

  private async deleteIngestTransactionIfMatching(messageId: string, txId: string): Promise<void> {
    const current = await this.readIngestTransaction(messageId)
    if (current?.txId === txId) {
      await this.ingestTransactionBlob(messageId).deleteIfExists()
    }
  }

  private async deleteMutationTransactionIfMatching(messageId: string, txId: string): Promise<void> {
    const current = await this.readMutationTransaction(messageId)
    if (current?.txId === txId) {
      await this.mutationTransactionBlob(messageId).deleteIfExists()
    }
  }

  private async resolveAuthoritativePlacement(
    message: Pick<StoredMailMessage, "id" | "placement">,
  ): Promise<{ placement: MailPlacement; revision: number; decisionId?: string; fromRecord: boolean }> {
    const rawRecord = await downloadJson<unknown>(this.placementBlob(message.id), this.blobOperationTimeoutMs)
    const record = parseMailPlacementRecord(rawRecord, message.id)
    if (record) {
      return {
        placement: record.placement,
        revision: record.revision,
        ...(record.decisionId ? { decisionId: record.decisionId } : {}),
        fromRecord: true,
      }
    }
    return { placement: message.placement, revision: 0, fromRecord: false }
  }

  private async writeAuthoritativePlacementForTx(input: {
    message: Pick<StoredMailMessage, "id" | "agentId">
    txId: string
    baseRevision: number
    targetPlacement: MailPlacement
    decisionId?: string
    updatedAt: string
  }): Promise<{ record: MailPlacementRecord; applied: boolean }> {
    const blob = this.placementBlob(input.message.id)
    for (let attempt = 1; attempt <= MAX_PLACEMENT_CAS_ATTEMPTS; attempt += 1) {
      const { value: rawCurrent, etag } = await downloadJsonWithEtag<unknown>(blob, this.blobOperationTimeoutMs)
      const current = parseMailPlacementRecord(rawCurrent, input.message.id)
      const currentRevision = current?.revision ?? 0
      if (current?.txId === input.txId) {
        return { record: current, applied: true }
      }
      if (current && currentRevision > input.baseRevision) {
        return { record: current, applied: false }
      }
      const next: MailPlacementRecord = {
        schemaVersion: 1,
        messageId: input.message.id,
        agentId: input.message.agentId,
        placement: input.targetPlacement,
        revision: currentRevision + 1,
        updatedAt: input.updatedAt,
        txId: input.txId,
        ...(input.decisionId ? { decisionId: input.decisionId } : {}),
      }
      const conditions = !current
        ? { ifNoneMatch: "*" }
        : etag
          ? { ifMatch: etag }
          : undefined
      try {
        await blob.uploadData(blobText(next), conditions ? { conditions } : undefined)
        return { record: next, applied: true }
      } catch (error) {
        if (isPreconditionFailedError(error)) continue
        throw error
      }
    }
    throw new Error(`authoritative placement update for ${input.message.id} conflicted after ${MAX_PLACEMENT_CAS_ATTEMPTS} attempts`)
  }

  private async verifyCommittedRawBlob(
    committed: StoredMailMessageEncrypted,
    label: "committed message" | "committed winner",
  ): Promise<EncryptedPayload> {
    const payload = await downloadJson<unknown>(this.rawBlob(committed.rawObject), this.blobOperationTimeoutMs)
    if (!isEncryptedPayload(payload)) {
      throw new Error(`${label} ${committed.id} raw object ${committed.rawObject} is missing or invalid`)
    }
    if (payload.keyId !== committed.privateEnvelope.keyId) {
      throw new Error(
        `${label} ${committed.id} raw object key ${payload.keyId} does not match committed key ${committed.privateEnvelope.keyId}`,
      )
    }
    return payload
  }

  private async syncMessageBlobPlacement(
    committed: StoredMailMessage,
    authoritativePlacement: MailPlacement,
  ): Promise<StoredMailMessage> {
    if (committed.placement === authoritativePlacement) return committed
    const updated: StoredMailMessage = { ...committed, placement: authoritativePlacement }
    await this.messageBlob(committed.id).uploadData(blobText(updated))
    return updated
  }

  private async reconcileMessageIndexes(message: StoredMailMessage, pruneStale: boolean): Promise<void> {
    await this.putMessageIndex(message)
    if (!pruneStale) return
    for (const placement of ALL_MAIL_PLACEMENTS) {
      if (placement === message.placement) continue
      await this.removeMessageIndex({ ...message, placement })
    }
  }

  private async ensureIngestCandidate(
    committed: StoredMailMessage,
    candidate: MailScreenerCandidate,
    authoritative: { placement: MailPlacement; revision: number; decisionId?: string },
  ): Promise<void> {
    const blob = this.candidateBlob(candidate.id)
    const existing = await downloadJson<MailScreenerCandidate>(blob, this.blobOperationTimeoutMs)
    if (existing) return
    if (authoritative.placement !== candidate.placement || authoritative.decisionId !== undefined) return
    try {
      await blob.uploadData(blobText(candidate), { conditions: { ifNoneMatch: "*" } })
    } catch (error) {
      if (isPreconditionFailedError(error)) return
      throw error
    }
    // Post-create check: if a placement change raced with our new pending candidate, do not leave a stray pending candidate behind.
    const afterAuthoritative = await this.resolveAuthoritativePlacement(committed)
    const afterMutation = await this.readMutationTransaction(committed.id)
    if (afterMutation?.kind === "decision") return
    if (afterAuthoritative.placement !== candidate.placement || afterAuthoritative.decisionId !== undefined) {
      const current = await downloadJson<MailScreenerCandidate>(blob, this.blobOperationTimeoutMs)
      if (current?.status === "pending") {
        await blob.deleteIfExists()
      }
    }
  }

  private async reconcileDecisionCandidate(
    message: StoredMailMessage,
    decision: MailDecisionRecord,
    targetStatus: MailScreenerCandidateStatus,
    authoritativePlacement: MailPlacement,
  ): Promise<void> {
    const candidateId = decision.candidateId ?? `candidate_${message.id}`
    const blob = this.candidateBlob(candidateId)
    const existing = await downloadJson<MailScreenerCandidate>(blob, this.blobOperationTimeoutMs)
    if (!existing) return
    if (
      existing.resolvedByDecisionId === decision.id &&
      existing.status === targetStatus &&
      existing.placement === authoritativePlacement
    ) {
      return
    }
    await blob.uploadData(blobText({
      ...existing,
      placement: authoritativePlacement,
      status: targetStatus,
      lastSeenAt: decision.createdAt,
      resolvedByDecisionId: decision.id,
    }))
  }

  private async advanceMutationTransaction(
    effective: StoredMailMessage,
    mutationTx: MailMutationTransactionRecord,
  ): Promise<MailMutationTransactionRecord> {
    let currentTx = mutationTx
    if (currentTx.kind === "decision" && currentTx.decision) {
      const decision = currentTx.decision
      if (currentTx.stage === "decision-pending") {
        await this.recordMailDecision(decision)
        currentTx = { ...currentTx, stage: "decision-written", updatedAt: new Date().toISOString() }
        if (!await this.saveMutationTransactionIfMatching(currentTx)) return currentTx
      }
      if (currentTx.stage === "decision-written") {
        const placed = await this.writeAuthoritativePlacementForTx({
          message: effective,
          txId: currentTx.txId,
          baseRevision: currentTx.baseRevision,
          targetPlacement: currentTx.targetPlacement,
          decisionId: decision.id,
          updatedAt: decision.createdAt,
        })
        if (!placed.applied) {
          await this.deleteMutationTransactionIfMatching(effective.id, currentTx.txId)
          return currentTx
        }
        currentTx = {
          ...currentTx,
          stage: "placement-written",
          targetRevision: placed.record.revision,
          updatedAt: new Date().toISOString(),
        }
        await this.saveMutationTransactionIfMatching(currentTx)
      }
      return currentTx
    }
    if (currentTx.kind === "placement" && currentTx.stage === "placement-pending") {
      const placed = await this.writeAuthoritativePlacementForTx({
        message: effective,
        txId: currentTx.txId,
        baseRevision: currentTx.baseRevision,
        targetPlacement: currentTx.targetPlacement,
        updatedAt: currentTx.updatedAt,
      })
      if (!placed.applied) {
        await this.deleteMutationTransactionIfMatching(effective.id, currentTx.txId)
        return currentTx
      }
      currentTx = {
        ...currentTx,
        stage: "placement-written",
        targetRevision: placed.record.revision,
        updatedAt: new Date().toISOString(),
      }
      await this.saveMutationTransactionIfMatching(currentTx)
    }
    return currentTx
  }

  private async convergeMessageSurfaces(input: {
    committed: StoredMailMessage
    expectedCandidate?: MailScreenerCandidate
    verifiedPrivateEnvelope?: PrivateMailEnvelope
    pruneStaleIndexes: boolean
  }): Promise<StoredMailMessage> {
    let effective = input.committed
    let pruneStale = input.pruneStaleIndexes

    for (let pass = 1; pass <= MAX_CONVERGENCE_PASSES; pass += 1) {
      let mutationTx = await this.readMutationTransaction(effective.id)
      if (mutationTx) {
        mutationTx = await this.advanceMutationTransaction(effective, mutationTx)
      }

      const authoritative = await this.resolveAuthoritativePlacement(effective)
      effective = await this.syncMessageBlobPlacement(effective, authoritative.placement)

      if (
        mutationTx?.kind === "decision" &&
        mutationTx.decision &&
        mutationTx.targetCandidateStatus &&
        authoritative.decisionId === mutationTx.decision.id
      ) {
        await this.reconcileDecisionCandidate(
          effective,
          mutationTx.decision,
          mutationTx.targetCandidateStatus,
          authoritative.placement,
        )
      } else if (input.expectedCandidate) {
        await this.ensureIngestCandidate(effective, input.expectedCandidate, authoritative)
      }

      const beforeIndexAuth = await this.resolveAuthoritativePlacement(effective)
      if (beforeIndexAuth.revision !== authoritative.revision || beforeIndexAuth.placement !== authoritative.placement) {
        pruneStale = true
        continue
      }

      await this.reconcileMessageIndexes(effective, pruneStale || authoritative.fromRecord)

      const beforeCacheAuth = await this.resolveAuthoritativePlacement(effective)
      if (beforeCacheAuth.revision !== authoritative.revision || beforeCacheAuth.placement !== authoritative.placement) {
        pruneStale = true
        continue
      }

      if (input.verifiedPrivateEnvelope) {
        this.upsertMailSearchCache(effective, input.verifiedPrivateEnvelope)
      } else {
        this.syncMailSearchCache(effective)
      }

      const afterAuth = await this.resolveAuthoritativePlacement(effective)
      const afterMutation = await this.readMutationTransaction(effective.id)
      const mutationSettled = afterMutation === null || afterMutation.txId === mutationTx?.txId
      if (
        afterAuth.revision === authoritative.revision &&
        afterAuth.placement === authoritative.placement &&
        mutationSettled
      ) {
        if (mutationTx && afterMutation?.txId === mutationTx.txId) {
          await this.deleteMutationTransactionIfMatching(effective.id, mutationTx.txId)
        }
        return effective
      }
      pruneStale = true
    }

    emitNervesEvent({
      level: "error",
      component: "senses",
      event: "senses.mail_blob_store_convergence_failed",
      message: "azure blob mailroom store message surfaces did not stabilize",
      meta: { id: input.committed.id, passes: MAX_CONVERGENCE_PASSES },
    })
    throw new Error(`mail message ${input.committed.id} did not stabilize after ${MAX_CONVERGENCE_PASSES} convergence passes`)
  }

  async putRawMessage(input: {
    resolved: ResolvedMailAddress
    envelope: MailEnvelopeInput
    rawMime: Buffer
    receivedAt?: Date
    ingest?: MailIngestProvenance
    classification?: MailClassification
  }): Promise<{ created: boolean; message: StoredMailMessage }> {
    await this.ensureContainer()
    const { message, rawPayload, privateEnvelope, candidate } = await buildEncryptedStoredMailMessage(input)
    const messageBlob = this.messageBlob(message.id)
    let existing: StoredMailMessage | null = null
    try {
      existing = await downloadJson<StoredMailMessage>(messageBlob, this.blobOperationTimeoutMs)
    } catch (error) {
      throw new Error(
        `committed message ${message.id} could not be read: ${error instanceof Error ? error.message : String(error)}`,
        { cause: error },
      )
    }
    if (existing) {
      const committed = validateStoredEncryptedMessage(existing, message.id, "committed message", input.resolved)
      verifyCommittedRawPayloadMatch(committed, message, "committed message")
      await this.verifyCommittedRawBlob(committed, "committed message")
      const ingestTx = await this.readIngestTransaction(committed.id)
      const converged = await this.convergeMessageSurfaces({
        committed,
        expectedCandidate: candidate ?? ingestTx?.candidate,
        verifiedPrivateEnvelope: privateEnvelope,
        pruneStaleIndexes: true,
      })
      if (ingestTx) {
        await this.deleteIngestTransactionIfMatching(committed.id, ingestTx.txId)
      }
      emitNervesEvent({
        component: "senses",
        event: "senses.mail_blob_store_dedupe",
        message: "azure blob mailroom store deduped existing message",
        meta: { id: converged.id, agentId: converged.agentId },
      })
      return { created: false, message: converged }
    }
    const rawBlob = this.rawBlob(message.rawObject)
    try {
      await rawBlob.uploadData(blobText(rawPayload), { conditions: { ifNoneMatch: "*" } })
    } catch (error) {
      if (!isPreconditionFailedError(error)) throw error
      const existingRaw = await downloadJson<unknown>(rawBlob, this.blobOperationTimeoutMs)
      if (!isEncryptedPayload(existingRaw) || existingRaw.keyId !== input.resolved.keyId) {
        throw new Error(`committed raw object ${message.rawObject} is invalid or does not match key ${input.resolved.keyId}`)
      }
    }
    try {
      await messageBlob.uploadData(blobText(message), { conditions: { ifNoneMatch: "*" } })
    } catch (error) {
      if (!isPreconditionFailedError(error)) throw error
      let winner: StoredMailMessage | null
      try {
        winner = await downloadJson<StoredMailMessage>(messageBlob, this.blobOperationTimeoutMs)
      } catch (winnerError) {
        throw new Error(
          `committed winner ${message.id} could not be read: ${winnerError instanceof Error ? winnerError.message : String(winnerError)}`,
          { cause: winnerError },
        )
      }
      if (!winner) throw new Error(`committed winner ${message.id} could not be read: message blob is absent`)
      const committed = validateStoredEncryptedMessage(winner, message.id, "committed winner", input.resolved)
      verifyCommittedRawPayloadMatch(committed, message, "committed winner")
      await this.verifyCommittedRawBlob(committed, "committed winner")
      if (committed.rawObject !== message.rawObject) {
        try {
          await this.rawBlob(message.rawObject).deleteIfExists()
        } catch (cleanupError) {
          emitNervesEvent({
            level: "warn",
            component: "senses",
            event: "senses.mail_blob_store_loser_raw_cleanup_failed",
            message: "azure blob mailroom store could not clean up a losing encrypted raw object",
            meta: {
              id: message.id,
              agentId: message.agentId,
              rawObject: message.rawObject,
              error: cleanupError instanceof Error ? cleanupError.message : String(cleanupError),
            },
          })
        }
      }
      const ingestTx = await this.readIngestTransaction(committed.id)
      const converged = await this.convergeMessageSurfaces({
        committed,
        expectedCandidate: candidate ?? ingestTx?.candidate,
        verifiedPrivateEnvelope: privateEnvelope,
        pruneStaleIndexes: true,
      })
      if (ingestTx) {
        await this.deleteIngestTransactionIfMatching(committed.id, ingestTx.txId)
      }
      emitNervesEvent({
        component: "senses",
        event: "senses.mail_blob_store_dedupe",
        message: "azure blob mailroom store deduped existing message",
        meta: { id: converged.id, agentId: converged.agentId },
      })
      return { created: false, message: converged }
    }
    const ingestTx = buildIngestTransactionRecord({
      message,
      ...(candidate ? { candidate } : {}),
      updatedAt: new Date().toISOString(),
    })
    await uploadJson(this.ingestTransactionBlob(message.id), ingestTx, this.blobOperationTimeoutMs)
    const converged = await this.convergeMessageSurfaces({
      committed: message,
      expectedCandidate: candidate,
      verifiedPrivateEnvelope: privateEnvelope,
      pruneStaleIndexes: false,
    })
    await this.deleteIngestTransactionIfMatching(message.id, ingestTx.txId)
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_message_written",
      message: "azure blob mailroom store wrote message",
      meta: { id: converged.id, agentId: converged.agentId, candidate: candidate !== undefined },
    })
    return { created: true, message: converged }
  }

  async getMessage(id: string): Promise<StoredMailMessage | null> {
    await this.ensureContainer()
    const message = nativeMessage(await downloadJson<StoredMailMessage>(this.messageBlob(id), this.blobOperationTimeoutMs))
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_message_read",
      message: "azure blob mailroom store read message",
      meta: { id, found: message !== null },
    })
    return message
  }

  async getIndexedMessageById(id: string): Promise<StoredMailMessage | null> {
    const message = nativeMessage(await downloadIndexedJson<StoredMailMessage>(this.messageBlob(id), this.blobOperationTimeoutMs))
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_indexed_message_read",
      message: "azure blob mailroom store read message from known index",
      meta: { id, found: message !== null },
    })
    return message
  }

  async listMessages(filters: MailListFilters): Promise<StoredMailMessage[]> {
    await this.ensureContainer()
    let filtered = await this.listMessagesFromIndexes(filters)
    let source: "index" | "legacy" = "index"
    if (filtered === null) {
      filtered = await this.listMessagesLegacy(filters)
      source = "legacy"
    }
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_messages_listed",
      message: "azure blob mailroom store listed messages",
      meta: { agentId: filters.agentId, count: filtered.length, source },
    })
    return filtered
  }

  async updateMessagePlacement(id: string, placement: MailPlacement): Promise<StoredMailMessage | null> {
    await this.ensureContainer()
    const blob = this.messageBlob(id)
    const message = await downloadJson<StoredMailMessage>(blob, this.blobOperationTimeoutMs)
    if (!message) {
      emitNervesEvent({
        component: "senses",
        event: "senses.mail_blob_store_message_placement_updated",
        message: "azure blob mailroom store message placement update missed",
        meta: { id, placement, found: false },
      })
      return null
    }
    const existingTx = await this.readMutationTransaction(id)
    if (!(existingTx?.kind === "placement" && existingTx.targetPlacement === placement)) {
      if (existingTx?.kind === "decision" && existingTx.stage === "decision-pending" && existingTx.decision) {
        await this.recordMailDecision(existingTx.decision)
      }
      const currentAuth = await this.resolveAuthoritativePlacement(message)
      const tx = buildPlacementTransactionRecord({
        agentId: message.agentId,
        messageId: message.id,
        baseRevision: currentAuth.revision,
        targetPlacement: placement,
        updatedAt: new Date().toISOString(),
      })
      await uploadJson(this.mutationTransactionBlob(id), tx, this.blobOperationTimeoutMs)
    }
    const converged = await this.convergeMessageSurfaces({
      committed: message,
      pruneStaleIndexes: true,
    })
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_message_placement_updated",
      message: "azure blob mailroom store updated message placement",
      meta: { id, placement: converged.placement, found: true },
    })
    return converged
  }

  async applyDecisionTransaction(input: ApplyMailDecisionTransactionInput): Promise<MailDecisionRecord> {
    await this.ensureContainer()
    let message = await this.getMessage(input.messageId)
    if (!message || message.agentId !== input.agentId) {
      throw new Error(`No mail message ${input.messageId} for ${input.agentId}`)
    }

    const existingTx = await this.readMutationTransaction(input.messageId)
    if (existingTx?.kind === "decision" && existingTx.decision) {
      if (decisionIntentMatches(existingTx.decision, input)) {
        await this.convergeMessageSurfaces({
          committed: message,
          pruneStaleIndexes: true,
        })
        return existingTx.decision
      }
      // Settle any earlier half-applied decision before starting a distinct new decision.
      message = await this.convergeMessageSurfaces({
        committed: message,
        pruneStaleIndexes: true,
      })
    }

    if (input.decisionId) {
      const existingDecision = (await this.listMailDecisions(input.agentId))
        .find((entry) => entry.id === input.decisionId && entry.messageId === input.messageId)
      if (existingDecision) {
        await this.convergeMessageSurfaces({
          committed: message,
          pruneStaleIndexes: true,
        })
        return existingDecision
      }
    }

    const directCandidate = await downloadJson<MailScreenerCandidate>(
      this.candidateBlob(`candidate_${input.messageId}`),
      this.blobOperationTimeoutMs,
    )
    const candidate = directCandidate?.messageId === input.messageId
      ? directCandidate
      : (await this.listScreenerCandidates({ agentId: input.agentId })).find((entry) => entry.messageId === input.messageId)

    const currentAuth = await this.resolveAuthoritativePlacement(message)
    const nextPlacement = mailDecisionPlacement(input.action)
    const createdAt = (input.now ?? new Date()).toISOString()
    const decision: MailDecisionRecord = {
      schemaVersion: 1,
      id: input.decisionId ?? `decision_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`,
      agentId: input.agentId,
      messageId: input.messageId,
      ...(candidate ? { candidateId: candidate.id } : {}),
      action: input.action,
      actor: input.actor,
      reason: input.reason,
      previousPlacement: currentAuth.placement,
      nextPlacement,
      ...(candidate?.senderEmail ? { senderEmail: candidate.senderEmail } : {}),
      ...(input.friendId ? { friendId: input.friendId } : {}),
      createdAt,
    }
    const tx = buildDecisionTransactionRecord({
      decision,
      baseRevision: currentAuth.revision,
      targetCandidateStatus: mailDecisionCandidateStatus(input.action),
      updatedAt: createdAt,
    })
    await uploadJson(this.mutationTransactionBlob(input.messageId), tx, this.blobOperationTimeoutMs)
    await this.convergeMessageSurfaces({
      committed: message,
      pruneStaleIndexes: true,
    })
    return decision
  }

  async recoverMessage(
    messageId: string,
    options: MailMessageRecoveryOptions = {},
  ): Promise<MailMessageRecoveryResult> {
    await this.ensureContainer()
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_recovery_start",
      message: "azure blob mailroom store started message recovery",
      meta: { messageId },
    })
    try {
      const rawMessage = await downloadJson<StoredMailMessage>(this.messageBlob(messageId), this.blobOperationTimeoutMs)
      if (!rawMessage) {
        emitNervesEvent({
          component: "senses",
          event: "senses.mail_blob_store_recovery_end",
          message: "azure blob mailroom store finished message recovery without committed message",
          meta: { messageId, recovered: false },
        })
        return { messageId, recovered: false, message: null }
      }
      const committed = validateStoredEncryptedMessage(rawMessage, messageId, "committed message")
      const committedRaw = await this.verifyCommittedRawBlob(committed, "committed message")
      const ingestTx = await this.readIngestTransaction(messageId)
      if (ingestTx) {
        verifyCommittedRawPayloadMatch(committed, ingestTx, "committed message")
        if (ingestTx.rawObject !== committed.rawObject) {
          throw new Error(
            `committed message ${messageId} raw object ${committed.rawObject} does not match transaction raw object ${ingestTx.rawObject}`,
          )
        }
      }
      let verifiedPrivateEnvelope: PrivateMailEnvelope | undefined
      const privateKey = options.privateKeys?.[committed.privateEnvelope.keyId]
      if (privateKey) {
        const decryptedRaw = decryptMailPayload(committedRaw, privateKey)
        verifyDecryptedRawMatchesCommitted(committed, decryptedRaw)
        verifiedPrivateEnvelope = decryptMailJson<PrivateMailEnvelope>(committed.privateEnvelope, privateKey)
      }
      const converged = await this.convergeMessageSurfaces({
        committed,
        expectedCandidate: ingestTx?.candidate,
        verifiedPrivateEnvelope,
        pruneStaleIndexes: true,
      }) as StoredMailMessageEncrypted
      if (ingestTx) {
        await this.deleteIngestTransactionIfMatching(messageId, ingestTx.txId)
      }
      const authoritative = await this.resolveAuthoritativePlacement(converged)
      emitNervesEvent({
        component: "senses",
        event: "senses.mail_blob_store_recovery_end",
        message: "azure blob mailroom store finished message recovery",
        meta: {
          messageId,
          recovered: true,
          placement: authoritative.placement,
          placementRevision: authoritative.revision,
        },
      })
      return {
        messageId,
        recovered: true,
        message: converged,
        placement: authoritative.placement,
        placementRevision: authoritative.revision,
      }
    } catch (error) {
      emitNervesEvent({
        level: "error",
        component: "senses",
        event: "senses.mail_blob_store_recovery_error",
        message: "azure blob mailroom store message recovery failed",
        meta: { messageId, error: error instanceof Error ? error.message : String(error) },
      })
      throw error
    }
  }

  async recoverPendingTransactions(
    options: MailMessageRecoveryOptions & { agentId?: string } = {},
  ): Promise<PendingTransactionsRecoveryResult> {
    await this.ensureContainer()
    const messageIds = new Set<string>()
    let scanned = 0
    for await (const item of this.container.listBlobsFlat({ prefix: "transactions/" })) {
      const match = TRANSACTION_BLOB_PATTERN.exec(item.name)
      if (!match) continue
      scanned += 1
      if (options.agentId) {
        const tx = await downloadJson<{ agentId?: unknown }>(this.container.getBlockBlobClient(item.name), this.blobOperationTimeoutMs)
        if (tx?.agentId !== options.agentId) continue
      }
      messageIds.add(match[1])
    }
    const orderedIds = [...messageIds].sort((left, right) => left.localeCompare(right))
    let recovered = 0
    for (const id of orderedIds) {
      const result = await this.recoverMessage(id, options)
      if (result.recovered) recovered += 1
    }
    return { scanned, recovered, messageIds: orderedIds }
  }

  async readRawMime(message: StoredMailMessage, privateKeys: Record<string, string>): Promise<Buffer | null> {
    await this.ensureContainer()
    /* v8 ignore start -- defensive: AzureBlobMailroomStore only writes encrypted messages, but the interface accepts the union @preserve */
    if (message.bodyForm !== "encrypted") {
      throw new Error(`AzureBlobMailroomStore stores encrypted messages, got bodyForm=${message.bodyForm} for ${message.id}`)
    }
    /* v8 ignore stop */
    const payload = await downloadJson<EncryptedPayload>(this.rawBlob(message.rawObject), this.blobOperationTimeoutMs)
    if (!payload) {
      emitNervesEvent({
        component: "senses",
        event: "senses.mail_blob_store_raw_read",
        message: "azure blob mailroom store read raw payload",
        meta: { id: message.id, found: false },
      })
      return null
    }
    const privateKey = privateKeys[payload.keyId]
    /* v8 ignore start -- runtime config refuses to load without private keys; defensive check for partial vault state @preserve */
    if (!privateKey) {
      throw new Error(`Missing private mail key ${payload.keyId}`)
    }
    /* v8 ignore stop */
    const plaintext = decryptMailPayload(payload, privateKey)
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_store_raw_read",
      message: "azure blob mailroom store read raw payload",
      meta: { id: message.id, found: true },
    })
    return plaintext
  }

  /** Test helper: read the encrypted raw payload without decrypting. */
  async readEncryptedRawPayload(message: StoredMailMessageEncrypted): Promise<EncryptedPayload | null> {
    await this.ensureContainer()
    return downloadJson<EncryptedPayload>(this.rawBlob(message.rawObject), this.blobOperationTimeoutMs)
  }

  async putScreenerCandidate(candidate: MailScreenerCandidate): Promise<MailScreenerCandidate> {
    await this.ensureContainer()
    await this.candidateBlob(candidate.id).uploadData(blobText(candidate))
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_screener_candidate_written",
      message: "azure blob mail screener candidate written",
      meta: { id: candidate.id, agentId: candidate.agentId, status: candidate.status },
    })
    return candidate
  }

  async updateScreenerCandidate(candidate: MailScreenerCandidate): Promise<MailScreenerCandidate> {
    return this.putScreenerCandidate(candidate)
  }

  async listScreenerCandidates(filters: MailScreenerCandidateFilters): Promise<MailScreenerCandidate[]> {
    await this.ensureContainer()
    const candidates: MailScreenerCandidate[] = []
    for await (const item of this.container.listBlobsFlat({ prefix: "candidates/" })) {
      const candidate = await downloadJson<MailScreenerCandidate>(this.container.getBlockBlobClient(item.name), this.blobOperationTimeoutMs)
      if (candidate) candidates.push(candidate)
    }
    const filtered = candidates
      .filter((candidate) => candidate.agentId === filters.agentId)
      .filter((candidate) => filters.status ? candidate.status === filters.status : true)
      .filter((candidate) => filters.placement ? candidate.placement === filters.placement : true)
      .sort(compareCandidatesNewestFirst)
      .slice(0, filters.limit ?? 50)
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_screener_candidates_listed",
      message: "azure blob mail screener candidates listed",
      meta: { agentId: filters.agentId, count: filtered.length },
    })
    return filtered
  }

  async recordMailDecision(entry: Omit<MailDecisionRecord, "schemaVersion" | "id" | "createdAt"> & { id?: string; createdAt?: string }): Promise<MailDecisionRecord> {
    await this.ensureContainer()
    const complete: MailDecisionRecord = {
      schemaVersion: 1,
      ...entry,
      id: entry.id ?? `decision_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`,
      createdAt: entry.createdAt ?? new Date().toISOString(),
    }
    const blob = this.decisionsBlob(entry.agentId)
    const existing = await downloadJson<MailDecisionRecord[]>(blob, this.blobOperationTimeoutMs).catch(() => null)
    const entries = Array.isArray(existing) ? existing : []
    const existingMatch = entries.find((item) => item.id === complete.id)
    if (existingMatch) {
      return existingMatch
    }
    entries.push(complete)
    await blob.uploadData(blobText(entries))
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_decision_recorded",
      message: "azure blob mail decision recorded",
      meta: { agentId: entry.agentId, messageId: entry.messageId, action: entry.action },
    })
    return complete
  }

  async listMailDecisions(agentId: string): Promise<MailDecisionRecord[]> {
    await this.ensureContainer()
    const entries = await downloadJson<MailDecisionRecord[]>(this.decisionsBlob(agentId), this.blobOperationTimeoutMs)
    const safeEntries = Array.isArray(entries) ? entries : []
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_decisions_listed",
      message: "azure blob mail decisions listed",
      meta: { agentId, count: safeEntries.length },
    })
    return safeEntries
  }

  async upsertMailOutbound(record: MailOutboundRecord): Promise<MailOutboundRecord> {
    await this.ensureContainer()
    await this.outboundBlob(record.id).uploadData(blobText(record))
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_outbound_record_written",
      message: "azure blob mail outbound record written",
      meta: { agentId: record.agentId, id: record.id, status: record.status },
    })
    return record
  }

  async getMailOutbound(id: string): Promise<MailOutboundRecord | null> {
    await this.ensureContainer()
    const record = await downloadJson<MailOutboundRecord>(this.outboundBlob(id), this.blobOperationTimeoutMs)
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_outbound_record_read",
      message: "azure blob mail outbound record read",
      meta: { id, found: record !== null },
    })
    return record
  }

  async listMailOutbound(agentId: string, options: { limit?: number } = {}): Promise<MailOutboundRecord[]> {
    await this.ensureContainer()
    // Stream blob NAMES first (no JSON downloads yet), then fan out the
    // downloads with bounded concurrency. The previous loop awaited each
    // download sequentially inside the iterator, which made every Mailbox
    // tab open scale linearly with the total number of outbound records in
    // the container — for an agent with many drafts/sent/failed entries,
    // the UI sat on a loading spinner for minutes (or never finished) while
    // the daemon ground through O(N) sequential network round-trips.
    const outboundBlobNames: string[] = []
    for await (const item of this.container.listBlobsFlat({ prefix: "outbound/" })) {
      outboundBlobNames.push(item.name)
    }
    const downloaded = await mapWithConcurrency(outboundBlobNames, MESSAGE_LIST_SCAN_CONCURRENCY, async (name) => {
      return downloadJson<MailOutboundRecord>(this.container.getBlockBlobClient(name), this.blobOperationTimeoutMs)
    })
    const filtered = downloaded
      .filter((record): record is MailOutboundRecord => record !== null)
      .filter((record) => record.agentId === agentId)
      .sort((left, right) => right.updatedAt.localeCompare(left.updatedAt))
    const limited = typeof options.limit === "number" && options.limit > 0
      ? filtered.slice(0, options.limit)
      : filtered
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_outbound_records_listed",
      message: "azure blob mail outbound records listed",
      meta: { agentId, count: limited.length, scanned: outboundBlobNames.length },
    })
    return limited
  }

  async recordAccess(entry: Omit<MailAccessLogEntry, "id" | "accessedAt">): Promise<MailAccessLogEntry> {
    await this.ensureContainer()
    const complete: MailAccessLogEntry = {
      ...entry,
      id: `access_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`,
      accessedAt: new Date().toISOString(),
    }
    const blob = this.accessLogBlob(entry.agentId)
    const existing = await downloadJson<MailAccessLogEntry[]>(blob, this.blobOperationTimeoutMs).catch(() => null)
    const entries = Array.isArray(existing) ? existing : []
    entries.push(complete)
    await blob.uploadData(blobText(entries))
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_access_recorded",
      message: "azure blob mail access recorded",
      meta: { agentId: entry.agentId, messageId: entry.messageId ?? null, tool: entry.tool },
    })
    return complete
  }

  async listAccessLog(agentId: string): Promise<MailAccessLogListing> {
    await this.ensureContainer()
    const entries = await downloadJson<MailAccessLogEntry[]>(this.accessLogBlob(agentId), this.blobOperationTimeoutMs)
    const safeEntries = (Array.isArray(entries) ? entries : []) as MailAccessLogListing
    emitNervesEvent({
      component: "senses",
      event: "senses.mail_blob_access_log_listed",
      message: "azure blob mail access log listed",
      meta: { agentId, count: safeEntries.length },
    })
    return safeEntries
  }
}

export function decryptBlobMessages(messages: StoredMailMessage[], privateKeys: Record<string, string>): DecryptedMailMessage[] {
  return messages.map((message) => readDecryptedMailMessage(message, privateKeys))
}

/** What Blob records about one message: enough to prove a local copy of it was uploaded. */
export interface HostedMailMessageRecord {
  rawSha256?: unknown
  rawSize?: unknown
  rawObject?: unknown
}

/** Read-only lookups against a hosted mail container, for retention's proof that a local copy is in Blob. */
export interface HostedMailCopies {
  /** Blob's `messages/<id>.json`, or null when it doesn't exist. Throws when Blob can't say. */
  readMessage(id: string): Promise<HostedMailMessageRecord | null>
  /** The raw object's size in bytes, or null when it doesn't exist. Throws when Blob can't say. */
  rawObjectSize(name: string): Promise<number | null>
}

interface HostedMailCopiesContainer {
  getBlockBlobClient(name: string): DownloadBlobClientLike & {
    getProperties(options?: { abortSignal?: AbortSignal }): Promise<{ contentLength?: number }>
  }
}

export function blobHostedMailCopies(container: HostedMailCopiesContainer, timeoutMs = DEFAULT_BLOB_OPERATION_TIMEOUT_MS): HostedMailCopies {
  return {
    readMessage: (id) => downloadJson<HostedMailMessageRecord>(container.getBlockBlobClient(`messages/${id}.json`), timeoutMs),
    rawObjectSize: async (name) => {
      try {
        const properties = await withBlobOperationTimeout(timeoutMs, (abortSignal) => container.getBlockBlobClient(name).getProperties({ abortSignal }))
        return typeof properties.contentLength === "number" ? properties.contentLength : null
      } catch (error) {
        if (isBlobNotFoundError(error)) return null
        throw error
      }
    },
  }
}
