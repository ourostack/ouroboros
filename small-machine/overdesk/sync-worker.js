// The background push worker (M4-6 "agents never fight the
// desk" Part 3, spec.md §2 "Background push, one retry", controller ruling
// 1). A write tool's own `commitPaths` call is synchronous; pushing the
// result to the remote is not — `schedulePush` hands that off to a fully
// detached, unref'd child process (`mcp/scripts/sync-push.js`) so a push
// outlives the short-lived MCP tool call that scheduled it (Review Focus:
// "the push worker outliving its parent", pinned by this module's own
// tests).
//
// Saves from one server share a detached worker for as long as it has not started to look at the desk: through its
// debounce, and while it waits for the worker before it to end. So one server has one worker at work per desk. Other
// processes remain independent: the same commits on the same base always build the same commit, branch and pull request.
//
// A worker holds about 120 MB, so while it only waits it is a small shell (`WAIT_THEN_PUSH`), which becomes the worker
// when its turn comes. The shell is detached like the worker, so a save is still pushed when its server is killed.
//
// The push: sleep `debounceMs` (letting a burst of
// near-simultaneous commits land before the one push this coalesces them
// into), commit the task log entries waiting for a commit once they are
// quiet (`runtime/append-lane.js`), then deliver (`runtime/deliver.js`) in a loop until nothing local is
// left undelivered. Delivery never touches the shared checkout's working tree:
// a fast-forward is pushed as it is, and anything else is replayed onto the
// remote in a private worktree, with conflicts on Desk's own cards and logs
// resolved there, then pushed; the shared checkout follows only the way `git
// checkout` would, never over another session's uncommitted or untracked
// file. A push that still cannot happen (refused credentials, an unreachable
// remote, a conflict Desk cannot resolve) records the blocked state, its
// reason and the number of commits left local for `desk_status`, the tool
// replies (`deskPushNote`) and boot, and queues the detached Desk-problem filer
// (`mcp/scripts/file-desk-problem.js`, mechanism `desk-sync`) for a Desk
// defect -- never `--force`, and filing is queued, never awaited inline. The
// loop's own re-check of what is undelivered, each time through, is what
// makes the worker look for new commits before it ends, so a commit that
// lands while it is pushing is never left behind.
//
// Every Git call here is bounded by a ~10s timeout and runs with
// `GIT_TERMINAL_PROMPT=0`, so a hung hook, a held Git lock or a credential
// prompt can never block the worker indefinitely — mirrors `util/git-
// stage.js`'s own `GIT_TIMEOUT_MS`. `spawnGit` is an injectable seam over
// `node:child_process`'s `spawnSync`, for tests only; real callers never
// pass it.

import { randomUUID } from "node:crypto"
import { spawn, spawnSync } from "node:child_process"
import { copyFileSync, existsSync, lstatSync, mkdirSync, readdirSync, readFileSync, statSync, unlinkSync, writeFileSync } from "node:fs"
import * as path from "node:path"
import { fileURLToPath } from "node:url"
import { isDeepStrictEqual } from "node:util"

import { lastStartRootKey, resolveDeskStateDir } from "./last-start.js"
import { formatDeskProblem } from "./index-drift.js"
import { clearCheckout, crewCountSource, recordedPublication, settleSaves, settlementDiagnostic } from "./unmerged-saves.js"
import { argvSafeReason, scrubGitFailureDetail, scrubPublicGitText } from "./argv-safe-reason.js"
import { shouldLaunchFiler } from "./filer-throttle.js"
import { DESK_TEST_REAL_STATE, assertNotRealStateUnderTest } from "./test-state-guard.js"
import { renameWithRetry } from "../util/rename-retry.js"
import { updateFileSync } from "../util/update-file.js"
import { redactCredentialLikeText } from "../util/redact.js"
import { createGitReader } from "./git-read-worker.js"
import { gitDirs, readUpstreamRefs } from "./fast-refs.js"
import { deskFailure } from "./desk-failure.js"
import { PUBLICATION_SLO_MS, publicationRecovery } from "./pr-publication.js"
import { publicationDeferred } from "./publication-mode.js"
import { defaultBranchForPublication, deliveryIsPublication, recoverCardPublication } from "../util/main-publish.js"
import { recoverWorktreePublication } from "./worktree-publication.js"
import { isLinkedCheckout } from "../util/paths.js"
import { isCrewWorkspace } from "../desk/crew-roster.js"
import { NOT_A_DESK_DEFECT, blockedWords, catchUpBehind, deliver, gitEnv, holdsUpstream, readUndeliveredCommits, undeliveredCommits } from "./deliver.js"
import { blockingEntriesFor, formatBlockingSummary, owningTasksOf } from "./admission-isolation.js"
import { commitWaitingLogs, settleLogs, waitingLogs } from "./append-lane.js"
import { findNewerReleaseScript } from "./newest-release.js"
import { axCli } from "./ax-cli.js"

const GIT_TIMEOUT_MS = 10_000
export const DEFAULT_DEBOUNCE_MS = 2000

const SYNC_PUSH_SCRIPT = fileURLToPath(new URL("../../scripts/sync-push.js", import.meta.url))
const FILE_DESK_PROBLEM_SCRIPT = fileURLToPath(new URL("../../scripts/file-desk-problem.js", import.meta.url))

function run(spawnGit, root, args) {
  return spawnGit("git", ["-C", root, ...args], { windowsHide: true,
    encoding: "utf8",
    timeout: GIT_TIMEOUT_MS,
    env: gitEnv(),
  })
}

// ---------------------------------------------------------------------------
// Where the worker keeps its records.
// ---------------------------------------------------------------------------

/** Where Desk's last successful fetch time for this root is recorded: its own file, so that write never rewrites the pull record. */
function fetchOkPath({ root, env }) {
  return path.join(resolveDeskStateDir({ env }), "sync", `${lastStartRootKey(root)}.fetch-ok.json`)
}

/** Where this root's last sync outcome is recorded, for `desk_status` to read (never a network call — see status.js). */
export function syncStatusPath({ root, env }) {
  return path.join(resolveDeskStateDir({ env }), "sync", `${lastStartRootKey(root)}.status.json`)
}

// A marker that a task log entry was written and may not be committed yet. It lets a pull skip looking for waiting logs (a
// whole-tree Git call) when nothing here wrote one; the first pull of each process still looks, for entries older Desks left.
function logsPendingPath({ root, env }) {
  return path.join(resolveDeskStateDir({ env }), "sync", `${lastStartRootKey(root)}.logs-pending`)
}

export function markLogsPending({ root, env }) {
  try {
    const file = logsPendingPath({ root, env })
    mkdirSync(path.dirname(file), { recursive: true })
    writeFileSync(file, "")
  } catch {
    // The worker commits the entry anyway; the marker only saves a pull a look.
  }
}

export function logsMayBePending({ root, env }) {
  return existsSync(logsPendingPath({ root, env }))
}

export function clearLogsPending({ root, env }) {
  try { unlinkSync(logsPendingPath({ root, env })) } catch { /* already gone */ }
}

function readJsonIfPresent(file) {
  try {
    return JSON.parse(readFileSync(file, "utf8"))
  } catch {
    return null
  }
}

// ---------------------------------------------------------------------------
// Local Git reads the worker (and `desk_status`) use — never a network call.
// ---------------------------------------------------------------------------

/** True when `root` has at least one Git remote configured. */
export function hasRemoteConfigured(root, spawnGit) {
  const result = run(spawnGit, root, ["remote"])
  return result.status === 0 && result.stdout.trim() !== ""
}

/** `{ ahead, behind }` against the current branch's upstream, or `null` when there is none (no push target). */
export function aheadBehindCounts({ root, spawnGit }) {
  const result = run(spawnGit, root, ["rev-list", "--left-right", "--count", "@{u}...HEAD"])
  if (result.status !== 0 || typeof result.stdout !== "string") return null
  return parseAheadBehind(result.stdout)
}

function parseAheadBehind(stdout) {
  const [behind, ahead] = stdout.trim().split(/\s+/u).map((value) => Number.parseInt(value, 10))
  return { ahead: Number.isFinite(ahead) ? ahead : 0, behind: Number.isFinite(behind) ? behind : 0 }
}

// The same two reads without blocking the caller's thread: desk_status runs on the thread that answers the host, and starting a Git process there holds every other request until the operating system has created it, even through an asynchronous call (see git-read-worker.js). A read that cannot run answers as a failed one.
/** Says once, on stderr, that the Git read worker cannot run: its failed reads look the same as a desk with no remote. */
export function reportGitReadFailure(reason) {
  process.stderr.write(`[desk-mcp] sync status: ${reason}. desk_status treats a Git read that cannot run as failed, so it may report "no remote configured" for a desk that has a remote.\n`)
}

const gitReads = createGitReader({ onError: reportGitReadFailure })

// `signal` is the status run that asks. Once it aborts, the read throws its reason instead of answering: a read that was killed or never started looks the same as a desk with no remote, and that must not reach a status payload.
async function runAsync(root, args, signal) {
  signal?.throwIfAborted()
  const result = await gitReads.read({ root, args, env: { ...gitEnv(), GIT_NO_REPLACE_OBJECTS: "1" }, timeoutMs: GIT_TIMEOUT_MS }, { signal })
  signal?.throwIfAborted()
  return result
}

/** Start the Git read worker now, so a status run's first read does not wait for it. desk_status answers from a 90 ms budget, and a worker started at the first read spent most of it. */
export function warmStatusGitReads() {
  gitReads.warm()
}

/** Resolves when no Git read asked with `signal` is still running. */
export function waitForStatusGitReads(signal) {
  return gitReads.settled(signal)
}

export async function hasRemoteConfiguredAsync(root, { signal } = {}) {
  const result = await runAsync(root, ["remote"], signal)
  return result.status === 0 && result.stdout.trim() !== ""
}

export async function aheadBehindCountsAsync({ root, signal }) {
  const result = await runAsync(root, ["rev-list", "--left-right", "--count", "@{u}...HEAD"], signal)
  return result.status === 0 ? parseAheadBehind(result.stdout) : null
}

/** True only when Git positively says this checkout has no push target (not a Git repository, no remote, or no upstream configured for its branch); a read that failed is not absence. */
export function upstreamAbsent(root, spawnGit, remotes = run(spawnGit, root, ["remote"])) {
  if (remotes.status === 0 && remotes.stdout.trim() === "") return true
  if (remotes.status === 128 && /not a git repository/iu.test(String(remotes.stderr))) return true
  const branch = run(spawnGit, root, ["symbolic-ref", "-q", "--short", "HEAD"])
  // A detached HEAD has no upstream.
  if (branch.status === 1) return true
  if (branch.status !== 0) return false
  const name = branch.stdout.trim()
  const merge = run(spawnGit, root, ["config", "--get", `branch.${name}.merge`])
  // `git config --get` exits 1 for a key that is not set.
  if (merge.status === 1) return true
  if (merge.status !== 0) return false
  const remote = run(spawnGit, root, ["config", "--get", `branch.${name}.remote`])
  return remote.status === 1
}

function canPush(root, spawnGit) {
  return hasRemoteConfigured(root, spawnGit) && aheadBehindCounts({ root, spawnGit }) !== null
}

// ---------------------------------------------------------------------------
// Recording the outcome for `desk_status`, and filing a Desk problem.
// ---------------------------------------------------------------------------

// Never throws: a status write that cannot be persisted -- an unwritable folder, or, under a node:test run, the
// state guard refusing a real, non-temp state home -- costs the next reader a recorded status, never a crash. A
// caller (`runPushWorker`, `finalUnpushedCheck`) that has already computed its own answer from Git still returns
// that answer; only the recording is best-effort.
//
// Several processes change this record (a push worker, a boot sync, tool calls), so it is changed through `updateFileSync`, which drops
// nobody's fields and never waits. `fetchOkPath`'s fetch time keeps its own file.
// A status record larger than this, or one that is not a regular file holding a JSON object, is set aside, not parsed.
const STATUS_MAX_BYTES = 1024 * 1024
// How many set-aside invalid records are kept; the oldest go first.
const INVALID_STATUS_KEPT = 3

