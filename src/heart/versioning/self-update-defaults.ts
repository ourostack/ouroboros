/* v8 ignore start -- production wiring for self-update: real network, npm, launchd and daemon socket; the logic it feeds is unit-tested through injected deps @preserve */
import { execFile as execFileCb, execFileSync, spawn } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { Readable } from "stream"
import { pipeline } from "stream/promises"
import type { ReadableStream } from "stream/web"
import { emitNervesEvent } from "../../nerves/runtime"
import { getPrivateRuntimePendingDir, pendingMessageOncePath, PRIVATE_RUNTIME_PENDING, queuePendingMessageOnce } from "../../mind/pending"
import { listHomeBundleAgents } from "../daemon/agent-discovery"
import { schedulerAgentAmong } from "../product/active"
import { privateTurnExecutionPath, privateTurnLedgerPath, readPrivateTurnLedger } from "../private-runtime/ledger"
import { readMachineIdentity } from "../machine-identity"
import { readLocalPresenceSettings } from "../daemon/presence"
import { parseStatusPayload } from "../daemon/cli-render"
import { DEFAULT_DAEMON_SOCKET_PATH, checkDaemonSocketAlive, sendDaemonCommand } from "../daemon/socket-client"
import { DAEMON_PLIST_LABEL } from "../daemon/launchd"
import { HANDOFF_HEALTH_REFUSED_EXIT_CODE, handoffSnapshot, judgeRestartAfterUpFailure, unsettledReason, type HandoffSnapshot } from "../daemon/handoff-blockers"
import { isRuntimeReplacementStranded, runtimeReplacementMarkerPath } from "../daemon/runtime-replacement-handoff"
import { refreshInstalledLauncher } from "./ouro-path-installer"
import { activateVersion, bytesFreedWithoutPrevious, cliVersionAtLeast, getCurrentVersion, getMissingPrevious, getOuroCliHome, getPreviousVersion, pruneOldVersions, validateInstalledVersionForActivation } from "./ouro-version-manager"
import { commandFailure, failureTail, installRelease, lookupLatestRelease, readGhToken, ReleaseTarballMissing, ReleaseTimeout, selfUpdateE2eOverrides, type ReleaseSourceDeps } from "./release-sources"
import type { SelfUpdateDeps } from "./self-update"
import { agentsOnV2OnlyMachine, runsOnOuroV2 } from "../daemon/v2-daemon"
import { macUpdates, type MacUpdates } from "./mac-updates"
import { acquireSelfUpdateLock, isSelfUpdateLockHeld } from "./self-update-lock"
import { DEFERRED_NOTICE_MS, readUpdateState, writeUpdateState } from "./update-state"
import { chooseUpdaterNodePath, ensureUpdaterAgent, isHostUserHome, restoreUpdaterAgentIfMissing, UPDATER_PLIST_LABEL, type UpdaterAgentRestoreResult, type UpdaterAgentResult } from "./updater-launchd"
import { readVersionIntent, versionIntentPath, writeVersionIntent } from "./version-intent"
import { DEFAULT_SELF_UPDATE_MIN_MEM_AVAILABLE_MB, gentleUpdaterCommand, memAvailableBytes, ownMemoryStat, readHostSelfUpdateConfig, updaterPassArgs, usableMemoryBytes } from "./host-self-update"

const DAEMON_UP_TIMEOUT_MS = 10 * 60_000
const DAEMON_HEALTH_WAIT_MS = 90_000

function execFileText(command: string, args: string[], options: { timeoutMs: number; env?: Record<string, string> }): Promise<string> {
  return new Promise((resolve, reject) => {
    execFileCb(command, args, { timeout: options.timeoutMs, maxBuffer: 16 * 1024 * 1024, env: { ...process.env, ...options.env } }, (error, stdout, stderr) => {
      if (error) {
        // execFile reports a deadline kill without an exit code. A completed command or a buffer error has a code.
        const timedOut = error.killed === true && error.code == null
        // All of stderr: the caller picks the lines that matter (npm names the failing file near the top).
        const reason = commandFailure(command, args, { killed: timedOut, message: error.message }, String(stderr || ""), options.timeoutMs)
        reject(timedOut ? new ReleaseTimeout(reason) : new Error(reason))
        return
      }
      resolve(String(stdout))
    })
  })
}

