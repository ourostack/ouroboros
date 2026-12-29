import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"

const { listEnabledBundleAgentsMock } = vi.hoisted(() => ({
  listEnabledBundleAgentsMock: vi.fn(() => [] as string[]),
}))

vi.mock("../../../heart/daemon/agent-discovery", () => ({
  listHomeBundleAgents: listEnabledBundleAgentsMock,
  listAllBundleAgents: () => [],
  listBundleSyncRows: vi.fn(() => []),
  readPrivateRuntimeConfig: vi.fn(() => ({ autoStart: true, source: "privateRuntime" })),
}))

vi.mock("../../../heart/daemon/agent-config-check", () => ({
  checkAgentConfig: vi.fn(() => ({ ok: true })),
  checkAgentConfigWithProviderHealth: vi.fn(async () => ({ ok: true })),
}))

// Startup refreshes runtime credentials per agent; keep the real vault/bw path out of this isolation test.
const { refreshRuntimeCredentialConfigMock, refreshMachineRuntimeCredentialConfigMock } = vi.hoisted(() => {
  const unavailable = { ok: false, reason: "missing", itemPath: "test", error: "stubbed" }
  return {
    refreshRuntimeCredentialConfigMock: vi.fn(async (..._args: unknown[]) => unavailable),
    refreshMachineRuntimeCredentialConfigMock: vi.fn(async (..._args: unknown[]) => unavailable),
  }
})
vi.mock("../../../heart/runtime-credentials", () => ({
  confirmedAbsentRuntimeCredentialItems: vi.fn(() => []),
  readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: false, reason: "missing", itemPath: "test", error: "stubbed" })),
  readRuntimeCredentialConfig: vi.fn(() => ({ ok: false, reason: "missing", itemPath: "test", error: "stubbed" })),
  refreshRuntimeCredentialConfig: refreshRuntimeCredentialConfigMock,
  refreshMachineRuntimeCredentialConfig: refreshMachineRuntimeCredentialConfigMock,
}))

vi.mock("../../../heart/provider-credentials", () => ({
  readProviderCredentialPool: vi.fn(() => ({ ok: false, reason: "missing", poolPath: "test", error: "stubbed" })),
}))

vi.mock("../../../heart/provider-ping-child", () => ({
  pingProviderInChild: vi.fn(async () => ({ ok: true })),
}))

// Keep Sentinel receipt atomic-file writes (fsync) and real background timers out of this error-boundary test.
vi.mock("../../../heart/context-loss-sentinel", () => ({
  refreshContextLossSentinel: vi.fn(async () => ({ verdict: "ready", signals: [], summary: "ok" })),
}))

vi.mock("../../../heart/daemon/daemon-health", () => ({
  DaemonHealthWriter: class MockDaemonHealthWriter {
    writeHealth = vi.fn()
  },
  createHealthNervesSink: vi.fn(() => () => {}),
  markLastRunDown: vi.fn(),
  getDefaultHealthPath: vi.fn(() => "/tmp/mock-daemon-health.json"),
  startDaemonHealthHeartbeat: vi.fn(() => () => {}),
}))

vi.mock("../../../nerves/index", () => ({
  registerGlobalLogSink: vi.fn(() => () => {}),
}))

vi.mock("../../../heart/daemon/task-scheduler", () => ({
  TaskDrivenScheduler: class MockTaskDrivenScheduler {
    listJobs = vi.fn(() => [])
    triggerJob = vi.fn(async () => ({ ok: false, message: "stubbed" }))
    start = vi.fn()
    stop = vi.fn()
    reconcile = vi.fn()
    recordTaskRun = vi.fn()
  },
}))

vi.mock("../../../heart/daemon/message-router", () => ({
  FileMessageRouter: class MockFileMessageRouter {},
}))

vi.mock("../../../heart/daemon/owner-channel-outage", () => ({
  OwnerChannelOutageWatcher: class MockOwnerChannelOutageWatcher {
    check = vi.fn()
  },
  lazyOwnerAlertRoutes: vi.fn(() => []),
}))

vi.mock("../../../heart/daemon/pulse", () => ({
  flushPulse: vi.fn(),
}))

vi.mock("../../../heart/daemon/mcp-canary", () => ({
  createMcpStatusCanaryProbe: vi.fn((options: { agent: string }) => ({
    name: `mcp-canary:${options.agent}`,
    check: async () => ({ ok: true }),
  })),
}))

