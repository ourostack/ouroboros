#!/usr/bin/env node
import { execSync } from "child_process"
import * as fs from "fs"
import * as path from "path"
import { crashJobOfStrayError, startPrivateRuntimeInProcess } from "../private-runtime-host"
import { DaemonProcessManager, type RuntimeCredentialBootstrap } from "./process-manager"
import { readServiceRecord, resolveDaemonWorkerLimits } from "./linux-service"
import { OuroDaemon, type DaemonHealthResult, type DaemonResponse } from "./daemon"
import { emitNervesEvent } from "../../nerves/runtime"
import "../connect-time"
import { registerGlobalLogSink } from "../../nerves/index"
import { FileMessageRouter } from "./message-router"
import { HealthMonitor, readDiskFreeBytes, readDiskUsagePercent } from "./health-monitor"
import { OwnerChannelOutageWatcher, lazyOwnerAlertRoutes } from "./owner-channel-outage"
import { contextLossSentinelRepeatsHealth, CriticalHealthNotices } from "./critical-health-notices"
import {
  DaemonHealthWriter,
  createHealthNervesSink,
  getDefaultHealthPath,
  markLastRunDown,
  startDaemonHealthHeartbeat,
  type DaemonHealthState,
  type DegradedComponent,
} from "./daemon-health"
import { computeDaemonRollup } from "./daemon-rollup"
import { TaskDrivenScheduler } from "./task-scheduler"
import { configureDaemonRuntimeLogger } from "./runtime-logging"
import { DaemonSenseManager } from "./sense-manager"
import { listBundleSyncRows, listHomeBundleAgents, readPrivateRuntimeConfig } from "./agent-discovery"
import { checkAgentHomes } from "./agent-home"
import { getRepoRoot, getAgentBundlesRoot, loadAgentConfig } from "../identity"
import { loadImageProduct, productHabit, schedulerAgentAmong } from "../product/active"
import { appSessionsRecord } from "./app-sessions-record"
import { detectRuntimeMode } from "./runtime-mode"
import { HabitScheduler } from "../habits/habit-scheduler"
import { migrateHabitsFromTaskSystem } from "../habits/habit-migration"
import { AwaitScheduler } from "../awaiting/await-scheduler"
import { archiveAndAlertExpiredAwait } from "../awaiting/await-expiry"
import { createA2AAwaitOwnerDeliverer } from "../awaiting/a2a-await-delivery"
import { recordAwaitDispatch } from "../awaiting/await-runtime-state"
import { createRealOsCronDeps, resolveOuroBinaryPath } from "./os-cron-deps"
import { LaunchdCronManager, hostOsCronManager } from "./os-cron"
import { readContainerRuntimePolicy } from "./container-runtime"
import { SupercronicSupervisor } from "./supercronic-supervisor"
import { writeDaemonTombstone } from "./daemon-tombstone"
import { checkAgentConfig, checkAgentConfigWithProviderHealth } from "./agent-config-check"
import { pingProviderInChild } from "../provider-ping-child"
import { flushPulse, type PulsePrivateWakeRequest } from "./pulse"
import { sendDaemonCommand } from "./socket-client"
import { activatePortableGit } from "./portable-git"
import { unsupportedHomeFilesystem } from "./home-filesystem"
import { getOuroCliHome } from "../versioning/ouro-version-manager"
import { buildAwaitPrivateWakeCommand, type AwaitPrivateWakeTriggerSource } from "./await-private-wake"
import { buildHabitPrivateWakeCommand, type HabitPrivateWakeTriggerSource } from "./habit-private-wake"
import { isRsvpHabitName } from "../../rsvp/habit-policy"
import { getPackageVersion } from "../../mind/bundle-manifest"
import { createMcpStatusCanaryProbe } from "./mcp-canary"
import { refreshContextLossSentinel, type ContextLossSentinelReceipt, type ContextLossSentinelTrigger } from "../context-loss-sentinel"
import {
  readProviderCredentialPool,
  type ProviderCredentialRecord,
} from "../provider-credentials"
import { confirmedAbsentRuntimeCredentialItems, readMachineRuntimeCredentialConfig, readRuntimeCredentialConfig, refreshMachineRuntimeCredentialConfig, refreshRuntimeCredentialConfig } from "../runtime-credentials"
import { loadOrCreateMachineIdentity } from "../machine-identity"
import { prepareProviderRuntimeTolerantOfVaultOutage } from "./vault-outage"
import type { ConfigCheckResult } from "./agent-config-check"
import { loadContainerCredentialBootstrap } from "./container-credential-bootstrap"
import {
  createProviderReadinessPreparationFailure,
  failFastExternalEventsStartup,
  failFastBundlePreparationStartup,
  productStartupFor,
  providerReadinessAgents,
  startDaemonAfterContainerCredentialBootstrap,
} from "./daemon-bootstrap-startup"
import type { HabitRunTrigger } from "../../arc/flight-recorder"
import { consumeSchedulerFire, schedulerCrontabPath, verifySchedulerFireCommand } from "./scheduler-attestation"
import { readOrCreateTelegramIdentityKey } from "../../senses/telegram-identity-key"
import { checkBundleSyncHealth } from "../sync-health"
import { abortInFlightSync, queueBundleSyncNotices, syncNow } from "../sync"
import { PresenceTicker } from "./presence-daemon"
import { leavePresence, readLocalPresenceSettings } from "./presence"
import { clearOwnStaleSyncLock } from "../sync-lock"
import { getExternalEventRoot, prepareProductExternalEvents } from "../external-events/router"

function parseSocketPath(argv: string[]): string {
  const socketIndex = argv.indexOf("--socket")
  if (socketIndex >= 0) {
    const value = argv[socketIndex + 1]
    if (value && value.trim().length > 0) return value
  }
  return "/tmp/ouroboros-daemon.sock"
}

const socketPath = parseSocketPath(process.argv)
const serviceRecord = readServiceRecord(
  {
    existsFile: fs.existsSync,
    readFile: (filePath) => fs.readFileSync(filePath, "utf-8"),
  },
  getOuroCliHome(),
)
const workerLimits = resolveDaemonWorkerLimits({
  argv: process.argv,
  execArgv: process.execArgv,
  socketPath,
  serviceRecord,
})
configureDaemonRuntimeLogger("daemon")
// Before anything spawns git: bundle sync and agent workers inherit this PATH.
activatePortableGit()

/* v8 ignore start -- refuses to start on a FAT or exFAT home; the check is unit-tested in home-filesystem.test.ts @preserve */
const homeFilesystemProblem = unsupportedHomeFilesystem(getOuroCliHome())
if (homeFilesystemProblem) {
  const code = "unsupported-home"
  process.stderr.write(`${homeFilesystemProblem}\ncode: ${code}\n`)
  process.exit(1)
}
/* v8 ignore stop */

/* v8 ignore start -- the product module the image names loads first, so a broken one stops the start; the loader is unit-tested in heart/product @preserve */
try {
  loadImageProduct()
} catch (failure) {
  process.stderr.write(`${failure instanceof Error ? failure.message : String(failure)}\ncode: product-invalid\n`)
  process.exit(1)
}
/* v8 ignore stop */

