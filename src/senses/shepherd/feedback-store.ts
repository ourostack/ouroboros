import { createHash } from "node:crypto"
import * as fs from "node:fs"
import * as path from "node:path"
import type Database from "better-sqlite3"
import { withFileLock } from "../../heart/file-lock"
import type { ShepherdSenseStoppedProof } from "../../heart/shepherd/custody-types"
import type { ShepherdAdministrationContext } from "../../heart/shepherd/types"
import { openDatabase } from "../../heart/sqlite"
import { emitNervesEvent } from "../../nerves/runtime"
import { redactSecrets } from "./redact"
import { shepherdStateDir, type ReturnRecord } from "./returns"
import type { ShepherdSession } from "./surface"

export interface FeedbackSource extends ShepherdSession { tty: string; cwd: string | null; task: string | null }
export interface FeedbackRecipient { friendId: string; aadObjectId: string; tenantId: string | null }
export interface FeedbackInput {
  id: string
  actorId: string
  agent: string
  bodyHash: string
  createdAt: string
  source: FeedbackSource
  packet: { feedback: string; context: string | null; screen: string; previousReturn: ReturnRecord | null }
  recipient: FeedbackRecipient
  receipt: string
}
export type FeedbackReconciliationResolution = "archived_uncertain_review" | "archived_uncertain_delivery"
export interface FeedbackReconciliationRequest {
  id: string
  actorId: string
  expectedRevision: number
  requestId: string
  actor: Omit<ShepherdAdministrationContext, "requestId">
  approved: true
  resolution: FeedbackReconciliationResolution
  reason: string
  sense: ShepherdSenseStoppedProof
  expectedConversationId?: string | null
}
export interface FeedbackReconciliationReceipt {
  revision: number
  feedbackId: string
  actorId: string
  requestId: string
  resolution: FeedbackReconciliationResolution
  reason: string
  originalReviewState: FeedbackRecord["review"]["state"]
  originalDeliveryState: FeedbackRecord["delivery"]["state"]
  conversationId: string | null
  messageId: string | null
  receipt: string
  archiveDigest: string
  at: string
}
export interface FeedbackRecord extends FeedbackInput {
  review: { state: "pending" | "claimed" | "complete" | "uncertain"; owner: string | null; response: string | null; reason: string | null }
  delivery: { state: "pending" | "unknown" | "sent"; owner: string | null; attempts: number;
    conversationId: string | null; messageId: string | null; reason: string | null }
  reconciliation?: FeedbackReconciliationReceipt
}
export interface FeedbackDelivery {
  state: FeedbackRecord["delivery"]["state"]
  conversationId?: string
  messageId?: string
  reason?: string
}
export interface FeedbackSnapshotOptions {
  actorId: string
  limit: number
  id?: string
  cursor?: string
}
export interface FeedbackSnapshotEntry {
  id: string
  actorId: string
  agent: string
  createdAt: string
  archived: boolean
  uncertain: boolean
  eligibleResolutions: FeedbackReconciliationResolution[]
  source: { id: string; host: string; label: string }
  review: { state: FeedbackRecord["review"]["state"]; hasResponse: boolean; reason: string | null }
  delivery: {
    state: FeedbackRecord["delivery"]["state"]
    attempts: number
    conversationId: string | null
    messageId: string | null
    reason: string | null
  }
  receipt: string
  reconciliation: FeedbackReconciliationReceipt | null
}
export interface FeedbackCustodySnapshot {
  state: "ready" | "missing"
  schemaVersion: 1 | 2 | null
  revision: number | null
  activeCount: number | null
  capacityLimit: number
  uncertainCount: number | null
  archivedCount: number | null
  reconciledCount: number | null
  entries: FeedbackSnapshotEntry[]
  nextCursor: string | null
}
export interface FeedbackStore {
  revision(): number
  read(id: string, actorId: string): FeedbackRecord | null
  submit(input: FeedbackInput): FeedbackRecord
  pending(): FeedbackRecord[]
  claimReview(id: string, actorId: string, owner: string): FeedbackRecord | null
  completeReview(id: string, actorId: string, owner: string, response: string, uncertainty?: string): void
  claimDelivery(id: string, actorId: string, owner: string): FeedbackRecord | null
  completeDelivery(id: string, actorId: string, owner: string, delivery: FeedbackDelivery): void
  reconcile(request: FeedbackReconciliationRequest): FeedbackReconciliationReceipt
  findReply(actorId: string, conversationId: string, messageId: string): FeedbackRecord | null
  hasReply(messageId: string): boolean
  close(): void
}
interface Row { id: string; actor: string; body_hash: string; data: string | null; archive_hash: string | null }
const HOT_QUEUE_CAPACITY = 512
const MAX_BYTES = 65536
const FUTURE_BYTES = 24576
const MAX_RESPONSE = 16384
const MAX_REASON = 1024
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i
const FEEDBACK_ID = /^feedback:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i
const digest = (value: string) => createHash("sha256").update(value).digest("hex")
const object = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value)
const text = (value: unknown): value is string => typeof value === "string" && value.length > 0
const nullable = (value: unknown): value is string | null => value === null || typeof value === "string"
const bytes = (value: unknown) => Buffer.byteLength(JSON.stringify(value))
const identity = (value: unknown): value is string =>
  typeof value === "string" && value.length > 0 && value.length <= 256 && value === value.trim() && !/[\x00-\x1f\x7f-\x9f]/.test(value)