/** Keeps `INVALID_STATUS_KEPT` set-aside records beside `file`: `protect` (the one just made, whatever its name sorts as) and the newest others. Best effort. */
function pruneInvalidStatusFiles(file, protect = null) {
  const dir = path.dirname(file)
  const prefix = `${path.basename(file)}.invalid-`
  const kept = readdirSync(dir).filter((name) => name.startsWith(prefix) && name !== protect).sort()
  for (const name of kept.slice(0, -(INVALID_STATUS_KEPT - (protect === null ? 0 : 1)))) {
    try {
      unlinkSync(path.join(dir, name))
    } catch {
      // Not removable: it stays, and the next write tries again.
    }
  }
}

/** Moves an invalid status record aside, so its evidence stays. Throws if it cannot, as the write that follows would fail the same way. */
function keepInvalidCopy(file) {
  let backup = null
  try {
    if (!lstatSync(file).isFile()) return
    backup = `${file}.invalid-${new Date().toISOString().replace(/:/gu, "-")}-${randomUUID().slice(0, 8)}`
    copyFileSync(file, backup)
  } catch (error) {
    throw new Error(deskFailure({
      code: "sync_warning_backup_failed",
      thing: "the unreadable record of unmerged-save size warnings could not be backed up, so it was not replaced",
      probably: `the folder is full, read-only or not writable (${error.code})`,
      look: "the unreadable record is still in place and Desk still reports sizes as unverified",
      keepWorking: "local commits and saves are preserved; nothing was changed",
      fix: "free space or fix the permissions of the Desk state folder, then run the same call again",
    }))
  }
  try {
    pruneInvalidStatusFiles(file, path.basename(backup))
  } catch {
    // Pruning only trims older backups; the new backup above already exists.
  }
}

function setAsideInvalidStatus(file) {
  renameWithRetry(file, `${file}.invalid-${new Date().toISOString().replace(/:/gu, "-")}-${randomUUID().slice(0, 8)}`)
  pruneInvalidStatusFiles(file)
}

/** The JSON object in `text`, or null. */
function jsonObject(text) {
  try {
    const value = JSON.parse(text)
    return value !== null && typeof value === "object" && !Array.isArray(value) ? value : null
  } catch {
    return null
  }
}

/** Sets aside anything at `file` that is not a regular file holding a JSON object of at most `STATUS_MAX_BYTES`, so it can never block a later write. */
function clearInvalidStatus(file) {
  let stats
  try {
    stats = lstatSync(file)
  } catch {
    return
  }
  if (!stats.isFile() || stats.size > STATUS_MAX_BYTES || jsonObject(readFileSync(file, "utf8")) === null) setAsideInvalidStatus(file)
}

/** Merges `patch` into the JSON file at `file`: an object, or a function of the record as it is at the moment of the write, called again if another writer got in first. */
export function updateSyncStatus(root, env, patch, file = syncStatusPath({ root, env })) {
  try {
    assertNotRealStateUnderTest(path.dirname(file), { env })
  } catch (error) {
    // istanbul ignore next -- assertNotRealStateUnderTest's own contract is "throws an Error with
    // .code = DESK_TEST_REAL_STATE; never throws otherwise", so this rethrow has no other error to see.
    if (error.code !== DESK_TEST_REAL_STATE) throw error
    return null
  }
  mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
  clearInvalidStatus(file)
  let next
  updateFileSync(file, (text) => {
    const current = jsonObject(text) ?? {}
    next = { ...current, ...(typeof patch === "function" ? patch(current) : patch) }
    return `${JSON.stringify(next)}\n`
  }, { newestWins: true })
  return next
}

/** Where this root's publication size warnings are kept: diagnostic evidence beside the status record, not a second saves list. */
export const syncWarningsPathForKey = (env, key) => path.join(resolveDeskStateDir({ env }), "sync-warnings", `${key}.json`)
export const syncWarningsPath = ({ root, env }) => syncWarningsPathForKey(env, lastStartRootKey(root))

// Windows (and a dangling link anywhere) reports ENOENT for a path under something that is not a folder, so a missing file is absence only when
// it is not there itself (a link to nothing is there) and the nearest ancestor that exists is a usable folder.
const lstatCode = (target) => {
  try {
    lstatSync(target)
    return ""
  } catch (error) {
    return String(error.code)
  }
}
const usableFolder = (target) => {
  try { return statSync(target).isDirectory() } catch { return false }
}
export function missingIsAbsence(file) {
  if (lstatCode(file) !== "ENOENT") return false
  for (let dir = path.dirname(file); ; dir = path.dirname(dir)) {
    if (lstatCode(dir) !== "ENOENT" || path.dirname(dir) === dir) return usableFolder(dir)
  }
}

// A JSON object, read so that only a missing file is "none"; anything else that cannot be read as one is "unreadable", never absent.
export function readCheckedObject(file) {
  let text
  try {
    text = readFileSync(file, "utf8")
  } catch (error) {
    return { state: error?.code === "ENOENT" && missingIsAbsence(file) ? "none" : "unreadable" }
  }
  try {
    const value = JSON.parse(text)
    return value !== null && typeof value === "object" && !Array.isArray(value) ? { state: "present", value } : { state: "unreadable" }
  } catch {
    return { state: "unreadable" }
  }
}

const warningEntryValid = (entry) => entry !== null && typeof entry === "object" && ["id", "url", "at", "reason"].every((key) => typeof entry[key] === "string")

function warningRecord(file, read = readCheckedObject(file)) {
  if (read.state !== "present") return read
  const { entries, overflow, lost, token, root } = read.value
  if (!Array.isArray(entries) || !entries.every(warningEntryValid) || !Number.isInteger(overflow) || overflow < 0 || typeof token !== "string" || (lost !== undefined && typeof lost !== "boolean")) return { state: "unreadable" }
  return { state: "present", entries, overflow, lost: lost === true, token, ...(typeof root === "string" ? { root } : {}) }
}

/**
 * The publication size warnings of this desk's root: `{ state: "none" }` only when there is no record, `{ state: "unreadable" }`
 * when one exists but cannot be read as one, else `{ state: "present", entries, overflow, lost, token }`: at most a bounded number of
 * `{ id, url, at, reason }`, how many more were not kept, whether an earlier record was lost, and `token`, which changes whenever
 * that root-level uncertainty does. Local read.
 */
export const readSyncWarnings = ({ root, env }) => warningRecord(syncWarningsPath({ root, env }))

/**
 * Changes the warning record. `change` gets the record as it is now (`{ entries, overflow, lost, token }`, or an empty one) and
 * returns the new one, or null to leave it; it runs again when another writer got in first. A record that exists but cannot be read is set aside, never replaced as if empty: the new one
 * says `lost`. Returns the record written, or null when nothing was written (the test guard or no change).
 */
export function updateSyncWarnings({ root, env }, change) {
  const file = syncWarningsPath({ root, env })
  try {
    assertNotRealStateUnderTest(path.dirname(file), { env })
  } catch (error) {
    // istanbul ignore next -- see updateSyncStatus.
    if (error.code !== DESK_TEST_REAL_STATE) throw error
    return null
  }
  mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
  let next = null
  let kept = false
  updateFileSync(file, (text) => {
    const value = jsonObject(text)
    const read = text === null ? warningRecord(file) : warningRecord(file, value === null ? { state: "unreadable" } : { state: "present", value })
    let current = { entries: [], overflow: 0, lost: false, token: randomUUID() }
    if (read.state === "present") current = read
    else if (read.state === "unreadable") current = { ...current, lost: true }
    next = change(current)
    // A record just set aside is never left as absence, even when the change itself had nothing to do.
    if (next === null && read.state === "unreadable") next = { ...current, token: randomUUID() }
    if (next === null) return null
    const record = `${JSON.stringify({ ...next, root })}\n`
    // The unreadable record stays in place (so readers still see it) until the replacement is installed; a copy keeps its bytes.
    if (read.state === "unreadable" && !kept) {
      keepInvalidCopy(file)
      kept = true
    }
    return record
  }, { newestWins: true })
  return next
}

/** The warning record of every desk on this machine, by root key: `{ key, record }` for each, where `record` is as `readSyncWarnings` returns. */
export function allSyncWarnings({ env }) {
  const dir = path.dirname(syncWarningsPathForKey(env, "x"))
  let names
  try {
    names = readdirSync(dir)
  } catch (error) {
    return error?.code === "ENOENT" && missingIsAbsence(path.join(dir, "x")) ? [] : [{ key: null, record: { state: "unreadable" } }]
  }
  return names.filter((name) => name.endsWith(".json")).map((name) => ({ key: name.slice(0, -5), record: warningRecord(path.join(dir, name)) }))
}

/**
 * Records how the last desk sync (`syncWorkspace`'s fetch) ended, for `desk_status`'s one health word: a failed pull
 * changes no ahead/behind count, so without this record `desk_status` reads "in sync" beside a boot that said
 * `degraded`. A synced outcome clears the record; so does a later successful push. A pull that really happened also
 * records `last_success_at`, which boot shows as "local desk is as of": FETCH_HEAD cannot say that, because a failed
 * fetch touches it too. A desk with nothing to sync against records no success time. Best effort, never throws.
 */
export function recordPullOutcome({ root, env, result }) {
  try {
    const failed = result?.state === "unresolved"
    const at = new Date().toISOString()
    updateSyncStatus(root, env, {
      last_pull: failed ? { state: "unresolved", reason: result.reason ?? null, cause: result.cause ?? null, at } : null,
      ...(failed || result?.nothingToSync ? {} : { last_success_at: at }),
    })
  } catch {
    // The record is a convenience for the next reader, never a reason to fail a sync.
  }
}

/**
 * Records that Desk's own fetch of the desk's remote succeeded (`fastForwardStateBranch`), as `last_fetch_ok_at`, in its
 * own file (`fetchOkPath`) so it can never overwrite the pull record with a stale copy. `at` is when the fetch STARTED
 * (ISO text): a pull that failed after the fetch began is not proven reachable by it. `desk_status` counts it as
 * proof of reachability only for a failure caused by reachability. It is Desk's own record, not Git's `FETCH_HEAD`,
 * which a failed fetch rewrites too. Best effort, never throws.
 */
export function recordFetchOk({ root, env, at }) {
  try {
    updateSyncStatus(root, env, { last_fetch_ok_at: at }, fetchOkPath({ root, env }))
  } catch {
    // The record is a convenience for the next reader, never a reason to fail a fetch.
  }
}

/** When Desk's last successful fetch started (ISO text), or `null`. Never throws. */
export function readFetchOkAt({ root, env }) {
  return readJsonIfPresent(fetchOkPath({ root, env }))?.last_fetch_ok_at ?? null
}

/** `desk_status`'s own read of the worker's last recorded outcome, or `null` when nothing has run yet. Never throws. */
export function readSyncStatus({ root, env }) {
  return readJsonIfPresent(syncStatusPath({ root, env }))
}

function changedBlock(current, observed) {
  return !isDeepStrictEqual(current?.crew_delivery, observed?.crew_delivery) ||
    current?.blocked === true && ["blocked", "at", "reason", "error", "error_detail", "unpushed", "publication", "paths", "blocking", "partial_delivery", "quarantine", "pending_isolations"]
    .some(key => !isDeepStrictEqual(current[key], observed?.[key]))
}

function verifiedRefusal(status) {
  const { crew_delivery: delivery, publication, unpushed } = status
  const target = status.blocked_count_target ?? delivery.target
  return status.blocked && status.reason === "publication_blocked" && !delivery.candidate && unpushed > 0 &&
    status.blocked_count_source === crewCountSource(delivery, { head: delivery.head, target }, unpushed) &&
    (isDeepStrictEqual(publication, delivery.prefix) ||
      delivery.batches.some(batch => batch.head === publication?.head && batch.merge === publication.merge))
}

function changedCheckout(current, observed) {
  if (changedBlock(current, observed)) return true
  if (!current?.crew_delivery) return false
  if (["blocked", "unmerged_saves", "publication", "delivered", "checkout", "partial_delivery", "quarantine", "pending_isolations"]
    .some(key => !isDeepStrictEqual(current[key], observed[key]))) return true
  // Session end can recount an unchanged refusal against a newer fetch. Both
  // counts must still identify the same saves before we retire the checkpoint.
  if (current.blocked_count_source === observed.blocked_count_source && current.blocked_count_target === observed.blocked_count_target) return false
  return !verifiedRefusal(current) || !verifiedRefusal(observed)
}

const blockedCount = (unpushed, queue) => ({ unpushed, blocked_count_source: queue?.counted, blocked_count_target: queue?.countedTarget })