const entryPath = path.resolve(__dirname, "daemon-entry.js")
const mode = detectRuntimeMode(getRepoRoot())
// Each agent runs on exactly one machine: manage only agents homed here
// (see agent-home.ts), resolved against this machine's stable id.
const daemonMachine = loadOrCreateMachineIdentity()
const daemonMachineId = daemonMachine.machineId
const managedAgents = listHomeBundleAgents({ machineId: daemonMachineId })
// The agent whose name the container's one crontab carries: the product's, under whichever name its bundle has, or the first
// one here. A container with no agent yet still needs a file to watch.
const schedulerAgent = schedulerAgentAmong(managedAgents) ?? "ouro"
// Its saved external events follow that name too: a folder left under the other name (by the rename or a rollback) moves over.
// It must: records left under the other name can't be settled, so a failed move or merge stops the start.
try {
  prepareProductExternalEvents(getExternalEventRoot(), managedAgents)
} catch (failure) {
  failFastExternalEventsStartup({ failure, exit: (code) => process.exit(code) })
  throw failure
}
const readinessAgents = providerReadinessAgents(
  managedAgents,
  process.env.OURO_DAEMON_REQUIRED_AGENT,
)
// The product that runs the managed agent prepares its bundle (J2); a packaged bundle with no product to prepare it stops the start.
let productStartup: ReturnType<typeof productStartupFor> = null
try {
  productStartup = productStartupFor({ mode, argv: process.argv, managedAgents, bundlesRoot: getAgentBundlesRoot() })
  productStartup?.preflight()
} catch (failure) {
  failFastBundlePreparationStartup({ failure, exit: (code) => process.exit(code) })
  throw failure
}
emitNervesEvent({
  component: "daemon",
  event: "daemon.entry_start",
  message: "starting daemon entrypoint",
  meta: { socketPath, entryPath, mode },
})

/* v8 ignore next -- dev-mode indicator: false branch (production) tested in daemon-boot-updates.test.ts @preserve */
if (mode === "dev") {
  const repoRoot = getRepoRoot()
  emitNervesEvent({
    component: "daemon",
    event: "daemon.dev_mode_indicator",
    message: `[dev] running from ${repoRoot}`,
    meta: { repoRoot },
  })
}

const managedPrivateRuntimes = managedAgents.map((agent) => ({
  agent,
  config: readPrivateRuntimeConfig(agent),
}))

function currentMachineId(): string {
  return loadOrCreateMachineIdentity().machineId
}

function privateRuntimeCredentialBootstrapFor(agent: string): RuntimeCredentialBootstrap | null {
  const machineId = currentMachineId()
  const runtime = readRuntimeCredentialConfig(agent)
  const machine = readMachineRuntimeCredentialConfig(agent)
  const providerPool = readProviderCredentialPool(agent)
  const providerCredentialRecords = providerPool.ok
    ? Object.values(providerPool.pool.providers).filter((record): record is ProviderCredentialRecord => !!record)
    : []
  const absent = confirmedAbsentRuntimeCredentialItems(agent)
  const bootstrap: RuntimeCredentialBootstrap = {
    agentName: agent,
    runtimeConfig: runtime.ok ? runtime.config : undefined,
    machineRuntimeConfig: machine.ok ? machine.config : undefined,
    machineId,
    providerCredentialRecords: providerCredentialRecords.length > 0 ? providerCredentialRecords : undefined,
    absent: absent.length > 0 ? absent : undefined,
  }
  if (!bootstrap.runtimeConfig && !bootstrap.machineRuntimeConfig && !bootstrap.providerCredentialRecords && !bootstrap.absent) return null
  return bootstrap
}

function sentinelHealthStatus(receipt: Pick<ContextLossSentinelReceipt, "verdict">): DaemonHealthResult["status"] {
  if (receipt.verdict === "ready") return "ok"
  if (receipt.verdict === "watch") return "warn"
  return "critical"
}

async function refreshDaemonSentinel(
  agent: string,
  trigger: Extract<ContextLossSentinelTrigger, "daemon_startup" | "daemon_health">,
  daemonHealthResults: DaemonHealthResult[] = [],
): Promise<DaemonHealthResult> {
  const bundleRoot = path.join(getAgentBundlesRoot(), `${agent}.ouro`)
  try {
    const receipt = await refreshContextLossSentinel(agent, bundleRoot, { trigger, daemonHealthResults })
    return {
      name: `context-loss-sentinel:${agent}`,
      status: sentinelHealthStatus(receipt),
      message: `Sentinel ${receipt.verdict}: ${receipt.summary}`,
      ...(contextLossSentinelRepeatsHealth(receipt) ? { repeatsOthers: true as const } : {}),
    }
  } catch (error) {
    return {
      name: `context-loss-sentinel:${agent}`,
      status: "critical",
      message: `Sentinel refresh failed: ${error instanceof Error ? error.message : String(error)}`,
    }
  }
}

function emitAwaitPrivateWakeDispatchError(options: {
  agent: string
  awaitName: string
  triggerSource: AwaitPrivateWakeTriggerSource
  socketPath: string
  error: unknown
}): void {
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.await_private_wake_dispatch_error",
    message: "failed to dispatch await private-runtime wake",
    meta: {
      agent: options.agent,
      awaitName: options.awaitName,
      triggerSource: options.triggerSource,
      socketPath: options.socketPath,
      error: options.error instanceof Error ? options.error.message : String(options.error),
    },
  })
}

function emitPulsePrivateWakeDispatchError(options: {
  request: PulsePrivateWakeRequest
  socketPath: string
  error: unknown
}): void {
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.pulse_private_wake_dispatch_error",
    message: "failed to dispatch pulse private-runtime wake",
    meta: {
      agent: options.request.agent,
      triggerSource: options.request.triggerSource,
      idempotencyKey: options.request.idempotencyKey,
      originRefs: options.request.originRefs,
      socketPath: options.socketPath,
      error: options.error instanceof Error ? options.error.message : String(options.error),
    },
  })
}

function emitHabitPrivateWakeDispatchError(options: {
  agent: string
  habitName: string
  trigger: HabitRunTrigger
  triggerSource: HabitPrivateWakeTriggerSource
  socketPath: string
  error: unknown
}): void {
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.habit_private_wake_dispatch_error",
    message: "failed to dispatch habit private-runtime wake",
    meta: {
      agent: options.agent,
      habitName: options.habitName,
      trigger: options.trigger,
      triggerSource: options.triggerSource,
      socketPath: options.socketPath,
      error: options.error instanceof Error ? options.error.message : String(options.error),
    },
  })
}

