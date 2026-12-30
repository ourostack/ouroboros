import { afterEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as net from "net"
import * as os from "os"
import * as path from "path"

const noopFsyncSync = vi.hoisted(() => () => undefined)
vi.mock("fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("fs")>()
  return { ...actual, default: { ...actual, fsyncSync: noopFsyncSync }, fsyncSync: noopFsyncSync }
})
vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>()
  return { ...actual, default: { ...actual, fsyncSync: noopFsyncSync }, fsyncSync: noopFsyncSync }
})

const mockEmitNervesEvent = vi.hoisted(() => vi.fn())
vi.mock("../../../nerves/runtime", () => ({
  emitNervesEvent: (...args: any[]) => mockEmitNervesEvent(...args),
}))

import { OuroDaemon, handleAgentSenseTurn, messageFromHabitPokeError, type DaemonCommand } from "../../../heart/daemon/daemon"
import { buildHabitPrivateWakeCommand } from "../../../heart/daemon/habit-private-wake"
import { readPrivateTurnLedger } from "../../../heart/private-runtime"
import { readHabitLastRun } from "../../../heart/habits/habit-runtime-state"
import { listHabitRunReceipts } from "../../../arc/flight-recorder"
import { claimExternalEvent, commitExternalEventDisposition, externalEventRecordPath, failExternalEventAttempt, listExternalEventStatus, prepareProductExternalEvents, readExternalEventRecord, reconcileExternalEvent, recordExternalEvent } from "../../../heart/external-events/router"
import { cacheProviderCredentialRecords, createProviderCredentialRecord, resetProviderCredentialCache } from "../../../heart/provider-credentials"
import { clearProviderReadinessCache, recordProviderLaneReadiness } from "../../../heart/provider-readiness-cache"
import * as providerBindingResolver from "../../../heart/provider-binding-resolver"
import { getMachineIdentityPath } from "../../../heart/machine-identity"
import { loadSampleProductNow, useSampleProduct } from "../../test-helpers/sample-product"

function tmpSocketPath(name: string): string {
  return path.join(os.tmpdir(), `${name}-${Date.now()}-${Math.random().toString(16).slice(2)}.sock`)
}

function createDeferred<T>(): { promise: Promise<T>; resolve: (value: T | PromiseLike<T>) => void } {
  let resolve!: (value: T | PromiseLike<T>) => void
  const promise = new Promise<T>((res) => {
    resolve = res
  })
  return { promise, resolve }
}

function sendRaw(socketPath: string, payload: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const client = net.createConnection(socketPath)
    let raw = ""
    client.on("connect", () => {
      client.write(payload)
      client.end()
    })
    client.on("data", (chunk) => {
      raw += chunk.toString("utf-8")
    })
    client.on("error", reject)
    client.on("end", () => resolve(raw))
  })
}

