import { emitNervesEvent } from "../../nerves/runtime"
import { cliVersionAtLeast, compareCliVersions } from "./ouro-version-manager"
import { isTarballNotServedYet, ReleaseInstallError, type ReleaseLookup, type ReleaseSourceName } from "./release-sources"
import { retryUpdate, SELF_UPDATE_FAILURE_OUTCOMES, updateOverdue, type SelfUpdateOutcome, type SelfUpdateState } from "./update-state"
import type { VersionIntent } from "./version-intent"

export { isTarballNotServedYet }

/**
 * One unattended update pass. It never starts a stopped daemon, never leaves
 * the machine on a version that failed its checks, and always records what
 * happened in update-state.json so `ouro status` can report it.
 *
 * Steps:
 *  1. Honor a human pin (`ouro rollback`) for PIN_MAX_AGE_MS, then expire it
 *     by rewriting the intent to "latest". A pin without a timestamp gets
 *     one the first time a pass sees it.
 *  2. Ask every release source for the newest version. When nothing is newer
 *     but a running daemon still reports an older version (a pass was killed
 *     between activation and restart), restart it on CurrentVersion.
 *  3. Unless the disk is too full for another version, install it, validate the
 *     payload and run its `--version` smoke test. If the check times out,
 *     the next pass checks the installed copy again.
 *  4. Activate it. If the daemon was running, restart it on the new version
 *     and check that it answers; otherwise leave the daemon stopped.
 *  5. On a failed check, reactivate the previous version, pin it with reason
 *     "auto-rollback", and never retry the failed version. Restart the daemon
 *     on the previous version only when the failed one is what runs (or
 *     nothing answers): a rollback never stops a daemon that answers on
 *     another version, and a daemon answering on a newer release than the
 *     target is a success, not a failure (2026-11-27).
 */
export const PIN_MAX_AGE_MS = 7 * 24 * 60 * 60 * 1000

/** When a person's pin (`ouro rollback`) stops holding updates, or null when nothing a person pinned holds them. */
export function pinHoldsUntil(intent: VersionIntent | null, now: number): number | null {
  if (intent?.mode !== "pinned" || intent.reason === "auto-rollback") return null
  const pinnedAt = Date.parse(intent.pinnedAt ?? "")
  const expiresAt = (Number.isNaN(pinnedAt) ? now : pinnedAt) + PIN_MAX_AGE_MS
  return now < expiresAt ? expiresAt : null
}

type SmokeTestResult = { ok: true } | { ok: false; detail?: string; timedOutAfterMs?: number }