const processManager = new DaemonProcessManager({
  ...workerLimits,
  agents: managedPrivateRuntimes.map(({ agent, config }) => ({
    name: agent,
    entry: "heart/agent-entry.js",
    channel: "private-runtime",
    autoStart: config.autoStart,
    // A daemon told to unload idle workers is on a machine too small to hold a second runtime beside it.
    ...(workerLimits.workerIdleMs !== undefined ? { startInProcess: () => startPrivateRuntimeInProcess(agent) } : {}),
    getRuntimeCredentialBootstrap: () => privateRuntimeCredentialBootstrapFor(agent),
    /* v8 ignore next 4 -- wiring: the refreshes keep the cached config when the vault can't be read; both are unit-tested @preserve */
    refreshRuntimeCredentials: async () => {
      await refreshRuntimeCredentialConfig(agent, { preserveCachedOnFailure: true }).catch(() => undefined)
      await refreshMachineRuntimeCredentialConfig(agent, daemonMachineId, { preserveCachedOnFailure: true }).catch(() => undefined)
    },
  })),
  existsSync: fs.existsSync,
  /* v8 ignore next 4 -- wiring: delegates to checkAgentConfig which has full unit tests @preserve */
  configCheck: async (agent) => {
    const bundlesRoot = getAgentBundlesRoot()
    return checkAgentConfig(agent, bundlesRoot)
  },
  /* v8 ignore start -- pulse flush wiring: integration code; flushPulse itself has full unit tests @preserve */
  onSnapshotChange: () => {
    flushPulse({
      snapshots: processManager.listAgentSnapshots(),
      bundlesRoot: getAgentBundlesRoot(),
      daemonVersion: getPackageVersion(),
      now: new Date(),
      // Default I/O wired into pulse.ts (writePulse, readPulse, etc.).
      // Pulse alerts queue canonical private-runtime wakes so policy decides
      // whether a model-backed notification turn may run.
      firePrivateWake: (request) => {
        sendDaemonCommand(socketPath, {
          kind: "private.wake",
          ...request,
        }).catch((error) => {
          emitPulsePrivateWakeDispatchError({
            request,
            socketPath,
            error,
          })
        })
      },
    })
  },
  /* v8 ignore stop */
})

const taskScheduler = new TaskDrivenScheduler({
  agents: [...managedAgents],
})

const habitSchedulers: HabitScheduler[] = []
const awaitSchedulers: AwaitScheduler[] = []
/* v8 ignore start -- presence wiring: lambdas delegate to the schedulers and sync; PresenceTicker is unit-tested @preserve */
// Schedulers started per agent, so a presence handoff can stop exactly one agent's habits and awaits.
const agentSchedulers = new Map<string, { habit: HabitScheduler[]; await: AwaitScheduler[] }>()
let startAgentSchedulers: ((agent: string) => void) | null = null
const presenceTicker = new PresenceTicker({
  agents: managedAgents,
  bundlesRoot: getAgentBundlesRoot(),
  machineId: daemonMachineId,
  version: getPackageVersion(),
  sync: async (agent, agentRoot) => {
    try {
      const parsed = JSON.parse(fs.readFileSync(path.join(agentRoot, "agent.json"), "utf-8")) as { sync?: { enabled?: unknown; remote?: unknown; branch?: unknown } }
      if (parsed.sync?.enabled !== true) return
      await syncNow(agentRoot, {
        enabled: true,
        remote: typeof parsed.sync.remote === "string" && parsed.sync.remote.trim() ? parsed.sync.remote : "origin",
        ...(typeof parsed.sync.branch === "string" && parsed.sync.branch.trim() ? { branch: parsed.sync.branch } : {}),
      }, agent, 0)
    } catch {
      // A busy lock or an unreachable remote only delays the roster; next minute retries.
    }
  },
  startSchedulers: (agent) => { startAgentSchedulers?.(agent) },
  stopSchedulers: (agent) => {
    const started = agentSchedulers.get(agent)
    if (!started) return
    agentSchedulers.delete(agent)
    for (const scheduler of [...started.habit, ...started.await]) {
      try { scheduler.stopWatching(); scheduler.stop() } catch { /* best-effort */ }
    }
    for (const scheduler of started.habit) habitSchedulers.splice(habitSchedulers.indexOf(scheduler), 1)
    for (const scheduler of started.await) awaitSchedulers.splice(awaitSchedulers.indexOf(scheduler), 1)
  },
  schedulersRunning: (agent) => agentSchedulers.has(agent),
  // This machine's Copilot app sessions, from the app-sessions sense's last snapshot, so peers see them too.
  extraRecord: (agent) => appSessionsRecord(path.join(getAgentBundlesRoot(), `${agent}.ouro`), Date.now()),
  notify: async (agent, text) => {
    await sendDaemonCommand(socketPath, { kind: "message.send", from: "presence", to: agent, content: text })
    await sendDaemonCommand(socketPath, {
      kind: "private.wake",
      agent,
      reason: "presence arrival",
      triggerSource: "presence-arrival",
      budgetClass: "interactive",
      idempotencyKey: `presence-arrival:${agent}:${new Date().toISOString().slice(0, 10)}`,
      originRefs: [{ kind: "presence", id: "arrival" }],
    } as Parameters<typeof sendDaemonCommand>[1])
  },
})
/* v8 ignore stop */
const containerRuntimePolicy = readContainerRuntimePolicy()
const supercronicSupervisor = containerRuntimePolicy?.scheduler === "supercronic"
  ? new SupercronicSupervisor({
      binaryPath: "/usr/local/bin/supercronic",
      crontabPath: schedulerCrontabPath(schedulerAgent),
      onFatal: (error) => {
        emitNervesEvent({ level: "error", component: "daemon", event: "daemon.supercronic_state", message: "Supercronic restart budget exhausted", meta: { error: error.message } })
        process.exit(1)
      },
    })
  : null

function habitCronLabelOwner(agent: string): (label: string) => boolean {
  const agentPrefix = `bot.ouro.${agent}.`
  const awaitPrefix = `${agentPrefix}await.`
  return (label) => label.startsWith(agentPrefix) && !label.startsWith(awaitPrefix)
}

function awaitCronLabelOwner(agent: string): (label: string) => boolean {
  const awaitPrefix = `bot.ouro.${agent}.await.`
  return (label) => label.startsWith(awaitPrefix)
}

function verifyOsCron(command: string): string {
  return execSync(command, { encoding: "utf-8" })
}

const scheduler = {
  listJobs: () => [
    ...taskScheduler.listJobs(),
    ...habitSchedulers.flatMap((habitScheduler) => habitScheduler.listJobs()),
  ],
  listDegradedJobs: () => [
    ...habitSchedulers.flatMap((habitScheduler) =>
      habitScheduler.getDegradedHabits().map((habit) => ({
        id: `habit:${habit.name}`,
        reason: habit.reason,
      })),
    ),
    ...awaitSchedulers.flatMap((awaitScheduler) =>
      awaitScheduler.getDegradedAwaits().map((awaitItem) => ({
        id: `await:${awaitItem.name}`,
        reason: awaitItem.reason,
      })),
    ),
  ],
  triggerJob: (jobId: string) => taskScheduler.triggerJob(jobId),
  triggerHabitJob: async (jobId: string) => {
    for (const habitScheduler of habitSchedulers) {
      const result = await habitScheduler.triggerJob(jobId, "cron")
      if (result.ok) return result
    }
    return { ok: false, message: `unknown habit job: ${jobId}` }
  },
  start: () => taskScheduler.start(),
  stop: () => taskScheduler.stop(),
  reconcile: () => taskScheduler.reconcile(),
  recordTaskRun: (agent: string, taskId: string) => taskScheduler.recordTaskRun(agent, taskId),
}

const router = new FileMessageRouter()

