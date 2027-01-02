/**
 * CLI default dependency wiring.
 *
 * Creates the production OuroCliDeps with real filesystem, socket, and
 * process bindings. Tests inject mocks for all of these.
 */

import { execFileSync, spawn, execSync } from "child_process"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { Duplex } from "node:stream"
import { getAgentBundlesRoot, getAgentRoot, getRepoRoot, PROVIDER_CREDENTIALS, type AgentProvider } from "../identity"
import { emitNervesEvent } from "../../nerves/runtime"
import { installOuroCommand as defaultInstallOuroCommand } from "../versioning/ouro-path-installer"
import { registerOuroBundleUti as defaultRegisterOuroBundleUti } from "../versioning/ouro-uti"
import { getCurrentVersion, getPreviousVersion, listInstalledVersions, activateVersion, ensureLayout, getOuroCliHome, pruneOldVersions, validateInstalledVersionForActivation } from "../versioning/ouro-version-manager"
import { CLI_UPDATE_CHECK_TIMEOUT_MS, CLI_UPDATE_DIST_TAG } from "../versioning/update-checker"
import { ensureSkillManagement as defaultEnsureSkillManagement } from "./skill-management-installer"
import {
  runHatchFlow as defaultRunHatchFlow,
  type HatchCredentialsInput,
} from "../hatch/hatch-flow"
import {
  listExistingBundles,
  loadSoulText,
  pickRandomIdentity,
} from "../hatch/specialist-orchestrator"
import { buildSpecialistSystemPrompt } from "../hatch/specialist-prompt"
import { detectRuntimeMode } from "./runtime-mode"
import { listHomeBundleAgents } from "./agent-discovery"
import { getPackageVersion } from "../../mind/bundle-manifest"
import { syncGlobalOuroBotWrapper as defaultSyncGlobalOuroBotWrapper } from "../versioning/ouro-bot-global-installer"
import { readVersionIntent as defaultReadVersionIntent, writeVersionIntent as defaultWriteVersionIntent } from "../versioning/version-intent"
import { defaultMacUpdates, ensureDefaultUpdaterAgent } from "../versioning/self-update-defaults"
import { canInstallOuroV2, installOuroV2 } from "../versioning/install-ouro-v2"
import { acquireSelfUpdateLock } from "../versioning/self-update-lock"
import { formatUpdateStatusLine, readUpdateState } from "../versioning/update-state"
import { readHostSelfUpdateConfig, writeHostSelfUpdateConfig } from "../versioning/host-self-update"
import { pruneDaemonLogs as defaultPruneDaemonLogs } from "./logs-prune"
import { readHealth, getDefaultHealthPath } from "./daemon-health"
import { discoverLogFiles, formatLogLine, readLastLines, tailLogs as defaultTailLogs } from "./log-tailer"
import { unsupportedHomeFilesystem } from "./home-filesystem"
import { DAEMON_PLIST_LABEL, bootoutLaunchAgentByLabel, hostDaemonJobView, keepsV1Running, writeLaunchAgentPlist } from "./launchd"
import { readLocalPresenceSettings } from "./presence"
import { handOffDaemonRuntimeReplacement, parseLaunchctlJobPid, parseProcessParents, runtimeReplacementMarkerPath, type RuntimeReplacementHandoff } from "./runtime-replacement-handoff"
import { generateSysvInitScript, generateSystemdUnit, installLinuxService, startLinuxService, uninstallLinuxService, defaultServicePath, type LinuxServiceDeps, type ServiceSupervision } from "./linux-service"
import { DEFAULT_DAEMON_COMMAND_TIMEOUT_MS, DEFAULT_DAEMON_SOCKET_PATH, DEFAULT_DAEMON_STATUS_TIMEOUT_MS, sendDaemonCommand, checkDaemonSocketAlive } from "./socket-client"
import { listSessionActivity } from "../session-activity"
import {
  runRuntimeAuthFlow as defaultRunRuntimeAuthFlow,
  collectRuntimeAuthCredentials,
  discoverGithubCopilotBaseUrl,
} from "../auth/auth-flow"
import { DEFAULT_PROVIDER_MODELS } from "../provider-models"
import type { OuroCliDeps, DiscoveredCredential, GuideForV2 } from "./cli-types"
import { completeEnvDiscoveredCredentials, describeDiscoveredCredentialSource, discoverInstalledAgentCredentials, guideCanOfferOnV2, scanEnvVarCredentials } from "./provider-discovery"
import {
  cacheProviderCredentialRecords,
  createProviderCredentialRecord,
  splitProviderCredentialFields,
} from "../provider-credentials"
import { defaultIsProcessAlive } from "./startup-tui"
import { portableGitAsset } from "./portable-git"
import { readDaemonTombstone } from "./daemon-tombstone"
import { isV2Bundle, listChoosableAgents, ouroHere, V2_PROVIDERS } from "./v2-daemon"

// ── Default implementations ──

function spawnDetachedDaemonProcess(
  socketPath: string,
  environment: NodeJS.ProcessEnv = process.env,
): { pid: number | null } {
  const entry = path.join(getRepoRoot(), "dist", "heart", "daemon", "daemon-entry.js")
  // Redirect stdio to /dev/null via file descriptors — using 'ignore' causes EPIPE
  // when the daemon's logging system writes to stderr after the parent exits.
  const outFd = fs.openSync(os.devNull, "w")
  const errFd = fs.openSync(os.devNull, "w")
  const child = spawn(process.execPath, [entry, "--socket", socketPath], {
    detached: true,
    stdio: ["ignore", outFd, errFd],
    // A daemon outlives the shell it was started from, and that shell's turn.
    env: { ...environment, OURO_TURN: undefined },
  })
  child.unref()
  // Don't close fds — the child process needs them. They'll be cleaned up when the parent exits.
  return { pid: child.pid ?? null }
}

/** The daemon we stop, or that the one we start stops, must leave the command that runs us alone. */
async function markReplacing(): Promise<void> {
  const { markReplacingOuro } = await import("../../repertoire/running-commands")
  markReplacingOuro()
}

export async function defaultStartDaemonProcess(socketPath: string): Promise<{ pid: number | null }> {
  await markReplacing()
  const launchdStarted = await startDaemonProcessViaLaunchd(socketPath)
  if (launchdStarted) return launchdStarted
  // An installed `ouro service` supervises the daemon; start it there so a crash is restarted.
  /* v8 ignore next -- exercised against real init systems; startLinuxService is unit-tested @preserve */
  if (process.platform === "linux" && startLinuxService(linuxServiceDeps(), getOuroCliHome(), socketPath)) return { pid: null }
  return spawnDetachedDaemonProcess(socketPath)
}