const timestamp = (value: unknown): value is string => text(value) && Number.isFinite(Date.parse(value))
function refuse(reason: string): never {
  emitNervesEvent({ level: "warn", component: "senses", event: "senses.shepherd_feedback_store_refused",
    message: "feedback custody operation refused", meta: { reason } })
  throw new Error(`Shepherd feedback: ${reason}`)
}
function bounded(value: unknown, limit: number, field: string): asserts value is string {
  if (!text(value) || bytes(value) > limit) refuse(`${field} byte limit or type`)
}
function validReturn(value: unknown): value is ReturnRecord {
  return object(value) && ["at", "host", "session", "transition", "reason"].every(key => typeof value[key] === "string") &&
    ["agent", "cwd", "task", "reply"].every(key => nullable(value[key])) &&
    ["latencyMs", "inputTokens"].every(key => value[key] === null || typeof value[key] === "number" && Number.isFinite(value[key])) &&
    ["premature", "gate", "done", "working", "waiting", "unclear", "error", "loop_guard"].includes(String(value.kind)) &&
    ["respond", "let_through"].includes(String(value.action))
}
function validInput(value: unknown): value is FeedbackInput {
  if (!object(value) || !text(value.id) || !value.id.startsWith("feedback:") || !UUID.test(value.id.slice(9)) ||
    !text(value.actorId) || !text(value.agent) || !text(value.bodyHash) || !/^[a-f0-9]{64}$/.test(value.bodyHash) ||
    !text(value.createdAt) || !Number.isFinite(Date.parse(value.createdAt)) || !text(value.receipt)) return false
  const source = value.source, packet = value.packet, recipient = value.recipient
  return object(source) && text(source.id) && UUID.test(source.id) && source.host === "cmux" &&
    text(source.label) && text(source.tty) && /^\/dev\/(?:tty[s]?[A-Za-z0-9]+|pts\/[0-9]+)$/.test(source.tty) &&
    nullable(source.cwd) && nullable(source.task) && object(packet) && text(packet.feedback) &&
    nullable(packet.context) && typeof packet.screen === "string" && (packet.previousReturn === null || validReturn(packet.previousReturn)) &&
    object(recipient) && recipient.friendId === value.actorId && text(recipient.aadObjectId) && nullable(recipient.tenantId)
}
function validRecord(value: unknown): value is FeedbackRecord {
  if (!object(value) || !validInput(value)) return false
  const review = value.review, delivery = value.delivery
  if (!object(review) || !object(delivery)) return false
  const shape = ["pending", "claimed", "complete", "uncertain"].includes(String(review.state)) &&
    nullable(review.owner) && nullable(review.response) && nullable(review.reason) &&
    ["pending", "unknown", "sent"].includes(String(delivery.state)) &&
    nullable(delivery.owner) && Number.isSafeInteger(delivery.attempts) && Number(delivery.attempts) >= 0 &&
    nullable(delivery.conversationId) && nullable(delivery.messageId) && nullable(delivery.reason)
  if (!shape) return false
  const reviewPhase = review.state === "pending" ? review.owner === null && review.response === null && review.reason === null
    : review.state === "claimed" ? text(review.owner) && review.response === null && review.reason === null
    : text(review.owner) && text(review.response) && (review.state === "complete" ? review.reason === null : text(review.reason))
  const deliveryPhase = delivery.state === "pending" ? delivery.owner === null
    : Number(delivery.attempts) > 0 && text(review.response) &&
      (delivery.state === "sent" ? delivery.owner === null && text(delivery.conversationId) && text(delivery.messageId)
        : (delivery.owner === null || text(delivery.owner)) && text(delivery.reason))
  return reviewPhase && deliveryPhase
}
function validStoppedSense(value: unknown): value is ShepherdSenseStoppedProof {
  return object(value) && value.kind === "daemon_lifecycle" && value.enabled === false &&
    value.processState === "stopped" && timestamp(value.checkedAt) &&
    Date.parse(value.checkedAt) <= Date.now() && Date.now() - Date.parse(value.checkedAt) <= 30_000
}
function validReconciliationReceipt(value: unknown): value is FeedbackReconciliationReceipt {
  return object(value) && Number.isSafeInteger(value.revision) && Number(value.revision) > 0 &&
    text(value.feedbackId) && FEEDBACK_ID.test(value.feedbackId) && identity(value.actorId) &&
    identity(value.requestId) && ["archived_uncertain_review", "archived_uncertain_delivery"].includes(String(value.resolution)) &&
    text(value.reason) && ["pending", "claimed", "complete", "uncertain"].includes(String(value.originalReviewState)) &&
    ["pending", "unknown", "sent"].includes(String(value.originalDeliveryState)) &&
    nullable(value.conversationId) && nullable(value.messageId) && text(value.receipt) &&
    text(value.archiveDigest) && /^[a-f0-9]{64}$/.test(value.archiveDigest) && timestamp(value.at)
}
function eligibleResolutions(record: FeedbackRecord, archived: boolean): FeedbackReconciliationResolution[] {
  if (archived) return []
  const resolutions: FeedbackReconciliationResolution[] = []
  if (record.review.state === "claimed" || record.review.state === "uncertain") resolutions.push("archived_uncertain_review")
  if (record.delivery.state === "unknown") resolutions.push("archived_uncertain_delivery")
  return resolutions
}
function parse(encoded: string): FeedbackRecord {
  if (Buffer.byteLength(encoded) > MAX_BYTES) refuse("record byte limit")
  const value: unknown = JSON.parse(encoded)
  if (!validRecord(value)) refuse("invalid record schema")
  return value
}
function verifyPrivateDirectory(directory: string): void {
  const stat = fs.lstatSync(directory)
  if (!stat.isDirectory() || (stat.mode & 0o077) !== 0 || stat.uid !== process.getuid!()) {
    refuse("private directory ownership or mode")
  }
}
function privateDirectory(directory: string): void {
  fs.mkdirSync(directory, { recursive: true, mode: 0o700 })
  verifyPrivateDirectory(directory)
}
function privateFile(file: string): void {
  const stat = fs.lstatSync(file)
  if (!stat.isFile() || stat.nlink !== 1 || (stat.mode & 0o077) !== 0 || stat.uid !== process.getuid!()) {
    refuse("private file ownership or mode")
  }
}
function readArchive(file: string): string {
  privateFile(file)
  const fd = fs.openSync(file, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW)
  try {
    const stat = fs.fstatSync(fd)
    if (stat.size > MAX_BYTES) refuse("archive byte limit")
    const encoded = fs.readFileSync(fd, "utf8")
    const named = fs.lstatSync(file)
    if (stat.ino !== named.ino || stat.dev !== named.dev || Buffer.byteLength(encoded) > MAX_BYTES) refuse("archive changed")
    return encoded
  } finally { fs.closeSync(fd) }
}
function writeImmutableArchive(archive: string, encoded: string): string {
  privateDirectory(path.dirname(archive))
  try {
    const fd = fs.openSync(archive, fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_EXCL | fs.constants.O_NOFOLLOW, 0o600)
    try { fs.writeFileSync(fd, encoded); fs.fsyncSync(fd) } finally { fs.closeSync(fd) }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
    if (readArchive(archive) !== encoded) refuse("archive conflict")
  }
  return digest(encoded)
}
function archivePath(file: string, id: string, actorId: string): string {
  return path.join(path.dirname(file), "receipts", `${digest(JSON.stringify([actorId, id]))}.json`)
}
function feedbackRevision(database: Database.Database): number {
  const row = database.prepare("SELECT revision FROM feedback_meta WHERE singleton=1").get() as { revision: unknown } | undefined
  if (!row || typeof row.revision !== "number" || !Number.isSafeInteger(row.revision) || row.revision < 0) {
    refuse("invalid feedback revision schema")
  }
  return row.revision
}
function readReconciliationAudit(database: Database.Database, row: Row, record: FeedbackRecord): FeedbackReconciliationReceipt {
  const audit = database.prepare(
    "SELECT data FROM feedback_reconciliations WHERE actor=? AND feedback_id=? ORDER BY rowid DESC LIMIT 1"
  ).get(row.actor, row.id) as { data: string } | undefined
  if (!audit) refuse("missing reconciliation audit")
  const parsed: unknown = JSON.parse(audit.data)
  if (!validReconciliationReceipt(parsed) || parsed.feedbackId !== row.id || parsed.actorId !== row.actor ||
    parsed.archiveDigest !== row.archive_hash || parsed.originalReviewState !== record.review.state ||
    parsed.originalDeliveryState !== record.delivery.state || parsed.conversationId !== record.delivery.conversationId ||
    parsed.messageId !== record.delivery.messageId || parsed.receipt !== record.receipt) {
    refuse("invalid reconciliation audit")
  }
  return parsed
}
function hydrateRow(database: Database.Database, file: string, row: Row, schemaVersion: 1 | 2): FeedbackRecord {
  const encoded = row.data ?? readArchive(archivePath(file, row.id, row.actor))
  if (row.data === null && digest(encoded) !== row.archive_hash) refuse("archive fingerprint")
  const record = parse(encoded)
  if (record.id !== row.id || record.actorId !== row.actor || record.bodyHash !== row.body_hash) refuse("record identity")
  if (row.data === null && record.delivery.state !== "sent") {
    if (schemaVersion === 1) refuse("missing reconciliation audit")
    return { ...record, reconciliation: readReconciliationAudit(database, row, record) }
  }
  return record
}