const senseManager = new DaemonSenseManager({
  agents: [...managedAgents],
  ...(workerLimits.workerMaxOldSpaceMb !== undefined ? { workerMaxOldSpaceMb: workerLimits.workerMaxOldSpaceMb } : {}),
})

// Tells the owner over a working channel when the channel they hear the agent on stays down (owner-channel-outage.ts).
const ownerChannelOutageWatcher = new OwnerChannelOutageWatcher({
  agents: () => [...managedAgents],
  listSenseRows: () => senseManager.listSenseRows(),
  statePath: (agent) => path.join(getAgentBundlesRoot(), `${agent}.ouro`, "state", "owner-channel-outage.json"),
  routes: (agent) => lazyOwnerAlertRoutes(agent, path.join(getAgentBundlesRoot(), `${agent}.ouro`)),
  /* v8 ignore next -- wiring: reads the agent's own config @preserve */
  displayName: (agent) => { try { return loadAgentConfig({ agentName: agent, agentRoot: path.join(getAgentBundlesRoot(), `${agent}.ouro`) }).displayName ?? agent } catch { return agent } },
})

// Made once, so each remembers its last answer from round to round.
const mcpCanaryProbes = managedAgents.map((agent) => createMcpStatusCanaryProbe({
  agent,
  socketPath,
  command: process.execPath,
  commandArgs: [
    path.join(__dirname, "ouro-bot-entry.js"),
    "mcp-serve",
    "--agent",
    agent,
    "--socket",
    socketPath,
  ],
  ignoreOverviewHealth: true,
}, () => senseManager.listSenseRows()
  .filter((row) => row.agent === agent)
  .map((row) => `${row.sense}:${row.enabled ? row.status : "disabled"}`)
  .join(",")))

// Agents stopped here because another machine runs them; nothing here should wake them.
const displacedAgents = new Set<string>()
const agentsHere = (): string[] => managedAgents.filter((agent) => !displacedAgents.has(agent))

// Tells the agent when a health result stays critical, and when it clears (critical-health-notices.ts).
const criticalHealthNotices = new CriticalHealthNotices({
  agents: agentsHere,
  machineAgent: () => schedulerAgentAmong(agentsHere()),
  agentRoot: (agent) => path.join(getAgentBundlesRoot(), `${agent}.ouro`),
  wake: (command) => sendDaemonCommand(socketPath, command),
})

const healthMonitor = new HealthMonitor({
  afterChecks: async (results) => {
    await Promise.all([ownerChannelOutageWatcher.check(results), criticalHealthNotices.check(results)])
  },
  processManager,
  scheduler,
  diskUsagePercent: () => readDiskUsagePercent(getAgentBundlesRoot()),
  diskFreeBytes: () => readDiskFreeBytes(getAgentBundlesRoot()),
  sentinelChecker: async (resultsSoFar) => {
    const sentinels = await Promise.all(managedAgents.map((agent) => refreshDaemonSentinel(agent, "daemon_health", resultsSoFar)))
    // Each agent runs on one machine: stop any agent whose lease (on disk or
    // upstream) now names another machine. See agent-home.ts.
    const homes = await checkAgentHomes({
      managedAgents,
      machineId: daemonMachineId,
      hostnameAliases: daemonMachine.hostnameAliases,
      bundlesRoot: getAgentBundlesRoot(),
    })
    for (const agent of homes.displaced) {
      displacedAgents.add(agent)
      void processManager.displaceAgent(agent, `${agent} is homed on another machine`).catch(() => undefined)
    }
    // Presence: follow the roster's owners for shared senses, habits and awaits.
    await presenceTicker.tick()
    await senseManager.reconcilePresence?.()
    return [...sentinels, homes.health]
  },
  bundleSyncChecker: () => {
    const bundlesRoot = getAgentBundlesRoot()
    const rows = listBundleSyncRows({ bundlesRoot }).filter((row) => managedAgents.includes(row.agent))
    queueBundleSyncNotices(rows, bundlesRoot)
    return [checkBundleSyncHealth(rows)]
  },
  senseProbeProvider: () => [
    ...senseManager.listHealthProbes(),
    ...mcpCanaryProbes,
  ],
  alertSink: (message) => {
    emitNervesEvent({
      level: "error",
      component: "daemon",
      event: "daemon.health_alert",
      message: "health monitor produced critical alert",
      meta: { message },
    })
  },
  /* v8 ignore next 3 -- wiring: delegates to processManager.restartAgent which has full unit tests @preserve */
  onCriticalAgent: (agentName) => {
    try { processManager.restartAgent(agentName) } catch { /* recovery is best-effort */ }
  },
  /* v8 ignore next 3 -- wiring: delegates to senseManager.restartSense which has focused tests @preserve */
  onCriticalSense: (managedName) => {
    try { void senseManager.restartSense(managedName) } catch { /* recovery is best-effort */ }
  },
})

let entryRuntimeStopPromise: Promise<void> | null = null
let stopCommandExitScheduled = false

function stopEntryRuntime(): Promise<void> {
  if (entryRuntimeStopPromise) return entryRuntimeStopPromise
  entryRuntimeStopPromise = (async () => {
    stopHealthHeartbeat()
    for (const s of habitSchedulers) { s.stopWatching(); s.stop() }
    for (const s of awaitSchedulers) { s.stopWatching(); s.stop() }
    await supercronicSupervisor?.stop()
    healthMonitor.stopPeriodicChecks()
  })()
  return entryRuntimeStopPromise
}

function scheduleCleanProcessExitAfterStopCommand(): void {
  if (stopCommandExitScheduled) return
  stopCommandExitScheduled = true
  // Account for the explicit daemon.stop path so the process exit catch-all
  // does not mislabel an operator-requested stop as an unexpected clean exit.
  _tombstoneWritten = true
  writeDownHealthState()
  setTimeout(() => process.exit(0), 100)
}

const daemon = new OuroDaemon({
  socketPath,
  processManager,
  senseManager,
  scheduler,
  healthMonitor,
  router,
  schedulerFireVerifier: (command) => {
    if (!supercronicSupervisor) throw new Error("Supercronic scheduler is unavailable")
    return verifySchedulerFireCommand(command, {
      childPid: supercronicSupervisor.authenticatedSnapshot(`habit:${schedulerAgent}`).childPid,
      crontabPath: schedulerCrontabPath(command.agent),
      identityKey: readOrCreateTelegramIdentityKey(path.join(getAgentBundlesRoot(), `${schedulerAgent}.ouro`)),
      scenarioHandleDigest: productHabit(command.agent, command.habitName)?.attestationScenario?.(schedulerAgent) ?? null, now: () => new Date(),
      readFile: (target) => fs.readFileSync(target, "utf8"), readLink: (target) => fs.readlinkSync(target),
    })
  },
  schedulerFireConsumer: (origin, fire) => consumeSchedulerFire(path.join(getAgentBundlesRoot(), `${schedulerAgent}.ouro`), fire.habitName, origin),
  // A habit the agent's product runs itself; every other habit wakes the agent as usual.
  nativeHabitRunner: async (input): Promise<DaemonResponse | null> => {
    const habit = productHabit(input.agent, input.habitName)
    if (!habit) return null
    return habit.run({
      ...input,
      schedulerSnapshot: () => supercronicSupervisor ? supercronicSupervisor.authenticatedSnapshot(`habit:${input.agent}`) : null,
      submitExternalEvent: async (event): Promise<{ shouldWake: boolean }> => {
        const response: DaemonResponse = await daemon.handleCommand({ kind: "external.event.submit", ...event })
        if (!response.ok) throw new Error(response.error ?? `${input.habitName} could not submit its external event`)
        return (response.data as { event: { shouldWake: boolean } }).event
      },
    })
  },
  nativeHabitMatch: (agent, habitName) => productHabit(agent, habitName) !== null,
  mode,
  onStopCommandComplete: async () => {
    await stopEntryRuntime()
    scheduleCleanProcessExitAfterStopCommand()
  },
})

