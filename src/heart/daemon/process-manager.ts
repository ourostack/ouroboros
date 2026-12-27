import { spawn as nodeSpawn, type ChildProcess } from "child_process"
import { randomUUID } from "crypto"
import * as path from "path"
import { getRepoRoot } from "../identity"
import { redactString } from "../../nerves/redact"
import { emitNervesEvent } from "../../nerves/runtime"
import { EXIT_REASON_MESSAGE } from "../../senses/entry-failure"
import { killProcessTree, listProcesses, processTreeTargets, sendSignal, targetsStillInTree, type ProcessRow } from "./process-tree"
import { parseMaxOldSpaceMb, parseMaxOldSpaceMbFromNodeOptions } from "./linux-service"
import type { RuntimeCredentialBootstrapMessage, RuntimeCredentialConfig, RuntimeCredentialItemKind } from "../runtime-credentials"
import type { ProviderCredentialRecord } from "../provider-credentials"

export interface RuntimeCredentialBootstrap {
  agentName: string
  runtimeConfig?: RuntimeCredentialConfig
  machineRuntimeConfig?: RuntimeCredentialConfig
  machineId?: string
  providerCredentialRecords?: ProviderCredentialRecord[]
  absent?: RuntimeCredentialItemKind[]
}

export interface DaemonManagedAgent {
  name: string
  agentArg?: string
  entry: string
  channel: string
  autoStart: boolean
  args?: string[]
  getArgs?: () => string[]
  env?: Record<string, string>
  getRuntimeCredentialBootstrap?: () => RuntimeCredentialBootstrap | null
  /** Rereads the agent's vault config into the daemon's cache. A restart calls it, so the new worker gets what
   *  `ouro vault config set` or `ouro connect` wrote since the daemon last read the vault. */
  refreshRuntimeCredentials?: () => Promise<void>
  /** Runs the worker inside this process instead of spawning `entry`, or returns null to have it spawned after all.
   *  Inside, it uses this process's credentials and is never unloaded when idle: stopping it would free nothing. */
  startInProcess?: () => ChildProcess | null
}

export interface DaemonAgentSnapshot {
  name: string
  channel: string
  /** Whether this managed process is expected to be running automatically.
   *  False means the process is intentionally parked and health checks should
   *  not page or trigger recovery just because the status is stopped. */
  autoStart: boolean
  status: "starting" | "running" | "stopped" | "crashed"
  pid: number | null
  restartCount: number
  startedAt: string | null
  lastCrashAt: string | null
  backoffMs: number
  lastExitCode: number | null
  lastSignal: string | null
  /** Human-readable description of the most recent config-check failure
   *  for this agent, or null when the most recent config check passed.
   *  Populated by checkAgentConfig in startAgent; cleared when a later
   *  startAgent call sees a passing check. Surfaced via the pulse so
   *  sibling agents can read each other's broken state. */
  errorReason: string | null
  /** Actionable command/instruction to fix the config error, or null
   *  when there is no current error. Same lifecycle as errorReason. */
  fixHint: string | null
  /** True when the worker was gracefully unloaded after sitting idle past
   *  `workerIdleMs`. Cleared on the next start or explicit stop. Health checks
   *  treat an idle-unloaded worker as healthy and waiting for on-demand start. */
  idleUnloaded?: boolean
}

export interface DaemonAgentStartOptions {
  skipConfigCheck?: boolean
}

export interface DaemonProcessManagerOptions {
  agents: DaemonManagedAgent[]
  maxRestartsPerHour?: number
  stabilityThresholdMs?: number
  initialBackoffMs?: number
  maxBackoffMs?: number
  cooldownRecoveryMs?: number
  startupStaleAfterMs?: number
  /** V8 old-space heap cap in MB for spawned workers. Omit to inherit from
   *  `daemonExecArgv` (`process.execArgv`) or `daemonNodeOptions`
   *  (`process.env.NODE_OPTIONS`); pass `null` to disable inheritance. */
  workerMaxOldSpaceMb?: number | null
  /** Node execArgv inspected for `--max-old-space-size` when
   *  `workerMaxOldSpaceMb` is omitted. Defaults to `process.execArgv`. */
  daemonExecArgv?: readonly string[]
  /** NODE_OPTIONS string inspected for `--max-old-space-size` when
   *  `workerMaxOldSpaceMb` and `daemonExecArgv` do not set one. Defaults to
   *  `process.env.NODE_OPTIONS`. */
  daemonNodeOptions?: string | undefined
  /** Gracefully unload running workers after this many milliseconds without
   *  in-flight dispatches or IPC activity. Disabled when omitted. */
  workerIdleMs?: number
  /** Maximum time a managed worker may take to exit after SIGTERM before it
   *  is sent SIGKILL. A replacement is never spawned unless the old worker
   *  emits `exit`. */
  stopTimeoutMs?: number
  /** How long to wait for `exit` after SIGKILL before reporting the stop as
   *  failed. */
  killTimeoutMs?: number
  spawn?: (command: string, args: string[], options: Record<string, unknown>) => ChildProcess
  /** The process table, read before a worker is sent SIGKILL to find what it started. Defaults to `ps`; when `spawn`
   *  is injected the workers are not real processes, so it defaults to an empty table. */
  listProcesses?: () => ProcessRow[]
  /** Sends a signal to a process, or to a process group when the pid is negative. Defaults to `process.kill`; when
   *  `spawn` is injected it defaults to doing nothing, so fake worker pids can never reach real processes. */
  killProcess?: (pid: number, signal: NodeJS.Signals) => void
  /** How long what a SIGKILLed worker started gets between SIGTERM and SIGKILL. Default 1s. */
  reapGraceMs?: number
  now?: () => number
  setTimeoutFn?: (cb: () => void, delay: number) => unknown
  clearTimeoutFn?: (timer: unknown) => void
  existsSync?: (p: string) => boolean
  configCheck?: (agent: string) => { ok: boolean; error?: string; fix?: string; skip?: boolean } | Promise<{ ok: boolean; error?: string; fix?: string; skip?: boolean }>
  /** Human-visible writer for daemon status lines such as config-check
   *  failures. Defaults to stderr; tests can inject a quieter sink. */
  statusWriter?: (text: string) => void
  /** Called after every snapshot mutation (start, exit, config-failure,
   *  recovery, etc.) so external observers (currently: the pulse writer)
   *  can react to state changes without polling. The callback is invoked
   *  synchronously after the mutation; if it throws, we swallow the error
   *  to avoid breaking the lifecycle path. */
  onSnapshotChange?: (snapshot: DaemonAgentSnapshot) => void
}