async function fetchJson(url: string, timeoutMs: number, headers: Record<string, string> = {}): Promise<unknown> {
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), timeoutMs)
  try {
    const response = await fetch(url, {
      signal: controller.signal,
      headers: { accept: "application/json", "user-agent": "ouro-self-update", ...headers },
    })
    if (!response.ok) throw new Error(`HTTP ${response.status} from ${new URL(url).host}`)
    return await response.json()
  } catch (error) {
    if (controller.signal.aborted && error instanceof Error && error.name === "AbortError") {
      throw new ReleaseTimeout(`timed out after ${Math.round(timeoutMs / 1000)}s reaching ${new URL(url).host}`)
    }
    throw error
  } finally {
    clearTimeout(timer)
  }
}

async function download(url: string, file: string, timeoutMs: number): Promise<void> {
  const signal = AbortSignal.timeout(timeoutMs)
  const response = await fetch(url, { signal, headers: { "user-agent": "ouro-self-update" } })
  if (response.status === 404) throw new ReleaseTarballMissing(`HTTP 404 downloading the release from ${new URL(url).host}`)
  if (!response.ok) throw new Error(`HTTP ${response.status} from ${new URL(url).host}`)
  try {
    await pipeline(Readable.fromWeb(response.body as ReadableStream), fs.createWriteStream(file))
  } catch (error) {
    // Once headers arrive, fetch can report the same deadline as an AbortError on the response body.
    if (signal.aborted && error instanceof Error && error.name === "AbortError") throw signal.reason
    throw error
  }
}

/**
 * Run a command with stdin closed and OURO_UNATTENDED=1. `ouro up` can prompt
 * (for example about manually cloned bundles); unattended, every prompt takes
 * its default answer at once instead of waiting out the restart timeout.
 */
function runDetachedFromStdin(command: string, args: string[], timeoutMs: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, OURO_UNATTENDED: "1" } })
    let stderr = ""
    let stdout = ""
    child.stderr?.on("data", (chunk) => { stderr = (stderr + String(chunk)).slice(-4000) })
    // `ouro up` reports why it failed on stdout, so without it a failure reads "exited 1: " with nothing after.
    child.stdout?.on("data", (chunk) => { stdout = (stdout + String(chunk)).slice(-4000) })
    const timer = setTimeout(() => {
      child.kill("SIGTERM")
      reject(new Error(`${command} ${args.join(" ")} timed out after ${Math.round(timeoutMs / 1000)}s`))
    }, timeoutMs)
    child.on("error", (error) => {
      clearTimeout(timer)
      reject(error)
    })
    child.on("close", (code) => {
      clearTimeout(timer)
      if (code === 0) resolve()
      else reject(Object.assign(
        new Error(`${args.join(" ")} exited ${code}: ${failureTail(stderr) || failureTail(stdout) || "no output"}`),
        { exitCode: code },
      ))
    })
  })
}

/** The last three non-empty lines of a command's output, without terminal colour codes. */
async function daemonHandoffSnapshot(socketPath: string): Promise<HandoffSnapshot | null> {
  try {
    const response = await sendDaemonCommand(socketPath, { kind: "daemon.status" })
    const payload = parseStatusPayload(response.data)
    return payload ? handoffSnapshot(payload) : null
  } catch {
    return null
  }
}

const EMPTY_HANDOFF_SNAPSHOT: HandoffSnapshot = { blockers: [], workers: [], healthCheckCount: 0 }

export const releaseSourceDeps: ReleaseSourceDeps = { fetchJson, execFile: execFileText, download, githubToken: () => readGhToken(), ...selfUpdateE2eOverrides(process.env) }

export { isSelfUpdateLockHeld }

function versionEntry(cliHome: string, version: string): string {
  return path.join(cliHome, "versions", version, "node_modules", "@ouro.bot", "cli", "dist", "heart", "daemon", "ouro-entry.js")
}