const daemonStartedAt = new Date().toISOString()
const degradedComponents: DegradedComponent[] = []

function isPassiveWorkerSnapshot(snapshot: { status: string; autoStart?: boolean; idleUnloaded?: boolean }): boolean {
  return snapshot.autoStart === false || (snapshot.status === "stopped" && snapshot.idleUnloaded === true)
}

function buildDaemonHealthState(): DaemonHealthState {
  const snapshots = processManager.listAgentSnapshots()
  const agentDegradedComponents: DegradedComponent[] = snapshots
    .filter((snapshot) => snapshot.status !== "running" && !isPassiveWorkerSnapshot(snapshot))
    .map((snapshot) => {
      const reasonParts = [
        snapshot.errorReason ?? `${snapshot.channel} is ${snapshot.status}`,
        snapshot.fixHint ? `Fix: ${snapshot.fixHint}` : null,
      ].filter((part): part is string => part !== null)
      return {
        component: `agent:${snapshot.name}`,
        reason: reasonParts.join(" "),
        since: snapshot.lastCrashAt ?? daemonStartedAt,
      }
    })
  // Preserved for backwards-compatible inspection: callers (status
  // command, etc.) may still read this combined list
  // for per-component reasons. The rollup status field above is what
  // changed meaning — the array is still the union of bootstrap +
  // agent-derived degradation entries.
  const degraded = [
    ...degradedComponents.map((entry) => ({ ...entry })),
    ...agentDegradedComponents,
  ]

  // Layer 1 rollup: project per-agent snapshots into the minimal
  // AgentRollupInput shape and let computeDaemonRollup decide. The
  // input is "every enabled agent" — managedAgents was filtered via
  // listHomeBundleAgents at module init, and snapshots only covers
  // agents the process manager was told to manage, so by construction
  // these entries are all enabled. The rollup function is a pure
  // declarative function on the data we hand it.
  //
  // Note: safe-mode is wired as `false` here. Existing crash-loop
  // detection (safe-mode.ts) already runs at the daemon-up boot path
  // (cli-exec.ts), not from inside the daemon process itself. Once
  // the daemon is up and reaching this rollup, safe mode no longer
  // applies — the daemon is by definition past the crash-loop gate.
  // If a future PR moves safe-mode signal into the running daemon,
  // wire it through this third argument.
  const rollupStatus = computeDaemonRollup({
    enabledAgents: snapshots.map((snapshot) => ({
      name: snapshot.name,
      // A parked non-autostart worker or an idle-unloaded worker is
      // intentionally not serving; it should remain visible in worker status
      // but should not degrade daemon health.
      status: isPassiveWorkerSnapshot(snapshot) ? "running" : snapshot.status,
    })),
    bootstrapDegraded: degradedComponents,
    safeMode: false,
  })

  return {
    status: rollupStatus,
    mode,
    pid: process.pid,
    startedAt: daemonStartedAt,
    uptimeSeconds: Math.floor(process.uptime()),
    safeMode: null,
    degraded,
    agents: Object.fromEntries(snapshots.map((snapshot) => [
      snapshot.name,
      {
        status: snapshot.status,
        pid: snapshot.pid,
        crashes: snapshot.restartCount,
      },
    ])),
    habits: {},
  }
}

function recordRecoverableBootstrapFailure(options: {
  agent: string
  component: string
  habitsDir: string
  error: unknown
  guidance: string
}): void {
  const errorMessage = options.error instanceof Error ? options.error.message : String(options.error)
  const existing = degradedComponents.find((entry) => entry.component === options.component)
  const reason = `${errorMessage}. ${options.guidance}`

  if (existing) {
    existing.reason = reason
  } else {
    degradedComponents.push({
      component: options.component,
      reason,
      since: new Date().toISOString(),
    })
  }

  emitNervesEvent({
    level: "warn",
    component: "daemon",
    event: "daemon.bootstrap_degraded",
    message: "recoverable daemon bootstrap failure; daemon remains available in degraded mode",
    meta: {
      agent: options.agent,
      component: options.component,
      habitsDir: options.habitsDir,
      error: errorMessage,
      guidance: options.guidance,
    },
  })
}

function emitHabitSetupError(agent: string, error: unknown): void {
  const normalized = error instanceof Error ? error : new Error(String(error))
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.habit_setup_error",
    message: `habit setup failed for agent ${agent}`,
    meta: { agent, error: normalized.message },
  })
}

function emitAwaitSetupError(agent: string, error: unknown): void {
  const normalized = error instanceof Error ? error : new Error(String(error))
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.await_setup_error",
    message: `await setup failed for agent ${agent}`,
    meta: { agent, error: normalized.message },
  })
}

/* v8 ignore start — daemon health writer wiring, tested via daemon-health.test.ts @preserve */
const healthWriter = new DaemonHealthWriter(getDefaultHealthPath())
// Nothing is written as this run's health until its start-up checks are over: a start that then fails must never have said "healthy".
let startupChecksPassed = false
let stopHealthHeartbeat = (): void => {}
const healthSink = createHealthNervesSink({
  writeHealth: (state) => { if (startupChecksPassed) healthWriter.writeHealth(state) },
}, buildDaemonHealthState)
registerGlobalLogSink(healthSink)
/* v8 ignore stop */
markLastRunDown(healthWriter, getDefaultHealthPath())

function startReportingHealth(): void {
  startupChecksPassed = true
  stopHealthHeartbeat = startDaemonHealthHeartbeat(healthWriter, buildDaemonHealthState)
}

function writeDownHealthState(): void {
  try {
    healthWriter.writeHealth({
      ...buildDaemonHealthState(),
      status: "down",
      uptimeSeconds: Math.floor(process.uptime()),
    })
  } catch {
    // Health writes are best-effort during shutdown and after a failed start.
  }
}

/* v8 ignore start -- degraded-component bookkeeping wiring; retry/backoff logic is tested in vault-outage.test.ts @preserve */
function setVaultDegraded(agent: string, reason: string): void {
  const component = `vault:${agent}`
  const fullReason = `${reason}. Fix: the agent's vault is unreachable; the daemon stays up and retries. Run 'ouro doctor' if this persists.`
  const existing = degradedComponents.find((entry) => entry.component === component)
  if (existing) existing.reason = fullReason
  else degradedComponents.push({ component, reason: fullReason, since: new Date().toISOString() })
}

