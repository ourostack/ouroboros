import { closeSync, constants as fsConstants, fstatSync, lstatSync, mkdirSync, openSync, readSync } from "node:fs"
import * as path from "node:path"

import { writeFileAtomicSync } from "../heart/atomic-file"
import type { ProductAcceptanceMarker, ProductTelegramAcceptance, ProductTelegramTurnEvidence, TelegramEvidenceVersion } from "../heart/product/types"
import { emitNervesEvent } from "../nerves/runtime"
import { sanctuaryGroundingDigest } from "../senses/sanctuary-grounding"
import { canonicalEvidenceJson, telegramEvidenceDigest } from "../senses/telegram-evidence"

/** The receipts' names are in the ledgers already on disk and in the acceptance contract, so they keep them. */
const RECEIPT_SCHEMAS: Record<TelegramEvidenceVersion, string> = {
  v3: "sanctuary-telegram-turn-receipt-v3",
  v4: "sanctuary-telegram-turn-receipt-v4",
}
const TELEGRAM_TURN_LEDGER_MAX_BYTES = 4 * 1024 * 1024
const TELEGRAM_TURN_LEDGER_MAX_ROWS = 500
const TELEGRAM_TURN_LEDGER_MAX_ROW_BYTES = 16 * 1024
const telegramTurnLedgerTails = new Map<string, Promise<void>>()


export function butlerTelegramReceiptMac(identityKey: string, value: Record<string, unknown>): string {
  const unsigned = Object.fromEntries(Object.entries(value).filter(([key]) => key !== "receiptMac"))
  return telegramEvidenceDigest(identityKey, "v4", "receipt", canonicalEvidenceJson(unsigned))
}

function sameTelegramLedgerMetadata(left: import("node:fs").BigIntStats, right: import("node:fs").BigIntStats): boolean {
  return left.dev === right.dev
    && left.ino === right.ino
    && left.mode === right.mode
    && left.nlink === right.nlink
    && left.uid === right.uid
    && left.gid === right.gid
    && left.size === right.size
    && left.mtimeNs === right.mtimeNs
    && left.ctimeNs === right.ctimeNs
}