export function feedbackStorePath(agentRoot: string): string {
  return path.join(shepherdStateDir(agentRoot), "feedback", "queue.sqlite")
}

export function readFeedbackSnapshot(file: string, options: FeedbackSnapshotOptions): FeedbackCustodySnapshot {
  if (!path.isAbsolute(file) || path.normalize(file) !== file) refuse("database path")
  if (!identity(options.actorId) || !Number.isSafeInteger(options.limit) || options.limit < 1 || options.limit > 200) {
    refuse("invalid feedback inspection options")
  }
  if (options.id !== undefined && (!FEEDBACK_ID.test(options.id) || options.cursor !== undefined)) {
    refuse("invalid feedback inspection ID or conflicting cursor")
  }
  let cursor: { after: string; revision: number } | null = null
  if (options.cursor !== undefined) {
    let parsed: unknown
    try {
      if (!options.cursor.startsWith("feedback:") || options.cursor.length > 256) throw new Error("cursor")
      parsed = JSON.parse(Buffer.from(options.cursor.slice("feedback:".length), "base64url").toString("utf8"))
    } catch { refuse("invalid feedback inspection cursor") }
    if (!object(parsed) || !text(parsed.after) || !FEEDBACK_ID.test(parsed.after) ||
      typeof parsed.revision !== "number" || !Number.isSafeInteger(parsed.revision) || parsed.revision < 0) {
      refuse("invalid feedback inspection cursor")
    }
    cursor = { after: parsed.after, revision: parsed.revision }
  }
  const missing: FeedbackCustodySnapshot = {
    state: "missing", schemaVersion: null, revision: null, activeCount: null, capacityLimit: HOT_QUEUE_CAPACITY,
    uncertainCount: null, archivedCount: null, reconciledCount: null, entries: [], nextCursor: null,
  }
  if (!fs.lstatSync(path.dirname(file), { throwIfNoEntry: false })) return missing
  verifyPrivateDirectory(path.dirname(file))
  if (!fs.lstatSync(file, { throwIfNoEntry: false })) return missing
  privateFile(file)
  const database = openDatabase(file, { fileMustExist: true, readonly: true })
  try {
    const version = database.pragma("user_version", { simple: true })
    if (version !== 1 && version !== 2) refuse("unsupported database schema")
    database.prepare("SELECT id,actor,body_hash,data,archive_hash,conversation,message FROM feedback LIMIT 0").all()
    const revision = version === 2 ? feedbackRevision(database) : 0
    if (cursor && cursor.revision !== revision) refuse("inspection cursor revision conflict")
    const active = database.prepare("SELECT COUNT(*) AS count FROM feedback WHERE data IS NOT NULL").get() as { count: number }
    const archived = database.prepare("SELECT COUNT(*) AS count FROM feedback WHERE actor=? AND data IS NULL").get(options.actorId) as { count: number }
    const reconciled = version === 2
      ? (database.prepare("SELECT COUNT(*) AS count FROM feedback_reconciliations WHERE actor=?").get(options.actorId) as { count: number }).count
      : 0
    const activeRows = database.prepare("SELECT id,actor,body_hash,data,archive_hash FROM feedback WHERE actor=? AND data IS NOT NULL").all(options.actorId) as Row[]
    let uncertainCount = 0
    for (const row of activeRows) {
      if (eligibleResolutions(hydrateRow(database, file, row, version), false).length > 0) uncertainCount += 1
    }
    const rows = (options.id !== undefined
      ? database.prepare("SELECT id,actor,body_hash,data,archive_hash FROM feedback WHERE actor=? AND id=?").all(options.actorId, options.id)
      : database.prepare("SELECT id,actor,body_hash,data,archive_hash FROM feedback WHERE actor=? AND id>? ORDER BY id LIMIT ?")
        .all(options.actorId, cursor?.after ?? "", options.limit + 1)) as Row[]
    const page = rows.slice(0, options.limit)
    const entries: FeedbackSnapshotEntry[] = page.map(row => {
      const record = hydrateRow(database, file, row, version)
      const isArchived = row.data === null
      const resolutions = eligibleResolutions(record, isArchived)
      return {
        id: record.id, actorId: record.actorId, agent: record.agent, createdAt: record.createdAt,
        archived: isArchived, uncertain: resolutions.length > 0, eligibleResolutions: resolutions,
        source: { id: record.source.id, host: record.source.host, label: record.source.label },
        review: { state: record.review.state, hasResponse: record.review.response !== null, reason: record.review.reason },
        delivery: { state: record.delivery.state, attempts: record.delivery.attempts,
          conversationId: record.delivery.conversationId, messageId: record.delivery.messageId, reason: record.delivery.reason },
        receipt: record.receipt, reconciliation: record.reconciliation ?? null,
      }
    })
    return {
      state: "ready", schemaVersion: version, revision, activeCount: active.count, capacityLimit: HOT_QUEUE_CAPACITY,
      uncertainCount, archivedCount: archived.count, reconciledCount: reconciled, entries,
      nextCursor: rows.length > options.limit
        ? `feedback:${Buffer.from(JSON.stringify({ after: page.at(-1)!.id, revision })).toString("base64url")}`
        : null,
    }
  } finally { database.close() }
}