async function runningDaemonVersion(socketPath: string): Promise<string | null> {
  try {
    const response = await sendDaemonCommand(socketPath, { kind: "daemon.status" })
    return parseStatusPayload(response.data)?.overview.version ?? null
  } catch {
    return null
  }
}

export function createDefaultSelfUpdateDeps(options: { homeDir?: string; socketPath?: string } = {}): SelfUpdateDeps {
  const homeDir = options.homeDir ?? os.homedir()
  const cliHome = getOuroCliHome(homeDir)
  // The package end-to-end test must never see a daemon on the host machine.
  const socketPath = process.env.OURO_SELF_UPDATE_E2E === "1"
    ? path.join(cliHome, "e2e-no-daemon.sock")
    : options.socketPath ?? DEFAULT_DAEMON_SOCKET_PATH
  const launcher = path.join(cliHome, "bin", "ouro-launcher.js")
  const bundlesRoot = path.join(homeDir, "AgentBundles")
  const pending = (agent: string) => getPrivateRuntimePendingDir(agent, path.join(bundlesRoot, `${agent}.ouro`))
  const notice = (since: string) => ({ timestamp: Date.parse(since) + DEFERRED_NOTICE_MS, packetId: `self-update:${since}` })
  // #3856, 2026-12-27: a 1 MiB V8 semi-space cut the measured Linux overlap by ~10 MiB.
  // Child arguments only: the daemon and its workers keep their own heap settings.
  const directRestart = process.platform === "linux"
  const childArgs = directRestart ? ["--max-semi-space-size=1", "--optimize-for-size"] : []
  return {
    now: () => Date.now(),
    getCurrentVersion: () => getCurrentVersion({ homeDir }),
    readIntent: () => readVersionIntent({ homeDir }),
    writeIntent: (intent) => intent ? writeVersionIntent(intent, { homeDir }) : fs.unlinkSync(versionIntentPath(homeDir)),
    readState: () => readUpdateState({ homeDir }),
    writeState: (state) => writeUpdateState(state, { homeDir }),
    notifyDeferred: (content, since) => {
      const managed = listHomeBundleAgents({
        bundlesRoot, machineId: readMachineIdentity(homeDir)?.machineId ?? null, presenceEnabled: readLocalPresenceSettings(homeDir).enabled,
      }).filter((name) => !runsOnOuroV2(path.join(bundlesRoot, `${name}.ouro`)))
      const agent = schedulerAgentAmong(managed)
      if (!agent) throw new Error("no local agent manages this machine; check `ouro status`")
      queuePendingMessageOnce(pending(agent), { ...PRIVATE_RUNTIME_PENDING, ...notice(since), from: "ouro-self-update", content })
      return agent
    },
    wakeDeferred: async (agent, since, attempt) => {
      const key = `self-update:${agent}:${since}:attempt:`
      const ledger = privateTurnLedgerPath(agent, { bundlesRoot })
      const queued = pendingMessageOncePath(pending(agent), notice(since))
      // Execution is claimed before the session lease. The worker may take the note after its dispatch times out.
      const started = () => !fs.existsSync(queued) && readPrivateTurnLedger(ledger).some(row =>
        row.executable && row.triggerSource === "self-update" && row.idempotencyKey.startsWith(key)
        && fs.existsSync(privateTurnExecutionPath(ledger, row.receiptId)))
      if (started()) return
      try {
        const answer = await sendDaemonCommand(socketPath, {
          kind: "private.wake", agent, reason: "Ouro update needs attention", triggerSource: "self-update", budgetClass: "scheduled",
          idempotencyKey: `${key}${attempt}`,
          originRefs: [{ kind: "update-wait", id: since }, { kind: "cli-command", id: "ouro self-update" }],
        })
        if (!answer.ok) throw new Error(answer.error ?? "the daemon refused the wake")
        const decision = (answer.data as { decision?: { executable?: unknown } } | undefined)?.decision
        if (decision?.executable !== true) throw new Error(answer.message ?? "the daemon did not confirm the wake")
      } catch (error) {
        if (!started()) throw error
      }
    },
    lookupLatest: () => lookupLatestRelease(releaseSourceDeps),
    isInstalled: (version) => fs.existsSync(versionEntry(cliHome, version)) && validateInstalledVersionForActivation(version, { homeDir }).ok,
    install: (version, lookup, beforeNpm, beforeUnpack) => installRelease(version, lookup, cliHome, {
      ...releaseSourceDeps, beforeNpm, beforeUnpack,
      onInstallError: (kind, source, code) => {
        // The supervising job reads this only if it stops the pass before the final verdict.
        if (process.env.OURO_UNATTENDED === "1") process.stderr.write(`self-update attempt ${kind}: ${source}${code ? `: ${code}` : ""}\n`)
      },
    }),
    validate: (version) => validateInstalledVersionForActivation(version, { homeDir }),
    smokeTest: async (version) => {
      // 60 s: this session for #3986 12-27, keep the existing bound on a hung --version; derived from the original execFile timeout.
      const timeoutMs = 60_000
      try {
        const output = (await execFileText(process.execPath, [...childArgs, versionEntry(cliHome, version), "--version"], { timeoutMs })).trim()
        return output === version ? { ok: true } : { ok: false, detail: `--version printed "${output.slice(0, 120)}"` }
      } catch (error) {
        if (error instanceof ReleaseTimeout) return { ok: false, timedOutAfterMs: timeoutMs }
        return { ok: false, detail: failureTail(error instanceof Error ? error.message : String(error)) }
      }
    },
    activate: (version) => {
      activateVersion(version, { homeDir })
      // A machine without this daemon has nothing else that keeps the launcher current.
      refreshInstalledLauncher({ homeDir, runningFrom: __dirname })
    },
    uncertainDaemonFallback: version => version === "unknown" || (!version && fs.existsSync(socketPath)) ? getPreviousVersion({ homeDir }) : null,
    pruneAfterUpdate: (preserve) => { pruneOldVersions(readHostSelfUpdateConfig(cliHome)?.keepVersions, { homeDir, preserve }) },
    pruneWaiting: (waiting, preserve) => { pruneOldVersions(readHostSelfUpdateConfig(cliHome)?.keepVersions, { homeDir, waiting, preserve }) },
    isDaemonRunning: () => checkDaemonSocketAlive(socketPath),
    runningDaemonVersion: async () => (await checkDaemonSocketAlive(socketPath)) ? runningDaemonVersion(socketPath) : null,
    directRestart,
    restartDaemon: async (expectedVersion) => {
      // What already blocks handoff on the daemon being replaced: a release is not at fault for those.
      const before = (await checkDaemonSocketAlive(socketPath)) ? await daemonHandoffSnapshot(socketPath) : EMPTY_HANDOFF_SNAPSHOT
      let upFailure: string | null = null
      let upRefusedOnHandoffHealth = false
      try {
        // The updater holds the install lock and just selected the checked entry. Don't keep
        // a second launcher process resident throughout `up`, or follow a conflicting intent.
        const intent = readVersionIntent({ homeDir })
        if (directRestart && (getCurrentVersion({ homeDir }) !== expectedVersion || (intent && intent.targetVersion !== expectedVersion))) {
          throw new Error("the selected version changed before restart; check `ouro status`")
        }
        const entry = directRestart ? versionEntry(cliHome, expectedVersion) : launcher
        await runDetachedFromStdin(process.execPath, [...childArgs, entry, "up"], DAEMON_UP_TIMEOUT_MS)
      } catch (error) {
        upFailure = error instanceof Error ? error.message : String(error)
        upRefusedOnHandoffHealth = (error as { exitCode?: unknown }).exitCode === HANDOFF_HEALTH_REFUSED_EXIT_CODE
      }
      const deadline = Date.now() + DAEMON_HEALTH_WAIT_MS
      let seen: string | null = null
      // A newer release can come up in place of the expected one (someone else updated meanwhile); that is healthy too.
      const answeredOnTarget = (version: string | null): version is string => version !== null && cliVersionAtLeast(version, expectedVersion)
      while (Date.now() < deadline) {
        seen = await runningDaemonVersion(socketPath)
        if (answeredOnTarget(seen)) break
        await new Promise((resolve) => setTimeout(resolve, 2_000))
      }
      if (upFailure !== null) {
        let after: HandoffSnapshot | null = null
        if (upRefusedOnHandoffHealth && answeredOnTarget(seen)) {
          // Judge only a settled status: one read before health checks run or workers register hides problems.
          const settleDeadline = Date.now() + DAEMON_HEALTH_WAIT_MS
          for (;;) {
            after = await daemonHandoffSnapshot(socketPath)
            if (after === null || before === null || unsettledReason(before, after) === null) break
            if (Date.now() >= settleDeadline) break
            await new Promise((resolve) => setTimeout(resolve, 2_000))
          }
        }
        return { ...judgeRestartAfterUpFailure({ upFailure, upRefusedOnHandoffHealth, expectedVersion, seenVersion: seen, before, after }), runningVersion: seen }
      }
      if (answeredOnTarget(seen)) return { ok: true, runningVersion: seen }
      return { ok: false, runningVersion: seen, detail: seen ? `daemon answered with ${seen}, expected ${expectedVersion} or newer` : "daemon did not answer after ouro up" }
    },
    isDevMode: () => fs.existsSync(path.join(cliHome, "dev-config.json")),
    isDaemonReplacementStranded: () => {
      // The package end-to-end test must never start a daemon on the host machine.
      if (process.platform !== "darwin" || process.env.OURO_SELF_UPDATE_E2E === "1") return false
      if (!fs.existsSync(path.join(homeDir, "Library", "LaunchAgents", `${DAEMON_PLIST_LABEL}.plist`))) return false
      // `ouro up` starts no v1 daemon here, so there is none to bring back.
      if (agentsOnV2OnlyMachine(path.join(homeDir, "AgentBundles")).length > 0) return false
      let markerWrittenAtMs: number | null = null
      try { markerWrittenAtMs = fs.statSync(runtimeReplacementMarkerPath(cliHome)).mtimeMs } catch { /* no replacement pending */ }
      return isRuntimeReplacementStranded({
        markerWrittenAtMs,
        nowMs: Date.now(),
        labelLoaded: () => {
          try {
            execFileSync("launchctl", ["print", `gui/${os.userInfo().uid}/${DAEMON_PLIST_LABEL}`], { stdio: "ignore", timeout: 10_000 })
            return true
          } catch {
            return false
          }
        },
      })
    },
    acquireLock: () => acquireSelfUpdateLock(cliHome),
    diskSpace: (withNpm) => {
      try {
        const stats = fs.statfsSync(cliHome)
        const current = getCurrentVersion({ homeDir })
        const versionDir = current ? path.join(cliHome, "versions", current) : null
        // Without npm, a release is only its own files: the dependencies are hard links to an installed version's.
        const currentBytes = !versionDir ? 0
          : withNpm ? directoryBytes(versionDir)
            : directoryBytes(path.join(versionDir, "node_modules", "@ouro.bot", "cli"), "node_modules")
        const config = readHostSelfUpdateConfig(cliHome)
        const reserveBytes = (config?.reserveMb ?? 0) * 1024 * 1024
        // Another version is about the size of this one; without one to measure, assume a full install.
        const keptBytes = (currentBytes || 256 * 1024 * 1024) + INSTALL_HEADROOM_BYTES + reserveBytes
        return {
          freeBytes: stats.bavail * stats.bsize,
          neededBytes: withNpm && config?.lean ? Math.max(keptBytes, currentBytes * LEAN_NPM_PEAK) : keptBytes,
          // alpha.3254 downloads as 9.9 MiB and unpacks to 29.7.
          downloadBytes: currentBytes / 2,
        }
      } catch {
        return null
      }
    },
    missingPrevious: () => getMissingPrevious(homeDir),
    previousFrees: (preserve) => bytesFreedWithoutPrevious(homeDir, preserve),
    reclaimDisk: (preserve, releasePrevious) => {
      const pruned = pruneOldVersions(0, { homeDir, preserve, releasePrevious })
      emitNervesEvent({ component: "daemon", event: "daemon.self_update_reclaimed_disk", message: "pruned unused versions to make room for an update", meta: { releasePrevious, deleted: pruned.deleted } })
    },
    memory: () => {
      if (process.platform !== "linux") return null
      try {
        const availableBytes = memAvailableBytes(fs.readFileSync("/proc/meminfo", "utf8"))
        if (availableBytes === null) return null
        const floorMb = readHostSelfUpdateConfig(cliHome)?.minMemAvailableMb ?? DEFAULT_SELF_UPDATE_MIN_MEM_AVAILABLE_MB
        // /proc/meminfo can describe the entire host even in a 1 GiB cgroup.
        return { availableBytes: usableMemoryBytes(availableBytes, process.availableMemory(), ownMemoryStat((file) => fs.readFileSync(file, "utf8"))), floorBytes: floorMb * 1024 * 1024 }
      } catch {
        return null
      }
    },
  }
}