vi.mock("../../../heart/daemon/agent-home", () => ({
  checkAgentHomes: vi.fn(async () => ({
    displaced: [],
    health: { name: "agent-homes", status: "ok", message: "ok" },
  })),
}))

vi.mock("../../../heart/daemon/portable-git", () => ({
  activatePortableGit: vi.fn(() => ({ status: "absent" })),
}))

vi.mock("../../../heart/daemon/home-filesystem", () => ({
  unsupportedHomeFilesystem: vi.fn(() => null),
}))

vi.mock("../../../heart/machine-identity", () => ({
  loadOrCreateMachineIdentity: vi.fn(() => ({
    schemaVersion: 1,
    machineId: "machine_test",
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z",
    hostnameAliases: [],
  })),
}))

vi.mock("../../../heart/daemon/linux-service", () => ({
  readServiceRecord: vi.fn(() => null),
  resolveDaemonWorkerLimits: vi.fn(() => ({})),
}))

vi.mock("../../../heart/daemon/container-credential-bootstrap", () => ({
  loadContainerCredentialBootstrap: vi.fn(async () => []),
}))

vi.mock("../../../heart/daemon/container-runtime", () => ({
  readContainerRuntimePolicy: vi.fn(() => null),
}))

vi.mock("../../../heart/daemon/supercronic-supervisor", () => ({
  SupercronicSupervisor: class MockSupercronicSupervisor {},
}))

vi.mock("../../../heart/daemon/scheduler-attestation", () => ({
  consumeSchedulerFire: vi.fn(),
  schedulerCrontabPath: vi.fn(() => "/mock/crontab"),
  verifySchedulerFireCommand: vi.fn(),
}))

vi.mock("../../../senses/telegram-identity-key", () => ({
  readOrCreateTelegramIdentityKey: vi.fn(() => "mock-key"),
}))

vi.mock("../../../heart/daemon/presence-daemon", () => ({
  PresenceTicker: class MockPresenceTicker {
    shouldStartSchedulers = vi.fn(() => true)
    tick = vi.fn(async () => undefined)
  },
}))

vi.mock("../../../heart/daemon/presence", () => ({
  leavePresence: vi.fn(async () => true),
  readLocalPresenceSettings: vi.fn(() => ({ enabled: false })),
}))

vi.mock("../../../heart/sync", () => ({
  abortInFlightSync: vi.fn(),
  queueBundleSyncNotices: vi.fn(),
  syncNow: vi.fn(async () => ({ ok: true })),
}))

vi.mock("../../../heart/sync-health", () => ({
  checkBundleSyncHealth: vi.fn(() => ({ name: "bundle-sync", status: "ok", message: "ok" })),
}))

vi.mock("../../../heart/sync-lock", () => ({
  clearOwnStaleSyncLock: vi.fn(),
}))

vi.mock("../../../heart/external-events/router", () => ({
  getExternalEventRoot: vi.fn(() => "/mock/external-events"),
  prepareProductExternalEvents: vi.fn(),
}))

vi.mock("../../../heart/awaiting/a2a-await-delivery", () => ({
  createA2AAwaitOwnerDeliverer: vi.fn(() => vi.fn(async () => ({ status: "delivered_now", detail: "ok" }))),
}))

vi.mock("../../../heart/daemon/app-sessions-record", () => ({
  appSessionsRecord: vi.fn(() => undefined),
}))

vi.mock("../../../heart/daemon/runtime-mode", () => ({
  detectRuntimeMode: vi.fn(() => "production"),
}))

vi.mock("../../../rsvp/habit-policy", () => ({
  isRsvpHabitName: vi.fn(() => false),
}))

vi.mock("../../../mind/bundle-manifest", () => ({
  getPackageVersion: vi.fn(() => "0.1.0-test"),
}))

const {
  habitSchedulerStartMock,
  habitSchedulerStopMock,
  habitSchedulerWatchMock,
  habitSchedulerStopWatchMock,
  habitSchedulerStartPeriodicReconciliationMock,
  habitSchedulerCtorHook,
} = vi.hoisted(() => ({
  habitSchedulerStartMock: vi.fn(),
  habitSchedulerStopMock: vi.fn(),
  habitSchedulerWatchMock: vi.fn(),
  habitSchedulerStopWatchMock: vi.fn(),
  habitSchedulerStartPeriodicReconciliationMock: vi.fn(),
  habitSchedulerCtorHook: vi.fn(),
}))