// The vault answered, so the vault component is cleared and the provider's own failure and repair line are shown instead.
function setProviderFailed(agent: string, reason: string, fix: string | undefined): void {
  clearVaultDegraded(agent)
  const component = `provider:${agent}`
  const fullReason = `${reason}. Fix: ${fix ?? "run 'ouro doctor'; the daemon stays up and retries."}`
  const existing = degradedComponents.find((entry) => entry.component === component)
  if (existing) existing.reason = fullReason
  else degradedComponents.push({ component, reason: fullReason, since: new Date().toISOString() })
}

// Turns work on the backup, so this is its own component: `provider:` fails the container's healthcheck.
function setOnBackup(agent: string, reason: string, fix: string | undefined, backup: { provider: string; model: string }): void {
  const since = degradedComponents.find((entry) => entry.component === `backup:${agent}`)?.since ?? new Date().toISOString()
  clearVaultDegraded(agent)
  degradedComponents.push({
    component: `backup:${agent}`,
    reason: `${reason}. Answering on the backup, ${backup.provider} / ${backup.model}, and trying the main provider again every hour. Fix: ${fix ?? "run 'ouro doctor'"}`,
    since,
  })
}

function clearVaultDegraded(agent: string): void {
  for (const component of [`vault:${agent}`, `provider:${agent}`, `backup:${agent}`]) {
    const index = degradedComponents.findIndex((entry) => entry.component === component)
    if (index >= 0) degradedComponents.splice(index, 1)
  }
}

/* v8 ignore stop */

async function checkProviderRuntime(agent: string): Promise<ConfigCheckResult> {
  try {
    await refreshRuntimeCredentialConfig(agent, { preserveCachedOnFailure: true })
    // Read from the same vault listing: whether this machine has config or not, the
    // daemon then knows, and its bootstrap spares each worker and sense a vault CLI run.
    await refreshMachineRuntimeCredentialConfig(agent, daemonMachineId, { preserveCachedOnFailure: true })
    // The ping runs in a child process, so the provider SDK it loads doesn't stay in the daemon.
    return await checkAgentConfigWithProviderHealth(agent, getAgentBundlesRoot(), { pingProvider: pingProviderInChild, tryBackups: true })
  } catch {
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.provider_readiness_unavailable",
      message: "fresh provider readiness check failed before daemon startup",
      meta: { agent },
    })
    throw new Error("provider runtime preparation failed")
  }
}

async function prepareProviderRuntime(): Promise<void> {
  const failures = await prepareProviderRuntimeTolerantOfVaultOutage(readinessAgents, {
    check: checkProviderRuntime,
    onDegraded: setVaultDegraded,
    onRecovered: clearVaultDegraded,
    onProviderFailed: setProviderFailed,
    onBackup: setOnBackup,
  })
  if (failures.length > 0) {
    throw createProviderReadinessPreparationFailure(failures)
  }
  startReportingHealth()
}

function scheduleStartupSentinelAfterProviderPreload(agent: string, preload: Promise<void>): void {
  void preload.then(async () => {
    const result = await refreshDaemonSentinel(agent, "daemon_startup")
    if (result.status === "critical") {
      emitNervesEvent({
        level: "error",
        component: "daemon",
        event: "daemon.startup_sentinel_error",
        message: "startup Sentinel refresh reported critical after provider preload",
        meta: {
          agent,
          error: result.message,
        },
      })
    }
  /* v8 ignore start -- refreshDaemonSentinel handles ordinary Sentinel failures; this is a promise-chain guard. @preserve */
  }).catch((error) => {
    emitNervesEvent({
      level: "error",
      component: "daemon",
      event: "daemon.startup_sentinel_error",
      message: "startup Sentinel refresh failed after provider preload",
      meta: {
        agent,
        error: error instanceof Error ? error.message : String(error),
      },
    })
  })
  /* v8 ignore stop */
}