function whichCommand(command: string): string | null {
  for (const dir of (process.env.PATH ?? "").split(path.delimiter)) {
    if (!dir) continue
    const candidate = path.join(dir, command)
    try {
      fs.accessSync(candidate, fs.constants.X_OK)
      return candidate
    } catch {
      // not here
    }
  }
  return null
}

/** Room left after an install, for logs, sessions and the next update's download. */
const INSTALL_HEADROOM_BYTES = 64 * 1024 * 1024
/**
 * What npm has on disk at its fullest on a lean machine, where its downloads go in staging too, as a multiple of the
 * installed version: 305 to 319 MB for a 92 MB one, and an install with 280 MB free ran out (Ouroboros agent, from
 * the #4427 run, 2026-12-28; sure for that size). Not measured on other machines, which use npm's own cache.
 */
const LEAN_NPM_PEAK = 3.5

/** Disk used by a directory tree (allocated blocks, symlinks not followed), leaving out directories named `except`. */
function directoryBytes(dir: string, except?: string): number {
  let total = 0
  const pending = [dir]
  while (pending.length > 0) {
    const current = pending.pop()!
    let entries: fs.Dirent[]
    try {
      entries = fs.readdirSync(current, { withFileTypes: true })
    } catch {
      continue
    }
    for (const entry of entries) {
      const entryPath = path.join(current, entry.name)
      if (entry.isDirectory()) {
        if (entry.name !== except) pending.push(entryPath)
        continue
      }
      try {
        const stat = fs.lstatSync(entryPath)
        total += stat.blocks ? stat.blocks * 512 : stat.size
      } catch {
        // gone mid-walk
      }
    }
  }
  return total
}