export function caughtUpStatus(current, checkout, observed) {
  if (changedCheckout(current, observed)) return {}
  const settled = checkout.settled && current?.publication?.head === checkout.settled &&
    isDeepStrictEqual(current.publication, observed?.publication)
  const merged = checkout.followed && current?.publication?.source_head === checkout.followed && current.publication.merge &&
    isDeepStrictEqual(current.publication, observed?.publication)
  const refused = checkout.followed && !checkout.backup && current?.crew_delivery?.head === checkout.followed && verifiedRefusal(current)
  const setAside = checkout.unpublished && current?.crew_delivery && current.reason === "conflict"
  const resolved = setAside || refused || current?.reason === "publication_unverified" || ((settled || merged) && current.reason === "publication_blocked")
  return {
    delivered: [], checkout, crew_delivery: undefined, ...(settled ? { publication: null } : {}),
    ...(setAside ? { paths: [], blocking: [] } : {}),
    ...(resolved ? { blocked: false, reason: null, ...blockedCount(0), error: null, error_detail: null } : {}),
  }
}

/** The status record, told apart: `"none"` only when there is no file, `"unreadable"` when one exists but cannot be read as a JSON object, else `"present"`. Local read. */
export const syncStatusState = ({ root, env }) => readCheckedObject(syncStatusPath({ root, env })).state

function text(value) {
  return typeof value === "string" && value.trim() !== "" ? value : null
}

/**
 * Queues the detached Desk-problem filer (mechanism `desk-sync`) — the same
 * "launch it, never await it inline" shape `boot-checks.cjs`'s own
 * detached repair launcher uses for the identical reason: a real filing
 * attempt is an account lookup plus `gh` calls that can run for tens of
 * seconds, and this worker has already done its job by the time a push is
 * blocked. Never throws — a failure to even launch the filer must never
 * become a new failure of its own. `reason` and `host` are always supplied
 * by this module's own one caller (`runPushWorker`, below); `spawnImpl` is a
 * test seam only — every test injects one, since the real default really
 * shells out toward `gh` and could actually file a GitHub issue.
 *
 * `reason`'s raw text never becomes an argument on the detached filer's own
 * command line unredacted (fix round, spec.md §1 Part 5): `ps` shows a
 * process's argv to every account on the machine, not just this session, so
 * it is narrowed through `argvSafeReason` first, the same way `boot-
 * checks.cjs`'s own filing call sites already do. `shouldLaunchFiler`
 * throttles the actual *spawn* to once per hour per reason, matching `boot-
 * checks.cjs`'s own cooldown — the caller still gets a `file` field back
 * either way, since a filing that is merely deduped is not itself a new
 * failure to report.
 */
export function queueDeskProblemFiling({ root, env, reason, host, fixAttempt = "not recorded", spawnImpl }) {
  const safeReason = argvSafeReason(reason)
  const safeFixAttempt = argvSafeReason(fixAttempt) || "not recorded"
  if (!shouldLaunchFiler({ env, mechanism: "desk-sync", signature: safeReason })) {
    return { file: "filing already queued (within the last hour)" }
  }
  try {
    // istanbul ignore next -- see the doc comment above: the real default is
    // exercised only by the real filer in production, never by a test.
    const spawnChild = spawnImpl ?? spawn
    const child = spawnChild(process.execPath, [
      FILE_DESK_PROBLEM_SCRIPT,
      "--mechanism", "desk-sync",
      "--reason", safeReason,
      "--host", host,
      "--fix-attempt", safeFixAttempt,
    ], { cwd: root, detached: true, stdio: "ignore", windowsHide: true, env })
    child.on("error", () => {})
    child.unref()
  } catch {
    // Never let filing itself become a new failure.
  }
  return { file: "filing in background" }
}

/**
 * The host to name when filing a Desk problem: `CLAUDE_PLUGIN_ROOT`, set only
 * by Claude Code's own launcher, or `"unknown"` otherwise. Unlike `factory-context.js`'s
 * `factoryPluginScan`, `DESK_PLUGIN_ROOT` locates a plugin root on every host
 * (Claude included), so it is not a reliable "this is Copilot" signal, and a
 * filed problem naming the wrong host is worse than one that says it does
 * not know.
 */
export function hostFromEnv(env) {
  return text(env.CLAUDE_PLUGIN_ROOT) !== null ? "claude" : "unknown"
}

// ---------------------------------------------------------------------------
// The worker itself.
// ---------------------------------------------------------------------------

const REAL_CLOCK = { sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)) }
// The local commits delivered as a resolved copy while the shared checkout could not follow yet; older entries are long since on the branch.
const DELIVERED_CAP = 5000
// A delivery that reports success while the same commits stay undelivered is a defect, not a reason to spin.
const MAX_ROUNDS = 10
const RETRY_DELAYS_MS = [2000, 5000, 15000, 60000]
// Pending checks already polled for WAIT_MS inside publishPullRequest; keep inter-round sleeps short so a save that
// goes green right after a window ends merges promptly without a 60 s dead gap.
const PENDING_RETRY_DELAYS_MS = [2000, 5000, 10_000, 15_000]
const RETRYABLE = new Set(["unreachable", "fetch_failed", "push_rejected", "deadline"])

function sloBreachPatch(current, publication) {
  if (publication?.slo_exceeded !== true || current?.last_slo_breach_url === publication.url) return {}
  return {
    publication_slo_breaches: (typeof current?.publication_slo_breaches === "number" ? current.publication_slo_breaches : 0) + 1,
    last_slo_breach_url: publication.url,
  }
}

function deliveredSoFar(root, env) {
  const recorded = readSyncStatus({ root, env })?.delivered
  return Array.isArray(recorded) ? recorded : []
}

function localPendingCount(root, env, spawnGit) {
  return undeliveredCommits({ root, spawnGit, delivered: deliveredSoFar(root, env), localOnly: true })?.length ?? null
}

// Git's patch IDs can count a squash's old drafts or hide a whitespace change.
// A save reply must use the same proof as the worker, without moving the checkout.
function crewQueue(root, env, spawnGit, status) {
  if (!status?.crew_delivery && status?.checkout?.followed === status?.publication?.source_head) return null
  if (!(status?.crew_delivery || status?.publication?.source_head) || !isCrewWorkspace(root)) return null
  return catchUpBehind({ root, env, spawnGit, inspectOnly: true, delivered: deliveredSoFar(root, env) })
}

// The delivered list as the record holds it at write time, plus `added`, without repeats, keeping the newest DELIVERED_CAP.
function deliveredWith(current, added) {
  const recorded = Array.isArray(current?.delivered) ? current.delivered : []
  return [...new Set([...recorded, ...added])].slice(-DELIVERED_CAP)
}

// A missing upstream seen mid-delivery is re-checked a few times before the round is skipped: the checkout can change between the pre-debounce check and delivery (a branch switch), which is not a desk defect.
const UPSTREAM_RECHECKS = 3
const UPSTREAM_RECHECK_MS = 2000

async function upstreamBack({ root, spawnGit, clock }) {
  for (let check = 0; check < UPSTREAM_RECHECKS; check += 1) {
    await clock.sleep(UPSTREAM_RECHECK_MS)
    if (canPush(root, spawnGit)) return true
  }
  return false
}

function pendingUnreadableFixAttempt({ afterDelivery, retried }) {
  const check = retried
    ? "retried the git rev-list read once after timeout and checked whether the upstream was absent"
    : "checked whether the upstream was absent"
  return afterDelivery
    ? `completed an earlier delivery round, then ${check} when re-reading remaining local commits`
    : `${check}; no replay or push ran`
}

function postDeliverPendingUnreadableFixAttempt(outcome) {
  if (outcome.fetched === false) {
    return outcome.retried === true
      ? "retried the local git rev-parse read once after timeout while reading HEAD before fetching upstream; no fetch, replay, or push ran"
      : "attempted to read HEAD before fetching upstream; no fetch, replay, or push ran"
  }
  return outcome.retried === true
    ? "fetched upstream, then retried the git read once after timeout while listing remaining local commits before replay or push"
    : "fetched upstream, then failed to list remaining local commits before replay or push"
}

// Keep the refs, not their tips: new commits can arrive while a rebase temporarily detaches HEAD.
// Neither another delivery nor a checkout update may follow a different branch.
function workerDelivery({ root, env = process.env, spawnGit = spawnSync, fileProblem = queueDeskProblemFiling }) {
  let target
  const patchIds = new Map()
  const held = new Map()
  const acceptsUpstream = ({ branch, remote, merge, tracking }) => {
    const current = { branch, remote, merge, tracking }
    target ??= current
    return isDeepStrictEqual(current, target)
  }
  const onOriginalBranch = () => {
    if (!target) return true
    const branch = run(spawnGit, root, ["symbolic-ref", "-q", "HEAD"])
    return branch.status === 0 && !branch.error && branch.stdout.trim() === `refs/heads/${target.branch}`
  }
  const pending = (pushedAt = null) => {
    const statusBefore = readSyncStatus({ root, env })
    const delivered = Array.isArray(statusBefore?.delivered) ? statusBefore.delivered : []
    const head = target ? `refs/heads/${target.branch}` : "HEAD"
    const upstream = target?.tracking ?? null
    const read = readUndeliveredCommits({ root, spawnGit, delivered, head, upstream, patchIds })
    if (read.ok) return { ...read, statusBefore, delivered, head, upstream }
    if (upstreamAbsent(root, spawnGit)) return { result: "skipped", reason: "upstream_gone" }
    const detail = scrubGitFailureDetail({ command: "git rev-list", ...read.failure })
    // A timeout awaiting retry hasn't been filed, even if a newer worker picked up the retry.
    const deferred = statusBefore?.reason === "pending_unreadable" && statusBefore.pending_read_retry === true
    if (statusBefore?.blocked === true && !deferred) {
      // The earlier count no longer describes the checkout, so it is marked unknown rather than kept as a definite number.
      try {
        let changed
        const after = updateSyncStatus(root, env, current => {
          changed = changedBlock(current, statusBefore)
          return changed ? {} : {
            unpushed: null,
            ...(statusBefore.reason === "pending_unreadable" && text(statusBefore.error) === null ? { error: detail } : {}),
          }
        })
        if (changed) return { result: "blocked", reason: after.reason, unpushed: after.unpushed ?? null, preserved: true }
      } catch { /* the cause is kept either way */ }
      return { result: "blocked", reason: statusBefore.reason ?? "pending_unreadable", unpushed: null }
    }
    return recordBlocked({
      root, env, spawnGit, fileProblem, pushedAt,
      reason: "pending_unreadable",
      checkpoint: { before: statusBefore ?? {}, preserveBlock: true },
      error: detail,
      unpushed: null,
      fixAttempt: pendingUnreadableFixAttempt({ afterDelivery: Boolean(target), retried: read.failure.retried }),
    })
  }
  return { acceptsUpstream, onOriginalBranch, pending, patchIds, held, get started() { return Boolean(target) } }
}