const { migrateHabitsFromTaskSystemMock } = vi.hoisted(() => ({
  migrateHabitsFromTaskSystemMock: vi.fn(),
}))

vi.mock("../../../heart/habits/habit-scheduler", () => ({
  HabitScheduler: class MockHabitScheduler {
    constructor(public options: { agent: string }) {
      // Allow tests to throw from the constructor by configuring habitSchedulerCtorHook
      habitSchedulerCtorHook(options)
    }
    start = habitSchedulerStartMock
    stop = habitSchedulerStopMock
    watchForChanges = habitSchedulerWatchMock
    stopWatching = habitSchedulerStopWatchMock
    startPeriodicReconciliation = habitSchedulerStartPeriodicReconciliationMock
  },
}))

vi.mock("../../../heart/habits/habit-migration", () => ({
  migrateHabitsFromTaskSystem: migrateHabitsFromTaskSystemMock,
}))

const { sendDaemonCommandMock } = vi.hoisted(() => ({
  sendDaemonCommandMock: vi.fn(async () => ({ ok: true })),
}))

const { sendTelegramAwaitFollowUpMock } = vi.hoisted(() => ({
  sendTelegramAwaitFollowUpMock: vi.fn(async () => ({ status: "delivered_now", detail: "accepted" })),
}))

vi.mock("../../../senses/telegram", () => ({
  sendTelegramAwaitFollowUp: sendTelegramAwaitFollowUpMock,
}))

vi.mock("../../../heart/daemon/socket-client", () => ({
  sendDaemonCommand: sendDaemonCommandMock,
}))

const { recordAwaitDispatchMock } = vi.hoisted(() => ({
  recordAwaitDispatchMock: vi.fn(),
}))

vi.mock("../../../heart/awaiting/await-runtime-state", () => ({
  readAwaitRuntimeState: vi.fn(() => null),
  recordAwaitDispatch: recordAwaitDispatchMock,
}))

const { daemonProcessManagerSendToAgentMock } = vi.hoisted(() => ({
  daemonProcessManagerSendToAgentMock: vi.fn(),
}))

const {
  awaitSchedulerStartMock,
  awaitSchedulerStopMock,
  awaitSchedulerWatchMock,
  awaitSchedulerStopWatchMock,
  awaitSchedulerStartPeriodicReconciliationMock,
  awaitSchedulerCtorHook,
} = vi.hoisted(() => ({
  awaitSchedulerStartMock: vi.fn(),
  awaitSchedulerStopMock: vi.fn(),
  awaitSchedulerWatchMock: vi.fn(),
  awaitSchedulerStopWatchMock: vi.fn(),
  awaitSchedulerStartPeriodicReconciliationMock: vi.fn(),
  awaitSchedulerCtorHook: vi.fn(),
}))

vi.mock("../../../heart/awaiting/await-scheduler", () => ({
  AwaitScheduler: class MockAwaitScheduler {
    constructor(public options: { agent: string }) {
      awaitSchedulerCtorHook(options)
    }
    start = awaitSchedulerStartMock
    stop = awaitSchedulerStopMock
    watchForChanges = awaitSchedulerWatchMock
    stopWatching = awaitSchedulerStopWatchMock
    startPeriodicReconciliation = awaitSchedulerStartPeriodicReconciliationMock
  },
}))

const { archiveAndAlertExpiredAwaitMock } = vi.hoisted(() => ({
  archiveAndAlertExpiredAwaitMock: vi.fn(async () => ({ archived: false, alerted: false })),
}))

vi.mock("../../../heart/awaiting/await-expiry", () => ({
  archiveAndAlertExpiredAwait: archiveAndAlertExpiredAwaitMock,
}))

vi.mock("../../../heart/daemon/os-cron-deps", () => ({
  createRealOsCronDeps: vi.fn(() => ({
    exec: vi.fn(),
    writeFile: vi.fn(),
    removeFile: vi.fn(),
    existsFile: vi.fn(() => false),
    listDir: vi.fn(() => []),
    mkdirp: vi.fn(),
    homeDir: "/mock/home",
  })),
  resolveOuroBinaryPath: vi.fn(() => "/usr/local/bin/ouro"),
}))

const { writeDaemonTombstoneMock } = vi.hoisted(() => ({
  writeDaemonTombstoneMock: vi.fn(),
}))

vi.mock("../../../heart/daemon/daemon-tombstone", () => ({
  writeDaemonTombstone: writeDaemonTombstoneMock,
}))