/* v8 ignore start -- real filesystem and process adapters for linux-service.ts, which is unit-tested @preserve */
function linuxServiceDeps(): LinuxServiceDeps {
  return {
    writeFile: (filePath, content, mode) => fs.writeFileSync(filePath, content, { encoding: "utf-8", mode }),
    readFile: (filePath) => fs.readFileSync(filePath, "utf-8"),
    removeFile: (filePath) => fs.rmSync(filePath, { force: true }),
    existsFile: (filePath) => fs.existsSync(filePath),
    mkdirp: (dir) => fs.mkdirSync(dir, { recursive: true }),
    run: (file, args) => { execFileSync(file, args, { stdio: "ignore" }) },
    isRoot: process.getuid?.() === 0,
  }
}

/* v8 ignore start -- host default: downloads and installs into the real ~/.local/bin @preserve */
async function installOuroV2Here(): Promise<void> {
  const { releaseSourceDeps } = await import("../versioning/self-update-defaults")
  await installOuroV2({
    platform: process.platform,
    arch: process.arch,
    homeDir: os.homedir(),
    download: releaseSourceDeps.download!,
    run: (program, args, timeoutMs) => new Promise((resolve, reject) => {
      const child = spawn(program, args, { stdio: ["ignore", "inherit", "inherit"], timeout: timeoutMs })
      child.once("error", reject)
      child.once("exit", (code, signal) => code === 0 ? resolve() : reject(new Error(`${path.basename(program)} ${args[0]} ${signal ? `was stopped (${signal})` : `failed with exit code ${code}`}`)))
    }),
  })
}
/* v8 ignore stop */

/* v8 ignore start -- host default: downloads and installs into the real ~/.ouro-cli @preserve */
async function defaultInstallPortableGit(options: { force?: boolean }): ReturnType<NonNullable<OuroCliDeps["installPortableGit"]>> {
  const { installPortableGit, createDefaultPortableGitInstallDeps } = await import("./portable-git-install")
  return installPortableGit(createDefaultPortableGitInstallDeps(), options)
}
/* v8 ignore stop */

function defaultLinuxService(socketPath: string): NonNullable<OuroCliDeps["linuxService"]> {
  // Resolve the home lazily: building the CLI deps must not consult the home directory.
  const options = (homeDir: string, supervision?: ServiceSupervision) => ({
    nodePath: process.execPath,
    entryPath: resolveDaemonBootEntryPath(homeDir),
    socketPath,
    homeDir,
    ouroCliHome: getOuroCliHome(homeDir),
    envPath: process.env.PATH,
    ...(supervision ? { supervision } : {}),
  })
  return {
    install: (request) => {
      const homeDir = os.homedir()
      const deps = linuxServiceDeps()
      if (request.print) {
        const servicePath = request.path ?? defaultServicePath(request.init, homeDir, deps.isRoot)
        const content = request.init === "sysv" ? generateSysvInitScript(options(homeDir, request.supervision)) : generateSystemdUnit(options(homeDir, request.supervision), !deps.isRoot)
        return { path: servicePath, content, written: false }
      }
      const installed = installLinuxService(deps, options(homeDir, request.supervision), request)
      return { path: installed.record.path, content: installed.content, written: true }
    },
    uninstall: async () => {
      await markReplacing()
      return uninstallLinuxService(linuxServiceDeps(), getOuroCliHome(os.homedir()))
    },
  }
}
/* v8 ignore stop */

export async function defaultStartDaemonForFrontend(
  socketPath: string,
  agent: string,
): Promise<{ pid: number | null }> {
  if (!/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(agent)) {
    throw new Error("frontend daemon startup requires a safe agent name")
  }
  await markReplacing()
  if (process.platform === "darwin") {
    bootoutDaemonLaunchAgentLabel(currentUserUid())
  }
  return spawnDetachedDaemonProcess(socketPath, {
    ...process.env,
    OURO_DAEMON_REQUIRED_AGENT: agent,
  })
}

function defaultWriteStdout(text: string): void {
  process.stdout.write(text.endsWith("\n") ? text : `${text}\n`)
}

export function stdoutPipeWriter(stdout: NodeJS.WritableStream & { isTTY?: boolean }): OuroCliDeps["writePipe"] {
  // Node makes stdout a two-way stream for a pipe and a write-only one for a file.
  if (stdout.isTTY || !(stdout instanceof Duplex)) return undefined
  return text => new Promise((resolve, reject) => {
    stdout.once("error", reject)
    stdout.write(text, error => {
      // A failed write also emits 'error' after this callback.
      if (error) return reject(error)
      stdout.off("error", reject)
      resolve()
    })
  })
}

/* v8 ignore start -- thin terminal adapter around process stdout @preserve */
function defaultWriteRaw(text: string): void {
  process.stdout.write(text)
}
/* v8 ignore stop */

function resolveDaemonBootEntryPath(homeDir: string): string {
  const repoRoot = getRepoRoot()
  const versionManagerRootMarker = `${path.sep}.ouro-cli${path.sep}versions${path.sep}`

  if (detectRuntimeMode(repoRoot) === "production" && repoRoot.includes(versionManagerRootMarker)) {
    return path.join(getOuroCliHome(homeDir), "CurrentVersion", "node_modules", "@ouro.bot", "cli", "dist", "heart", "daemon", "daemon-entry.js")
  }

  return path.join(repoRoot, "dist", "heart", "daemon", "daemon-entry.js")
}

/**
 * Read the runtimeVersion from the first .ouro bundle's bundle-meta.json.
 * Returns undefined if none found or unreadable.
 */
export function readFirstBundleMetaVersion(bundlesRoot: string): string | undefined {
  try {
    if (!fs.existsSync(bundlesRoot)) return undefined
    const entries = fs.readdirSync(bundlesRoot, { withFileTypes: true })
    for (const entry of entries) {
      /* v8 ignore next -- skip non-.ouro dirs: tested via version-detect tests @preserve */
      if (!entry.isDirectory() || !entry.name.endsWith(".ouro")) continue
      const agentJsonPath = path.join(bundlesRoot, entry.name, "agent.json")
      if (entry.name === "default.ouro" && !fs.existsSync(agentJsonPath)) continue
      // An ouro-v2 bundle's runtimeVersion is ouro-v2's, not this CLI's.
      if (isV2Bundle(path.join(bundlesRoot, entry.name))) continue
      const metaPath = path.join(bundlesRoot, entry.name, "bundle-meta.json")
      if (!fs.existsSync(metaPath)) continue
      const raw = fs.readFileSync(metaPath, "utf-8")
      const meta = JSON.parse(raw) as { runtimeVersion?: string }
      if (meta.runtimeVersion) return meta.runtimeVersion
    }
  } catch {
    // Best effort — return undefined on any error
  }
  return undefined
}

