/**
 * Tells the agent privately when its bundle pushes keep failing, and when they recover. Kept apart from sync-health, which
 * bundle discovery loads at startup: only these notices need the private inbox and the sync lock.
 */
import * as fs from "fs"
import * as path from "path"
import { getPrivateRuntimePendingDir, PRIVATE_RUNTIME_PENDING, type PendingMessage } from "../mind/pending"
import { emitNervesEvent } from "../nerves/runtime"
import { writeJsonAtomicSync } from "./atomic-file"
import { formatOutageDuration, OUTAGE_NOTICE_THRESHOLD_MS } from "./daemon/daemon-health"
import { asRecord, pushReason, pushStreak, readBundleSyncFailure, type BundleSyncFailure, type BundleSyncHealthRow } from "./sync-health"
import { tryAcquireSyncLockSync } from "./sync-lock"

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
  if (push.consecutiveFailures < 2 || (push.cause !== "key" && now - since < OUTAGE_NOTICE_THRESHOLD_MS)) return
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

/** The daemon's check reconciles every synced bundle that is failing or was last told of a failure. */
export function queueBundleSyncNotices(rows: readonly BundleSyncHealthRow[], bundlesRoot: string): void {
  for (const row of rows) {
    if (!row.enabled || !row.gitInitialized) continue
    const agentRoot = path.join(bundlesRoot, `${row.agent}.ouro`)
    if (row.failure || fs.existsSync(path.join(agentRoot, "state", "bundle-sync-notice.json")) || fs.existsSync(path.join(agentRoot, "state", "bundle-sync-notice.pending"))) {
      reconcileSyncNotices(agentRoot, "health", Boolean(row.remoteUrl))
    }
  }
}