function readStableBoundedTelegramLedger(filePath: string, afterPreReadStat?: (filePath: string) => void): string | null {
  let handle: number
  try {
    handle = openSync(filePath, fsConstants.O_RDONLY | fsConstants.O_NOFOLLOW)
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
  try {
    const before = fstatSync(handle, { bigint: true })
    if (!before.isFile()) throw new Error("Telegram turn receipt ledger must be a regular file")
    if (before.size > BigInt(TELEGRAM_TURN_LEDGER_MAX_BYTES)) throw new Error("Telegram turn receipt ledger exceeds its bound")
    afterPreReadStat?.(filePath)
    const expectedBytes = Number(before.size)
    const content = Buffer.allocUnsafe(expectedBytes)
    let offset = 0
    while (offset < expectedBytes) {
      const bytesRead = readSync(handle, content, offset, expectedBytes - offset, offset)
      if (bytesRead === 0) throw new Error("Telegram turn receipt ledger changed during read")
      offset += bytesRead
    }
    const overflow = Buffer.allocUnsafe(1)
    const overflowBytes = readSync(handle, overflow, 0, 1, expectedBytes)
    const after = fstatSync(handle, { bigint: true })
    const pathAfter = lstatSync(filePath, { bigint: true })
    if (overflowBytes !== 0 || !sameTelegramLedgerMetadata(before, after)
      || !pathAfter.isFile() || pathAfter.dev !== before.dev || pathAfter.ino !== before.ino) {
      throw new Error("Telegram turn receipt ledger changed during read")
    }
    return content.toString("utf8")
  } finally {
    closeSync(handle)
  }
}

function validateTurnReceipt(value: Record<string, unknown>): void {
  const grounded = value.schemaVersion === RECEIPT_SCHEMAS.v4
  const exactKeys = ["completedAt", "deliveries", "deliveryCount", "errorCategory", "providerInvocationCount", "responseDigest", "scenarioHandleDigest", "schemaVersion", "sequenceDigest", "status", "toolInvocationCount", "toolResultDigests", "updateDigest", ...(grounded ? ["receiptMac", "toolGroundings"] : [])].sort()
  const deliveries = value.deliveries
  if (JSON.stringify(Object.keys(value).sort()) !== JSON.stringify(exactKeys)
    || (!grounded && value.schemaVersion !== RECEIPT_SCHEMAS.v3)
    || typeof value.scenarioHandleDigest !== "string" || !/^[0-9a-f]{64}$/u.test(value.scenarioHandleDigest)
    || (value.status !== "success" && value.status !== "error")
    || (value.status === "success"
      ? value.errorCategory !== null
      : typeof value.errorCategory !== "string" || value.errorCategory.length < 1 || value.errorCategory.length > 128)
    || ![value.updateDigest, value.sequenceDigest, value.responseDigest].every((digest) => typeof digest === "string" && /^[0-9a-f]{64}$/u.test(digest))
    || !Array.isArray(value.toolResultDigests) || value.toolResultDigests.length > 100 || !value.toolResultDigests.every((digest) => typeof digest === "string" && /^[0-9a-f]{64}$/u.test(digest))
    || !Array.isArray(deliveries) || deliveries.length > 100 || !deliveries.every((delivery) => {
      if (!delivery || typeof delivery !== "object" || Array.isArray(delivery)) return false
      const record = delivery as Record<string, unknown>
      return JSON.stringify(Object.keys(record).sort()) === JSON.stringify(grounded ? ["chunkDigest", "messageIdDigest", "redactedText", "utf16Units"] : ["chunkDigest", "messageIdDigest"])
        && typeof record.chunkDigest === "string" && /^[0-9a-f]{64}$/u.test(record.chunkDigest)
        && typeof record.messageIdDigest === "string" && /^[0-9a-f]{64}$/u.test(record.messageIdDigest)
        && (!grounded || (typeof record.redactedText === "string" && record.redactedText.length === record.utf16Units && record.utf16Units <= 1_200))
    })
    || (grounded && (!Array.isArray(value.toolGroundings) || value.toolGroundings.length !== 1 || !value.toolGroundings.every((raw) => {
      if (!raw || typeof raw !== "object" || Array.isArray(raw)) return false
      const record = raw as Record<string, unknown>
      if (JSON.stringify(Object.keys(record).sort()) !== JSON.stringify(["facts", "groundingDigest", "observedAt", "resultDigest", "sourceIdentityDigest", "toolName"]) || (record.toolName !== "unraid_get_system" && record.toolName !== "unraid_get_storage")
        || typeof record.resultDigest !== "string" || !/^[0-9a-f]{64}$/u.test(record.resultDigest) || typeof record.groundingDigest !== "string" || !/^[0-9a-f]{64}$/u.test(record.groundingDigest)
        || typeof record.sourceIdentityDigest !== "string" || !/^[0-9a-f]{64}$/u.test(record.sourceIdentityDigest) || typeof record.observedAt !== "string" || !Number.isFinite(Date.parse(record.observedAt)) || new Date(Date.parse(record.observedAt)).toISOString() !== record.observedAt
        || !record.facts || typeof record.facts !== "object" || Array.isArray(record.facts)) return false
      return sanctuaryGroundingDigest(record.facts as Record<string, unknown>) === record.groundingDigest && (value.toolResultDigests as string[]).includes(record.resultDigest)
    })))
    || (grounded && (typeof value.receiptMac !== "string" || !/^[0-9a-f]{64}$/u.test(value.receiptMac)))
    || ![value.providerInvocationCount, value.toolInvocationCount].every((count) => Number.isSafeInteger(count) && Number(count) >= 0 && Number(count) <= 1_000)
    || !Number.isSafeInteger(value.deliveryCount) || value.deliveryCount !== deliveries.length
    || typeof value.completedAt !== "string" || value.completedAt.length > 30 || !Number.isFinite(Date.parse(value.completedAt)) || new Date(Date.parse(value.completedAt)).toISOString() !== value.completedAt) throw new Error("Telegram turn receipt ledger row is invalid")
}

async function appendTurnReceipt(
  agentRoot: string,
  receipt: Record<string, unknown>,
  afterPreReadStat?: (filePath: string) => void,
): Promise<void> {
  const filePath = path.join(agentRoot, "state", "acceptance", "telegram-turns.ndjson")
  const previous = telegramTurnLedgerTails.get(filePath) ?? Promise.resolve()
  const current = previous.catch(() => undefined).then(() => {
    mkdirSync(path.dirname(filePath), { recursive: true, mode: 0o700 })
    let existing: string[] = []
    const raw = readStableBoundedTelegramLedger(filePath, afterPreReadStat)
    if (raw !== null) {
      existing = raw.split("\n").filter(Boolean)
      if (existing.length > TELEGRAM_TURN_LEDGER_MAX_ROWS || existing.some((line) => Buffer.byteLength(line) > TELEGRAM_TURN_LEDGER_MAX_ROW_BYTES)) throw new Error("Telegram turn receipt ledger is invalid")
      for (const line of existing) {
        validateTurnReceipt(JSON.parse(line) as Record<string, unknown>)
      }
    }
    validateTurnReceipt(receipt)
    const serialized = JSON.stringify(receipt)
    if (Buffer.byteLength(serialized) > TELEGRAM_TURN_LEDGER_MAX_ROW_BYTES) throw new Error("Telegram turn receipt exceeds its bound")
    const lines = [...existing, serialized].slice(-TELEGRAM_TURN_LEDGER_MAX_ROWS)
    let aggregateBytes = lines.reduce((total, line) => total + Buffer.byteLength(line) + 1, 0)
    while (aggregateBytes > TELEGRAM_TURN_LEDGER_MAX_BYTES && lines.length > 1) {
      aggregateBytes -= Buffer.byteLength(lines.shift()!) + 1
    }
    writeFileAtomicSync(filePath, `${lines.join("\n")}\n`)
  })
  telegramTurnLedgerTails.set(filePath, current)
  try { await current } finally { if (telegramTurnLedgerTails.get(filePath) === current) telegramTurnLedgerTails.delete(filePath) }
}

/** The two runs that ask the Butler about the house in fixed words, and must be answered from one tool's facts. */
function isGrounded(marker: ProductAcceptanceMarker): boolean {
  return marker.label === "unit-16d-whats-up" || marker.label === "unit-16d-1-space"
}

/** Writes one turn's receipt to the run's ledger. Telegram's ids go in as digests; a grounded run also keeps the redacted reply and the tool's facts. */
export async function recordButlerTelegramTurn(turn: ProductTelegramTurnEvidence, afterPreReadStat?: (filePath: string) => void): Promise<void> {
  const grounded = isGrounded(turn.marker)
  const digest = (purpose: string, value: string): string => telegramEvidenceDigest(turn.identityKey, grounded ? "v4" : "v3", purpose, value)
  const deliveries = turn.deliveries.map(({ messageId, text }) => {
    const redactedText = turn.redact(text)
    return { messageIdDigest: digest("delivery", String(messageId)), chunkDigest: digest("chunk", grounded ? redactedText : text), ...(grounded ? { redactedText, utf16Units: redactedText.length } : {}) }
  })
  const receipt: Record<string, unknown> = {
    schemaVersion: RECEIPT_SCHEMAS[grounded ? "v4" : "v3"],
    scenarioHandleDigest: turn.marker.scenarioHandleDigest,
    status: turn.status,
    errorCategory: turn.errorCategory,
    updateDigest: digest("update", `${turn.updateId}\0${turn.messageId}`),
    sequenceDigest: digest("sequence", String(turn.updateId)),
    responseDigest: digest("response", JSON.stringify(deliveries)),
    toolResultDigests: turn.toolReceipts.toolResultDigests,
    ...(grounded ? { toolGroundings: turn.toolReceipts.toolGroundings } : {}),
    providerInvocationCount: turn.providerInvocationCount,
    toolInvocationCount: turn.toolInvocationCount,
    deliveryCount: deliveries.length,
    deliveries,
    completedAt: new Date().toISOString(),
  }
  if (grounded) receipt.receiptMac = butlerTelegramReceiptMac(turn.identityKey, receipt)
  await appendTurnReceipt(turn.agentRoot, receipt, afterPreReadStat)
}

/** How the Butler's acceptance runs read and record his owner's Telegram turns. */
export const butlerTelegramAcceptance: ProductTelegramAcceptance = {
  evidenceVersion: (marker) => isGrounded(marker) ? "v4" : "v3",
  answeringTool: (marker, message) => {
    if (!isGrounded(marker)) return null
    const asked = message.normalize("NFKC").trim().toLocaleLowerCase("en-US")
    if (/^(?:what['’]?s up|status)\??$/u.test(asked)) return "unraid_get_system"
    return /^how much (?:space|storage) is left\??$/u.test(asked) ? "unraid_get_storage" : null
  },
  recordTurn: (turn) => recordButlerTelegramTurn(turn),
}

emitNervesEvent({ component: "daemon", event: "daemon.butler_telegram_receipts_loaded", message: "Butler Telegram receipts loaded", meta: {} })