export interface SelfUpdateDeps {
  now: () => number
  getCurrentVersion: () => string | null
  readIntent: () => VersionIntent | null
  writeIntent: (intent: VersionIntent | null) => void
  readState: () => SelfUpdateState | null
  writeState: (state: SelfUpdateState) => void
  /** Return the agent whose private queue received the notice. */
  notifyDeferred?: (message: string, since: string) => string
  wakeDeferred?: (agent: string, since: string, attempt: number) => Promise<void>
  lookupLatest: () => Promise<ReleaseLookup>
  /** An earlier pass can install a version and then wait to switch to it. */
  isInstalled?: (version: string) => boolean
  /** Calls `beforeNpm`, which throws when there is no room, only when it has to start npm. */
  install: (version: string, lookup: ReleaseLookup, beforeNpm: () => void, beforeUnpack: (donors: string[]) => void) => Promise<ReleaseSourceName>
  validate: (version: string) => { ok: boolean; message?: string }
  smokeTest: (version: string) => Promise<SmokeTestResult>
  activate: (version: string) => void
  pruneAfterUpdate?: (preserve: string[]) => void
  /** A busy daemon may still be using the previous release when it can't report its version. */
  uncertainDaemonFallback?: (daemonVersion: string | null) => string | null
  /** Removes versions beyond the ones to keep while `version` is installed and waits for its switch. */
  pruneWaiting?: (version: string, preserve: string[]) => void
  isDaemonRunning: () => Promise<boolean>
  /** The version a running daemon reports, or null when none answers. */
  runningDaemonVersion: () => Promise<string | null>
  /**
   * Restart a running daemon on the active version and judge it by health: it passes when it comes up healthy on
   * that version or a newer one. `runningVersion` is what it answered with, when it answered.
   */
  restartDaemon: (expectedVersion: string) => Promise<{ ok: boolean; detail?: string; runningVersion?: string | null }>
  /**
   * True when a runtime replacement booted the daemon's launchd label out and
   * died before loading the new plist, so nothing will start the daemon again.
   * A label someone booted out on purpose does not count.
   */
  isDaemonReplacementStranded?: () => boolean
  /** True while `ouro dev` owns the daemon; the updater must not replace a dev daemon. */
  isDevMode: () => boolean
  acquireLock: () => (() => void) | null
  /**
   * Free disk where versions are installed and roughly what one more version needs (with npm, its dependencies too),
   * or null when unknown. A pass that would fill the disk stops before installing; on a small device a half-written
   * install can leave no room for anything else. `downloadBytes` is about what downloading the release to look at it takes.
   */
  diskSpace?: (withNpm: boolean) => { freeBytes: number; neededBytes: number; downloadBytes?: number } | null
  /** Remove spare versions, and with `releasePrevious` the previous one too. The current release stays for rollback. */
  reclaimDisk?: (preserve: string[], releasePrevious: boolean) => void
  /** The disk that removing the previous version would free, in bytes. Comes with `reclaimDisk`. */
  previousFrees?: (preserve: string[]) => number
  /** The version `previous` names when it isn't installed any more, and how to remove that link. */
  missingPrevious?: () => { version: string; forget: () => void } | null
  /**
   * Memory this machine has available and the floor below which an install
   * must not start, or null when unknown or not limited. An install peaks at
   * a few hundred MB; on a 1 GB device starting one too low starves the rest.
   */
  memory?: () => { availableBytes: number; floorBytes: number } | null
  /** Only the Linux adapter runs the checked entry directly, without an overlapping launcher. */
  directRestart?: boolean
  /** Waits between memory checks before a restart; defaults to a timer. */
  sleep?: (ms: number) => Promise<void>
}

/**
 * Restarting the daemon briefly runs `ouro up` beside this pass and the daemon
 * it replaces, so a restart needs this much above the memory floor to keep the
 * floor while it runs.
 */
export const RESTART_MEMORY_HEADROOM_BYTES = 128 * 1024 * 1024
// #3856, 2026-12-27: ten 1 GiB Linux trials used up to 64 MiB after smoke, plus 16 MiB
// for variation. An estimate for the direct child only, not the launcher or a cold agent turn.
const DIRECT_RESTART_HEADROOM_BYTES = 80 * 1024 * 1024
const RESTART_MEMORY_WAIT_MS = 180_000
const RESTART_MEMORY_POLL_MS = 10_000