describe("daemon command plane branches", () => {
  // The habit is attested, so its cron poke needs the scheduler's proof; the tests that run it pass their own runner.
  useSampleProduct({ habits: { "house-health": { run: async () => ({ ok: true }), requiresSchedulerAttestation: true } } })
  const make = (
    socketPath: string,
    bundlesRoot?: string,
    options?: {
      onStopCommandComplete?: () => void
      privateRuntimePolicyDeps?: unknown
      externalEventRoot?: string | null
      privilegedEventSpoolRoot?: string
      privilegedEventScanner?: (options: { spoolRoot: string; eventRoot: string }) => { accepted: number; rejected: number; replayed: number }
      rsvpHabitRunner?: unknown
      nativeHabitRunner?: unknown
      nativeHabitMatch?: unknown
      schedulerFireVerifier?: unknown
      schedulerFireConsumer?: unknown
      orphanStartupDrain?: (socketPath: string) => Promise<void>
      socketAnswering?: (socketPath: string) => Promise<boolean>
      externalEventSourceReadiness?: (agent: string, source: string) => Promise<void>
      hasLocalAgentBundle?: (agent: string) => boolean
      useDefaultExternalEventSourceReadiness?: boolean
      stateRetention?: () => Promise<unknown>
      updaterAgentWatch?: (() => Promise<unknown>) | null
    },
  ) => {
    const processManager = {
      listAgentSnapshots: vi.fn(() => []),
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      startAgent: vi.fn(async () => undefined),
      resetAgentFailureState: vi.fn(),
      sendToAgent: vi.fn(),
    }

    const scheduler = {
      listJobs: vi.fn(() => []),
      listDegradedJobs: vi.fn(() => []),
      triggerJob: vi.fn(async (jobId: string) => ({ ok: true, message: `triggered ${jobId}` })),
      reconcile: vi.fn(async () => undefined),
      recordTaskRun: vi.fn(async (_agent: string, _taskId: string) => undefined),
    }

    const healthMonitor = {
      runChecks: vi.fn(async () => [{ name: "agent-processes", status: "ok" as const, message: "good" }]),
      getLastResults: vi.fn(() => []),
      stopPeriodicChecks: vi.fn(),
    }

    const router = {
      send: vi.fn(async () => ({ id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" })),
      pollInbox: vi.fn(() => [{ id: "m", from: "slugger", content: "hello", queuedAt: "x", priority: "normal" }]),
      peekInbox: vi.fn(() => [{ id: "msg-1", from: "ouro-cli", content: "hello from the operator", queuedAt: "2026-03-05T23:00:00.000Z", priority: "normal" }]),
    }

    const senseManager = {
      startAutoStartSenses: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listSenseRows: vi.fn(() => []),
      reviveSense: vi.fn(),
      shepherdStoppedProof: vi.fn(),
      quiesceShepherd: vi.fn(),
    }

    const daemon = new OuroDaemon({
      socketPath,
      processManager,
      scheduler,
      healthMonitor,
      router,
      bundlesRoot,
      senseManager,
      privateRuntimePolicyDeps: options?.privateRuntimePolicyDeps,
      rsvpHabitRunner: options?.rsvpHabitRunner,
      nativeHabitRunner: options?.nativeHabitRunner,
      nativeHabitMatch: options?.nativeHabitMatch,
      schedulerFireVerifier: options?.schedulerFireVerifier,
      schedulerFireConsumer: options?.schedulerFireConsumer,
      externalEventRoot: options?.externalEventRoot === null
        ? undefined
        : options?.externalEventRoot ?? `${socketPath}.external-events`,
      privilegedEventSpoolRoot: options?.privilegedEventSpoolRoot,
      privilegedEventScanner: options?.privilegedEventScanner,
      onStopCommandComplete: options?.onStopCommandComplete,
      orphanStartupDrain: options?.orphanStartupDrain,
      ...(options?.stateRetention ? { stateRetention: options.stateRetention } : {}),
      ...(options?.updaterAgentWatch !== undefined ? { updaterAgentWatch: options.updaterAgentWatch } : {}),
      ...(options?.socketAnswering ? { socketAnswering: options.socketAnswering } : {}),
      ...(!options?.useDefaultExternalEventSourceReadiness
        ? { externalEventSourceReadiness: options?.externalEventSourceReadiness ?? vi.fn(async () => undefined) }
        : {}),
      ...(options?.hasLocalAgentBundle ? { hasLocalAgentBundle: options.hasLocalAgentBundle } : {}),
    } as any)
    return { daemon, processManager, scheduler, healthMonitor, router, senseManager }
  }

  it("runs state retention 10 minutes after start, then daily, and stops with the daemon", async () => {
    const stateRetention = vi.fn(async () => { throw new Error("one bad pass") })
    const { daemon } = make(tmpSocketPath("state-retention"), undefined, { stateRetention })
    await daemon.start()
    try {
      const first = (daemon as any).stateRetentionTimer as NodeJS.Timeout & { _idleTimeout: number; _onTimeout(): void }
      expect(first._idleTimeout).toBe(10 * 60_000)
      expect(stateRetention).not.toHaveBeenCalled()
      first._onTimeout()
      await vi.waitFor(() => expect((daemon as any).stateRetentionTimer).not.toBe(first))
      expect(stateRetention).toHaveBeenCalledTimes(1)
      expect((daemon as any).stateRetentionTimer._idleTimeout).toBe(24 * 60 * 60_000)
    } finally {
      await daemon.stop()
    }
    expect((daemon as any).stateRetentionTimer).toBeNull()
  })

  it("checks the updater launch agent 5 minutes after start, then hourly, and stops with the daemon", async () => {
    const updaterAgentWatch = vi.fn(async () => { throw new Error("launchctl unavailable") })
    const { daemon } = make(tmpSocketPath("updater-watch"), undefined, { updaterAgentWatch })
    await daemon.start()
    try {
      const first = (daemon as any).updaterAgentWatchTimer as NodeJS.Timeout & { _idleTimeout: number; _onTimeout(): void }
      expect(first._idleTimeout).toBe(5 * 60_000)
      expect(updaterAgentWatch).not.toHaveBeenCalled()
      first._onTimeout()
      await vi.waitFor(() => expect((daemon as any).updaterAgentWatchTimer).not.toBe(first))
      expect(updaterAgentWatch).toHaveBeenCalledTimes(1)
      expect((daemon as any).updaterAgentWatchTimer._idleTimeout).toBe(60 * 60_000)
    } finally {
      await daemon.stop()
    }
    expect((daemon as any).updaterAgentWatchTimer).toBeNull()
  })

  it("doesn't check the updater again when the daemon stops during a check", async () => {
    let finish!: () => void
    const updaterAgentWatch = vi.fn(() => new Promise<void>((resolve) => { finish = resolve }))
    const { daemon } = make(tmpSocketPath("updater-watch-stop"), undefined, { updaterAgentWatch })
    await daemon.start()
    ;((daemon as any).updaterAgentWatchTimer as { _onTimeout(): void })._onTimeout()
    await daemon.stop()
    finish()
    await new Promise((resolve) => setImmediate(resolve))
    expect(updaterAgentWatch).toHaveBeenCalledTimes(1)
    expect((daemon as any).updaterAgentWatchTimer).toBeNull()
  })

  it("never watches launch agents from a test daemon or with the watch turned off", async () => {
    for (const options of [undefined, { updaterAgentWatch: null }]) {
      const { daemon } = make(tmpSocketPath("updater-watch-off"), undefined, options)
      await daemon.start()
      try {
        expect((daemon as any).updaterAgentWatchTimer).toBeNull()
      } finally {
        await daemon.stop()
      }
    }
  })

  it("doesn't schedule another state retention pass when the daemon stops during one", async () => {
    let finish!: () => void
    const stateRetention = vi.fn(() => new Promise<void>((resolve) => { finish = resolve }))
    const { daemon } = make(tmpSocketPath("state-retention-stop"), undefined, { stateRetention })
    await daemon.start()
    ;((daemon as any).stateRetentionTimer as { _onTimeout(): void })._onTimeout()
    await daemon.stop()
    finish()
    await new Promise((resolve) => setImmediate(resolve))
    expect(stateRetention).toHaveBeenCalledTimes(1)
    expect((daemon as any).stateRetentionTimer).toBeNull()
  })

  it("by default runs state retention over the enabled agents in its bundles root", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "state-retention-bundles-"))
    const archive = path.join(bundlesRoot, "slugger.ouro", "state", "sessions", "self", "inner", "dialog.archive.ndjson")
    fs.mkdirSync(path.dirname(archive), { recursive: true })
    fs.writeFileSync(path.join(bundlesRoot, "slugger.ouro", "agent.json"), JSON.stringify({ enabled: true, vault: { email: "slugger@ouro.bot", serverUrl: "https://vault.example" } }))
    fs.writeFileSync(archive, "{\"id\":\"evt-1\"}\n")
    const old = new Date(Date.now() - 30 * 24 * 60 * 60_000)
    fs.utimesSync(archive, old, old)
    const { daemon } = make(tmpSocketPath("state-retention-default"), bundlesRoot)
    try {
      await (daemon as any).stateRetention()
      expect(fs.existsSync(`${archive}.gz`)).toBe(true)
      expect(fs.existsSync(archive)).toBe(false)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("serves private lifecycle reads and awaited maintenance quiescence without weakening errors", async () => {
    const { daemon, senseManager } = make(tmpSocketPath("shepherd-maintenance"))
    const proof = { kind: "daemon_lifecycle", checkedAt: new Date().toISOString(), enabled: false, processState: "stopped" }
    senseManager.shepherdStoppedProof.mockReturnValue(proof)
    expect(await daemon.handleCommand({ kind: "daemon.shepherd_stopped", agent: "ouro" })).toMatchObject({ ok: true, data: proof })
    expect(senseManager.shepherdStoppedProof).toHaveBeenCalledWith("ouro")
    senseManager.quiesceShepherd.mockResolvedValue(proof)
    expect(await daemon.handleCommand({ kind: "daemon.shepherd_quiesce", agent: "ouro" })).toMatchObject({ ok: true, data: proof })
    senseManager.quiesceShepherd.mockRejectedValue(new Error("worker failed to stop"))
    await expect(daemon.handleCommand({ kind: "daemon.shepherd_quiesce", agent: "ouro" })).rejects.toThrow("worker failed to stop")
  })

  it("refuses lifecycle commands with malformed owners or unavailable lifecycle services", async () => {
    const { daemon, senseManager } = make(tmpSocketPath("shepherd-unavailable"))
    for (const kind of ["daemon.shepherd_stopped", "daemon.shepherd_quiesce"] as const) {
      expect(await daemon.handleCommand({ kind, agent: undefined } as never)).toMatchObject({ ok: false, error: expect.stringContaining("unavailable") })
    }
    expect(senseManager.shepherdStoppedProof).not.toHaveBeenCalled()
    expect(senseManager.quiesceShepherd).not.toHaveBeenCalled()
    Reflect.deleteProperty(senseManager, "shepherdStoppedProof")
    Reflect.deleteProperty(senseManager, "quiesceShepherd")
    for (const kind of ["daemon.shepherd_stopped", "daemon.shepherd_quiesce"] as const) {
      expect(await daemon.handleCommand({ kind, agent: "ouro" })).toMatchObject({ ok: false, error: expect.stringContaining("unavailable") })
    }
  })

  it("asks the product for default external-event readiness", async () => {
    const socketPath = tmpSocketPath("daemon-default-external-event-readiness")
    const readiness = vi.fn(async () => undefined)
    await loadSampleProductNow({ eventSources: { "house-health": { ready: readiness } } })
    const { daemon } = make(socketPath, undefined, { useDefaultExternalEventSourceReadiness: true })

    await (daemon as any).externalEventSourceReadiness("caretaker", "house-health")

    expect(readiness).toHaveBeenCalledWith("caretaker")
    // A source the product doesn't declare, or an agent no product runs, needs nothing to be ready.
    await (daemon as any).externalEventSourceReadiness("caretaker", "other-monitor")
    await (daemon as any).externalEventSourceReadiness("slugger", "house-health")
    expect(readiness).toHaveBeenCalledOnce()
  })

  function registeredSnapshot(name = "slugger") {
    return {
      name,
      channel: "private-runtime",
      status: "running",
      pid: 1234,
      restartCount: 0,
      startedAt: "2026-07-03T00:00:00.000Z",
      lastCrashAt: null,
      backoffMs: 0,
    }
  }

  function privateRuntimePolicyDeps(ledgerPath: string, result: "allow" | "deny") {
    return {
      ledgerPath,
      now: () => "2026-07-03T00:00:00.000Z",
      resolveProviderLane: vi.fn(() => ({
        lane: "inner",
        provider: "minimax",
        model: "minimax-text-01",
        source: "agent.json",
        credentialRevision: "test-rev",
      })),
      evaluatePolicy: vi.fn(() => result === "allow"
        ? { result: "allow", reason: "test policy allow" }
        : { result: "deny", reason: "private runtime policy denies by default", deniedReason: "default policy deny" }),
    }
  }

  function writeProviderBundle(bundlesRoot: string, agent = "slugger", model = "MiniMax-M2.5"): string {
    const agentRoot = path.join(bundlesRoot, `${agent}.ouro`)
    fs.mkdirSync(agentRoot, { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), `${JSON.stringify({
      version: 2,
      enabled: true,
      humanFacing: { provider: "minimax", model },
      agentFacing: { provider: "minimax", model },
      senses: {},
    })}\n`)
    return agentRoot
  }

  function cacheMinimaxCredential(agent = "slugger", createdAt = "2026-08-29T16:00:00.000Z"): string {
    const credential = createProviderCredentialRecord({
      provider: "minimax",
      credentials: { apiKey: "test-only-minimax-key" },
      config: {},
      provenance: { source: "manual" },
      now: new Date(createdAt),
    })
    cacheProviderCredentialRecords(agent, [credential], new Date(createdAt))
    return credential.revision
  }

  function deadLetter(options: { root: string; agent?: string; failureClass?: "provider_lane_unavailable" | "managed_runtime_unavailable"; eventId: string; error?: string }) {
    const received = recordExternalEvent({
      agent: options.agent ?? "slugger", source: "house-health", eventType: "health.observed", eventId: options.eventId, observationRevision: "rev-dead",
    }, { root: options.root, now: () => "2026-08-29T17:00:00.000Z" })
    const claim = claimExternalEvent(received.recordPath, {
      owner: `worker:${options.eventId}`, expectedVersion: received.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:01.000Z",
    })
    return failExternalEventAttempt(received.recordPath, {
      owner: claim.claimOwner!, expectedVersion: claim.version, expectedGeneration: 1,
      error: options.error ?? "infrastructure unavailable", failureClass: options.failureClass, maxAttempts: 1,
      now: () => "2026-08-29T17:00:02.000Z",
    })
  }

  function writeHabitFile(options: {
    bundlesRoot: string
    agent: string
    habitName: string
    cadence: string | null
    lastRun: string | null
  }): void {
    const habitsDir = path.join(options.bundlesRoot, `${options.agent}.ouro`, "habits")
    fs.mkdirSync(habitsDir, { recursive: true })
    fs.writeFileSync(
      path.join(habitsDir, `${options.habitName}.md`),
      [
        "---",
        `title: ${options.habitName}`,
        `cadence: ${options.cadence ?? "null"}`,
        "status: active",
        `lastRun: ${options.lastRun ?? "null"}`,
        "---",
        "",
        "Run the habit.",
      ].join("\n"),
      "utf-8",
    )
  }

  function writeRawHabitFile(options: {
    bundlesRoot: string
    agent: string
    habitName: string
    content: string
  }): void {
    const habitsDir = path.join(options.bundlesRoot, `${options.agent}.ouro`, "habits")
    fs.mkdirSync(habitsDir, { recursive: true })
    fs.writeFileSync(path.join(habitsDir, `${options.habitName}.md`), options.content, "utf-8")
  }

  function lifecycleEvidenceEvents(): Array<Record<string, any>> {
    return mockEmitNervesEvent.mock.calls
      .map(([event]) => event as Record<string, any>)
      .filter((event) => event.event === "daemon.habit_dispatch_ready" || event.event === "daemon.habit_dispatch_skipped")
  }

  function lifecycleEvidenceInvocationOrder(eventName: "daemon.habit_dispatch_ready" | "daemon.habit_dispatch_skipped"): number {
    const callIndex = mockEmitNervesEvent.mock.calls.findIndex(([event]) => event.event === eventName)
    expect(callIndex).toBeGreaterThanOrEqual(0)
    return mockEmitNervesEvent.mock.invocationCallOrder[callIndex]!
  }

  afterEach(() => {
    vi.restoreAllMocks()
    mockEmitNervesEvent.mockReset()
    resetProviderCredentialCache()
    clearProviderReadinessCache()
  })

  it("formats non-Error habit poke failures defensively", () => {
    expect(messageFromHabitPokeError("string failure")).toBe("string failure")
    expect(messageFromHabitPokeError(new Error("typed failure"))).toBe("typed failure")
  })

  it("handles daemon start/stop and socket lifecycle", async () => {
    const socketPath = tmpSocketPath("daemon-start-stop")
    fs.writeFileSync(socketPath, "stale", "utf-8")

    const onStopCommandComplete = vi.fn()
    const { daemon, processManager, senseManager, healthMonitor } = make(socketPath, undefined, { onStopCommandComplete })

    const started = await daemon.handleCommand({ kind: "daemon.start" })
    expect(started).toEqual({ ok: true, message: "daemon started" })
    expect(processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    expect(senseManager.startAutoStartSenses).toHaveBeenCalledTimes(1)
    expect(fs.existsSync(socketPath)).toBe(true)

    const stopped = await daemon.handleCommand({ kind: "daemon.stop" })
    expect(stopped).toEqual({ ok: true, message: "daemon stopped" })
    expect(processManager.stopAll).toHaveBeenCalled()
    expect(senseManager.stopAll).toHaveBeenCalled()
    expect(healthMonitor.stopPeriodicChecks).toHaveBeenCalledTimes(1)
    expect(onStopCommandComplete).toHaveBeenCalledTimes(1)
    expect(fs.existsSync(socketPath)).toBe(false)
  })

  it("daemon.restart runs the stop pathway with a restart-requested audit log; launchctl respawn implied", async () => {
    const socketPath = tmpSocketPath("daemon-restart")
    const onStopCommandComplete = vi.fn()
    const { daemon, processManager, senseManager } = make(socketPath, undefined, { onStopCommandComplete })

    await daemon.handleCommand({ kind: "daemon.start" })
    const restarted = await daemon.handleCommand({
      kind: "daemon.restart",
      reason: "bluebubbles recovery queue wedged",
      requestedBy: "slugger",
    })

    expect(restarted).toEqual({
      ok: true,
      message: "daemon restarting — launchctl will respawn",
    })
    // Stop pathway exercised — same shutdown semantics as daemon.stop.
    expect(processManager.stopAll).toHaveBeenCalled()
    expect(senseManager.stopAll).toHaveBeenCalled()
    expect(onStopCommandComplete).toHaveBeenCalledTimes(1)
  })

  it("daemon.restart tolerates missing reason + requestedBy (both optional in audit log)", async () => {
    const socketPath = tmpSocketPath("daemon-restart-no-reason")
    const { daemon } = make(socketPath, undefined, { onStopCommandComplete: vi.fn() })
    await daemon.handleCommand({ kind: "daemon.start" })

    const restarted = await daemon.handleCommand({ kind: "daemon.restart" })
    expect(restarted.ok).toBe(true)
    expect(restarted.message).toContain("daemon restarting")
  })

  it("opens the command socket even when autostart workers are still blocked", async () => {
    const socketPath = tmpSocketPath("daemon-start-before-autostart")
    const { daemon, processManager, senseManager } = make(socketPath)
    processManager.startAutoStartAgents.mockImplementation(() => new Promise<void>(() => {}))
    senseManager.startAutoStartSenses.mockImplementation(() => new Promise<void>(() => {}))

    await daemon.start()

    expect(processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    expect(senseManager.startAutoStartSenses).toHaveBeenCalledTimes(1)
    const raw = await sendRaw(socketPath, JSON.stringify({ kind: "daemon.status" }))
    expect(JSON.parse(raw)).toEqual(expect.objectContaining({ ok: true }))

    await daemon.stop()
  })

  it("waits for orphan cleanup before opening the socket or autostarting workers", async () => {
    const socketPath = tmpSocketPath("daemon-start-orphan-barrier")
    const orphanDrain = createDeferred<void>()
    const orphanStartupDrain = vi.fn(() => orphanDrain.promise)
    const { daemon, processManager, senseManager } = make(socketPath, undefined, { orphanStartupDrain })

    const starting = daemon.start()
    await vi.waitFor(() => expect(orphanStartupDrain).toHaveBeenCalledWith(socketPath))

    expect(fs.existsSync(socketPath)).toBe(false)
    expect(processManager.startAutoStartAgents).not.toHaveBeenCalled()
    expect(senseManager.startAutoStartSenses).not.toHaveBeenCalled()

    orphanDrain.resolve()
    await starting

    expect(processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    expect(senseManager.startAutoStartSenses).toHaveBeenCalledTimes(1)
    await expect(sendRaw(socketPath, JSON.stringify({ kind: "daemon.status" }))).resolves.toContain('"ok":true')
    await daemon.stop()
  })

  it("refuses to start, before any cleanup, while another daemon answers on its socket", async () => {
    const socketPath = tmpSocketPath("daemon-start-live-socket")
    fs.writeFileSync(socketPath, "held by a live daemon")
    const orphanStartupDrain = vi.fn(async () => {})
    const socketAnswering = vi.fn(async () => true)
    const { daemon, processManager } = make(socketPath, undefined, { orphanStartupDrain, socketAnswering })

    await expect(daemon.start()).rejects.toThrow(`another daemon already answers on ${socketPath}`)

    expect(socketAnswering).toHaveBeenCalledWith(socketPath)
    expect(orphanStartupDrain).not.toHaveBeenCalled()
    expect(fs.readFileSync(socketPath, "utf-8")).toBe("held by a live daemon")
    expect(processManager.startAutoStartAgents).not.toHaveBeenCalled()
    fs.unlinkSync(socketPath)
  })

  it("does not open the socket or autostart when orphan cleanup cannot prove quiescence", async () => {
    const socketPath = tmpSocketPath("daemon-start-orphan-survivor")
    const orphanStartupDrain = vi.fn(async () => {
      throw new Error("old Ouro PID 5000 survived")
    })
    const { daemon, processManager, senseManager } = make(socketPath, undefined, { orphanStartupDrain })

    await expect(daemon.start()).rejects.toThrow("old Ouro PID 5000 survived")

    expect(fs.existsSync(socketPath)).toBe(false)
    expect(processManager.startAutoStartAgents).not.toHaveBeenCalled()
    expect(senseManager.startAutoStartSenses).not.toHaveBeenCalled()
  })

  it("uses nonblocking autostart trigger hooks when managers provide them", async () => {
    const socketPath = tmpSocketPath("daemon-start-trigger-hooks")
    const { daemon, processManager, senseManager } = make(socketPath)
    ;(processManager as any).triggerAutoStartAgents = vi.fn()
    ;(senseManager as any).triggerAutoStartSenses = vi.fn()

    await daemon.start()

    expect((processManager as any).triggerAutoStartAgents).toHaveBeenCalledTimes(1)
    expect((senseManager as any).triggerAutoStartSenses).toHaveBeenCalledTimes(1)
    expect(processManager.startAutoStartAgents).not.toHaveBeenCalled()
    expect(senseManager.startAutoStartSenses).not.toHaveBeenCalled()

    await daemon.stop()
  })

  it("waits to autostart senses until agent startup has settled", async () => {
    vi.useFakeTimers()
    const socketPath = tmpSocketPath("daemon-start-senses-after-agents")
    const { daemon, processManager, senseManager } = make(socketPath)
    let agentStatus = "starting"
    processManager.listAgentSnapshots.mockImplementation(() => [{
      name: "slugger",
      channel: "private-runtime",
      status: agentStatus,
      pid: null,
      restartCount: 0,
      startedAt: null,
      lastCrashAt: null,
      backoffMs: 1000,
      errorReason: null,
      fixHint: null,
    }])

    try {
      await daemon.start()

      expect(processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
      expect(senseManager.startAutoStartSenses).not.toHaveBeenCalled()

      agentStatus = "running"
      await vi.advanceTimersByTimeAsync(250)

      expect(senseManager.startAutoStartSenses).toHaveBeenCalledTimes(1)
    } finally {
      await daemon.stop()
      vi.useRealTimers()
    }
  })

  it("runs a letter expiry pass each minute from ten minutes after start, and none after it stops", async () => {
    vi.useFakeTimers()
    const socketPath = tmpSocketPath("daemon-letter-expiry-tick")
    const { daemon } = make(socketPath)
    const expireLetters = vi.fn(async () => 0)
    ;(daemon as unknown as { expireLetters: typeof expireLetters }).expireLetters = expireLetters
    try {
      await daemon.start()
      await vi.advanceTimersByTimeAsync(9 * 60_000)
      expect(expireLetters).not.toHaveBeenCalled()
      await vi.advanceTimersByTimeAsync(60_000)
      expect(expireLetters).toHaveBeenCalledTimes(1)
      await daemon.stop()
      await vi.advanceTimersByTimeAsync(120_000)
      expect(expireLetters).toHaveBeenCalledTimes(1)
    } finally {
      vi.useRealTimers()
    }
  })

  it("cancels deferred sense autostart when the daemon stops first", async () => {
    vi.useFakeTimers()
    const socketPath = tmpSocketPath("daemon-start-senses-cancelled")
    const { daemon, processManager, senseManager } = make(socketPath)
    processManager.listAgentSnapshots.mockImplementation(() => [{
      name: "slugger",
      channel: "private-runtime",
      status: "starting",
      pid: null,
      restartCount: 0,
      startedAt: null,
      lastCrashAt: null,
      backoffMs: 1000,
      errorReason: null,
      fixHint: null,
    }])

    try {
      await daemon.start()
      await daemon.stop()
      await vi.advanceTimersByTimeAsync(250)

      expect(senseManager.startAutoStartSenses).not.toHaveBeenCalled()
    } finally {
      vi.useRealTimers()
    }
  })

  it("contains fallback autostart errors after opening the command socket", async () => {
    const firstSocketPath = tmpSocketPath("daemon-start-autostart-error-a")
    const first = make(firstSocketPath)
    first.processManager.startAutoStartAgents.mockRejectedValueOnce(new Error("agent start boom"))
    first.senseManager.startAutoStartSenses.mockRejectedValueOnce("sense start raw")

    try {
      await first.daemon.start()
      await Promise.resolve()
      await Promise.resolve()
      expect(first.processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    } finally {
      await first.daemon.stop()
    }

    const secondSocketPath = tmpSocketPath("daemon-start-autostart-error-b")
    const second = make(secondSocketPath)
    second.processManager.startAutoStartAgents.mockRejectedValueOnce("agent start raw")
    second.senseManager.startAutoStartSenses.mockRejectedValueOnce(new Error("sense start boom"))

    try {
      await second.daemon.start()
      await Promise.resolve()
      await Promise.resolve()
      expect(second.processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    } finally {
      await second.daemon.stop()
    }
  })

  it("starts cleanly when no sense manager is installed", async () => {
    const socketPath = tmpSocketPath("daemon-start-no-sense-manager")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-start-no-sense-events-"))
    const processManager = {
      listAgentSnapshots: vi.fn(() => []),
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      startAgent: vi.fn(async () => undefined),
      sendToAgent: vi.fn(),
    }
    const daemon = new OuroDaemon({
      socketPath,
      processManager,
      scheduler: {
        listJobs: vi.fn(() => []),
        triggerJob: vi.fn(async () => ({ ok: true, message: "triggered" })),
        reconcile: vi.fn(async () => undefined),
        recordTaskRun: vi.fn(async () => undefined),
      },
      healthMonitor: {
        runChecks: vi.fn(async () => []),
      },
      router: {
        send: vi.fn(async () => ({ id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" })),
        pollInbox: vi.fn(() => []),
      },
      externalEventRoot,
      externalEventSourceReadiness: vi.fn(async () => undefined),
    } as any)

    try {
      await daemon.start()
      expect(processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("returns structured status data with separate senses and workers", async () => {
    const socketPath = tmpSocketPath("daemon-status")
    // Use an empty bundlesRoot so listBundleSyncRows returns [] (no leak to real ~/AgentBundles)
    const isolatedBundles = path.join(os.tmpdir(), `daemon-status-bundles-${Date.now()}-${Math.random().toString(16).slice(2)}`)
    fs.mkdirSync(isolatedBundles, { recursive: true })
    const { daemon, processManager, senseManager } = make(socketPath, isolatedBundles)

    const emptyStatus = await daemon.handleCommand({ kind: "daemon.status" })
    expect(emptyStatus.data).toEqual({
      overview: expect.objectContaining({
        daemon: "running",
        workerCount: 0,
        senseCount: 0,
        entryPath: expect.any(String),
        mode: expect.stringMatching(/^(dev|production)$/),
      }),
      senses: [],
      workers: [],
      sync: [],
      agents: [],
    })

    senseManager.listSenseRows.mockReturnValueOnce([
      {
        agent: "slugger",
        sense: "teams",
        label: "Teams",
        enabled: false,
        status: "disabled",
        detail: "not enabled in agent.json",
      },
    ])

    const disabledOnlyStatus = await daemon.handleCommand({ kind: "daemon.status" })
    expect(disabledOnlyStatus.summary).toBe("daemon=running\tworkers=0\tsenses=1\thealth=ok")

    senseManager.listSenseRows.mockReturnValueOnce([
      {
        agent: "slugger",
        sense: "bluebubbles",
        label: "BlueBubbles",
        enabled: true,
        status: "not_attached",
        detail: "not attached on this machine",
      },
    ])

    const notAttachedStatus = await daemon.handleCommand({ kind: "daemon.status" })
    expect(notAttachedStatus.summary).toContain("health=ok")
    expect(notAttachedStatus.summary).toContain("items=slugger/bluebubbles:not_attached")

    senseManager.listSenseRows.mockReturnValueOnce([
      {
        agent: "slugger",
        sense: "bluebubbles",
        label: "BlueBubbles",
        enabled: true,
        status: "error",
        detail: "listener unreachable",
      },
    ])

    const unhealthySenseStatus = await daemon.handleCommand({ kind: "daemon.status" })
    expect(unhealthySenseStatus.summary).toBe(
      "daemon=running\tworkers=0\tsenses=1\thealth=warn\tdegraded=sense:slugger/bluebubbles:error",
    )
    expect(unhealthySenseStatus.data).toEqual(expect.objectContaining({
      overview: expect.objectContaining({ health: "warn" }),
    }))

    senseManager.listSenseRows.mockReturnValueOnce([
      {
        agent: "slugger",
        sense: "mail",
        label: "Mail",
        enabled: true,
        status: "ready",
        detail: "configured but worker has no proof yet",
      },
    ])

    const readyOnlySenseStatus = await daemon.handleCommand({ kind: "daemon.status" })
    expect(readyOnlySenseStatus.summary).toContain("health=warn")
    expect(readyOnlySenseStatus.summary).toContain("sense:slugger/mail:ready")

    processManager.listAgentSnapshots.mockReturnValueOnce([
      {
        name: "slugger",
        channel: "private-runtime",
        autoStart: false,
        status: "stopped",
        pid: null,
        restartCount: 0,
        startedAt: null,
        lastCrashAt: null,
        backoffMs: 1000,
      },
    ])
    senseManager.listSenseRows.mockReturnValueOnce([])

    const passiveWorkerStatus = await daemon.handleCommand({ kind: "daemon.status" })
    expect(passiveWorkerStatus.summary).toBe(
      "daemon=running\tworkers=1\tsenses=0\thealth=ok\titems=slugger/private-runtime:stopped",
    )
    expect(passiveWorkerStatus.data).toEqual(expect.objectContaining({
      overview: expect.objectContaining({ health: "ok", workerCount: 1 }),
      workers: [
        expect.objectContaining({
          agent: "slugger",
          worker: "private-runtime",
          autoStart: false,
          status: "stopped",
        }),
      ],
    }))

    processManager.listAgentSnapshots.mockReturnValueOnce([
      {
        name: "slugger",
        channel: "private-runtime",
        status: "running",
        pid: null,
        restartCount: 2,
        startedAt: null,
        lastCrashAt: null,
        backoffMs: 1000,
      },
    ])
    senseManager.listSenseRows.mockReturnValueOnce([
      {
        agent: "slugger",
        sense: "cli",
        label: "CLI",
        enabled: true,
        status: "interactive",
        detail: "local interactive terminal",
      },
      {
        agent: "slugger",
        sense: "teams",
        label: "Teams",
        enabled: false,
        status: "disabled",
        detail: "not enabled in agent.json",
      },
      {
        agent: "slugger",
        sense: "bluebubbles",
        label: "BlueBubbles",
        enabled: true,
        status: "running",
        detail: ":18790 /bluebubbles-webhook",
      },
    ])

    const populatedStatus = await daemon.handleCommand({ kind: "daemon.status" })
    expect(populatedStatus.summary).toContain("workers=1")
    expect(populatedStatus.summary).toContain("senses=3")
    expect(populatedStatus.data).toEqual({
      overview: expect.objectContaining({
        daemon: "running",
        workerCount: 1,
        senseCount: 3,
      }),
      workers: [
        expect.objectContaining({
          agent: "slugger",
          worker: "private-runtime",
          status: "running",
          restartCount: 2,
        }),
      ],
      senses: [
        expect.objectContaining({ agent: "slugger", sense: "cli", status: "interactive" }),
        expect.objectContaining({ agent: "slugger", sense: "teams", status: "disabled" }),
        expect.objectContaining({ agent: "slugger", sense: "bluebubbles", status: "running" }),
      ],
      sync: [],
      agents: [],
    })
  })

  it("rolls last health monitor canary failures into daemon status", async () => {
    const socketPath = tmpSocketPath("daemon-status-health-checks")
    const isolatedBundles = path.join(os.tmpdir(), `daemon-status-health-bundles-${Date.now()}-${Math.random().toString(16).slice(2)}`)
    fs.mkdirSync(isolatedBundles, { recursive: true })
    const { daemon, healthMonitor } = make(socketPath, isolatedBundles)
    const canaryFailure = {
      name: "sense-probe:mcp-canary:slugger",
      status: "critical" as const,
      message: "mcp canary failed: transport closed",
    }
    healthMonitor.getLastResults.mockReturnValueOnce([canaryFailure])

    const status = await daemon.handleCommand({ kind: "daemon.status" })

    expect(status.summary).toContain("health=warn")
    expect(status.summary).toContain("health-check:sense-probe:mcp-canary:slugger:critical")
    expect(status.data).toEqual(expect.objectContaining({
      overview: expect.objectContaining({ health: "warn" }),
      healthChecks: [canaryFailure],
    }))
  })

  it("overlays degraded scheduler jobs into daemon status before health monitor runs", async () => {
    const socketPath = tmpSocketPath("daemon-status-cron-degraded")
    const isolatedBundles = path.join(os.tmpdir(), `daemon-status-cron-degraded-bundles-${Date.now()}-${Math.random().toString(16).slice(2)}`)
    fs.mkdirSync(isolatedBundles, { recursive: true })
    const { daemon, scheduler, healthMonitor } = make(socketPath, isolatedBundles)
    healthMonitor.getLastResults.mockReturnValueOnce([])
    scheduler.listDegradedJobs.mockReturnValueOnce([
      { id: "habit:rsvp-wedding", reason: "cron registration failed — using timer fallback" },
    ])

    const status = await daemon.handleCommand({ kind: "daemon.status" })

    expect(status.summary).toContain("health=warn")
    expect(status.summary).toContain("health-check:cron-health:warn")
    expect(status.data).toEqual(expect.objectContaining({
      overview: expect.objectContaining({ health: "warn" }),
      healthChecks: [
        {
          name: "cron-health",
          status: "warn",
          message: "cron jobs degraded; timer fallback active: habit:rsvp-wedding (cron registration failed — using timer fallback)",
        },
      ],
    }))
  })

  it("replaces cached cron-health status when scheduler jobs are degraded", async () => {
    const socketPath = tmpSocketPath("daemon-status-cron-health-replace")
    const isolatedBundles = path.join(os.tmpdir(), `daemon-status-cron-health-replace-bundles-${Date.now()}-${Math.random().toString(16).slice(2)}`)
    fs.mkdirSync(isolatedBundles, { recursive: true })
    const { daemon, scheduler, healthMonitor } = make(socketPath, isolatedBundles)
    healthMonitor.getLastResults.mockReturnValueOnce([
      { name: "cron-health", status: "ok", message: "cron jobs are healthy" },
    ])
    scheduler.listDegradedJobs.mockReturnValueOnce([
      { id: "await:vendor-reply", reason: "cron registration failed — using timer fallback" },
    ])

    const status = await daemon.handleCommand({ kind: "daemon.status" })

    expect(status.data).toEqual(expect.objectContaining({
      healthChecks: [
        {
          name: "cron-health",
          status: "warn",
          message: "cron jobs degraded; timer fallback active: await:vendor-reply (cron registration failed — using timer fallback)",
        },
      ],
    }))
  })

  it("includes provider rows in status when bundle agents exist", async () => {
    const socketPath = tmpSocketPath("daemon-status-providers")
    const isolatedBundles = path.join(os.tmpdir(), `daemon-status-provider-bundles-${Date.now()}-${Math.random().toString(16).slice(2)}`)
    const agentRoot = path.join(isolatedBundles, "slugger.ouro")
    const scaffoldRoot = path.join(isolatedBundles, "fresh-agent.ouro")
    fs.mkdirSync(agentRoot, { recursive: true })
    fs.mkdirSync(scaffoldRoot, { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), `${JSON.stringify({
      enabled: true,
      vault: { email: "slugger@ouro.bot", serverUrl: "https://vault.ouro.bot" },
    })}\n`, "utf-8")
    fs.writeFileSync(path.join(scaffoldRoot, "agent.json"), `${JSON.stringify({
      enabled: true,
      senses: { cli: { enabled: true } },
    })}\n`, "utf-8")
    const { daemon } = make(socketPath, isolatedBundles)

    try {
      const status = await daemon.handleCommand({ kind: "daemon.status" })

      expect(status.data).toMatchObject({
        providers: [
          expect.objectContaining({
            agent: "slugger",
            lane: "outward",
            provider: "anthropic",
            model: "claude-opus-5-5",
            source: "agent.json",
            readiness: "unknown",
            credential: "checked previously",
          }),
          expect.objectContaining({
            agent: "slugger",
            lane: "inner",
            provider: "anthropic",
            model: "claude-opus-5-5",
            source: "agent.json",
            readiness: "unknown",
            credential: "checked previously",
          }),
        ],
      })
      expect(status.data).toMatchObject({
        agents: expect.arrayContaining([
          expect.objectContaining({
            name: "fresh-agent",
            managementBlockedReason: "inactive scaffold: no vault locator, sync, or enabled external sense",
          }),
        ]),
      })
      expect(JSON.stringify(status.data)).not.toContain("\"agent\":\"fresh-agent\"")
    } finally {
      fs.rmSync(isolatedBundles, { recursive: true, force: true })
    }
  })

  it("handles logs, chat connect, message, task poke, and hatch commands", async () => {
    const socketPath = tmpSocketPath("daemon-command-set")
    const { daemon, processManager, router, scheduler } = make(socketPath)

    const logs = await daemon.handleCommand({ kind: "daemon.logs" })
    expect(logs.ok).toBe(true)
    expect(logs.summary).toContain("logs")
    expect(logs.data).toEqual({ logDir: "~/AgentBundles/<agent>.ouro/state/daemon/logs" })

    const chat = await daemon.handleCommand({ kind: "chat.connect", agent: "slugger" })
    expect(chat.ok).toBe(true)
    expect(chat.message).toContain("connected")
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")

    const queued = await daemon.handleCommand({
      kind: "message.send",
      from: "ouro-cli",
      to: "ouroboros",
      content: "hi",
      sessionId: "session-1",
      taskRef: "task-7",
    })
    expect(queued.message).toContain("queued message")
    expect(router.send).toHaveBeenCalledWith(expect.objectContaining({
      from: "ouro-cli",
      to: "ouroboros",
      content: "hi",
      sessionId: "session-1",
      taskRef: "task-7",
    }))
    // Regression guard (2026-05-11 wake-storm fix): message.send is now
    // queue-only. The handler MUST NOT auto-start or auto-wake the recipient.
    // Callers that want immediate processing must send `inner.wake`
    // separately. The previous behavior — calling startAgent + sendToAgent
    // here — defeated the post-tool-use hook's intentional "queue-only,
    // don't wake on every tool call" design and burned ~$50 in API cost.
    expect(processManager.startAgent).not.toHaveBeenCalledWith("ouroboros")
    expect(processManager.sendToAgent).not.toHaveBeenCalledWith("ouroboros", { type: "message" })

    const polled = await daemon.handleCommand({ kind: "message.poll", agent: "ouroboros" })
    expect(polled.summary).toBe("1 messages")
    expect(router.pollInbox).toHaveBeenCalledWith("ouroboros")

    const poke = await daemon.handleCommand({ kind: "task.poke", agent: "slugger", taskId: "habit-heartbeat" })
    expect(poke.ok).toBe(true)
    expect(router.send).toHaveBeenCalledWith(expect.objectContaining({
      to: "slugger",
      taskRef: "habit-heartbeat",
    }))
    expect(scheduler.recordTaskRun).toHaveBeenCalledWith("slugger", "habit-heartbeat")
    expect(processManager.sendToAgent).not.toHaveBeenCalledWith("slugger", { type: "poke", taskId: "habit-heartbeat" })

    const hatch = await daemon.handleCommand({ kind: "hatch.start" })
    expect(hatch.ok).toBe(true)
    expect(hatch.message).toContain("hatch flow is stubbed")
  })

  it("keeps operator CLI message.send queue-only until the explicit private wake is allowed", async () => {
    const socketPath = tmpSocketPath("daemon-operator-cli-private-pending")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-private-pending-bundles-"))
    fs.mkdirSync(path.join(bundlesRoot, "slugger.ouro"), { recursive: true })
    const { daemon, processManager, router } = make(socketPath, bundlesRoot)
    router.send.mockResolvedValueOnce({ id: "msg-cli-123", queuedAt: "2026-03-05T23:00:00.000Z" })

    const queued = await daemon.handleCommand({
      kind: "message.send",
      from: "ouro-cli",
      to: "slugger",
      content: "please check the movie catalog",
    })

    expect(queued.message).toContain("queued message msg-cli-123")
    expect(processManager.startAgent).not.toHaveBeenCalledWith("slugger")
    expect(processManager.sendToAgent).not.toHaveBeenCalledWith("slugger", { type: "message" })
    expect(fs.existsSync(path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog"))).toBe(false)
  })

  it("keeps high-frequency ordinary message sends queue-only with no private-runtime policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-message-send-storm")
    const ledgerPath = path.join(os.tmpdir(), `message-send-storm-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    router.send.mockImplementation(async ({ content }: { content: string }) => {
      const match = content.match(/(\d+)$/)
      const sequence = match ? match[1] : "0"
      return { id: `storm-${sequence}`, queuedAt: "2026-07-04T03:00:00.000Z" }
    })

    const responses = []
    for (let index = 1; index <= 25; index += 1) {
      responses.push(await daemon.handleCommand({
        kind: "message.send",
        from: "claude-code:storm-session",
        to: "slugger",
        content: `post-tool-use ${index}`,
        sessionId: "storm-session",
      }))
    }

    expect(responses).toHaveLength(25)
    expect(responses[0]).toMatchObject({ ok: true, message: "queued message storm-1" })
    expect(responses[24]).toMatchObject({ ok: true, message: "queued message storm-25" })
    expect(router.send).toHaveBeenCalledTimes(25)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
    expect(policyDeps.resolveProviderLane).not.toHaveBeenCalled()
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
  })

  it("binds an allowed operator CLI private wake to the exact queued message payload", async () => {
    const socketPath = tmpSocketPath("daemon-operator-cli-private-wake")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `operator-cli-wake-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      const wake = await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: "cli:message:slugger:msg-1",
        originRefs: [
          { kind: "cli-command", id: "ouro msg" },
          { kind: "daemon-receipt", id: "msg-1" },
        ],
      })

      expect(wake).toMatchObject({ ok: true, message: "woke private runtime for slugger" })
      expect(router.peekInbox).toHaveBeenCalledWith("slugger")
      expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
      expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", expect.objectContaining({ type: "message" }))
      const pendingRoot = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
      const [pendingFile] = fs.readdirSync(pendingRoot)
      const pending = JSON.parse(fs.readFileSync(path.join(pendingRoot, pendingFile!), "utf-8")) as Record<string, unknown>
      expect(pending).toMatchObject({
        from: "ouro-cli",
        content: "hello from the operator",
        requestId: "msg-1",
        packetId: "operator-cli:slugger:msg-1",
      })
      expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("answers ouro msg while the turn it started still runs, and logs a turn that then fails", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-running-"))
    const ledgerPath = path.join(bundlesRoot, "ledger.jsonl")
    const { daemon, processManager } = make(tmpSocketPath("daemon-operator-cli-running"), bundlesRoot, { privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow") })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    let failTurn!: (error: Error) => void
    const dispatchToAgent = vi.fn(() => new Promise<void>((_resolve, reject) => { failTurn = reject }))
    ;(processManager as typeof processManager & { dispatchToAgent: typeof dispatchToAgent }).dispatchToAgent = dispatchToAgent
    const failures = () => mockEmitNervesEvent.mock.calls.map(([event]) => event).filter((event) => event.event === "daemon.operator_message_turn_failed")
    const before = failures().length

    try {
      const wake = await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: "cli:message:slugger:msg-1",
        originRefs: [{ kind: "cli-command", id: "ouro msg" }, { kind: "daemon-receipt", id: "msg-1" }],
      })
      expect(wake).toMatchObject({ ok: true, message: "woke private runtime for slugger" })
      expect(dispatchToAgent).toHaveBeenCalledOnce()
      expect(failures()).toHaveLength(before)

      failTurn(new Error("the worker exited"))
      await vi.waitFor(() => expect(failures()).toHaveLength(before + 1))
      expect(failures().at(-1).meta).toEqual({ agent: "slugger", error: "Error: the worker exited" })
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("retries a message an earlier turn failed on only after ouro msg's own turn has ended well", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-retry-"))
    const pendingDir = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
    fs.mkdirSync(pendingDir, { recursive: true })
    fs.writeFileSync(path.join(pendingDir, "1.json"), JSON.stringify({ from: "a", content: "1", timestamp: 1, failedTries: 1 }))
    const { daemon, processManager } = make(path.join(bundlesRoot, "daemon.sock"), bundlesRoot, { privateRuntimePolicyDeps: privateRuntimePolicyDeps(path.join(bundlesRoot, "ledger.jsonl"), "allow") })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const turn = createDeferred<void>()
    const dispatchToAgent = vi.fn(async () => { fs.rmSync(path.join(pendingDir, "1.json")) }).mockImplementationOnce(() => turn.promise)
    ;(processManager as any).dispatchToAgent = dispatchToAgent

    try {
      await daemon.handleCommand({ kind: "private.wake", agent: "slugger", reason: "operator CLI message", triggerSource: "operator-cli", budgetClass: "interactive", idempotencyKey: "cli:message:slugger:msg-2", originRefs: [{ kind: "cli-command", id: "ouro msg" }] })
      expect((daemon as any).retryingMessages.size).toBe(0)
      expect(dispatchToAgent).toHaveBeenCalledOnce()

      turn.resolve()
      await vi.waitFor(() => expect(dispatchToAgent).toHaveBeenCalledTimes(2))
      await vi.waitFor(() => expect((daemon as any).retryingMessages.size).toBe(0))
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("builds a Shepherd wake into a private-turn request the default policy allows, and denies one without the sense reference", async () => {
    const socketPath = tmpSocketPath("daemon-shepherd-private-wake")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-shepherd-wake-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `shepherd-wake-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const { evaluatePolicy: _testPolicy, ...policyDeps } = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      const wake = await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "2 Shepherd returns",
        triggerSource: "shepherd",
        budgetClass: "interactive",
        idempotencyKey: "shepherd:slugger:2:abc",
        originRefs: [{ kind: "shepherd-return", id: "req-1" }, { kind: "shepherd-return", id: "req-2" }, { kind: "sense", id: "shepherd" }],
      })
      expect(wake).toMatchObject({ ok: true, message: "woke private runtime for slugger", data: { decision: { result: "allow", reason: "Shepherd escalation", triggerSource: "shepherd", origin: "daemon.private.wake", requestReason: "2 Shepherd returns" } } })
      expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
      expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", expect.objectContaining({ type: "message", privateTurnDecision: expect.objectContaining({ triggerSource: "shepherd", executable: true }) }))

      const spoofed = await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "Shepherd return",
        triggerSource: "shepherd",
        budgetClass: "interactive",
        idempotencyKey: "shepherd:slugger:req-3",
        originRefs: [{ kind: "shepherd-return", id: "req-3" }],
      })
      expect(spoofed).toMatchObject({ ok: true, message: "private-runtime wake denied for slugger: default policy deny" })
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(2)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("leaves operator CLI private wakes alone when no daemon receipt is attached", async () => {
    const socketPath = tmpSocketPath("daemon-operator-cli-private-wake-no-receipt")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-no-receipt-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `operator-cli-no-receipt-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      const wake = await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: "cli:message:slugger:missing-receipt",
        originRefs: [{ kind: "cli-command", id: "ouro msg" }],
      })

      expect(wake).toMatchObject({ ok: true, message: "woke private runtime for slugger" })
      expect(router.peekInbox).not.toHaveBeenCalled()
      expect(fs.existsSync(path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog"))).toBe(false)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("leaves operator CLI private wakes alone when the daemon receipt is no longer queued", async () => {
    const socketPath = tmpSocketPath("daemon-operator-cli-private-wake-missing-message")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-missing-message-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `operator-cli-missing-message-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    router.peekInbox.mockReturnValueOnce([])

    try {
      const wake = await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: "cli:message:slugger:missing-message",
        originRefs: [
          { kind: "cli-command", id: "ouro msg" },
          { kind: "daemon-receipt", id: "missing-message" },
        ],
      })

      expect(wake).toMatchObject({ ok: true, message: "woke private runtime for slugger" })
      expect(router.peekInbox).toHaveBeenCalledWith("slugger")
      expect(fs.existsSync(path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog"))).toBe(false)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("leaves operator CLI private wakes alone when the router cannot peek queued messages", async () => {
    const socketPath = tmpSocketPath("daemon-operator-cli-private-wake-no-peek")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-no-peek-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `operator-cli-no-peek-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    router.peekInbox = undefined as never

    try {
      const wake = await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: "cli:message:slugger:no-peek",
        originRefs: [
          { kind: "cli-command", id: "ouro msg" },
          { kind: "daemon-receipt", id: "msg-1" },
        ],
      })

      expect(wake).toMatchObject({ ok: true, message: "woke private runtime for slugger" })
      expect(fs.existsSync(path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog"))).toBe(false)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("uses the current clock when an operator CLI routed message has a malformed queuedAt", async () => {
    const socketPath = tmpSocketPath("daemon-operator-cli-private-wake-invalid-queued-at")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-invalid-queued-at-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `operator-cli-invalid-queued-at-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    router.peekInbox.mockReturnValueOnce([
      { id: "msg-bad-clock", from: "ouro-cli", content: "hello despite the clock", queuedAt: "not-a-date", priority: "normal" },
    ])
    vi.spyOn(Date, "now").mockReturnValue(1772751667890)

    try {
      const wake = await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: "cli:message:slugger:msg-bad-clock",
        originRefs: [
          { kind: "cli-command", id: "ouro msg" },
          { kind: "daemon-receipt", id: "msg-bad-clock" },
        ],
      })

      expect(wake).toMatchObject({ ok: true, message: "woke private runtime for slugger" })
      const pendingRoot = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
      const [pendingFile] = fs.readdirSync(pendingRoot)
      const pending = JSON.parse(fs.readFileSync(path.join(pendingRoot, pendingFile!), "utf-8")) as Record<string, unknown>
      expect(pending).toMatchObject({
        content: "hello despite the clock",
        timestamp: 1772751667890,
      })
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("does not fabricate private pending work for operator wakes without a matching daemon receipt", async () => {
    const socketPath = tmpSocketPath("daemon-operator-cli-no-receipt")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-operator-cli-no-receipt-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `operator-cli-no-receipt-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    router.peekInbox.mockReturnValueOnce([])

    try {
      await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: "cli:message:slugger:unreceipted",
        originRefs: [{ kind: "cli-command", id: "ouro msg" }],
      })
      await daemon.handleCommand({
        kind: "private.wake",
        agent: "slugger",
        reason: "operator CLI message",
        triggerSource: "operator-cli",
        budgetClass: "interactive",
        idempotencyKey: "cli:message:slugger:msg-missing",
        originRefs: [
          { kind: "cli-command", id: "ouro msg" },
          { kind: "daemon-receipt", id: "msg-missing" },
        ],
      })

      expect(fs.existsSync(path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog"))).toBe(false)
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(2)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("routes task pokes through private-runtime policy and denies without direct poke delivery", async () => {
    const socketPath = tmpSocketPath("daemon-task-poke-denied")
    const ledgerPath = path.join(os.tmpdir(), `task-poke-denied-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "deny")
    const { daemon, processManager, router, scheduler } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({ kind: "task.poke", agent: "slugger", taskId: "habit-heartbeat" })

    expect(poke).toMatchObject({
      ok: true,
      message: "queued poke msg-1",
      data: { id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" },
    })
    expect(router.send).toHaveBeenCalledWith(expect.objectContaining({
      from: "ouro-poke",
      to: "slugger",
      content: "poke habit-heartbeat",
      priority: "high",
      taskRef: "habit-heartbeat",
    }))
    expect(scheduler.recordTaskRun).toHaveBeenCalledWith("slugger", "habit-heartbeat")
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
      expect.objectContaining({
        agent: "slugger",
        origin: "daemon.private.wake",
        reason: "task poke habit-heartbeat",
        triggerSource: "task-poke",
        budgetClass: "scheduled",
        idempotencyKey: "task-poke:slugger:habit-heartbeat:msg-1",
        originRefs: [
          { kind: "task", id: "habit-heartbeat" },
          { kind: "queue-receipt", id: "msg-1" },
          { kind: "daemon-command", id: "task.poke" },
        ],
      }),
      expect.any(Object),
    )
    expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("routes external events through receipts, queued evidence, and idempotent private wakes", async () => {
    const socketPath = tmpSocketPath("daemon-external-event")
    const ledgerPath = path.join(os.tmpdir(), `external-event-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = path.join(os.tmpdir(), `external-events-${Date.now()}-${Math.random().toString(16).slice(2)}`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-external-event-bundles-"))
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps, externalEventRoot })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const command = {
      kind: "external.event.submit",
      agent: "slugger",
      source: "app-store-connect",
      eventType: "feedback.created",
      eventId: "feedback-1",
      summary: "Feedback arrived",
      evidence: ["/tmp/feedback/screenshot-1.jpg"],
      payloadPath: "/tmp/feedback/event.json",
      priority: "high",
    } as const

    try {
      const first = await daemon.handleCommand(command)
      const duplicate = await daemon.handleCommand(command)

      expect(first).toMatchObject({
        ok: true,
        message: expect.stringContaining("queued external event app-store-connect/feedback-1 as external-event:"),
        data: {
          event: expect.objectContaining({
            agent: "slugger",
            source: "app-store-connect",
            eventType: "feedback.created",
            eventId: "feedback-1",
            duplicateCount: 0,
          }),
          wake: expect.objectContaining({
            message: "woke private runtime for slugger",
          }),
        },
      })
      expect(duplicate).toMatchObject({
        ok: true,
        message: "updated external event app-store-connect/feedback-1 without wake",
        data: {
          event: expect.objectContaining({ duplicateCount: 0 }),
          receipt: null,
          wake: null,
        },
      })

      expect(router.send).not.toHaveBeenCalled()
      expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
        expect.objectContaining({
          agent: "slugger",
          origin: "daemon.private.wake",
          reason: "external event app-store-connect/feedback.created",
          triggerSource: "external-event",
          budgetClass: "interactive",
          idempotencyKey: "external-event:slugger:app-store-connect:feedback-1:generation:1:attempt:1",
          originRefs: [
            { kind: "external-event", id: "feedback-1", source: "app-store-connect", eventType: "feedback.created" },
            { kind: "queue-receipt", id: "external-event:slugger:app-store-connect:feedback-1:generation:1:attempt:1" },
            { kind: "daemon-command", id: "external.event.submit" },
          ],
        }),
        expect.any(Object),
      )
      expect(processManager.startAgent).toHaveBeenCalledTimes(1)
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", expect.objectContaining({
        type: "message",
        privateTurnDecision: expect.objectContaining({
          idempotencyKey: "external-event:slugger:app-store-connect:feedback-1:generation:1:attempt:1",
        }),
        externalEvent: expect.objectContaining({ generation: 1, observationRevision: expect.any(String), claimOwner: expect.any(String) }),
      }))

      const recordPath = path.join(externalEventRoot, "slugger", "app-store-connect", "feedback-1.json")
      const record = JSON.parse(fs.readFileSync(recordPath, "utf-8")) as { duplicateCount: number; payloadPath: string }
      expect(record).toMatchObject({
        duplicateCount: 0,
        payloadPath: "/tmp/feedback/event.json",
      })
      const pendingDir = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
      const pendingFiles = fs.readdirSync(pendingDir).filter((entry) => entry.endsWith(".json"))
      expect(pendingFiles).toHaveLength(1)
      const pending = JSON.parse(fs.readFileSync(path.join(pendingDir, pendingFiles[0]), "utf-8"))
      expect(pending).toMatchObject({
        from: "ouro-external-event",
        friendId: "ouro-external-event",
        channel: "external-event",
        key: "app-store-connect:feedback-1",
        delegatedFrom: {
          friendId: "ouro-external-event",
          channel: "external-event",
          key: "app-store-connect:feedback-1",
        },
        obligationStatus: "pending",
        mode: "relay",
      })
      expect(pending.content).toContain("[External Event]")
      expect(pending.content).toContain("type: feedback.created")
      expect(pending.content).toContain("/tmp/feedback/screenshot-1.jpg")
      expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("wakes the product's running agent for an event saved under its other name", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-product-agent")
    const ledgerPath = path.join(os.tmpdir(), `external-event-product-agent-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-events-product-agent-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-external-event-product-agent-bundles-"))
    // Saved by the release before the rename, under the old name.
    recordExternalEvent({ agent: "old-caretaker", source: "app-store-connect", eventType: "feedback.created", eventId: "feedback-1", summary: "Feedback arrived" }, { root: externalEventRoot })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"), externalEventRoot })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])
    try {
      expect(prepareProductExternalEvents(externalEventRoot, ["caretaker"])).toBe("adopted")
      await (daemon as any).reconcileExternalEvents()
      expect(processManager.sendToAgent).toHaveBeenCalledWith("caretaker", expect.objectContaining({ type: "message" }))
      expect(processManager.sendToAgent).not.toHaveBeenCalledWith("old-caretaker", expect.anything())
      const pendingDir = path.join(bundlesRoot, "caretaker.ouro", "state", "pending", "self", "inner", "dialog")
      expect(fs.readdirSync(pendingDir).filter((entry) => entry.endsWith(".json"))).toHaveLength(1)
      expect(fs.existsSync(path.join(bundlesRoot, "old-caretaker.ouro"))).toBe(false)
      expect(readExternalEventRecord(path.join(externalEventRoot, "caretaker", "app-store-connect", "feedback-1.json"))).toMatchObject({ agent: "caretaker", executionState: "running" })

      // A new submit naming the other name is the running agent's too.
      const submitted = await daemon.handleCommand({ kind: "external.event.submit", agent: "old-caretaker", source: "app-store-connect", eventType: "feedback.created", eventId: "feedback-2", summary: "More feedback" })
      expect(submitted).toMatchObject({ ok: true, data: { event: expect.objectContaining({ agent: "caretaker" }), wake: expect.objectContaining({ message: "woke private runtime for caretaker" }) } })
      expect(fs.existsSync(path.join(externalEventRoot, "old-caretaker"))).toBe(false)
    } finally {
      prepareProductExternalEvents(externalEventRoot, [])
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("owns event repair with the reconciliation guard and releases it after synchronous failure", async () => {
    const socketPath = tmpSocketPath("daemon-event-repair-guard")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-event-repair-bundles-"))
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-event-repair-events-"))
    const { daemon } = make(socketPath, bundlesRoot, { externalEventRoot })
    const internal = daemon as unknown as { externalEventReconcileRunning: boolean }
    internal.externalEventReconcileRunning = true
    await expect(daemon.handleCommand({ kind: "external.event.repair", manifestPath: "/does/not/exist" })).resolves.toMatchObject({ ok: false, error: expect.stringContaining("already active") })
    expect(internal.externalEventReconcileRunning).toBe(true)

    internal.externalEventReconcileRunning = false
    await expect(daemon.handleCommand({ kind: "external.event.repair", manifestPath: "/does/not/exist" })).resolves.toMatchObject({
      ok: false,
      data: { applied: [], alreadyApplied: [], failed: [{ identity: "<manifest>" }], pending: [] },
    })
    expect(internal.externalEventReconcileRunning).toBe(false)

  })

  it("reconciles a received external event into exactly one typed private turn on startup", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-reconcile")
    const ledgerPath = path.join(os.tmpdir(), `external-event-reconcile-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-reconcile-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-reconcile-bundles-"))
    const received = recordExternalEvent({
      agent: "slugger",
      source: "house-health",
      eventType: "health.sweep_observed",
      eventId: "sweep",
      observationRevision: "rev-startup",
      evidence: ["Jellyfin is unavailable"],
    }, { root: externalEventRoot })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
      externalEventRoot,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      await daemon.start()
      ;((daemon as any).externalEventReconcileTimer as { _onTimeout(): void })._onTimeout()
      await Promise.resolve()
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", expect.objectContaining({
        externalEvent: {
          schemaVersion: 1,
          recordPath: received.recordPath,
          agent: "slugger",
          source: "house-health",
          eventId: "sweep",
          generation: 1,
          observationRevision: "rev-startup",
          claimOwner: "external-event:slugger:house-health:sweep:generation:1:attempt:1",
        },
      }))
      const pendingDir = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
      expect(fs.readdirSync(pendingDir).filter((entry) => entry.endsWith(".json"))).toHaveLength(1)
      expect(readExternalEventRecord(received.recordPath)).toMatchObject({ executionState: "running", attemptCount: 1 })
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("waits for source runtime readiness before startup reconciliation acquires ownership", async () => {
    // The sample product declares house-health, so its events wait for that source to be ready.
    const socketPath = tmpSocketPath("daemon-external-event-readiness")
    const ledgerPath = path.join(os.tmpdir(), `external-event-readiness-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-readiness-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-readiness-bundles-"))
    const received = recordExternalEvent({ agent: "caretaker", source: "house-health", eventType: "health.observed", eventId: "delayed", observationRevision: "rev-1" }, { root: externalEventRoot })
    const readiness = createDeferred<void>()
    const externalEventSourceReadiness = vi.fn(() => readiness.promise)
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
      externalEventRoot,
      externalEventSourceReadiness,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])

    try {
      const start = daemon.start()
      await vi.waitFor(() => expect(externalEventSourceReadiness).toHaveBeenCalledWith("caretaker", "house-health"))
      expect(readExternalEventRecord(received.recordPath)).toEqual(received)
      expect(processManager.startAgent).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()

      readiness.resolve()
      await start
      await vi.waitFor(() => expect(readExternalEventRecord(received.recordPath)).toMatchObject({ executionState: "running", attemptCount: 1 }))
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("follows a good turn with one for each message an earlier turn failed on, and stops when that gets nowhere", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-message-retry-"))
    const pendingDir = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
    fs.mkdirSync(pendingDir, { recursive: true })
    const queue = (...names: string[]) => { for (const name of names) fs.writeFileSync(path.join(pendingDir, `${name}.json`), JSON.stringify({ from: "a", content: name, timestamp: 1, failedTries: 1 })) }
    const { daemon, processManager } = make(path.join(bundlesRoot, "daemon.sock"), bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(path.join(bundlesRoot, "ledger.jsonl"), "allow"),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    let wakes = 0
    const idle = () => vi.waitFor(() => expect((daemon as any).retryingMessages.size).toBe(0))
    const wake = async () => { await (daemon as any).handlePrivateRuntimeWake({ kind: "private.wake", agent: "slugger", reason: "test", idempotencyKey: `wake-${wakes += 1}` }); await idle() }
    const dispatchToAgent = vi.fn(async () => undefined)
    ;(processManager as any).dispatchToAgent = dispatchToAgent
    try {
      await wake()
      expect(dispatchToAgent).toHaveBeenCalledTimes(1)

      // Each retry reads one.
      queue("1", "2")
      dispatchToAgent.mockResolvedValueOnce(undefined).mockImplementation(async () => { fs.rmSync(path.join(pendingDir, fs.readdirSync(pendingDir)[0]!)) })
      await wake()
      expect(dispatchToAgent).toHaveBeenCalledTimes(4)

      // Turns that end but leave it there, as in a provider outage.
      queue("3")
      dispatchToAgent.mockReset().mockResolvedValue(undefined)
      await wake()
      expect(dispatchToAgent).toHaveBeenCalledTimes(2)

      // Its turn fails.
      dispatchToAgent.mockReset().mockResolvedValueOnce(undefined).mockRejectedValue(new Error("died"))
      await wake()
      expect(dispatchToAgent).toHaveBeenCalledTimes(2)
    } finally {
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("wakes an agent whose messages were waiting when it started, once start-up has had two minutes", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-waiting-messages-"))
    const inbox = (agent: string) => path.join(bundlesRoot, `${agent}.ouro`, "state", "pending", "self", "inner", "dialog")
    const { daemon, processManager } = make(path.join(bundlesRoot, "daemon.sock"), bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(path.join(bundlesRoot, "ledger.jsonl"), "allow"),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot(), { ...registeredSnapshot(), name: "idle" }])
    const dispatchToAgent = vi.fn(async (agent: string) => { fs.rmSync(inbox(agent), { recursive: true }) })
    ;(processManager as any).dispatchToAgent = dispatchToAgent
    const queue = () => {
      fs.mkdirSync(inbox("slugger"), { recursive: true })
      fs.writeFileSync(path.join(inbox("slugger"), "1.json"), JSON.stringify({ from: "a", content: "never read yet", timestamp: 1 }))
    }
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] })
    try {
      queue()
      ;(daemon as any).scheduleWaitingMessages()
      vi.advanceTimersByTime(119_999)
      expect(dispatchToAgent).not.toHaveBeenCalled()
      vi.advanceTimersByTime(1)
      vi.useRealTimers()
      await vi.waitFor(() => expect(dispatchToAgent).toHaveBeenCalledOnce())
      expect(dispatchToAgent.mock.calls[0]![0]).toBe("slugger")

      // Its turn fails: the message stays, and the daemon goes on.
      queue()
      dispatchToAgent.mockRejectedValueOnce(new Error("died"))
      const warned = vi.spyOn(daemon as any, "warnMessageRetry")
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] })
      ;(daemon as any).scheduleWaitingMessages()
      vi.advanceTimersByTime(120_000)
      vi.useRealTimers()
      await vi.waitFor(() => expect(warned).toHaveBeenCalledOnce())
    } finally {
      vi.useRealTimers()
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("starts senses without waiting for a startup external-event private turn that never finishes", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-senses-first")
    const ledgerPath = path.join(os.tmpdir(), `external-event-senses-first-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-senses-first-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-senses-first-bundles-"))
    const received = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "slow-turn", observationRevision: "rev-1" }, { root: externalEventRoot })
    const { daemon, processManager, senseManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
      externalEventRoot,
      externalEventSourceReadiness: vi.fn(async () => undefined),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const dispatchToAgent = vi.fn(() => new Promise<void>(() => {}))
    ;(processManager as typeof processManager & { dispatchToAgent: typeof dispatchToAgent }).dispatchToAgent = dispatchToAgent

    try {
      await daemon.start()
      expect(senseManager.startAutoStartSenses).toHaveBeenCalledTimes(1)
      expect(processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
      await vi.waitFor(() => expect(dispatchToAgent).toHaveBeenCalledOnce())
      expect(readExternalEventRecord(received.recordPath)).toMatchObject({ executionState: "running", attemptCount: 1 })
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("keeps reconciliation records immutable when source readiness fails closed", async () => {
    // The sample product declares house-health, so its events wait for that source to be ready.
    const socketPath = tmpSocketPath("daemon-external-event-readiness-failure")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-readiness-failure-root-"))
    const received = recordExternalEvent({ agent: "caretaker", source: "house-health", eventType: "health.observed", eventId: "blocked", observationRevision: "rev-1" }, { root: externalEventRoot })
    const externalEventSourceReadiness = vi.fn(async () => { throw new Error("[human-required] attach machine runtime") })
    const { daemon, processManager } = make(socketPath, undefined, { externalEventRoot, externalEventSourceReadiness })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])

    try {
      await expect(daemon.start()).resolves.toBeUndefined()
      expect(readExternalEventRecord(received.recordPath)).toEqual(received)
      expect(processManager.startAgent).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.external_event_readiness_blocked",
        meta: expect.objectContaining({ error: "[human-required] attach machine runtime" }),
      }))
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("gates only the unready source while reconciling other dispatchable events", async () => {
    // The sample product declares house-health, so its events wait for that source to be ready.
    const socketPath = tmpSocketPath("daemon-external-event-source-scoped-readiness")
    const ledgerPath = path.join(os.tmpdir(), `external-event-source-scoped-readiness-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-source-scoped-readiness-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-source-scoped-readiness-bundles-"))
    const blocked = recordExternalEvent({ agent: "caretaker", source: "house-health", eventType: "health.observed", eventId: "blocked" }, { root: externalEventRoot })
    const ready = recordExternalEvent({ agent: "caretaker", source: "other-monitor", eventType: "health.observed", eventId: "ready" }, { root: externalEventRoot })
    const externalEventSourceReadiness = vi.fn(async (_agent: string, source: string) => {
      if (source === "house-health") throw "source runtime unavailable"
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
      externalEventRoot,
      externalEventSourceReadiness,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])

    try {
      await daemon.start()
      expect(readExternalEventRecord(blocked.recordPath)).toEqual(blocked)
      expect(readExternalEventRecord(ready.recordPath)).toMatchObject({ executionState: "running", attemptCount: 1 })
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      expect(externalEventSourceReadiness).toHaveBeenCalledWith("caretaker", "house-health")
      expect(externalEventSourceReadiness).toHaveBeenCalledWith("caretaker", "other-monitor")
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.external_event_readiness_blocked",
        meta: expect.objectContaining({ error: "source runtime unavailable" }),
      }))
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("does not require source readiness for terminal records", async () => {
    const socketPath = tmpSocketPath("daemon-terminal-event-readiness")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-terminal-readiness-root-"))
    const received = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "handled", observationRevision: "rev-1" }, { root: externalEventRoot })
    const claimed = claimExternalEvent(received.recordPath, { owner: "owner", expectedVersion: received.version, expectedGeneration: received.generation })
    commitExternalEventDisposition(claimed.recordPath, {
      owner: "owner", expectedVersion: claimed.version, expectedGeneration: claimed.generation,
      disposition: { classifiedRevision: "rev-1", classification: "expected", stewardPolicy: { kind: "current", key: "service:handled", version: 1 }, decision: "silent", reason: "expected", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] },
    })
    const externalEventSourceReadiness = vi.fn(async () => { throw new Error("should not run") })
    const { daemon } = make(socketPath, undefined, { externalEventRoot, externalEventSourceReadiness })
    try {
      await expect(daemon.start()).resolves.toBeUndefined()
      expect(externalEventSourceReadiness).not.toHaveBeenCalled()
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("durably records new and changed direct observations without claiming when readiness fails", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-direct-readiness")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-direct-readiness-root-"))
    const externalEventSourceReadiness = vi.fn(async () => { throw new Error("[agent-runnable] unlock vault") })
    const { daemon, processManager } = make(socketPath, undefined, { externalEventRoot, externalEventSourceReadiness })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const command = { kind: "external.event.submit" as const, agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "direct-new", observationRevision: "rev-1", evidence: ["service down"] }

    await expect(daemon.handleCommand(command)).rejects.toThrow(/agent-runnable/u)
    const recorded = listExternalEventStatus(externalEventRoot)[0]!
    expect(recorded).toMatchObject({ executionState: "received", attemptCount: 0 })
    const baseline = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "direct-changed", observationRevision: "baseline", evidence: ["healthy"] }, { root: externalEventRoot })
    const claimed = claimExternalEvent(baseline.recordPath, { owner: "baseline-owner", expectedVersion: baseline.version, expectedGeneration: baseline.generation })
    const handled = commitExternalEventDisposition(claimed.recordPath, {
      owner: "baseline-owner", expectedVersion: claimed.version, expectedGeneration: claimed.generation,
      disposition: { classifiedRevision: "baseline", classification: "expected", stewardPolicy: { kind: "current", key: "service:direct-changed", version: 1 }, decision: "silent", reason: "healthy baseline", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] },
    })

    await expect(daemon.handleCommand({ ...command, eventId: "direct-changed", observationRevision: "rev-2", evidence: ["service down"], transition: "changed" })).rejects.toThrow(/agent-runnable/u)
    expect(readExternalEventRecord(handled.recordPath)).toMatchObject({ executionState: "received", attemptCount: 0, observationRevision: "rev-2", version: handled.version + 1 })
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("settles an exact external-event claim when acknowledged child dispatch rejects", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-ack-rejection")
    const ledgerPath = path.join(os.tmpdir(), `external-event-ack-rejection-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-ack-rejection-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-ack-rejection-bundles-"))
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
      externalEventRoot,
      externalEventSourceReadiness: vi.fn(async () => undefined),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const dispatchToAgent = vi.fn(async () => { throw new Error("child ACK contained a secret") })
    ;(processManager as typeof processManager & { dispatchToAgent: typeof dispatchToAgent }).dispatchToAgent = dispatchToAgent

    try {
      await expect(daemon.handleCommand({
        kind: "external.event.submit",
        agent: "slugger",
        source: "house-health",
        eventType: "health.observed",
        eventId: "ack-rejected",
      })).rejects.toThrow("child ACK contained a secret")
      const [status] = listExternalEventStatus(externalEventRoot)
      expect(status).toMatchObject({
        executionState: "retry_wait",
        attemptCount: 1,
        claimOwner: null,
        lastError: "external-event private-runtime dispatch failed",
      })
      expect(dispatchToAgent).toHaveBeenCalledOnce()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("keeps daemon-owned acknowledged work alive after the caller disconnects", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-caller-disconnect")
    const ledgerPath = path.join(os.tmpdir(), `external-event-caller-disconnect-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-caller-disconnect-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-caller-disconnect-bundles-"))
    const ack = createDeferred<void>()
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
      externalEventRoot,
      externalEventSourceReadiness: vi.fn(async () => undefined),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const dispatchToAgent = vi.fn(() => ack.promise)
    ;(processManager as typeof processManager & { dispatchToAgent: typeof dispatchToAgent }).dispatchToAgent = dispatchToAgent
    let client: net.Socket | null = null

    try {
      await daemon.start()
      client = net.createConnection(socketPath)
      client.on("error", () => undefined)
      await new Promise<void>((resolve, reject) => {
        client!.once("connect", () => {
          client!.write(JSON.stringify({
            kind: "external.event.submit",
            agent: "slugger",
            source: "house-health",
            eventType: "health.observed",
            eventId: "caller-left",
          }), (error) => error ? reject(error) : resolve())
        })
        client!.once("error", reject)
      })
      await vi.waitFor(() => expect(dispatchToAgent).toHaveBeenCalledOnce())
      client.destroy()

      const running = readExternalEventRecord(listExternalEventStatus(externalEventRoot)[0]!.recordPath)
      expect(running).toMatchObject({ executionState: "running", attemptCount: 1 })
      commitExternalEventDisposition(running.recordPath, {
        owner: running.claimOwner!,
        expectedVersion: running.version,
        expectedGeneration: running.generation,
        disposition: {
          classifiedRevision: running.observationRevision,
          classification: "actionable",
          stewardPolicy: { kind: "none" },
          decision: "acted",
          reason: "The private turn finished after the submitting client disconnected.",
          nextWake: { kind: "on_change" },
          careId: null,
          awaitId: null,
          actionRefs: ["action:test"],
          verificationRefs: ["verification:test"],
        },
      })
      ack.resolve(undefined)
      await new Promise((resolve) => setTimeout(resolve, 25))

      expect(readExternalEventRecord(running.recordPath)).toMatchObject({ executionState: "handled", attemptCount: 1 })
      expect(dispatchToAgent).toHaveBeenCalledOnce()
    } finally {
      client?.destroy()
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("scans the hardened privileged spool on startup and the existing external-event reconciliation tick", async () => {
    const socketPath = tmpSocketPath("daemon-privileged-spool")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-privileged-event-root-"))
    const spoolRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-privileged-spool-root-"))
    const scanner = vi.fn(() => ({ accepted: 0, rejected: 0, replayed: 0 }))
    const { daemon } = make(socketPath, undefined, { externalEventRoot, privilegedEventSpoolRoot: spoolRoot, privilegedEventScanner: scanner })

    try {
      await daemon.start()
      expect(scanner).toHaveBeenCalledTimes(1)
      expect(scanner).toHaveBeenLastCalledWith({ spoolRoot, eventRoot: externalEventRoot })
      ;((daemon as any).externalEventReconcileTimer as { _onTimeout(): void })._onTimeout()
      await new Promise((resolve) => setImmediate(resolve))
      expect(scanner).toHaveBeenCalledTimes(2)
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(spoolRoot, { recursive: true, force: true })
    }
  })

  it.each(["caretaker", "old-caretaker"] as const)("scans the spool for the product's agent %s the daemon start set, under that name", async (running) => {
    const socketPath = tmpSocketPath("daemon-privileged-spool-product")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-privileged-product-root-"))
    const spoolRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-privileged-product-spool-"))
    const scanner = vi.fn(() => ({ accepted: 0, rejected: 0, replayed: 0 }))
    const { daemon, processManager } = make(socketPath, undefined, { externalEventRoot, privilegedEventSpoolRoot: spoolRoot, privilegedEventScanner: scanner })
    // The process list no longer names the agent (it has not started yet): the scan still follows the start's.
    processManager.listAgentSnapshots.mockImplementation(() => [{ name: "slugger" }] as never)
    prepareProductExternalEvents(externalEventRoot, [running, "slugger"])
    try {
      await daemon.start()
      expect(scanner).toHaveBeenLastCalledWith({ spoolRoot, eventRoot: externalEventRoot, agent: running })
    } finally {
      prepareProductExternalEvents(externalEventRoot, [])
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(spoolRoot, { recursive: true, force: true })
    }
  })

  it("keeps the daemon up and logs a warning when startup external-event reconciliation throws", async () => {
    const socketPath = tmpSocketPath("daemon-startup-reconcile-error")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-startup-reconcile-error-root-"))
    const spoolRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-startup-reconcile-error-spool-"))
    const scanner = vi.fn(() => { throw new Error("spool unreadable") })
    const { daemon, senseManager } = make(socketPath, undefined, { externalEventRoot, privilegedEventSpoolRoot: spoolRoot, privilegedEventScanner: scanner })

    try {
      await expect(daemon.start()).resolves.toBeUndefined()
      expect(senseManager.startAutoStartSenses).toHaveBeenCalledTimes(1)
      await vi.waitFor(() => expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.external_event_startup_reconcile_error",
        meta: { error: "spool unreadable" },
      })))
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(spoolRoot, { recursive: true, force: true })
    }
  })

  it("skips corrupt and explicitly undispatched external-event receipts during reconciliation", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-skip")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-skip-root-"))
    const disabled = recordExternalEvent({
      agent: "slugger",
      source: "house-health",
      eventType: "health.observed",
      eventId: "disabled",
    }, { root: externalEventRoot, dispatchEnabled: false })
    const corruptPath = path.join(externalEventRoot, "slugger", "house-health", "corrupt.json")
    fs.writeFileSync(corruptPath, "{bad")
    const { daemon, processManager } = make(socketPath, undefined, { externalEventRoot })

    try {
      await (daemon as any).reconcileExternalEvents()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      expect(readExternalEventRecord(disabled.recordPath)).toMatchObject({
        dispatchEnabled: false,
        executionState: "received",
      })
      expect(listExternalEventStatus(externalEventRoot)).toEqual(expect.arrayContaining([
        expect.objectContaining({ eventId: "corrupt", corrupt: true }),
        expect.objectContaining({ eventId: "disabled", dispatchEnabled: false }),
      ]))
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("dead-letters external events for an agent with no bundle on this machine once without checking readiness or dispatching", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-missing-bundle")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-missing-bundle-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-missing-bundle-bundles-"))
    const received = recordExternalEvent({
      agent: "caretaker",
      source: "house-health",
      eventType: "health.observed",
      eventId: "endpoint:https://example.test/health",
      observationRevision: "rev-missing",
    }, { root: externalEventRoot })
    const recoverableOffMachine = deadLetter({
      root: externalEventRoot,
      agent: "caretaker",
      eventId: "endpoint:https://example.test/prior-dead-letter",
      failureClass: "provider_lane_unavailable",
    })
    const externalEventSourceReadiness = vi.fn(async () => {
      throw new Error("config.runtime_credentials_unavailable")
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      externalEventRoot,
      externalEventSourceReadiness,
    })
    mockEmitNervesEvent.mockClear()

    try {
      await (daemon as any).reconcileExternalEvents()
      expect(externalEventSourceReadiness).not.toHaveBeenCalled()
      expect(processManager.startAgent).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      const dead = readExternalEventRecord(received.recordPath)
      expect(dead).toMatchObject({
        executionState: "dead_letter",
        attemptCount: 0,
        lastError: 'agent "caretaker" has no bundle or home on this machine',
      })
      // Already dead-lettered receipts for an off-machine agent stay untouched without probing readiness or recovery.
      expect(readExternalEventRecord(recoverableOffMachine.recordPath)).toEqual(recoverableOffMachine)
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_dead_lettered")).toHaveLength(1)
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_readiness_blocked")).toHaveLength(0)

      // Later reconcile ticks stay completely quiet and perform zero readiness or dispatch work.
      mockEmitNervesEvent.mockClear()
      await (daemon as any).reconcileExternalEvents()
      await (daemon as any).reconcileExternalEvents()
      expect(externalEventSourceReadiness).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      expect(readExternalEventRecord(received.recordPath).version).toBe(dead.version)
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) =>
        event.event === "daemon.external_event_dead_lettered"
        || event.event === "daemon.external_event_readiness_blocked"
        || event.event === "daemon.external_event_dispatch_error",
      )).toHaveLength(0)
      expect(listExternalEventStatus(externalEventRoot)).toEqual(expect.arrayContaining([
        expect.objectContaining({
          agent: "caretaker",
          eventId: "endpoint:https://example.test/health",
          executionState: "dead_letter",
          undispatched: false,
          lastError: 'agent "caretaker" has no bundle or home on this machine',
        }),
        expect.objectContaining({
          agent: "caretaker",
          eventId: "endpoint:https://example.test/prior-dead-letter",
          executionState: "dead_letter",
        }),
      ]))
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("dead-letters external events for an agent whose bundle is homed on another machine without checking readiness", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-homed-elsewhere")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-homed-elsewhere-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-homed-elsewhere-bundles-"))
    const machinePath = getMachineIdentityPath()
    const previousMachine = fs.existsSync(machinePath) ? fs.readFileSync(machinePath, "utf8") : null
    fs.mkdirSync(path.dirname(machinePath), { recursive: true })
    fs.writeFileSync(machinePath, JSON.stringify({
      schemaVersion: 1,
      machineId: "machine_local_host",
      createdAt: "2026-09-01T00:00:00.000Z",
      updatedAt: "2026-09-01T00:00:00.000Z",
      hostnameAliases: ["local-host"],
    }))
    const agentRoot = path.join(bundlesRoot, "caretaker.ouro")
    fs.mkdirSync(agentRoot, { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({
      version: 2,
      enabled: true,
      home: { machineId: "machine_remote_host", machineName: "remote-host", since: "2026-09-01T00:00:00.000Z" },
    }))
    const received = recordExternalEvent({
      agent: "caretaker",
      source: "house-health",
      eventType: "health.observed",
      eventId: "endpoint:https://example.test/remote",
      observationRevision: "rev-remote",
    }, { root: externalEventRoot })
    const externalEventSourceReadiness = vi.fn(async () => {
      throw new Error("should not probe readiness for an off-machine home")
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      externalEventRoot,
      externalEventSourceReadiness,
    })

    try {
      await (daemon as any).reconcileExternalEvents()
      expect(externalEventSourceReadiness).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      expect(readExternalEventRecord(received.recordPath)).toMatchObject({
        executionState: "dead_letter",
        attemptCount: 0,
        lastError: 'agent "caretaker" has no bundle or home on this machine',
      })
    } finally {
      if (previousMachine === null) fs.rmSync(machinePath, { force: true })
      else fs.writeFileSync(machinePath, previousMachine)
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("ages out a stale undispatched received event after 30 days without checking readiness while still reconciling fresh local events", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-stale-age-out")
    const ledgerPath = path.join(os.tmpdir(), `external-event-stale-age-out-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-stale-age-out-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-stale-age-out-bundles-"))
    writeProviderBundle(bundlesRoot, "caretaker")
    const sixtyDaysAgo = new Date(Date.now() - 60 * 24 * 60 * 60_000).toISOString()
    const oneDayAgo = new Date(Date.now() - 24 * 60 * 60_000).toISOString()
    const stale = recordExternalEvent({
      agent: "caretaker",
      source: "house-health",
      eventType: "health.observed",
      eventId: "endpoint:https://example.test/stale",
      observationRevision: "rev-stale",
    }, { root: externalEventRoot, now: () => sixtyDaysAgo })
    // Simulate repeated unchanged duplicates arriving before reconciliation: receivedAt stays at the original age.
    const dup = recordExternalEvent({
      agent: "caretaker",
      source: "house-health",
      eventType: "health.observed",
      eventId: "endpoint:https://example.test/stale",
      observationRevision: "rev-stale",
    }, { root: externalEventRoot, now: () => oneDayAgo })
    expect(dup).toMatchObject({ receivedAt: sixtyDaysAgo, duplicateCount: 1, attemptCount: 0 })

    const externalEventSourceReadiness = vi.fn(async () => undefined)
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      externalEventRoot,
      externalEventSourceReadiness,
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])
    mockEmitNervesEvent.mockClear()

    try {
      // With only the stale event present, readiness is never called and the record ages out once.
      await (daemon as any).reconcileExternalEvents()
      expect(externalEventSourceReadiness).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      const dead = readExternalEventRecord(stale.recordPath)
      expect(dead).toMatchObject({
        executionState: "dead_letter",
        attemptCount: 0,
        lastError: "undispatched external event aged out after 30 days without attempt",
      })
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_dead_lettered")).toHaveLength(1)

      // Status reports the aged-out record cleanly, and a second reconcile tick stays silent.
      const status = await daemon.handleCommand({ kind: "daemon.status" } as const)
      expect((status.data as { externalEvents?: Array<Record<string, unknown>> }).externalEvents).toEqual([
        expect.objectContaining({
          eventId: "endpoint:https://example.test/stale",
          executionState: "dead_letter",
          undispatched: false,
          lastError: "undispatched external event aged out after 30 days without attempt",
        }),
      ])
      mockEmitNervesEvent.mockClear()
      await (daemon as any).reconcileExternalEvents()
      expect(externalEventSourceReadiness).not.toHaveBeenCalled()
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_dead_lettered")).toHaveLength(0)

      // A fresh event for the same local agent still checks readiness and dispatches normally.
      const fresh = recordExternalEvent({
        agent: "caretaker",
        source: "house-health",
        eventType: "health.observed",
        eventId: "endpoint:https://example.test/fresh",
        observationRevision: "rev-fresh",
      }, { root: externalEventRoot })
      await (daemon as any).reconcileExternalEvents()
      expect(externalEventSourceReadiness).toHaveBeenCalledWith("caretaker", "house-health")
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      expect(readExternalEventRecord(fresh.recordPath)).toMatchObject({ executionState: "running", attemptCount: 1 })
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("caches per-pass local-agent lookups and logs a warning without dispatching if dead-lettering hits a concurrent CAS conflict", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-dead-letter-cas")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-dead-letter-cas-root-"))
    const first = recordExternalEvent({
      agent: "caretaker",
      source: "house-health",
      eventType: "health.observed",
      eventId: "a-conflict",
      observationRevision: "rev-1",
    }, { root: externalEventRoot })
    const second = recordExternalEvent({
      agent: "caretaker",
      source: "house-health",
      eventType: "health.observed",
      eventId: "b-ok",
      observationRevision: "rev-1",
    }, { root: externalEventRoot })
    const externalEventSourceReadiness = vi.fn(async () => {
      throw new Error("readiness must not run for an off-machine agent")
    })
    const hasLocalAgentBundle = vi.fn(() => {
      // Advance the first receipt concurrently after the scan read its version so deadLetterExternalEvent hits CAS mismatch.
      claimExternalEvent(first.recordPath, { owner: "competing", expectedVersion: first.version, expectedGeneration: first.generation })
      return false
    })
    const { daemon, processManager } = make(socketPath, undefined, {
      externalEventRoot,
      externalEventSourceReadiness,
      hasLocalAgentBundle,
    })
    mockEmitNervesEvent.mockClear()

    try {
      await expect((daemon as any).reconcileExternalEvents()).resolves.toBeUndefined()
      expect(hasLocalAgentBundle).toHaveBeenCalledTimes(1)
      expect(externalEventSourceReadiness).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      expect(readExternalEventRecord(second.recordPath)).toMatchObject({ executionState: "dead_letter" })
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.external_event_dead_letter_error",
        meta: expect.objectContaining({
          agent: "caretaker",
          eventId: "a-conflict",
          error: expect.stringContaining("CAS mismatch"),
        }),
      }))
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("records typed managed-runtime provenance when the final private wake is unavailable", async () => {
    const socketPath = tmpSocketPath("daemon-managed-runtime-provenance")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "managed-runtime-provenance-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "managed-runtime-provenance-bundles-"))
    writeProviderBundle(bundlesRoot, "slugger")
    let record = recordExternalEvent({
      agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "managed-runtime", observationRevision: "rev-managed",
    }, { root: externalEventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    for (let attempt = 1; attempt < 5; attempt += 1) {
      const claimedAt = new Date(Date.parse("2026-08-29T17:00:00.000Z") + (attempt * 2 - 1) * 1_000).toISOString()
      const failedAt = new Date(Date.parse(claimedAt) + 1_000).toISOString()
      const claim = claimExternalEvent(record.recordPath, {
        owner: `worker-${attempt}`, expectedVersion: record.version, expectedGeneration: 1,
        now: () => claimedAt,
      })
      record = failExternalEventAttempt(record.recordPath, {
        owner: claim.claimOwner!, expectedVersion: claim.version, expectedGeneration: 1,
        error: "temporary failure", maxAttempts: 5, baseDelayMs: 1,
        now: () => failedAt,
      })
    }
    const { daemon, processManager } = make(socketPath, bundlesRoot, { externalEventRoot })

    try {
      await (daemon as any).reconcileExternalEvents()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      expect(readExternalEventRecord(record.recordPath)).toMatchObject({
        executionState: "dead_letter",
        attemptCount: 5,
        failureProvenance: { class: "managed_runtime_unavailable", failedAt: expect.any(String) },
      })
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("records typed provider-lane provenance from the machine-coded private wake denial", async () => {
    const socketPath = tmpSocketPath("daemon-provider-lane-provenance")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "provider-lane-provenance-root-"))
    const ledgerPath = path.join(os.tmpdir(), `provider-lane-provenance-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    let record = recordExternalEvent({
      agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "provider-lane", observationRevision: "rev-provider",
    }, { root: externalEventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    for (let attempt = 1; attempt < 5; attempt += 1) {
      const claimedAt = new Date(Date.parse("2026-08-29T17:00:00.000Z") + (attempt * 2 - 1) * 1_000).toISOString()
      const failedAt = new Date(Date.parse(claimedAt) + 1_000).toISOString()
      const claim = claimExternalEvent(record.recordPath, {
        owner: `worker-${attempt}`, expectedVersion: record.version, expectedGeneration: 1, now: () => claimedAt,
      })
      record = failExternalEventAttempt(record.recordPath, {
        owner: claim.claimOwner!, expectedVersion: claim.version, expectedGeneration: 1,
        error: "temporary failure", maxAttempts: 5, baseDelayMs: 1, now: () => failedAt,
      })
    }
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    policyDeps.resolveProviderLane.mockRejectedValue(new Error("configured provider credential unavailable"))
    const { daemon, processManager } = make(socketPath, undefined, { externalEventRoot, privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      await (daemon as any).reconcileExternalEvents()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
      expect(readExternalEventRecord(record.recordPath)).toMatchObject({
        executionState: "dead_letter",
        attemptCount: 5,
        failureProvenance: { class: "provider_lane_unavailable", failedAt: expect.any(String) },
      })
      expect(readPrivateTurnLedger(ledgerPath)).toEqual([
        expect.objectContaining({ denialCode: "provider_lane_unavailable", deniedReason: "provider lane resolution failed" }),
      ])
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("revives a provider dead letter only after exact newer inner-lane readiness and only once", async () => {
    const socketPath = tmpSocketPath("daemon-provider-revival")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "provider-revival-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "provider-revival-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `provider-revival-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const dead = deadLetter({ root: externalEventRoot, eventId: "provider", failureClass: "provider_lane_unavailable" })
    const agentRoot = writeProviderBundle(bundlesRoot)
    const credentialRevision = cacheMinimaxCredential()
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      externalEventRoot,
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(dead.recordPath).recoveryGrant).toBeUndefined()

      recordProviderLaneReadiness({
        agentRoot, agentName: "slugger", lane: "inner", provider: "minimax", model: "MiniMax-M2.5", credentialRevision,
        status: "ready", checkedAt: dead.failureProvenance!.failedAt,
      })
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(dead.recordPath).executionState).toBe("dead_letter")
      expect(readExternalEventRecord(dead.recordPath).recoveryGrant).toBeUndefined()

      recordProviderLaneReadiness({
        agentRoot, agentName: "slugger", lane: "inner", provider: "minimax", model: "MiniMax-M2.5", credentialRevision: "obsolete-credential-revision",
        status: "ready", checkedAt: "2026-08-29T17:00:03.000Z",
      })
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(dead.recordPath).recoveryGrant).toBeUndefined()

      recordProviderLaneReadiness({
        agentRoot, agentName: "slugger", lane: "inner", provider: "minimax", model: "MiniMax-M2.5", credentialRevision,
        status: "failed", checkedAt: "2026-08-29T17:00:03.500Z", error: "provider still unavailable",
      })
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(dead.recordPath).recoveryGrant).toBeUndefined()

      recordProviderLaneReadiness({
        agentRoot, agentName: "slugger", lane: "inner", provider: "minimax", model: "MiniMax-M2.7", credentialRevision,
        status: "ready", checkedAt: "2026-08-29T17:00:03.000Z",
      })
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(dead.recordPath).executionState).toBe("dead_letter")
      expect(readExternalEventRecord(dead.recordPath).recoveryGrant).toBeUndefined()

      recordProviderLaneReadiness({
        agentRoot, agentName: "slugger", lane: "inner", provider: "minimax", model: "MiniMax-M2.5", credentialRevision,
        status: "ready", checkedAt: "2026-08-29T17:00:04.000Z",
      })
      await (daemon as any).reconcileExternalEvents()
      const revived = readExternalEventRecord(dead.recordPath)
      expect(revived).toMatchObject({
        executionState: "running", generation: 1, observationRevision: "rev-dead", attemptCount: 2,
        recoveryGrant: { generation: 1, consumedAt: expect.any(String) },
      })
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      const pendingDir = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
      expect(fs.readdirSync(pendingDir).filter((entry) => entry.endsWith(".json"))).toHaveLength(1)

      await (daemon as any).reconcileExternalEvents()
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      expect(fs.readdirSync(pendingDir).filter((entry) => entry.endsWith(".json"))).toHaveLength(1)
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("recovers 158 legacy provider dead letters from one current-boot readiness check in five quiet agent turns", async () => {
    const socketPath = tmpSocketPath("daemon-legacy-provider-batch")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "legacy-provider-batch-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "legacy-provider-batch-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `legacy-provider-batch-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const template = deadLetter({
      root: externalEventRoot,
      eventId: "legacy-000",
      error: "private-runtime wake denied for slugger: provider lane resolution failed",
    })
    const records = Array.from({ length: 158 }, (_, index) => {
      const eventId = `legacy-${String(index).padStart(3, "0")}`
      const recordPath = externalEventRecordPath(externalEventRoot, {
        agent: template.agent,
        source: template.source,
        eventId,
      })
      const record = {
        ...template,
        eventId,
        recordPath,
        updatedAt: "2099-01-01T00:00:00.000Z",
        version: template.version + 1,
      }
      fs.writeFileSync(recordPath, `${JSON.stringify(record, null, 2)}\n`)
      return record
    })
    const agentRoot = writeProviderBundle(bundlesRoot)
    const credentialRevision = cacheMinimaxCredential()
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router } = make(socketPath, bundlesRoot, {
      externalEventRoot,
      privateRuntimePolicyDeps: policyDeps,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    recordProviderLaneReadiness({
      agentRoot, agentName: "slugger", lane: "inner", provider: "minimax", model: "MiniMax-M2.5", credentialRevision,
      status: "ready", checkedAt: new Date(Date.now() + 1_000).toISOString(),
    })
    const resolver = vi.spyOn(providerBindingResolver, "resolveEffectiveProviderBinding")
    mockEmitNervesEvent.mockClear()

    try {
      await (daemon as any).reconcileExternalEvents()
      expect(resolver).toHaveBeenCalledTimes(1)
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(5)
      expect(router.send).not.toHaveBeenCalled()
      expect(records.every((record) => readExternalEventRecord(record.recordPath).executionState === "running")).toBe(true)
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_requeued")).toHaveLength(0)
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_private_runtime_queued")).toHaveLength(0)
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_private_runtime_batch_queued")).toHaveLength(5)
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_recovery_batch")).toHaveLength(1)
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  }, 20_000)

  it("revives managed-runtime failures from registration independently of provider readiness", async () => {
    const socketPath = tmpSocketPath("daemon-managed-revival")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "managed-revival-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "managed-revival-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `managed-revival-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const revivedCandidate = deadLetter({ root: externalEventRoot, eventId: "registered", failureClass: "managed_runtime_unavailable" })
    const stillMissing = deadLetter({ root: externalEventRoot, eventId: "missing", failureClass: "managed_runtime_unavailable" })
    const registered = make(socketPath, bundlesRoot, {
      externalEventRoot,
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
    })
    registered.processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      await (registered.daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(revivedCandidate.recordPath)).toMatchObject({
        executionState: "running", attemptCount: 2, recoveryGrant: { generation: 1 },
      })

      const missingSocket = tmpSocketPath("daemon-managed-still-missing")
      const missingRoot = fs.mkdtempSync(path.join(os.tmpdir(), "managed-still-missing-root-"))
      writeProviderBundle(bundlesRoot, "slugger")
      const missingRecord = deadLetter({ root: missingRoot, eventId: "missing-runtime", failureClass: "managed_runtime_unavailable" })
      const missing = make(missingSocket, bundlesRoot, { externalEventRoot: missingRoot })
      await (missing.daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(missingRecord.recordPath).executionState).toBe("dead_letter")
      expect(readExternalEventRecord(missingRecord.recordPath).recoveryGrant).toBeUndefined()
      expect(missing.processManager.sendToAgent).not.toHaveBeenCalled()
      fs.rmSync(missingRoot, { recursive: true, force: true })

      expect(readExternalEventRecord(stillMissing.recordPath).recoveryGrant).toMatchObject({ generation: 1 })
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("revives an execution-lease dead letter only after newer running-worker liveness", async () => {
    const socketPath = tmpSocketPath("daemon-lease-revival")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "lease-revival-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "lease-revival-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `lease-revival-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const received = recordExternalEvent({
      agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "expired-turn",
    }, { root: externalEventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    claimExternalEvent(received.recordPath, {
      owner: "lost-worker", expectedVersion: received.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:01.000Z", leaseMs: 1,
    })
    const dead = reconcileExternalEvent(received.recordPath, {
      now: () => "2026-08-29T17:00:02.000Z", maxAttempts: 1,
    })
    const relatedReceived = recordExternalEvent({
      agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "expired-turn-related",
    }, { root: externalEventRoot, now: () => "2026-08-29T17:00:00.000Z" })
    claimExternalEvent(relatedReceived.recordPath, {
      owner: "lost-worker-related", expectedVersion: relatedReceived.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:01.000Z", leaseMs: 1,
    })
    const relatedDead = reconcileExternalEvent(relatedReceived.recordPath, {
      now: () => "2026-08-29T17:00:02.000Z", maxAttempts: 1,
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      externalEventRoot,
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
    })
    processManager.listAgentSnapshots.mockReturnValue([{ ...registeredSnapshot(), status: "stopped", pid: null, startedAt: null }])

    try {
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(dead.recordPath).executionState).toBe("dead_letter")
      expect(readExternalEventRecord(relatedDead.recordPath).executionState).toBe("dead_letter")
      expect(processManager.sendToAgent).not.toHaveBeenCalled()

      processManager.listAgentSnapshots.mockReturnValue([{ ...registeredSnapshot(), startedAt: dead.failureProvenance!.failedAt }])
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(dead.recordPath).executionState).toBe("dead_letter")

      processManager.listAgentSnapshots.mockReturnValue([{ ...registeredSnapshot(), pid: null, startedAt: "2026-08-29T17:00:03.000Z" }]) // one inside the daemon has no pid
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(dead.recordPath)).toMatchObject({
        executionState: "running",
        recoveryGrant: { generation: 1 },
      })
      expect(readExternalEventRecord(relatedDead.recordPath)).toMatchObject({ executionState: "running", recoveryGrant: { generation: 1 } })
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      const pendingDir = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
      const pending = fs.readFileSync(path.join(pendingDir, fs.readdirSync(pendingDir).find((entry) => entry.endsWith(".json"))!), "utf8")
      expect(pending).toContain("Inspect the current system state before taking any action")

      await (daemon as any).reconcileExternalEvents()
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("quietly preserves a consumed recovery grant across repeated reconciliation", async () => {
    const socketPath = tmpSocketPath("daemon-consumed-recovery")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "consumed-recovery-root-"))
    const dead = deadLetter({ root: externalEventRoot, eventId: "consumed", failureClass: "provider_lane_unavailable" })
    const revived = (await import("../../../heart/external-events/router")).reviveExternalEventAfterRecovery(dead.recordPath, {
      expectedVersion: dead.version, expectedGeneration: 1,
      evidence: { class: "provider_lane_unavailable", observedAt: "2026-08-29T17:00:03.000Z" },
      now: () => "2026-08-29T17:00:04.000Z",
    })
    expect(revived.revived).toBe(true)
    const recoveryClaim = claimExternalEvent(dead.recordPath, {
      owner: "recovery-worker", expectedVersion: revived.record.version, expectedGeneration: 1,
      now: () => "2026-08-29T17:00:05.000Z",
    })
    const deadAgain = failExternalEventAttempt(dead.recordPath, {
      owner: "recovery-worker", expectedVersion: recoveryClaim.version, expectedGeneration: 1,
      error: "provider still unavailable", failureClass: "provider_lane_unavailable", maxAttempts: 1,
      now: () => "2026-08-29T17:00:06.000Z",
    })
    const { daemon } = make(socketPath, undefined, { externalEventRoot })
    const restarted = make(tmpSocketPath("daemon-consumed-recovery-restarted"), undefined, { externalEventRoot }).daemon
    mockEmitNervesEvent.mockClear()

    try {
      await (daemon as any).reconcileExternalEvents()
      await (restarted as any).reconcileExternalEvents()
      expect(readExternalEventRecord(deadAgain.recordPath)).toEqual(deadAgain)
      expect(mockEmitNervesEvent.mock.calls.some(([event]) =>
        event.event === "daemon.external_event_recovery_ineligible" || event.event === "daemon.external_event_recovery_error",
      )).toBe(false)
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("contains provider resolver failures to their dead letters and continues reconciliation", async () => {
    const socketPath = tmpSocketPath("daemon-provider-resolver-failure")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "resolver-failure-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "resolver-failure-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `resolver-failure-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    writeProviderBundle(bundlesRoot, "other")
    const firstDead = deadLetter({ root: externalEventRoot, eventId: "a-dead", failureClass: "provider_lane_unavailable" })
    const secondDead = deadLetter({ root: externalEventRoot, eventId: "b-dead", failureClass: "provider_lane_unavailable" })
    const otherDead = deadLetter({ root: externalEventRoot, agent: "other", eventId: "c-dead", failureClass: "provider_lane_unavailable" })
    const due = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "z-due" }, { root: externalEventRoot })
    vi.spyOn(providerBindingResolver, "resolveEffectiveProviderBinding")
      .mockImplementationOnce(() => { throw "string resolver failure" })
      .mockImplementationOnce(() => { throw new Error("resolver exploded") })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      externalEventRoot,
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    mockEmitNervesEvent.mockClear()

    try {
      await expect((daemon as any).reconcileExternalEvents()).resolves.toBeUndefined()
      expect(readExternalEventRecord(firstDead.recordPath).executionState).toBe("dead_letter")
      expect(readExternalEventRecord(secondDead.recordPath).executionState).toBe("dead_letter")
      expect(readExternalEventRecord(otherDead.recordPath).executionState).toBe("dead_letter")
      expect(readExternalEventRecord(due.recordPath)).toMatchObject({ executionState: "running", attemptCount: 1 })
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      expect(mockEmitNervesEvent.mock.calls.filter(([event]) => event.event === "daemon.external_event_recovery_error").map(([event]) => event.meta.error)).toEqual([
        "string resolver failure",
        "resolver exploded",
      ])
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("coalesces one source's incident receipts into one turn with independently fenced leases", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-batch")
    const ledgerPath = path.join(os.tmpdir(), `external-event-batch-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-batch-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-batch-bundles-"))
    const events = ["books", "jellyfin", "sonarr"].map((eventId) => recordExternalEvent({
      agent: "slugger", source: "house-health", eventType: "health.observed", eventId, observationRevision: `rev-${eventId}`, evidence: [`${eventId} is unavailable`],
    }, { root: externalEventRoot }))
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "allow"),
      externalEventRoot,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      await daemon.start()
      expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
      const message = processManager.sendToAgent.mock.calls[0]![1] as any
      expect([message.externalEvent, ...message.externalEvent.relatedEvents]).toHaveLength(3)
      expect([message.externalEvent, ...message.externalEvent.relatedEvents].map((event: any) => event.eventId).sort()).toEqual(["books", "jellyfin", "sonarr"])
      for (const event of events) expect(readExternalEventRecord(event.recordPath)).toMatchObject({ executionState: "running", attemptCount: 1 })
      const pendingDir = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
      expect(fs.readdirSync(pendingDir).filter((entry) => entry.endsWith(".json"))).toHaveLength(3)
      for (const [index, lease] of [message.externalEvent, ...message.externalEvent.relatedEvents].entries()) {
        const current = readExternalEventRecord(lease.recordPath)
        commitExternalEventDisposition(current.recordPath, {
          owner: lease.claimOwner, expectedVersion: current.version, expectedGeneration: lease.generation,
          disposition: {
            classifiedRevision: lease.observationRevision, classification: "expected", stewardPolicy: { kind: "current", key: `service:${lease.eventId}`, version: index + 1 },
            decision: "silent", reason: `${lease.eventId} is expected off.`, nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [],
          },
        })
      }
      expect(listExternalEventStatus(externalEventRoot).map((status) => ({ eventId: status.eventId, state: status.executionState, policy: status.stewardPolicy }))).toEqual([
        { eventId: "books", state: "handled", policy: { kind: "current", key: "service:books", version: 1 } },
        { eventId: "jellyfin", state: "handled", policy: { kind: "current", key: "service:jellyfin", version: 2 } },
        { eventId: "sonarr", state: "handled", policy: { kind: "current", key: "service:sonarr", version: 3 } },
      ])
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("releases earlier batch claims when a later receipt cannot be claimed", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-partial-claim")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-partial-claim-root-"))
    const first = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "first" }, { root: externalEventRoot })
    const second = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "second" }, { root: externalEventRoot })
    claimExternalEvent(second.recordPath, {
      owner: "competing-worker",
      expectedVersion: second.version,
      expectedGeneration: second.generation,
    })
    const { daemon, processManager } = make(socketPath, undefined, { externalEventRoot })

    try {
      await expect((daemon as any).dispatchExternalEvents([first, second])).rejects.toThrow("External event CAS mismatch")
      expect(readExternalEventRecord(first.recordPath)).toMatchObject({
        executionState: "retry_wait",
        attemptCount: 1,
        claimOwner: null,
        claimExpiresAt: null,
      })
      expect(readExternalEventRecord(second.recordPath)).toMatchObject({ executionState: "running", claimOwner: "competing-worker" })
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("fails only still-owned batch claims when a denial has no prose", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-proseless-denial")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-proseless-denial-root-"))
    const first = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "first" }, { root: externalEventRoot })
    const second = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "second" }, { root: externalEventRoot })
    const { daemon } = make(socketPath, undefined, { externalEventRoot })
    vi.spyOn(daemon as any, "handlePrivateRuntimeWake").mockImplementation(async (_command: unknown, _fallback: unknown, lease: any) => {
      const related = readExternalEventRecord(lease.relatedEvents[0].recordPath)
      commitExternalEventDisposition(related.recordPath, {
        owner: related.claimOwner!, expectedVersion: related.version, expectedGeneration: related.generation,
        disposition: { classifiedRevision: related.observationRevision, classification: "expected", stewardPolicy: { kind: "none" }, decision: "silent", reason: "Handled concurrently.", nextWake: { kind: "on_change" }, careId: null, awaitId: null, actionRefs: [], verificationRefs: [] },
      })
      return { ok: true, data: { decision: { executable: false } } }
    })

    try {
      await expect((daemon as any).dispatchExternalEvents([first, second])).rejects.toThrow("external-event private turn was denied")
      expect(readExternalEventRecord(first.recordPath)).toMatchObject({ executionState: "retry_wait", lastError: "external-event private-runtime dispatch failed" })
      expect(readExternalEventRecord(second.recordPath)).toMatchObject({ executionState: "handled" })
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("records non-Error external-event dispatch failures without losing the claim", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-string-failure")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-string-failure-root-"))
    const received = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.observed", eventId: "books" }, { root: externalEventRoot })
    const { daemon } = make(socketPath, undefined, { externalEventRoot })
    vi.spyOn(daemon as any, "handlePrivateRuntimeWake").mockRejectedValue("string failure")

    try {
      await expect((daemon as any).dispatchExternalEvents([received])).rejects.toBe("string failure")
      expect(readExternalEventRecord(received.recordPath)).toMatchObject({ executionState: "retry_wait", lastError: "external-event private-runtime dispatch failed" })
    } finally {
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
    }
  })

  it("durably schedules a retry when startup dispatch is denied", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-retry")
    const ledgerPath = path.join(os.tmpdir(), `external-event-retry-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-retry-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-retry-bundles-"))
    const received = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.sweep_observed", eventId: "sweep" }, { root: externalEventRoot })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "deny"),
      externalEventRoot,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      await daemon.start()
      expect(readExternalEventRecord(received.recordPath)).toMatchObject({
        executionState: "retry_wait",
        attemptCount: 1,
        claimOwner: null,
        claimExpiresAt: null,
        nextAttemptAt: expect.any(String),
        lastError: "external-event private-runtime dispatch failed",
      })
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
      fs.rmSync(ledgerPath, { force: true })
    }
  })

  it("dispatches a cached retry_wait record once its time passes without a file change, and does not re-read unchanged records", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-cached-retry")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-cached-retry-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-cached-retry-bundles-"))
    const t0 = "2026-01-01T00:00:00.000Z"
    const received = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.sweep_observed", eventId: "sweep" }, { root: externalEventRoot, now: () => t0 })
    const claimed = claimExternalEvent(received.recordPath, { owner: "o1", expectedVersion: received.version, expectedGeneration: received.generation, now: () => t0 })
    const waiting = failExternalEventAttempt(claimed.recordPath, { owner: "o1", expectedVersion: claimed.version, expectedGeneration: claimed.generation, error: "boom", now: () => t0 })
    expect(waiting.executionState).toBe("retry_wait")
    const { daemon, processManager } = make(socketPath, bundlesRoot, { externalEventRoot })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const scanCache = (daemon as any).externalEventScanCache as { scan(root: string): unknown[] }
    const scan = vi.spyOn(scanCache, "scan")
    vi.useFakeTimers({ toFake: ["Date"] })

    try {
      vi.setSystemTime(new Date("2025-12-31T00:00:00.000Z"))
      await (daemon as any).reconcileExternalEvents()
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(received.recordPath)).toMatchObject({ executionState: "retry_wait", version: waiting.version })
      expect(scan).toHaveBeenCalledTimes(2)

      vi.setSystemTime(new Date("2026-01-01T00:01:00.000Z"))
      await (daemon as any).reconcileExternalEvents()
      expect(readExternalEventRecord(received.recordPath)).toMatchObject({ attemptCount: 2 })
    } finally {
      vi.useRealTimers()
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("recovers an expired external-event claim on startup without losing the receipt", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-expired")
    const externalEventRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-expired-root-"))
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "external-event-expired-bundles-"))
    const received = recordExternalEvent({ agent: "slugger", source: "house-health", eventType: "health.sweep_observed", eventId: "sweep" }, {
      root: externalEventRoot,
      now: () => "2026-01-01T00:00:00.000Z",
    })
    claimExternalEvent(received.recordPath, {
      owner: "crashed-daemon",
      expectedVersion: received.version,
      expectedGeneration: received.generation,
      leaseMs: 1,
      now: () => "2026-01-01T00:00:00.000Z",
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { externalEventRoot })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    try {
      await daemon.start()
      expect(readExternalEventRecord(received.recordPath)).toMatchObject({
        executionState: "retry_wait",
        attemptCount: 1,
        claimOwner: null,
        claimExpiresAt: null,
        nextAttemptAt: expect.any(String),
        lastError: expect.stringContaining("execution lease expired"),
      })
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
    } finally {
      await daemon.stop()
      fs.rmSync(externalEventRoot, { recursive: true, force: true })
      fs.rmSync(bundlesRoot, { recursive: true, force: true })
    }
  })

  it("queues external events without waking and uses the default CLI receipt root", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-no-wake")
    const home = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-external-event-home-"))
    const previousHome = process.env.HOME
    process.env.HOME = home
    try {
      const { daemon, processManager, router } = make(socketPath, undefined, { externalEventRoot: null })
      const response = await daemon.handleCommand({
        kind: "external.event.submit",
        agent: "slugger",
        source: "app-store-connect",
        eventType: "feedback.created",
        eventId: "feedback-no-wake",
        wake: false,
      } as const)

      expect(response).toMatchObject({
        ok: true,
        message: "updated external event app-store-connect/feedback-no-wake without wake",
        data: {
          wake: null,
          event: expect.objectContaining({
            recordPath: path.join(home, ".ouro-cli", "daemon", "external-events", "slugger", "app-store-connect", "feedback-no-wake.json"),
          }),
        },
      })
      expect(router.send).not.toHaveBeenCalled()
      expect(processManager.startAgent).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      // The daemon's status reads the same default root, so the queued event is visible there.
      const status = await daemon.handleCommand({ kind: "daemon.status" } as const)
      expect((status.data as { externalEvents?: Array<{ eventId: string }> }).externalEvents).toEqual([expect.objectContaining({ eventId: "feedback-no-wake" })])
    } finally {
      if (previousHome === undefined) {
        delete process.env.HOME
      } else {
        process.env.HOME = previousHome
      }
      fs.rmSync(home, { recursive: true, force: true })
    }
  })

  it("falls back to Date.now when queuing external events with malformed timestamps", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-invalid-timestamp")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-external-event-invalid-timestamp-bundles-"))
    const { daemon } = make(socketPath, bundlesRoot)
    const nowSpy = vi.spyOn(Date, "now").mockReturnValue(123456)

    ;(daemon as any).queueExternalEventForPrivateRuntime({
      schemaVersion: 1,
      agent: "slugger",
      source: "app-store-connect",
      eventType: "feedback.created",
      eventId: "feedback-bad-time",
      summary: null,
      evidence: [],
      payloadPath: null,
      priority: "high",
      receivedAt: "not-a-date",
      recordPath: "/tmp/feedback-bad-time.json",
      duplicateCount: 0,
      updatedAt: "2026-07-07T00:00:00.000Z",
    })

    const pendingDir = path.join(bundlesRoot, "slugger.ouro", "state", "pending", "self", "inner", "dialog")
    const pendingFiles = fs.readdirSync(pendingDir).filter((entry) => entry.endsWith(".json"))
    expect(pendingFiles).toHaveLength(1)
    const pending = JSON.parse(fs.readFileSync(path.join(pendingDir, pendingFiles[0]), "utf-8"))
    expect(pending.timestamp).toBe(123456)

    nowSpy.mockRestore()
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("uses a defensive wake-skipped label when an external-event wake has no message", async () => {
    const socketPath = tmpSocketPath("daemon-external-event-wake-fallback")
    const externalEventRoot = path.join(os.tmpdir(), `external-events-${Date.now()}-${Math.random().toString(16).slice(2)}`)
    const { daemon, processManager } = make(socketPath, undefined, { externalEventRoot })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    vi.spyOn(daemon as any, "handlePrivateRuntimeWake").mockResolvedValue({ ok: true })

    const response = await daemon.handleCommand({
      kind: "external.event.submit",
      agent: "slugger",
      source: "app-store-connect",
      eventType: "feedback.created",
      eventId: "feedback-wake-fallback",
    } as const)

    expect(response).toMatchObject({
      ok: true,
      message: expect.stringMatching(/^queued external event app-store-connect\/feedback-wake-fallback as external-event:.*; wake skipped$/u),
      data: {
        wake: { ok: true },
      },
    })
    fs.rmSync(externalEventRoot, { recursive: true, force: true })
  })

  it("records one task-poke allow decision before starting model-backed private work", async () => {
    const socketPath = tmpSocketPath("daemon-task-poke-allowed")
    const ledgerPath = path.join(os.tmpdir(), `task-poke-allowed-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    processManager.startAgent.mockImplementationOnce(async () => {
      expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
    })

    const poke = await daemon.handleCommand({ kind: "task.poke", agent: "slugger", taskId: "habit-heartbeat" })

    expect(poke).toMatchObject({
      ok: true,
      message: "queued poke msg-1",
      data: { id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(1)
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
      expect.objectContaining({
        idempotencyKey: "task-poke:slugger:habit-heartbeat:msg-1",
        triggerSource: "task-poke",
        originRefs: [
          { kind: "task", id: "habit-heartbeat" },
          { kind: "queue-receipt", id: "msg-1" },
          { kind: "daemon-command", id: "task.poke" },
        ],
      }),
      expect.any(Object),
    )
    const ledgerRows = readPrivateTurnLedger(ledgerPath)
    expect(ledgerRows).toHaveLength(1)
    expect(ledgerRows[0]).toMatchObject({
      agent: "slugger",
      origin: "daemon.private.wake",
      result: "allow",
      executable: true,
      triggerSource: "task-poke",
      idempotencyKey: "task-poke:slugger:habit-heartbeat:msg-1",
      ledgerLocator: { path: ledgerPath, line: 1 },
    })
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).not.toHaveBeenCalledWith("slugger", { type: "poke", taskId: "habit-heartbeat" })
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", {
      type: "poke",
      taskId: "habit-heartbeat",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        triggerSource: "task-poke",
        idempotencyKey: "task-poke:slugger:habit-heartbeat:msg-1",
      }),
    })
    expect(policyDeps.evaluatePolicy.mock.invocationCallOrder[0]).toBeLessThan(
      processManager.startAgent.mock.invocationCallOrder[0]!,
    )
  })

  it("does not execute duplicate allowed task-poke private wakes for the same idempotency key", async () => {
    const socketPath = tmpSocketPath("daemon-task-poke-duplicate")
    const ledgerPath = path.join(os.tmpdir(), `task-poke-duplicate-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router, scheduler } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const command = { kind: "task.poke", agent: "slugger", taskId: "habit-heartbeat" } as const

    const firstPoke = await daemon.handleCommand(command)
    const duplicatePoke = await daemon.handleCommand(command)

    expect(firstPoke).toMatchObject({ ok: true, message: "queued poke msg-1" })
    expect(duplicatePoke).toMatchObject({ ok: true, message: "queued poke msg-1" })
    expect(router.send).toHaveBeenCalledTimes(2)
    expect(scheduler.recordTaskRun).toHaveBeenCalledTimes(2)
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(2)
    expect(processManager.startAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).not.toHaveBeenCalledWith("slugger", { type: "poke", taskId: "habit-heartbeat" })
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", expect.objectContaining({
      type: "poke",
      taskId: "habit-heartbeat",
      privateTurnDecision: expect.objectContaining({
        idempotencyKey: "task-poke:slugger:habit-heartbeat:msg-1",
      }),
    }))
    expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
  })

  it("executes later task pokes with distinct queue receipts instead of duplicate-denying the task forever", async () => {
    const socketPath = tmpSocketPath("daemon-task-poke-distinct-receipts")
    const ledgerPath = path.join(os.tmpdir(), `task-poke-distinct-receipts-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router, scheduler } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    router.send
      .mockResolvedValueOnce({ id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" })
      .mockResolvedValueOnce({ id: "msg-2", queuedAt: "2026-03-05T23:05:00.000Z" })

    const firstPoke = await daemon.handleCommand({ kind: "task.poke", agent: "slugger", taskId: "habit-heartbeat" })
    const laterPoke = await daemon.handleCommand({ kind: "task.poke", agent: "slugger", taskId: "habit-heartbeat" })

    expect(firstPoke).toMatchObject({ ok: true, message: "queued poke msg-1" })
    expect(laterPoke).toMatchObject({ ok: true, message: "queued poke msg-2" })
    expect(router.send).toHaveBeenCalledTimes(2)
    expect(scheduler.recordTaskRun).toHaveBeenCalledTimes(2)
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(2)
    expect(processManager.startAgent).toHaveBeenCalledTimes(2)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(2)
    expect(processManager.sendToAgent).toHaveBeenNthCalledWith(1, "slugger", expect.objectContaining({
      type: "poke",
      taskId: "habit-heartbeat",
      privateTurnDecision: expect.objectContaining({
        idempotencyKey: "task-poke:slugger:habit-heartbeat:msg-1",
      }),
    }))
    expect(processManager.sendToAgent).toHaveBeenNthCalledWith(2, "slugger", expect.objectContaining({
      type: "poke",
      taskId: "habit-heartbeat",
      privateTurnDecision: expect.objectContaining({
        idempotencyKey: "task-poke:slugger:habit-heartbeat:msg-2",
      }),
    }))
    const ledgerRows = readPrivateTurnLedger(ledgerPath)
    expect(ledgerRows).toHaveLength(2)
    expect(ledgerRows.map((row) => row.idempotencyKey)).toEqual([
      "task-poke:slugger:habit-heartbeat:msg-1",
      "task-poke:slugger:habit-heartbeat:msg-2",
    ])
  })

  it("keeps task pokes queue-only for unknown private-runtime agents before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-task-poke-unknown")
    const ledgerPath = path.join(os.tmpdir(), `task-poke-unknown-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router, scheduler } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("slugger")])

    const poke = await daemon.handleCommand({ kind: "task.poke", agent: "ghost", taskId: "habit-heartbeat" })

    expect(poke).toMatchObject({ ok: true, message: "queued poke msg-1" })
    expect(router.send).toHaveBeenCalledTimes(1)
    expect(router.send).toHaveBeenCalledWith(expect.objectContaining({
      to: "ghost",
      taskRef: "habit-heartbeat",
    }))
    expect(scheduler.recordTaskRun).toHaveBeenCalledWith("ghost", "habit-heartbeat")
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("rejects malformed task-poke payloads before queueing or policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-task-poke-invalid")
    const ledgerPath = path.join(os.tmpdir(), `task-poke-invalid-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router, scheduler } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({ kind: "task.poke", agent: "slugger" } as unknown as never)

    expect(poke).toEqual({
      ok: false,
      error: "Invalid task.poke payload: expected non-empty string fields 'agent' and 'taskId'.",
    })
    expect(router.send).not.toHaveBeenCalled()
    expect(scheduler.recordTaskRun).not.toHaveBeenCalled()
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("records a task-poke allow decision but does not notify the worker when start fails", async () => {
    const socketPath = tmpSocketPath("daemon-task-poke-start-fails")
    const ledgerPath = path.join(os.tmpdir(), `task-poke-start-fails-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager, router, scheduler } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    processManager.startAgent.mockRejectedValueOnce(new Error("agent start boom"))

    await expect(daemon.handleCommand({ kind: "task.poke", agent: "slugger", taskId: "habit-heartbeat" }))
      .rejects.toThrow("agent start boom")

    expect(router.send).toHaveBeenCalledWith(expect.objectContaining({
      to: "slugger",
      taskRef: "habit-heartbeat",
    }))
    expect(scheduler.recordTaskRun).toHaveBeenCalledWith("slugger", "habit-heartbeat")
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(1)
    expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("routes habit pokes through private-runtime policy and denies without direct habit delivery", async () => {
    const socketPath = tmpSocketPath("daemon-habit-poke-denied")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-habit-poke-denied-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `habit-poke-denied-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "deny")
    writeHabitFile({
      bundlesRoot,
      agent: "slugger",
      habitName: "heartbeat",
      cadence: "30m",
      lastRun: null,
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "heartbeat",
      trigger: "overdue",
    })

    expect(poke).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: default policy deny",
      data: {
        decision: expect.objectContaining({
          agent: "slugger",
          origin: "daemon.private.wake",
          result: "deny",
          executable: false,
          triggerSource: "habit-overdue",
          budgetClass: "scheduled",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
      expect.objectContaining({
        agent: "slugger",
        origin: "daemon.private.wake",
        reason: "habit heartbeat fired by overdue",
        triggerSource: "habit-overdue",
        budgetClass: "scheduled",
        idempotencyKey: "habit:slugger:heartbeat:overdue:overdue:first-run:30m",
        originRefs: [
          { kind: "habit", id: "heartbeat" },
          { kind: "habit-trigger", id: "overdue" },
          { kind: "habit-occurrence", id: "overdue:first-run:30m" },
          { kind: "daemon-command", id: "habit.poke" },
        ],
      }),
      expect.any(Object),
    )
    expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("records native habit attempts durably and rejects an overlapping occurrence", async () => {
    const socketPath = tmpSocketPath("daemon-native-habit")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-native-habit-bundles-"))
    writeHabitFile({ bundlesRoot, agent: "caretaker", habitName: "house-health", cadence: "15m", lastRun: null })
    const deferred = createDeferred<{ ok: boolean; message: string }>()
    const nativeHabitRunner = vi.fn(() => deferred.promise)
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      nativeHabitRunner,
      nativeHabitMatch: (agent: string, habitName: string) => agent === "caretaker" && habitName === "house-health",
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])
    const command = { kind: "habit.poke", agent: "caretaker", habitName: "house-health", trigger: "overdue", occurrenceId: "overdue:slot-1" } as const

    const first = daemon.handleCommand(command)
    await vi.waitFor(() => expect(nativeHabitRunner).toHaveBeenCalledOnce())
    expect(nativeHabitRunner).toHaveBeenCalledWith(expect.objectContaining({
      occurrenceId: "overdue:slot-1",
      runnerId: expect.stringMatching(/^[0-9a-f-]{36}$/u),
    }))
    await expect(daemon.handleCommand({ ...command, occurrenceId: "overdue:slot-2" })).resolves.toEqual({
      ok: true,
      message: "skipped overlapping native habit occurrence overdue:slot-2",
    })
    deferred.resolve({ ok: true, message: "health sweep complete" })
    await expect(first).resolves.toEqual({ ok: true, message: "health sweep complete" })

    const agentRoot = path.join(bundlesRoot, "caretaker.ouro")
    expect(readHabitLastRun(agentRoot, "house-health")).toMatch(/^\d{4}-/u)
    expect(listHabitRunReceipts(agentRoot)).toEqual([expect.objectContaining({
      habitName: "house-health",
      trigger: "overdue",
      operationId: "overdue:slot-1",
      outcome: "no_change",
    })])
  })

  it("rejects a public cron string but runs a verifier-authenticated scheduler command", async () => {
    const socketPath = tmpSocketPath("daemon-authenticated-scheduler-habit")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-authenticated-scheduler-habit-bundles-"))
    writeHabitFile({ bundlesRoot, agent: "caretaker", habitName: "house-health", cadence: "15m", lastRun: null })
    const origin = { slot: "2026-08-21T07:15:00.000Z", schedulerRunId: "11111111-1111-4111-8111-111111111111", invocationPid: 101, parentPid: 42, parentStartTime: "8001", invocationStartTime: "9001", proofMac: "a".repeat(64), occurrenceId: "cron:2026-08-21T07:15:00.000Z", scenarioHandleDigest: null }
    const nativeHabitRunner = vi.fn(async () => ({ ok: true, message: "health sweep complete" }))
    const schedulerFireVerifier = vi.fn(() => origin)
    let consumed = false
    const schedulerFireConsumer = vi.fn(() => {
      if (consumed) throw new Error("scheduler fire replay rejected")
      consumed = true
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { nativeHabitRunner, nativeHabitMatch: () => true, schedulerFireVerifier, schedulerFireConsumer })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])
    await expect(daemon.handleCommand({ kind: "habit.poke", agent: "caretaker", habitName: "house-health", trigger: "cron" })).resolves.toEqual({ ok: false, error: "cron habit 'house-health' requires authenticated Supercronic provenance" })
    const privateCommand = { kind: "habit.scheduler-fire", agent: "caretaker", habitName: "house-health", trigger: "cron", occurrenceId: origin.occurrenceId, scenarioHandleDigest: "b".repeat(64), ...origin } as const
    await expect(daemon.handleCommand(privateCommand)).resolves.toEqual({ ok: true, message: "health sweep complete" })
    await expect(daemon.handleCommand(privateCommand)).resolves.toEqual({ ok: false, error: "scheduler fire replay rejected" })
    expect(schedulerFireVerifier).toHaveBeenCalledWith(privateCommand)
    expect(schedulerFireConsumer).toHaveBeenCalledTimes(2)
    expect(nativeHabitRunner).toHaveBeenCalledOnce()
    expect(nativeHabitRunner).toHaveBeenCalledWith(expect.objectContaining({ trigger: "cron", occurrenceId: origin.occurrenceId, schedulerOrigin: expect.objectContaining({ schedulerRunId: origin.schedulerRunId }) }))
  })

  it("asks for scheduler provenance only for the product's attested habit", async () => {
    const socketPath = tmpSocketPath("daemon-unattested-cron-habit")
    const { daemon } = make(socketPath)
    // slugger is no product's agent, and the caretaker's other habits need no proof: both go the core route.
    for (const command of [
      { kind: "habit.poke", agent: "slugger", habitName: "house-health", trigger: "cron" },
      { kind: "habit.poke", agent: "caretaker", habitName: "heartbeat", trigger: "cron" },
    ] as const) {
      await expect(daemon.handleCommand(command)).resolves.toEqual({ ok: false, error: `No managed agent '${command.agent}' is registered with daemon-managed private runtime.` })
    }
    await expect(daemon.handleCommand({ kind: "habit.poke", agent: "caretaker", habitName: "house-health", trigger: "cron" })).resolves.toEqual({ ok: false, error: "cron habit 'house-health' requires authenticated Supercronic provenance" })
  })

  it("fails closed when scheduler authentication is configured without durable consumption", async () => {
    const socketPath = tmpSocketPath("daemon-scheduler-without-consumer")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-scheduler-without-consumer-bundles-"))
    const schedulerFireVerifier = vi.fn()
    const nativeHabitRunner = vi.fn()
    const { daemon } = make(socketPath, bundlesRoot, { schedulerFireVerifier, nativeHabitRunner, nativeHabitMatch: () => true })
    await expect(daemon.handleCommand({
      kind: "habit.scheduler-fire", agent: "caretaker", habitName: "house-health", trigger: "cron",
      slot: "2026-08-21T07:15:00.000Z", occurrenceId: "cron:2026-08-21T07:15:00.000Z", schedulerRunId: "11111111-1111-4111-8111-111111111111",
      invocationPid: 101, parentPid: 42, parentStartTime: "8001", invocationStartTime: "9001", proofMac: "a".repeat(64), scenarioHandleDigest: null,
    })).resolves.toEqual({ ok: false, error: "authenticated scheduler fire is unavailable" })
    expect(schedulerFireVerifier).not.toHaveBeenCalled()
    expect(nativeHabitRunner).not.toHaveBeenCalled()
  })

  it("redacts a non-Error scheduler authentication failure into its exact public message", async () => {
    const socketPath = tmpSocketPath("daemon-scheduler-non-error")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-scheduler-non-error-bundles-"))
    const schedulerFireVerifier = vi.fn(() => { throw "scheduler proof rejected" })
    const schedulerFireConsumer = vi.fn()
    const { daemon } = make(socketPath, bundlesRoot, { schedulerFireVerifier, schedulerFireConsumer })

    await expect(daemon.handleCommand({
      kind: "habit.scheduler-fire", agent: "caretaker", habitName: "house-health", trigger: "cron",
      slot: "2026-08-21T07:15:00.000Z", occurrenceId: "cron:2026-08-21T07:15:00.000Z", schedulerRunId: "11111111-1111-4111-8111-111111111111",
      invocationPid: 101, parentPid: 42, parentStartTime: "8001", invocationStartTime: "9001", proofMac: "a".repeat(64), scenarioHandleDigest: null,
    })).resolves.toEqual({ ok: false, error: "scheduler proof rejected" })
    expect(schedulerFireConsumer).not.toHaveBeenCalled()
  })

  it("derives a fallback occurrence for an ad-hoc native habit and records a declined run", async () => {
    const socketPath = tmpSocketPath("daemon-native-habit-fallback")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-native-habit-fallback-bundles-"))
    writeHabitFile({ bundlesRoot, agent: "caretaker", habitName: "house-health", cadence: "15m", lastRun: null })
    const nativeHabitRunner = vi.fn(async () => null)
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      nativeHabitRunner,
      nativeHabitMatch: (agent: string, habitName: string) => agent === "caretaker" && habitName === "house-health",
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])

    await expect(daemon.handleCommand({
      kind: "habit.poke",
      agent: "caretaker",
      habitName: "house-health",
    })).resolves.toEqual({ ok: false, error: "native habit runner declined a matched habit" })

    expect(nativeHabitRunner).toHaveBeenCalledWith({
      agent: "caretaker",
      habitName: "house-health",
      trigger: "poke",
      occurrenceId: "poke:caretaker:house-health",
      runnerId: expect.stringMatching(/^[0-9a-f-]{36}$/u),
    })
    expect(listHabitRunReceipts(path.join(bundlesRoot, "caretaker.ouro"))).toEqual([
      expect.objectContaining({
        operationId: "poke:caretaker:house-health",
        outcome: "error",
        errors: ["native habit runner declined a matched habit"],
      }),
    ])
  })

  it.each([
    ["Error", () => { throw new Error("runner Error") }, "runner Error"],
    ["string", () => { throw "runner string" }, "runner string"],
  ] as const)("records a native habit runner %s throw as a failed attempt", async (_kind, run, expectedError) => {
    const socketPath = tmpSocketPath(`daemon-native-habit-throw-${_kind}`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-native-habit-throw-${_kind}-bundles-`))
    writeHabitFile({ bundlesRoot, agent: "caretaker", habitName: "house-health", cadence: "15m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      nativeHabitRunner: vi.fn(run),
      nativeHabitMatch: () => true,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])

    await expect(daemon.handleCommand({
      kind: "habit.poke",
      agent: "caretaker",
      habitName: "house-health",
      trigger: "overdue",
      occurrenceId: `cron:${_kind}`,
    })).resolves.toEqual({ ok: false, error: expectedError })
    expect(listHabitRunReceipts(path.join(bundlesRoot, "caretaker.ouro"))).toEqual([
      expect.objectContaining({ outcome: "error", errors: [expectedError] }),
    ])
  })

  it.each([
    ["error", { ok: false, error: "explicit failure" }, "explicit failure"],
    ["message", { ok: false, message: "message failure" }, "message failure"],
    ["default", { ok: false }, "native habit failed"],
  ] as const)("records the native habit runner %s failure detail", async (kind, runnerResult, expectedError) => {
    const socketPath = tmpSocketPath(`daemon-native-habit-result-${kind}`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-native-habit-result-${kind}-bundles-`))
    writeHabitFile({ bundlesRoot, agent: "caretaker", habitName: "house-health", cadence: "15m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      nativeHabitRunner: vi.fn(async () => runnerResult),
      nativeHabitMatch: () => true,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])

    await expect(daemon.handleCommand({
      kind: "habit.poke",
      agent: "caretaker",
      habitName: "house-health",
      trigger: "overdue",
      occurrenceId: `cron:${kind}`,
    })).resolves.toEqual(runnerResult)
    expect(listHabitRunReceipts(path.join(bundlesRoot, "caretaker.ouro"))).toEqual([
      expect.objectContaining({ outcome: "error", errors: [expectedError] }),
    ])
  })

  it.each(["receipt", "cursor"] as const)("surfaces a native habit %s durability failure", async (failure) => {
    const socketPath = tmpSocketPath(`daemon-native-habit-${failure}-failure`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-native-habit-${failure}-failure-bundles-`))
    writeHabitFile({ bundlesRoot, agent: "caretaker", habitName: "house-health", cadence: "15m", lastRun: null })
    const agentRoot = path.join(bundlesRoot, "caretaker.ouro")
    fs.writeFileSync(path.join(agentRoot, failure === "receipt" ? "arc" : "state"), "blocks directory creation", "utf-8")
    const nativeResult = { ok: true, message: "health sweep complete" }
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      nativeHabitRunner: vi.fn(async () => nativeResult),
      nativeHabitMatch: () => true,
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("caretaker")])

    await expect(daemon.handleCommand({
      kind: "habit.poke",
      agent: "caretaker",
      habitName: "house-health",
    })).resolves.toEqual({
      ok: false,
      error: "native habit completed but its durable receipt or cursor could not be recorded",
      data: nativeResult,
    })
  })

  it("moves a scheduled habit poke to a new occurrence once a run was lost a whole interval ago, and warns on the refused duplicate", async () => {
    vi.useFakeTimers({ toFake: ["Date"], now: Date.parse("2026-07-03T23:40:00.000Z") })
    try {
      const socketPath = tmpSocketPath("daemon-habit-poke-retry-occurrence")
      const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-habit-poke-retry-bundles-"))
      const ledgerPath = path.join(os.tmpdir(), `habit-poke-retry-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
      const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
      writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "heartbeat", cadence: "30m", lastRun: "2026-07-03T23:00:00.000Z" })
      const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
      processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
      const command = { kind: "habit.poke", agent: "slugger", habitName: "heartbeat", trigger: "launchd" } as const

      // 23:40: due, and its run is lost before it records lastRun. A repeat is refused, with a warning.
      await daemon.handleCommand(command)
      await expect(daemon.handleCommand(command)).resolves.toMatchObject({
        message: "private-runtime wake denied for slugger: duplicate private-turn decision already recorded",
      })
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.habit_wake_duplicate_suppressed",
        meta: expect.objectContaining({
          habitName: "heartbeat",
          trigger: "launchd",
          idempotencyKey: "habit:slugger:heartbeat:launchd:launchd:last-run:2026-07-03T23:00:00.000Z:cadence:30m",
        }),
      }))

      // 00:05: a whole interval later, the next poke is a new occurrence and runs.
      vi.setSystemTime(Date.parse("2026-07-04T00:05:00.000Z"))
      await expect(daemon.handleCommand(command)).resolves.toMatchObject({
        message: "woke private runtime for slugger",
        data: {
          decision: expect.objectContaining({
            executable: true,
            idempotencyKey: "habit:slugger:heartbeat:launchd:launchd:last-run:2026-07-03T23:00:00.000Z:cadence:30m:retry:1",
          }),
        },
      })
      expect(processManager.startAgent).toHaveBeenCalledTimes(2)
    } finally {
      vi.useRealTimers()
    }
  })

  it("skips a launchd poke for a habit that ran within its cadence, so one interval never runs it twice", async () => {
    vi.useFakeTimers({ toFake: ["Date"], now: Date.parse("2026-07-03T23:40:00.000Z") })
    try {
      const socketPath = tmpSocketPath("daemon-habit-poke-not-due")
      const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-habit-poke-not-due-bundles-"))
      const ledgerPath = path.join(os.tmpdir(), `habit-poke-not-due-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
      const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
      // The overdue sweep ran it ten minutes ago; launchd's own timer fires now.
      writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "heartbeat", cadence: "30m", lastRun: "2026-07-03T23:30:00.000Z" })
      const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
      processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

      const result = await daemon.handleCommand({ kind: "habit.poke", agent: "slugger", habitName: "heartbeat", trigger: "launchd" })

      expect(result).toMatchObject({ ok: true, message: expect.stringContaining("habit not due yet: last ran 2026-07-03T23:30:00.000Z, cadence 30m") })
      expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    } finally {
      vi.useRealTimers()
    }
  })

  it("deduplicates repeated scheduled habit pokes while lastRun has not advanced", async () => {
    vi.useFakeTimers({ toFake: ["Date"], now: Date.parse("2026-07-04T00:05:00.000Z") })
    try {
    const socketPath = tmpSocketPath("daemon-habit-poke-stable-occurrence")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-habit-poke-stable-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `habit-poke-stable-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    writeHabitFile({
      bundlesRoot,
      agent: "slugger",
      habitName: "heartbeat",
      cadence: "30m",
      lastRun: "2026-07-03T23:30:00.000Z",
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const command = {
      kind: "habit.poke",
      agent: "slugger",
      habitName: "heartbeat",
      trigger: "launchd",
    } as const

    const firstPoke = await daemon.handleCommand(command)
    const duplicatePoke = await daemon.handleCommand(command)

    expect(firstPoke).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: {
        decision: expect.objectContaining({
          result: "allow",
          executable: true,
          idempotencyKey: "habit:slugger:heartbeat:launchd:launchd:last-run:2026-07-03T23:30:00.000Z:cadence:30m",
        }),
      },
    })
    expect(duplicatePoke).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: duplicate private-turn decision already recorded",
      data: {
        decision: expect.objectContaining({
          result: "allow",
          executable: false,
          deniedReason: "duplicate private-turn decision already recorded",
          idempotencyKey: "habit:slugger:heartbeat:launchd:launchd:last-run:2026-07-03T23:30:00.000Z:cadence:30m",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(2)
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
      expect.objectContaining({
        idempotencyKey: "habit:slugger:heartbeat:launchd:launchd:last-run:2026-07-03T23:30:00.000Z:cadence:30m",
        originRefs: [
          { kind: "habit", id: "heartbeat" },
          { kind: "habit-trigger", id: "launchd" },
          { kind: "habit-occurrence", id: "launchd:last-run:2026-07-03T23:30:00.000Z:cadence:30m" },
          { kind: "daemon-command", id: "habit.poke" },
        ],
      }),
      expect.any(Object),
    )
    expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
    expect(processManager.startAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", {
      type: "habit",
      habitName: "heartbeat",
      trigger: "launchd",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        triggerSource: "habit-launchd",
      }),
    })
    } finally {
      vi.useRealTimers()
    }
  })

  it("skips scheduled habit pokes with missing habit files before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-habit-poke-missing")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-habit-poke-missing-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `habit-poke-missing-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const command = {
      kind: "habit.poke",
      agent: "slugger",
      habitName: "heartbeat",
      trigger: "cron",
    } as const

    const poke = await daemon.handleCommand(command)
    const duplicatePoke = await daemon.handleCommand(command)

    expect(poke).toEqual({
      ok: true,
      message: "skipped scheduled habit heartbeat for slugger: habit file not found",
    })
    expect(duplicatePoke).toEqual({
      ok: true,
      message: "skipped scheduled habit heartbeat for slugger: habit file not found",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it.each([
    ["manual", "paused", "---\nstatus: paused\ntools: [shell, send_message]\n---\n\nDo not run.", null],
    ["poke", "cancelled", "---\nstatus: cancelled\ntools: [shell, send_message]\n---\n\nDo not run.", null],
    ["launchd", "degraded", "---\nstatus: retired\ncadence: 30m\ntools: [shell, send_message]\n---\n\nDo not run.", "invalid_status"],
    ["cron", "degraded", "---\nstatus: active\ncadence: 30m\ntools: [shell, send_message]\nThis frontmatter never closes.", "unterminated_frontmatter"],
  ] as const)(
    "rejects a %s habit poke whose current lifecycle state is %s before policy or dispatch",
    async (trigger, runtimeStatus, content, degradedReason) => {
      const socketPath = tmpSocketPath(`daemon-habit-${trigger}-${runtimeStatus}`)
      const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-habit-${trigger}-${runtimeStatus}-bundles-`))
      const ledgerPath = path.join(os.tmpdir(), `habit-${trigger}-${runtimeStatus}-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
      const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
      writeRawHabitFile({ bundlesRoot, agent: "slugger", habitName: "lifecycle-check", content })
      const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
      processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

      const response = await daemon.handleCommand({
        kind: "habit.poke",
        agent: "slugger",
        habitName: "lifecycle-check",
        trigger,
      })

      expect(response).toEqual({
        ok: true,
        message: expect.stringMatching(new RegExp(`skipped scheduled habit lifecycle-check for slugger: habit status ${runtimeStatus} is non-executable`)),
      })
      expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
      expect(fs.existsSync(ledgerPath)).toBe(false)
      expect(processManager.startAgent).not.toHaveBeenCalled()
      expect(processManager.sendToAgent).not.toHaveBeenCalled()
      expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
        event: "daemon.habit_dispatch_skipped",
        level: "warn",
        meta: expect.objectContaining({
          agent: "slugger",
          habitName: "lifecycle-check",
          trigger,
          status: runtimeStatus,
          degradedReason,
        }),
      })])
    },
  )

  it.each([
    ["cron", "paused", "---\nstatus: paused\ncadence: 30m\n---\n\nDo not run."],
    ["launchd", "cancelled", "---\nstatus: cancelled\ncadence: 30m\n---\n\nDo not run."],
    ["overdue", "degraded", "---\nstatus: active\ncadence: 30m\nThis frontmatter never closes."],
  ] as const)("rejects a canonical scheduled %s private wake whose current lifecycle state is %s", async (trigger, status, content) => {
    const socketPath = tmpSocketPath(`daemon-private-wake-${trigger}-${status}`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-private-wake-${trigger}-${status}-bundles-`))
    const ledgerPath = path.join(os.tmpdir(), `habit-private-wake-${trigger}-${status}-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    writeRawHabitFile({ bundlesRoot, agent: "slugger", habitName: "scheduled-check", content })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const response = await daemon.handleCommand(buildHabitPrivateWakeCommand({
      agent: "slugger",
      habitName: "scheduled-check",
      trigger,
      sourceRef: { kind: "daemon-entry", id: "habit-scheduler" },
      occurrenceId: `${trigger}:occurrence`,
    }))

    expect(response).toEqual({
      ok: true,
      message: expect.stringMatching(new RegExp(`skipped scheduled habit scheduled-check for slugger: habit status ${status} is non-executable`)),
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
    expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
      event: "daemon.habit_dispatch_skipped",
      meta: expect.objectContaining({
        agent: "slugger",
        habitName: "scheduled-check",
        trigger,
        status,
      }),
    })])
  })

  it.each([
    ["cron", "missing", false],
    ["overdue", "unreadable", true],
  ] as const)("rejects a canonical scheduled %s private wake with a %s definition", async (trigger, habitName, makeUnreadable) => {
    const socketPath = tmpSocketPath(`daemon-private-wake-${trigger}-${habitName}`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-private-wake-${trigger}-${habitName}-bundles-`))
    const ledgerPath = path.join(os.tmpdir(), `habit-private-wake-${trigger}-${habitName}-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    if (makeUnreadable) {
      fs.mkdirSync(path.join(bundlesRoot, "slugger.ouro", "habits", `${habitName}.md`), { recursive: true })
    }
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const response = await daemon.handleCommand(buildHabitPrivateWakeCommand({
      agent: "slugger",
      habitName,
      trigger,
      sourceRef: { kind: "daemon-entry", id: "habit-scheduler" },
      occurrenceId: `${trigger}:occurrence`,
    }))

    expect(response).toEqual({
      ok: true,
      message: expect.stringMatching(new RegExp(`skipped scheduled habit ${habitName} for slugger: habit status degraded is non-executable`)),
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
    expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
      event: "daemon.habit_dispatch_skipped",
      meta: expect.objectContaining({
        agent: "slugger",
        habitName,
        trigger,
        status: "degraded",
        degradedReason: "read_error",
      }),
    })])
  })

  it("records active canonical scheduled private-wake evidence before policy and worker dispatch", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-active")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-private-wake-active-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `habit-private-wake-active-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "scheduled-active", cadence: "30m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const response = await daemon.handleCommand(buildHabitPrivateWakeCommand({
      agent: "slugger",
      habitName: "scheduled-active",
      trigger: "launchd",
      sourceRef: { kind: "daemon-entry", id: "habit-scheduler" },
      occurrenceId: "launchd:occurrence",
    }))

    expect(response).toMatchObject({ ok: true, message: "woke private runtime for slugger" })
    expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
      event: "daemon.habit_dispatch_ready",
      meta: expect.objectContaining({
        agent: "slugger",
        habitName: "scheduled-active",
        trigger: "launchd",
        status: "active",
      }),
    })])
    expect(lifecycleEvidenceInvocationOrder("daemon.habit_dispatch_ready"))
      .toBeLessThan(policyDeps.evaluatePolicy.mock.invocationCallOrder[0]!)
    expect(lifecycleEvidenceInvocationOrder("daemon.habit_dispatch_ready"))
      .toBeLessThan(processManager.sendToAgent.mock.invocationCallOrder[0]!)
  })

  it.each(["missing", "blank"] as const)("derives active canonical scheduled occurrence evidence when the occurrence ref is %s", async (variant) => {
    const socketPath = tmpSocketPath(`daemon-private-wake-occurrence-${variant}`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-private-wake-occurrence-${variant}-bundles-`))
    const ledgerPath = path.join(os.tmpdir(), `habit-private-wake-occurrence-${variant}-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "scheduled-active", cadence: "30m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const response = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      reason: "habit scheduled-active fired by cron",
      triggerSource: "habit-cron",
      budgetClass: "scheduled",
      idempotencyKey: `habit:slugger:scheduled-active:cron:${variant}`,
      originRefs: [
        { kind: "habit", id: "scheduled-active" },
        { kind: "habit-trigger", id: "cron" },
        ...(variant === "blank" ? [{ kind: "habit-occurrence", id: "  " }] : []),
        { kind: "daemon-entry", id: "habit-scheduler" },
      ],
    })

    expect(response).toMatchObject({ ok: true, message: "woke private runtime for slugger" })
    expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
      event: "daemon.habit_dispatch_ready",
      meta: expect.objectContaining({
        habitName: "scheduled-active",
        trigger: "cron",
        occurrenceId: "cron:first-run:30m",
      }),
    })])
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
  })

  it.each([
    ["manual", "missing", false],
    ["poke", "unreadable", true],
  ] as const)("rejects a %s %s habit definition as degraded before policy or dispatch", async (trigger, habitName, makeUnreadable) => {
    const socketPath = tmpSocketPath(`daemon-habit-${habitName}`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-habit-${habitName}-bundles-`))
    const ledgerPath = path.join(os.tmpdir(), `habit-${habitName}-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    if (makeUnreadable) {
      fs.mkdirSync(path.join(bundlesRoot, "slugger.ouro", "habits", `${habitName}.md`), { recursive: true })
    }
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const response = await daemon.handleCommand({ kind: "habit.poke", agent: "slugger", habitName, trigger })

    expect(response).toEqual({
      ok: true,
      message: expect.stringMatching(new RegExp(`skipped scheduled habit ${habitName} for slugger: habit status degraded is non-executable`)),
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
    expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
      event: "daemon.habit_dispatch_skipped",
      meta: expect.objectContaining({
        agent: "slugger",
        habitName,
        trigger,
        status: "degraded",
        degradedReason: "read_error",
      }),
    })])
  })

  it("records active habit dispatch evidence before entering private-runtime policy", async () => {
    const socketPath = tmpSocketPath("daemon-habit-active-evidence")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-habit-active-evidence-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `habit-active-evidence-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "heartbeat", cadence: "30m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const response = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "heartbeat",
      trigger: "manual",
    })

    expect(response.ok).toBe(true)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
      event: "daemon.habit_dispatch_ready",
      meta: expect.objectContaining({
        agent: "slugger",
        habitName: "heartbeat",
        trigger: "manual",
        status: "active",
      }),
    })])
    expect(lifecycleEvidenceInvocationOrder("daemon.habit_dispatch_ready"))
      .toBeLessThan(policyDeps.evaluatePolicy.mock.invocationCallOrder[0]!)
    expect(lifecycleEvidenceInvocationOrder("daemon.habit_dispatch_ready"))
      .toBeLessThan(processManager.sendToAgent.mock.invocationCallOrder[0]!)
  })

  it.each([
    ["missing", null, "read_error", "RSVP habit file not found"],
    ["unreadable", "directory", "read_error", "RSVP habit metadata invalid"],
    ["unterminated", "---\nstatus: active\ncadence: 0 10 * * *\nThis frontmatter never closes.", "unterminated_frontmatter", "RSVP habit metadata invalid"],
    ["paused", "paused", null, "habit status paused is non-executable"],
    ["cancelled", "cancelled", null, "habit status cancelled is non-executable"],
    ["invalid", "retired", "invalid_status", "RSVP habit metadata invalid"],
  ] as const)("rejects a typed RSVP %s definition before the native runner", async (fixture, fixtureState, degradedReason, messageFragment) => {
    const socketPath = tmpSocketPath(`daemon-rsvp-${fixture}`)
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), `daemon-rsvp-${fixture}-bundles-`))
    const rsvpHabitRunner = vi.fn()
    const habitPath = path.join(bundlesRoot, "slugger.ouro", "habits", "rsvp-wedding.md")
    if (fixtureState === "directory") {
      fs.mkdirSync(habitPath, { recursive: true })
    } else if (fixtureState !== null) {
      const content = fixture === "unterminated"
        ? fixtureState
        : [
            "---",
            `status: ${fixtureState}`,
            "cadence: 0 10 * * *",
            "rsvp:",
            "  policyVersion: rsvp-habit/v1",
            "  mode: shadow",
            "  sense: bluebubbles",
            "  source: aisleplanner",
            "  routeRef: rsvp/config.json#bluebubblesRoute",
            "  snapshotRef: state/rsvp/snapshots/latest.json",
            "  outboundStateRef: state/rsvp/outbound-state.json",
            "  budgetRef: state/rsvp/spend-ledger.json",
            "  idempotencyRef: state/rsvp/outbound-state.json",
            "  liveSendEligible: false",
            "---",
            "",
            "Do not run.",
          ].join("\n")
      writeRawHabitFile({ bundlesRoot, agent: "slugger", habitName: "rsvp-wedding", content })
    }
    const { daemon } = make(socketPath, bundlesRoot, { rsvpHabitRunner })

    const response = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "manual",
    })

    expect(response).toEqual({
      ok: true,
      message: expect.stringContaining(messageFragment),
    })
    expect(rsvpHabitRunner).not.toHaveBeenCalled()
    expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
      event: "daemon.habit_dispatch_skipped",
      meta: expect.objectContaining({
        habitName: "rsvp-wedding",
        status: fixture === "paused" || fixture === "cancelled" ? fixture : "degraded",
        degradedReason,
      }),
    })])
  })

  it("skips RSVP habit pokes with missing habit files before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-poke-missing")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-poke-missing-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-poke-missing-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "manual",
    })

    expect(poke).toEqual({
      ok: true,
      message: "skipped scheduled habit rsvp-wedding for slugger: RSVP habit file not found",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("skips scheduled habit pokes without cadence before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-habit-poke-no-cadence")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-habit-poke-no-cadence-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `habit-poke-no-cadence-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    writeHabitFile({
      bundlesRoot,
      agent: "slugger",
      habitName: "heartbeat",
      cadence: null,
      lastRun: null,
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "heartbeat",
      trigger: "launchd",
    })

    expect(poke).toEqual({
      ok: true,
      message: "skipped scheduled habit heartbeat for slugger: habit has no cadence",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("skips manual RSVP habit pokes with untyped metadata before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-poke-untyped")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-poke-untyped-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-poke-untyped-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    writeHabitFile({
      bundlesRoot,
      agent: "slugger",
      habitName: "rsvp-wedding",
      cadence: "0 10 * * *",
      lastRun: null,
    })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "manual",
    })

    expect(poke).toEqual({
      ok: true,
      message: "skipped scheduled habit rsvp-wedding for slugger: RSVP habit metadata is required before private runtime wake",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("skips manual RSVP habit pokes with malformed typed metadata before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-poke-malformed")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-poke-malformed-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-poke-malformed-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const habitsDir = path.join(bundlesRoot, "slugger.ouro", "habits")
    fs.mkdirSync(habitsDir, { recursive: true })
    fs.writeFileSync(
      path.join(habitsDir, "rsvp-wedding.md"),
      [
        "---",
        "title: rsvp-wedding",
        "cadence: 0 10 * * *",
        "status: active",
        "rsvp:",
        "  policyVersion: rsvp-habit/v1",
        "  mode: shadow",
        "  channel: bluebubbles",
        "---",
        "",
        "Run the RSVP habit.",
      ].join("\n"),
      "utf-8",
    )
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "manual",
    })

    expect(poke).toEqual({
      ok: true,
      message: "skipped scheduled habit rsvp-wedding for slugger: RSVP habit metadata invalid: RSVP habit metadata requires sense, not channel",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("skips manual RSVP habit pokes when the definition becomes unreadable", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-poke-unreadable")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-poke-unreadable-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-poke-unreadable-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const habitsDir = path.join(bundlesRoot, "slugger.ouro", "habits")
    fs.mkdirSync(path.join(habitsDir, "rsvp-wedding.md"), { recursive: true })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "manual",
    })

    expect(poke.ok).toBe(true)
    expect(poke.message).toMatch(/skipped scheduled habit rsvp-wedding.*RSVP habit metadata invalid/i)
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("runs manual RSVP habit pokes through the native RSVP runner with valid typed metadata", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-poke-valid")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-poke-valid-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-poke-valid-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const rsvpHabitRunner = vi.fn(async () => ({
      ok: true,
      message: "native RSVP habit rsvp-wedding completed for slugger",
      lifecycle: "completed",
      runId: "rsvp-native-manual-run",
    }))
    const habitsDir = path.join(bundlesRoot, "slugger.ouro", "habits")
    fs.mkdirSync(habitsDir, { recursive: true })
    fs.writeFileSync(
      path.join(habitsDir, "rsvp-wedding.md"),
      [
        "---",
        "title: rsvp-wedding",
        "cadence: 0 10 * * *",
        "status: active",
        "rsvp:",
        "  policyVersion: rsvp-habit/v1",
        "  mode: shadow",
        "  sense: bluebubbles",
        "  source: aisleplanner",
        "  routeRef: rsvp/config.json#bluebubblesRoute",
        "  snapshotRef: state/rsvp/snapshots/latest.json",
        "  outboundStateRef: state/rsvp/outbound-state.json",
        "  budgetRef: state/rsvp/spend-ledger.json",
        "  idempotencyRef: state/rsvp/outbound-state.json",
        "  liveSendEligible: false",
        "---",
        "",
        "Run the RSVP habit.",
      ].join("\n"),
      "utf-8",
    )
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps, rsvpHabitRunner })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "manual",
    })

    expect(poke).toMatchObject({
      ok: true,
      message: "native RSVP habit rsvp-wedding completed for slugger",
      data: {
        lifecycle: "completed",
      },
    })
    expect(rsvpHabitRunner).toHaveBeenCalledWith(expect.objectContaining({
      agent: "slugger",
      bundlesRoot,
      habitName: "rsvp-wedding",
      trigger: "manual",
    }))
    expect(lifecycleEvidenceEvents()).toEqual([expect.objectContaining({
      event: "daemon.habit_dispatch_ready",
      meta: expect.objectContaining({
        agent: "slugger",
        habitName: "rsvp-wedding",
        trigger: "manual",
        status: "active",
      }),
    })])
    expect(lifecycleEvidenceInvocationOrder("daemon.habit_dispatch_ready"))
      .toBeLessThan(rsvpHabitRunner.mock.invocationCallOrder[0]!)
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("forces an RSVP habit probe through native dispatch with immutable no-send authority", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-probe")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-probe-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-probe-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const rsvpHabitRunner = vi.fn(async () => ({
      ok: true,
      message: "native RSVP habit probe completed",
      lifecycle: "completed" as const,
      runId: "rsvp-native-probe-run",
      payload: { noSend: true, status: "active", transportInvocationCount: 0 },
    }))
    writeRawHabitFile({
      bundlesRoot,
      agent: "slugger",
      habitName: "rsvp-probe",
      content: [
        "---",
        "title: RSVP Probe",
        "cadence: 0 10 * * *",
        "status: active",
        "rsvp:",
        "  policyVersion: rsvp-habit/v1",
        "  mode: live",
        "  sense: bluebubbles",
        "  source: aisleplanner",
        "  routeRef: rsvp/config.json#bluebubblesRoute",
        "  snapshotRef: state/rsvp/snapshots/latest.json",
        "  outboundStateRef: state/rsvp/outbound-state.json",
        "  budgetRef: state/rsvp/spend-ledger.json",
        "  idempotencyRef: state/rsvp/outbound-state.json",
        "  liveSendEligible: true",
        "---",
        "",
        "Probe the RSVP habit.",
      ].join("\n"),
    })
    const { daemon } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps, rsvpHabitRunner })

    const probeCommand = {
      kind: "habit.probe",
      agent: "slugger",
      habitName: "rsvp-probe",
    } satisfies Extract<DaemonCommand, { kind: "habit.probe" }>
    const response = await daemon.handleCommand(probeCommand)

    expect(response).toEqual({
      ok: true,
      message: "native RSVP habit probe completed",
      data: { noSend: true, status: "active", transportInvocationCount: 0 },
    })
    expect(rsvpHabitRunner).toHaveBeenCalledWith(expect.objectContaining({
      agent: "slugger",
      habitName: "rsvp-probe",
      trigger: "manual",
      noSend: true,
    }))

    const widened = await daemon.handleCommand({
      kind: "habit.probe",
      agent: "slugger",
      habitName: "rsvp-probe",
      noSend: false,
    } as any)
    expect(widened).toMatchObject({ ok: false, error: expect.stringMatching(/noSend.*true/) })
    expect(rsvpHabitRunner).toHaveBeenCalledTimes(1)

    rsvpHabitRunner.mockResolvedValueOnce({
      ok: false,
      message: "native probe failed after entering the runner",
      lifecycle: "error" as const,
      runId: "rsvp-native-probe-failed",
      payload: { noSend: true, status: 7, transportInvocationCount: 0 },
    })
    await expect(daemon.handleCommand(probeCommand)).resolves.toEqual({
      ok: false,
      error: "native probe failed after entering the runner",
      data: {
        ok: false,
        noSend: true,
        status: "degraded",
        transportInvocationCount: null,
        error: "native probe failed after entering the runner",
      },
    })

    for (const payload of [
      { noSend: false, status: "active", transportInvocationCount: 0 },
      { noSend: true, status: 7, transportInvocationCount: 0 },
      { noSend: true, status: "active", transportInvocationCount: "0" },
      { noSend: true, status: "active", transportInvocationCount: 1 },
    ]) {
      rsvpHabitRunner.mockResolvedValueOnce({
        ok: true,
        message: "malicious probe result",
        lifecycle: "completed" as const,
        runId: "rsvp-native-probe-malicious",
        payload,
      })
      await expect(daemon.handleCommand(probeCommand)).resolves.toMatchObject({
        ok: false,
        error: expect.stringMatching(/violated.*no-send/i),
        data: {
          ok: false,
          noSend: true,
          status: typeof payload.status === "string" ? payload.status : "degraded",
          transportInvocationCount: null,
          error: expect.stringMatching(/violated.*no-send/i),
        },
      })
    }
  })

  it("reports a cancelled RSVP probe as a zero-transport lifecycle rejection", async () => {
    const socketPath = tmpSocketPath("daemon-cancelled-rsvp-habit-probe")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cancelled-rsvp-habit-probe-bundles-"))
    const rsvpHabitRunner = vi.fn()
    writeRawHabitFile({
      bundlesRoot,
      agent: "slugger",
      habitName: "rsvp-ended",
      content: "---\nstatus: cancelled\ncadence: 0 10 * * *\n---\n\nEnded report.",
    })
    const { daemon } = make(socketPath, bundlesRoot, { rsvpHabitRunner })

    const command = {
      kind: "habit.probe",
      agent: "slugger",
      habitName: "rsvp-ended",
      noSend: true,
    } satisfies Extract<DaemonCommand, { kind: "habit.probe" }>
    const response = await daemon.handleCommand(command)

    expect(response).toEqual({
      ok: true,
      message: "habit probe rejected by lifecycle: status=cancelled",
      data: {
        noSend: true,
        status: "cancelled",
        transportInvocationCount: 0,
      },
    })
    expect(rsvpHabitRunner).not.toHaveBeenCalled()
  })

  it("reports a missing RSVP probe definition as degraded without invoking a runner", async () => {
    const socketPath = tmpSocketPath("daemon-missing-rsvp-habit-probe")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-missing-rsvp-habit-probe-bundles-"))
    const rsvpHabitRunner = vi.fn()
    const { daemon } = make(socketPath, bundlesRoot, { rsvpHabitRunner })

    const response = await daemon.handleCommand({
      kind: "habit.probe",
      agent: "slugger",
      habitName: "rsvp-missing",
    })

    expect(response).toEqual({
      ok: true,
      message: "habit probe rejected by lifecycle: status=degraded",
      data: {
        noSend: true,
        status: "degraded",
        transportInvocationCount: 0,
      },
    })
    expect(rsvpHabitRunner).not.toHaveBeenCalled()
  })

  it("preserves no-send through a non-RSVP private-runtime probe dispatch", async () => {
    const socketPath = tmpSocketPath("daemon-private-habit-probe")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-private-habit-probe-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `private-habit-probe-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "daily-probe", cadence: "30m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const command = {
      kind: "habit.probe",
      agent: "slugger",
      habitName: "daily-probe",
      noSend: true,
    } satisfies Extract<DaemonCommand, { kind: "habit.probe" }>
    const response = await daemon.handleCommand(command)

    expect(response).toEqual({
      ok: false,
      error: "non-RSVP habit probe completion is asynchronous; zero-transport evidence is unverified",
      data: {
        ok: false,
        noSend: true,
        status: "active",
        transportInvocationCount: null,
        error: "non-RSVP habit probe completion is asynchronous; zero-transport evidence is unverified",
      },
    })
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", expect.objectContaining({
      type: "habit",
      habitName: "daily-probe",
      trigger: "manual",
      noSend: true,
    }))
  })

  it("does not project verified non-RSVP probe evidence when private-runtime policy denies execution", async () => {
    const socketPath = tmpSocketPath("daemon-private-habit-probe-denied")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-private-habit-probe-denied-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `private-habit-probe-denied-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "daily-probe", cadence: "30m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot, {
      privateRuntimePolicyDeps: privateRuntimePolicyDeps(ledgerPath, "deny"),
    })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    await expect(daemon.handleCommand({
      kind: "habit.probe",
      agent: "slugger",
      habitName: "daily-probe",
      noSend: true,
    })).resolves.toEqual({
      ok: false,
      error: "non-RSVP habit probe was not executed because private-runtime policy denied execution",
      data: {
        ok: false,
        noSend: true,
        status: "active",
        transportInvocationCount: null,
        error: "non-RSVP habit probe was not executed because private-runtime policy denied execution",
      },
    })
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("rejects a non-RSVP probe when no managed private runtime exists", async () => {
    const socketPath = tmpSocketPath("daemon-private-habit-probe-unmanaged")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-private-habit-probe-unmanaged-bundles-"))
    writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "daily-probe", cadence: "30m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot)

    await expect(daemon.handleCommand({
      kind: "habit.probe",
      agent: "slugger",
      habitName: "daily-probe",
    })).resolves.toEqual({
      ok: false,
      error: "No managed agent 'slugger' is registered with daemon-managed private runtime.",
    })
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("does not project successful probe data if the managed runtime disappears before dispatch", async () => {
    const socketPath = tmpSocketPath("daemon-private-habit-probe-runtime-race")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-private-habit-probe-runtime-race-bundles-"))
    writeHabitFile({ bundlesRoot, agent: "slugger", habitName: "daily-probe", cadence: "30m", lastRun: null })
    const { daemon, processManager } = make(socketPath, bundlesRoot)
    processManager.listAgentSnapshots
      .mockReturnValueOnce([registeredSnapshot()])
      .mockReturnValueOnce([])

    await expect(daemon.handleCommand({
      kind: "habit.probe",
      agent: "slugger",
      habitName: "daily-probe",
    })).resolves.toEqual({
      ok: false,
      denialCode: "managed_runtime_unavailable",
      error: "No managed agent 'slugger' is registered with daemon-managed private runtime.",
    })
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("uses the production native RSVP runner when no daemon test seam is injected", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-poke-production-runner")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-poke-production-runner-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-poke-production-runner-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "deny")
    const habitsDir = path.join(bundlesRoot, "slugger.ouro", "habits")
    fs.mkdirSync(habitsDir, { recursive: true })
    fs.writeFileSync(
      path.join(habitsDir, "rsvp-wedding.md"),
      [
        "---",
        "title: rsvp-wedding",
        "cadence: 0 10 * * *",
        "status: active",
        "rsvp:",
        "  policyVersion: rsvp-habit/v1",
        "  mode: live",
        "  sense: bluebubbles",
        "  source: aisleplanner",
        "  routeRef: rsvp/config.json#bluebubblesRoute",
        "  snapshotRef: state/rsvp/snapshots/latest.json",
        "  outboundStateRef: state/rsvp/outbound-state.json",
        "  budgetRef: state/rsvp/spend-ledger.json",
        "  idempotencyRef: state/rsvp/outbound-state.json",
        "  liveSendEligible: true",
        "---",
        "",
        "Run the RSVP habit.",
      ].join("\n"),
      "utf-8",
    )
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    vi.useFakeTimers({ toFake: ["Date"], now: new Date(2026, 6, 9, 10, 1) })
    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "launchd",
    }).finally(() => vi.useRealTimers())

    expect(poke).toMatchObject({
      ok: false,
      message: "native RSVP habit rsvp-wedding failed for slugger: RSVP refresh requires native RSVP config before live work can run",
      data: expect.objectContaining({
        lifecycle: "error",
        payload: expect.objectContaining({
          command: "rsvp.refresh",
          requires: "native RSVP config",
        }),
      }),
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("preserves scheduler-supplied RSVP occurrence ids for native habit pokes", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-poke-supplied-occurrence")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-poke-supplied-occurrence-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-poke-supplied-occurrence-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "deny")
    const rsvpHabitRunner = vi.fn(async () => ({
      ok: true,
      message: "native RSVP habit rsvp-wedding completed for slugger",
      lifecycle: "completed",
      runId: "rsvp-native-supplied-occurrence-run",
    }))
    const habitsDir = path.join(bundlesRoot, "slugger.ouro", "habits")
    fs.mkdirSync(habitsDir, { recursive: true })
    fs.writeFileSync(
      path.join(habitsDir, "rsvp-wedding.md"),
      [
        "---",
        "title: rsvp-wedding",
        "cadence: 0 10 * * *",
        "status: active",
        "rsvp:",
        "  policyVersion: rsvp-habit/v1",
        "  mode: live",
        "  sense: bluebubbles",
        "  source: aisleplanner",
        "  routeRef: rsvp/config.json#bluebubblesRoute",
        "  snapshotRef: state/rsvp/snapshots/latest.json",
        "  outboundStateRef: state/rsvp/outbound-state.json",
        "  budgetRef: state/rsvp/spend-ledger.json",
        "  idempotencyRef: state/rsvp/outbound-state.json",
        "  liveSendEligible: true",
        "---",
        "",
        "Run the RSVP habit.",
      ].join("\n"),
      "utf-8",
    )
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps, rsvpHabitRunner })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "launchd",
      occurrenceId: "  launchd:explicit-occurrence  ",
    })

    expect(poke).toMatchObject({
      ok: true,
      data: expect.objectContaining({
        lifecycle: "completed",
      }),
    })
    expect(rsvpHabitRunner).toHaveBeenCalledWith(expect.objectContaining({
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "launchd",
      occurrenceId: "launchd:explicit-occurrence",
    }))
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("runs typed RSVP habit pokes natively even when default private-runtime policy denies", async () => {
    const socketPath = tmpSocketPath("daemon-rsvp-habit-poke-native")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-rsvp-habit-poke-native-bundles-"))
    const ledgerPath = path.join(os.tmpdir(), `rsvp-habit-poke-native-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "deny")
    const rsvpHabitRunner = vi.fn(async () => ({
      ok: true,
      message: "native RSVP habit rsvp-wedding completed for slugger",
      lifecycle: "completed",
      runId: "rsvp-native-run",
    }))
    const habitsDir = path.join(bundlesRoot, "slugger.ouro", "habits")
    fs.mkdirSync(habitsDir, { recursive: true })
    fs.writeFileSync(
      path.join(habitsDir, "rsvp-wedding.md"),
      [
        "---",
        "title: rsvp-wedding",
        "cadence: 0 10 * * *",
        "status: active",
        "rsvp:",
        "  policyVersion: rsvp-habit/v1",
        "  mode: live",
        "  sense: bluebubbles",
        "  source: aisleplanner",
        "  routeRef: rsvp/config.json#bluebubblesRoute",
        "  snapshotRef: state/rsvp/snapshots/latest.json",
        "  outboundStateRef: state/rsvp/outbound-state.json",
        "  budgetRef: state/rsvp/spend-ledger.json",
        "  idempotencyRef: state/rsvp/outbound-state.json",
        "  liveSendEligible: true",
        "---",
        "",
        "Run the RSVP habit.",
      ].join("\n"),
      "utf-8",
    )
    const { daemon, processManager } = make(socketPath, bundlesRoot, { privateRuntimePolicyDeps: policyDeps, rsvpHabitRunner })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    vi.useFakeTimers({ toFake: ["Date"], now: new Date(2026, 6, 9, 10, 1) })
    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "slugger",
      habitName: "rsvp-wedding",
      trigger: "launchd",
    }).finally(() => vi.useRealTimers())

    expect(poke).toMatchObject({
      ok: true,
      message: "native RSVP habit rsvp-wedding completed for slugger",
      data: expect.objectContaining({
        lifecycle: "completed",
      }),
    })
    expect(rsvpHabitRunner).toHaveBeenCalledWith(expect.objectContaining({
      agent: "slugger",
      bundlesRoot,
      habitName: "rsvp-wedding",
      trigger: "launchd",
      occurrenceId: `launchd:fixed-daily:${new Date(2026, 6, 9, 10).toISOString()}:cadence:0 10 * * *`,
    }))
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(fs.existsSync(ledgerPath)).toBe(false)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("rejects malformed habit-poke payloads before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-habit-poke-invalid")
    const ledgerPath = path.join(os.tmpdir(), `habit-poke-invalid-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const poke = await daemon.handleCommand({ kind: "habit.poke", agent: "slugger", habitName: " " } as never)

    expect(poke).toEqual({
      ok: false,
      error: "Invalid habit.poke payload: expected non-empty string fields 'agent' and 'habitName'.",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("rejects habit pokes for unknown private-runtime agents before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-habit-poke-unknown")
    const ledgerPath = path.join(os.tmpdir(), `habit-poke-unknown-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("slugger")])

    const poke = await daemon.handleCommand({
      kind: "habit.poke",
      agent: "ghost",
      habitName: "heartbeat",
      trigger: "overdue",
    })

    expect(poke).toEqual({
      ok: false,
      error: "No managed agent 'ghost' is registered with daemon-managed private runtime.",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("revives a managed sense by resetting failure state, starting it, and returning its fresh snapshot", async () => {
    const socketPath = tmpSocketPath("daemon-sense-revive")
    const { daemon, processManager } = make(socketPath)
    const revivedSnapshot = {
      name: "slugger:bluebubbles",
      channel: "bluebubbles",
      status: "running",
      pid: 18790,
      restartCount: 0,
      startedAt: "2026-05-14T10:00:00.000Z",
      lastCrashAt: null,
      backoffMs: 1000,
      lastExitCode: null,
      lastSignal: null,
      errorReason: null,
      fixHint: null,
    }
    processManager.listAgentSnapshots
      .mockReturnValueOnce([
        {
          ...revivedSnapshot,
          status: "crashed",
          pid: null,
          startedAt: null,
          errorReason: "respawn loop detected",
          fixHint: "investigate the root cause then run `ouro up` to resume",
        },
      ])
      .mockReturnValueOnce([revivedSnapshot])
    processManager.resetAgentFailureState = vi.fn()

    const response = await daemon.handleCommand({
      kind: "daemon.sense_revive",
      agent: "slugger",
      sense: "bluebubbles",
      reason: "manual recovery after fixing BlueBubbles credentials",
    } as never)

    expect(processManager.resetAgentFailureState).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(response).toEqual({
      ok: true,
      message: "revived slugger/bluebubbles",
      data: revivedSnapshot,
    })
  })

  it("revives live sense-manager senses when worker snapshots do not contain sense processes", async () => {
    const socketPath = tmpSocketPath("daemon-sense-revive-sense-manager")
    const { daemon, processManager, senseManager } = make(socketPath)
    const revivedRow = {
      agent: "slugger",
      sense: "bluebubbles",
      label: "BlueBubbles",
      enabled: true,
      status: "running",
      detail: ":18789 /bluebubbles-webhook",
    }
    processManager.listAgentSnapshots.mockReturnValue([])
    senseManager.reviveSense.mockResolvedValue(revivedRow)

    const response = await daemon.handleCommand({
      kind: "daemon.sense_revive",
      agent: "slugger",
      sense: "bluebubbles",
      reason: "final-validation",
    } as never)

    expect(senseManager.reviveSense).toHaveBeenCalledWith("slugger", "bluebubbles")
    expect(processManager.resetAgentFailureState).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(response).toEqual({
      ok: true,
      message: "revived slugger/bluebubbles",
      data: revivedRow,
    })
  })

  it("returns the matched revive target when no fresh snapshot is available after restart", async () => {
    const socketPath = tmpSocketPath("daemon-sense-revive-stale-snapshot")
    const { daemon, processManager } = make(socketPath)
    const matchedSnapshot = {
      name: "slugger:bluebubbles",
      channel: "bluebubbles",
      status: "crashed",
      pid: null,
      restartCount: 3,
      startedAt: null,
      lastCrashAt: "2026-05-14T09:59:00.000Z",
      backoffMs: 1000,
      lastExitCode: 1,
      lastSignal: null,
      errorReason: "respawn loop detected",
      fixHint: "investigate the root cause then run `ouro up` to resume",
    }
    processManager.listAgentSnapshots
      .mockReturnValueOnce([matchedSnapshot])
      .mockReturnValueOnce([])
    processManager.resetAgentFailureState = vi.fn()

    const response = await daemon.handleCommand({
      kind: "daemon.sense_revive",
      agent: "slugger",
      sense: "bluebubbles",
      reason: "manual recovery after fixing BlueBubbles credentials",
    } as never)

    expect(processManager.resetAgentFailureState).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(response).toEqual({
      ok: true,
      message: "revived slugger/bluebubbles",
      data: matchedSnapshot,
    })
  })

  it("returns a friendly error for unknown sense revive targets without throwing or starting anything", async () => {
    const socketPath = tmpSocketPath("daemon-sense-revive-unknown")
    const { daemon, processManager } = make(socketPath)
    processManager.listAgentSnapshots.mockReturnValue([
      {
        name: "slugger:mail",
        channel: "mail",
        status: "running",
        pid: 4321,
        restartCount: 0,
        startedAt: "2026-05-14T10:00:00.000Z",
        lastCrashAt: null,
        backoffMs: 1000,
        lastExitCode: null,
        lastSignal: null,
        errorReason: null,
        fixHint: null,
      },
    ])
    processManager.resetAgentFailureState = vi.fn()

    await expect(daemon.handleCommand({
      kind: "daemon.sense_revive",
      agent: "slugger",
      sense: "bluebubbles",
      reason: "try missing sense",
    } as never)).resolves.toEqual({
      ok: false,
      error: "No managed sense 'bluebubbles' is registered for agent 'slugger'.",
    })

    await expect(daemon.handleCommand({
      kind: "daemon.sense_revive",
      agent: "ghost",
      sense: "bluebubbles",
      reason: "try missing agent",
    } as never)).resolves.toEqual({
      ok: false,
      error: "No managed agent 'ghost' is registered with daemon-managed senses.",
    })
    expect(processManager.resetAgentFailureState).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
  })

  it("returns a friendly invalid-payload response for malformed sense revive commands", async () => {
    const socketPath = tmpSocketPath("daemon-sense-revive-invalid-payload")
    const { daemon, processManager } = make(socketPath)

    await expect(daemon.handleCommand({
      kind: "daemon.sense_revive",
      agent: "slugger",
      reason: "try malformed payload",
    } as never)).resolves.toEqual({
      ok: false,
      error: "Invalid daemon.sense_revive payload: expected string fields 'agent', 'sense', and 'reason'.",
    })

    await expect(daemon.handleCommand({
      kind: "daemon.sense_revive",
      agent: 12,
      sense: "bluebubbles",
      reason: "try non-string agent",
    } as never)).resolves.toEqual({
      ok: false,
      error: "Invalid daemon.sense_revive payload: expected string fields 'agent', 'sense', and 'reason'.",
    })

    expect(processManager.listAgentSnapshots).not.toHaveBeenCalled()
    expect(processManager.resetAgentFailureState).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
  })

  it("denies canonical private wake by default without starting the worker", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-denied")
    const ledgerPath = path.join(os.tmpdir(), `private-wake-denied-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "deny")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const wake = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      reason: "manual wake",
      triggerSource: "manual",
      budgetClass: "interactive",
      idempotencyKey: "manual-private-wake",
      originRefs: [{ kind: "cli", id: "manual" }],
    } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: default policy deny",
      data: {
        decision: expect.objectContaining({
          agent: "slugger",
          origin: "daemon.private.wake",
          result: "deny",
          executable: false,
          deniedReason: "default policy deny",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
      expect.objectContaining({
        agent: "slugger",
        origin: "daemon.private.wake",
        reason: "manual wake",
        triggerSource: "manual",
        budgetClass: "interactive",
        idempotencyKey: "manual-private-wake",
        originRefs: [{ kind: "cli", id: "manual" }],
      }),
      expect.any(Object),
    )
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("rejects private wakes whose no-send payload and provenance disagree", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-no-send-mismatch")
    const ledgerPath = path.join(os.tmpdir(), `private-wake-no-send-mismatch-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    await expect(daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      noSend: true,
      originRefs: [{ kind: "daemon-command", id: "private.wake" }],
    })).rejects.toThrow(/no-send capability.*origin/i)
    await expect(daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      originRefs: [{ kind: "capability", id: "no-send" }],
    })).rejects.toThrow(/no-send capability.*origin/i)

    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("uses canonical private wake defaults and falls back to denial reason text", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-defaults")
    const ledgerPath = path.join(os.tmpdir(), `private-wake-defaults-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "deny")
    policyDeps.evaluatePolicy.mockReturnValueOnce({
      result: "deny",
      reason: "policy says wait",
    })
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const wake = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
    } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: policy says wait",
      data: {
        decision: expect.objectContaining({
          result: "deny",
          executable: false,
          deniedReason: "policy says wait",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
      expect.objectContaining({
        agent: "slugger",
        origin: "daemon.private.wake",
        reason: "manual private-runtime wake",
        triggerSource: "manual",
        budgetClass: "interactive",
        idempotencyKey: expect.stringMatching(/^ptk_[0-9a-f]{64}$/),
        originRefs: [{ kind: "daemon-command", id: "private.wake" }],
      }),
      expect.any(Object),
    )
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("allows canonical private wake only after recording one policy decision", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-allowed")
    const ledgerPath = path.join(os.tmpdir(), `private-wake-allowed-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const wake = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      reason: "manual wake",
      triggerSource: "manual",
      budgetClass: "interactive",
      idempotencyKey: "manual-private-wake",
      originRefs: [{ kind: "cli", id: "manual" }],
    } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: {
        decision: expect.objectContaining({
          agent: "slugger",
          origin: "daemon.private.wake",
          result: "allow",
          executable: true,
          idempotencyKey: "manual-private-wake",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(1)
    const ledgerRows = readPrivateTurnLedger(ledgerPath)
    expect(ledgerRows).toHaveLength(1)
    expect(ledgerRows[0]).toMatchObject({
      agent: "slugger",
      origin: "daemon.private.wake",
      result: "allow",
      executable: true,
      idempotencyKey: "manual-private-wake",
      requestFingerprint: expect.stringMatching(/^ptr_[0-9a-f]{64}$/),
      ledgerLocator: { path: ledgerPath, line: 1 },
    })
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", {
      type: "message",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        idempotencyKey: "manual-private-wake",
      }),
    })
  })

  it.each(["stopped", "crashed"])("wakes a %s registered private-runtime worker only after allow", async (status) => {
    const socketPath = tmpSocketPath(`daemon-private-wake-${status}`)
    const ledgerPath = path.join(os.tmpdir(), `private-wake-${status}-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([{ ...registeredSnapshot(), status }])

    const wake = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      reason: `manual wake for ${status} worker`,
      triggerSource: "manual",
      budgetClass: "interactive",
      idempotencyKey: `manual-private-wake-${status}`,
    } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: {
        decision: expect.objectContaining({
          result: "allow",
          executable: true,
          idempotencyKey: `manual-private-wake-${status}`,
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(1)
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", {
      type: "message",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        idempotencyKey: `manual-private-wake-${status}`,
      }),
    })
  })

  it("does not replay a previous allow when the current wake policy denies the same request", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-replay-denied")
    const ledgerPath = path.join(os.tmpdir(), `private-wake-replay-denied-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const command = {
      kind: "private.wake",
      agent: "slugger",
      reason: "manual wake",
      triggerSource: "manual",
      budgetClass: "interactive",
      idempotencyKey: "manual-private-wake",
      originRefs: [{ kind: "cli", id: "manual" }],
    } as unknown as never

    const firstWake = await daemon.handleCommand(command)
    policyDeps.evaluatePolicy.mockReturnValueOnce({
      result: "deny",
      reason: "private runtime policy denies refreshed wake",
      deniedReason: "refreshed policy deny",
    })
    const secondWake = await daemon.handleCommand(command)

    expect(firstWake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: { decision: expect.objectContaining({ result: "allow", executable: true }) },
    })
    expect(secondWake).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: refreshed policy deny",
      data: {
        decision: expect.objectContaining({
          result: "deny",
          executable: false,
          deniedReason: "refreshed policy deny",
          idempotencyKey: "manual-private-wake",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(2)
    expect(processManager.startAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    const ledgerRows = readPrivateTurnLedger(ledgerPath)
    expect(ledgerRows).toHaveLength(2)
    expect(ledgerRows[1]).toMatchObject({
      result: "deny",
      executable: false,
      idempotencyKey: "manual-private-wake",
      requestFingerprint: ledgerRows[0]?.requestFingerprint,
      ledgerLocator: { path: ledgerPath, line: 2 },
    })
  })

  it("does not execute duplicate allowed wake decisions for the same request", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-duplicate-allowed")
    const ledgerPath = path.join(os.tmpdir(), `private-wake-duplicate-allowed-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const command = {
      kind: "private.wake",
      agent: "slugger",
      reason: "manual wake",
      triggerSource: "manual",
      budgetClass: "interactive",
      idempotencyKey: "manual-private-wake",
      originRefs: [{ kind: "cli", id: "manual" }],
    } as unknown as never

    const firstWake = await daemon.handleCommand(command)
    const duplicateWake = await daemon.handleCommand(command)

    expect(firstWake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: { decision: expect.objectContaining({ result: "allow", executable: true }) },
    })
    expect(duplicateWake).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: duplicate private-turn decision already recorded",
      data: {
        decision: expect.objectContaining({
          result: "allow",
          executable: false,
          deniedReason: "duplicate private-turn decision already recorded",
          idempotencyKey: "manual-private-wake",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(2)
    expect(processManager.startAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    const ledgerRows = readPrivateTurnLedger(ledgerPath)
    expect(ledgerRows).toHaveLength(1)
    expect(ledgerRows[0]).toMatchObject({
      result: "allow",
      executable: true,
      idempotencyKey: "manual-private-wake",
      ledgerLocator: { path: ledgerPath, line: 1 },
    })
  })

  it("does not execute a wake after an allow then refreshed deny then allow replay", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-allow-deny-allow")
    const ledgerPath = path.join(os.tmpdir(), `private-wake-allow-deny-allow-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const command = {
      kind: "private.wake",
      agent: "slugger",
      reason: "manual wake",
      triggerSource: "manual",
      budgetClass: "interactive",
      idempotencyKey: "manual-private-wake",
      originRefs: [{ kind: "cli", id: "manual" }],
    } as unknown as never

    const firstWake = await daemon.handleCommand(command)
    policyDeps.evaluatePolicy.mockReturnValueOnce({
      result: "deny",
      reason: "private runtime policy denies refreshed wake",
      deniedReason: "refreshed policy deny",
    })
    const deniedWake = await daemon.handleCommand(command)
    const replayedAllowWake = await daemon.handleCommand(command)

    expect(firstWake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: { decision: expect.objectContaining({ result: "allow", executable: true }) },
    })
    expect(deniedWake).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: refreshed policy deny",
      data: { decision: expect.objectContaining({ result: "deny", executable: false }) },
    })
    expect(replayedAllowWake).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: duplicate private-turn decision already recorded",
      data: {
        decision: expect.objectContaining({
          result: "allow",
          executable: false,
          deniedReason: "duplicate private-turn decision already recorded",
          idempotencyKey: "manual-private-wake",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(3)
    expect(processManager.startAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    const ledgerRows = readPrivateTurnLedger(ledgerPath)
    expect(ledgerRows).toHaveLength(2)
    expect(ledgerRows.map((row) => row.result)).toEqual(["allow", "deny"])
  })

  it("fails canonical private wake cleanly for unknown agents before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-private-wake-unknown")
    const ledgerPath = path.join(os.tmpdir(), `private-wake-unknown-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("slugger")])

    const wake = await daemon.handleCommand({
      kind: "private.wake",
      agent: "ghost",
      reason: "manual wake",
    } as unknown as never)

    expect(wake).toEqual({
      ok: false,
      denialCode: "managed_runtime_unavailable",
      error: "No managed agent 'ghost' is registered with daemon-managed private runtime.",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("routes manual await pokes through private-runtime policy and denies without direct await delivery", async () => {
    const socketPath = tmpSocketPath("daemon-await-poke-denied")
    const ledgerPath = path.join(os.tmpdir(), `await-poke-denied-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "deny")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const wake = await daemon.handleCommand({
      kind: "await.poke",
      agent: "slugger",
      awaitName: "hey_export",
    } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: default policy deny",
      data: {
        decision: expect.objectContaining({
          agent: "slugger",
          origin: "daemon.private.wake",
          result: "deny",
          executable: false,
          deniedReason: "default policy deny",
          triggerSource: "await-poke",
          budgetClass: "scheduled",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
      expect.objectContaining({
        agent: "slugger",
        reason: "manual await condition check for hey_export",
        triggerSource: "await-poke",
        budgetClass: "scheduled",
        originRefs: [
          { kind: "await", id: "hey_export" },
          { kind: "daemon-command", id: "await.poke" },
        ],
      }),
      expect.any(Object),
    )
    expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("fails manual await pokes for unknown private-runtime agents before policy evaluation", async () => {
    const socketPath = tmpSocketPath("daemon-await-poke-unknown")
    const ledgerPath = path.join(os.tmpdir(), `await-poke-unknown-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot("slugger")])

    const wake = await daemon.handleCommand({
      kind: "await.poke",
      agent: "ghost",
      awaitName: "hey_export",
    } as unknown as never)

    expect(wake).toEqual({
      ok: false,
      denialCode: "managed_runtime_unavailable",
      error: "No managed agent 'ghost' is registered with daemon-managed private runtime.",
    })
    expect(policyDeps.evaluatePolicy).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.sendToAgent).not.toHaveBeenCalled()
  })

  it("records an await-poke allow decision before starting the model-backed private turn", async () => {
    const socketPath = tmpSocketPath("daemon-await-poke-allowed")
    const ledgerPath = path.join(os.tmpdir(), `await-poke-allowed-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const wake = await daemon.handleCommand({
      kind: "await.poke",
      agent: "slugger",
      awaitName: "hey_export",
    } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: {
        decision: expect.objectContaining({
          agent: "slugger",
          origin: "daemon.private.wake",
          result: "allow",
          executable: true,
          triggerSource: "await-poke",
          budgetClass: "scheduled",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(1)
    const ledgerRows = readPrivateTurnLedger(ledgerPath)
    expect(ledgerRows).toHaveLength(1)
    expect(ledgerRows[0]).toMatchObject({
      result: "allow",
      executable: true,
      triggerSource: "await-poke",
      ledgerLocator: { path: ledgerPath, line: 1 },
    })
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", {
      type: "await",
      awaitName: "hey_export",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        triggerSource: "await-poke",
      }),
    })
    const sentMessage = processManager.sendToAgent.mock.calls[0]?.[1] as Record<string, unknown>
    expect(sentMessage.privateTurnDecision).toBeDefined()
  })

  it("preserves await context on allowed scheduled private wakes", async () => {
    const socketPath = tmpSocketPath("daemon-await-scheduled-allowed")
    const ledgerPath = path.join(os.tmpdir(), `await-scheduled-allowed-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const wake = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      reason: "scheduled await condition check for hey_export",
      triggerSource: "await-scheduler",
      budgetClass: "scheduled",
      idempotencyKey: "await:slugger:hey_export:await-scheduler:2026-07-03T20:00:00.000Z",
      originRefs: [
        { kind: "await", id: "hey_export" },
        { kind: "scheduler", id: "await-scheduler" },
      ],
    } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: {
        decision: expect.objectContaining({
          result: "allow",
          executable: true,
          triggerSource: "await-scheduler",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(1)
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", {
      type: "await",
      awaitName: "hey_export",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        triggerSource: "await-scheduler",
      }),
    })
  })

  it("does not execute duplicate allowed await private wakes for the same idempotency key", async () => {
    const socketPath = tmpSocketPath("daemon-await-scheduled-duplicate")
    const ledgerPath = path.join(os.tmpdir(), `await-scheduled-duplicate-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])
    const command = {
      kind: "private.wake",
      agent: "slugger",
      reason: "scheduled await condition check for hey_export",
      triggerSource: "await-scheduler",
      budgetClass: "scheduled",
      idempotencyKey: "await:slugger:hey_export:await-scheduler:2026-07-03T20:00:00.000Z",
      originRefs: [
        { kind: "await", id: "hey_export" },
        { kind: "scheduler", id: "await-scheduler" },
      ],
    } as unknown as never

    const firstWake = await daemon.handleCommand(command)
    const duplicateWake = await daemon.handleCommand(command)

    expect(firstWake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: { decision: expect.objectContaining({ result: "allow", executable: true }) },
    })
    expect(duplicateWake).toMatchObject({
      ok: true,
      message: "private-runtime wake denied for slugger: duplicate private-turn decision already recorded",
      data: {
        decision: expect.objectContaining({
          result: "allow",
          executable: false,
          deniedReason: "duplicate private-turn decision already recorded",
          triggerSource: "await-scheduler",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledTimes(2)
    expect(processManager.startAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", expect.objectContaining({
      type: "await",
      awaitName: "hey_export",
    }))
    expect(readPrivateTurnLedger(ledgerPath)).toHaveLength(1)
  })

  it("ignores blank await origin refs when selecting the worker wake mode", async () => {
    const socketPath = tmpSocketPath("daemon-await-blank-ref")
    const ledgerPath = path.join(os.tmpdir(), `await-blank-ref-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const wake = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      reason: "scheduled await condition check for blank ref",
      triggerSource: "await-scheduler",
      budgetClass: "scheduled",
      idempotencyKey: "await:slugger:blank:await-scheduler:2026-07-03T20:00:00.000Z",
      originRefs: [
        { kind: "await", id: "   " },
        { kind: "scheduler", id: "await-scheduler" },
      ],
    } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: { decision: expect.objectContaining({ result: "allow", executable: true }) },
    })
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(1)
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", {
      type: "message",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        triggerSource: "await-scheduler",
      }),
    })
  })

  it("ignores missing or blank task-poke origin refs when selecting the worker wake mode", async () => {
    const socketPath = tmpSocketPath("daemon-task-poke-blank-ref")
    const ledgerPath = path.join(os.tmpdir(), `task-poke-blank-ref-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const missingTaskRef = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      reason: "task poke with missing task ref",
      triggerSource: "task-poke",
      budgetClass: "scheduled",
      idempotencyKey: "task-poke:slugger:missing-task-ref",
      originRefs: [{ kind: "queue-receipt", id: "msg-1" }],
    } as unknown as never)
    const blankTaskRef = await daemon.handleCommand({
      kind: "private.wake",
      agent: "slugger",
      reason: "task poke with blank task ref",
      triggerSource: "task-poke",
      budgetClass: "scheduled",
      idempotencyKey: "task-poke:slugger:blank-task-ref",
      originRefs: [
        { kind: "task", id: "   " },
        { kind: "queue-receipt", id: "msg-2" },
      ],
    } as unknown as never)

    expect(missingTaskRef).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
    })
    expect(blankTaskRef).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
    })
    expect(processManager.startAgent).toHaveBeenCalledTimes(2)
    expect(processManager.sendToAgent).toHaveBeenCalledTimes(2)
    expect(processManager.sendToAgent).toHaveBeenNthCalledWith(1, "slugger", {
      type: "message",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        idempotencyKey: "task-poke:slugger:missing-task-ref",
      }),
    })
    expect(processManager.sendToAgent).toHaveBeenNthCalledWith(2, "slugger", {
      type: "message",
      privateTurnDecision: expect.objectContaining({
        result: "allow",
        idempotencyKey: "task-poke:slugger:blank-task-ref",
      }),
    })
  })

  it("treats legacy inner.wake as a compatibility alias for private wake", async () => {
    const socketPath = tmpSocketPath("daemon-inner-wake")
    const ledgerPath = path.join(os.tmpdir(), `inner-wake-alias-${Date.now()}-${Math.random().toString(16).slice(2)}.jsonl`)
    const policyDeps = privateRuntimePolicyDeps(ledgerPath, "allow")
    const { daemon, processManager } = make(socketPath, undefined, { privateRuntimePolicyDeps: policyDeps })
    processManager.listAgentSnapshots.mockReturnValue([registeredSnapshot()])

    const wake = await daemon.handleCommand({ kind: "inner.wake", agent: "slugger" } as unknown as never)

    expect(wake).toMatchObject({
      ok: true,
      message: "woke private runtime for slugger",
      data: {
        decision: expect.objectContaining({
          agent: "slugger",
          origin: "daemon.private.wake",
          result: "allow",
        }),
      },
    })
    expect(policyDeps.evaluatePolicy).toHaveBeenCalledWith(
      expect.objectContaining({
        origin: "daemon.private.wake",
        reason: "legacy inner.wake compatibility alias",
        originRefs: [{ kind: "daemon-command", id: "inner.wake" }],
      }),
      expect.any(Object),
    )
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")
    expect(processManager.sendToAgent).toHaveBeenCalledWith("slugger", {
      type: "message",
      privateTurnDecision: expect.objectContaining({ result: "allow" }),
    })
  })

  it("returns protocol errors for malformed payloads", async () => {
    const socketPath = tmpSocketPath("daemon-bad-raw")
    const { daemon } = make(socketPath)

    const notJson = JSON.parse(await daemon.handleRawPayload("not-json")) as { ok: boolean; error: string }
    expect(notJson.ok).toBe(false)
    expect(notJson.error).toContain("expected JSON object")

    const missingKind = JSON.parse(await daemon.handleRawPayload("{}")) as { ok: boolean; error: string }
    expect(missingKind.error).toContain("missing kind")

    const badKindType = JSON.parse(await daemon.handleRawPayload("{\"kind\":123}")) as { ok: boolean; error: string }
    expect(badKindType.error).toContain("kind must be a string")
  })

  it("stringifies non-Error throw values from command handling", async () => {
    const socketPath = tmpSocketPath("daemon-non-error-catch")
    const { daemon } = make(socketPath)
    vi.spyOn(daemon, "handleCommand").mockRejectedValueOnce("string-failure")

    const raw = await daemon.handleRawPayload("{\"kind\":\"daemon.status\"}")
    const parsed = JSON.parse(raw) as { ok: boolean; error: string }

    expect(parsed.ok).toBe(false)
    expect(parsed.error).toBe("string-failure")
  })

  it("builds status rows without a sense manager when none is configured", async () => {
    const socketPath = tmpSocketPath("daemon-no-sense-manager")
    const isolatedBundles = path.join(os.tmpdir(), `daemon-no-sense-bundles-${Date.now()}-${Math.random().toString(16).slice(2)}`)
    fs.mkdirSync(isolatedBundles, { recursive: true })
    const daemon = new OuroDaemon({
      socketPath,
      bundlesRoot: isolatedBundles,
      externalEventRoot: `${socketPath}.external-events`,
      processManager: {
        listAgentSnapshots: () => [
          {
            name: "slugger",
            channel: "private-runtime",
            status: "crashed",
            pid: null,
            restartCount: 1,
            startedAt: null,
            lastCrashAt: null,
            backoffMs: 1000,
          },
        ],
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        startAgent: async () => undefined,
      },
      scheduler: {
        listJobs: () => [],
        triggerJob: async () => ({ ok: true, message: "triggered" }),
      },
      healthMonitor: {
        runChecks: async () => [],
      },
      router: {
        send: async () => ({ id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" }),
        pollInbox: () => [],
      },
    })

    const status = await daemon.handleCommand({ kind: "daemon.status" })
    expect(status.data).toEqual({
      overview: expect.objectContaining({
        daemon: "running",
        health: "warn",
        workerCount: 1,
        senseCount: 0,
      }),
      senses: [],
      workers: [expect.objectContaining({ agent: "slugger", worker: "private-runtime", status: "crashed" })],
      sync: [],
      agents: [],
    })
  })

  it("serves socket requests and can be started twice safely", async () => {
    const socketPath = tmpSocketPath("daemon-socket-integration")
    const { daemon } = make(socketPath)

    await daemon.start()
    await daemon.start()

    const raw = await sendRaw(socketPath, "{\"kind\":\"daemon.status\"}")
    const parsed = JSON.parse(raw) as { ok: boolean; summary?: string }

    expect(parsed.ok).toBe(true)
    expect(parsed.summary).toBe("no managed agents")

    await daemon.stop()
  })

  it("drains pending inbox fallback files on daemon start", async () => {
    const socketPath = tmpSocketPath("daemon-pending-drain")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-bundles-"))
    const pendingDir = path.join(bundlesRoot, "slugger.ouro", "inbox")
    fs.mkdirSync(pendingDir, { recursive: true })
    const pendingPath = path.join(pendingDir, "pending.jsonl")
    fs.writeFileSync(
      pendingPath,
      `${JSON.stringify({
        from: "ouro-cli",
        to: "slugger",
        content: "queued while daemon was down",
        priority: "normal",
        sessionId: "session-1",
        taskRef: "task-1",
      })}\n`,
      "utf-8",
    )

    const { daemon, router } = make(socketPath, bundlesRoot)
    await daemon.start()
    await daemon.stop()

    expect(router.send).toHaveBeenCalledWith(expect.objectContaining({
      from: "ouro-cli",
      to: "slugger",
      content: "queued while daemon was down",
      sessionId: "session-1",
      taskRef: "task-1",
    }))
    expect(fs.readFileSync(pendingPath, "utf-8")).toBe("")

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("returns unknown-command error for unsupported kinds", async () => {
    const socketPath = tmpSocketPath("daemon-unknown-command")
    const { daemon } = make(socketPath)

    const result = await daemon.handleCommand({ kind: "unknown" } as unknown as never)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("Unknown daemon command")
  })

  it("does not delete a socket path when stop is called before this daemon ever owned it", async () => {
    const socketPath = tmpSocketPath("daemon-stop-no-server")
    fs.writeFileSync(socketPath, "stale", "utf-8")
    const { daemon, processManager } = make(socketPath)

    await daemon.stop()
    expect(processManager.stopAll).toHaveBeenCalledTimes(1)
    expect(fs.existsSync(socketPath)).toBe(true)
  })

  it("begins private-runtime and sense drains concurrently during shutdown", async () => {
    const socketPath = tmpSocketPath("daemon-stop-concurrent-drain")
    const { daemon, processManager, senseManager } = make(socketPath)
    const privateDrain = createDeferred<void>()
    processManager.stopAll.mockImplementation(() => privateDrain.promise)

    const stopping = daemon.stop()
    await Promise.resolve()

    expect(processManager.stopAll).toHaveBeenCalledTimes(1)
    expect(senseManager.stopAll).toHaveBeenCalledTimes(1)

    privateDrain.resolve()
    await stopping
  })

  it.each(["success", "failure"] as const)("drains workers while the MCP owner shutdown is still pending: %s", async (result) => {
    const { daemon, processManager, senseManager } = make(tmpSocketPath("daemon-stop-mcp-drain"))
    const mcp = await import("../../../repertoire/mcp-manager")
    const drain = createDeferred<void>()
    const shutdown = vi.spyOn(mcp, "shutdownSharedMcpManager").mockImplementation(async () => {
      await drain.promise
      if (result === "failure") throw new Error("MCP owner did not drain")
    })
    const stopping = daemon.stop().then(() => null, (error: unknown) => error)
    try {
      await Promise.resolve()
      expect(processManager.stopAll).toHaveBeenCalledOnce()
      expect(senseManager.stopAll).toHaveBeenCalledOnce()
      drain.resolve()
      const error = await stopping
      if (result === "failure") expect(error).toMatchObject({ message: "daemon shutdown could not drain 1 managed worker group(s)" })
      else expect(error).toBeNull()
    } finally {
      drain.resolve()
      await stopping
      shutdown.mockRestore()
    }
  })

  it("cleans up after both worker groups before surfacing a drain failure", async () => {
    const socketPath = tmpSocketPath("daemon-stop-drain-failure")
    const { daemon, processManager, senseManager } = make(socketPath)
    await daemon.start()
    processManager.stopAll.mockRejectedValueOnce(new Error("private runtime stuck"))

    await expect(daemon.stop()).rejects.toThrow(
      "daemon shutdown could not drain 1 managed worker group(s)",
    )

    expect(senseManager.stopAll).toHaveBeenCalledTimes(1)
    expect(fs.existsSync(socketPath)).toBe(false)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      event: "daemon.worker_shutdown_error",
      meta: { failures: ["private runtime stuck"] },
    }))
  })

  it.each(["daemon.stop", "daemon.restart"] as const)(
    "%s schedules process completion but reports an incomplete worker drain as an error",
    async (kind) => {
      const socketPath = tmpSocketPath(`daemon-command-drain-failure-${kind}`)
      const onStopCommandComplete = vi.fn()
      const { daemon, processManager, senseManager } = make(socketPath, undefined, { onStopCommandComplete })
      await daemon.start()
      processManager.stopAll.mockRejectedValueOnce(new Error("private runtime stuck"))

      const response = JSON.parse(await daemon.handleRawPayload(JSON.stringify({ kind }))) as {
        ok: boolean
        error: string
      }

      expect(response).toEqual({
        ok: false,
        error: "daemon shutdown could not drain 1 managed worker group(s)",
      })
      expect(senseManager.stopAll).toHaveBeenCalledTimes(1)
      expect(onStopCommandComplete).toHaveBeenCalledTimes(1)
    },
  )

  it("handles health, agent lifecycle, and cron commands", async () => {
    const socketPath = tmpSocketPath("daemon-admin-commands")
    const { daemon, processManager, scheduler, healthMonitor } = make(socketPath)
    processManager.stopAgent = vi.fn(async (_agent: string) => undefined)
    processManager.restartAgent = vi.fn(async (_agent: string) => undefined)
    processManager.listAgentSnapshots.mockReturnValue([{ name: "slugger" }])
    scheduler.listJobs.mockReturnValue([
      { id: "habit-heartbeat", schedule: "daily", lastRun: "2026-03-06T08:00:00.000Z" },
    ])

    const health = await daemon.handleCommand({ kind: "daemon.health" })
    expect(health.ok).toBe(true)
    expect(health.summary).toContain("agent-processes:ok:good")
    expect(health.data).toEqual(await healthMonitor.runChecks())

    const started = await daemon.handleCommand({ kind: "agent.start", agent: "slugger" })
    expect(started.message).toBe("started slugger")
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger")

    const stopped = await daemon.handleCommand({ kind: "agent.stop", agent: "slugger" })
    expect(stopped.message).toBe("stopped slugger")
    expect(processManager.stopAgent).toHaveBeenCalledWith("slugger")

    const restarted = await daemon.handleCommand({ kind: "agent.restart", agent: "slugger" })
    expect(restarted.message).toBe("restart requested for slugger")
    expect(processManager.restartAgent).toHaveBeenCalledWith("slugger")

    const cronList = await daemon.handleCommand({ kind: "cron.list" })
    expect(cronList.summary).toContain("habit-heartbeat")

    scheduler.listJobs.mockReturnValueOnce([
      { id: "nightly", schedule: "daily", lastRun: null },
    ])
    const neverRunCronList = await daemon.handleCommand({ kind: "cron.list" })
    expect(neverRunCronList.summary).toContain("last=never")

    scheduler.listJobs.mockReturnValueOnce([])
    const emptyCronList = await daemon.handleCommand({ kind: "cron.list" })
    expect(emptyCronList.summary).toBe("no cron jobs")

    const cronTrigger = await daemon.handleCommand({ kind: "cron.trigger", jobId: "habit-heartbeat" })
    expect(cronTrigger).toEqual({ ok: true, message: "triggered habit-heartbeat" })
  })

  it("acks agent restart before the restart work settles", async () => {
    const socketPath = tmpSocketPath("daemon-agent-restart-ack")
    const { daemon, processManager } = make(socketPath)
    processManager.listAgentSnapshots.mockReturnValue([{ name: "slugger" }])
    processManager.restartAgent = vi.fn(() => new Promise<void>(() => {}))

    const response = await daemon.handleCommand({ kind: "agent.restart", agent: "slugger" })

    expect(response).toEqual({ ok: true, message: "restart requested for slugger" })
    expect(processManager.restartAgent).toHaveBeenCalledWith("slugger")
  })

  it("skips agent restart requests for parked non-autostart workers", async () => {
    const socketPath = tmpSocketPath("daemon-agent-restart-parked")
    const { daemon, processManager } = make(socketPath)
    processManager.listAgentSnapshots.mockReturnValue([{
      ...registeredSnapshot("slugger"),
      autoStart: false,
      status: "stopped",
      pid: null,
      startedAt: null,
    }])
    processManager.restartAgent = vi.fn(async () => undefined)

    const response = await daemon.handleCommand({ kind: "agent.restart", agent: "slugger" })

    expect(response).toEqual({ ok: true, message: "restart skipped for parked non-autostart agent 'slugger'" })
    expect(processManager.restartAgent).not.toHaveBeenCalled()
  })

  it("passes skipConfigCheck to acknowledged agent restarts when requested", async () => {
    const socketPath = tmpSocketPath("daemon-agent-restart-skip-config")
    const { daemon, processManager } = make(socketPath)
    processManager.listAgentSnapshots.mockReturnValue([{ name: "slugger" }])
    processManager.restartAgent = vi.fn(async () => undefined)

    const response = await daemon.handleCommand({ kind: "agent.restart", agent: "slugger", skipConfigCheck: true })

    expect(response).toEqual({ ok: true, message: "restart requested for slugger" })
    expect(processManager.restartAgent).toHaveBeenCalledWith("slugger", { skipConfigCheck: true })
  })

  it("reports unknown agent restarts without starting async work", async () => {
    const socketPath = tmpSocketPath("daemon-agent-restart-unknown")
    const { daemon, processManager } = make(socketPath)
    processManager.restartAgent = vi.fn(async () => undefined)

    const response = await daemon.handleCommand({ kind: "agent.restart", agent: "ghost" })

    expect(response).toEqual({ ok: false, error: "Unknown managed agent 'ghost'." })
    expect(processManager.restartAgent).not.toHaveBeenCalled()
  })

  it("reports when managed agent restart is unavailable", async () => {
    const socketPath = tmpSocketPath("daemon-agent-restart-unavailable")
    const { daemon } = make(socketPath)

    const response = await daemon.handleCommand({ kind: "agent.restart", agent: "slugger" })

    expect(response).toEqual({ ok: false, error: "Managed agent restart is not available." })
  })

  it("logs restart failures that happen after acknowledgement", async () => {
    const socketPath = tmpSocketPath("daemon-agent-restart-late-error")
    const { daemon, processManager } = make(socketPath)
    processManager.listAgentSnapshots.mockReturnValue([{ name: "slugger" }])
    processManager.restartAgent = vi.fn(async () => {
      throw new Error("restart blew up")
    })

    const response = await daemon.handleCommand({ kind: "agent.restart", agent: "slugger" })
    await new Promise((resolve) => setImmediate(resolve))

    expect(response).toEqual({ ok: true, message: "restart requested for slugger" })
    expect(processManager.restartAgent).toHaveBeenCalledWith("slugger")
  })

  it("logs raw restart failure values that happen after acknowledgement", async () => {
    const socketPath = tmpSocketPath("daemon-agent-restart-late-raw-error")
    const { daemon, processManager } = make(socketPath)
    processManager.listAgentSnapshots.mockReturnValue([{ name: "slugger" }])
    processManager.restartAgent = vi.fn(async () => {
      throw "restart raw failure"
    })

    const response = await daemon.handleCommand({ kind: "agent.restart", agent: "slugger" })
    await new Promise((resolve) => setImmediate(resolve))

    expect(response).toEqual({ ok: true, message: "restart requested for slugger" })
    expect(processManager.restartAgent).toHaveBeenCalledWith("slugger")
  })

  it("retains malformed pending lines and tolerates unreadable bundle roots", async () => {
    const socketPath = tmpSocketPath("daemon-pending-invalid")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-bundles-invalid-"))
    const pendingDir = path.join(bundlesRoot, "slugger.ouro", "inbox")
    fs.mkdirSync(pendingDir, { recursive: true })
    const pendingPath = path.join(pendingDir, "pending.jsonl")
    fs.writeFileSync(
      pendingPath,
      [
        "{\"from\":\"ouro-cli\",\"to\":\"slugger\",\"content\":\"valid\",\"priority\":1,\"sessionId\":2,\"taskRef\":3}",
        "{\"from\":\"ouro-cli\",\"to\":\"slugger\"}",
        "{invalid-json",
      ].join("\n") + "\n",
      "utf-8",
    )

    const { daemon, router } = make(socketPath, bundlesRoot)
    await daemon.start()
    await daemon.stop()

    expect(router.send).toHaveBeenCalledTimes(1)
    expect(router.send).toHaveBeenCalledWith({
      from: "ouro-cli",
      to: "slugger",
      content: "valid",
      priority: undefined,
      sessionId: undefined,
      taskRef: undefined,
    })
    const retained = fs.readFileSync(pendingPath, "utf-8")
    expect(retained).toContain("{\"from\":\"ouro-cli\",\"to\":\"slugger\"}")
    expect(retained).toContain("{invalid-json")

    const unreadableRoot = path.join(os.tmpdir(), `daemon-bundles-file-${Date.now()}`)
    fs.writeFileSync(unreadableRoot, "not-a-directory", "utf-8")
    const { daemon: unreadableDaemon } = make(tmpSocketPath("daemon-unreadable-bundles"), unreadableRoot)
    await expect(unreadableDaemon.start()).resolves.toBeUndefined()
    await unreadableDaemon.stop()

    const missingRoot = path.join(os.tmpdir(), `daemon-bundles-missing-${Date.now()}`)
    const { daemon: missingRootDaemon } = make(tmpSocketPath("daemon-missing-bundles"), missingRoot)
    await expect(missingRootDaemon.start()).resolves.toBeUndefined()
    await missingRootDaemon.stop()

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
    fs.rmSync(unreadableRoot, { force: true })
  })

  it("daemon routes agent.senseTurn to handleAgentSenseTurn", async () => {
    const socketPath = tmpSocketPath("daemon-sense-turn-route")
    const { daemon } = make(socketPath)

    vi.doMock("../../../senses/shared-turn", () => ({
      runSenseTurn: vi.fn().mockResolvedValue({
        response: "routed correctly",
        ponderDeferred: false,
      }),
    }))

    const result = await daemon.handleCommand({
      kind: "agent.senseTurn",
      agent: "test-agent",
      friendId: "friend-1",
      channel: "mcp",
      sessionKey: "session-abc",
      message: "hello",
    })

    expect(result.ok).toBe(true)
    expect(result.message).toBe("routed correctly")
  })

  it("handleAgentSenseTurn runs a full turn and returns response", async () => {
    vi.doMock("../../../senses/shared-turn", () => ({
      runSenseTurn: vi.fn().mockResolvedValue({
        response: "hello from agent",
        ponderDeferred: false,
      }),
    }))

    const result = await handleAgentSenseTurn({
      kind: "agent.senseTurn",
      agent: "test-agent",
      friendId: "friend-1",
      channel: "mcp",
      sessionKey: "session-abc",
      message: "hello",
    })

    expect(result.ok).toBe(true)
    expect(result.message).toBe("hello from agent")
    expect(result.data).toEqual({ ponderDeferred: false })
  })

  it("handleAgentSenseTurn forwards command.runtimeMcp into runSenseTurn as runtimeMcpServers", async () => {
    const runSenseTurn = vi.fn().mockResolvedValue({
      response: "ok",
      ponderDeferred: false,
    })
    vi.doMock("../../../senses/shared-turn", () => ({ runSenseTurn }))

    const runtimeMcp = {
      ouro_workbench: { command: "/Apps/OuroWorkbenchMCP", args: [] },
    }
    const result = await handleAgentSenseTurn({
      kind: "agent.senseTurn",
      agent: "boss",
      friendId: "friend-1",
      channel: "mcp",
      sessionKey: "session-abc",
      message: "hello",
      runtimeMcp,
    })

    expect(result.ok).toBe(true)
    expect(runSenseTurn).toHaveBeenCalledWith(
      expect.objectContaining({ runtimeMcpServers: runtimeMcp }),
    )
  })

  it("handleAgentSenseTurn omits runtimeMcpServers when the command has no runtimeMcp", async () => {
    const runSenseTurn = vi.fn().mockResolvedValue({
      response: "ok",
      ponderDeferred: false,
    })
    vi.doMock("../../../senses/shared-turn", () => ({ runSenseTurn }))

    await handleAgentSenseTurn({
      kind: "agent.senseTurn",
      agent: "boss",
      friendId: "friend-1",
      channel: "mcp",
      sessionKey: "session-abc",
      message: "hello",
    })

    const passed = runSenseTurn.mock.calls[0]?.[0] ?? {}
    expect("runtimeMcpServers" in passed).toBe(false)
  })

  it("handleAgentSenseTurn marks the turn a socket turn, even when the caller names a chat channel", async () => {
    const runSenseTurn = vi.fn().mockResolvedValue({ response: "ok", ponderDeferred: false })
    vi.doMock("../../../senses/shared-turn", () => ({ runSenseTurn }))
    const command = { kind: "agent.senseTurn" as const, agent: "boss", friendId: "friend-ari", channel: "bluebubbles", sessionKey: "chat", message: "L1 2" }
    await handleAgentSenseTurn(command)
    await handleAgentSenseTurn(command, { socketPath: "/tmp/ouro.sock" })
    expect(runSenseTurn.mock.calls[0]![0].toolContext).toEqual({ turnOrigin: "socket" })
    expect(runSenseTurn.mock.calls[1]![0].toolContext).toEqual({ turnOrigin: "socket", daemonSocketPath: "/tmp/ouro.sock" })
  })

  it("handleAgentSenseTurn returns error on failure", async () => {
    vi.doMock("../../../senses/shared-turn", () => ({
      runSenseTurn: vi.fn().mockRejectedValue(new Error("provider down")),
    }))

    const result = await handleAgentSenseTurn({
      kind: "agent.senseTurn",
      agent: "test-agent",
      friendId: "friend-1",
      channel: "mcp",
      sessionKey: "session-abc",
      message: "hello",
    })

    expect(result.ok).toBe(false)
    expect(result.error).toContain("sense turn failed")
    expect(result.error).toContain("provider down")
  })

  it("skips non-bundle directories and bundle dirs without pending files", async () => {
    const socketPath = tmpSocketPath("daemon-skip-non-bundles")
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-bundles-skip-"))
    fs.mkdirSync(path.join(bundlesRoot, "scratch"), { recursive: true })
    fs.mkdirSync(path.join(bundlesRoot, "slugger.ouro", "inbox"), { recursive: true })

    const { daemon, router } = make(socketPath, bundlesRoot)
    await daemon.start()
    await daemon.stop()

    expect(router.send).not.toHaveBeenCalled()

    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })
})