/* v8 ignore start -- habit wiring: lambdas delegate to processManager/fs; tested via HabitScheduler unit tests @preserve */
void startDaemonAfterContainerCredentialBootstrap({
  preflight: () => { productStartup?.preflight() },
  loadBootstrap: () => loadContainerCredentialBootstrap(managedAgents),
  prepareManagedBundle: () => { productStartup?.prepareManagedBundle() },
  prepareDaemon: prepareProviderRuntime,
  startDaemon: async () => {
    // Presence off here: publish that this machine left every roster before any sense starts under the home lease.
    if (!readLocalPresenceSettings().enabled) {
      for (const agent of managedAgents) {
        const agentRoot = path.join(getAgentBundlesRoot(), `${agent}.ouro`)
        await leavePresence(agentRoot, daemonMachineId, async (root) => {
          try {
            const parsed = JSON.parse(fs.readFileSync(path.join(root, "agent.json"), "utf-8")) as { sync?: { enabled?: unknown; remote?: unknown; branch?: unknown } }
            if (parsed.sync?.enabled !== true) return true
            return (await syncNow(root, {
              enabled: true,
              remote: typeof parsed.sync.remote === "string" && parsed.sync.remote.trim() ? parsed.sync.remote : "origin",
              ...(typeof parsed.sync.branch === "string" && parsed.sync.branch.trim() ? { branch: parsed.sync.branch } : {}),
            }, agent, 30_000)).ok
          } catch {
            return false
          }
        }).catch(() => false)
      }
    }
    await daemon.start()
  },
  markStartupFailure: () => {
    _tombstoneWritten = true
    writeDownHealthState()
  },
  exit: (code) => process.exit(code),
}).then(async (started) => {
  if (!started) return
  supercronicSupervisor?.start()
  const providerPreload = Promise.resolve()
  const bundlesRoot = getAgentBundlesRoot()
  // The daemon is PID 1 on every container boot, so a lock an earlier boot left looks like ours.
  // Clearing a lock never stops the boot; an unreadable one is judged again by the next sync.
  try {
    for (const row of listBundleSyncRows({ bundlesRoot })) {
      if (!row.enabled || !row.gitInitialized) continue
      try {
        clearOwnStaleSyncLock(path.join(bundlesRoot, `${row.agent}.ouro`))
      } catch {
        // Next bundle.
      }
    }
  } catch {
    // The bundle list could not be read.
  }
  const ouroPath = supercronicSupervisor
    ? "/usr/local/bin/node /opt/ouro/dist/heart/daemon/ouro-entry.js"
    : resolveOuroBinaryPath()
  const osCronDeps = createRealOsCronDeps()

  startAgentSchedulers = (agent: string): void => {
    const habitsBefore = habitSchedulers.length
    const awaitsBefore = awaitSchedulers.length
    startAgentSchedulersNow(agent)
    agentSchedulers.set(agent, { habit: habitSchedulers.slice(habitsBefore), await: awaitSchedulers.slice(awaitsBefore) })
  }
  for (const agent of managedAgents) {
    scheduleStartupSentinelAfterProviderPreload(agent, providerPreload)
    // Under a presence roster, only the machine that owns `habits` runs this agent's habits and awaits.
    if (!presenceTicker.shouldStartSchedulers(agent)) {
      // Clear cron jobs a crash may have left behind, so they don't fire here while another machine owns habits.
      for (const manager of [
        supercronicSupervisor ? supercronicSupervisor.namespace(`habit:${agent}`) : new LaunchdCronManager(osCronDeps, { ownsLabel: habitCronLabelOwner(agent) }),
        supercronicSupervisor ? supercronicSupervisor.namespace(`await:${agent}`) : new LaunchdCronManager(osCronDeps, { ownsLabel: awaitCronLabelOwner(agent) }),
      ]) {
        try { manager.removeAll() } catch { /* best-effort */ }
      }
      continue
    }
    startAgentSchedulers(agent)
  }

  function startAgentSchedulersNow(agent: string): void {
    const bundleRoot = path.join(bundlesRoot, `${agent}.ouro`)
    const habitsDir = path.join(bundleRoot, "habits")
    const degradedComponent = `habits:${agent}`

    try {
      // Migrate old tasks/habits/ to habits/ at bundle root
      migrateHabitsFromTaskSystem(bundleRoot)

      const osCronManager = supercronicSupervisor
        ? supercronicSupervisor.namespace(`habit:${agent}`)
        : hostOsCronManager(process.platform, () => new LaunchdCronManager(osCronDeps, { ownsLabel: habitCronLabelOwner(agent) }))
      const scheduler = new HabitScheduler({
        agent,
        habitsDir,
        osCronManager,
        onHabitFire: (habitName, trigger, context) => {
          if (isRsvpHabitName(habitName) || productHabit(agent, habitName) !== null) {
            sendDaemonCommand(socketPath, {
              kind: "habit.poke",
              agent,
              habitName,
              trigger,
              ...(context?.occurrenceId ? { occurrenceId: context.occurrenceId } : {}),
            }).catch((error) => {
              emitHabitPrivateWakeDispatchError({
                agent,
                habitName,
                trigger,
                triggerSource: `habit-${trigger}` as HabitPrivateWakeTriggerSource,
                socketPath,
                error,
              })
            })
            return
          }
          const command = buildHabitPrivateWakeCommand({
            agent,
            habitName,
            trigger,
            sourceRef: { kind: "daemon-entry", id: "habit-scheduler" },
            occurrenceId: context?.occurrenceId,
          })
          sendDaemonCommand(socketPath, command).catch((error) => {
            emitHabitPrivateWakeDispatchError({
              agent,
              habitName,
              trigger,
              triggerSource: command.triggerSource as HabitPrivateWakeTriggerSource,
              socketPath,
              error,
            })
          })
        },
        deps: {
          readdir: (dir) => fs.readdirSync(dir),
          readFile: (p, enc) => fs.readFileSync(p, enc as BufferEncoding),
          writeFile: (p, c, enc) => fs.writeFileSync(p, c, enc as BufferEncoding),
          existsSync: (p) => fs.existsSync(p),
          now: () => Date.now(),
          ouroPath,
          watch: (dir, cb) => fs.watch(dir, cb),
        },
        execForVerify: supercronicSupervisor ? () => supercronicSupervisor.verificationOutput() : verifyOsCron,
        verifyJobs: supercronicSupervisor ? (jobs) => supercronicSupervisor.verifyNamespace(`habit:${agent}`, jobs) : undefined,
        platform: supercronicSupervisor ? "linux" : undefined,
      })

      try {
        scheduler.start()
        scheduler.startPeriodicReconciliation()
        scheduler.watchForChanges()
        habitSchedulers.push(scheduler)
      } catch (error) {
        try {
          scheduler.stopWatching()
          scheduler.stop()
        } catch {
          // Cleanup is best-effort for partially initialized schedulers.
        }
        emitHabitSetupError(agent, error)
        recordRecoverableBootstrapFailure({
          agent,
          component: degradedComponent,
          habitsDir,
          error,
          guidance: `fix ${agent} habits or cron setup and rerun ouro up to restore habit automation`,
        })
      }
    } catch (err: unknown) {
      const error = err instanceof Error ? err : new Error(String(err))
      emitHabitSetupError(agent, error)
      recordRecoverableBootstrapFailure({
        agent,
        component: degradedComponent,
        habitsDir,
        error,
        guidance: `fix ${agent} habits or cron setup and rerun ouro up to restore habit automation`,
      })
    }

    // Parallel await-condition scheduler. Uses its own OS cron manager so
    // habits and awaits don't share label namespace and stale removals can't
    // collide.
    const awaitsDir = path.join(bundleRoot, "awaiting")
    const awaitDegradedComponent = `awaits:${agent}`
    try {
      const awaitOsCronManager = supercronicSupervisor
        ? supercronicSupervisor.namespace(`await:${agent}`)
        : hostOsCronManager(process.platform, () => new LaunchdCronManager(osCronDeps, { ownsLabel: awaitCronLabelOwner(agent) }))
      const awaitScheduler = new AwaitScheduler({
        agent,
        awaitsDir,
        osCronManager: awaitOsCronManager,
        onAwaitFire: (awaitName) => {
          sendDaemonCommand(socketPath, buildAwaitPrivateWakeCommand({
            agent,
            awaitName,
            triggerSource: "await-scheduler",
          })).then(() => {
            // Record the dispatch here so the cadence advances whatever the woken
            // turn does. Without this the only writer of `last_checked` is the
            // agent calling `resolve_await`, so a turn that does anything else
            // leaves the await permanently "never checked" and it re-fires on
            // every reconciliation. Recorded only on a successful wake: a failed
            // dispatch is not a check.
            recordAwaitDispatch(bundleRoot, awaitName, new Date().toISOString())
          }).catch((error) => {
            emitAwaitPrivateWakeDispatchError({
              agent,
              awaitName,
              triggerSource: "await-scheduler",
              socketPath,
              error,
            })
          })
        },
        onAwaitExpire: (awaitName) => {
          void archiveAndAlertExpiredAwait({
            agentRoot: bundleRoot,
            agentName: agent,
            awaitName,
            deliveryDeps: {
              agentName: agent,
              deliverers: {
                a2a: createA2AAwaitOwnerDeliverer(agent),
                telegram: async (request) => {
                  const { sendTelegramAwaitFollowUp } = await import("../../senses/telegram")
                  return sendTelegramAwaitFollowUp(agent, request)
                },
              },
              queuePending: () => {
                // Best-effort: queue private-runtime wake so the agent processes the alert path.
                sendDaemonCommand(socketPath, buildAwaitPrivateWakeCommand({
                  agent,
                  awaitName,
                  triggerSource: "await-expiry",
                })).catch((error) => {
                  emitAwaitPrivateWakeDispatchError({
                    agent,
                    awaitName,
                    triggerSource: "await-expiry",
                    socketPath,
                    error,
                  })
                })
              },
            },
          }).catch((err) => {
            emitNervesEvent({
              level: "error",
              component: "daemon",
              event: "daemon.await_expire_error",
              message: "await expiry handler threw",
              meta: { agent, awaitName, error: err instanceof Error ? err.message : String(err) },
            })
          })
        },
        deps: {
          readdir: (dir) => fs.readdirSync(dir),
          readFile: (p, enc) => fs.readFileSync(p, enc as BufferEncoding),
          existsSync: (p) => fs.existsSync(p),
          mkdir: (dir) => { fs.mkdirSync(dir, { recursive: true }) },
          now: () => Date.now(),
          ouroPath,
          watch: (dir, cb) => fs.watch(dir, cb),
        },
        execForVerify: supercronicSupervisor ? () => supercronicSupervisor.verificationOutput() : verifyOsCron,
        verifyJobs: supercronicSupervisor ? (jobs) => supercronicSupervisor.verifyNamespace(`await:${agent}`, jobs) : undefined,
        platform: supercronicSupervisor ? "linux" : undefined,
      })
      try {
        awaitScheduler.start()
        awaitScheduler.startPeriodicReconciliation()
        awaitScheduler.watchForChanges()
        awaitSchedulers.push(awaitScheduler)
      } catch (error) {
        try {
          awaitScheduler.stopWatching()
          awaitScheduler.stop()
        } catch {
          // best-effort cleanup
        }
        emitAwaitSetupError(agent, error)
        recordRecoverableBootstrapFailure({
          agent,
          component: awaitDegradedComponent,
          habitsDir: awaitsDir,
          error,
          guidance: `fix ${agent} awaits or cron setup and rerun ouro up to restore await automation`,
        })
      }
    } catch (err: unknown) {
      const error = err instanceof Error ? err : new Error(String(err))
      emitAwaitSetupError(agent, error)
      recordRecoverableBootstrapFailure({
        agent,
        component: awaitDegradedComponent,
        habitsDir: awaitsDir,
        error,
        guidance: `fix ${agent} awaits or cron setup and rerun ouro up to restore await automation`,
      })
    }
  }

  healthMonitor.startPeriodicChecks(60_000)
/* v8 ignore start -- startup failure + signal handlers: call process.exit, untestable in vitest @preserve */
}).catch(async (err: unknown) => {
  const error = err instanceof Error ? err : new Error(String(err))
  _tombstoneWritten = true
  writeDaemonTombstone("startupFailure", error)
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.entry_error",
    message: "daemon entrypoint failed",
    meta: { error: error.message },
  })
  const forcedExit = setTimeout(() => process.exit(1), 5_000)
  forcedExit.unref()
  try {
    await daemon.stop()
  } finally {
    clearTimeout(forcedExit)
    process.exit(1)
  }
})