function nodeMajorOf(nodePath: string): number | null {
  try {
    fs.accessSync(nodePath, fs.constants.X_OK)
    const version = execFileSync(nodePath, ["--version"], { encoding: "utf8", timeout: 10_000, stdio: ["ignore", "pipe", "ignore"] }).trim()
    const major = Number.parseInt(version.replace(/^v/, ""), 10)
    return Number.isFinite(major) ? major : null
  } catch {
    return null
  }
}

/**
 * Starts one unattended `ouro self-update` pass as its own process group, so it outlives the daemon restart it may
 * perform. Used where no launch agent schedules the updater (Linux). Returns what happened.
 */
export function launchUnattendedSelfUpdate(options: { homeDir?: string } = {}): string {
  const cliHome = getOuroCliHome(options.homeDir ?? os.homedir())
  const config = readHostSelfUpdateConfig(cliHome)
  if (!config?.enabled) return "not-enabled"
  if (isSelfUpdateLockHeld(cliHome)) return "busy"
  const launcher = path.join(cliHome, "bin", "ouro-launcher.js")
  if (!fs.existsSync(launcher)) return "no-launcher"
  const version = getCurrentVersion(options)
  let recorded: string | null = null
  try {
    recorded = readVersionIntent(options)?.targetVersion ?? null
  } catch {
    // An unreadable record is the launcher's to report, as it always has.
    recorded = "unreadable"
  }
  const args = updaterPassArgs({ entry: versionEntry(cliHome, version ?? ""), version, recorded, launcher }, fs.existsSync)
  const command = gentleUpdaterCommand(process.execPath, args, whichCommand)
  const child = spawn(command.file, command.args, {
    detached: true,
    stdio: "ignore",
    env: { ...process.env, OURO_UNATTENDED: "1", ...(config.lean ? { npm_config_omit: "optional" } : {}) },
  })
  child.unref()
  return "started"
}