async function deliverUntilDone({ root, env, spawnGit, fileProblem, clock, publicationClock, stderr, onHeadObserved, retryPendingRead, delivery }) {
  const { acceptsUpstream } = delivery
  let pushedAt = null
  let deliveredCount = 0
  let deliveredPathsCount = 0
  let partialDelivery = false
  let lastPartialPaths = []
  let lastPartialBlocking = []
  // Publication PRs still waiting from earlier saves are settled first: closed when superseded, rebuilt when they conflict with main.
  const settled = settleSaves({ root, env, spawnGit, clock: publicationClock })
  const diagnostic = settlementDiagnostic(settled)
  if (diagnostic !== "") stderr.write(diagnostic)
  let settledPublication = settled.merged?.at(-1) ?? null
  if (settledPublication !== null) pushedAt = new Date().toISOString()
  const unverified = (checkout, observedDelivery) => {
    const error = checkout?.detail ?? "Git replacements or grafts could change the Crew history"
    const blocked = recordBlocked({ root, env, spawnGit, fileProblem, pushedAt, reason: "publication_unverified", unpushed: null, error, observedDelivery })
    return blocked.preserved ? blocked : { ...blocked, detail: error, recover: checkout?.recovery?.token }
  }
  if (settled.historyHeld) return unverified()

  // A squash can leave zero, one or many original commits in Git's pending
  // list. None of those cases constitutes a new push or clears a different PR.
  const finishCheckout = (checkout, observed, { confirmedMerged = new Set(), published = [] }) => {
    const crew = isCrewWorkspace(root)
    const behind = checkout.state === "behind"
    const after = updateSyncStatus(root, env, current => {
      if (changedCheckout(current, observed)) return {}
      if (checkout.settled || (checkout.followed && current.blocked && !pushedAt)) return caughtUpStatus(current, checkout, observed)
      if (crew && current.blocked && !pushedAt && (checkout.state === "current" || !current.publication?.merge) &&
          (current.reason === "publication_blocked" || current.reason === "auth_failed")) return {}
      return {
        blocked: false, reason: null, paths: [], blocking: [], partial_delivery: false, quarantine: null,
        ...blockedCount(0), error: null, error_detail: null, pending_read_retry: undefined,
        last_delivered_count: deliveredCount, last_delivered_paths_count: deliveredPathsCount,
        ...(checkout.state === "caught_up" ? caughtUpStatus(current, checkout, observed) : {}),
        ...(behind ? { checkout, delivered: deliveredWith(current, published) } : {}),
        ...(checkout.confirmed && current.crew_delivery?.candidate?.head === checkout.confirmed ? {
          crew_delivery: { ...current.crew_delivery, candidate: { ...current.crew_delivery.candidate, merge: checkout.confirmed } },
        } : {}),
        ...(checkout.state === "current" && current.checkout?.state === "behind" ? { checkout } : {}),
        ...(settledPublication !== null ? { publication: settledPublication, ...sloBreachPatch(current, settledPublication) } : {}),
        ...(confirmedMerged.size > 0 && Array.isArray(current.pending_isolations)
          ? { pending_isolations: current.pending_isolations.filter((item) => !confirmedMerged.has(item?.candidate)) }
          : {}),
        ...(pushedAt === null ? {} : { last_push_at: pushedAt, last_pull: null }),
      }
    })
    if (after?.blocked) return { result: "blocked", reason: after.reason, unpushed: after.unpushed ?? null, preserved: true }
    return behind && crew ? { result: "behind", reason: checkout.reason, unpushed: 0,
      ...(pushedAt && deliveredCount ? { published: deliveredCount } : {}) } : { result: "ok" }
  }
  let fewestPending = Infinity
  for (let round = 0; round < MAX_ROUNDS; round += 1) {
    const pending = delivery.pending(pushedAt)
    if (!pending.ok) return pending
    // Count rounds without progress, not successful batches. New saves cannot reset this bound.
    if (pending.commits.length < fewestPending) {
      fewestPending = pending.commits.length
      round = 0
    }
    const { statusBefore, delivered } = pending
    const quarantine = statusBefore?.quarantine ?? null
    if (pending.commits.length === 0) {
      // Both proofs must use the same branch pair as the pending read, even during a checkout switch.
      const confirmedMerged = new Set(
        (Array.isArray(statusBefore?.pending_isolations) ? statusBefore.pending_isolations : [])
          .filter((item) =>
            item !== null && typeof item === "object" &&
            run(spawnGit, root, ["merge-base", "--is-ancestor", item.candidate, pending.upstream ?? "@{u}"]).status === 0 &&
            run(spawnGit, root, ["merge-base", "--is-ancestor", item.base_head, pending.head]).status === 0,
          )
          .map((item) => item.candidate),
      )
      // Every local commit is already on the remote; if an earlier round could not advance the default branch
      // (a concurrent commit arrived, a file was briefly in the way, or settlement merged a PR), catch up now.
      const checkout = catchUpBehind({ root, env, spawnGit, delivered, acceptsUpstream })
      if (checkout.state === "no_upstream") return { result: "skipped", reason: "upstream_gone" }
      if (checkout.state === "diverged" && (quarantine || statusBefore?.partial_delivery)) {
        return { result: "blocked", reason: statusBefore.reason ?? "conflict", unpushed: null }
      }
      if (checkout.reason === "publication_unverified") return unverified(checkout, statusBefore)
      if (!checkout.pending) return finishCheckout(checkout, statusBefore, { confirmedMerged })
    }
    const headBeforeDeliver = run(spawnGit, root, ["rev-parse", pending.head]).stdout.trim()
    onHeadObserved?.(headBeforeDeliver)
    // When settlement already polled this checkout's open non-conflicting PR (or its rebased replacement) and its required
    // checks are still pending, keep qualifying that PR instead of spawning a competing duplicate PR while it finishes;
    // as soon as it merges on a retry, the loop immediately delivers any queued local commits on top of the merged main.
    const tracked = statusBefore?.publication
    const settledPending = tracked && !tracked.merge
      ? settled.pending?.find((item) => item.url === tracked.url || item.replaces === tracked.url)
      : undefined
    if (settledPending !== undefined) {
      const publication = { ...settledPending.publication, source_head: tracked.source_head ?? headBeforeDeliver }
      const queue = crewQueue(root, env, spawnGit, statusBefore)
      const unpushed = queue?.waiting ?? pending.commits.length
      let changed
      const after = updateSyncStatus(root, env, current => {
        changed = !isDeepStrictEqual(current, statusBefore)
        return changed ? {} : {
          blocked: true, reason: "publication_blocked", ...blockedCount(unpushed, queue),
          error: settledPending.error, publication,
          ...sloBreachPatch(current, publication),
          at: new Date().toISOString(),
        }
      })
      if (changed) {
        if (after.blocked) return { result: "blocked", reason: after.reason, unpushed: after.unpushed, preserved: true }
        continue
      }
      return { result: "blocked", reason: "publication_blocked", unpushed }
    }
    const outcome = deliver({ root, env, spawnGit, delivered, quarantine, publicationClock, acceptsUpstream, patchIds: delivery.patchIds, held: delivery.held })
    if (outcome.reason === "publication_unverified" || (outcome.state === "nothing" && outcome.checkout?.reason === "publication_unverified")) return unverified(outcome.checkout, statusBefore)
    if (outcome.state === "nothing") return finishCheckout(outcome.checkout, statusBefore, { published: outcome.delivered })
    if (outcome.reason === "no_upstream") {
      if (!delivery.started && await upstreamBack({ root, spawnGit, clock })) continue
      return { result: "skipped", reason: "upstream_gone" }
    }
    const followed = ["current", "caught_up"].includes(outcome.checkout?.state)
    const promotedDelivered = outcome.promoted?.delivered ?? []
    const deliveredNow = [...new Set([...promotedDelivered, ...outcome.delivered])]
    if (outcome.promoted !== undefined) {
      if (outcome.promoted.partial === true) {
        partialDelivery = true
        lastPartialPaths = outcome.promoted.paths
        lastPartialBlocking = outcome.promoted.blocking
      } else {
        partialDelivery = false
        lastPartialPaths = []
        lastPartialBlocking = []
      }
      deliveredPathsCount += outcome.promoted.delivered_paths_count
      pushedAt ??= new Date().toISOString()
    }
    if (deliveredNow.length > 0) {
      deliveredCount += deliveredNow.length
      pushedAt = new Date().toISOString()
    }
    if (outcome.more) {
      // Only the delivered IDs are settled. A sibling's block or quarantine may still apply to the tail.
      for (const skip of outcome.skipped) delivery.held.set(skip.commit, skip)
      updateSyncStatus(root, env, current => ({ delivered: deliveredWith(current, deliveredNow), last_push_at: pushedAt }))
      continue
    }
    let partialPaths = []
    if (outcome.state === "partial") {
      partialDelivery = true
      deliveredPathsCount += outcome.delivered_paths.length
      pushedAt ??= new Date().toISOString()
      partialPaths = [...new Set([...outcome.paths, ...outcome.skipped.flatMap((skip) => skip.paths)])]
      lastPartialPaths = partialPaths
      lastPartialBlocking = outcome.blocking
    }
    const hasExplicitQuarantine = Object.hasOwn(outcome, "quarantine")
    const clearedQuarantine = outcome.state === "delivered" || (hasExplicitQuarantine && outcome.quarantine === null)
    const quarantinePatch = outcome.state === "partial"
      ? {
        quarantine: outcome.quarantine,
        partial_delivery: true,
        paths: partialPaths,
        blocking: outcome.blocking,
        last_delivered_count: deliveredCount,
        last_delivered_paths_count: deliveredPathsCount,
        error: outcome.error,
        error_detail: outcome.error_detail,
      }
      : clearedQuarantine
        ? { quarantine: null, partial_delivery: false, paths: [], blocking: [] }
        : hasExplicitQuarantine
          ? { quarantine: outcome.quarantine }
          : {}
    const retireSet = new Set(Array.isArray(outcome.retire_pending) ? outcome.retire_pending : [])
    const recordedPublication = outcome.publication ? { ...outcome.publication, source_head: outcome.crew?.head ?? headBeforeDeliver } : null
    const breachReceipt = recordedPublication?.slo_exceeded === true ? recordedPublication : settledPublication
    settledPublication = null
    // Retire ONLY explicitly confirmed candidates inside the same atomic status write that persists `delivered`, `quarantine`, and partial attribution (Rules 3 & 7).
    const deliveryPatch = (current) => ({
      delivered: followed ? [] : deliveredWith(current, deliveredNow),
      checkout: outcome.checkout ?? null,
      publication: recordedPublication ?? (!followed && current.publication?.source_head && isCrewWorkspace(root) ? current.publication : null),
      ...(followed ? { crew_delivery: undefined } : outcome.crew ? { crew_delivery: outcome.crew.delivery } : {}),
      ...sloBreachPatch(current, breachReceipt),
      ...quarantinePatch,
      ...(retireSet.size > 0 && Array.isArray(current?.pending_isolations)
        ? { pending_isolations: current.pending_isolations.filter((item) => !retireSet.has(item?.candidate)) }
        : {}),
    })
    const unreadable = outcome.reason === "pending_unreadable"
    let observedDelivery
    if (!unreadable) {
      let changed
      const observed = outcome.crew?.prepared ? { ...statusBefore, crew_delivery: outcome.crew.prepared } : statusBefore
      const after = updateSyncStatus(root, env, current => {
        changed = outcome.crew && (changedBlock(current, observed) || !isDeepStrictEqual(current.publication, statusBefore?.publication))
        return changed ? {} : deliveryPatch(current)
      })
      if (changed) {
        if (after.blocked) return { result: "blocked", reason: after.reason, unpushed: after.unpushed, preserved: true }
        continue
      }
      if (outcome.crew && after && (outcome.state !== "delivered" || outcome.skipped.length)) observedDelivery = JSON.parse(JSON.stringify(after))
    }
    if (outcome.state === "partial") {
      // If another commit arrived locally while we were publishing, run one more round to deliver it too before stopping.
      const headNow = run(spawnGit, root, ["rev-parse", "HEAD"]).stdout.trim()
      if (headNow !== "" && headNow !== outcome.quarantine.base_head && round + 1 < MAX_ROUNDS) continue
      return recordBlocked({
        root, env, spawnGit, fileProblem, pushedAt, observedDelivery,
        reason: outcome.reason,
        paths: partialPaths,
        blocking: outcome.blocking,
        error: outcome.error,
        errorDetail: outcome.error_detail,
        partialDelivery: true,
        deliveredCount,
        deliveredPathsCount,
        quarantine: outcome.quarantine,
      })
    }
    if (outcome.state !== "failed" && outcome.skipped.length === 0) continue

    // Distinguish absent `outcome.quarantine` (transient early failure: retain prior quarantine/partial state)
    // from explicit `outcome.quarantine === null` (verified clearance: never resurrect a cleared checkpoint).
    const effectiveQuarantine = clearedQuarantine ? null : (hasExplicitQuarantine ? outcome.quarantine : quarantine)
    const retainPriorPartial = !clearedQuarantine && effectiveQuarantine !== null && (statusBefore?.partial_delivery === true || lastPartialPaths.length > 0)
    const retainedPartial = !clearedQuarantine && (partialDelivery || retainPriorPartial)
    const outcomePaths = outcome.state === "failed"
      ? (Array.isArray(outcome.paths) ? outcome.paths : [])
      : outcome.skipped.flatMap((skip) => skip.paths)
    const outcomeBlocking = Array.isArray(outcome.blocking) ? outcome.blocking : []
    const fallbackPaths = outcome.promoted?.partial === true && outcome.promoted.paths.length > 0
      ? outcome.promoted.paths
      : lastPartialPaths.length > 0
        ? lastPartialPaths
        : (retainPriorPartial && Array.isArray(statusBefore?.paths) ? statusBefore.paths : [])
    const fallbackBlocking = outcome.promoted?.partial === true && outcome.promoted.blocking.length > 0
      ? outcome.promoted.blocking
      : lastPartialBlocking.length > 0
        ? lastPartialBlocking
        : (retainPriorPartial && Array.isArray(statusBefore?.blocking) ? statusBefore.blocking : [])
    const paths = outcomePaths.length > 0 ? outcomePaths : (clearedQuarantine ? [] : fallbackPaths)
    const blocking = outcomeBlocking.length > 0 ? outcomeBlocking : (clearedQuarantine ? [] : fallbackBlocking)
    const finalDeliveredPathsCount = deliveredPathsCount > 0 ? deliveredPathsCount : (retainPriorPartial ? (statusBefore?.last_delivered_paths_count ?? 0) : 0)
    const finalDeliveredCount = deliveredCount > 0 ? deliveredCount : (retainPriorPartial ? (statusBefore?.last_delivered_count ?? 0) : 0)
    const archiveFailure = outcome.state === "delivered" ? outcome.skipped.find(skip => skip.error) : null
    return recordBlocked({
      root, env, spawnGit, fileProblem, pushedAt, observedDelivery,
      reason: outcome.state === "failed" ? outcome.reason : archiveFailure?.reason ?? "conflict",
      paths,
      blocking,
      error: outcome.error ?? archiveFailure?.error ?? null,
      errorDetail: outcome.error_detail ?? null,
      partialDelivery: retainedPartial,
      deliveredCount: finalDeliveredCount,
      deliveredPathsCount: finalDeliveredPathsCount,
      quarantine: effectiveQuarantine,
      ...(unreadable ? {
        unpushed: null,
        checkpoint: { before: statusBefore ?? {}, patch: deliveryPatch },
        retryPendingRead: outcome.pendingReadTimedOut && retryPendingRead,
      } : {}),
      fixAttempt: outcome.state === "failed" && outcome.reason === "replay_failed"
        ? "fetched upstream and attempted to replay local commits onto upstream in a private worktree; push did not run"
        : unreadable
          ? postDeliverPendingUnreadableFixAttempt(outcome)
          : "attempted delivery against upstream",
    })
  }
  return recordBlocked({
    root, env, spawnGit, fileProblem, pushedAt,
    reason: "push_incomplete", paths: [], error: null,
    fixAttempt: `ran delivery up to ${MAX_ROUNDS} rounds against upstream, but local commits remained undelivered`,
  })
}