function defaultCleanupStaleSocket(socketPath: string): void {
  if (fs.existsSync(socketPath)) {
    fs.unlinkSync(socketPath)
  }
}

function defaultReadHealthUpdatedAt(healthPath: string): number | null {
  try {
    return fs.statSync(healthPath).mtimeMs
  } catch {
    return null
  }
}

function defaultReadRecentDaemonLogLines(lines = 10): string[] {
  const files = discoverLogFiles({})
  const recentLines: string[] = []
  for (const file of files) {
    recentLines.push(...readLastLines(file, lines, fs.readFileSync))
  }
  return recentLines.slice(-lines).map((line) => formatLogLine(line))
}

/** The last release lookup the update check made, so an install tries the same sources. */
let lastReleaseLookup: import("../versioning/release-sources").ReleaseLookup | null = null

function defaultSleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

function defaultSpawnBackgroundCli(argv: string[]): Promise<{ pid: number | null }> {
  const child = spawn(process.execPath, argv, {
    detached: true,
    stdio: "ignore",
  })
  child.unref()
  return Promise.resolve({ pid: child.pid ?? null })
}

function defaultFallbackPendingMessage(command: Extract<import("./daemon").DaemonCommand, { kind: "message.send" }>): string {
  const inboxDir = path.join(getAgentBundlesRoot(), `${command.to}.ouro`, "inbox")
  const pendingPath = path.join(inboxDir, "pending.jsonl")
  const queuedAt = new Date().toISOString()
  const payload = {
    from: command.from,
    to: command.to,
    content: command.content,
    priority: command.priority ?? "normal",
    sessionId: command.sessionId,
    taskRef: command.taskRef,
    queuedAt,
  }
  fs.mkdirSync(inboxDir, { recursive: true })
  fs.appendFileSync(pendingPath, `${JSON.stringify(payload)}\n`, "utf-8")
  emitNervesEvent({
    level: "warn",
    component: "daemon",
    event: "daemon.message_fallback_queued",
    message: "queued message to pending fallback file",
    meta: {
      to: command.to,
      path: pendingPath,
      sessionId: command.sessionId ?? null,
      taskRef: command.taskRef ?? null,
    },
  })
  return pendingPath
}

function currentUserUid(): number {
  return process.getuid?.() ?? 0
}

function launchAgentDomain(userUid = currentUserUid()): string {
  return `gui/${userUid}`
}

function writeDaemonBootPlist(socketPath: string): string {
  const homeDir = os.homedir()
  const writeDeps = {
    writeFile: (filePath: string, content: string) => fs.writeFileSync(filePath, content, "utf-8"),
    mkdirp: (dir: string) => fs.mkdirSync(dir, { recursive: true }),
    homeDir,
    job: hostDaemonJobView(homeDir, currentUserUid()),
  }

  const entryPath = resolveDaemonBootEntryPath(homeDir)

  /* v8 ignore next -- covered via mock in daemon-cli-defaults.test.ts; v8 on CI attributes the real fs.existsSync branch to the non-mock load @preserve */
  if (!fs.existsSync(entryPath)) {
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.entry_path_missing",
      message: "entryPath does not exist on disk — plist may point to a stale location. Run 'ouro daemon install' from the correct location.",
      meta: { entryPath },
    })
  }

  return writeLaunchAgentPlist(writeDeps, {
    nodePath: process.execPath,
    entryPath,
    socketPath,
    logDir: path.join(getOuroCliHome(homeDir), "daemon", "logs"),
    envPath: process.env.PATH,
    ...niceOption(homeDir),
  })
}

/** `nice` from this machine's `~/.ouro-cli/presence.json`, when set. */
export function niceOption(homeDir: string): { nice?: number } {
  const nice = readLocalPresenceSettings(homeDir, {}).nice
  return nice === undefined ? {} : { nice }
}

interface LaunchAgentLoadedDeps {
  exec: (cmd: string) => void
  userUid?: number
}

export function isDaemonLaunchAgentLoaded(deps?: LaunchAgentLoadedDeps): boolean {
  const userUid = deps?.userUid ?? currentUserUid()
  const exec = deps?.exec ?? ((cmd: string) => { execSync(cmd, { stdio: "ignore" }) })
  try {
    exec(`launchctl print ${launchAgentDomain(userUid)}/${DAEMON_PLIST_LABEL}`)
    return true
  } catch {
    return false
  }
}

function readDaemonLaunchAgentPid(): number | null {
  try {
    const output = execSync(`launchctl print ${launchAgentDomain()}/${DAEMON_PLIST_LABEL}`, { encoding: "utf-8" })
    const match = output.match(/^\s*pid = (\d+)/m)
    return match ? Number(match[1]) : null
  } catch {
    return null
  }
}

function launchdExec(cmd: string): void {
  execSync(cmd, { stdio: "ignore" })
}

function bootstrapDaemonLaunchAgent(domain: string, plistPath: string): void {
  launchdExec(`launchctl bootstrap ${domain} "${plistPath}"`)
}

function kickstartDaemonLaunchAgent(domain: string): void {
  launchdExec(`launchctl kickstart -k ${domain}/${DAEMON_PLIST_LABEL}`)
}

function bootoutDaemonLaunchAgentLabel(userUid: number): void {
  bootoutLaunchAgentByLabel({
    exec: launchdExec,
    userUid,
    job: hostDaemonJobView(os.homedir(), userUid),
  })
}

interface BootstrappedSocketWaitDeps {
  checkSocketAlive?: (socketPath: string) => Promise<boolean>
  now?: () => number
  sleep?: (ms: number) => Promise<void>
  timeoutMs?: number
  initialSettleMs?: number
  pollIntervalMs?: number
  requiredConsecutiveAliveChecks?: number
}

