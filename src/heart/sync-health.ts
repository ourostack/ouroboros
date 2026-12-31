/**
 * Reads the two bundle sync records that post-turn sync leaves on disk and
 * turns them into one view for `ouro status` and the daemon health check:
 *
 *   - `state/pending-sync.json`: the last sync failed and nothing has
 *     succeeded since (written and cleared by `postTurnPush`).
 *   - `state/sync-skipped-files.json`: files sync left uncommitted because
 *     they are over `SYNC_FILE_SIZE_LIMIT_BYTES`.
 *
 * Reading never throws: an unreadable or malformed record reads as absent.
 */
import { createHash } from "crypto"
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../nerves/runtime"

interface SyncFailureStreak {
  firstFailedAt: string
  consecutiveFailures: number
}

const PUSH_REASONS = {
  key: "The remote refused my SSH key. I should check the deploy key's access; retrying alone won't restore it.",
  advanced: "The remote branch moved ahead of mine.",
  authentication: "The remote refused authentication.",
  network: "I couldn't reach the remote.",
  unknown: "Git reported an unrecognized push error",
}

export interface PushStreak extends SyncFailureStreak {
  cause: keyof typeof PUSH_REASONS
  detailHash?: string
  preflight?: boolean
  exitCode?: number
}

export interface BundleSyncFailure extends SyncFailureStreak {
  error: string
  classification: string
  lastFailedAt: string
  push?: PushStreak
}

export interface BundleSyncSkippedFile {
  path: string
  bytes: number
}

export interface BundleSyncHealth {
  failure: BundleSyncFailure | null
  skippedFiles: BundleSyncSkippedFile[]
}

export interface BundleSyncHealthCheck {
  name: string
  status: "ok" | "warn"
  message: string
}

export interface ReadBundleSyncHealthDeps {
  readFileSync?: (p: string, encoding: "utf-8") => string
}

function readJson(filePath: string, readFile: (p: string, encoding: "utf-8") => string): unknown {
  try {
    return JSON.parse(readFile(filePath, "utf-8")) as unknown
  } catch {
    return null
  }
}

export function asRecord(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : null
}

/**
 * Accepts both the on-disk `pending-sync.json` shape (`failedAt`) and the
 * `BundleSyncFailure` shape the daemon sends in status (`lastFailedAt`).
 */
export function parseBundleSyncFailure(value: unknown): BundleSyncFailure | null {
  const record = asRecord(value)
  if (!record || typeof record.error !== "string") return null
  const lastFailedAt = typeof record.failedAt === "string"
    ? record.failedAt
    : typeof record.lastFailedAt === "string" ? record.lastFailedAt : "unknown"
  const push = parsePushStreak(record.push)
  return {
    error: record.error,
    classification: typeof record.classification === "string" ? record.classification : "unknown",
    firstFailedAt: typeof record.firstFailedAt === "string" ? record.firstFailedAt : lastFailedAt,
    lastFailedAt,
    consecutiveFailures: typeof record.consecutiveFailures === "number" && record.consecutiveFailures > 0
      ? record.consecutiveFailures
      : 1,
    ...(push ? { push } : {}),
  }
}

/** Accepts the `sync-skipped-files.json` record or a bare array of files. */
export function parseBundleSyncSkippedFiles(value: unknown): BundleSyncSkippedFile[] {
  const files = Array.isArray(value) ? value : asRecord(value)?.files
  if (!Array.isArray(files)) return []
  return files.flatMap((entry): BundleSyncSkippedFile[] => {
    const file = asRecord(entry)
    if (!file || typeof file.path !== "string" || typeof file.bytes !== "number") return []
    return [{ path: file.path, bytes: file.bytes }]
  })
}

/** Keep the original fields, including the repair ref, when updating only the push state. */
export function readPendingSyncRecord(agentRoot: string, deps: ReadBundleSyncHealthDeps = {}): Record<string, unknown> | null {
  return asRecord(readJson(path.join(agentRoot, "state", "pending-sync.json"), deps.readFileSync ?? fs.readFileSync))
}

export function readBundleSyncFailure(agentRoot: string, deps: ReadBundleSyncHealthDeps = {}): BundleSyncFailure | null {
  return parseBundleSyncFailure(readPendingSyncRecord(agentRoot, deps))
}

export function readBundleSyncHealth(agentRoot: string, deps: ReadBundleSyncHealthDeps = {}): BundleSyncHealth {
  return {
    failure: readBundleSyncFailure(agentRoot, deps),
    skippedFiles: parseBundleSyncSkippedFiles(readJson(path.join(agentRoot, "state", "sync-skipped-files.json"), deps.readFileSync ?? fs.readFileSync)),
  }
}

/** First line of a git error, capped so one status line stays readable. */
export function summarizeSyncError(error: string): string {
  const firstLine = error.split("\n").map((line) => line.trim()).find((line) => line.length > 0) ?? "unknown"
  return firstLine.length > 160 ? `${firstLine.slice(0, 157)}...` : firstLine
}