function recordBlocked({
  root, env, spawnGit, fileProblem, pushedAt, reason, paths, blocking = [], error, errorDetail = null, observedDelivery,
  partialDelivery = false, deliveredCount = 0, deliveredPathsCount = 0, quarantine, unpushed, fixAttempt, retryPendingRead, checkpoint,
}) {
  // null when Git could not list them: an unreadable count is never recorded as zero.
  const queue = unpushed === undefined && crewQueue(root, env, spawnGit, readSyncStatus({ root, env }))
  const count = unpushed !== undefined ? unpushed : queue?.reason === "publication_unverified" ? null
    : queue?.waiting ?? queue?.pending?.length ?? localPendingCount(root, env, spawnGit)
  let changed
  const after = updateSyncStatus(root, env, (current) => {
    changed = (observedDelivery && !isDeepStrictEqual(current, observedDelivery)) ||
      (checkpoint?.preserveBlock && current.blocked && changedBlock(current, checkpoint.before))
    if (changed) return {}
    const failure = {
      blocked: true, reason, ...blockedCount(count, queue), error, error_detail: errorDetail, at: new Date().toISOString(),
      pending_read_retry: retryPendingRead || undefined,
    }
    // Another worker can retire receipts without changing quarantine. Compare the whole record before promoting.
    if (checkpoint && !isDeepStrictEqual(current, checkpoint.before)) return failure
    return {
      ...failure,
      ...(pushedAt === null ? {} : { last_push_at: pushedAt, last_pull: null }),
      ...(paths === undefined ? {} : {
        ...checkpoint?.patch(current), paths, blocking, partial_delivery: partialDelivery,
        last_delivered_count: deliveredCount, last_delivered_paths_count: deliveredPathsCount,
        ...(quarantine !== undefined ? { quarantine } : {}),
      }),
    }
  })
  if (changed) return { result: "blocked", reason: after.reason ?? reason, unpushed: after.unpushed ?? null, preserved: true }
  // Only the retry loop sees "deadline". A restart still sees the unreadable list and its scrubbed cause.
  if (retryPendingRead) return { result: "blocked", reason: "deadline", unpushed: null }
  if (!NOT_A_DESK_DEFECT.has(reason)) {
    const detail = scrubPublicGitText(text(errorDetail) ?? text(error) ?? "")
    const problemReason = detail !== "" ? `${reason}: ${detail}` : reason
    fileProblem({ root, env, reason: problemReason, host: hostFromEnv(env), fixAttempt })
  }
  return { result: "blocked", reason, unpushed: count, ...(queue?.pending ? { recover: queue.recovery.token } : {}) }
}

function defaultFindNewerSyncPushScript({ env }) {
  return findNewerReleaseScript({ env, scriptPath: SYNC_PUSH_SCRIPT, relativeEntry: "mcp/scripts/sync-push.js" })
}

function resolveWorkerLaunch({ env, findNewerScript = defaultFindNewerSyncPushScript }) {
  try {
    const newer = findNewerScript({ env })
    if (newer != null) {
      return {
        version: newer.version,
        script: newer.script,
        env: { ...env, DESK_PLUGIN_ROOT: newer.pluginRoot },
      }
    }
  } catch {
    // Never let a release-copy lookup failure block scheduling or handing off a push.
  }
  return { version: null, script: SYNC_PUSH_SCRIPT, env }
}

function ignoreChildError() {}

function handOffToNewerRelease({ root, env, findNewerScript, spawnImpl = spawn }) {
  const launch = resolveWorkerLaunch({ env, findNewerScript })
  if (launch.version === null) return null
  try {
    const child = spawnImpl(process.execPath, [launch.script, "--root", root, "--debounce-ms", "0"], {
      detached: true,
      stdio: "ignore",
      windowsHide: true,
      env: launch.env,
    })
    child.on("error", ignoreChildError)
    child.unref()
    return { result: "handed_off", to: launch.version }
  } catch {
    return null
  }
}

/**
 * Runs the whole worker cycle for `root`: debounce, commit the task logs waiting for a commit once they
 * are quiet (`runtime/append-lane.js`), skip the push when there is no remote
 * or no upstream (never an error — controller ruling 2), otherwise deliver in a loop
 * that keeps re-checking what is undelivered until nothing is, so a worker
 * never ends while a commit is left unpushed.
 * Never throws — including when the state folder is refused under a node:test run
 * (`result: "test_isolation_refused"`, logged to `stderr` rather than left
 * silent), which `runSyncPushCli`/`sync-push.js` still resolve to exit code
 * 0 for, the same as `"skipped"`. `clock`, `spawnGit`,
 * `fileProblem`, `stderr`, `quietMs` and `maxWaitMs` are test seams.
 */
export async function runPushWorker(options) {
  const env = options.env ?? process.env
  const delays = options.retryDelaysMs ?? RETRY_DELAYS_MS
  const sleep = (options.clock ?? REAL_CLOCK).sleep
  if (options.branch !== undefined && leftBranch(options)) return { result: "skipped", reason: "upstream_gone" }
  const delivery = workerDelivery(options)
  for (let attempt = 0; ; attempt += 1) {
    const result = await pushRounds({ ...options, retryPendingRead: attempt < delays.length }, delivery)
    // Pending checks may outlive the network retry budget. Keep qualifying them without arming any merge trigger early.
    if (result?.result !== "blocked" || result.preserved) return result
    const pending = result.reason === "publication_blocked" && readSyncStatus({ root: options.root, env })?.publication?.pending_checks === true
    if (!pending && (!RETRYABLE.has(result.reason) || attempt >= delays.length)) return result
    const effectiveDelays = pending && options.retryDelaysMs === undefined ? PENDING_RETRY_DELAYS_MS : delays
    await sleep(effectiveDelays[Math.min(attempt, effectiveDelays.length - 1)] ?? 60_000)
    // Hand off after pushRounds and the retry delay, so an older worker never stays pinned across a Desk release.
    const handedOff = handOffToNewerRelease({
      root: options.root,
      env,
      findNewerScript: options.findNewerScript,
      spawnImpl: options.spawnHandoff,
    })
    if (handedOff !== null) return handedOff
  }
}

// Whether the checkout moved to another branch while this worker waited for its turn: that branch's commits are not the ones it was
// started for. A Git read that failed says nothing about the branch, so the worker goes on. A save left behind is recorded, because its reply said a push was coming.
function leftBranch({ root, env = process.env, spawnGit = spawnSync, branch }) {
  const head = run(spawnGit, root, ["symbolic-ref", "-q", "HEAD"])
  const detached = head.status === 1 && !head.error
  if (!detached && (head.status !== 0 || head.error || head.stdout.trim() === `refs/heads/${branch}`)) return false
  const delivered = readSyncStatus({ root, env })?.delivered
  const left = readUndeliveredCommits({ root, spawnGit, delivered: Array.isArray(delivered) ? delivered : [], head: `refs/heads/${branch}`, upstream: `${branch}@{upstream}`, patchIds: new Map() })
  if (!left.ok || left.commits.length > 0)
    recordNotStarted({ root, env, error: deskFailure({
      code: "desk_push_left_branch",
      thing: "background push",
      probably: `the checkout left branch ${branch} while this push waited for the one before it`,
      look: `git log '${branch}@{upstream}..${branch}'`,
      keepWorking: "the save is committed on that branch, so keep working",
      fix: `switch back to ${branch}, then run ${publicationRecovery(root)}`,
    }) })
  return true
}

async function pushRounds(options, delivery) {
  const spawnGit = options.spawnGit ?? spawnSync
  for (let round = 0; ; round += 1) {
    // Only the first round waits out the debounce.
    const { result, logs, observedHead } = await pushRound(round === 0 ? options : { ...options, debounceMs: 0 }, delivery)
    if (result.preserved) return result
    // Looks once more for a commit or a log entry made after its last check. Logs Git would not commit and a long run of entries are left
    // to the next worker (every entry schedules one).
    if (["committed", "empty"].includes(logs) && round < MAX_ROUNDS && waitingLogs(options.root, spawnGit).length > 0) continue
    if (result.result === "blocked" && round < MAX_ROUNDS && typeof observedHead === "string" && observedHead !== "") {
      const headAfter = run(spawnGit, options.root, ["rev-parse", "HEAD"]).stdout.trim()
      if (headAfter !== "" && headAfter !== observedHead) continue
    }
    if (result.result !== "ok") return result
    const left = delivery.pending()
    if (!left.ok) return left
    if (left.commits.length === 0) return result
  }
}

async function pushRound({
  root, env = process.env, debounceMs = DEFAULT_DEBOUNCE_MS, spawnGit = spawnSync, clock = REAL_CLOCK, fileProblem = queueDeskProblemFiling,
  stderr = process.stderr, quietMs, maxWaitMs, publicationClock, retryPendingRead,
}, delivery) {
  try {
    assertNotRealStateUnderTest(path.dirname(syncStatusPath({ root, env })), { env })
  } catch (error) {
    // istanbul ignore next -- assertNotRealStateUnderTest's own contract is "throws an Error with
    // .code = DESK_TEST_REAL_STATE; never throws otherwise", so this rethrow has no other error to see.
    if (error.code !== DESK_TEST_REAL_STATE) throw error
    // Not silent, even though the CLI's own stdio is ignored (`defaultSpawnWorker`): the reason still lands
    // wherever this process's stderr goes, for anyone inspecting it directly (a test, a manual `node sync-push.js`
    // run). A session launched under any `node --test` inherits NODE_TEST_CONTEXT, so this is the ordinary
    // shape of "this desk root is a node:test child process", not a defect -- treated as "could not run this
    // cycle", never a crash (Review Focus, `sync_worker.test.js`).
    stderr.write(`Desk sync worker: refused the real state folder under what looks like a node:test run (${DESK_TEST_REAL_STATE}); not pushing this cycle.\n`)
    return { result: { result: "test_isolation_refused" } }
  }
  let observedHead = ""
  // A legacy marker identifies a checkout, not the bytes of a log. It cannot authorize publishing a held PR write.
  if (isLinkedCheckout(root)) return { result: { result: "skipped" } }
  const pushable = !upstreamAbsent(root, spawnGit) && !deliveryIsPublication(root, spawnGit)
  await clock.sleep(debounceMs)
  // Task log entries are committed here, once they have been quiet a moment, so rapid entries are one commit and the server that wrote them may end.
  await settleLogs(root, { sleep: clock.sleep, spawnGit, quietMs, maxWaitMs })
  if ((delivery.started && !pushable) || !delivery.onOriginalBranch()) return { result: { result: "skipped", reason: "upstream_gone" } }
  const logs = commitWaitingLogs(root, spawnGit)
  if (["committed", "empty"].includes(logs) && waitingLogs(root, spawnGit).length === 0) clearLogsPending({ root, env })
  if (!pushable) return { result: { result: "skipped" }, logs }
  const result = await deliverUntilDone({ root, env, spawnGit, fileProblem, clock, publicationClock, stderr, retryPendingRead, delivery, onHeadObserved: (head) => { observedHead = head } })
  return { result, logs, observedHead }
}