vi.mock("../../../heart/config", () => ({
  getBlueBubblesChannelConfig: vi.fn(() => ({
    port: 18790,
    webhookPath: "/bluebubbles-webhook",
    requestTimeoutMs: 30000,
  })),
}))

describe("daemon entry error boundary — per-agent habit setup isolation", () => {
  let testHomeRoot: string
  let originalHome: string | undefined

  beforeEach(() => {
    originalHome = process.env.HOME
    testHomeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-entry-error-home-"))
    process.env.HOME = testHomeRoot
    sendDaemonCommandMock.mockResolvedValue({ ok: true })
    sendTelegramAwaitFollowUpMock.mockResolvedValue({ status: "delivered_now", detail: "accepted" })
    archiveAndAlertExpiredAwaitMock.mockResolvedValue({ archived: false, alerted: false })
  })

  afterEach(() => {
    listEnabledBundleAgentsMock.mockReset()
    listEnabledBundleAgentsMock.mockReturnValue([])
    habitSchedulerStartMock.mockReset()
    habitSchedulerStopMock.mockReset()
    habitSchedulerWatchMock.mockReset()
    habitSchedulerStopWatchMock.mockReset()
    habitSchedulerStartPeriodicReconciliationMock.mockReset()
    habitSchedulerCtorHook.mockReset()
    awaitSchedulerStartMock.mockReset()
    awaitSchedulerStopMock.mockReset()
    awaitSchedulerWatchMock.mockReset()
    awaitSchedulerStopWatchMock.mockReset()
    awaitSchedulerStartPeriodicReconciliationMock.mockReset()
    awaitSchedulerCtorHook.mockReset()
    sendDaemonCommandMock.mockReset()
    sendTelegramAwaitFollowUpMock.mockReset()
    recordAwaitDispatchMock.mockReset()
    daemonProcessManagerSendToAgentMock.mockReset()
    archiveAndAlertExpiredAwaitMock.mockReset()
    migrateHabitsFromTaskSystemMock.mockReset()
    writeDaemonTombstoneMock.mockReset()
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
    fs.rmSync(testHomeRoot, { recursive: true, force: true })
    if (originalHome === undefined) {
      delete process.env.HOME
    } else {
      process.env.HOME = originalHome
    }
  })

  function waitForNervesEvent(emitNervesEvent: ReturnType<typeof vi.fn>, eventName: string): Promise<void> {
    return new Promise<void>((resolve) => {
      const prior = emitNervesEvent.getMockImplementation()
      emitNervesEvent.mockImplementation((entry: { event?: string }, ...rest: unknown[]) => {
        if (entry?.event === eventName) {
          resolve()
        }
        return prior?.(entry, ...rest)
      })
    })
  }

  /**
   * Helper: set up standard mocks for daemon-entry import.
   * Returns the emitNervesEvent spy and a startupComplete promise that resolves
   * deterministically once daemon-entry finishes per-agent scheduler setup.
   */
  function setupDaemonMocks() {
    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()

    let resolveStartup!: () => void
    let rejectStartup!: (error: Error) => void
    const startupComplete = new Promise<void>((resolve, reject) => {
      resolveStartup = resolve
      rejectStartup = reject
    })

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => {
      rejectStartup(new Error(`daemon-entry called process.exit(${String(code)}) unexpectedly`))
      return code as never
    }) as never)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as never)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as never)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as never)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class {
        start = start
        stop = stop
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class {
        listAgentSnapshots = vi.fn(() => [])
        sendToAgent = daemonProcessManagerSendToAgentMock
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class {
        listSenseRows = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/daemon/health-monitor", () => ({
      HealthMonitor: class {
        runChecks = vi.fn(async () => [])
        startPeriodicChecks = vi.fn(() => resolveStartup())
        stopPeriodicChecks = vi.fn()
      },
      readDiskFreeBytes: vi.fn(() => null),
      readDiskUsagePercent: vi.fn(() => null),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    return { emitNervesEvent, start, stop, startupComplete }
  }

  it("continues setting up remaining agents when HabitScheduler constructor throws for one agent", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha", "bravo", "charlie"])

    // Make the HabitScheduler constructor throw only for "bravo"
    habitSchedulerCtorHook.mockImplementation((options: { agent: string }) => {
      if (options.agent === "bravo") {
        throw new Error("HabitScheduler init failed for bravo")
      }
    })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    // alpha and charlie should have had their schedulers started
    expect(habitSchedulerStartMock).toHaveBeenCalledTimes(2)
    expect(habitSchedulerWatchMock).toHaveBeenCalledTimes(2)

    // Error should have been logged for bravo
    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.habit_setup_error",
        meta: expect.objectContaining({
          agent: "bravo",
        }),
      }),
    )

    // process.exit should NOT have been called (daemon stays alive)
    expect(process.exit).not.toHaveBeenCalled()
  })

  it("continues when migrateHabitsFromTaskSystem throws for one agent", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha", "bravo"])

    // Make migration throw only for alpha
    migrateHabitsFromTaskSystemMock.mockImplementation((bundleRoot: string) => {
      if (path.basename(bundleRoot) === "alpha.ouro") {
        throw new Error("migration failed for alpha")
      }
    })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    // bravo should still have its scheduler started
    expect(habitSchedulerStartMock).toHaveBeenCalledTimes(1)
    expect(habitSchedulerWatchMock).toHaveBeenCalledTimes(1)

    // Error logged for alpha
    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.habit_setup_error",
        meta: expect.objectContaining({
          agent: "alpha",
        }),
      }),
    )
  })

  it("continues when scheduler.start() throws for one agent", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha", "bravo"])

    // Make start() throw only on first call (alpha)
    let startCallCount = 0
    habitSchedulerStartMock.mockImplementation(() => {
      startCallCount++
      if (startCallCount === 1) {
        throw new Error("start failed for alpha")
      }
    })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    // Both agents had their constructors called, both had start() called
    expect(habitSchedulerStartMock).toHaveBeenCalledTimes(2)
    // Only bravo's watchForChanges should have been called (alpha threw during start)
    expect(habitSchedulerWatchMock).toHaveBeenCalledTimes(1)

    // Error logged for alpha
    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.habit_setup_error",
        meta: expect.objectContaining({
          agent: "alpha",
        }),
      }),
    )
  })

  it("emits nerves event with the failing agent name in the error metadata", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["failbot"])

    habitSchedulerStartMock.mockImplementation(() => {
      throw new Error("scheduler kaboom")
    })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.habit_setup_error",
        message: expect.stringContaining("failbot"),
        meta: expect.objectContaining({
          agent: "failbot",
          error: "scheduler kaboom",
        }),
      }),
    )
  })

  it("all non-failing agents still get their habit schedulers started when multiple agents fail", async () => {
    vi.resetModules()
    // Guard against random mkdtempSync suffixes containing "a2" matching ancestor
    // path segments instead of the agent bundle name (issue #1647).
    const homeWithA2Segment = path.join(testHomeRoot, "home-with-a2-segment")
    fs.mkdirSync(homeWithA2Segment, { recursive: true })
    process.env.HOME = homeWithA2Segment

    listEnabledBundleAgentsMock.mockReturnValue(["a1", "a2", "a3", "a4"])
    refreshRuntimeCredentialConfigMock.mockClear()
    refreshMachineRuntimeCredentialConfigMock.mockClear()

    // a2 migration fails
    migrateHabitsFromTaskSystemMock.mockImplementation((bundleRoot: string) => {
      if (path.basename(bundleRoot) === "a2.ouro") {
        throw new Error("migration failed")
      }
    })

    // a3 start fails (it's the 2nd successful constructor: a1, a3, a4 get constructed; a2 fails at migration)
    let startCount = 0
    habitSchedulerStartMock.mockImplementation(() => {
      startCount++
      if (startCount === 2) {
        throw new Error("start failed")
      }
    })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    expect(habitSchedulerStartMock).toHaveBeenCalledTimes(3)
    // a1 and a4 should have watchForChanges called (a2 failed at migration, a3 failed at start)
    expect(habitSchedulerWatchMock).toHaveBeenCalledTimes(2)

    // Two error events should have been emitted
    const errorEvents = (emitNervesEvent.mock.calls as Array<[{ event?: string }]>).filter(
      (call) => call[0].event === "daemon.habit_setup_error",
    )
    expect(errorEvents).toHaveLength(2)

    // Startup credential reads went through the stubs, never the real vault store.
    expect(refreshRuntimeCredentialConfigMock).toHaveBeenCalled()
    expect(refreshMachineRuntimeCredentialConfigMock).toHaveBeenCalled()

    // process.exit should NOT have been called
    expect(process.exit).not.toHaveBeenCalled()
  })

  it("handles non-Error throws by converting to string in the error metadata", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["stringbot"])

    // Throw a raw string instead of an Error object
    habitSchedulerCtorHook.mockImplementation(() => {
      throw "raw string failure"  // eslint-disable-line no-throw-literal
    })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.habit_setup_error",
        meta: expect.objectContaining({
          agent: "stringbot",
          error: "raw string failure",
        }),
      }),
    )
  })

  it("wires scheduled await checks through private wake instead of direct await messages", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    let awaitOptions: {
      agent: string
      onAwaitFire: (awaitName: string) => void
    } | null = null
    awaitSchedulerCtorHook.mockImplementation((options: {
      agent: string
      onAwaitFire: (awaitName: string) => void
    }) => {
      awaitOptions = options
    })

    const { startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", "/tmp/ouro-await-test.sock"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete
    expect(awaitSchedulerCtorHook).toHaveBeenCalledTimes(1)

    recordAwaitDispatchMock.mockClear()
    const dispatched = new Promise<void>((resolve) => {
      recordAwaitDispatchMock.mockImplementationOnce(() => resolve())
    })
    awaitOptions?.onAwaitFire("hey_export")
    await dispatched

    // The cadence is the scheduler's to advance. Without this the only writer of
    // last_checked is the agent calling resolve_await, so a woken turn that does
    // anything else leaves the await firing forever and recording nothing.
    expect(recordAwaitDispatchMock).toHaveBeenCalledWith(
      expect.any(String),
      "hey_export",
      expect.stringMatching(/^\d{4}-\d{2}-\d{2}T/u),
    )

    expect(sendDaemonCommandMock).toHaveBeenCalledWith(
      "/tmp/ouro-await-test.sock",
      expect.objectContaining({
        kind: "private.wake",
        agent: "alpha",
        reason: "scheduled await condition check for hey_export",
        triggerSource: "await-scheduler",
        budgetClass: "scheduled",
        originRefs: [
          { kind: "await", id: "hey_export" },
          { kind: "scheduler", id: "await-scheduler" },
        ],
      }),
    )
    expect(sendDaemonCommandMock).not.toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({ kind: "inner.wake" }),
    )
    expect(daemonProcessManagerSendToAgentMock).not.toHaveBeenCalledWith("alpha", expect.objectContaining({
      type: "await",
      awaitName: "hey_export",
    }))
  })

  it("records failed scheduled await private wake dispatch and continues", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    let awaitOptions: {
      agent: string
      onAwaitFire: (awaitName: string) => void
    } | null = null
    awaitSchedulerCtorHook.mockImplementation((options: {
      agent: string
      onAwaitFire: (awaitName: string) => void
    }) => {
      awaitOptions = options
    })
    sendDaemonCommandMock.mockRejectedValueOnce(new Error("socket write failed"))

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", "/tmp/ouro-await-failed-wake.sock"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete
    expect(awaitSchedulerCtorHook).toHaveBeenCalledTimes(1)

    recordAwaitDispatchMock.mockClear()
    const dispatchErrorLogged = waitForNervesEvent(emitNervesEvent, "daemon.await_private_wake_dispatch_error")
    expect(() => awaitOptions?.onAwaitFire("hey_export")).not.toThrow()
    await dispatchErrorLogged
    // A failed wake is not a check: recording it would silence the await for a
    // whole cadence over a dispatch that never reached the runtime.
    expect(recordAwaitDispatchMock).not.toHaveBeenCalled()
    expect(sendDaemonCommandMock).toHaveBeenCalledWith(
      "/tmp/ouro-await-failed-wake.sock",
      expect.objectContaining({
        kind: "private.wake",
        agent: "alpha",
        triggerSource: "await-scheduler",
        originRefs: [
          { kind: "await", id: "hey_export" },
          { kind: "scheduler", id: "await-scheduler" },
        ],
      }),
    )
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      component: "daemon",
      event: "daemon.await_private_wake_dispatch_error",
      meta: {
        agent: "alpha",
        awaitName: "hey_export",
        triggerSource: "await-scheduler",
        socketPath: "/tmp/ouro-await-failed-wake.sock",
        error: "socket write failed",
      },
    }))
    expect(daemonProcessManagerSendToAgentMock).not.toHaveBeenCalledWith("alpha", expect.objectContaining({
      type: "await",
      awaitName: "hey_export",
    }))
  })

  it("records raw failed scheduled await private wake dispatch values", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    let awaitOptions: {
      agent: string
      onAwaitFire: (awaitName: string) => void
    } | null = null
    awaitSchedulerCtorHook.mockImplementation((options: {
      agent: string
      onAwaitFire: (awaitName: string) => void
    }) => {
      awaitOptions = options
    })
    sendDaemonCommandMock.mockRejectedValueOnce("raw socket failure")

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", "/tmp/ouro-await-raw-failed-wake.sock"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete
    expect(awaitSchedulerCtorHook).toHaveBeenCalledTimes(1)

    const dispatchErrorLogged = waitForNervesEvent(emitNervesEvent, "daemon.await_private_wake_dispatch_error")
    expect(() => awaitOptions?.onAwaitFire("hey_export")).not.toThrow()
    await dispatchErrorLogged
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      component: "daemon",
      event: "daemon.await_private_wake_dispatch_error",
      meta: {
        agent: "alpha",
        awaitName: "hey_export",
        triggerSource: "await-scheduler",
        socketPath: "/tmp/ouro-await-raw-failed-wake.sock",
        error: "raw socket failure",
      },
    }))
  })

  it("records failed await-expiry private wake dispatch and continues", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    let awaitOptions: {
      agent: string
      onAwaitExpire: (awaitName: string) => void
    } | null = null
    awaitSchedulerCtorHook.mockImplementation((options: {
      agent: string
      onAwaitExpire: (awaitName: string) => void
    }) => {
      awaitOptions = options
    })
    archiveAndAlertExpiredAwaitMock.mockImplementationOnce(async (options: {
      deliveryDeps: { queuePending: (message: unknown) => void }
    }) => {
      options.deliveryDeps.queuePending({ id: "pending-await-alert" })
      return { archived: true, alerted: true }
    })
    sendDaemonCommandMock.mockRejectedValueOnce(new Error("expiry socket write failed"))

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", "/tmp/ouro-await-expire-failed-wake.sock"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete
    expect(awaitSchedulerCtorHook).toHaveBeenCalledTimes(1)

    const dispatchErrorLogged = waitForNervesEvent(emitNervesEvent, "daemon.await_private_wake_dispatch_error")
    expect(() => awaitOptions?.onAwaitExpire("hey_export")).not.toThrow()
    await dispatchErrorLogged
    expect(sendDaemonCommandMock).toHaveBeenCalledWith(
      "/tmp/ouro-await-expire-failed-wake.sock",
      expect.objectContaining({
        kind: "private.wake",
        agent: "alpha",
        triggerSource: "await-expiry",
        originRefs: [
          { kind: "await", id: "hey_export" },
          { kind: "await-alert", id: "expired" },
        ],
      }),
    )
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "error",
      component: "daemon",
      event: "daemon.await_private_wake_dispatch_error",
      meta: {
        agent: "alpha",
        awaitName: "hey_export",
        triggerSource: "await-expiry",
        socketPath: "/tmp/ouro-await-expire-failed-wake.sock",
        error: "expiry socket write failed",
      },
    }))
    expect(daemonProcessManagerSendToAgentMock).not.toHaveBeenCalledWith("alpha", expect.objectContaining({
      type: "await",
      awaitName: "hey_export",
    }))
  })

  it("wires queued await-expiry alerts through private wake instead of the legacy wake alias", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    let awaitOptions: {
      agent: string
      onAwaitExpire: (awaitName: string) => void
    } | null = null
    awaitSchedulerCtorHook.mockImplementation((options: {
      agent: string
      onAwaitExpire: (awaitName: string) => void
    }) => {
      awaitOptions = options
    })
    archiveAndAlertExpiredAwaitMock.mockImplementationOnce(async (options: {
      deliveryDeps: { queuePending: (message: unknown) => void }
    }) => {
      options.deliveryDeps.queuePending({ id: "pending-await-alert" })
      return { archived: true, alerted: true }
    })

    const { startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", "/tmp/ouro-await-expire-test.sock"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete
    expect(awaitSchedulerCtorHook).toHaveBeenCalledTimes(1)

    const wakeDispatched = new Promise<void>((resolve) => {
      sendDaemonCommandMock.mockImplementationOnce(async () => {
        resolve()
        return { ok: true }
      })
    })
    awaitOptions?.onAwaitExpire("hey_export")
    await wakeDispatched

    expect(archiveAndAlertExpiredAwaitMock).toHaveBeenCalledWith(expect.objectContaining({
      agentName: "alpha",
      awaitName: "hey_export",
    }))
    expect(sendDaemonCommandMock).toHaveBeenCalledWith(
      "/tmp/ouro-await-expire-test.sock",
      expect.objectContaining({
        kind: "private.wake",
        agent: "alpha",
        reason: "queued await expiry alert for hey_export",
        triggerSource: "await-expiry",
        budgetClass: "scheduled",
        originRefs: [
          { kind: "await", id: "hey_export" },
          { kind: "await-alert", id: "expired" },
        ],
      }),
    )
    expect(sendDaemonCommandMock).not.toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({ kind: "inner.wake" }),
    )
    expect(daemonProcessManagerSendToAgentMock).not.toHaveBeenCalledWith("alpha", expect.objectContaining({
      type: "await",
      awaitName: "hey_export",
    }))
  })

  it("wires await expiry to accepted Telegram delivery instead of the fallback wake queue", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    const awaitRoot = path.join(testHomeRoot, "AgentBundles", "alpha.ouro", "awaiting")
    fs.mkdirSync(awaitRoot, { recursive: true })
    fs.writeFileSync(path.join(awaitRoot, "movie.md"), [
      "---",
      "condition: Movie request",
      "cadence: 5m",
      "alert: telegram",
      "mode: full",
      "max_age: 1m",
      "status: pending",
      "created_at: 2026-08-29T00:00:00.000Z",
      "filed_from: telegram",
      "filed_for_friend_id: sibling",
      "filed_from_key: telegram:777:888",
      "request_id: request-1",
      "---",
      "",
    ].join("\n"))
    let awaitOptions: { onAwaitExpire: (awaitName: string) => void } | null = null
    awaitSchedulerCtorHook.mockImplementation((options: { onAwaitExpire: (awaitName: string) => void }) => { awaitOptions = options })
    let expiryPromise: Promise<unknown> | null = null
    archiveAndAlertExpiredAwaitMock.mockImplementationOnce((options) => {
      expiryPromise = vi
        .importActual<typeof import("../../../heart/awaiting/await-expiry")>("../../../heart/awaiting/await-expiry")
        .then((actual) => actual.archiveAndAlertExpiredAwait(options as never))
      return expiryPromise as Promise<{ archived: boolean; alerted: boolean }>
    })
    const { startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", "/tmp/ouro-await-expire-live.sock"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete
    expect(awaitSchedulerCtorHook).toHaveBeenCalledTimes(1)
    awaitOptions?.onAwaitExpire("movie")
    expect(expiryPromise).not.toBeNull()
    await expiryPromise

    expect(sendTelegramAwaitFollowUpMock).toHaveBeenCalledWith("alpha", expect.objectContaining({
      requestId: "request-1",
      deliveryId: "await:movie:expired",
    }))
    expect(fs.readFileSync(path.join(awaitRoot, ".done", "movie.md"), "utf8")).toContain("status: expired")
    expect(fs.existsSync(path.join(awaitRoot, "movie.md"))).toBe(false)
    expect(sendDaemonCommandMock).not.toHaveBeenCalled()
  })

  it("emits daemon.await_setup_error when AwaitScheduler constructor throws (Error)", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    awaitSchedulerCtorHook.mockImplementation((options: { agent: string }) => {
      if (options.agent === "alpha") {
        throw new Error("await ctor boom")
      }
    })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.await_setup_error",
      meta: expect.objectContaining({ agent: "alpha", error: "await ctor boom" }),
    }))
  })

  it("emits daemon.await_setup_error from non-Error throws", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["bravo"])
    awaitSchedulerCtorHook.mockImplementation((options: { agent: string }) => {
      if (options.agent === "bravo") {
        throw "raw await failure"
      }
    })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.await_setup_error",
      meta: expect.objectContaining({ agent: "bravo", error: "raw await failure" }),
    }))
  })

  it("emits daemon.await_setup_error when AwaitScheduler.start() throws", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    awaitSchedulerStartMock.mockImplementation(() => { throw new Error("await start boom") })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.await_setup_error",
      meta: expect.objectContaining({ agent: "alpha", error: "await start boom" }),
    }))
  })

  it("emits daemon.await_setup_error when start() throws a non-Error (string)", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["alpha"])
    awaitSchedulerStartMock.mockImplementation(() => { throw "start raw string" })

    const { emitNervesEvent, startupComplete } = setupDaemonMocks()
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await import("../../../heart/daemon/daemon-entry")
    await startupComplete

    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.await_setup_error",
      meta: expect.objectContaining({ agent: "alpha", error: "start raw string" }),
    }))
  })
})