export function openFeedbackStore(file: string): FeedbackStore {
  if (!path.isAbsolute(file) || path.normalize(file) !== file) refuse("database path")
  privateDirectory(path.dirname(file))
  try {
    const fd = fs.openSync(file, fs.constants.O_WRONLY | fs.constants.O_CREAT | fs.constants.O_EXCL | fs.constants.O_NOFOLLOW, 0o600)
    fs.closeSync(fd)
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error
  }
  privateFile(file)
  const database = openDatabase(file)
  try {
    const version = database.pragma("user_version", { simple: true })
    if (version !== 0 && version !== 1 && version !== 2) refuse("unsupported database schema")
    database.pragma("journal_mode = DELETE")
    database.pragma("busy_timeout = 1000")
    if (version !== 2) database.transaction(() => {
      if (version === 1) {
        database.prepare("SELECT id,actor,body_hash,data,archive_hash,conversation,message FROM feedback LIMIT 0").all()
      }
      database.exec(`CREATE TABLE IF NOT EXISTS feedback (
        id TEXT NOT NULL, actor TEXT NOT NULL, body_hash TEXT NOT NULL, data TEXT,
        archive_hash TEXT, conversation TEXT, message TEXT, PRIMARY KEY (actor, id)
      );
      CREATE UNIQUE INDEX IF NOT EXISTS feedback_reply ON feedback(actor, conversation, message)
        WHERE conversation IS NOT NULL AND message IS NOT NULL;
      CREATE TABLE IF NOT EXISTS feedback_meta (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL
      );
      INSERT OR IGNORE INTO feedback_meta VALUES(1, 0);
      CREATE TABLE IF NOT EXISTS feedback_reconciliation_requests (
        actor_id TEXT NOT NULL, request_id TEXT NOT NULL, hash TEXT NOT NULL, receipt TEXT NOT NULL,
        PRIMARY KEY(actor_id, request_id)
      );
      CREATE TABLE IF NOT EXISTS feedback_reconciliations (
        id TEXT PRIMARY KEY NOT NULL, feedback_id TEXT NOT NULL, actor TEXT NOT NULL, data TEXT NOT NULL
      );
      CREATE INDEX IF NOT EXISTS feedback_reconciliations_target ON feedback_reconciliations(actor, feedback_id);`)
      database.pragma("user_version = 2")
    }).immediate()
    feedbackRevision(database)
  } catch (error) { database.close(); throw error }
  const rowFor = (id: string, actorId: string): Row | undefined =>
    database.prepare("SELECT id, actor, body_hash, data, archive_hash FROM feedback WHERE id=? AND actor=?").get(id, actorId) as Row | undefined
  function read(id: string, actorId: string): FeedbackRecord | null {
    const row = rowFor(id, actorId)
    return row ? hydrateRow(database, file, row, 2) : null
  }
  function write(record: FeedbackRecord): void {
    const encoded = JSON.stringify(record)
    parse(encoded)
    let data: string | null = encoded
    let archiveHash: string | null = null
    if (record.delivery.state === "sent") {
      archiveHash = writeImmutableArchive(archivePath(file, record.id, record.actorId), encoded)
      data = null
    }
    database.prepare(`INSERT INTO feedback(id,actor,body_hash,data,archive_hash,conversation,message) VALUES(?,?,?,?,?,?,?)
      ON CONFLICT(actor,id) DO UPDATE SET data=excluded.data,archive_hash=excluded.archive_hash,
      conversation=excluded.conversation,message=excluded.message`).run(record.id, record.actorId, record.bodyHash, data, archiveHash,
      record.delivery.conversationId, record.delivery.messageId)
  }
  const transact = <T>(work: () => T): T => database.transaction(work).immediate()
  const owned = (id: string, actorId: string): FeedbackRecord => read(id, actorId) ?? refuse("unknown request")
  emitNervesEvent({ component: "senses", event: "senses.shepherd_feedback_store_opened",
    message: "opened private feedback custody", meta: { status: "ready" } })
  return {
    revision: () => feedbackRevision(database),
    read,
    submit(input) {
      if (!validInput(input)) refuse("invalid input schema")
      bounded(input.actorId, 512, "actor")
      bounded(input.agent, 256, "agent")
      bounded(input.receipt, 4096, "receipt")
      if (input.packet.feedback.length > 2000 || bytes(input.packet.context) > 8192 || bytes(input.packet.screen) > 16384) refuse("packet limit")
      return transact(() => {
        const prior = read(input.id, input.actorId)
        if (prior) {
          if (prior.bodyHash !== input.bodyHash) refuse("request ID has a different body")
          return prior
        }
        const count = database.prepare("SELECT COUNT(*) AS count FROM feedback WHERE data IS NOT NULL").get() as { count: number }
        if (count.count >= HOT_QUEUE_CAPACITY) refuse("hot queue capacity")
        const record: FeedbackRecord = { ...structuredClone(input),
          review: { state: "pending", owner: null, response: null, reason: null },
          delivery: { state: "pending", owner: null, attempts: 0, conversationId: null, messageId: null, reason: null } }
        if (bytes(record) + FUTURE_BYTES > MAX_BYTES) refuse("reserved response capacity")
        write(record)
        return structuredClone(record)
      })
    },
    pending() {
      const rows = database.prepare("SELECT id,actor FROM feedback WHERE data IS NOT NULL ORDER BY rowid").all() as Array<{ id: string; actor: string }>
      return rows.map(row => owned(row.id, row.actor)).filter(record => record.review.state === "pending" ||
        record.review.response !== null && record.delivery.state === "pending")
    },
    claimReview(id, actorId, owner) {
      bounded(owner, 256, "review owner")
      return transact(() => {
        const record = owned(id, actorId)
        if (record.review.state !== "pending") return null
        record.review = { ...record.review, state: "claimed", owner }
        write(record)
        return record
      })
    },
    completeReview(id, actorId, owner, response, uncertainty) {
      bounded(response, MAX_RESPONSE, "response")
      if (uncertainty !== undefined) bounded(uncertainty, 2048, "uncertainty")
      transact(() => {
        const record = owned(id, actorId)
        if (record.reconciliation) refuse("record already archived")
        if (record.review.state !== "claimed" || record.review.owner !== owner) refuse("review owner changed")
        record.review = { state: uncertainty === undefined ? "complete" : "uncertain", owner,
          response: redactSecrets(response), reason: uncertainty === undefined ? null : redactSecrets(uncertainty) }
        write(record)
      })
    },
    claimDelivery(id, actorId, owner) {
      bounded(owner, 256, "delivery owner")
      return transact(() => {
        const record = owned(id, actorId)
        if (record.reconciliation || !record.review.response || record.delivery.state !== "pending") return null
        record.delivery = { ...record.delivery, state: "unknown", owner, attempts: record.delivery.attempts + 1,
          reason: "awaiting transport acceptance" }
        write(record)
        return record
      })
    },
    completeDelivery(id, actorId, owner, delivery) {
      if (!["sent", "pending", "unknown"].includes(delivery.state)) refuse("delivery state")
      if (delivery.reason !== undefined) bounded(delivery.reason, 2048, "delivery reason")
      if (delivery.conversationId !== undefined) bounded(delivery.conversationId, 2048, "conversation")
      if (delivery.messageId !== undefined) bounded(delivery.messageId, 1024, "message")
      if (delivery.state === "sent" && (!delivery.conversationId || !delivery.messageId)) refuse("missing transport receipt")
      transact(() => {
        const record = owned(id, actorId)
        if (record.reconciliation) refuse("record already archived")
        if (record.delivery.state !== "unknown" || record.delivery.owner !== owner) refuse("delivery owner changed")
        record.delivery = { ...record.delivery, state: delivery.state, owner: null,
          conversationId: delivery.conversationId ?? null, messageId: delivery.messageId ?? null,
          reason: delivery.reason === undefined ? null : redactSecrets(delivery.reason) }
        write(record)
      })
    },
    reconcile(request) {
      if (!object(request) || !text(request.id) || !FEEDBACK_ID.test(request.id) || !identity(request.actorId) ||
        !object(request.actor) || request.actor.kind !== "local_owner_administration" || !identity(request.actor.actorId) ||
        request.actor.actorId !== request.actorId || request.approved !== true ||
        !identity(request.requestId) || request.requestId.length > 200 ||
        typeof request.expectedRevision !== "number" || !Number.isSafeInteger(request.expectedRevision) || request.expectedRevision < 0 ||
        !["archived_uncertain_review", "archived_uncertain_delivery"].includes(String(request.resolution)) ||
        typeof request.reason !== "string" || !request.reason.trim() || /[\x00-\x1f\x7f-\x9f]/.test(request.reason) ||
        bytes(request.reason.trim()) > MAX_REASON) {
        refuse("invalid feedback reconciliation authorization")
      }
      if (request.expectedConversationId !== undefined && request.expectedConversationId !== null) {
        bounded(request.expectedConversationId, 2048, "expected conversation")
      }
      const reason = redactSecrets(request.reason.trim())
      const hash = digest(JSON.stringify({
        operation: "reconcile_feedback", id: request.id, actorId: request.actorId,
        actor: { kind: request.actor.kind, actorId: request.actor.actorId },
        approved: true, resolution: request.resolution, reason, expectedRevision: request.expectedRevision,
        ...(request.expectedConversationId !== undefined ? { expectedConversationId: request.expectedConversationId } : {}),
      }))
      let mutated = false
      const result = transact(() => {
        const prior = database.prepare("SELECT hash,receipt FROM feedback_reconciliation_requests WHERE actor_id=? AND request_id=?")
          .get(request.actorId, request.requestId) as { hash: string; receipt: string } | undefined
        if (prior) {
          if (prior.hash !== hash) refuse("owner request ID was already used with different arguments")
          const parsed: unknown = JSON.parse(prior.receipt)
          if (!validReconciliationReceipt(parsed)) refuse("invalid reconciliation request receipt schema")
          return parsed
        }
        if (!validStoppedSense(request.sense)) refuse("reconciliation requires a fresh disabled and stopped sense proof")
        const currentRevision = feedbackRevision(database)
        if (currentRevision !== request.expectedRevision) refuse("reconciliation revision conflict")
        const row = rowFor(request.id, request.actorId)
        if (!row) refuse("unknown request")
        if (row.data === null) refuse("feedback record is already archived")
        const record = hydrateRow(database, file, row, 2)
        if (request.expectedConversationId !== undefined && record.delivery.conversationId !== request.expectedConversationId) {
          refuse("conversation binding mismatch")
        }
        const allowed = eligibleResolutions(record, false)
        if (!allowed.length) refuse("feedback record is not permanently uncertain")
        if (!allowed.includes(request.resolution)) refuse("reconciliation resolution does not match record uncertainty")
        const archiveDigest = writeImmutableArchive(archivePath(file, record.id, record.actorId), row.data)
        const nextRevision = currentRevision + 1
        database.prepare("UPDATE feedback_meta SET revision=? WHERE singleton=1").run(nextRevision)
        const receipt: FeedbackReconciliationReceipt = {
          revision: nextRevision, feedbackId: record.id, actorId: record.actorId, requestId: request.requestId,
          resolution: request.resolution, reason, originalReviewState: record.review.state,
          originalDeliveryState: record.delivery.state, conversationId: record.delivery.conversationId,
          messageId: record.delivery.messageId, receipt: record.receipt, archiveDigest, at: new Date(Date.now()).toISOString(),
        }
        const serialized = JSON.stringify(receipt)
        database.prepare("UPDATE feedback SET data=NULL,archive_hash=? WHERE actor=? AND id=?")
          .run(archiveDigest, record.actorId, record.id)
        database.prepare("INSERT INTO feedback_reconciliations(id,feedback_id,actor,data) VALUES(?,?,?,?)")
          .run(digest(JSON.stringify([record.actorId, request.requestId])), record.id, record.actorId, serialized)
        database.prepare("INSERT INTO feedback_reconciliation_requests(actor_id,request_id,hash,receipt) VALUES(?,?,?,?)")
          .run(record.actorId, request.requestId, hash, serialized)
        mutated = true
        return receipt
      })
      if (mutated) {
        emitNervesEvent({ component: "senses", event: "senses.shepherd_feedback_reconciled",
          message: "archived permanently uncertain feedback record without replay",
          meta: { resolution: result.resolution, originalReviewState: result.originalReviewState,
            originalDeliveryState: result.originalDeliveryState, revision: result.revision } })
      }
      return result
    },
    findReply(actorId, conversationId, messageId) {
      const row = database.prepare("SELECT id FROM feedback WHERE actor=? AND conversation=? AND message=?")
        .get(actorId, conversationId, messageId) as { id: string } | undefined
      return row ? read(row.id, actorId) : null
    },
    hasReply(messageId) {
      return database.prepare("SELECT 1 FROM feedback WHERE message=? LIMIT 1").get(messageId) !== undefined
    },
    close() { if (database.open) database.close() },
  }
}

export async function reconcileShepherdFeedback(
  agentRoot: string,
  request: FeedbackReconciliationRequest,
): Promise<FeedbackReconciliationReceipt> {
  const file = feedbackStorePath(agentRoot)
  if (!object(request) || !identity(request.actorId)) refuse("invalid feedback reconciliation authorization")
  const snapshot = readFeedbackSnapshot(file, { actorId: request.actorId, limit: 1 })
  if (snapshot.state === "missing") refuse("feedback store is missing")
  return withFileLock(path.dirname(file), "feedback-reconcile", () => {
    const store = openFeedbackStore(file)
    try { return store.reconcile(request) } finally { store.close() }
  })
}