// ---------------------------------------------------------------------------
// Scheduling: a synchronous, fire-and-forget hand-off to a detached worker.
// ---------------------------------------------------------------------------

// The last worker each desk was given here.
const workers = new Map()

// Sleeps $1 seconds, then waits while process $2 lives, however slow it is: a second worker beside a slow one is what fills a small machine.
// It waits no longer than $3 seconds for a worker that only waits for a pull request's checks (the status file $5 says so), which can take
// hours, and never longer than $4, in case the process number was reused. Then it becomes the command that follows.
const WAIT_THEN_PUSH = 'PATH="$PATH:/usr/bin:/bin"; sleep "$1"; n=0; while [ "$2" -gt 0 ] && kill -0 "$2" 2>/dev/null && [ "$n" -lt "$4" ] && { [ "$n" -lt "$3" ] || ! grep -q "\\"pending_checks\\": *true" "$5" 2>/dev/null; }; do sleep 1 || break; n=$((n+1)); done; shift 5; exec "$@"'
const TURN_WAIT_S = 30
const LONGEST_WAIT_S = 3600

const running = (child) => child.exitCode === null && child.signalCode === null && !child.killed

// What a waiting worker will push, or null when that is not certain. A changed or uncertain checkout needs a worker of its own, which checks before it waits.
// Git replaces HEAD when detaching and reattaching, even to the same branch. A commit moves the branch tip instead.
function debounceTarget(root, env) {
  try {
    if (env.GIT_DIR || env.GIT_WORK_TREE || env.GIT_COMMON_DIR || env.GIT_CONFIG_COUNT || env.GIT_CONFIG_PARAMETERS) return null
    // A desk can be a folder inside its repository.
    const dir = gitDirs(root)?.gitDir
    if (dir === undefined || path.basename(dir) !== ".git" || !lstatSync(dir).isDirectory()) return null
    const head = lstatSync(path.join(dir, "HEAD"), { bigint: true })
    if (!head.isFile() || head.nlink !== 1n) return null
    const refs = readUpstreamRefs(root, { forDelivery: true })
    if (!refs) return null
    const config = lstatSync(path.join(dir, "config"), { bigint: true })
    if (!config.isFile()) return null
    return { branch: refs.branch, key: [refs.branch, refs.remote, refs.merge, refs.tracking,
      head.dev, head.ino, head.mtimeNs, head.ctimeNs, config.dev, config.ino, config.ctimeNs].join("\0") }
  } catch { return null }
}

/**
 * Starts `sync-push.js` detached with ignored stdio and returns without
 * waiting for it. `detached: true` plus `unref()` is what actually lets the
 * child outlive this process on exit (Review Focus: "the push worker
 * outliving its parent") — exported so that contract is asserted directly,
 * not just inferred from a slower end-to-end test. `spawnImpl` is a test seam.
 */
export function defaultSpawnWorker({ root, env, debounceMs, spawnImpl = spawn, findNewerScript, now = () => performance.now(), platform = process.platform }) {
  const launch = resolveWorkerLaunch({ env, findNewerScript })
  const target = debounceMs === DEFAULT_DEBOUNCE_MS && launch.version === null ? debounceTarget(root, env) : null
  const last = workers.get(root)
  // Start the bound before spawn, not when spawn returns. The child cannot read logs or pending commits until its own full
  // debounce has elapsed and, if it waits for a turn, until this process has seen the worker before it end. Never slide the
  // bound or rely on the server surviving to launch again.
  const started = now()
  if (target !== null && last?.target?.key === target.key && last.env === env && last.spawnImpl === spawnImpl && running(last.child) &&
      started >= last.started && started - last.started < debounceMs + (last.before && running(last.before) ? last.turnMs : 0)) return
  const before = last && running(last.child) && last.child.pid > 0 ? last.child : null
  // With its Node gone (an upgrade under a running server), the direct start below fails at once and says so. The shell would hide it.
  const waits = target !== null && platform !== "win32" && existsSync(process.execPath)
  const push = [launch.script, "--root", root, ...(waits ? ["--branch", target.branch, "--debounce-ms", "0"] : ["--debounce-ms", String(debounceMs)])]
  const [command, args] = waits
    ? ["/bin/sh", ["-c", WAIT_THEN_PUSH, "desk-push", String(debounceMs / 1000), String(before?.pid ?? 0), String(TURN_WAIT_S), String(LONGEST_WAIT_S), syncStatusPath({ root, env }), process.execPath, ...push]]
    : [process.execPath, push]
  const child = spawnImpl(command, args, {
    detached: true,
    stdio: "ignore",
    windowsHide: true,
    env: launch.env,
  })
  // A spawn that fails asynchronously (EAGAIN, a missing node) never reaches schedulePush's catch, so it is recorded here.
  child.on("error", (error) => recordPushNotStarted({ root, env, error }))
  child.unref()
  // Node exposes a missing PID before it emits the error with the cause.
  if (!Number.isInteger(child.pid) || child.pid <= 0) return "blocked"
  workers.set(root, { target, env, spawnImpl, started, child, before, turnMs: waits && before ? TURN_WAIT_S * 1000 : 0 })
  const clear = () => { if (workers.get(root)?.child === child) workers.delete(root) }
  child.once("exit", (code) => {
    clear()
    // The shell's own codes for a command it could not start.
    if (waits && (code === 126 || code === 127)) recordPushNotStarted({ root, env, error: deskFailure({
      code: "desk_push_node_missing",
      thing: "background push",
      probably: `Node was moved or removed after this server started, so its shell ended with ${code}`,
      look: process.execPath,
      keepWorking: "the save is committed, so keep working; say it is saved locally, not pushed",
      fix: `restart this session to use the Node installed now, or run ${publicationRecovery(root)}`,
    }) })
  })
  child.once("error", clear)
}

/**
 * Schedules a push for `root` after a successful commit (controller ruling
 * 2): fire-and-forget, never awaited by the caller, and never throws — the
 * MCP tool call this runs inside must never wait on the push. The actual
 * debounce and retry logic all run in the detached worker this spawns
 * (`defaultSpawnWorker` → `mcp/scripts/sync-push.js` → `runPushWorker`
 * above), never in this process, so a push already scheduled survives this
 * call's own process exiting before the debounce window elapses (Review
 * Focus, pinned by `sync_worker.test.js`). `spawnWorker` is a test seam.
 */
export function schedulePush({ root, env = process.env, debounceMs = DEFAULT_DEBOUNCE_MS, logs = false, spawnWorker = defaultSpawnWorker }) {
  if (isLinkedCheckout(root)) return "skipped"
  if (logs) markLogsPending({ root, env })
  if (publicationDeferred(env)) return "deferred"
  // Card commits from a checkout on a feature branch were already published to the default branch when they were written; a log entry's commit is the worker's to make.
  if (!logs && deliveryIsPublication(root)) return "skipped"
  try {
    return spawnWorker({ root, env, debounceMs }) === "blocked" ? "blocked" : "pending"
  } catch (error) {
    // Never a failure of the write tool that asked for the push, but the next reply must not keep saying one is under way.
    recordPushNotStarted({ root, env, error })
    return "blocked"
  }
}

// Start failures whose status write failed too, kept for the next reply of this same server process.
// A new child process is not delivery, so an entry stays until a reply sees nothing left local or a push recorded after it.
const unrecordedStartFailures = new Map()

function recordPushNotStarted({ root, env, error }) {
  try {
    if (upstreamAbsent(root, spawnSync)) return
    recordNotStarted({ root, env, error })
  } catch {
    // Scheduling a push must never surface as a failure of the write tool that asked for one.
  }
}

function recordNotStarted({ root, env, error }) {
  try {
    const failure = redactCredentialLikeText(String(error))
    try {
      const wrote = updateSyncStatus(root, env, (current) => (current?.blocked === true ? {} : { blocked: true, reason: "push_not_started", paths: [], unpushed: null, error: failure, at: new Date().toISOString() }))
      if (wrote !== null) return
    } catch {
      // Falls through to the in-process note below.
    }
    if (!unrecordedStartFailures.has(root)) unrecordedStartFailures.set(root, { error: failure, at: Date.now() })
    const report = deskFailure({
      code: "desk_push_not_started",
      thing: "background push",
      probably: `Desk could not start it (${failure}) and could not record that`,
      look: "the next write reply, which reports it",
      keepWorking: "Desk retries with every write, so keep working; until a push is confirmed, say this is saved locally, not pushed",
      fix: `run ${publicationRecovery(root)}`,
    })
    process.stderr.write(`${report}\n`)
  } catch {
    // Scheduling a push must never surface as a failure of the write tool that asked for one.
  }
}

// ---------------------------------------------------------------------------
// The detached script's own CLI surface (`mcp/scripts/sync-push.js`).
// ---------------------------------------------------------------------------

export const WORKTREE_SYNC = "linked worktree; Desk publishes card changes through a pull request from this branch"

function describeSkipped(root) {
  if (existsSync(root)) {
    if (isLinkedCheckout(root)) return WORKTREE_SYNC
    if (deliveryIsPublication(root, spawnSync)) return "this checkout is on a feature branch that publishes directly to the default branch on write"
    if (upstreamAbsent(root, spawnSync)) return "no remote or upstream branch is configured for this checkout"
  }
  return "no push target is configured for this checkout"
}

function sloWarning(publication) {
  if (publication?.slo_exceeded !== true || typeof publication.duration_ms !== "number") return ""
  const seconds = Math.round(publication.duration_ms / 1000)
  const sloSeconds = Math.round((publication.slo_ms ?? PUBLICATION_SLO_MS) / 1000)
  const checks = Array.isArray(publication.slow_checks) && publication.slow_checks.length > 0 ? `; waited on ${publication.slow_checks.join(", ")}` : ""
  return ` Warning: publication took ${seconds}s (over the ${sloSeconds}s SLO${checks}).`
}

function describeOk(before, after) {
  const pushedNow = typeof after?.last_push_at === "string" && after.last_push_at !== before?.last_push_at
  const deliveredCommits = typeof after?.last_delivered_count === "number" ? after.last_delivered_count : 0
  const warning = pushedNow ? sloWarning(after?.publication) : ""
  if (pushedNow && deliveredCommits > 0) return `sync-push.js: ok: delivered ${deliveredCommits} local commit(s) to the remote; desk is up to date.${warning}`
  if (before?.blocked === true && after?.blocked === false) return `sync-push.js: ok: reconciled local commits with the remote; earlier block cleared.${warning}`
  return `sync-push.js: ok: nothing to push (desk is up to date with the remote).${warning}`
}