export async function waitForBootstrappedDaemonSocket(
  socketPath: string,
  deps: BootstrappedSocketWaitDeps = {},
): Promise<void> {
  const checkSocketAlive = deps.checkSocketAlive ?? checkDaemonSocketAlive
  const now = deps.now ?? Date.now
  const sleep = deps.sleep ?? ((ms) => new Promise((resolve) => setTimeout(resolve, ms)))
  const timeoutMs = deps.timeoutMs ?? 30_000
  const initialSettleMs = deps.initialSettleMs ?? 1_000
  const pollIntervalMs = deps.pollIntervalMs ?? 250
  const requiredConsecutiveAliveChecks = deps.requiredConsecutiveAliveChecks ?? 2
  const deadline = now() + timeoutMs
  const firstTrustworthyCheckAt = now() + initialSettleMs
  let consecutiveAliveChecks = 0

  while (now() < deadline) {
    await sleep(pollIntervalMs)
    if (now() < firstTrustworthyCheckAt) continue

    if (await checkSocketAlive(socketPath)) {
      consecutiveAliveChecks += 1
      if (consecutiveAliveChecks >= requiredConsecutiveAliveChecks) return
    } else {
      consecutiveAliveChecks = 0
    }
  }

  emitNervesEvent({
    level: "warn",
    component: "daemon",
    event: "daemon.launchd_bootstrap_socket_wait_timeout",
    message: "launchd bootstrap finished but daemon socket did not settle before timeout",
    meta: { socketPath },
  })
}

async function startDaemonProcessViaLaunchd(socketPath: string): Promise<{ pid: number | null } | null> {
  if (process.platform !== "darwin") {
    return null
  }

  const plistPath = writeDaemonBootPlist(socketPath)
  const userUid = currentUserUid()
  const domain = launchAgentDomain(userUid)

  try {
    emitNervesEvent({
      component: "daemon",
      event: "daemon.launchd_bootstrap_start",
      message: "starting daemon launch agent for current login session",
      meta: { plistPath, label: DAEMON_PLIST_LABEL },
    })
    if (isDaemonLaunchAgentLoaded({ exec: launchdExec, userUid })) {
      try {
        kickstartDaemonLaunchAgent(domain)
      } catch (error) {
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.launchd_kickstart_recovering",
          message: "daemon launch agent kickstart failed; clearing label and bootstrapping from plist",
          meta: { plistPath, label: DAEMON_PLIST_LABEL, error: error instanceof Error ? error.message : String(error) },
        })
        try {
          bootoutDaemonLaunchAgentLabel(userUid)
          bootstrapDaemonLaunchAgent(domain, plistPath)
        } catch (repairError) {
          emitNervesEvent({
            level: "warn",
            component: "daemon",
            event: "daemon.launchd_kickstart_recovery_error",
            message: "daemon launch agent kickstart recovery failed; preserving launchd ownership instead of falling back to detached spawn",
            meta: {
              plistPath,
              label: DAEMON_PLIST_LABEL,
              kickstartError: error instanceof Error ? error.message : String(error),
              recoveryError: repairError instanceof Error ? repairError.message : String(repairError),
            },
          })
          return { pid: readDaemonLaunchAgentPid() }
        }
      }
    } else {
      bootstrapDaemonLaunchAgent(domain, plistPath)
    }
    emitNervesEvent({
      component: "daemon",
      event: "daemon.launchd_bootstrap_end",
      message: "daemon launch agent started for current login session",
      meta: { plistPath, label: DAEMON_PLIST_LABEL },
    })
    fs.rmSync(runtimeReplacementMarkerPath(getOuroCliHome()), { force: true })
    await waitForBootstrappedDaemonSocket(socketPath)
    return { pid: readDaemonLaunchAgentPid() }
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.launchd_bootstrap_error",
      message: "failed to start daemon launch agent for current login session",
      meta: { plistPath, label: DAEMON_PLIST_LABEL, error: error instanceof Error ? error.message : String(error) },
    })
    return null
  }
}

async function defaultEnsureDaemonBootPersistence(socketPath: string): Promise<void> {
  if (process.platform !== "darwin") {
    return
  }

  const plistPath = writeDaemonBootPlist(socketPath)

  const userUid = currentUserUid()
  if (isDaemonLaunchAgentLoaded({ exec: launchdExec, userUid })) {
    emitNervesEvent({
      component: "daemon",
      event: "daemon.launchd_bootstrap_skipped_loaded",
      message: "daemon launch agent already loaded",
      meta: { plistPath, label: DAEMON_PLIST_LABEL },
    })
    return
  }
}

function defaultPrepareDaemonRuntimeReplacement(): void {
  if (process.platform !== "darwin") {
    return
  }

  // If this process dies between the bootout and the bootstrap, the marker
  // lets the unattended updater see that the replacement was stranded.
  const markerPath = runtimeReplacementMarkerPath(getOuroCliHome())
  fs.mkdirSync(path.dirname(markerPath), { recursive: true })
  fs.writeFileSync(markerPath, `${new Date().toISOString()}\n`, "utf-8")
  bootoutDaemonLaunchAgentLabel(process.getuid?.() ?? 0)
  // launchctl bootout may return before the old daemon's SIGTERM cleanup has
  // finished unlinking its Unix socket. Give that cleanup a short chance to
  // settle before the replacement daemon binds the same socket path.
  execSync("/bin/sleep 1", { stdio: "ignore" })
}

/** launchctl exits 113 when the label isn't loaded; anything else it can't answer throws. */
const LAUNCHCTL_NO_SUCH_SERVICE = 113
const JOB_CHECK_TIMEOUT_MS = 5_000

/** The running pid of the daemon's launchd job, or null when the job isn't loaded or has no process. */
export function readDaemonJobPidFailSafe(run: (file: string, args: string[]) => string = (file, args) =>
  execFileSync(file, args, { encoding: "utf-8", timeout: JOB_CHECK_TIMEOUT_MS, stdio: ["ignore", "pipe", "pipe"] })): number | null {
  try {
    return parseLaunchctlJobPid(run("launchctl", ["print", `${launchAgentDomain()}/${DAEMON_PLIST_LABEL}`]))
  } catch (error) {
    if ((error as { status?: unknown }).status === LAUNCHCTL_NO_SUCH_SERVICE) return null
    throw error
  }
}

function defaultHandOffDaemonRuntimeReplacement(): RuntimeReplacementHandoff | null {
  return handOffDaemonRuntimeReplacement({
    platform: process.platform,
    env: process.env,
    pid: process.pid,
    readDaemonJobPid: () => readDaemonJobPidFailSafe(),
    /* v8 ignore next 2 -- host default: reads this machine's process table @preserve */
    readProcessParents: () =>
      parseProcessParents(execFileSync("ps", ["-axo", "pid=,ppid="], { encoding: "utf-8", timeout: JOB_CHECK_TIMEOUT_MS, stdio: ["ignore", "pipe", "pipe"] })),
    execPath: process.execPath,
    entryPath: process.argv[1],
    logPath: path.join(getOuroCliHome(), "daemon", "logs", "runtime-replacement-helper.log"),
    openLog: (logPath) => {
      fs.mkdirSync(path.dirname(logPath), { recursive: true })
      return fs.openSync(logPath, "a")
    },
    spawn: (file, args, options) => spawn(file, args, options),
  })
}