interface AgentRuntimeState {
  config: DaemonManagedAgent
  snapshot: DaemonAgentSnapshot
  process: ChildProcess | null
  /** The worker runs in this process, not in one of its own. */
  inProcess: boolean
  startInFlight: boolean
  startAttemptedAtMs: number | null
  startAttemptId: number
  pendingIpcMessages: Array<{ message: Record<string, unknown>; dispatchId?: string }>
  pendingDispatches: Map<string, {
    child: ChildProcess | null
    timer: unknown
    resolve: () => void
    reject: (error: Error) => void
  }>
  /** Timed-out dispatches whose worker hasn't said yet that the turn is over. */
  lateDispatches: Map<string, (endedWell: boolean) => void>
  restartTimer: unknown | null
  crashTimestamps: number[]
  /**
   * Timestamps of daemon-orchestrated `restartAgent` calls (NOT the same as
   * `crashTimestamps`, which records actual process exits). Used by the
   * respawn-loop guard: if anything triggers `restartAgent` too often in a
   * short window, refuse further restarts and emit a loud event.
   *
   * On 2026-05-11, the health-monitor's HTTP probe declared BB sense
   * "critical" every minute because the probe's 5s timeout fired during
   * legitimate VLM work. That triggered `restartAgent` ~60x/hr. The probe
   * itself was the root cause and has since been removed; this guard is
   * the defense-in-depth backstop ensuring no other future cause (a new
   * probe, an over-eager human-triggered restart loop, etc.) can re-enter
   * the same death spiral.
   */
  orchestratedRestartTimestamps: number[]
  /** Set when the respawn-loop guard has tripped. Manual intervention
   *  needed to clear via `stopAgent` + `startAgent` (or daemon restart). */
  respawnLoopTripped: boolean
  stopRequested: boolean
  cooldownTimer: unknown | null
  stopFailureActive: boolean
  /** Set once the agent's home moved to another machine; it never starts here again. */
  displacedReason: string | null
  idleTimer: unknown | null
  idleUnloading: boolean
  idleUnloadPromise: Promise<void> | null
}

function startOfHour(ms: number): number {
  return ms - 60 * 60 * 1000
}

/**
 * Respawn-loop guard: refuse `restartAgent` if we've already orchestrated
 * RESPAWN_GUARD_MAX_RESTARTS in the past RESPAWN_GUARD_WINDOW_MS.
 *
 * Calibrated for the 2026-05-11 BB sense incident: a misconfigured probe
 * was triggering `restartAgent` every ~60s for hours. Five restarts in
 * 10 minutes is well above the rate of legitimate operational restarts
 * (a single human-initiated `ouro down && ouro up` produces one) and well
 * below the rate of a death spiral (60/hr ⇒ 10/10min).
 */
export const RESPAWN_GUARD_MAX_RESTARTS = 5
export const RESPAWN_GUARD_WINDOW_MS = 10 * 60_000
const MAX_PENDING_IPC_MESSAGES = 20
export const PRIVATE_RUNTIME_DISPATCH_ACK_TIMEOUT_MS = 8 * 60_000

/** The worker hasn't answered in time and may still be at work. Any other dispatch error means the turn is over. */
export class PrivateRuntimeDispatchTimeoutError extends Error {
  /** Settles once the turn is over: true if it ended well, false if it failed, was cancelled or lost its worker. */
  constructor(message: string, readonly over: Promise<boolean>) {
    super(message)
  }
}

export class DaemonProcessManager {
  private readonly agents = new Map<string, AgentRuntimeState>()
  /** `stopAll()` is terminal for a manager instance. Once set, it fences
   *  detached restart/start continuations until the owning daemon exits. */
  private shutdownRequested = false
  private readonly maxRestartsPerHour: number
  private readonly stabilityThresholdMs: number
  private readonly initialBackoffMs: number
  private readonly maxBackoffMs: number
  private readonly spawnFn: (command: string, args: string[], options: Record<string, unknown>) => ChildProcess
  private readonly listProcessesFn: () => ProcessRow[]
  private readonly killProcessFn: (pid: number, signal: NodeJS.Signals) => void
  private readonly reapGraceMs: number
  private readonly now: () => number
  private readonly setTimeoutFn: (cb: () => void, delay: number) => unknown
  private readonly clearTimeoutFn: (timer: unknown) => void
  private readonly cooldownRecoveryMs: number
  private readonly startupStaleAfterMs: number
  private readonly stopTimeoutMs: number
  private readonly killTimeoutMs: number
  private readonly workerMaxOldSpaceMb: number | null
  private readonly workerIdleMs: number | null
  private readonly existsSyncFn: ((p: string) => boolean) | null
  private readonly configCheckFn: ((agent: string) => { ok: boolean; error?: string; fix?: string; skip?: boolean } | Promise<{ ok: boolean; error?: string; fix?: string; skip?: boolean }>) | null
  private readonly statusWriterFn: (text: string) => void
  private readonly onSnapshotChangeFn: ((snapshot: DaemonAgentSnapshot) => void) | null

