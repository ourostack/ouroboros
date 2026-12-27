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
import * as fs from "fs"
import * as path from "path"
import { getPrivateRuntimePendingDir, PRIVATE_RUNTIME_PENDING, type PendingMessage } from "../mind/pending"
import { emitNervesEvent } from "../nerves/runtime"
import { writeJsonAtomicSync } from "./atomic-file"
import { formatOutageDuration, OWNER_OUTAGE_THRESHOLD_MS } from "./daemon/owner-channel-outage"
import { tryAcquireSyncLockSync } from "./sync-lock"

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

function asRecord(value: unknown): Record<string, unknown> | null {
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

export function readBundleSyncFailure(agentRoot: string, deps: ReadBundleSyncHealthDeps = {}): BundleSyncFailure | null {
  return parseBundleSyncFailure(readJson(path.join(agentRoot, "state", "pending-sync.json"), deps.readFileSync ?? fs.readFileSync))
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

/** A transport category alone isn't a match: DNS failures can name different hosts. */
export function repeatsPushFailure(fetchError: string, failure: BundleSyncFailure): boolean {
  if (!/^git fetch (?:failed:|timed out)/i.test(fetchError)) return false
  const cause = pushCause(fetchError, "unknown")
  if (cause === "unknown" || cause !== pushCause(failure.error, failure.classification)) return false
  if (cause === "key") {
    const target = /(?:^|\s)([^\s:]+@[^\s:]+): permission denied \([^)]*publickey/i
    const fetched = target.exec(fetchError)?.[1]
    const pushed = target.exec(failure.error)?.[1]
    return !fetched || !pushed || fetched === pushed
  }
  const detail = (error: string) => error
    .replace(/^git (?:fetch|push) /, "")
    .replace(/^failed: could not check whether .+ is empty before pushing to it: git ls-remote /, "")
    .replace(/^timed out after \d+ ms$/, "timed out")
    .trim()
  return detail(fetchError) === detail(failure.error)
}

function parsePushStreak(value: unknown): PushStreak | undefined {
  const push = asRecord(value)
  if (!push || typeof push.firstFailedAt !== "string" || typeof push.consecutiveFailures !== "number") return
  const cause = Object.keys(PUSH_REASONS).find((key): key is PushStreak["cause"] => key === push.cause)
  if (!cause) return
  return {
    firstFailedAt: push.firstFailedAt, consecutiveFailures: push.consecutiveFailures, cause,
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
    cause: pushCause(failure.error, failure.classification),
  }
}

export function pushReason(push: PushStreak): string {
  if (push.cause !== "unknown") return PUSH_REASONS[push.cause]
  const code = push.exitCode === undefined ? "" : ` (exit code ${push.exitCode})`
  return `${PUSH_REASONS.unknown}${code}. While it is pending, ouro status shows the first line.`
}

/** Advisory files live below the private inbox, never among the work files that trigger a heartbeat. */
export function syncNoticeDir(pendingDir: string): string {
  return path.join(pendingDir, "bundle-sync")
}

interface SyncNoticeCursor {
  since: number | null
  timestamp: number
}

function readCursor(file: string): SyncNoticeCursor | null {
  if (!fs.statSync(file, { throwIfNoEntry: false })) return null
  const record = asRecord(JSON.parse(fs.readFileSync(file, "utf-8")))
  if (!record || typeof record.timestamp !== "number" || !(record.since === null || typeof record.since === "number")) {
    throw new Error("invalid bundle sync notice state")
  }
  return { since: record.since, timestamp: record.timestamp }
}

/** Sync and the daemon serialize transitions with the bundle lock. Only the final rename makes a notice claimable. */
function notifyBundleSync(agentRoot: string, failure: BundleSyncFailure | null, hasRemote: boolean): void {
  const state = path.join(agentRoot, "state")
  const cursor = path.join(state, "bundle-sync-notice.json")
  const staged = path.join(state, "bundle-sync-notice.pending")
  const pending = syncNoticeDir(getPrivateRuntimePendingDir(path.basename(agentRoot, ".ouro"), agentRoot))
  const publish = (next: SyncNoticeCursor) => {
    fs.mkdirSync(pending, { recursive: true })
    writeJsonAtomicSync(cursor, next)
    fs.renameSync(staged, path.join(pending, `${next.timestamp}-bundle-sync.json`))
    return next
  }
  // Restart on either side of the cursor write: finish the same rename, never recreate a claimed or settled file.
  const interrupted = readCursor(staged)
  let last = interrupted ? publish(interrupted) : readCursor(cursor)
  const now = Date.now()
  const queue = (since: number | null, content: string) => {
    const next = { since, timestamp: Math.max(now, (last?.timestamp ?? 0) + 1) }
    writeJsonAtomicSync(staged, {
      ...PRIVATE_RUNTIME_PENDING, ...next, from: "bundle sync", content,
    } satisfies PendingMessage & SyncNoticeCursor)
    last = publish(next)
  }

  const push = pushStreak(failure)
  if (failure && !push) return
  const since = push ? Date.parse(push.firstFailedAt) : null
  if (since !== null && (!Number.isFinite(since) || since > now)) return
  if (last && last.since !== null && last.since !== since) {
    // An unreadable record, missing checkout or disconnected remote is not evidence of recovery.
    if (!hasRemote || (!failure && fs.statSync(path.join(state, "pending-sync.json"), { throwIfNoEntry: false }))) return
    queue(null, fs.existsSync(path.join(state, "sync-first-push-held.json"))
      ? "The remote check recovered. My first bundle push is still waiting for approval."
      : `My bundle sync recovered from the failure that began at ${new Date(last.since).toISOString()}.`)
  }
  if (!failure || !push || since === null || last?.since === since) return
  // Two attempts and 15 min: Copilot 2026-12-27, give transient failures the owner outage grace period;
  // derived from the existing outage policy. A repeated key refusal needs an access check, not a longer wait.
  if (push.consecutiveFailures < 2 || (push.cause !== "key" && now - since < OWNER_OUTAGE_THRESHOLD_MS)) return
  const elapsed = now - since < 60_000 ? "less than a minute" : formatOutageDuration(now - since)
  queue(since, `At ${new Date(now).toISOString()} my bundle pushes had been failing for ${elapsed} (since ${new Date(since).toISOString()}). ${pushReason(push)}`)
}

/** Only the writer already holds the lock. Health checks and private turns never wait for it. */
export function reconcileSyncNotices(agentRoot: string, source: "writer" | "health" | "turn", hasRemote = false): void {
  try {
    const lock = source === "writer" ? undefined : tryAcquireSyncLockSync(agentRoot)
    if (lock && "busy" in lock) return
    try {
      // A push can complete after discovery. Never publish from the stale row.
      const failure = readBundleSyncFailure(agentRoot)
      // The turn doesn't probe Git. A new push streak is evidence of a transition, a missing file alone isn't.
      notifyBundleSync(agentRoot, failure, source === "turn" ? Boolean(failure) : hasRemote)
    } finally {
      lock?.release()
    }
  } catch (error) {
    emitNervesEvent({
      level: "warn", component: "heart", event: "heart.bundle_sync_notice_error",
      message: "could not queue the private bundle sync notice; the next check will retry",
      meta: { agentRoot, error: String(error) },
    })
  }
}

/**
 * Daemon health check over the managed agents' bundle sync rows. Bundles with
 * sync disabled are ignored. Sync trouble is a warning, never critical: the
 * agent still runs, but its bundle is not being backed up, which must stay
 * visible until someone fixes it.
 */
export function checkBundleSyncHealth(rows: readonly BundleSyncHealthRow[], bundlesRoot?: string): BundleSyncHealthCheck {
  const problems: string[] = []
  for (const row of rows) {
    if (!row.enabled) continue
    if (bundlesRoot && row.gitInitialized) {
      const agentRoot = path.join(bundlesRoot, `${row.agent}.ouro`)
      if (row.failure || fs.existsSync(path.join(agentRoot, "state", "bundle-sync-notice.json")) || fs.existsSync(path.join(agentRoot, "state", "bundle-sync-notice.pending"))) {
        reconcileSyncNotices(agentRoot, "health", Boolean(row.remoteUrl))
      }
    }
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