// Callback readline and older Node promise interfaces close on Ctrl+C without settling the question.
function interruptible(rl: import("readline").Interface | import("readline/promises").Interface, answer: Promise<string>): Promise<string> {
  const interrupted = new Promise<never>((_, reject) => {
    rl.once("SIGINT", () => {
      process.stdout.write("\n")
      reject(Object.assign(new Error("Aborted with Ctrl+C"), { code: "ABORT_ERR" }))
    })
  })
  return Promise.race([answer, interrupted])
}

async function defaultPromptInput(question: string): Promise<string> {
  // The unattended updater runs `ouro up` with no one to answer; take the
  // default answer instead of waiting on a stdin that never ends. Piped
  // stdin (scripts, tests) still answers prompts.
  if (process.env.OURO_UNATTENDED === "1") return ""
  const readline = await import("readline/promises")
  const rl = readline.createInterface({
    input: process.stdin,
    output: process.stdout,
  })
  try {
    const response = await interruptible(rl, rl.question(question))
    return response.trim()
  } finally {
    rl.close()
  }
}

async function defaultPromptSecret(question: string): Promise<string> {
  if (process.stdin.isTTY !== true || process.stdout.isTTY !== true) {
    throw new Error("vault unlock secret entry requires an interactive terminal so the secret can be hidden. Re-run this command in a terminal and enter the human-chosen secret when prompted.")
  }
  const readline = await import("readline")
  const rl = readline.createInterface({
    input: process.stdin,
    output: process.stdout,
    terminal: true,
  })
  type MutedReadline = import("readline").Interface & {
    _writeToOutput?: (stringToWrite: string) => void
  }
  const mutableRl = rl as MutedReadline
  const originalWriteToOutput = mutableRl._writeToOutput
  let muted = false
  if (originalWriteToOutput) {
    mutableRl._writeToOutput = (stringToWrite: string) => {
      if (!muted) {
        originalWriteToOutput.call(rl, stringToWrite)
      }
    }
  }
  try {
    const answer = new Promise<string>((resolve) => {
      rl.question(question, (answer) => {
        process.stdout.write("\n")
        resolve(answer)
      })
      muted = true
    })
    return (await interruptible(rl, answer)).trim()
  } finally {
    if (originalWriteToOutput) {
      mutableRl._writeToOutput = originalWriteToOutput
    }
    rl.close()
  }
}

export function defaultListHomeAgents(): string[] {
  return listHomeBundleAgents({ bundlesRoot: getAgentBundlesRoot() })
}

export function defaultListDiscoveredAgents(): string[] {
  return listChoosableAgents({
    bundlesRoot: getAgentBundlesRoot(),
    readdirSync: fs.readdirSync,
    readFileSync: fs.readFileSync,
  })
}

// ── Serpent guide (interactive hatch) ──