export interface SelfUpdateResult {
  outcome: SelfUpdateOutcome | "busy"
  summary: string
  state?: SelfUpdateState
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function installNotServedYet(error: unknown, text: string, version: string): boolean {
  if (error instanceof ReleaseInstallError) return error.notServedYet
  // Other installers can throw a single error or one message per source.
  if (typeof error === "object" && error !== null && "failures" in error && Array.isArray(error.failures)) {
    return error.failures.length > 0 && error.failures.every((failure) => isTarballNotServedYet(failure, version))
  }
  return isTarballNotServedYet(text, version)
}

async function trackWait(deps: SelfUpdateDeps, previous: SelfUpdateState | null, state: SelfUpdateState, summary: string, now: number): Promise<void> {
  const waiting = state.outcome === "deferred" || state.outcome === "install-failed" || state.outcome === "install-timed-out" || state.outcome === "check-timed-out"
  if (!waiting && !(state.outcome === "unreachable" && previous?.deferredSince)) return

  // A different download or a transient lookup failure isn't progress. Older records only
  // establish the last time the wait was observed, never how long it had already lasted.
  const since = previous?.currentVersion === state.currentVersion
    ? previous.deferredSince ?? (previous.outcome === "deferred" ? previous.lastRunAt : undefined) : undefined
  state.deferredSince = since && Date.parse(since) <= now ? since : state.lastRunAt
  if (since === state.deferredSince && previous?.notifiedAgent) {
    state.notifiedAgent = previous.notifiedAgent
    state.noticeWoken = previous.noticeWoken
    state.wakeFailures = previous.wakeFailures
  }
  if (!waiting || state.notifiedAgent || !updateOverdue(state, now) || !deps.notifyDeferred) return

  try {
    const running = await deps.runningDaemonVersion()
    // Don't forward npm output or URLs from an installer into an agent's private turn.
    const reason = state.outcome === "deferred" || state.outcome === "check-timed-out"
      ? (state.waitingInstalled ? state.detail : "release not served yet")
      : (summary.startsWith("not enough free") ? summary : "installation failed; see `ouro status`")
    state.notifiedAgent = deps.notifyDeferred(
      `Ouro update needs attention: running ${running ?? "unknown"}, waiting for ${state.latestVersion} since ${state.deferredSince}. ${reason}. Check \`ouro status\` for a newer release before retrying: \`${retryUpdate(state)}\``,
      state.deferredSince,
    )
  } catch (error) {
    state.noticeError = errorText(error)
  }
}

/** Record the choice even when only the intent is stale, without replacing the previous link with itself. */
function selectRelease(deps: SelfUpdateDeps, target: string, current: string | null, before: VersionIntent | null): void {
  deps.writeIntent({ schemaVersion: 1, mode: "latest", targetVersion: target })
  if (target === current) return
  try {
    deps.activate(target)
  } catch (error) {
    // Never leave the launcher committed to a switch we reported as failed.
    deps.writeIntent(before)
    throw error
  }
}

export async function runSelfUpdate(deps: SelfUpdateDeps, installedVersion?: string): Promise<SelfUpdateResult> {
  const release = deps.acquireLock()
  if (!release) {
    return { outcome: "busy", summary: "another ouro self-update is already running" }
  }
  let result: SelfUpdateResult
  try {
    result = await runLocked(deps, installedVersion)
  } finally {
    release()
  }
  // The daemon can wait for the whole turn, including the retry the note asks for.
  const state = result.state
  if (!state?.notifiedAgent || !state.deferredSince || state.noticeWoken || !deps.wakeDeferred) return result
  const attempt = state.wakeFailures ?? 0
  try {
    await deps.wakeDeferred(state.notifiedAgent, state.deferredSince, attempt)
    state.noticeWoken = true
  } catch (error) {
    state.wakeFailures = attempt + 1
    state.noticeError = errorText(error)
    emitNervesEvent({
      level: "warn", component: "daemon", event: "daemon.self_update_wake_failed",
      message: "the update note was queued but the wake failed",
      meta: { agent: state.notifiedAgent, error: state.noticeError },
    })
  }
  // A newer pass owns its own result. Its next wake check can see the worker's execution receipt.
  const unlock = deps.acquireLock()
  if (unlock) {
    try {
      const saved = deps.readState()
      if (saved?.lastRunAt === state.lastRunAt && saved.deferredSince === state.deferredSince) deps.writeState(state)
    } finally {
      unlock()
    }
  }
  return result
}

async function runLocked(deps: SelfUpdateDeps, installedVersion?: string): Promise<SelfUpdateResult> {
  const now = deps.now()
  const previous = deps.readState()
  const failedVersions = [...(previous?.failedVersions ?? [])]
  const currentVersion = deps.getCurrentVersion()
  // A version activated since the last pass has its own previous one.
  let removedPrevious = previous?.currentVersion === currentVersion ? previous?.removedPrevious : undefined

  /** Records a removed previous version, unless it failed here and a better one is already recorded. */
  const recordRemoved = (version: string) => {
    if (!removedPrevious || !failedVersions.includes(version)) removedPrevious = version
  }
  // A pass that was killed can leave the link without its version, and activating another replaces the link.
  const lost = deps.missingPrevious?.()
  if (lost) recordRemoved(lost.version)

  const finish = async (outcome: SelfUpdateOutcome, fields: Partial<SelfUpdateState> & { summary: string }): Promise<SelfUpdateResult> => {
    const { summary, ...rest } = fields
    const failed = SELF_UPDATE_FAILURE_OUTCOMES.has(outcome)
    // This can remove the previous version, so it comes before looking for a missing one.
    if (rest.waitingInstalled && rest.latestVersion && rest.latestVersion !== currentVersion) {
      deps.pruneWaiting?.(rest.latestVersion, preserve)
    }
    const missingPrevious = deps.missingPrevious?.() ?? null
    if (missingPrevious) recordRemoved(missingPrevious.version)
    // A newly activated version has the one it replaced to go back to.
    else if (outcome === "updated" && deps.getCurrentVersion() !== currentVersion) removedPrevious = undefined
    const state: SelfUpdateState = {
      schemaVersion: 1,
      lastRunAt: new Date(now).toISOString(),
      outcome,
      currentVersion: deps.getCurrentVersion(),
      failedVersions,
      consecutiveFailures: failed ? (previous?.consecutiveFailures ?? 0) + 1 : 0,
      ...(removedPrevious ? { removedPrevious } : {}),
      ...rest,
      detail: rest.detail ?? summary,
    }
    await trackWait(deps, previous, state, summary, now)
    deps.writeState(state)
    missingPrevious?.forget()
    if (outcome === "updated") deps.pruneAfterUpdate?.(preserve)
    emitNervesEvent({
      level: failed || state.noticeError ? "warn" : "info",
      component: "daemon",
      event: "daemon.self_update_result",
      message: summary,
      meta: { outcome, currentVersion: state.currentVersion, latestVersion: state.latestVersion ?? null, noticeError: state.noticeError },
    })
    return { outcome, summary, state }
  }

  /**
   * Restart the daemon on `target`. On a failed health check, never retry
   * `target` and pin and reactivate `fallback`; restart on it only when the
   * daemon runs `target` or does not answer. Returns the rolled-back result,
   * or the version the daemon is healthy on.
   */
  const restartOrRollBack = async (target: string, fallback: string | null, source?: ReleaseSourceName): Promise<SelfUpdateResult | { healthyOn: string }> => {
    const health = await deps.restartDaemon(target)
    if (health.ok) return { healthyOn: health.runningVersion ?? target }
    const why = health.detail ?? "no detail"
    const answering = await deps.runningDaemonVersion()
    if (answering && answering !== target && cliVersionAtLeast(answering, target)) {
      // A newer release came up while this pass waited on its own: the machine is ahead of the target, not broken.
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.self_update_newer_release_running",
        message: "the daemon came up on a newer release than the one this pass installed; counting it as healthy",
        meta: { target, running: answering, detail: why },
      })
      return { healthyOn: answering }
    }
    failedVersions.push(target)
    if (!fallback) {
      return finish("rolled-back", {
        summary: `${target} did not come up healthy (${why}) and there is no previous version to return to`,
        latestVersion: target,
        source,
      })
    }
    deps.writeIntent({
      schemaVersion: 1,
      mode: "pinned",
      targetVersion: fallback,
      pinnedAt: new Date(now).toISOString(),
      reason: "auto-rollback",
    })
    deps.activate(fallback)
    if (answering && answering !== target) {
      // The failed release is not what runs, so stopping the daemon would only take a healthy one down.
      return finish("rolled-back", {
        summary: `${target} did not come up healthy (${why}); rolled back to ${fallback} and left the daemon running on ${answering}`,
        latestVersion: target,
        source,
      })
    }
    // Give memory time to come back, then restart whatever it says: no later pass starts a stopped daemon, and on
    // Linux the daemon that just failed is what starts the passes.
    await memoryShortfall()
    const restored = await deps.restartDaemon(fallback)
    return finish("rolled-back", {
      summary: `${target} did not come up healthy (${why}); rolled back to ${fallback}${restored.ok ? "" : ` but the daemon did not answer on it either (${restored.detail ?? "no detail"})`}`,
      latestVersion: target,
      source,
    })
  }

  const mb = (bytes: number) => Math.round(bytes / (1024 * 1024))
  const headroom = deps.directRestart ? DIRECT_RESTART_HEADROOM_BYTES : RESTART_MEMORY_HEADROOM_BYTES
  let polls = 0
  const memoryShortfall = async () => {
    const sleep = deps.sleep ?? ((ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms)))
    let memory = deps.memory?.()
    while (memory && memory.availableBytes < memory.floorBytes + headroom) {
      if (polls >= RESTART_MEMORY_WAIT_MS / RESTART_MEMORY_POLL_MS) {
        return `${mb(memory.availableBytes)} MB available; need ${mb(memory.floorBytes)} MB free plus ${mb(headroom)} MB for the switch`
      }
      polls++
      await sleep(RESTART_MEMORY_POLL_MS)
      memory = deps.memory?.()
    }
    return null
  }
  const waitForRoom = async (target: string, source?: ReleaseSourceName): Promise<SelfUpdateResult | null> => {
    const low = await memoryShortfall()
    if (!low) return null
    // A person's pin holds the hourly passes, so only they can try this again.
    const held = deps.readIntent()
    const pinned = held?.mode === "pinned" && held.reason !== "auto-rollback"
    return finish("deferred", {
      summary: `${target} is installed but waits for memory: ${low}. ${pinned ? "This machine is pinned, so run it again when there is room" : "Trying again next pass"}`,
      detail: low, latestVersion: target, waitingInstalled: true, source,
    })
  }

  // 1. Pins. A named update is an explicit choice, but never an implicit rollback.
  const intent = deps.readIntent()
  if (!installedVersion && intent?.mode === "pinned" && intent.reason !== "auto-rollback") {
    let pinnedAt = intent.pinnedAt
    if (!pinnedAt || Number.isNaN(Date.parse(pinnedAt))) {
      // A pin written before pins carried a timestamp: start its clock now and
      // record it in the intent itself, so the pin cannot outlive its expiry.
      pinnedAt = new Date(now).toISOString()
      deps.writeIntent({ ...intent, pinnedAt })
    }
    const holdsUntil = pinHoldsUntil({ ...intent, pinnedAt }, now)
    if (holdsUntil !== null) {
      const until = new Date(holdsUntil).toISOString()
      return finish("pinned", {
        summary: `pinned to ${intent.targetVersion} by ouro rollback; unattended updates resume after ${until} (run \`ouro update\` to resume now)`,
        detail: `pin honored until ${until}`,
      })
    }
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.self_update_pin_expired",
      message: "a rollback pin older than the maximum age no longer blocks updates",
      meta: { targetVersion: intent.targetVersion, pinnedAt },
    })
    deps.writeIntent({ schemaVersion: 1, mode: "latest", targetVersion: intent.targetVersion })
  }

  // 2. Lookup.
  const lookup: ReleaseLookup = installedVersion ? { latestVersion: installedVersion, answers: [] } : await deps.lookupLatest()
  const sourceSummary = lookup.answers.map((answer) => `${answer.source}: ${answer.version ?? answer.error}`).join("; ")
  const latest = lookup.latestVersion
  if (!latest) {
    return finish("unreachable", { summary: `no release source answered (${sourceSummary})` })
  }
  const lookupSource = lookup.answers.find((answer) => answer.version === latest)?.source
  const daemonVersion = deps.isDevMode() ? null : await deps.runningDaemonVersion()
  const preserve = [daemonVersion, intent?.targetVersion, deps.uncertainDaemonFallback?.(daemonVersion)]
    .filter((version): version is string => Boolean(version))
  let fallback = currentVersion
  if (installedVersion) {
    if (!deps.isInstalled?.(installedVersion)) {
      return { outcome: "rejected", summary: `${installedVersion} is not a usable installed release; run \`ouro version\` to see what is here` }
    }
    if ([currentVersion, daemonVersion].some((v) => v && v !== "unknown" && compareCliVersions(v, installedVersion) > 0)) {
      return { outcome: "rejected", summary: `to go back to ${installedVersion}, run \`ouro rollback ${installedVersion}\`` }
    }
    if (installedVersion === currentVersion) {
      fallback = daemonVersion && daemonVersion !== installedVersion && !failedVersions.includes(daemonVersion) && deps.isInstalled(daemonVersion) ? daemonVersion : null
    }
  } else if (currentVersion && compareCliVersions(latest, currentVersion) <= 0) {
    // A pass killed between activation and restart leaves the old daemon
    // running; finish the job instead of reporting "current" forever.
    // A daemon ahead of CurrentVersion was updated by someone else and stays, unless it runs a release that failed here.
    const daemonNeedsRestart = daemonVersion !== null && daemonVersion !== currentVersion
      && (!cliVersionAtLeast(daemonVersion, currentVersion) || failedVersions.includes(daemonVersion))
    if (daemonVersion && daemonNeedsRestart) {
      const wait = await waitForRoom(currentVersion, lookupSource)
      if (wait) return wait
      if (deps.isDevMode() || !await deps.isDaemonRunning()) {
        return finish("current", { summary: `selected ${currentVersion}; the daemon is no longer running here, so it was left alone`, latestVersion: latest })
      }
      const restart = await restartOrRollBack(currentVersion, failedVersions.includes(daemonVersion) ? null : daemonVersion)
      if (!("healthyOn" in restart)) return restart
      return finish("updated", {
        summary: `daemon was still running ${daemonVersion}; restarted it on ${currentVersion} and it is healthy`,
        latestVersion: latest,
        source: lookupSource,
      })
    }
    const failedSources = lookup.answers.filter((answer) => !answer.version).map((answer) => `${answer.source}: ${answer.error}`)
    // A mirror can lag for weeks. When it is the only source that answered,
    // nothing confirms this version is the newest, so the pass is not "current".
    const confirmed = lookup.answers.some((answer) => answer.version && answer.source !== "npm-registry")
    const verdict = confirmed
      ? `current at ${currentVersion}`
      : `cannot confirm ${currentVersion} is the newest release: only the configured npm registry answered (${latest}), and it can lag behind`
    let summary = `${verdict}${failedSources.length ? ` (unreachable: ${failedSources.join("; ")})` : ""}`
    // 2026-11-16: an interrupted replacement left the daemon's job unloaded and
    // every pass reported "current" for six days while nothing ran.
    if (!daemonVersion && !deps.isDevMode() && deps.isDaemonReplacementStranded?.()) {
      const restart = await deps.restartDaemon(currentVersion)
      emitNervesEvent({
        level: restart.ok ? "warn" : "error",
        component: "daemon",
        event: "daemon.self_update_unloaded_daemon_restarted",
        message: "a runtime replacement left the daemon's launch agent unloaded; ran ouro up to load it again",
        meta: { currentVersion, ok: restart.ok, detail: restart.detail ?? null },
      })
      summary += restart.ok
        ? "; an interrupted daemon replacement had left nothing running, so started the daemon again and it is healthy"
        : `; an interrupted daemon replacement had left nothing running, and starting the daemon again failed: ${restart.detail ?? "no detail"}`
    }
    return finish(confirmed ? "current" : "unreachable", {
      summary,
      latestVersion: latest,
      source: lookupSource,
    })
  }
  if (failedVersions.includes(latest)) {
    return finish("rejected", {
      summary: `latest ${latest} failed its checks on this machine earlier; staying on ${currentVersion} until a newer release ships`,
      latestVersion: latest,
    })
  }

  // 3. Install (when there is room), validate, smoke test.
  /** Set when the release fits only without the previous version, and only if it needs no npm. */
  let previousGoesUnlessNpm = false
  const releasePrevious = () => {
    deps.reclaimDisk!(preserve, true)
    const missing = deps.missingPrevious?.()
    if (missing) recordRemoved(missing.version)
  }
  /** Why another version doesn't fit now, or null. npm needs room for the dependencies too, so this is asked again before it runs. */
  const shortage = (withNpm: boolean): string | null => {
    // Before anything is removed: no disk helps when memory is short.
    const memory = deps.memory?.() ?? null
    if (memory && memory.availableBytes < memory.floorBytes) {
      return `not enough free memory to install ${latest}: MemAvailable ${mb(memory.availableBytes)} MB, below the ${mb(memory.floorBytes)} MB floor; staying on ${currentVersion}`
    }
    let space = deps.diskSpace?.(withNpm) ?? null
    let looksFirst = false
    if (space && space.freeBytes < space.neededBytes && deps.reclaimDisk) {
      deps.reclaimDisk(preserve, false)
      space = deps.diskSpace!(withNpm)
      if (space && space.freeBytes < space.neededBytes && currentVersion) {
        // The previous version goes only when that is sure to make room (#4427).
        const room = space.freeBytes + deps.previousFrees!(preserve)
        if (room >= space.neededBytes) {
          const full = deps.diskSpace!(true)
          if (full && room >= full.neededBytes) {
            releasePrevious()
            space = deps.diskSpace!(withNpm)
          } else {
            // Only the release itself says whether it needs npm.
            looksFirst = space.freeBytes >= space.downloadBytes!
          }
        }
      }
    }
    previousGoesUnlessNpm = looksFirst
    if (!looksFirst && space && space.freeBytes < space.neededBytes) {
      return `not enough free disk to install ${latest}: ${mb(space.freeBytes)} MiB free, about ${mb(space.neededBytes)} MiB needed; staying on ${currentVersion}`
    }
    return null
  }
  const kept = Boolean(installedVersion) || deps.isInstalled?.(latest) === true
  const short = kept ? null : shortage(false)
  if (short) return finish("install-failed", { summary: short, latestVersion: latest })
  let installSource = lookupSource
  try {
    if (!kept) {
      installSource = await deps.install(latest, lookup, () => {
        const short = shortage(true)
        if (short) throw new Error(short)
      }, (donors) => {
        if (!previousGoesUnlessNpm) return
        if (!donors.includes(currentVersion!)) throw new Error("only the version that has to make room has the same dependencies")
        releasePrevious()
      })
    }
  } catch (error) {
    const said = errorText(error)
    if (error instanceof ReleaseInstallError && error.allTimedOut) {
      return finish("install-timed-out", {
        summary: `every source timed out installing ${latest}; ${currentVersion ? `staying on ${currentVersion}` : "no version was activated"}`,
        detail: said,
        latestVersion: latest,
      })
    }
    // Wait quietly only when every source said "not served yet"; one mirror's ETARGET must not hide another source's real failure.
    if (installNotServedYet(error, said, latest)) {
      return finish("deferred", {
        summary: `${latest} is listed but its tarball is not served yet; staying on ${currentVersion} and trying again next pass`,
        detail: said,
        latestVersion: latest,
      })
    }
    return finish("install-failed", { summary: said, latestVersion: latest })
  }
  const daemonWasRunning = !deps.isDevMode() && await deps.isDaemonRunning()
  if ((daemonWasRunning || deps.directRestart) && deps.memory) {
    const wait = await waitForRoom(latest, installSource)
    if (wait) return wait
  }
  const validation = deps.validate(latest)
  const smoke: SmokeTestResult = validation.ok ? await deps.smokeTest(latest) : { ok: false, detail: validation.message }
  if (!smoke.ok) {
    if (smoke.timedOutAfterMs !== undefined) {
      const stayed = currentVersion ? `staying on ${currentVersion}` : "no version was activated"
      const detail = `${latest} is installed, but its --version check timed out after ${smoke.timedOutAfterMs / 1000} s; ${stayed}`
      const retry = installedVersion ? `run \`ouro update ${latest}\` again` : "checking again next pass"
      return finish("check-timed-out", {
        summary: `${detail}; ${retry}`,
        detail,
        waitingInstalled: true,
        latestVersion: latest,
        source: installSource,
      })
    }
    failedVersions.push(latest)
    return finish("rejected", {
      summary: `${latest} failed its pre-activation check: ${smoke.detail ?? "no detail"}; staying on ${currentVersion}`,
      latestVersion: latest,
      source: installSource,
    })
  }

  // 4. Activate, then restart a running daemon on the new version.
  if (daemonWasRunning && deps.memory) {
    const wait = await waitForRoom(latest, installSource)
    if (wait) return wait
  }
  const restartNeeded = daemonWasRunning && !deps.isDevMode() && await deps.isDaemonRunning()
  selectRelease(deps, latest, currentVersion, intent)
  let healthyOn = latest
  if (restartNeeded) {
    const restart = await restartOrRollBack(latest, fallback, installSource)
    if (!("healthyOn" in restart)) return restart
    healthyOn = restart.healthyOn
  }
  const switched = installedVersion
    ? `selected installed ${latest} for this and future starts`
    : `updated ${currentVersion ?? "unknown"} -> ${latest} via ${installSource}`
  const healthy = healthyOn === latest ? "; daemon restarted and healthy" : `; daemon restarted and healthy on ${healthyOn}`
  return finish("updated", {
    summary: switched + (restartNeeded ? healthy : "; daemon was not running and was left stopped"),
    latestVersion: latest,
    source: installSource,
  })
}