// Strips an embedded recovery prefix (`Resolve/Inspect ..., then run node <script> --root <root>: `)
// or trailing `. Fix: ...` without mis-splitting Windows drive colons (`C:\...`) or colons inside POSIX paths.
function stripEmbeddedRecovery(rawDetail) {
  const noTrailingFix = rawDetail.replace(/\.\s+Fix:\s[\s\S]*$/u, "")
  return noTrailingFix.replace(/^(?:Resolve|Inspect)\s+.+?,\s*then run\s+node\s+(?:'(?:''|[^'])*'|"[^"]*"|\S+)\s+--root\s+(?:'(?:''|[^'])*'|"[^"]*"|\S+?):\s+/u, "")
}

export function crewSyncAdvice(detail, token) {
  return {
    probably: detail,
    look: "review git status and git log --format=%H --name-only '@{upstream}..HEAD' in the Crew checkout",
    keepWorking: "keep local saves and drafts, and use the published files for current results",
    fix: token
      ? `to save the old tip under a local ref and switch to the fetched files without pushing, run sync-push.js with the same --root and --recover-crew ${token}`
      : "verify both tips with git rev-parse HEAD '@{upstream}' and check the publication record before retrying sync",
  }
}

function recoverCrew({ root, env, spawnGit, input }) {
  const held = (problem, backup, fix) => new Error(deskFailure({
    code: "sync_push_crew_recovery_held", thing: "sync-push.js: Crew recovery stopped",
    probably: problem, look: "run git status --short --ignored in the Crew checkout",
    keepWorking: backup ? `the old tip is saved at ${backup}; preserve any drafts` : "keep the local commits and drafts",
    fix: fix ?? "resolve the cause and run session-sync.js on this Crew to check the latest tips before retrying",
  }))
  if (input["recover-publication"] !== undefined || input["publish-saved"] !== undefined) throw held("Choose only one checkout to recover")
  assertNotRealStateUnderTest(path.dirname(syncStatusPath({ root, env })), { env })
  const before = readSyncStatus({ root, env })
  const current = () => isDeepStrictEqual(before, readSyncStatus({ root, env }))
  const recovery = { token: input["recover-crew"], current }
  const checkout = catchUpBehind({ root, env, spawnGit, recovery, delivered: Array.isArray(before?.delivered) ? before.delivered : [] })
  const { backup, commits, files, unpublished } = checkout
  if (!backup || checkout.state !== "caught_up") {
    const problem = checkout.reason === "local_changes" ? "Local changes or a checkout error prevented the update"
      : checkout.reason === "moved" ? "The Crew checkout, fetched tip or publication record changed"
      : "The recorded merge does not qualify for local recovery"
    throw held(checkout.detail ?? problem, backup, checkout.fix)
  }
  updateSyncStatus(root, env, status => isDeepStrictEqual(before, status)
    ? { ...caughtUpStatus(status, { state: "caught_up", backup, followed: checkout.followed, unpublished }, before), last_pull: null } : {})
  return {
    result: "caught_up", backup, commits, files,
    text: `sync-push.js: saved the old tip at ${backup} and switched to the fetched Crew files. Nothing was pushed. Review ${unpublished ? "unpublished" : "unverified"} commits ${commits.join(", ")} and files ${JSON.stringify(files)} in the saved history.`,
  }
}

/**
 * The detached worker script's whole CLI surface, kept here so it is
 * unit-tested directly rather than through a subprocess — the script itself
 * is one line, the same shape as `file-desk-problem.js`'s own
 * `runFileDeskProblemCli`. A blocked push or stale checkout makes the CLI exit
 * nonzero; ok, skipped and test-isolation runs print one truthful line
 * saying what happened and exit 0. `runWorker` is a test seam.
 */
export async function runSyncPushCli({ argv = process.argv.slice(2), env = process.env, runWorker = runPushWorker, io = process, spawnGit = spawnSync } = {}) {
  const { defineCli, defineCommand, runCli } = axCli()
  const cli = defineCli({
    name: "sync-push.js",
    about: ["The detached push worker: pushes the desk's unpushed commits once the debounce has passed and prints what it did (delivered, up to date, behind, skipped, handed off, or blocked)."],
    command: defineCommand({
      name: "sync-push.js",
      summary: "Push waiting commits, publish a saved card change or recover a checkout without pushing.",
      effect: "private",
      output: "the sync result; Crew recovery includes the backup ref, unpublished or unverified commits and files",
      flags: {
        root: { type: "string", required: true, description: "The desk to sync." },
        "recover-crew": { type: "string", description: "Copy the exact value from sync, including :unverified when shown. Save the old tip under a local ref, follow the fetched Crew files without pushing and list unpublished or unverified commits and files." },
        "recover-publication": { type: "string", description: "Verify the recorded PR and reconcile its checkout without pushing. A linked worktree can recover while its PR is open." },
        "publish-saved": { type: "string", description: "Publish the exact linked worktree commit that stopped before push. Use the commit ID from the failed write." },
        "debounce-ms": { type: "number", min: 0, description: `How long to wait for further commits first; ${DEFAULT_DEBOUNCE_MS} when left out.` },
        branch: { type: "string", description: "Push only while the checkout is on this branch. Desk passes the branch of the save it is pushing." },
      },
      text: (result) => result.text,
      run: async (input) => {
        const root = input.root
        if (input["recover-crew"] !== undefined) return recoverCrew({ root, env, spawnGit, input })
        const publishSaved = input["publish-saved"] !== undefined
        if (publishSaved || input["recover-publication"] !== undefined) {
          const head = input["publish-saved"] ?? input["recover-publication"]
          const ready = recordedPublication({ root, env, head, pending: true })
          const save = ready ?? (publishSaved ? null : recordedPublication({ root, env, head }))
          const top = run(spawnGit, root, ["rev-parse", "--show-toplevel"])
          const held = (fix, command = "") => new Error(redactCredentialLikeText(deskFailure({
            code: "sync_push_recovery_held", thing: "sync-push.js: feature checkout recovery stopped",
            probably: publishSaved ? "Desk could not confirm the saved change on the pull request and in this checkout" : "Desk could not confirm a safe fast-forward",
            look: "check the original route_around",
            keepWorking: "preserve the staged files and do not repeat the write",
            fix,
          })) + command)
          if (publishSaved && input["recover-publication"] !== undefined) throw held("Choose either --publish-saved or --recover-publication.")
          if (top.status !== 0 || save?.checkout?.top !== top.stdout.trim())
            throw held("Check the original checkout and publication ID: Desk has no matching pending publication here.")
          if (save.kind === "linked") {
            let text
            let dispatched = false
            try {
              text = recoverWorktreePublication({ root, env, save, spawnGit, publishSaved, pending: Boolean(ready), onDispatch: () => { dispatched = true } })
            } catch (error) {
              // The verified Git object id would look like a secret to the free-text redactor.
              if (dispatched || error.code === "desk_worktree_already_remote") throw held(dispatched
                ? "Do not repeat the push or create another pull request. Check the result without pushing"
                : error.message,
                ` ${redactCredentialLikeText(publicationRecovery(root))} --recover-publication ${save.head}`)
              throw held(error.message)
            }
            return { result: "reconciled", text }
          }
          const reason = recoverCardPublication({ save, spawnGit })
          if (reason) throw held(reason)
          clearCheckout({ root, env, save })
          return { result: "reconciled", text: `sync-push.js: reconciled the feature checkout with published commit ${save.head}. Nothing was pushed. Continue with the next update.` }
        }
        const before = readSyncStatus({ root, env })
        const ran = await runWorker({ root, env, debounceMs: input["debounce-ms"] ?? DEFAULT_DEBOUNCE_MS, ...(input.branch === undefined ? {} : { branch: input.branch }) })
        const after = readSyncStatus({ root, env })
        // Workers run at once and share the record: a sibling may have moved the checkout up since one of them saw it behind, so Git decides.
        const behind = ran?.result === "behind" || (ran?.result === "ok" && after?.checkout?.state === "behind")
        const stillBehind = behind && !holdsUpstream({ root, spawnGit })
        const outcome = behind && !stillBehind ? { result: "ok" } : ran
        if (stillBehind) {
          const reason = outcome.reason ?? after?.checkout?.reason
          throw new Error(deskFailure({
            code: "sync_push_checkout_behind",
            thing: outcome.published ? "sync-push.js: Crew saves published, but the checkout is still behind" : "sync-push.js: checkout is still behind",
            probably: reason === "upstream_changed" ? "the cards were published, then someone changed the same files upstream"
              : reason === "local_changes" ? "Desk left local changes in place instead of updating the checkout"
              : "the checkout changed during sync",
            look: "compare the local files with the published versions using git diff HEAD '@{upstream}'",
            keepWorking: "use the published files for current results and preserve local changes",
            fix: "review the differences before updating this checkout",
          }))
        }
        if (outcome?.result !== undefined && !["ok", "skipped", "test_isolation_refused", "handed_off", "blocked"].includes(outcome.result)) {
          throw new Error(redactCredentialLikeText(deskFailure({
            code: "sync_push_unexpected_result",
            thing: "sync-push.js: the sync worker ended in a state it does not know",
            probably: `the worker reported "${outcome.result}"`,
            look: "call desk_status for the blocked reason and the unpushed count",
            keepWorking: "local commits are preserved and nothing was forced, so keep working in the workspace",
            fix: `run ${publicationRecovery(root)}`,
          })))
        }
        if (outcome?.result === "blocked") {
          if (outcome.reason === "publication_unverified" && outcome.detail) throw new Error(deskFailure({
            code: "sync_push_publication_blocked", thing: "sync-push.js: Crew checkout is still behind",
            ...crewSyncAdvice(outcome.detail, outcome.recover),
          }))
          const status = readSyncStatus({ root, env })
          const partial = status?.partial_delivery === true
          const blocking = blockingEntriesFor(status)
          const unpushed = outcome.unpushed ?? null
          const detail = text(status?.error_detail) ?? stripEmbeddedRecovery(text(status?.error) ?? outcome.reason)
          const needsBlockingClause = blocking.length > 0 && !blocking.every((entry) => detail.includes(entry.path))
          const blockingClause = needsBlockingClause ? ` Blocking: ${formatBlockingSummary(blocking, { includeReason: true })}` : ""
          const countClause = typeof unpushed === "number" ? ` (${unpushed} local commit(s) remain unpushed)` : ""
          const deliveredWhat = (status?.last_delivered_paths_count ?? 0) > 0 ? `${status.last_delivered_paths_count} admissible path(s)` : "admissible changes"
          const probably = partial
            ? `partially delivered ${deliveredWhat}, but withheld work remains blocked${countClause}:${blockingClause} ${detail}`.trim()
            : `${detail}${countClause}${blockingClause}`.trim()
          const tasks = owningTasksOf(blocking)
          const fixTarget = tasks.length > 0 ? `the blocking path(s) in ${tasks.join(", ")}` : "the reported cause"
          const message = redactCredentialLikeText(deskFailure({
            code: "sync_push_publication_blocked",
            thing: partial ? "sync-push.js: workspace publication partially delivered, remaining work blocked" : "sync-push.js: workspace publication blocked",
            probably,
            look: "call desk_status for the blocked reason, blocking paths, owning tasks and unpushed count",
            keepWorking: "local commits are preserved and nothing was forced, so keep working in the workspace",
            fix: `resolve ${fixTarget}, then run ${publicationRecovery(root)}`,
          }))
          // These two verified Git IDs would otherwise be redacted as long tokens.
          throw new Error(message + (outcome.recover ? ` To keep unpublished saves separately and switch to the fetched files without pushing, add --recover-crew ${outcome.recover}.` : ""))
        }
        if (outcome?.result === "skipped") {
          const why = outcome.reason === "upstream_gone"
            ? "upstream branch disappeared or the checkout changed. Return to the original branch and upstream, then retry sync for any remaining commits."
            : `${describeSkipped(root)}; nothing was pushed.`
          return { result: "skipped", reason: outcome.reason ?? null, text: redactCredentialLikeText(`sync-push.js: skipped: ${why}`) }
        }
        if (outcome?.result === "test_isolation_refused") return { result: "test_isolation_refused", text: `sync-push.js: skipped: test isolation guard refused the real state folder (${DESK_TEST_REAL_STATE}); nothing was pushed.` }
        if (outcome?.result === "handed_off") {
          const to = text(outcome.to)
          return {
            result: "handed_off",
            ...(to === null ? {} : { to }),
            text: redactCredentialLikeText(`sync-push.js: handed off: started newer Desk${to === null ? "" : ` ${to}`} push worker for ${root}; exiting this older worker.`),
          }
        }
        return { result: "ok", text: redactCredentialLikeText(describeOk(before, after)) }
      },
    }),
  })
  return runCli(cli, argv, { stdin: process.stdin, stdout: io.stdout, stderr: io.stderr }, { env })
}

// ---------------------------------------------------------------------------
// SessionEnd/sessionEnd's own safety net (`hooks/lib/sync-end.cjs`, run by `hooks/session-end.cjs`).
// ---------------------------------------------------------------------------

/**
 * The one check `sync-end.cjs` runs at genuine session end (spec.md's
 * "offline rule": a push failure never re-raises on every turn — only once,
 * at genuine session end, if the desk still has unpushed commits then).
 * Purely local: `hasRemoteConfigured` plus a `git rev-list` against the
 * already-known upstream, never a network call and never a push attempt of
 * its own — the background worker alone owns pushing, and a hook that
 * reached for the real filer here would risk the exact hang `runtime/host-
 * enforcement-registration.js`'s own header warns about (a slow `gh` call
 * eating a hook's whole timeout budget).
 *
 * Never files (plan.md Part 3 Task 2 — "emits the plain diagnostic, never
 * files"): a session ending before its own scheduled push finished isn't
 * itself evidence of a defect — the detached worker may simply still be
 * running, independent of this process's exit — so this only records the
 * fact for `desk_status`'s `syncStatus` to surface next time (never
 * clobbering a more specific reason the worker itself already recorded) and
 * returns an honest, unfiled `Desk problem:` block for a filer its callers
 * can't afford to reach synchronously. Never throws.
 */
export function finalUnpushedCheck({ root, env, spawnGit = spawnSync }) {
  if (!hasRemoteConfigured(root, spawnGit)) return { state: "clean" }
  return checkSessionEnd({ root, env, spawnGit }, readSyncStatus({ root, env }))
}

function checkSessionEnd({ root, env, spawnGit }, existing, rechecked = false) {
  if (existing?.worktree_pr && isLinkedCheckout(root) &&
      run(spawnGit, root, ["rev-parse", "--verify", "HEAD"]).stdout.trim() === existing.worktree_pr.head) return { state: "clean" }
  const queue = crewQueue(root, env, spawnGit, existing)
  const unverified = queue?.reason === "publication_unverified"
  const count = unverified ? null : queue === "published" || queue === "settled" ? 0
    : queue?.waiting ?? queue?.pending?.length ?? localPendingCount(root, env, spawnGit)
  const unknown = count === null
  if (count === 0 || (unknown && !unverified && upstreamAbsent(root, spawnGit))) return { state: "clean" }

  const reason = unverified ? queue.reason : existing?.blocked && typeof existing.reason === "string" ? existing.reason
    : unknown ? "pending_unreadable" : "unpushed_at_session_end"
  // A fetch can invalidate a definite count, but its freshness markers alone cannot make an unreadable count known.
  const snapshot = status => unknown ? { ...status, fetchedAt: undefined, ffReady: undefined } : status
  // A delivery may have cleared the block while Git was counting. Never put the earlier snapshot back.
  const counted = blockedCount(count, queue)
  const after = updateSyncStatus(root, env, current => {
    if (!isDeepStrictEqual(snapshot(current), snapshot(existing ?? {}))) return {}
    if (current.blocked) return queue || unknown ? counted : {}
    return { blocked: true, reason, paths: current.paths ?? [], ...counted, at: new Date().toISOString() }
  })
  // The receipt can predate a new save. Check the current tips, then recount once against the new delivery record.
  if (!rechecked && after?.blocked === false && after.unpushed === 0) {
    const refs = readUpstreamRefs(root, { forDelivery: true })
    if (refs !== null && refs.head === refs.target) return { state: "clean" }
    return checkSessionEnd({ root, env, spawnGit }, after, true)
  }

  const diagnostic = formatDeskProblem({
    mechanism: "desk-sync",
    symptom: unknown ? "push status unknown at session end" : "commits still unpushed at session end",
    broke: unverified ? `Desk could not verify the Crew publication: ${queue.detail}`
      : unknown ? blockedWords("pending_unreadable") : `${count} local commit(s) not on the remote with no successful push recorded (${reason})`,
    means: unknown ? "Preserve local saves until you can verify which changes reached the remote" : "this desk's latest work is committed locally but has not reached the remote; another session or machine won't see it yet",
    fix: "not auto-repaired here — the background push worker retries on the next Desk write and at the next session start",
    file: "not filed: session end is a safety net, not itself evidence of a defect",
    tell: "Run desk_status and check its sync section before assuming this work is shared elsewhere.",
  })
  return { state: "unpushed", diagnostic }
}

// ---------------------------------------------------------------------------
// What a write tool may say about the push it just scheduled.
// ---------------------------------------------------------------------------

/** Only a publisher's receipt confirms delivery. A worker can still be committing a log even when there is no remote. */
export function deskPushReceipt({ root, env = process.env, spawnGit = spawnSync, schedulePush: schedule = schedulePush, note, logs = false, published = false, publishedNote }) {
  if (published) return { desk_push: "published", desk_pushed: true, desk_note: publishedNote }
  const queued = schedule({ root, ...(logs ? { logs: true } : {}), ...(publicationDeferred(env) ? { env } : {}) })
  const deferred = publicationDeferred(env) || queued === "deferred"
  // The retained push failure describes an earlier attempt, not who will commit this log.
  const committer = deferred || queued === "blocked" || queued === "skipped" ? "next_session_start" : "background_worker"
  const saved = { desk_pushed: false, ...(logs ? { committer } : {}) }
  const result = { ...saved, ...deskPushNote({ root, env, spawnGit, note, hasPendingLocal: logs, deferred }) }
  if (deferred) return { ...result, desk_push: "deferred" }
  if ("desk_push_blocked" in result && queued !== "pending") return { ...result, desk_push: "blocked" }
  const local = logs ? "Desk wrote the log locally. Its commit is queued." : "Desk committed this locally."
  try {
    if (!readUpstreamRefs(root) && !(logs && defaultBranchForPublication(root, spawnGit))) {
      const remotes = run(spawnGit, root, ["remote"])
      if (remotes.status === 0 && remotes.stdout.trim() === "")
        return { ...saved, desk_push: "not_applicable", desk_note: `${local} This checkout has no remote.` }
      if (upstreamAbsent(root, spawnGit, remotes))
        return { ...saved, desk_push: "blocked", desk_push_blocked: "no_upstream", desk_note: `${local} This branch has no upstream. Check git branch -vv before reporting a push.` }
    }
  } catch {
    // An unreadable upstream does not establish that there is none.
  }
  if (queued === "blocked" || queued === "skipped")
    return { ...saved, desk_push: "blocked", desk_push_blocked: "push_not_started", desk_note: `${local} Desk did not start a push. Check desk_status for details.` }
  if ("desk_push_blocked" in result) result.desk_note = logs
    ? `${local} Desk scheduled a new push. Check desk_status for the previous push problem.`
    : `Desk scheduled a new push. ${result.desk_note}`
  return { ...result, desk_push: "pending" }
}

/**
 * The note a write tool returns after Desk committed for it. `note` (which says Desk is pushing in the background) is
 * replaced when publication was deferred or the last push was blocked. Keep the queue details even when this
 * session will not publish. `{ desk_note, desk_unpushed?,
 * desk_push_blocked? }`. Local reads only; never throws.
 */
export function deskPushNote(options) {
  const result = pushStatusNote(options)
  if (options.deferred || publicationDeferred(options.env ?? process.env)) {
    result.desk_note = options.hasPendingLocal
      ? "Desk wrote the log locally. Publication is deferred: no background commit or push is scheduled. The next Desk session start can commit it. Do not resend it."
      : "Desk committed this only on this machine. Publication is deferred: this session scheduled no push. Another session can still sync this checkout."
  }
  return result
}

function pushStatusNote({ root, env = process.env, spawnGit = spawnSync, note, hasPendingLocal = false }) {
  try {
    const state = syncStatusState({ root, env })
    const unrecorded = unrecordedStartFailures.get(root)
    let recorded = state === "present" ? readSyncStatus({ root, env }) : null
    if (state === "unreadable") recorded = { blocked: true, reason: "status_unreadable" }
    else if (unrecorded !== undefined && recorded?.blocked !== true && !(Date.parse(recorded?.last_push_at ?? "") > unrecorded.at)) recorded = { blocked: true, reason: "push_not_started", error: unrecorded.error }
    const crew = crewQueue(root, env, spawnGit, recorded)
    if (crew?.reason === "publication_unverified" && !recorded.blocked)
      recorded = { ...recorded, blocked: true, reason: crew.reason, error: crew.detail }
    const count = crew?.waiting ?? crew?.pending?.length
    if (count) {
      const why = recorded.blocked ? ` The last push stopped because ${blockedWords(recorded.reason, Array.isArray(recorded.paths) ? recorded.paths : [], blockingEntriesFor(recorded))}.` : ""
      return {
        desk_note: `Desk saved this only on this machine. ${count} Crew ${count === 1 ? "save is" : "saves are"} waiting for publication.${why} Desk retries on the next write or session sync. To retry now, run ${publicationRecovery(root)}.`,
        desk_unpushed: count,
        ...(recorded.blocked ? { desk_push_blocked: recorded.reason } : {}),
        ...(recorded.reason === "publication_blocked" ? { desk_publication: recorded.publication } : {}),
      }
    }
    if (recorded?.blocked !== true) {
      if (unrecorded !== undefined) unrecordedStartFailures.delete(root)
      return { desk_note: note }
    }
    const countLocal = localPendingCount(root, env, spawnGit)
    // A desk with no push target has nothing to be blocked on; an unreadable list is not an empty one.
    if (countLocal === null && upstreamAbsent(root, spawnGit)) return { desk_note: note }
    const left = recorded.reason === "publication_unverified" || crew?.reason === "publication_unverified" ? null : countLocal
    // A stale record with nothing actually left local says nothing: the next push clears it.
    if (left === 0 && !hasPendingLocal) {
      unrecordedStartFailures.delete(root)
      return { desk_note: note }
    }
    const blocking = blockingEntriesFor(recorded)
    const why = recorded.reason === "publication_unverified" && recorded.error ? recorded.error
      : blockedWords(recorded.reason, Array.isArray(recorded.paths) ? recorded.paths : [], blocking)
    const publication = recorded.reason === "publication_blocked"
    const partial = recorded.partial_delivery === true
    const unreadableStatus = recorded.reason === "status_unreadable"
    const detail = recorded.error ?? why
    const waitingMaybe = (uncounted) => left === null ? uncounted : left === 0 ? "local Desk changes are waiting on this machine" : `up to ${left} local Desk commit(s) may still be only on this machine`
    const desk_note = deskFailure({
      code: "desk_push_blocked",
      thing: "push",
      probably: publication
        ? partial
          ? `Desk committed this locally; admissible changes were partially delivered, while withheld work has not merged into the shared upstream: ${detail}`
          : `Desk committed this locally, but it has not merged into the shared upstream: ${detail}`
        : recorded.reason === "pending_unreadable"
          ? `Desk committed this, but could not confirm it reached the remote: Git could not list the commits waiting for the push${text(recorded.error) !== null ? ` (${recorded.error})` : ""}, so ${waitingMaybe("the commits waiting could not be counted")}`
        : unreadableStatus
          ? `Desk committed this, but could not confirm it reached the remote: its push status record could not be read, so ${waitingMaybe("the commits waiting could not be counted either")}`
        : left === null
          ? `Desk committed this, but it may not be on the remote yet: the last push failed because ${why}, and Desk could not count the local commits waiting, so treat this as only on this machine`
        : left === 0
          ? `Desk saved this locally, but it is not on the remote yet: the last push failed because ${why}, so local Desk changes are only on this machine`
          : partial
            ? `Desk committed this; admissible changes were partially delivered, while ${left} local Desk commit(s) remain withheld on this machine because ${why}`
            : `Desk committed this, but it is not on the remote yet: the last push failed because ${why}, so ${left} local Desk commit(s) are only on this machine`,
      look: "call desk_status and read its sync section",
      keepWorking: "Desk retries with every write and at session start, so keep working; until desk_status shows sync not blocked, say this is saved locally, not pushed, and run no git for it",
      ...(publication ? {} : { fix: `run ${publicationRecovery(root)} to retry the push without forcing anything` }),
    })
    return {
      desk_note,
      ...(left === null || unreadableStatus || left === 0 ? {} : { desk_unpushed: left }),
      desk_push_blocked: recorded.reason ?? null,
      ...(partial ? { desk_partial_delivery: true } : {}),
      ...(blocking.length > 0 ? { desk_blocking: blocking } : {}),
      ...(publication ? { desk_publication: recorded.publication ?? null } : {}),
    }
  } catch {
    return { desk_note: note }
  }
}