export function ensureDefaultUpdaterAgent(options: { homeDir?: string } = {}): UpdaterAgentResult | "left-to-ouro-v2" | null {
  // The package end-to-end test runs in a throwaway HOME; it must never load
  // a real launch agent on the host.
  if (process.platform !== "darwin" || process.env.OURO_SELF_UPDATE_E2E === "1") return null
  const homeDir = options.homeDir ?? os.homedir()
  // A throwaway HOME (integration tests, synthetic bundles) must never touch the machine-wide label.
  if (!isHostUserHome(homeDir, os.userInfo().homedir)) return null
  // Where ouro-v2's hourly job updates `ouro`, a second job would be v1's on a Mac that has nothing else of v1's.
  // That holds with an old v1 job on disk too: writing or loading it again would put v1's back in charge.
  if (agentsOnV2OnlyMachine(path.join(homeDir, "AgentBundles")).length > 0) return isUpdaterLoaded() ? "unchanged" : "left-to-ouro-v2"
  const result = ensureUpdaterAgent({
    homeDir,
    userUid: os.userInfo().uid,
    nodePath: chooseUpdaterNodePath({
      execPath: process.execPath,
      runningMajor: Number.parseInt(process.versions.node, 10),
      majorOf: nodeMajorOf,
    }),
    readFile: (filePath) => {
      try { return fs.readFileSync(filePath, "utf8") } catch { return null }
    },
    writeFile: (filePath, content) => fs.writeFileSync(filePath, content, "utf8"),
    mkdirp: (dir) => fs.mkdirSync(dir, { recursive: true }),
    exec: (command) => { require("child_process").execSync(command, { stdio: "ignore" }) },
    runningUnderUpdaterAgent: process.env.XPC_SERVICE_NAME === UPDATER_PLIST_LABEL,
    updateInProgress: isSelfUpdateLockHeld(getOuroCliHome(homeDir)),
  })
  emitNervesEvent({
    component: "daemon",
    event: "daemon.self_update_agent_checked",
    message: "checked the unattended updater launch agent",
    meta: { result },
  })
  return result
}

