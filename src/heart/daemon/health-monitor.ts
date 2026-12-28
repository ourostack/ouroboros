import * as fs from "fs"
import { emitNervesEvent } from "../../nerves/runtime"
import type { DaemonHealthResult } from "./daemon"

export interface SenseProbe {
  name: string
  managedName?: string
  check: () => Promise<{ ok: boolean; detail?: string }>
}

export interface HealthMonitorOptions {
  processManager: {
    listAgentSnapshots: () => Array<{
      name: string
      status: string
      autoStart?: boolean
      idleUnloaded?: boolean
      errorReason?: string | null
      fixHint?: string | null
    }>
  }
  scheduler: {
    listJobs: () => Array<{ id: string; lastRun: string | null }>
    listDegradedJobs?: () => Array<{ id: string; reason: string }>
  }
  alertSink?: (message: string) => Promise<void> | void
  diskUsagePercent?: () => number | null
  /** Bytes free on the bundles volume. With it, a nearly full disk is critical only when little is actually left. */
  diskFreeBytes?: () => number | null
  sentinelChecker?: (resultsSoFar: DaemonHealthResult[]) => Promise<DaemonHealthResult[]> | DaemonHealthResult[]
  /** Reports bundles whose git sync keeps failing or skips oversized files. */
  bundleSyncChecker?: () => DaemonHealthResult[]
  onCriticalAgent?: (agentName: string) => void
  onCriticalSense?: (managedName: string, probeName: string) => void
  senseProbes?: SenseProbe[]
  senseProbeProvider?: () => SenseProbe[]
  /** Runs after every pass with a copy of its results, unawaited, such as the owner-channel outage watcher. */
  afterChecks?: (results: DaemonHealthResult[]) => Promise<void> | void
}

/** Percent of the volume holding `dir` that is in use, as `df` reports it, or null when it can't be read. */
export function readDiskUsagePercent(dir: string, statfs: (dir: string) => { blocks: number; bavail: number } = fs.statfsSync): number | null {
  try {
    const { blocks, bavail } = statfs(dir)
    if (!(blocks > 0) || !(bavail >= 0) || bavail > blocks) return null
    return Math.round((100 * (blocks - bavail)) / blocks)
  } catch {
    return null
  }
}

/** Bytes available to this user on the volume holding `dir`, or null when it can't be read. */
export function readDiskFreeBytes(dir: string, statfs: (dir: string) => { bavail: number; bsize: number } = fs.statfsSync): number | null {
  try {
    const { bavail, bsize } = statfs(dir)
    if (!(bavail >= 0) || !(bsize > 0)) return null
    return bavail * bsize
  } catch {
    return null
  }
}

// Under this much free space, writes (sessions, the Sentinel's own receipts) are at real risk.
const DISK_CRITICAL_FREE_BYTES = 5_000_000_000

function gigabytes(bytes: number): string {
  return `${(bytes / 1_000_000_000).toFixed(1)} GB`
}

export class HealthMonitor {
  private readonly processManager: HealthMonitorOptions["processManager"]
  private readonly scheduler: HealthMonitorOptions["scheduler"]
  private readonly alertSink: (message: string) => Promise<void> | void
  private readonly diskUsagePercent: () => number | null
  private readonly diskFreeBytes: () => number | null
  private readonly sentinelChecker: (resultsSoFar: DaemonHealthResult[]) => Promise<DaemonHealthResult[]> | DaemonHealthResult[]
  private readonly bundleSyncChecker: () => DaemonHealthResult[]
  private readonly onCriticalAgent: (agentName: string) => void
  private readonly onCriticalSense: (managedName: string, probeName: string) => void
  private readonly senseProbes: SenseProbe[]
  private readonly senseProbeProvider: () => SenseProbe[]
  private readonly afterChecks: (results: DaemonHealthResult[]) => Promise<void> | void
  private intervalHandle: ReturnType<typeof setInterval> | null = null
  private lastResults: DaemonHealthResult[] = []