  /**
   * Notify the snapshot-change observer (if registered). Swallows any
   * errors from the observer so process lifecycle code never fails
   * because the observer threw.
   */
  private notifySnapshotChange(snapshot: DaemonAgentSnapshot): void {
    if (!this.onSnapshotChangeFn) return
    try {
      this.onSnapshotChangeFn(snapshot)
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.snapshot_change_observer_error",
        message: "snapshot-change observer threw",
        meta: {
          agent: snapshot.name,
          error: error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error),
        },
      })
    }
  }

  private writeStatus(agent: string, text: string): void {
    try {
      this.statusWriterFn(text)
    } catch (error) {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.status_writer_error",
        message: "daemon status writer threw",
        meta: {
          agent,
          error: error instanceof Error ? error.message : String(error),
        },
      })
    }
  }

  private currentTimeMs(): number {
    const value = this.now()
    return Number.isFinite(value) ? value : Date.now()
  }

  private isStartAttemptCurrent(state: AgentRuntimeState, attemptId: number): boolean {
    return state.startAttemptId === attemptId
  }

  private markConfigCheckFailed(
    state: AgentRuntimeState,
    errorReason: string,
    fixHint: string | null,
  ): void {
    const agent = state.config.name
    state.snapshot.status = "crashed"
    state.snapshot.errorReason = errorReason
    state.snapshot.fixHint = fixHint
    emitNervesEvent({
      level: "error",
      component: "daemon",
      event: "daemon.agent_config_invalid",
      message: errorReason,
      meta: { agent, fix: fixHint },
    })
    this.writeStatus(agent,
      `[daemon] ${agent}: ${errorReason}\n` +
      (fixHint ? `  Fix: ${fixHint}\n` : ""),
    )
    this.notifySnapshotChange(state.snapshot)
  }

  constructor(options: DaemonProcessManagerOptions) {
    this.maxRestartsPerHour = options.maxRestartsPerHour ?? 10
    this.stabilityThresholdMs = options.stabilityThresholdMs ?? 60_000
    this.initialBackoffMs = options.initialBackoffMs ?? 1_000
    this.maxBackoffMs = options.maxBackoffMs ?? 60_000
    this.cooldownRecoveryMs = options.cooldownRecoveryMs ?? 5 * 60 * 1_000
    this.startupStaleAfterMs = options.startupStaleAfterMs ?? 45_000
    this.stopTimeoutMs = options.stopTimeoutMs ?? 4_000
    this.killTimeoutMs = options.killTimeoutMs ?? 2_000
    if (options.workerMaxOldSpaceMb === null) {
      this.workerMaxOldSpaceMb = null
    } else if (typeof options.workerMaxOldSpaceMb === "number" && Number.isInteger(options.workerMaxOldSpaceMb) && options.workerMaxOldSpaceMb > 0) {
      this.workerMaxOldSpaceMb = options.workerMaxOldSpaceMb
    } else {
      const execArgvCap = parseMaxOldSpaceMb(options.daemonExecArgv ?? process.execArgv)
      this.workerMaxOldSpaceMb = execArgvCap ?? parseMaxOldSpaceMbFromNodeOptions(
        "daemonNodeOptions" in options ? options.daemonNodeOptions : process.env.NODE_OPTIONS,
      )
    }
    this.workerIdleMs = typeof options.workerIdleMs === "number" && Number.isFinite(options.workerIdleMs) && options.workerIdleMs > 0
      ? options.workerIdleMs
      : null
    this.spawnFn = options.spawn ?? ((command, args, spawnOptions) => nodeSpawn(command, args, spawnOptions))
    this.listProcessesFn = options.listProcesses ?? (options.spawn ? () => [] : listProcesses)
    this.killProcessFn = options.killProcess ?? (options.spawn ? () => {} : sendSignal)
    this.reapGraceMs = options.reapGraceMs ?? 1_000
    this.now = options.now ?? (() => Date.now())
    this.setTimeoutFn = options.setTimeoutFn ?? ((cb, delay) => setTimeout(cb, delay))
    this.clearTimeoutFn = options.clearTimeoutFn ?? ((timer) => clearTimeout(timer as NodeJS.Timeout))
    this.existsSyncFn = options.existsSync ?? null
    this.configCheckFn = options.configCheck ?? null
    this.statusWriterFn = options.statusWriter ?? ((text) => {
      process.stderr.write(text)
    })
    this.onSnapshotChangeFn = options.onSnapshotChange ?? null

    for (const agent of options.agents) {
      this.agents.set(agent.name, {
        config: agent,
        process: null,
        startInFlight: false,
        startAttemptedAtMs: null,
        startAttemptId: 0,
        pendingIpcMessages: [],
        pendingDispatches: new Map(),
        lateDispatches: new Map(),
        restartTimer: null,
        crashTimestamps: [],
        orchestratedRestartTimestamps: [],
        respawnLoopTripped: false,
        stopRequested: false,
        cooldownTimer: null,
        stopFailureActive: false,
        displacedReason: null,
        idleTimer: null,
        idleUnloading: false,
        inProcess: false,
        idleUnloadPromise: null,
        snapshot: {
          name: agent.name,
          channel: agent.channel,
          autoStart: agent.autoStart,
          status: "stopped",
          pid: null,
          restartCount: 0,
          startedAt: null,
          lastCrashAt: null,
          backoffMs: this.initialBackoffMs,
          lastExitCode: null,
          lastSignal: null,
          errorReason: null,
          fixHint: null,
        },
      })
    }
  }

  async startAutoStartAgents(): Promise<void> {
    for (const state of this.agents.values()) {
      if (state.config.autoStart) {
        await this.startAgent(state.config.name)
      }
    }
  }

  triggerAutoStartAgents(): void {
    for (const state of this.agents.values()) {
      if (!state.config.autoStart) continue
      void this.startAgent(state.config.name)
    }
  }

  async startAgent(agent: string, options: DaemonAgentStartOptions = {}): Promise<void> {
    const state = this.requireAgent(agent)
    if (state.idleUnloadPromise) {
      await state.idleUnloadPromise
    }
    if (this.shutdownRequested) return
    if (state.displacedReason !== null) return
    if (state.process) {
      this.armIdleTimer(state)
      return
    }
    if (state.startInFlight) return

    const attemptId = state.startAttemptId + 1
    state.startAttemptId = attemptId
    state.startInFlight = true
    state.startAttemptedAtMs = this.currentTimeMs()
    try {
      this.clearRestartTimer(state)
      this.clearCooldownTimer(state)
      this.clearIdleTimer(state)
      state.stopRequested = false
      delete state.snapshot.idleUnloaded
      state.snapshot.status = "starting"

      if (this.configCheckFn && options.skipConfigCheck !== true) {
        let result: { ok: boolean; error?: string; fix?: string; skip?: boolean }
        try {
          result = await this.configCheckFn(agent)
        } catch (error) {
          // Handled below like a failed check, once it is known that this start is still the current one and still wanted.
          result = {
            ok: false,
            error: `agent config validation threw: ${error instanceof Error ? error.message : String(error)}`,
            fix: "Run 'ouro doctor' for diagnostics, then retry 'ouro up'.",
          }
        }
        if (!this.isStartAttemptCurrent(state, attemptId)) return
        if (state.stopRequested) {
          state.snapshot.status = "stopped"
          state.snapshot.pid = null
          this.notifySnapshotChange(state.snapshot)
          return
        }
        if (result.skip) {
          state.snapshot.status = "stopped"
          state.snapshot.errorReason = null
          state.snapshot.fixHint = null
          emitNervesEvent({
            component: "daemon",
            event: "daemon.agent_config_skipped",
            message: result.error ?? "agent start skipped by config check",
            meta: { agent, fix: result.fix ?? null },
          })
          this.notifySnapshotChange(state.snapshot)
          return
        }
        if (!result.ok) {
          this.markConfigCheckFailed(
            state,
            result.error ?? "agent config validation failed",
            result.fix ?? null,
          )
          return
        }
        /* v8 ignore next -- defensive duplicate stale-start guard before spawn preparation @preserve */
        if (!this.isStartAttemptCurrent(state, attemptId)) return
        // Config check passed — clear any prior error so the pulse stops
        // reporting the broken state. This is the recovery path: the user
        // fixed their secrets/config, the next startAgent attempt sees a
        // valid config, and the pulse goes quiet.
        state.snapshot.errorReason = null
        state.snapshot.fixHint = null
      }
      if (options.skipConfigCheck === true) {
        state.snapshot.errorReason = null
        state.snapshot.fixHint = null
      }

      const runCwd = getRepoRoot()
      const entryScript = path.join(getRepoRoot(), "dist", state.config.entry)

      if (this.existsSyncFn && !this.existsSyncFn(entryScript)) {
        state.snapshot.status = "crashed"
        emitNervesEvent({
          level: "error",
          component: "daemon",
          event: "daemon.agent_entry_missing",
          message: "agent entry script does not exist — cannot spawn. Run 'ouro daemon install' from the correct location.",
          meta: { agent, entryScript },
        })
        this.notifySnapshotChange(state.snapshot)
        return
      }

      /* v8 ignore next -- defensive duplicate stale-start guard immediately before spawn @preserve */
      if (!this.isStartAttemptCurrent(state, attemptId)) return
      if (state.stopRequested) {
        state.snapshot.status = "stopped"
        state.snapshot.pid = null
        this.notifySnapshotChange(state.snapshot)
        return
      }

      let child: ChildProcess
      let bootstrap: RuntimeCredentialBootstrap | null
      try {
        const agentArgs = state.config.getArgs?.() ?? state.config.args ?? []
        const childEnv = state.config.env ? { ...process.env, ...state.config.env } : process.env
        const childNodeOptionsCap = parseMaxOldSpaceMbFromNodeOptions(childEnv.NODE_OPTIONS)
        const nodeArgs = this.workerMaxOldSpaceMb !== null && childNodeOptionsCap !== this.workerMaxOldSpaceMb
          ? [`--max-old-space-size=${this.workerMaxOldSpaceMb}`]
          : []
        const args = [...nodeArgs, entryScript, "--agent", state.config.agentArg ?? agent, ...agentArgs]
        const inside = state.config.startInProcess?.() ?? null
        state.inProcess = inside !== null
        if (inside) {
          bootstrap = null
          child = inside
        } else {
          bootstrap = state.config.getRuntimeCredentialBootstrap?.() ?? null
          child = this.spawnFn("node", args, {
            cwd: runCwd,
            env: childEnv,
            stdio: ["ignore", "ignore", "ignore", "ipc"],
          })
        }
      } catch (error) {
        state.snapshot.status = "crashed"
        state.snapshot.errorReason = `agent process could not be spawned: ${error instanceof Error ? error.message : String(error)}`
        emitNervesEvent({ level: "error", component: "daemon", event: "daemon.agent_spawn_failed", message: "managed agent process could not be spawned", meta: { agent, error: state.snapshot.errorReason } })
        this.notifySnapshotChange(state.snapshot)
        return
      }
      if (!this.isStartAttemptCurrent(state, attemptId)) {
        try {
          child.kill("SIGTERM")
        } catch {
          emitNervesEvent({
            level: "warn",
            component: "daemon",
            event: "daemon.agent_stop_error",
            message: "failed to stop stale managed agent startup",
            meta: { agent },
          })
        }
        return
      }
      state.process = child
      state.snapshot.status = "running"
      state.snapshot.pid = child.pid ?? null
      state.snapshot.startedAt = new Date(this.currentTimeMs()).toISOString()
      child.on("message", (message: unknown) => {
        if (!message || typeof message !== "object") return
        const result = message as { type?: unknown; dispatchId?: unknown; ok?: unknown; error?: unknown; reason?: unknown }
        // Taken from a child that is already gone too: its last words can arrive after its exit.
        if (result.type === EXIT_REASON_MESSAGE && typeof result.reason === "string") {
          // Redacted here because the terminal log, which is a container's only log, prints what it is given.
          const reason = redactString(result.reason)
          emitNervesEvent({ level: "error", component: "daemon", event: "daemon.agent_exit_reason", message: `${agent} stopped because of an error: ${reason}`, meta: { error: reason, agent, pid: child.pid } })
          return
        }
        if (state.process !== child) return
        if (result.type !== "ouro.privateRuntimeDispatchResult" || typeof result.dispatchId !== "string") return
        const over = state.lateDispatches.get(result.dispatchId)
        if (over) {
          state.lateDispatches.delete(result.dispatchId)
          over(result.ok === true)
          return
        }
        const pending = state.pendingDispatches.get(result.dispatchId)
        if (!pending || pending.child !== child) return
        state.pendingDispatches.delete(result.dispatchId)
        this.clearTimeoutFn(pending.timer)
        this.armIdleTimer(state)
        if (result.ok === true) pending.resolve()
        else pending.reject(new Error(typeof result.error === "string" && result.error.trim() ? result.error.slice(0, 1_000) : "private-runtime dispatch failed"))
      })
      child.once("disconnect", () => {
        if (state.process !== child) return
        this.rejectPendingDispatchesForChild(state, child, new Error(`Managed agent '${agent}' disconnected before acknowledged dispatch completed.`))
      })

      if (bootstrap) {
        const message: RuntimeCredentialBootstrapMessage = {
          type: "ouro.runtimeCredentialBootstrap",
          agentName: bootstrap.agentName,
        }
        if (bootstrap.runtimeConfig) message.runtimeConfig = bootstrap.runtimeConfig
        if (bootstrap.machineRuntimeConfig) message.machineRuntimeConfig = bootstrap.machineRuntimeConfig
        if (bootstrap.machineId) message.machineId = bootstrap.machineId
        if (bootstrap.providerCredentialRecords) message.providerCredentialRecords = bootstrap.providerCredentialRecords
        if (bootstrap.absent) message.absent = bootstrap.absent
        try {
          child.send?.(message)
          emitNervesEvent({
            component: "daemon",
            event: "daemon.agent_runtime_credentials_bootstrap_sent",
            message: "sent runtime credential bootstrap to managed agent process",
            meta: {
              agent,
              runtimeConfig: !!bootstrap.runtimeConfig,
              machineRuntimeConfig: !!bootstrap.machineRuntimeConfig,
              providerCredentialRecords: bootstrap.providerCredentialRecords?.length ?? 0,
              absent: bootstrap.absent ?? [],
            },
          })
        } catch (error) {
          emitNervesEvent({
            level: "warn",
            component: "daemon",
            event: "daemon.agent_ipc_send_error",
            message: "failed to send runtime credential bootstrap to managed agent process",
            meta: { agent, error: error instanceof Error ? error.message : String(error) },
          })
        }
      }

      const pendingIpcMessages = state.pendingIpcMessages.splice(0)
      for (const pendingMessage of pendingIpcMessages) {
        const { message, dispatchId } = pendingMessage
        if (dispatchId) {
          const pending = state.pendingDispatches.get(dispatchId)
          if (!pending) continue
          pending.child = child
          this.sendAcknowledgedMessage(state, child, dispatchId, message)
          continue
        }
        try {
          child.send?.(message)
          emitNervesEvent({
            component: "daemon",
            event: "daemon.agent_pending_ipc_flushed",
            message: "flushed pending IPC message to managed agent",
            meta: { agent },
          })
        } catch (error) {
          emitNervesEvent({
            level: "warn",
            component: "daemon",
            event: "daemon.agent_ipc_send_error",
            message: "failed to flush pending IPC message to managed agent",
            meta: { agent, error: error instanceof Error ? error.message : String(error) },
          })
        }
      }

      emitNervesEvent({
        component: "daemon",
        event: "daemon.agent_started",
        message: "daemon started managed agent process",
        meta: {
          agent,
          pid: child.pid ?? null,
          ...(state.inProcess ? { inProcess: true } : {}),
          cwd: runCwd,
          ...(this.workerMaxOldSpaceMb !== null ? { maxOldSpaceMb: this.workerMaxOldSpaceMb } : {}),
        },
      })
      this.notifySnapshotChange(state.snapshot)

      child.on("error", (err) => {
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.agent_process_error",
          message: "managed agent process emitted error",
          meta: { agent, error: err.message },
        })
        // A child that never got a pid never ran, and Node sends no exit for it.
        if (child.pid === undefined) this.onExit(state, child, null, null)
      })

      child.once("exit", (code, signal) => {
        this.onExit(state, child, code, signal)
      })
    } finally {
      if (this.isStartAttemptCurrent(state, attemptId)) {
        state.startInFlight = false
        state.startAttemptedAtMs = null
        if (!state.process) {
          this.rejectPendingDispatchesForChild(state, null, new Error(`Managed agent '${agent}' startup ended before acknowledged dispatch completed.`))
          // "crashed" always has a retry coming, whether the worker exited or never got to run.
          if (state.snapshot.status === "crashed" && state.config.autoStart !== false && !this.shutdownRequested) this.scheduleCooldownRecovery(state)
        } else {
          this.armIdleTimer(state)
        }
      }
    }
  }

  async stopAgent(agent: string): Promise<void> {
    const state = this.requireAgent(agent)
    this.clearRestartTimer(state)
    this.clearCooldownTimer(state)
    this.clearIdleTimer(state)
    state.stopRequested = true
    if (!state.idleUnloading) {
      delete state.snapshot.idleUnloaded
    }
    for (const [dispatchId] of state.pendingDispatches) {
      this.rejectPendingDispatch(state, dispatchId, new Error(`Managed agent '${agent}' stopped before acknowledged dispatch completed.`))
    }
    state.pendingIpcMessages = []
    // NOTE: do not touch state.respawnLoopTripped / orchestratedRestartTimestamps
    // here. restartAgent calls stopAgent internally; clearing the guard here
    // would reset the window every cycle and defeat the loop-detection. The
    // guard self-clears when timestamps age out of the window (handled inside
    // restartAgent at the prune step).

    if (!state.process) {
      state.snapshot.status = "stopped"
      state.snapshot.pid = null
      this.notifySnapshotChange(state.snapshot)
      return
    }

    const child = state.process
    const childPid = child.pid ?? null
    const childPidLabel = childPid === null ? "unknown" : String(childPid)
    // Set when what the worker started is being reaped: the stop is not over until its SIGKILL pass has run, so a
    // daemon that exits right after stopping, or a replacement starting at once, never races what is left.
    let reaping: Promise<void> | null = null
    try {
      await this.signalWorkerToStop(agent, state, child, childPid, childPidLabel, (pass) => { reaping = pass })
    } finally {
      if (reaping) await reaping
    }
  }

  private signalWorkerToStop(
    agent: string,
    state: AgentRuntimeState,
    child: ChildProcess,
    childPid: number | null,
    childPidLabel: string,
    onReaping: (pass: Promise<void>) => void,
  ): Promise<void> {
    return new Promise<void>((resolve, reject) => {
      let settled = false
      let timeout: unknown | null = null
      const finish = (error?: Error): void => {
        /* v8 ignore next -- defensive idempotence if an injected timer fires after cancellation @preserve */
        if (settled) return
        settled = true
        child.removeListener("exit", onExit)
        if (timeout !== null) this.clearTimeoutFn(timeout)
        if (error) reject(error)
        else resolve()
      }
      const onExit = (): void => finish()
      child.once("exit", onExit)

      let signalAccepted = false
      try {
        signalAccepted = child.kill("SIGTERM")
      } catch {
        const errorReason = "failed to send SIGTERM to managed agent; worker remains tracked"
        state.stopFailureActive = true
        state.snapshot.errorReason = errorReason
        state.snapshot.fixHint = `Inspect managed worker PID ${childPidLabel} before retrying the stop or restart.`
        emitNervesEvent({
          level: "error",
          component: "daemon",
          event: "daemon.agent_stop_error",
          message: errorReason,
          meta: { agent, pid: childPid },
        })
        this.notifySnapshotChange(state.snapshot)
        finish(new Error(errorReason))
        return
      }

      if (!signalAccepted) {
        const errorReason = "managed agent rejected SIGTERM; worker remains tracked"
        state.stopFailureActive = true
        state.snapshot.errorReason = errorReason
        state.snapshot.fixHint = `Inspect managed worker PID ${childPidLabel} before retrying the stop or restart.`
        emitNervesEvent({
          level: "error",
          component: "daemon",
          event: "daemon.agent_stop_error",
          message: errorReason,
          meta: { agent, pid: childPid },
        })
        this.notifySnapshotChange(state.snapshot)
        finish(new Error(errorReason))
        return
      }

      if (settled) return
      const reportStopFailure = (errorReason: string, fixHint: string, killed: boolean): void => {
        state.stopFailureActive = true
        state.snapshot.errorReason = errorReason
        state.snapshot.fixHint = fixHint
        emitNervesEvent({
          level: "error",
          component: "daemon",
          event: "daemon.agent_stop_timeout",
          message: errorReason,
          meta: { agent, pid: childPid, timeoutMs: this.stopTimeoutMs, killed, ...(killed ? { killTimeoutMs: this.killTimeoutMs } : {}) },
        })
        this.notifySnapshotChange(state.snapshot)
        finish(new Error(errorReason))
      }
      timeout = this.setTimeoutFn(() => {
        if (settled) return
        // A worker stuck past its own shutdown grace (a turn that never ends, a blocked event loop) would otherwise
        // stay alive with no replacement. SIGKILL ends it; the replacement replays whatever it left pending.
        // Read what the worker started before it dies: once it is gone its children belong to launchd, and sync's
        // detached git groups (with their ssh) would outlive it.
        const tree = childPid === null ? null : processTreeTargets(childPid, this.listProcessesFn())
        let killAccepted = false
        try {
          killAccepted = child.kill("SIGKILL")
        } catch {
          killAccepted = false
        }
        if (killAccepted && tree) {
          // SIGTERM first: a child that relays signals (sudo, to the ssh it runs) can only pass that one on. Whatever
          // is still there after the grace gets SIGKILL.
          const reaped = killProcessTree(tree, childPid!, this.killProcessFn, "SIGTERM")
          if (reaped.groups + reaped.processes > 0) {
            emitNervesEvent({
              level: "warn",
              component: "daemon",
              event: "daemon.agent_stop_reaped_children",
              message: "sent SIGTERM to what the stuck worker started, and SIGKILL after a grace, so none of it outlives the worker",
              meta: { agent, pid: childPid, groups: reaped.groups, processes: reaped.processes, graceMs: this.reapGraceMs },
            })
            onReaping(new Promise<void>((done) => {
              this.setTimeoutFn(() => {
                // Only what is still the worker's: a pid or group freed since the first read may belong to anyone.
                killProcessTree(targetsStillInTree(tree, this.listProcessesFn()), childPid!, this.killProcessFn, "SIGKILL")
                done()
              }, this.reapGraceMs)
            }))
          }
        }
        emitNervesEvent({
          level: "warn",
          component: "daemon",
          event: "daemon.agent_stop_escalated",
          message: killAccepted
            ? "managed agent ignored SIGTERM past the stop timeout; sent SIGKILL"
            : "managed agent ignored SIGTERM past the stop timeout; SIGKILL could not be sent",
          meta: { agent, pid: childPid, timeoutMs: this.stopTimeoutMs, killAccepted },
        })
        if (settled) return
        if (!killAccepted) {
          reportStopFailure(
            `managed agent did not exit within ${this.stopTimeoutMs}ms and SIGKILL could not be sent; replacement was not started`,
            `Inspect managed worker PID ${childPidLabel}; retry only after that worker has exited.`,
            false,
          )
          return
        }
        timeout = this.setTimeoutFn(() => {
          // A busy daemon runs due timers before it reads child exits, so an exit may already be waiting. Look once
          // more after that I/O has been read, so a worker that did die is not reported as stuck.
          setImmediate(() => {
            if (settled) return
            reportStopFailure(
              `managed agent did not exit within ${this.stopTimeoutMs}ms, nor ${this.killTimeoutMs}ms after SIGKILL; replacement was not started`,
              `Inspect managed worker PID ${childPidLabel}; retry only after that worker has exited.`,
              true,
            )
          })
        }, this.killTimeoutMs)
      }, this.stopTimeoutMs)
    })
  }

  /**
   * Stop an agent whose home moved to another machine and keep it stopped:
   * it is parked (health checks no longer restart it) and no later start,
   * wake or restart runs it again in this daemon. `ouro up` replaces the
   * daemon with one that does not manage it at all.
   */
  async displaceAgent(agent: string, reason: string): Promise<void> {
    const state = this.requireAgent(agent)
    if (state.displacedReason !== null) return
    state.displacedReason = reason
    state.snapshot.autoStart = false
    state.snapshot.errorReason = reason
    state.snapshot.fixHint = "Run 'ouro up' on this machine to stop managing it, or 'ouro move <agent> here' to take it back."
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.agent_displaced",
      message: "stopping agent homed on another machine",
      meta: { agent, reason },
    })
    this.notifySnapshotChange(state.snapshot)
    await this.stopAgent(agent)
  }

  async restartAgent(agent: string, options: DaemonAgentStartOptions = {}): Promise<void> {
    const state = this.requireAgent(agent)
    if (this.shutdownRequested) return

    // Respawn-loop guard: prune timestamps outside the window, then check
    // whether we've already restarted this agent too many times in it.
    const now = this.now()
    const windowStart = now - RESPAWN_GUARD_WINDOW_MS
    state.orchestratedRestartTimestamps = state.orchestratedRestartTimestamps.filter(
      (ts) => ts >= windowStart,
    )

    // If the window is now empty, the trip naturally self-clears. That means
    // after RESPAWN_GUARD_WINDOW_MS of no restart attempts, the daemon is
    // willing to try again (e.g. for a fresh health probe failure that has
    // nothing to do with the original loop).
    if (state.respawnLoopTripped && state.orchestratedRestartTimestamps.length === 0) {
      state.respawnLoopTripped = false
      state.snapshot.errorReason = null
      state.snapshot.fixHint = null
      emitNervesEvent({
        component: "daemon",
        event: "daemon.agent_respawn_loop_cleared",
        message: "respawn-loop guard cleared by window-aging",
        meta: { agent, windowMs: RESPAWN_GUARD_WINDOW_MS },
      })
      this.notifySnapshotChange(state.snapshot)
    }

    if (state.respawnLoopTripped) {
      emitNervesEvent({
        level: "error",
        component: "daemon",
        event: "daemon.agent_respawn_loop_blocked",
        message: "refused agent restart — respawn-loop guard tripped; manual intervention required",
        meta: {
          agent,
          recentRestartCount: state.orchestratedRestartTimestamps.length,
          windowMs: RESPAWN_GUARD_WINDOW_MS,
        },
      })
      return
    }

    if (state.orchestratedRestartTimestamps.length >= RESPAWN_GUARD_MAX_RESTARTS) {
      state.respawnLoopTripped = true
      state.snapshot.errorReason = `respawn loop detected: ${RESPAWN_GUARD_MAX_RESTARTS}+ restarts in ${Math.round(RESPAWN_GUARD_WINDOW_MS / 60_000)}min — refusing further restarts`
      state.snapshot.fixHint = "investigate the root cause then run `ouro up` to resume"
      emitNervesEvent({
        level: "error",
        component: "daemon",
        event: "daemon.agent_respawn_loop_tripped",
        message: "respawn-loop guard tripped; further restarts blocked",
        meta: {
          agent,
          restartCount: state.orchestratedRestartTimestamps.length,
          windowMs: RESPAWN_GUARD_WINDOW_MS,
          maxRestarts: RESPAWN_GUARD_MAX_RESTARTS,
        },
      })
      this.notifySnapshotChange(state.snapshot)
      return
    }

    state.orchestratedRestartTimestamps.push(now)

    if (state.startInFlight && !state.process) {
      const startedAt = state.startAttemptedAtMs
      /* v8 ignore next -- defensive: startInFlight always records a start timestamp @preserve */
      const elapsedMs = startedAt === null ? 0 : this.currentTimeMs() - startedAt
      if (elapsedMs < this.startupStaleAfterMs) {
        emitNervesEvent({
          component: "daemon",
          event: "daemon.agent_restart_deferred",
          message: "managed agent restart skipped while startup is already in flight",
          meta: { agent, elapsedMs, startupStaleAfterMs: this.startupStaleAfterMs },
        })
        return
      }
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.agent_startup_stale_recovered",
        message: "managed agent startup was stale; clearing the pending attempt before restart",
        meta: { agent, elapsedMs, startupStaleAfterMs: this.startupStaleAfterMs },
      })
      state.startAttemptId += 1
      state.startInFlight = false
      state.startAttemptedAtMs = null
    }
    await state.config.refreshRuntimeCredentials?.()
    await this.stopAgent(agent)
    await this.startAgent(agent, options)
  }

  async stopAll(): Promise<void> {
    this.shutdownRequested = true
    const states = [...this.agents.values()]
    const results = await Promise.allSettled(
      states.map((state) => this.stopAgent(state.config.name)),
    )
    const failures = results.flatMap((result, index) =>
      result.status === "rejected"
        ? [{ agent: states[index]!.config.name, reason: result.reason }]
        : [],
    )
    if (failures.length > 0) {
      throw new AggregateError(
        failures.map((failure) => failure.reason),
        `failed to stop ${failures.length} managed worker(s): ${failures.map((failure) => failure.agent).join(", ")}`,
      )
    }
  }

  resetAgentFailureState(agent: string): void {
    const state = this.requireAgent(agent)
    this.clearRestartTimer(state)
    this.clearCooldownTimer(state)
    state.crashTimestamps = []
    state.respawnLoopTripped = false
    state.orchestratedRestartTimestamps = []
    state.snapshot.errorReason = null
    state.snapshot.fixHint = null
    this.notifySnapshotChange(state.snapshot)
  }

  sendToAgent(agent: string, message: Record<string, unknown>): void {
    const state = this.requireAgent(agent)
    if (!state.process) {
      if (state.startInFlight) {
        if (state.pendingIpcMessages.length >= MAX_PENDING_IPC_MESSAGES) {
          const evicted = state.pendingIpcMessages.shift()
          if (evicted?.dispatchId) this.rejectPendingDispatch(state, evicted.dispatchId, new Error(`Managed agent '${agent}' startup IPC queue evicted acknowledged dispatch.`))
        }
        state.pendingIpcMessages.push({ message })
        emitNervesEvent({
          component: "daemon",
          event: "daemon.agent_ipc_queued_during_startup",
          message: "queued IPC message while managed agent startup is in flight",
          meta: { agent, queuedCount: state.pendingIpcMessages.length },
        })
      }
      return
    }
    try {
      this.armIdleTimer(state)
      state.process.send(message)
    } catch {
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.agent_ipc_send_error",
        message: "failed to send IPC message to managed agent",
        meta: { agent },
      })
    }
  }

  dispatchToAgent(agent: string, message: Record<string, unknown>, options: { timeoutMs?: number } = {}): Promise<void> {
    const state = this.requireAgent(agent)
    const dispatchId = randomUUID()
    const timeoutMs = options.timeoutMs ?? PRIVATE_RUNTIME_DISPATCH_ACK_TIMEOUT_MS
    return new Promise<void>((resolve, reject) => {
      const timer = this.setTimeoutFn(() => {
        const pending = state.pendingDispatches.get(dispatchId)
        if (!pending) return
        state.pendingDispatches.delete(dispatchId)
        this.armIdleTimer(state)
        const over = pending.child === null
          ? Promise.resolve(false) // it was never sent
          : new Promise<boolean>((resolveOver) => state.lateDispatches.set(dispatchId, resolveOver))
        if (pending.child && state.process === pending.child) {
          try { pending.child.send?.({ type: "ouro.privateRuntimeDispatchCancel", dispatchId }) } catch { /* cancellation is best effort */ }
        }
        reject(new PrivateRuntimeDispatchTimeoutError(`Private-runtime dispatch timed out after ${timeoutMs}ms.`, over))
      }, timeoutMs)
      const child = state.process?.connected === false ? null : state.process
      state.pendingDispatches.set(dispatchId, { child, timer, resolve, reject })
      if (child) {
        this.clearIdleTimer(state)
        this.sendAcknowledgedMessage(state, child, dispatchId, message)
        return
      }
      if (state.startInFlight) {
        if (state.pendingIpcMessages.length >= MAX_PENDING_IPC_MESSAGES) {
          const evicted = state.pendingIpcMessages.shift()
          if (evicted?.dispatchId) this.rejectPendingDispatch(state, evicted.dispatchId, new Error(`Managed agent '${agent}' startup IPC queue evicted acknowledged dispatch.`))
        }
        state.pendingIpcMessages.push({ message, dispatchId })
        return
      }
      this.rejectPendingDispatch(state, dispatchId, new Error(`Managed agent '${agent}' is unavailable for acknowledged dispatch.`))
    })
  }

  private rejectPendingDispatch(state: AgentRuntimeState, dispatchId: string, error: Error): void {
    const pending = state.pendingDispatches.get(dispatchId)
    if (!pending) return
    state.pendingDispatches.delete(dispatchId)
    this.clearTimeoutFn(pending.timer)
    this.armIdleTimer(state)
    pending.reject(error)
  }

  private rejectPendingDispatchesForChild(state: AgentRuntimeState, child: ChildProcess | null, error: Error): void {
    for (const [dispatchId, pending] of state.pendingDispatches) {
      if (pending.child === child) this.rejectPendingDispatch(state, dispatchId, error)
    }
    if (child === null) state.pendingIpcMessages = state.pendingIpcMessages.filter((pending) => pending.dispatchId === undefined)
  }

  private sendAcknowledgedMessage(state: AgentRuntimeState, child: ChildProcess, dispatchId: string, message: Record<string, unknown>): void {
    try {
      child.send?.({ ...message, dispatchId }, (error) => {
        if (!error) return
        const pending = state.pendingDispatches.get(dispatchId)
        if (!pending || pending.child !== child) return
        this.rejectPendingDispatch(state, dispatchId, error)
      })
    } catch (error) {
      this.rejectPendingDispatch(state, dispatchId, error instanceof Error ? error : new Error(String(error)))
    }
  }

  getAgentSnapshot(agent: string): DaemonAgentSnapshot | undefined {
    return this.agents.get(agent)?.snapshot
  }

  listAgentSnapshots(): DaemonAgentSnapshot[] {
    return [...this.agents.values()].map((state) => state.snapshot)
  }

  private onExit(state: AgentRuntimeState, child: ChildProcess, code: number | null, signal: NodeJS.Signals | null): void {
    /* v8 ignore next -- defensive: replacement cannot start before this child's one-shot exit listener drains @preserve */
    if (state.process !== child) return
    this.clearIdleTimer(state)
    this.rejectPendingDispatchesForChild(state, child, new Error(`Managed agent '${state.config.name}' exited before acknowledged dispatch completed.`))
    for (const over of state.lateDispatches.values()) over(false)
    state.lateDispatches.clear()
    state.process = null
    state.startInFlight = false
    state.startAttemptedAtMs = null
    const previousPid = state.snapshot.pid
    state.snapshot.pid = null
    state.snapshot.lastExitCode = code
    state.snapshot.lastSignal = signal
    if (state.stopFailureActive) {
      state.stopFailureActive = false
      state.snapshot.errorReason = null
      state.snapshot.fixHint = null
    }

    const unexpectedExit = !state.stopRequested
    const crashed = unexpectedExit && code !== 0
    const now = this.currentTimeMs()
    const startedAt = state.snapshot.startedAt ? Date.parse(state.snapshot.startedAt) : now
    const runDuration = Math.max(0, now - startedAt)

    emitNervesEvent({
      level: unexpectedExit ? "warn" : "info",
      component: "daemon",
      event: "daemon.agent_exit",
      message: "managed agent process exited",
      meta: { agent: state.config.name, code, signal, crashed, unexpectedExit, runDurationMs: runDuration },
    })

    if (runDuration >= this.stabilityThresholdMs) {
      state.snapshot.backoffMs = this.initialBackoffMs
    }

    if (!unexpectedExit) {
      state.snapshot.status = "stopped"
      if (state.idleUnloading && !this.shutdownRequested && state.displacedReason === null) {
        state.snapshot.idleUnloaded = true
        emitNervesEvent({
          component: "daemon",
          event: "daemon.agent_idle_unloaded",
          message: "unloaded idle managed agent worker to release memory",
          meta: { agent: state.config.name, pid: previousPid, idleMs: this.workerIdleMs },
        })
      }
      this.notifySnapshotChange(state.snapshot)
      return
    }

    if (crashed) {
      state.snapshot.lastCrashAt = new Date(now).toISOString()
    }
    if (state.config.autoStart === false) {
      state.snapshot.status = "stopped"
      state.snapshot.errorReason = "non-autostart worker exited unexpectedly; not respawning"
      state.snapshot.fixHint = "Start it explicitly after checking the exit cause."
      this.notifySnapshotChange(state.snapshot)
      return
    }

    // Restarts back off first. Too many exits in an hour, clean ones included, mean something the worker needs is broken.
    // That may be a config error or an outage that ends by itself, so the worker waits out the cooldown and gets one start,
    // for as long as it takes.
    state.crashTimestamps = state.crashTimestamps.filter((crashTs) => crashTs >= startOfHour(now))
    state.crashTimestamps.push(now)

    if (state.crashTimestamps.length > this.maxRestartsPerHour) {
      const cooldown = `${this.cooldownRecoveryMs / 60_000}m`
      state.snapshot.status = "crashed"
      state.snapshot.errorReason = `agent exceeded unexpected-exit restart limit (${this.maxRestartsPerHour}/hr); retrying every ${cooldown}`
      state.snapshot.fixHint = "Inspect daemon logs for why it exits; it comes back by itself once that clears."
      emitNervesEvent({
        level: "error",
        component: "daemon",
        event: "daemon.agent_restart_exhausted",
        message: `managed agent is marked crashed; one start every ${cooldown} until it stays up`,
        meta: { agent: state.config.name, maxRestartsPerHour: this.maxRestartsPerHour, runDurationMs: runDuration },
      })
      this.notifySnapshotChange(state.snapshot)
      this.scheduleCooldownRecovery(state)
      return
    }

    state.snapshot.status = "starting"
    state.snapshot.restartCount += 1
    const waitMs = state.snapshot.backoffMs
    state.snapshot.backoffMs = Math.min(state.snapshot.backoffMs * 2, this.maxBackoffMs)

    this.clearRestartTimer(state)
    state.restartTimer = this.setTimeoutFn(() => {
      void this.startAgent(state.config.name)
    }, waitMs)
    this.notifySnapshotChange(state.snapshot)
  }

  private clearRestartTimer(state: AgentRuntimeState): void {
    if (state.restartTimer === null) return
    this.clearTimeoutFn(state.restartTimer)
    state.restartTimer = null
  }

  private scheduleCooldownRecovery(state: AgentRuntimeState): void {
    this.clearCooldownTimer(state)
    state.cooldownTimer = this.setTimeoutFn(() => {
      state.cooldownTimer = null
      state.snapshot.backoffMs = this.initialBackoffMs
      state.snapshot.status = "starting"
      state.snapshot.restartCount += 1

      emitNervesEvent({
        component: "daemon",
        event: "daemon.agent_cooldown_recovery",
        message: "attempting cooldown recovery for managed agent",
        meta: { agent: state.config.name },
      })

      void this.startAgent(state.config.name)
    }, this.cooldownRecoveryMs)

    emitNervesEvent({
      component: "daemon",
      event: "daemon.agent_cooldown_scheduled",
      message: `scheduled cooldown recovery in ${this.cooldownRecoveryMs}ms`,
      meta: { agent: state.config.name, cooldownRecoveryMs: this.cooldownRecoveryMs },
    })
  }

  private clearCooldownTimer(state: AgentRuntimeState): void {
    if (state.cooldownTimer === null) return
    this.clearTimeoutFn(state.cooldownTimer)
    state.cooldownTimer = null
  }

  private clearIdleTimer(state: AgentRuntimeState): void {
    if (state.idleTimer === null) return
    this.clearTimeoutFn(state.idleTimer)
    state.idleTimer = null
  }

  private canIdleUnload(state: AgentRuntimeState): boolean {
    return this.workerIdleMs !== null
      && !state.inProcess
      && !this.shutdownRequested
      && !state.stopRequested
      && state.process !== null
      && !state.startInFlight
      && state.pendingDispatches.size === 0
      && state.pendingIpcMessages.length === 0
  }

  private armIdleTimer(state: AgentRuntimeState): void {
    this.clearIdleTimer(state)
    if (!this.canIdleUnload(state)) return
    const timer = this.setTimeoutFn(() => {
      state.idleTimer = null
      void this.unloadIdleAgent(state)
    }, this.workerIdleMs!)
    ;(timer as { unref?: () => void } | null)?.unref?.()
    state.idleTimer = timer
  }

  private async unloadIdleAgent(state: AgentRuntimeState): Promise<void> {
    /* v8 ignore next -- defensive: idle timer is cleared on stop, exit, and dispatch before it can fire @preserve */
    if (!this.canIdleUnload(state)) return
    const agent = state.config.name
    state.idleUnloading = true
    const unloadWork = (async () => {
      try {
        await this.stopAgent(agent)
      } catch {
        // stopAgent already recorded errorReason and emitted daemon.agent_stop_error/timeout.
      } finally {
        state.idleUnloading = false
        state.idleUnloadPromise = null
      }
    })()
    state.idleUnloadPromise = unloadWork
    await unloadWork
  }

  private requireAgent(agent: string): AgentRuntimeState {
    const state = this.agents.get(agent)
    if (!state) {
      throw new Error(`Unknown managed agent '${agent}'.`)
    }
    return state
  }
}