/** The daemon's hourly check that launchd still has the updater; see restoreUpdaterAgentIfMissing. */
export function restoreDefaultUpdaterAgentIfMissing(options: { homeDir?: string } = {}): UpdaterAgentRestoreResult | null {
  if (process.platform !== "darwin" || process.env.OURO_SELF_UPDATE_E2E === "1") return null
  const homeDir = options.homeDir ?? os.homedir()
  if (!isHostUserHome(homeDir, os.userInfo().homedir)) return null
  return restoreUpdaterAgentIfMissing({
    homeDir,
    userUid: os.userInfo().uid,
    fileExists: (filePath) => fs.existsSync(filePath),
    exec: (command) => { require("child_process").execSync(command, { stdio: "ignore", timeout: 10_000 }) },
    updateInProgress: () => isSelfUpdateLockHeld(getOuroCliHome(homeDir)),
  })
}

function isUpdaterLoaded(): boolean {
  try {
    execFileSync("launchctl", ["list", UPDATER_PLIST_LABEL], { stdio: "ignore", timeout: 10_000 })
    return true
  } catch {
    return false
  }
}

/** What keeps `ouro` up to date here by itself; null on hosts without launchd, whose own setting answers. */
export function defaultMacUpdates(): MacUpdates | null {
  return process.platform === "darwin" ? macUpdates(os.homedir(), isUpdaterLoaded) : null
}
/* v8 ignore stop */