export function formatMegabytes(bytes: number): string {
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`
}

export function describeSyncFailure(failure: BundleSyncFailure): string {
  return `sync failing since ${failure.firstFailedAt} (${failure.consecutiveFailures} attempt(s)): ${summarizeSyncError(failure.error)}`
}

export function describeSkippedFiles(files: BundleSyncSkippedFile[]): string {
  const listed = files.slice(0, 3).map((file) => `${file.path} (${formatMegabytes(file.bytes)})`).join(", ")
  const more = files.length > 3 ? `, and ${files.length - 3} more` : ""
  return `${files.length} file(s) too large to sync left uncommitted: ${listed}${more}`
}

/** The fields of a bundle sync row (`listBundleSyncRows`) the health check reads. */
export interface BundleSyncHealthRow {
  agent: string
  enabled: boolean
  gitInitialized?: boolean
  remoteUrl?: string
  failure?: BundleSyncFailure
  skippedFiles?: BundleSyncSkippedFile[]
}

export function refusedSyncKey(error: string): boolean {
  return /permission denied \([^)]*\bpublickey\b/i.test(error)
}

export function isBundlePushFailure(failure: Pick<BundleSyncFailure, "classification" | "error">): boolean {
  return failure.classification === "push_rejected" || /^git push (failed:|timed out|aborted)/i.test(failure.error)
}

// Never put arbitrary remote stderr (including URLs and remote-supplied instructions) in a private notice.
export function pushCause(error: string, classification: string): PushStreak["cause"] {
  if (refusedSyncKey(error)) return "key"
  if (classification === "push_rejected") return "advanced"
  if (classification === "auth-failed" || /authentication failed/i.test(error)) return "authentication"
  if (/timed out|could not resolve|connection refused|network is unreachable/i.test(error)) return "network"
  return "unknown"
}

/** Keep enough to match a fetch when the restore error occupies the status line, without copying remote stderr. */
export function pushDiagnosis(error: string, classification: string): Pick<PushStreak, "cause" | "detailHash"> {
  const cause = pushCause(error, classification)
  const detail = cause === "key"
    ? /(?:^|\s)([^\s:]+@[^\s:]+): permission denied \([^)]*publickey/i.exec(error)?.[1]
    : error.replace(/^git (?:fetch|push) /, "")
      .replace(/^failed: could not check whether .+ is empty before pushing to it: git ls-remote /, "")
      .replace(/^timed out after \d+ ms$/, "timed out")
      .trim()
  return detail ? { cause, detailHash: createHash("sha256").update(detail).digest("hex") } : { cause }
}

/** A transport category alone isn't a match: DNS failures can name different hosts. */
export function repeatsPushFailure(fetchError: string, failure: BundleSyncFailure): boolean {
  if (!/^git fetch (?:failed:|timed out)/i.test(fetchError)) return false
  const fetched = pushDiagnosis(fetchError, "unknown")
  const pushed = isBundlePushFailure(failure) ? pushDiagnosis(failure.error, failure.classification) : failure.push
  if (fetched.cause === "unknown" || fetched.cause !== pushed?.cause) return false
  if (fetched.cause === "key" && (!fetched.detailHash || !pushed.detailHash)) return true
  return fetched.detailHash === pushed.detailHash
}

export function parsePushStreak(value: unknown): PushStreak | undefined {
  const push = asRecord(value)
  if (!push || typeof push.firstFailedAt !== "string" || typeof push.consecutiveFailures !== "number") return
  const cause = Object.keys(PUSH_REASONS).find((key): key is PushStreak["cause"] => key === push.cause)
  if (!cause) return
  return {
    firstFailedAt: push.firstFailedAt, consecutiveFailures: push.consecutiveFailures, cause,
    ...(typeof push.detailHash === "string" && /^[a-f0-9]{64}$/.test(push.detailHash) ? { detailHash: push.detailHash } : {}),
    ...(push.preflight === true ? { preflight: true } : {}),
    ...(typeof push.exitCode === "number" && Number.isInteger(push.exitCode) ? { exitCode: push.exitCode } : {}),
  }
}

export function pushStreak(failure: BundleSyncFailure | null): PushStreak | undefined {
  if (!failure) return
  if (failure.push) return failure.push
  if (!isBundlePushFailure(failure)) return
  // A legacy pending push is the only evidence we have of its onset.
  return {
    firstFailedAt: failure.firstFailedAt, consecutiveFailures: failure.consecutiveFailures,
    ...pushDiagnosis(failure.error, failure.classification),
  }
}

export function pushReason(push: PushStreak, showsPushError = true): string {
  if (push.cause !== "unknown") return PUSH_REASONS[push.cause]
  const code = push.exitCode === undefined ? "" : ` (exit code ${push.exitCode})`
  const hint = showsPushError ? " While it is pending, ouro status shows the first line." : ""
  return `${PUSH_REASONS.unknown}${code}.${hint}`
}

/** Advisory files live below the private inbox, never among the work files that trigger a heartbeat. */
export function syncNoticeDir(pendingDir: string): string {
  return path.join(pendingDir, "bundle-sync")
}

/**
 * Daemon health check over the managed agents' bundle sync rows. Bundles with
 * sync disabled are ignored. Sync trouble is a warning, never critical: the
 * agent still runs, but its bundle is not being backed up, which must stay
 * visible until someone fixes it.
 */
export function checkBundleSyncHealth(rows: readonly BundleSyncHealthRow[]): BundleSyncHealthCheck {
  const problems: string[] = []
  for (const row of rows) {
    if (!row.enabled) continue
    if (row.failure) problems.push(`${row.agent}: ${describeSyncFailure(row.failure)}`)
    if (row.skippedFiles && row.skippedFiles.length > 0) problems.push(`${row.agent}: ${describeSkippedFiles(row.skippedFiles)}`)
  }
  if (problems.length === 0) {
    return { name: "bundle-sync", status: "ok", message: "bundle sync healthy" }
  }
  emitNervesEvent({
    level: "warn",
    component: "heart",
    event: "heart.bundle_sync_unhealthy",
    message: "bundle sync health check found problems",
    meta: { problems },
  })
  return { name: "bundle-sync", status: "warn", message: problems.join("; ") }
}