/* v8 ignore start -- integration: interactive terminal specialist session @preserve */
export async function defaultRunSerpentGuide(forV2?: GuideForV2): Promise<string | null> {
  const { runCliSession } = await import("../../senses/cli")
  const { setAgentName, setAgentConfigOverride } = await import("../identity")
  const { askForProvider, askUntil } = await import("./hatch-prompts")
  const readlinePromises = await import("readline/promises")
  const crypto = await import("crypto")

  // Phase 1: cold CLI — collect provider/credentials with a simple readline
  const openColdRl = () => readlinePromises.createInterface({ input: process.stdin, output: process.stdout })
  let coldRl = openColdRl()
  const coldPrompt = async (q: string) => {
    const answer = await coldRl.question(q)
    return answer.trim()
  }

  const offered: AgentProvider[] = forV2 ? V2_PROVIDERS : ["anthropic", "azure", "minimax", "openai-codex", "github-copilot"]
  const canUse = (cred: DiscoveredCredential): boolean => !forV2 || guideCanOfferOnV2(cred)
  const say = (text: string): void => { process.stdout.write(`${text}\n`) }
  const collectCredentials = async (provider: AgentProvider): Promise<HatchCredentialsInput | null> => {
    if (forV2 && provider !== "github-copilot") {
      const question = provider === "anthropic" ? "Anthropic API key: "
        : provider === "minimax" ? "MiniMax API key: "
          : "OpenAI API key, from platform.openai.com (a ChatGPT plan doesn't include one): "
      // An open readline would echo what is typed into the hidden prompt.
      coldRl.close()
      const apiKey = await askUntil(defaultPromptSecret, say, question, (typed) => {
        if (!typed) return "no key was typed."
        return typed.startsWith("sk-ant-oat") ? "that is a Claude sign-in token, and this needs an API key from console.anthropic.com." : null
      })
      coldRl = openColdRl()
      return apiKey === null ? null : { apiKey }
    }
    return collectRuntimeAuthCredentials({ agentName: "SerpentGuide", provider, promptInput: coldPrompt }, {})
  }

  let providerRaw: AgentProvider
  let credentials: HatchCredentialsInput = {}
  let providerConfig: Record<string, string> = {}
  let selectedCredentialPayload: HatchCredentialsInput = {}

  const tempDir = path.join(os.tmpdir(), `ouro-hatch-${crypto.randomUUID()}`)

  try {
    const discovered: DiscoveredCredential[] = []
    const existingBundles = listExistingBundles(getAgentBundlesRoot())
    const existingBundleCount = existingBundles.length
    const hatchVerb = existingBundleCount > 0 ? "let's hatch a new agent." : "let's hatch your first agent."

    // Default models per provider (used when entering new credentials)
    const defaultModels = DEFAULT_PROVIDER_MODELS

    const { pingProvider } = await import("../provider-ping")

    const installedAgentCreds = await discoverInstalledAgentCredentials(existingBundles)
    for (const cred of installedAgentCreds.filter(canUse)) {
      discovered.push({
        ...cred,
        // ouro-v2 is handed only the key, so a ChatGPT sign-in saved beside it mustn't be what is tried here.
        ...(forV2 && cred.credentials.apiKey ? { credentials: { apiKey: cred.credentials.apiKey } } : {}),
        providerConfig: { model: defaultModels[cred.provider], ...cred.providerConfig },
      })
    }

    // Scan environment variables for API keys using the shared helper
    const envCreds = await completeEnvDiscoveredCredentials(
      scanEnvVarCredentials(process.env),
      (token) => discoverGithubCopilotBaseUrl(token),
    )
    const envDiscovered: Array<DiscoveredCredential & { envVar: string }> = []
    for (const cred of envCreds.filter(canUse)) {
      // Enrich with default model and first matching env var name (for display)
      const desc = PROVIDER_CREDENTIALS[cred.provider]
      const firstEnvVar = Object.entries(desc.envVars).find(([envVar]) => process.env[envVar])?.[0] ?? ""
      const provCfg: Record<string, string> = { model: defaultModels[cred.provider], ...cred.providerConfig }
      if (cred.provider === "azure" && (cred.credentials as Record<string, string>).deployment) provCfg.deployment = (cred.credentials as Record<string, string>).deployment
      const enriched = { ...cred, providerConfig: provCfg }
      envDiscovered.push({ ...enriched, envVar: firstEnvVar })
      discovered.push(enriched)
    }

    let welcomed = false
    while (true) {
      if (!welcomed) {
        process.stdout.write(`\n\ud83d\udc0d welcome to ouroboros! ${hatchVerb}\n`)
        welcomed = true
      }

      if (discovered.length > 0) {
        process.stdout.write("i found existing API credentials:\n\n")
        const credentialOptions = discovered
        for (let i = 0; i < credentialOptions.length; i++) {
          const model = credentialOptions[i].providerConfig.model || credentialOptions[i].providerConfig.deployment || ""
          const modelLabel = model ? `, ${model}` : ""
          const envMatch = envDiscovered.find((e) => e.provider === credentialOptions[i].provider && credentialOptions[i].agentName === "env")
          const sourceLabel = describeDiscoveredCredentialSource(credentialOptions[i], envMatch?.envVar)
          process.stdout.write(`  ${i + 1}. ${credentialOptions[i].provider}${modelLabel} (${sourceLabel})\n`)
        }
        process.stdout.write("\n")
        const choice = await coldPrompt("use one of these? enter number, or 'new' for a different key, or 'q' to cancel: ")
        if (["q", "quit", "cancel"].includes(choice.toLowerCase())) {
          coldRl.close()
          return null
        }

        const idx = parseInt(choice, 10) - 1
        if (idx >= 0 && idx < credentialOptions.length) {
          providerRaw = credentialOptions[idx].provider
          credentials = credentialOptions[idx].credentials
          providerConfig = credentialOptions[idx].providerConfig
        } else {
          const pRaw = await askForProvider(coldPrompt, say, offered)
          if (!pRaw) {
            coldRl.close()
            return null
          }
          providerRaw = pRaw
          providerConfig = { model: defaultModels[providerRaw] }
          const typed = await collectCredentials(providerRaw)
          if (!typed) {
            coldRl.close()
            return null
          }
          credentials = typed
        }
      } else {
        process.stdout.write("i need an API key to power our conversation.\n\n")
        const pRaw = await askForProvider(coldPrompt, say, offered)
        if (!pRaw) {
          coldRl.close()
          return null
        }
        providerRaw = pRaw
        providerConfig = { model: defaultModels[providerRaw] }
        const typed = await collectCredentials(providerRaw)
        if (!typed) {
          coldRl.close()
          return null
        }
        credentials = typed
      }

      selectedCredentialPayload = { ...providerConfig, ...credentials } as HatchCredentialsInput
      const pingResult = await pingProvider(
        providerRaw,
        selectedCredentialPayload as Parameters<typeof pingProvider>[1],
      )
      if (pingResult.ok) {
        break
      }

      process.stdout.write(`credentials didn't work (${pingResult.message}). `)
      if (discovered.length > 0) {
        process.stdout.write("choose another saved credential or enter 'new'.\n\n")
      } else {
        process.stdout.write("let's try again.\n\n")
      }
    }

    coldRl.close()
    process.stdout.write("\n")

    const split = splitProviderCredentialFields(providerRaw, selectedCredentialPayload as Record<string, unknown>)
    cacheProviderCredentialRecords("SerpentGuide", [
      createProviderCredentialRecord({
        provider: providerRaw,
        credentials: split.credentials,
        config: split.config,
        provenance: { source: "manual" },
      }),
    ])

    // Phase 2: configure runtime for serpent guide
    const bundleSourceDir = path.resolve(__dirname, "..", "..", "..", "SerpentGuide.ouro")
    const bundlesRoot = getAgentBundlesRoot()

    // Suppress non-critical log noise during hatch.
    const { setRuntimeLogger } = await import("../../nerves/runtime")
    const { createLogger } = await import("../../nerves")
    setRuntimeLogger(createLogger({ level: "error" }))

    // Configure runtime: set agent identity + config override so runAgent
    // doesn't try to read from ~/AgentBundles/SerpentGuide.ouro/. (As of
    // Layer 3, SerpentGuide identities live in-repo only — the
    // `~/AgentBundles/SerpentGuide.ouro/psyche/identities` override path
    // was removed. The override path is no longer read or honored.)
    setAgentName("SerpentGuide")
    // Build specialist system prompt
    const soulText = loadSoulText(bundleSourceDir)
    const identitiesDir = path.join(bundleSourceDir, "psyche", "identities")
    const identity = pickRandomIdentity(identitiesDir)

    // Load identity-specific spinner phrases (falls back to DEFAULT_AGENT_PHRASES)
    const { loadIdentityPhrases } = await import("../hatch/specialist-orchestrator")
    const phrases = loadIdentityPhrases(bundleSourceDir, identity.fileName)

    const resolvedModel = providerConfig.model || providerConfig.deployment || ""
    setAgentConfigOverride({
      version: 2,
      enabled: true,
      provider: providerRaw,
      humanFacing: { provider: providerRaw, model: resolvedModel },
      agentFacing: { provider: providerRaw, model: resolvedModel },
      phrases,
    })
    const systemPrompt = buildSpecialistSystemPrompt(soulText, identity.content, existingBundles, {
      tempDir,
      provider: providerRaw,
      model: providerConfig.model ?? "",
    })

    // Build specialist tools (loaded here: they import the agent tool registry)
    const { getSpecialistTools, createSpecialistExecTool, parseAdoptionResult } = await import("../hatch/specialist-tools")
    const specialistTools = getSpecialistTools()
    let lastAdoptionError: string | null = null
    const specialistExecTool = createSpecialistExecTool({
      tempDir,
      credentials: selectedCredentialPayload,
      provider: providerRaw,
      bundlesRoot,
      ...(forV2 ? { engine: "v2" as const } : {}),
      animationWriter: (text: string) => process.stdout.write(text),
      promptSecret: async (question: string) => {
        const { withTerminalHandedOff } = await import("../../senses/terminal-handoff")
        return withTerminalHandedOff(() => defaultPromptSecret(question))
      },
    })

    // Run the serpent guide session via runCliSession
    const result = await runCliSession({
      agentName: "SerpentGuide",
      tools: specialistTools,
      execTool: specialistExecTool,
      exitOnToolCall: "complete_adoption",
      // A failed adoption goes back to the guide, which explains it and can retry.
      exitOnToolResult: (toolResult) => {
        const outcome = parseAdoptionResult(toolResult)
        lastAdoptionError = outcome.ok ? null : outcome.error
        return outcome.ok
      },
      autoFirstTurn: true,
      banner: false,
      disableCommands: true,
      skipSystemPromptRefresh: true,
      messages: [
        { role: "system", content: systemPrompt },
        { role: "user", content: "hi" },
      ],
    })

    if (result.exitReason === "tool_exit" && result.toolResult) {
      const outcome = parseAdoptionResult(result.toolResult)
      if (outcome.ok) {
        await forV2?.keep(outcome.agentName, providerRaw, selectedCredentialPayload)
        return outcome.agentName
      }
      lastAdoptionError = outcome.error
    }

    if (lastAdoptionError) {
      process.stdout.write(`\nhatch didn't finish: ${lastAdoptionError}\nfix that, then run \`${ouroHere()} hatch\` again.\n`)
    }
    return null
  } catch (err) {
    process.stderr.write(`\nouro hatch error: ${err instanceof Error ? err.stack ?? err.message : String(err)}\n`)
    coldRl.close()
    return null
  } finally {
    // Clear specialist config/identity so the hatched agent gets its own
    setAgentConfigOverride(null)
    const { resetProviderRuntime } = await import("../core")
    resetProviderRuntime()
    const { resetConfigCache } = await import("../config")
    resetConfigCache()
    // Restore default logging
    const { setRuntimeLogger: restoreLogger } = await import("../../nerves/runtime")
    restoreLogger(null)

    // Clean up temp dir if it still exists
    try {
      if (fs.existsSync(tempDir)) {
        fs.rmSync(tempDir, { recursive: true, force: true })
      }
    } catch {
      // Best effort cleanup
    }
  }
}
/* v8 ignore stop */