process.on("SIGINT", () => {
  // ALWAYS write a tombstone, even on signal-driven shutdown. The previous
  // behavior was to set _gracefulShutdown=true and skip the tombstone, which
  // meant ANY external SIGINT/SIGTERM (launchd policy, OOM killer, manual
  // kill, killOrphanProcesses from a sibling daemon) silently disappeared
  // from the death log. The user lost weeks of visibility into why their
  // daemon kept dying. Tombstones are informational — having a "sigint"
  // tombstone is strictly better than silence.
  _tombstoneWritten = true
  abortInFlightSync()
  writeDaemonTombstone("sigint", new Error("daemon received SIGINT"))
  const forcedExit = setTimeout(() => process.exit(1), 12_000)
  forcedExit.unref()
  void stopEntryRuntime().then(() => daemon.stop()).then(
    () => {
      clearTimeout(forcedExit)
      process.exit(0)
    },
    () => {
      clearTimeout(forcedExit)
      process.exit(1)
    },
  )
})

process.on("SIGTERM", () => {
  _tombstoneWritten = true
  // Kill sync's git process groups and release the bundle locks before anything slower.
  abortInFlightSync()
  writeDaemonTombstone("sigterm", new Error("daemon received SIGTERM"))
  const forcedExit = setTimeout(() => process.exit(1), 12_000)
  forcedExit.unref()
  void stopEntryRuntime().then(() => daemon.stop()).then(
    () => {
      clearTimeout(forcedExit)
      process.exit(0)
    },
    () => {
      clearTimeout(forcedExit)
      process.exit(1)
    },
  )
})
/* v8 ignore stop */

// Suppress EPIPE on stdout/stderr — normal when detached daemon's parent exits
/* v8 ignore start -- EPIPE suppression: only fires when parent process exits @preserve */
process.stdout?.on?.("error", () => {})
process.stderr?.on?.("error", () => {})
/* v8 ignore stop */

/* v8 ignore start -- global exception handlers: genuinely untestable in vitest; exercised by real daemon crashes @preserve */
let _uncaughtCount = 0
let _tombstoneWritten = false
let _lastKnownCause: Error | null = null
const CIRCUIT_BREAKER_WINDOW_MS = 60_000
const CIRCUIT_BREAKER_MAX = 10

function stopAndExit(): void {
  const forcedExit = setTimeout(() => process.exit(1), 5_000)
  forcedExit.unref()
  void daemon.stop().finally(() => {
    clearTimeout(forcedExit)
    process.exit(1)
  })
}

process.on("uncaughtException", (error) => {
  // EPIPE is normal for detached daemon processes — parent closed the pipe. A job that caused one may still wait on it.
  if ((error as NodeJS.ErrnoException).code === "EPIPE") return crashJobOfStrayError(error, stopAndExit)

  _uncaughtCount++
  _lastKnownCause = error
  setTimeout(() => { _uncaughtCount-- }, CIRCUIT_BREAKER_WINDOW_MS).unref()

  _tombstoneWritten = true
  writeDaemonTombstone("uncaughtException", error)
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.uncaught_exception",
    message: "uncaught exception in daemon process (continuing)",
    meta: { error: error.message, stack: error.stack ?? null, uncaughtCount: _uncaughtCount },
  })

  // Circuit breaker: if too many exceptions in a short window, the process
  // is in a bad state — exit so launchd/self-spawn can restart fresh.
  if (_uncaughtCount >= CIRCUIT_BREAKER_MAX) {
    emitNervesEvent({
      level: "error",
      component: "daemon",
      event: "daemon.circuit_breaker_exit",
      message: `daemon exiting: ${_uncaughtCount} uncaught exceptions in ${CIRCUIT_BREAKER_WINDOW_MS / 1000}s`,
      meta: { uncaughtCount: _uncaughtCount },
    })
    stopAndExit()
    return
  }
  crashJobOfStrayError(error, stopAndExit)
})

process.on("unhandledRejection", (reason) => {
  const error = reason instanceof Error ? reason : new Error(String(reason))
  _lastKnownCause = error
  _tombstoneWritten = true
  writeDaemonTombstone("unhandledRejection", error)
  emitNervesEvent({
    level: "error",
    component: "daemon",
    event: "daemon.unhandled_rejection",
    message: "unhandled promise rejection in daemon process",
    meta: { reason: error.message, stack: error.stack ?? null },
  })
  crashJobOfStrayError(error, stopAndExit)
})

// Catch-all: write tombstone on any exit where we didn't already record the cause.
// process.on('exit') is synchronous-only — writeDaemonTombstone uses writeFileSync, so it works.
//
// Previously this skipped writing if `_gracefulShutdown` was true, which made
// SIGINT/SIGTERM-driven exits invisible in the death log. The signal handlers
// above now always write their own tombstone before exiting, so this catch-all
// only runs for exits the signal handlers didn't reach (e.g. process.exit
// called from somewhere unexpected).
process.on("exit", (code) => {
  if (_tombstoneWritten) return
  const reason = code === 0 ? "unexpectedCleanExit" : "unexpectedExit"
  const error = _lastKnownCause ?? new Error(`daemon exited with code ${code} (no specific cause captured)`)
  writeDaemonTombstone(reason, error)
})
/* v8 ignore stop */