  constructor(options: HealthMonitorOptions) {
    this.processManager = options.processManager
    this.scheduler = options.scheduler
    this.alertSink = options.alertSink ?? (() => undefined)
    this.diskUsagePercent = options.diskUsagePercent ?? (() => 0)
    this.diskFreeBytes = options.diskFreeBytes ?? (() => null)
    this.sentinelChecker = options.sentinelChecker ?? (() => [])
    this.bundleSyncChecker = options.bundleSyncChecker ?? (() => [])
    this.onCriticalAgent = options.onCriticalAgent ?? (() => undefined)
    this.onCriticalSense = options.onCriticalSense ?? (() => undefined)
    this.senseProbes = options.senseProbes ?? []
    this.senseProbeProvider = options.senseProbeProvider ?? (() => [])
    this.afterChecks = options.afterChecks ?? (() => undefined)
  }

  private triggerSenseRecovery(probe: SenseProbe, detail: string): void {
    if (!probe.managedName) return
    try {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.health_check_sense_recovery_attempted",
        message: "triggering recovery restart for failed sense probe",
        meta: {
          probeName: probe.name,
          managedName: probe.managedName,
          detail,
        },
      })
      this.onCriticalSense(probe.managedName, probe.name)
    } catch {
      // Recovery is best-effort -- callback errors must not crash runChecks
    }
  }

  startPeriodicChecks(intervalMs: number): void {
    if (this.intervalHandle !== null) return
    emitNervesEvent({
      level: "info",
      component: "daemon",
      event: "daemon.health_check_scheduled",
      message: "periodic health checks started",
      meta: { intervalMs },
    })
    this.intervalHandle = setInterval(() => {
      void this.runChecks()
    }, intervalMs)
  }

  stopPeriodicChecks(): void {
    if (this.intervalHandle === null) return
    clearInterval(this.intervalHandle)
    this.intervalHandle = null
  }

  async runChecks(): Promise<DaemonHealthResult[]> {
    const results: DaemonHealthResult[] = []

    const snapshots = this.processManager.listAgentSnapshots()
    const isPassive = (snapshot: { status: string; autoStart?: boolean; idleUnloaded?: boolean }): boolean =>
      snapshot.autoStart === false || (snapshot.status === "stopped" && snapshot.idleUnloaded === true)
    const unhealthy = snapshots.filter((snapshot) => snapshot.status !== "running" && !isPassive(snapshot))
    const parked = snapshots.filter((snapshot) => snapshot.status !== "running" && isPassive(snapshot))
    if (unhealthy.length > 0) {
      const unhealthySummary = unhealthy.map((item) => {
        const detail = [
          item.errorReason ?? null,
          item.fixHint ? `fix: ${item.fixHint}` : null,
        ].filter((part): part is string => part !== null).join("; ")
        return detail.length > 0 ? `${item.name} (${detail})` : item.name
      }).join(", ")
      results.push({
        name: "agent-processes",
        status: "critical",
        message: `non-running agents: ${unhealthySummary}`,
      })
      // The process manager already retries a crashed worker on its own cooldown.
      for (const agent of unhealthy.filter((snapshot) => snapshot.status !== "crashed")) {
        try {
          emitNervesEvent({
            level: "warn",
            component: "daemon",
            event: "daemon.health_check_recovery_attempted",
            message: "triggering recovery restart for non-running agent",
            meta: {
              agentName: agent.name,
              agentStatus: agent.status,
              errorReason: agent.errorReason ?? null,
              fixHint: agent.fixHint ?? null,
            },
          })
          this.onCriticalAgent(agent.name)
        } catch {
          // Recovery is best-effort -- callback errors must not crash runChecks
        }
      }
    } else {
      const message = parked.length > 0
        ? `all auto-start managed agents running; parked agents: ${parked.map((item) => item.name).join(", ")}`
        : "all managed agents running"
      results.push({ name: "agent-processes", status: "ok", message })
    }

    const jobs = this.scheduler.listJobs()
    const degradedJobs = this.scheduler.listDegradedJobs?.() ?? []
    if (degradedJobs.length > 0) {
      const degradedSummary = degradedJobs
        .map((job) => `${job.id} (${job.reason})`)
        .join(", ")
      results.push({ name: "cron-health", status: "warn", message: `cron jobs degraded; timer fallback active: ${degradedSummary}` })
    } else {
      const neverRan = jobs.filter((job) => !job.lastRun)
      const firstRunSuffix = neverRan.length > 0
        ? `; pending first run: ${neverRan.map((job) => job.id).join(", ")}`
        : ""
      results.push({ name: "cron-health", status: "ok", message: `cron jobs are healthy${firstRunSuffix}` })
    }

    const diskPercent = this.diskUsagePercent()
    const diskFree = this.diskFreeBytes()
    // 91% of a 460 GB disk is 42 GB free: high, not critical. A 1 GB disk never has 5 GB free, so it must also be nearly full.
    if (diskPercent !== null && diskFree !== null) {
      if (diskFree < DISK_CRITICAL_FREE_BYTES && diskPercent >= 90) {
        results.push({ name: "disk-space", status: "critical", message: `disk space critical (${gigabytes(diskFree)} free, ${diskPercent}% used)` })
      } else if (diskPercent >= 80) {
        results.push({ name: "disk-space", status: "warn", message: `disk usage high (${diskPercent}%, ${gigabytes(diskFree)} free)` })
      } else {
        results.push({ name: "disk-space", status: "ok", message: `disk usage healthy (${diskPercent}%, ${gigabytes(diskFree)} free)` })
      }
    } else if (diskPercent === null) {
      results.push({
        name: "disk-space",
        status: "warn",
        message: "disk usage could not be read",
      })
    } else if (diskPercent >= 90) {
      results.push({
        name: "disk-space",
        status: "critical",
        message: `disk usage critical (${diskPercent}%)`,
      })
    } else if (diskPercent >= 80) {
      results.push({
        name: "disk-space",
        status: "warn",
        message: `disk usage high (${diskPercent}%)`,
      })
    } else {
      results.push({
        name: "disk-space",
        status: "ok",
        message: `disk usage healthy (${diskPercent}%)`,
      })
    }

    try {
      results.push(...this.bundleSyncChecker())
    } catch (error) {
      results.push({
        name: "bundle-sync",
        status: "warn",
        message: `bundle sync check failed: ${error instanceof Error ? error.message : String(error)}`,
      })
    }

    const senseProbes = [...this.senseProbes]
    try {
      senseProbes.push(...this.senseProbeProvider())
    } catch (error) {
      results.push({
        name: "sense-probes",
        status: "warn",
        message: `sense probe discovery failed: ${error instanceof Error ? error.message : String(error)}`,
      })
    }

    for (const probe of senseProbes) {
      try {
        const outcome = await probe.check()
        if (outcome.ok) {
          results.push({
            name: `sense-probe:${probe.name}`,
            status: "ok",
            message: `${probe.name} healthy`,
          })
        } else {
          this.triggerSenseRecovery(probe, outcome.detail ?? "unknown")
          results.push({
            name: `sense-probe:${probe.name}`,
            status: "critical",
            message: `${probe.name} failed: ${outcome.detail ?? "unknown"}`,
          })
        }
      } catch (error) {
        this.triggerSenseRecovery(probe, error instanceof Error ? error.message : String(error))
        results.push({
          name: `sense-probe:${probe.name}`,
          status: "critical",
          message: `${probe.name} error: ${error instanceof Error ? error.message : String(error)}`,
        })
      }
    }

    results.push(...await this.sentinelChecker(results.map((result) => ({ ...result }))))

    this.lastResults = results.map((result) => ({ ...result }))

    for (const result of results) {
      emitNervesEvent({
        level: result.status === "critical" ? "error" : result.status === "warn" ? "warn" : "info",
        component: "daemon",
        event: "daemon.health_result",
        message: "daemon health check result",
        meta: { name: result.name, status: result.status },
      })
      if (result.status === "critical") {
        await this.alertSink(`[critical] ${result.name}: ${result.message}`)
      }
    }

    const handed = results.map((result) => ({ ...result }))
    void Promise.resolve()
      .then(() => this.afterChecks(handed))
      .catch((error: unknown) => {
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.health_after_checks_failed",
          message: "a step after the health checks failed",
          meta: { error: error instanceof Error ? error.message : String(error) },
        })
      })

    return results
  }

  getLastResults(): DaemonHealthResult[] {
    return this.lastResults.map((result) => ({ ...result }))
  }
}