// ── Factory ──

export function createDefaultOuroCliDeps(socketPath = DEFAULT_DAEMON_SOCKET_PATH): OuroCliDeps {
  return {
    socketPath,
    bundlesRoot: getAgentBundlesRoot(),
    runShepherdOperation: async command => {
      const { runShepherdOperation } = await import("../../senses/shepherd/operations")
      const { createDefaultShepherdOperationDeps } = await import("../../senses/shepherd/operations-defaults")
      return runShepherdOperation(command, createDefaultShepherdOperationDeps(async agent =>
        sendDaemonCommand(socketPath, { kind: "daemon.shepherd_quiesce", agent }, { timeoutMs: DEFAULT_DAEMON_COMMAND_TIMEOUT_MS })))
    },
    sendCommand: (commandSocketPath, command) => sendDaemonCommand(commandSocketPath, command, {
      timeoutMs: command.kind === "daemon.status"
        ? DEFAULT_DAEMON_STATUS_TIMEOUT_MS
        : DEFAULT_DAEMON_COMMAND_TIMEOUT_MS,
    }),
    startDaemonProcess: defaultStartDaemonProcess,
    startDaemonForFrontend: defaultStartDaemonForFrontend,
    writeStdout: defaultWriteStdout,
    writeStderr: (line) => { process.stderr.write(`${line}\n`) },
    setExitCode: (code: number) => {
      const current = typeof process.exitCode === "number" ? process.exitCode : 0
      process.exitCode = Math.max(current, code)
    },
    writeRaw: defaultWriteRaw,
    writePipe: stdoutPipeWriter(process.stdout),
    isTTY: process.stdout.isTTY === true,
    checkSocketAlive: checkDaemonSocketAlive,
    cleanupStaleSocket: defaultCleanupStaleSocket,
    checkHomeFilesystem: () => unsupportedHomeFilesystem(getOuroCliHome()),
    fallbackPendingMessage: defaultFallbackPendingMessage,
    tailLogs: (options) => defaultTailLogs(options),
    healthFilePath: getDefaultHealthPath(),
    readHealthState: readHealth,
    readHealthUpdatedAt: defaultReadHealthUpdatedAt,
    readRecentDaemonLogLines: defaultReadRecentDaemonLogLines,
    readDaemonStartupTombstone: readDaemonTombstone,
    sleep: defaultSleep,
    spawnBackgroundCli: defaultSpawnBackgroundCli,
    now: () => Date.now(),
    updateCheckTimeoutMs: CLI_UPDATE_CHECK_TIMEOUT_MS,
    startupPollIntervalMs: 250,
    startupStabilityWindowMs: 1_500,
    startupTimeoutMs: 60_000,
    startupRetryLimit: 1,
    isProcessAlive: defaultIsProcessAlive,
    listDiscoveredAgents: defaultListDiscoveredAgents,
    listHomeAgents: defaultListHomeAgents,
    runHatchFlow: defaultRunHatchFlow,
    promptInput: defaultPromptInput,
    canAskPerson: () => process.stdin.isTTY === true && process.stdout.isTTY === true && process.env.OURO_UNATTENDED !== "1",
    promptSecret: defaultPromptSecret,
    runSerpentGuide: defaultRunSerpentGuide,
    runAuthFlow: defaultRunRuntimeAuthFlow,
    registerOuroBundleType: defaultRegisterOuroBundleUti,
    installOuroCommand: defaultInstallOuroCommand,
    /* v8 ignore start -- self-healing: ensures active symlink matches running runtime version @preserve */
    ensureCurrentVersionInstalled: async () => {
      const linkedVersion = getCurrentVersion({})
      const version = getPackageVersion()
      if (linkedVersion === version) return
      ensureLayout({})
      const cliHome = getOuroCliHome()
      const versionEntry = path.join(cliHome, "versions", version, "node_modules", "@ouro.bot", "cli", "dist", "heart", "daemon", "ouro-entry.js")
      if (!fs.existsSync(versionEntry)) {
        // One installer at a time: while a self-update pass or `ouro up` holds the lock, it does the installing.
        const release = acquireSelfUpdateLock(cliHome)
        if (!release) return
        const { installRelease } = await import("../versioning/release-sources")
        const { releaseSourceDeps } = await import("../versioning/self-update-defaults")
        try {
          await installRelease(version, { latestVersion: null, answers: [] }, cliHome, releaseSourceDeps)
        } finally {
          release()
        }
      }
      activateVersion(version, {})
      // Self-prune: every successful version activation cleans up old
      // versions outside the retention window. Without this, every CLI
      // version ever installed accumulates indefinitely under
      // ~/.ouro-cli/versions/ — the user observed installs going back to
      // alpha.85 from March 20 (~100MB of dead node_modules trees).
      // pruneOldVersions keeps the 5 most recent + the active + the
      // previous version, so rollback stays one command away.
      pruneOldVersions(undefined, {})
    },
    /* v8 ignore stop */
    /* v8 ignore start -- CLI version management defaults: integration code @preserve */
    // Ask npmjs, the configured npm registry and the signed GitHub release, so a
    // blocked or lagging registry cannot hide a published release.
    checkForCliUpdate: async () => {
      const { checkForUpdate } = await import("../versioning/update-checker")
      const { lookupLatestRelease, lookupAsRegistryJson } = await import("../versioning/release-sources")
      const { releaseSourceDeps } = await import("../versioning/self-update-defaults")
      const checked = await checkForUpdate(getPackageVersion(), {
        fetchRegistryJson: async () => {
          lastReleaseLookup = await lookupLatestRelease({ ...releaseSourceDeps, lookupTimeoutMs: CLI_UPDATE_CHECK_TIMEOUT_MS - 500 })
          return lookupAsRegistryJson(lastReleaseLookup)
        },
        distTag: CLI_UPDATE_DIST_TAG,
      })
      const unanswered = (lastReleaseLookup?.answers ?? []).filter((answer) => !answer.version).map((answer) => answer.source)
      return unanswered.length > 0 ? { ...checked, unanswered } : checked
    },
    acquireSelfUpdateLock: () => acquireSelfUpdateLock(getOuroCliHome()),
    readVersionIntent: () => defaultReadVersionIntent(),
    writeVersionIntent: (intent) => defaultWriteVersionIntent(intent),
    installCliVersion: async (version: string) => {
      const { lookupLatestRelease, installRelease } = await import("../versioning/release-sources")
      const { releaseSourceDeps } = await import("../versioning/self-update-defaults")
      const lookup = lastReleaseLookup ?? await lookupLatestRelease(releaseSourceDeps)
      await installRelease(version, lookup, getOuroCliHome(), releaseSourceDeps)
    },
    validateCliVersionForActivation: (version: string) => validateInstalledVersionForActivation(version, {}),
    activateCliVersion: (version: string) => {
      activateVersion(version, {})
      // Same self-prune as ensureCurrentVersionInstalled — fires from the
      // checkForCliUpdate path 1 (in-process update detected → activate
      // → re-exec). Without this, the path 1 code path never triggers
      // a prune.
      pruneOldVersions(undefined, {})
    },
    getCurrentCliVersion: () => getCurrentVersion({}),
    getPreviousCliVersion: () => getPreviousVersion({}),
    listCliVersions: () => listInstalledVersions({}),
    hostSelfUpdate: {
      read: () => readHostSelfUpdateConfig(getOuroCliHome()),
      write: (config) => writeHostSelfUpdateConfig(getOuroCliHome(), config),
    },
    runSelfUpdate: async (installedVersion) => {
      const { runSelfUpdate } = await import("../versioning/self-update")
      const { createDefaultSelfUpdateDeps } = await import("../versioning/self-update-defaults")
      return runSelfUpdate(createDefaultSelfUpdateDeps({ socketPath }), installedVersion)
    },
    ...(canInstallOuroV2() ? { installOuroV2: installOuroV2Here } : {}),
    /* v8 ignore start -- host adapter around launchctl @preserve */
    ...(process.platform === "darwin" ? {
      v1JobLoaded: () => keepsV1Running(hostDaemonJobView(os.homedir(), currentUserUid()), socketPath),
      unloadV1Job: () => {
        if (keepsV1Running(hostDaemonJobView(os.homedir(), currentUserUid()), socketPath)) bootoutDaemonLaunchAgentLabel(currentUserUid())
      },
    } : {}),
    /* v8 ignore stop */
    ensureUpdaterAgent: () => ensureDefaultUpdaterAgent(),
    readMacUpdates: () => defaultMacUpdates(),
    readUpdateStatusLine: () => formatUpdateStatusLine(readUpdateState(), {
      now: Date.now(),
      macUpdates: defaultMacUpdates(),
      pinCleared: defaultReadVersionIntent()?.mode !== "pinned",
    }),
    reExecFromNewVersion: (reArgs: string[]) => {
      const entry = path.join(getOuroCliHome(), "CurrentVersion", "node_modules", "@ouro.bot", "cli", "dist", "heart", "daemon", "ouro-entry.js")
      require("child_process").execFileSync("node", [entry, ...reArgs], { stdio: "inherit" })
      process.exit(0)
    },
    /* v8 ignore stop */
    syncGlobalOuroBotWrapper: defaultSyncGlobalOuroBotWrapper,
    pruneDaemonLogs: defaultPruneDaemonLogs,
    linuxService: defaultLinuxService(socketPath),
    ...(portableGitAsset(process.platform, process.arch) ? { installPortableGit: defaultInstallPortableGit } : {}),
    /* v8 ignore next -- host default: reads this machine's PATH and ~/.ouro-cli @preserve */
    describeGit: async () => (await import("./portable-git-install")).describeGitAvailability(),
    ensureSkillManagement: defaultEnsureSkillManagement,
    prepareDaemonRuntimeReplacement: defaultPrepareDaemonRuntimeReplacement,
    handOffDaemonRuntimeReplacement: defaultHandOffDaemonRuntimeReplacement,
    ensureDaemonBootPersistence: defaultEnsureDaemonBootPersistence,
    /* v8 ignore start -- dev-mode defaults: tests inject mocks for mode detection and binary resolution @preserve */
    detectMode: () => detectRuntimeMode(getRepoRoot()),
    getInstalledBinaryPath: () => {
      const cliHome = getOuroCliHome()
      const binaryPath = path.join(cliHome, "bin", "ouro")
      return fs.existsSync(binaryPath) ? binaryPath : null
    },
    execInstalledBinary: (binaryPath: string, binArgs: string[]) => {
      const { execFileSync } = require("child_process") as typeof import("child_process")
      execFileSync(binaryPath, binArgs, { stdio: "inherit" })
      process.exit(0)
    },
    /* v8 ignore stop */
    /* v8 ignore next 3 -- integration: launches interactive CLI session @preserve */
    startChat: async (agentName: string) => {
      const { main } = await import("../../senses/cli")
      await main(agentName)
    },
    scanSessions: async (agentName: string) => {
      const agentRoot = getAgentRoot(agentName)
      return listSessionActivity({
        sessionsDir: path.join(agentRoot, "state", "sessions"),
        friendsDir: path.join(agentRoot, "friends"),
        agentName,
      }).map((entry) => ({
        friendId: entry.friendId,
        friendName: entry.friendName,
        channel: entry.channel,
        lastActivity: entry.lastActivityAt,
      }))
    },
  }
}
