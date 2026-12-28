import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { buildAlertId } from "../../../heart/daemon/pulse"

const { listEnabledBundleAgentsMock, readPrivateRuntimeConfigMock } = vi.hoisted(() => ({
  listEnabledBundleAgentsMock: vi.fn(() => [] as string[]),
  readPrivateRuntimeConfigMock: vi.fn(() => ({ autoStart: false, source: "default" })),
}))

/** What the sample product does when the daemon starts, and when its habit runs. */
const productMocks = vi.hoisted(() => ({
  startup: vi.fn(),
  preflight: vi.fn(),
  prepare: vi.fn(),
  runHabit: vi.fn(async (input: any): Promise<unknown> => ({ ok: true, message: `health:${input.agent}` })),
  scenario: null as string | null,
}))

const schedulerFireMocks = vi.hoisted(() => ({
  verifyFire: vi.fn((_command: unknown, options: { readFile(path: string): string; readLink(path: string): string; now(): Date }) => {
    options.readFile("/dev/null")
    options.readLink("/dev/stdin")
    options.now()
    return { schedulerRunId: "run-1", occurrenceId: "occurrence-1" }
  }),
  consumeFire: vi.fn(() => ({ schedulerRunId: "run-1", occurrenceId: "occurrence-1" })),
}))

vi.mock("../../../heart/daemon/scheduler-attestation", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../../heart/daemon/scheduler-attestation")>(),
  verifySchedulerFireCommand: schedulerFireMocks.verifyFire,
  consumeSchedulerFire: schedulerFireMocks.consumeFire,
}))

vi.mock("../../../senses/telegram-identity-key", () => ({ readOrCreateTelegramIdentityKey: () => "k".repeat(43) }))

const supercronicMocks = vi.hoisted(() => ({
  policy: null as null | { scheduler: "supercronic"; updates: "disabled" },
  options: vi.fn(),
  start: vi.fn(),
  stop: vi.fn(async () => undefined),
}))

const imageProduct = vi.hoisted(() => ({ product: undefined as unknown }))

// The image names the sample product, so the entry's first load registers its agents' names. importDaemonEntry has the
// product ready before that: the product's own tools import this registry, so a mock factory that waited on the product here
// would never resolve.
vi.mock("../../../heart/product/active", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../../heart/product/active")>()
  return { ...actual, loadImageProduct: () => actual.loadProduct("/opt/sample/dist/product.js", () => ({ product: imageProduct.product })) }
})

/** Starts the daemon as the product's image does, with its product in the module graph the test is using now. */
async function importDaemonEntry(): Promise<typeof import("../../../heart/daemon/daemon-entry")> {
  imageProduct.product = {
    ...(await import("../../test-helpers/sample-product")).sampleProduct,
    startup: (input: unknown) => {
      productMocks.startup(input)
      return { preflight: productMocks.preflight, prepareManagedBundle: productMocks.prepare }
    },
    habits: { "house-health": { run: productMocks.runHabit, requiresSchedulerAttestation: true, attestationScenario: () => productMocks.scenario } },
  }
  return import("../../../heart/daemon/daemon-entry")
}

vi.mock("../../../heart/daemon/container-runtime", () => ({
  readContainerRuntimePolicy: () => supercronicMocks.policy,
}))

vi.mock("../../../heart/daemon/supercronic-supervisor", () => ({
  SupercronicSupervisor: class MockSupercronicSupervisor {
    constructor(options: unknown) {
      supercronicMocks.options(options)
    }
    start = supercronicMocks.start
    stop = supercronicMocks.stop
    namespace = vi.fn(() => ({}))
    verificationOutput = vi.fn(() => "supercronic verification")
    verifyNamespace = vi.fn(() => ({ ok: true, output: "ok" }))
    authenticatedSnapshot = vi.fn(() => ({ childPid: 42, schemaVersion: "supercronic-supervisor-snapshot-v1" }))
  },
}))

vi.mock("../../../heart/daemon/agent-discovery", () => ({
  listHomeBundleAgents: listEnabledBundleAgentsMock,
  listAllBundleAgents: () => [],
  listBundleSyncRows: () => [{ agent: "slugger", enabled: true, remote: "origin" }],
  readPrivateRuntimeConfig: readPrivateRuntimeConfigMock,
}))

const { refreshProviderCredentialPoolMock } = vi.hoisted(() => ({
  refreshProviderCredentialPoolMock: vi.fn(async () => ({
    ok: true,
    poolPath: "vault:slugger:providers/*",
    pool: { schemaVersion: 1, updatedAt: "2026-04-13T00:00:00.000Z", providers: {} },
  })),
}))

const { checkAgentConfigMock, checkAgentConfigWithProviderHealthMock } = vi.hoisted(() => ({
  checkAgentConfigMock: vi.fn(() => ({ ok: true })),
  checkAgentConfigWithProviderHealthMock: vi.fn(async () => ({ ok: true })),
}))

vi.mock("../../../heart/daemon/agent-config-check", async () => {
  const actual = await vi.importActual<typeof import("../../../heart/daemon/agent-config-check")>("../../../heart/daemon/agent-config-check")
  return { ...actual, checkAgentConfig: checkAgentConfigMock, checkAgentConfigWithProviderHealth: checkAgentConfigWithProviderHealthMock }
})

vi.mock("../../../heart/provider-credentials", async () => {
  const actual = await vi.importActual<typeof import("../../../heart/provider-credentials")>("../../../heart/provider-credentials")
  return {
    ...actual,
    refreshProviderCredentialPool: refreshProviderCredentialPoolMock,
  }
})

const { habitSchedulerOptionsMock, habitSchedulerStartMock, habitSchedulerStopMock, habitSchedulerWatchMock, habitSchedulerStopWatchMock, habitSchedulerStartPeriodicReconciliationMock, habitSchedulerListJobsMock, habitSchedulerGetDegradedHabitsMock, habitSchedulerTriggerJobMock } = vi.hoisted(() => ({
  habitSchedulerOptionsMock: vi.fn(),
  habitSchedulerStartMock: vi.fn(),
  habitSchedulerStopMock: vi.fn(),
  habitSchedulerWatchMock: vi.fn(),
  habitSchedulerStopWatchMock: vi.fn(),
  habitSchedulerStartPeriodicReconciliationMock: vi.fn(),
  habitSchedulerListJobsMock: vi.fn(),
  habitSchedulerGetDegradedHabitsMock: vi.fn(() => [] as Array<{ name: string; reason: string }>),
  habitSchedulerTriggerJobMock: vi.fn(),
}))

const { awaitSchedulerOptionsMock, awaitSchedulerStartMock, awaitSchedulerStopMock, awaitSchedulerWatchMock, awaitSchedulerStopWatchMock, awaitSchedulerStartPeriodicReconciliationMock, awaitSchedulerGetDegradedAwaitsMock } = vi.hoisted(() => ({
  awaitSchedulerOptionsMock: vi.fn(),
  awaitSchedulerStartMock: vi.fn(),
  awaitSchedulerStopMock: vi.fn(),
  awaitSchedulerWatchMock: vi.fn(),
  awaitSchedulerStopWatchMock: vi.fn(),
  awaitSchedulerStartPeriodicReconciliationMock: vi.fn(),
  awaitSchedulerGetDegradedAwaitsMock: vi.fn(() => [] as Array<{ name: string; reason: string }>),
}))

const { migrateHabitsFromTaskSystemMock } = vi.hoisted(() => ({
  migrateHabitsFromTaskSystemMock: vi.fn(),
}))

vi.mock("../../../heart/habits/habit-scheduler", () => ({
  HabitScheduler: class MockHabitScheduler {
    constructor(public options: unknown) {
      habitSchedulerOptionsMock(options)
    }
    start = habitSchedulerStartMock
    stop = habitSchedulerStopMock
    watchForChanges = habitSchedulerWatchMock
    stopWatching = habitSchedulerStopWatchMock
    startPeriodicReconciliation = habitSchedulerStartPeriodicReconciliationMock
    listJobs = habitSchedulerListJobsMock
    getDegradedHabits = habitSchedulerGetDegradedHabitsMock
    triggerJob = habitSchedulerTriggerJobMock
  },
}))

vi.mock("../../../heart/awaiting/await-scheduler", () => ({
  AwaitScheduler: class MockAwaitScheduler {
    constructor(public options: unknown) {
      awaitSchedulerOptionsMock(options)
    }
    start = awaitSchedulerStartMock
    stop = awaitSchedulerStopMock
    watchForChanges = awaitSchedulerWatchMock
    stopWatching = awaitSchedulerStopWatchMock
    startPeriodicReconciliation = awaitSchedulerStartPeriodicReconciliationMock
    getDegradedAwaits = awaitSchedulerGetDegradedAwaitsMock
  },
}))

vi.mock("../../../heart/habits/habit-migration", () => ({
  migrateHabitsFromTaskSystem: migrateHabitsFromTaskSystemMock,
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

const { createMcpStatusCanaryProbeMock, sensesSeenByProbe } = vi.hoisted(() => ({
  createMcpStatusCanaryProbeMock: vi.fn(),
  sensesSeenByProbe: new Map<string, () => string>(),
}))

vi.mock("../../../heart/daemon/mcp-canary", () => ({
  createMcpStatusCanaryProbe: (options: { agent: string; ignoreOverviewHealth?: boolean }, senses: () => string) => {
    createMcpStatusCanaryProbeMock(options)
    sensesSeenByProbe.set(options.agent, senses)
    return {
      name: `mcp-canary:${options.agent}`,
      check: async () => ({ ok: true }),
    }
  },
}))

vi.mock("../../../heart/config", () => ({
  getBlueBubblesChannelConfig: vi.fn(() => ({
    port: 18790,
    webhookPath: "/bluebubbles-webhook",
    requestTimeoutMs: 30000,
  })),
}))

const realPlatform = Object.getOwnPropertyDescriptor(process, "platform")!

describe("daemon entrypoint", () => {
  let testHomeRoot: string
  let originalHome: string | undefined

  function writeAgentConfig(
    agentName: string,
    options: {
      humanProvider?: string
      humanModel?: string
      agentProvider?: string
      agentModel?: string
    } = {},
  ): void {
    const agentRoot = path.join(testHomeRoot, "AgentBundles", `${agentName}.ouro`)
    fs.mkdirSync(agentRoot, { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), `${JSON.stringify({
      version: 2,
      enabled: true,
      humanFacing: {
        provider: options.humanProvider ?? "minimax",
        model: options.humanModel ?? "MiniMax-M2.5",
      },
      agentFacing: {
        provider: options.agentProvider ?? "minimax",
        model: options.agentModel ?? "MiniMax-M2.5",
      },
      phrases: { thinking: ["thinking"], tool: ["tool"], followup: ["followup"] },
    }, null, 2)}\n`, "utf-8")
  }

  beforeEach(() => {
    originalHome = process.env.HOME
    testHomeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-entry-test-home-"))
    process.env.HOME = testHomeRoot
    refreshProviderCredentialPoolMock.mockReset()
    refreshProviderCredentialPoolMock.mockResolvedValue({
      ok: true,
      poolPath: "vault:slugger:providers/*",
      pool: {
        schemaVersion: 1,
        updatedAt: "2026-04-13T00:00:00.000Z",
        providers: {
          minimax: {
            provider: "minimax",
            revision: "vault_preload",
            updatedAt: "2026-04-13T00:00:00.000Z",
            credentials: { apiKey: "test-key" },
            config: {},
            provenance: { source: "manual", updatedAt: "2026-04-13T00:00:00.000Z" },
          },
        },
      },
    })
    checkAgentConfigWithProviderHealthMock.mockReset()
    checkAgentConfigWithProviderHealthMock.mockResolvedValue({ ok: true })
    checkAgentConfigMock.mockReset()
    checkAgentConfigMock.mockReturnValue({ ok: true })
    habitSchedulerListJobsMock.mockReturnValue([])
    habitSchedulerGetDegradedHabitsMock.mockReturnValue([])
    awaitSchedulerGetDegradedAwaitsMock.mockReturnValue([])
    habitSchedulerTriggerJobMock.mockResolvedValue({ ok: false, message: "unhandled habit trigger" })
    supercronicMocks.policy = null
    productMocks.scenario = null
    productMocks.startup.mockReset()
    productMocks.preflight.mockReset()
    productMocks.prepare.mockReset()
    productMocks.runHabit.mockClear()
    schedulerFireMocks.verifyFire.mockClear()
    schedulerFireMocks.consumeFire.mockClear()
  })

  afterEach(() => {
    Object.defineProperty(process, "platform", realPlatform)
    listEnabledBundleAgentsMock.mockReset()
    listEnabledBundleAgentsMock.mockReturnValue([])
    readPrivateRuntimeConfigMock.mockReset()
    readPrivateRuntimeConfigMock.mockReturnValue({ autoStart: false, source: "default" })
    refreshProviderCredentialPoolMock.mockClear()
    checkAgentConfigWithProviderHealthMock.mockClear()
    habitSchedulerStartMock.mockReset()
    habitSchedulerStopMock.mockReset()
    habitSchedulerOptionsMock.mockReset()
    habitSchedulerWatchMock.mockReset()
    habitSchedulerStopWatchMock.mockReset()
    habitSchedulerStartPeriodicReconciliationMock.mockReset()
    habitSchedulerListJobsMock.mockReset()
    habitSchedulerGetDegradedHabitsMock.mockReset()
    habitSchedulerGetDegradedHabitsMock.mockReturnValue([])
    habitSchedulerTriggerJobMock.mockReset()
    awaitSchedulerOptionsMock.mockReset()
    awaitSchedulerStartMock.mockReset()
    awaitSchedulerStopMock.mockReset()
    awaitSchedulerWatchMock.mockReset()
    awaitSchedulerStopWatchMock.mockReset()
    awaitSchedulerStartPeriodicReconciliationMock.mockReset()
    awaitSchedulerGetDegradedAwaitsMock.mockReset()
    awaitSchedulerGetDegradedAwaitsMock.mockReturnValue([])
    migrateHabitsFromTaskSystemMock.mockReset()
    writeDaemonTombstoneMock.mockReset()
    createMcpStatusCanaryProbeMock.mockReset()
    supercronicMocks.options.mockReset()
    supercronicMocks.start.mockReset()
    supercronicMocks.stop.mockReset()
    vi.doUnmock("os")
    vi.restoreAllMocks()
    vi.unstubAllGlobals()
    fs.rmSync(testHomeRoot, { recursive: true, force: true })
    if (originalHome === undefined) {
      delete process.env.HOME
    } else {
      process.env.HOME = originalHome
    }
  })

  async function importDaemonEntryWithPrivateRuntimeConfig(privateRuntimeConfig: { autoStart: boolean; source: string }) {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    readPrivateRuntimeConfigMock.mockReturnValue(privateRuntimeConfig)
    writeAgentConfig("slugger")

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const daemonCtor = vi.fn()
    const processManagerCtor = vi.fn()
    const handleCommand = vi.fn(async () => ({ ok: true, data: { event: { shouldWake: true } } }))
    const checkAgentConfig = checkAgentConfigMock
    const checkAgentConfigWithProviderHealth = checkAgentConfigWithProviderHealthMock

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        constructor(_opts: unknown) {
          daemonCtor(_opts)
        }
        start = start
        stop = stop
        handleCommand = handleCommand
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
        constructor(_opts: unknown) {
          processManagerCtor(_opts)
        }
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel: vi.fn(async () => ({
        verdict: "ready",
        signals: [],
        summary: "deterministic recovery is ready",
      })),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    const runtimeCredentials = await import("../../../heart/runtime-credentials")
    const providerCredentials = await import("../../../heart/provider-credentials")
    const { loadOrCreateMachineIdentity } = await import("../../../heart/machine-identity")
    const machineId = loadOrCreateMachineIdentity().machineId
    runtimeCredentials.resetRuntimeCredentialConfigCache()
    providerCredentials.resetProviderCredentialCache()
    runtimeCredentials.cacheRuntimeCredentialConfig("slugger", { mailroom: { mailboxAddress: "slugger@ouro.bot" } }, new Date("2026-07-07T00:00:00.000Z"))
    runtimeCredentials.cacheMachineRuntimeCredentialConfig("slugger", { bluebubbles: { port: 18790 } }, new Date("2026-07-07T00:00:00.000Z"), machineId)
    providerCredentials.cacheProviderCredentialRecords("slugger", [
      providerCredentials.createProviderCredentialRecord({
        provider: "minimax",
        credentials: { apiKey: "test-key" },
        config: {},
        provenance: { source: "manual" },
        now: new Date("2026-07-07T00:00:00.000Z"),
      }),
    ], new Date("2026-07-07T00:00:00.000Z"))

    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await importDaemonEntry()
    await vi.waitFor(() => expect(start).toHaveBeenCalledTimes(1))

    expect(daemonCtor).toHaveBeenCalledTimes(1)
    // No product runs slugger, so nothing prepares a packaged bundle.
    expect(productMocks.startup).not.toHaveBeenCalled()
    expect(productMocks.prepare).not.toHaveBeenCalled()
    expect(processManagerCtor).toHaveBeenCalledTimes(1)

    return {
      emitNervesEvent,
      checkAgentConfig,
      checkAgentConfigWithProviderHealth,
      handleCommand,
      daemonOptions: daemonCtor.mock.calls[0]?.[0] as {
        schedulerFireVerifier: (command: unknown) => unknown
        schedulerFireConsumer: (origin: unknown, fire: { agent: string; habitName: string }) => unknown
        nativeHabitRunner: (input: { agent: string; habitName: string; trigger?: string; occurrenceId?: string; runnerId?: string; schedulerOrigin?: unknown }) => Promise<unknown>
      },
      processManagerOptions: processManagerCtor.mock.calls[0]?.[0] as {
        agents: Array<{
          name: string
          entry: string
          channel: string
          autoStart: boolean
          getRuntimeCredentialBootstrap: () => unknown
        }>
        configCheck: (agent: string) => Promise<{ ok: boolean }>
      },
    }
  }

  it("stops invalid package activation before runtime constructors or health heartbeat", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["caretaker"])
    const capturedEvents: Array<{ event: string }> = []
    const nerves = await import("../../../nerves/runtime")
    const { createLogger } = await import("../../../nerves")
    const configureDaemonRuntimeLogger = vi.fn(() => nerves.setRuntimeLogger(createLogger({ sinks: [(entry) => capturedEvents.push(entry)] })))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))
    const { DaemonPreparationFailure } = await import("../../../heart/daemon/daemon-bootstrap-startup")
    productMocks.preflight.mockImplementation(() => { throw new DaemonPreparationFailure("Example needs attention\n  human-required: install it again") })
    const daemonCtor = vi.fn()
    const processManagerCtor = vi.fn()
    const senseManagerCtor = vi.fn()
    const startHeartbeat = vi.fn(() => vi.fn())
    const exit = vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({ OuroDaemon: class { constructor() { daemonCtor() } } }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({ DaemonProcessManager: class { constructor() { processManagerCtor() } } }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({ DaemonSenseManager: class { constructor() { senseManagerCtor() } } }))
    vi.doMock("../../../heart/daemon/daemon-health", async () => {
      const actual = await vi.importActual<typeof import("../../../heart/daemon/daemon-health")>("../../../heart/daemon/daemon-health")
      return { ...actual, startDaemonHealthHeartbeat: startHeartbeat }
    })
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--package-managed-agent", "caretaker"])

    await expect(importDaemonEntry()).rejects.toThrow("human-required: install it again")
    expect(exit).toHaveBeenCalledOnce()
    expect(exit).toHaveBeenCalledWith(1)
    expect(configureDaemonRuntimeLogger).toHaveBeenCalledWith("daemon")
    expect(configureDaemonRuntimeLogger.mock.invocationCallOrder[0]).toBeLessThan(productMocks.startup.mock.invocationCallOrder[0]!)
    expect(capturedEvents).toContainEqual(expect.objectContaining({ level: "error", component: "daemon", event: "daemon.entry_error" }))
    expect(daemonCtor).not.toHaveBeenCalled()
    expect(processManagerCtor).not.toHaveBeenCalled()
    expect(senseManagerCtor).not.toHaveBeenCalled()
    expect(startHeartbeat).not.toHaveBeenCalled()
    nerves.setRuntimeLogger(null)
    vi.doUnmock("../../../heart/daemon/daemon-health")
  })

  it("stops before runtime constructors when the product's external events can't be adopted", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["caretaker"])
    const capturedEvents: Array<{ event: string; level?: string }> = []
    const nerves = await import("../../../nerves/runtime")
    const { createLogger } = await import("../../../nerves")
    const configureDaemonRuntimeLogger = vi.fn(() => nerves.setRuntimeLogger(createLogger({ sinks: [(entry) => capturedEvents.push(entry)] })))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))
    const router = await vi.importActual<typeof import("../../../heart/external-events/router")>("../../../heart/external-events/router")
    const prepare = vi.fn(() => { throw new router.ExternalEventAdoptionError("External events need attention: merging failed\n  agent-runnable: fix the folder") })
    vi.doMock("../../../heart/external-events/router", () => ({ ...router, prepareProductExternalEvents: prepare }))
    const daemonCtor = vi.fn()
    const exit = vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.doMock("../../../heart/daemon/daemon", () => ({ OuroDaemon: class { constructor() { daemonCtor() } } }))
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    try {
      await expect(importDaemonEntry()).rejects.toThrow("agent-runnable: fix the folder")
      expect(prepare).toHaveBeenCalledWith(expect.any(String), ["caretaker"])
      expect(exit).toHaveBeenCalledWith(1)
      expect(capturedEvents).toContainEqual(expect.objectContaining({ level: "error", component: "daemon", event: "daemon.entry_error" }))
      expect(daemonCtor).not.toHaveBeenCalled()
    } finally {
      nerves.setRuntimeLogger(null)
      vi.doUnmock("../../../heart/external-events/router")
    }
  })

  it("has the product prepare its packaged bundle before the daemon starts", async () => {
    await importDaemonEntryWithHabitDispatch({ socketPath: "/tmp/ouro-product-startup.sock", agent: "caretaker" })

    expect(productMocks.startup).toHaveBeenCalledTimes(1)
    expect(productMocks.startup).toHaveBeenCalledWith(expect.objectContaining({ managedAgents: ["caretaker"], argv: ["node", "daemon-entry.js", "--socket", "/tmp/ouro-product-startup.sock"] }))
    // preflight runs at entry and again after credential bootstrap, with prepare between them
    expect(productMocks.preflight).toHaveBeenCalledTimes(2)
    expect(productMocks.prepare).toHaveBeenCalledTimes(1)
    expect(productMocks.preflight.mock.invocationCallOrder[1]).toBeLessThan(productMocks.prepare.mock.invocationCallOrder[0]!)
  })

  async function importDaemonEntryWithPulseDispatch(options: {
    socketPath: string
    sendDaemonCommand?: ReturnType<typeof vi.fn>
  }) {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger", "ouroboros"])

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const processManagerCtor = vi.fn()
    const sendDaemonCommand = options.sendDaemonCommand ?? vi.fn(async () => ({ ok: true }))
    const expectedAlertId = buildAlertId("ouroboros", "missing github-copilot creds")

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as any)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = start
        stop = stop
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(_opts: unknown) {
          processManagerCtor(_opts)
        }
        listAgentSnapshots = vi.fn(() => [
          {
            name: "slugger",
            channel: "private-runtime",
            autoStart: false,
            status: "running",
            pid: 123,
            restartCount: 0,
            startedAt: "2026-04-08T22:00:00.000Z",
            lastCrashAt: null,
            backoffMs: 1000,
            lastExitCode: null,
            lastSignal: null,
            errorReason: null,
            fixHint: null,
          },
          {
            name: "ouroboros",
            channel: "private-runtime",
            autoStart: false,
            status: "crashed",
            pid: null,
            restartCount: 1,
            startedAt: null,
            lastCrashAt: "2026-04-08T21:59:00.000Z",
            backoffMs: 1000,
            lastExitCode: 1,
            lastSignal: null,
            errorReason: "missing github-copilot creds",
            fixHint: "run `ouro auth ouroboros`",
          },
        ])
      },
    }))
    vi.doMock("../../../heart/daemon/socket-client", () => ({
      sendDaemonCommand,
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel: vi.fn(async () => ({
        verdict: "ready",
        signals: [],
        summary: "deterministic recovery is ready",
      })),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", options.socketPath])

    await importDaemonEntry()
    await Promise.resolve()

    const processManagerOptions = processManagerCtor.mock.calls[0]?.[0] as {
      onSnapshotChange: () => void
    }
    processManagerOptions.onSnapshotChange()

    return { emitNervesEvent, expectedAlertId, sendDaemonCommand }
  }

  async function importDaemonEntryWithHabitDispatch(options: {
    socketPath: string
    sendDaemonCommand?: ReturnType<typeof vi.fn>
    agent?: string
  }) {
    vi.resetModules()
    const agent = options.agent ?? "slugger"
    listEnabledBundleAgentsMock.mockReturnValue([agent])

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const processManagerSendToAgent = vi.fn()
    const sendDaemonCommand = options.sendDaemonCommand ?? vi.fn(async () => ({ ok: true }))

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as any)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = start
        stop = stop
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [{
          name: agent,
          channel: "private-runtime",
          autoStart: false,
          status: "running",
          pid: 123,
          restartCount: 0,
          startedAt: "2026-07-04T00:00:00.000Z",
          lastCrashAt: null,
          backoffMs: 1000,
          lastExitCode: null,
          lastSignal: null,
          errorReason: null,
          fixHint: null,
        }])
        sendToAgent = processManagerSendToAgent
      },
    }))
    vi.doMock("../../../heart/daemon/socket-client", () => ({
      sendDaemonCommand,
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel: vi.fn(async () => ({
        verdict: "ready",
        signals: [],
        summary: "deterministic recovery is ready",
      })),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", options.socketPath])

    await importDaemonEntry()
    await vi.waitFor(() => expect(habitSchedulerOptionsMock).toHaveBeenCalled())

    const schedulerOptions = habitSchedulerOptionsMock.mock.calls[0]?.[0] as {
      onHabitFire: (habitName: string, trigger: string, context?: { occurrenceId: string }) => void
    }
    return { emitNervesEvent, processManagerSendToAgent, schedulerOptions, sendDaemonCommand }
  }

  it("boots daemon with default socket and wires signal handlers", async () => {
    vi.resetModules()
    // launchd label ownership only exists on macOS; other hosts fire habits from in-process timers.
    Object.defineProperty(process, "platform", { ...realPlatform, value: "darwin" })
    listEnabledBundleAgentsMock.mockReturnValue(["slugger", "ouroboros"])

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const daemonCtor = vi.fn()
    const processManagerCtor = vi.fn()
    const senseManagerCtor = vi.fn()
    const exitSpy = vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    const onHandlers: Record<string, () => void> = {}
    const onSpy = vi.spyOn(process, "on").mockImplementation(((event: string, cb: () => void) => {
      onHandlers[event] = cb
      return process
    }) as any)

    class MockOuroDaemon {
      constructor(_opts: unknown) {
        daemonCtor(_opts)
      }
      start = start
      stop = stop
    }

    class MockProcessManager {
      listAgentSnapshots = vi.fn(() => [{ name: "slugger", status: "crashed" }])
      constructor(_opts: unknown) {
        processManagerCtor(_opts)
      }
    }

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: MockOuroDaemon,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: MockProcessManager,
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        constructor(_opts: unknown) {
          senseManagerCtor(_opts)
        }
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [
          {
            name: "bluebubbles:slugger",
            check: async () => ({ ok: true }),
          },
        ])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel: vi.fn(async () => ({
        verdict: "ready",
        signals: [],
        summary: "deterministic recovery is ready",
      })),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await importDaemonEntry()
    await vi.waitFor(() => expect(start).toHaveBeenCalledTimes(1))
    expect(configureDaemonRuntimeLogger).toHaveBeenCalledWith("daemon")
    expect(processManagerCtor).toHaveBeenCalledTimes(1)
    expect(senseManagerCtor).toHaveBeenCalledTimes(1)
    expect(daemonCtor).toHaveBeenCalledTimes(1)

    const processManagerOptions = processManagerCtor.mock.calls[0]?.[0] as {
      agents: Array<{ entry: string }>
    }
    expect(processManagerOptions.agents.length).toBeGreaterThan(0)
    expect(processManagerOptions.agents.every((agent) => agent.entry === "heart/agent-entry.js")).toBe(true)

    const daemonOptions = daemonCtor.mock.calls[0]?.[0] as {
      senseManager: {
        listSenseRows: () => unknown[]
      }
      scheduler: {
        listJobs: () => unknown[]
        triggerJob: (jobId: string) => Promise<{ ok: boolean; message: string }>
        triggerHabitJob: (jobId: string) => Promise<{ ok: boolean; message: string }>
      }
      healthMonitor: { runChecks: () => Promise<unknown[]> }
      router: {
        send: (message: { from: string; to: string; content: string; priority?: string }) => Promise<{ id: string; queuedAt: string }>
        pollInbox: (agent: string) => unknown[]
      }
      nativeHabitRunner: (input: { agent: string; habitName: string }) => Promise<unknown>
      nativeHabitMatch: (agent: string, habitName: string) => boolean
      schedulerFireVerifier: (command: unknown) => unknown
    }
    expect(daemonOptions.nativeHabitMatch("caretaker", "house-health")).toBe(true)
    expect(daemonOptions.nativeHabitMatch("slugger", "house-health")).toBe(false)
    expect(daemonOptions.nativeHabitMatch("caretaker", "other")).toBe(false)
    await expect(daemonOptions.nativeHabitRunner({ agent: "slugger", habitName: "house-health" })).resolves.toBeNull()
    await expect(daemonOptions.nativeHabitRunner({ agent: "caretaker", habitName: "other" })).resolves.toBeNull()
    await expect(daemonOptions.nativeHabitRunner({ agent: "caretaker", habitName: "house-health" })).resolves.toEqual({ ok: true, message: "health:caretaker" })
    // With no Supercronic to attest, the habit's run is told there is no scheduler snapshot.
    expect(productMocks.runHabit.mock.calls.at(-1)![0].schedulerSnapshot()).toBeNull()
    expect(() => daemonOptions.schedulerFireVerifier({ kind: "scheduler.fire" })).toThrow("Supercronic scheduler is unavailable")
    expect(daemonOptions.senseManager.listSenseRows()).toEqual([])
    expect(daemonOptions.scheduler.listJobs()).toEqual([])
    await expect(daemonOptions.scheduler.triggerJob("nightly")).resolves.toEqual({
      ok: false,
      message: "unknown scheduled job: nightly",
    })
    const healthResults = await daemonOptions.healthMonitor.runChecks()
    expect(healthResults).toEqual([
      { name: "agent-processes", status: "critical", message: "non-running agents: slugger" },
      { name: "cron-health", status: "ok", message: "cron jobs are healthy" },
      expect.objectContaining({ name: "disk-space", message: expect.stringMatching(/^disk usage (healthy|high|critical) \(\d+%\)$|^disk usage could not be read$/) }),
      { name: "bundle-sync", status: "ok", message: "bundle sync healthy" },
      { name: "sense-probe:bluebubbles:slugger", status: "ok", message: "bluebubbles:slugger healthy" },
      { name: "sense-probe:mcp-canary:slugger", status: "ok", message: "mcp-canary:slugger healthy" },
      { name: "sense-probe:mcp-canary:ouroboros", status: "ok", message: "mcp-canary:ouroboros healthy" },
      { name: "context-loss-sentinel:slugger", status: "ok", message: "Sentinel ready: deterministic recovery is ready" },
      { name: "context-loss-sentinel:ouroboros", status: "ok", message: "Sentinel ready: deterministic recovery is ready" },
      { name: "agent-home", status: "ok", message: "every running agent is homed here" },
    ])
    expect(createMcpStatusCanaryProbeMock).toHaveBeenCalledWith(
      expect.objectContaining({ agent: "slugger", ignoreOverviewHealth: true }),
    )
    expect(createMcpStatusCanaryProbeMock).toHaveBeenCalledWith(
      expect.objectContaining({ agent: "ouroboros", ignoreOverviewHealth: true }),
    )
    await daemonOptions.healthMonitor.runChecks()
    // One check per agent for the daemon's life, so what it remembers lasts from round to round.
    expect(createMcpStatusCanaryProbeMock).toHaveBeenCalledTimes(2)
    // Each is told how its own agent's senses are, so a change in them makes it ask again.
    vi.mocked(daemonOptions.senseManager.listSenseRows).mockReturnValue([
      { agent: "slugger", sense: "bluebubbles", enabled: true, status: "running" },
      { agent: "slugger", sense: "teams", enabled: false, status: "running" },
      { agent: "ouroboros", sense: "mail", enabled: true, status: "error" },
    ])
    expect(sensesSeenByProbe.get("slugger")!()).toBe("bluebubbles:running,teams:disabled")
    expect(sensesSeenByProbe.get("ouroboros")!()).toBe("mail:error")
    await expect(daemonOptions.router.send({
      from: "slugger",
      to: "ouroboros",
      content: "hi",
    })).resolves.toEqual(
      expect.objectContaining({ id: expect.stringContaining("msg-") }),
    )
    expect(daemonOptions.router.pollInbox("ouroboros")).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ from: "slugger", to: "ouroboros", content: "hi" }),
      ]),
    )
    expect(fs.existsSync(path.join(testHomeRoot, ".ouro-cli", "daemon", "messages"))).toBe(true)
    expect(fs.existsSync(path.join(testHomeRoot, "AgentBundles", "default.ouro"))).toBe(false)

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "daemon.entry_start",
        meta: expect.objectContaining({
          socketPath: "/tmp/ouroboros-daemon.sock",
          entryPath: expect.stringContaining("daemon-entry.js"),
          mode: expect.stringMatching(/^(dev|production)$/),
        }),
      }),
    )
    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({ event: "daemon.health_alert" }),
    )
    expect(onSpy).toHaveBeenCalledWith("SIGINT", expect.any(Function))
    expect(onSpy).toHaveBeenCalledWith("SIGTERM", expect.any(Function))

    // HabitScheduler should be started (not HeartbeatTimer)
    await vi.waitFor(() => expect(habitSchedulerStartMock).toHaveBeenCalled())
    // Migration should be called before scheduler start
    expect(migrateHabitsFromTaskSystemMock).toHaveBeenCalled()
    expect(habitSchedulerOptionsMock).toHaveBeenCalledWith(
      expect.objectContaining({ execForVerify: expect.any(Function) }),
    )
    const habitSchedulerOptions = habitSchedulerOptionsMock.mock.calls[0][0] as {
      osCronManager: { ownsLabel: (label: string) => boolean }
      execForVerify: (command: string) => string
    }
    expect(habitSchedulerOptions.execForVerify("echo launchd-verified").trim()).toBe("launchd-verified")
    expect(habitSchedulerOptions.osCronManager.ownsLabel("bot.ouro.slugger.heartbeat")).toBe(true)
    expect(habitSchedulerOptions.osCronManager.ownsLabel("bot.ouro.slugger.await.vendor-reply")).toBe(false)
    expect(habitSchedulerOptions.osCronManager.ownsLabel("bot.ouro.other.heartbeat")).toBe(false)
    await vi.waitFor(() => expect(awaitSchedulerOptionsMock).toHaveBeenCalled())
    const awaitSchedulerOptions = awaitSchedulerOptionsMock.mock.calls[0][0] as {
      osCronManager: { ownsLabel: (label: string) => boolean }
    }
    expect(awaitSchedulerOptions.osCronManager.ownsLabel("bot.ouro.slugger.await.vendor-reply")).toBe(true)
    expect(awaitSchedulerOptions.osCronManager.ownsLabel("bot.ouro.slugger.heartbeat")).toBe(false)
    habitSchedulerGetDegradedHabitsMock.mockReturnValueOnce([
      { name: "heartbeat", reason: "cron registration failed — using timer fallback" },
    ])
    awaitSchedulerGetDegradedAwaitsMock.mockReturnValueOnce([
      { name: "vendor-reply", reason: "cron registration failed — using timer fallback" },
    ])
    expect(daemonOptions.scheduler.listDegradedJobs()).toEqual([
      { id: "habit:heartbeat", reason: "cron registration failed — using timer fallback" },
      { id: "await:vendor-reply", reason: "cron registration failed — using timer fallback" },
    ])
    habitSchedulerTriggerJobMock.mockResolvedValueOnce({
      ok: true,
      message: "triggered habit slugger:heartbeat:cadence",
    })
    await expect(daemonOptions.scheduler.triggerHabitJob("slugger:heartbeat:cadence")).resolves.toEqual({
      ok: true,
      message: "triggered habit slugger:heartbeat:cadence",
    })
    expect(habitSchedulerTriggerJobMock).toHaveBeenCalledWith("slugger:heartbeat:cadence", "cron")
    habitSchedulerTriggerJobMock.mockResolvedValueOnce({ ok: false, message: "no such habit" })
    await expect(daemonOptions.scheduler.triggerHabitJob("slugger:other:cadence")).resolves.toEqual({
      ok: false,
      message: "unknown habit job: slugger:other:cadence",
    })

    const originalSetTimeout = globalThis.setTimeout
    const forcedExitTimers: Array<ReturnType<typeof setTimeout>> = []
    vi.spyOn(globalThis, "setTimeout").mockImplementation(((handler: any, timeout?: any, ...args: any[]) => {
      const timer = originalSetTimeout(handler, timeout, ...args)
      if (timeout === 12_000) forcedExitTimers.push(timer)
      return timer
    }) as typeof setTimeout)
    const clearTimeoutSpy = vi.spyOn(globalThis, "clearTimeout")
    onHandlers.SIGINT?.()
    await vi.waitFor(() => expect(stop).toHaveBeenCalled())
    // HabitScheduler should be stopped on SIGINT
    expect(habitSchedulerStopMock).toHaveBeenCalled()
    expect(forcedExitTimers).toHaveLength(1)
    await vi.waitFor(() => {
      expect(exitSpy).toHaveBeenCalledWith(0)
      expect(clearTimeoutSpy).toHaveBeenCalledWith(forcedExitTimers[0])
    })
    // Tombstone is now written on SIGINT (regression: previous behavior was
    // to set _gracefulShutdown=true and skip the tombstone, leaving signal-driven
    // shutdowns invisible in the death log)
    expect(writeDaemonTombstoneMock).toHaveBeenCalledWith("sigint", expect.any(Error))

    writeDaemonTombstoneMock.mockClear()
    clearTimeoutSpy.mockClear()
    forcedExitTimers.splice(0)
    onHandlers.SIGTERM?.()
    expect(forcedExitTimers).toHaveLength(1)
    await vi.waitFor(() => {
      expect(exitSpy).toHaveBeenCalledWith(0)
      expect(clearTimeoutSpy).toHaveBeenCalledWith(forcedExitTimers[0])
    })
    // Same fix for SIGTERM — was the more common silent-death cause because
    // killOrphanProcesses, launchd policies, and the OOM killer all use SIGTERM
    expect(writeDaemonTombstoneMock).toHaveBeenCalledWith("sigterm", expect.any(Error))

    argvSpy.mockRestore()
  }, 10_000)

  it("wires private-runtime workers as passive by default and uses offline config validation", async () => {
    supercronicMocks.policy = { scheduler: "supercronic", updates: "disabled" }
    const { emitNervesEvent, checkAgentConfig, checkAgentConfigWithProviderHealth, handleCommand, daemonOptions, processManagerOptions } =
      await importDaemonEntryWithPrivateRuntimeConfig({ autoStart: false, source: "default" })

    expect(processManagerOptions.agents).toEqual([expect.objectContaining({
      name: "slugger",
      entry: "heart/agent-entry.js",
      channel: "private-runtime",
      autoStart: false,
      getRuntimeCredentialBootstrap: expect.any(Function),
    })])

    await expect(processManagerOptions.configCheck("slugger")).resolves.toEqual({ ok: true })
    expect(checkAgentConfig).toHaveBeenCalledWith("slugger", expect.any(String))
    expect(checkAgentConfigWithProviderHealth).toHaveBeenCalledWith("slugger", expect.any(String), { pingProvider: expect.any(Function), tryBackups: true })
    const supervisorOptions = supercronicMocks.options.mock.calls[0]?.[0] as { onFatal: (error: Error) => void }
    // This daemon runs no product agent, so the container's one crontab carries the name of the agent it does run.
    expect(supervisorOptions).toMatchObject({ crontabPath: expect.stringMatching(/scheduler\/slugger\.crontab$/u) })
    supervisorOptions.onFatal(new Error("restart budget exhausted in test"))
    expect(emitNervesEvent).toHaveBeenCalledWith({
      level: "error",
      component: "daemon",
      event: "daemon.supercronic_state",
      message: "Supercronic restart budget exhausted",
      meta: { error: "restart budget exhausted in test" },
    })
    expect(process.exit).toHaveBeenCalledWith(1)

    const schedulerCommand = { kind: "habit.scheduler-fire", agent: "caretaker", habitName: "house-health" }
    expect(daemonOptions.schedulerFireVerifier(schedulerCommand)).toEqual({ schedulerRunId: "run-1", occurrenceId: "occurrence-1" })
    expect(schedulerFireMocks.verifyFire).toHaveBeenCalledWith(schedulerCommand, expect.objectContaining({ childPid: 42, scenarioHandleDigest: null, identityKey: "k".repeat(43), crontabPath: expect.stringMatching(/scheduler\/caretaker\.crontab$/u) }))
    const schedulerOrigin = { schedulerRunId: "run-1", occurrenceId: "occurrence-1" }
    daemonOptions.schedulerFireConsumer(schedulerOrigin, { agent: "caretaker", habitName: "house-health" })
    expect(schedulerFireMocks.consumeFire).toHaveBeenCalledWith(expect.stringMatching(/slugger\.ouro$/u), "house-health", schedulerOrigin)

    productMocks.scenario = "a".repeat(64)
    expect(daemonOptions.schedulerFireVerifier(schedulerCommand)).toEqual({ schedulerRunId: "run-1", occurrenceId: "occurrence-1" })
    // The product's habit binds the fire to the acceptance run in progress; a habit that is not the product's binds none.
    expect(schedulerFireMocks.verifyFire).toHaveBeenLastCalledWith(schedulerCommand, expect.objectContaining({ scenarioHandleDigest: "a".repeat(64) }))
    daemonOptions.schedulerFireVerifier({ ...schedulerCommand, habitName: "other" })
    expect(schedulerFireMocks.verifyFire).toHaveBeenLastCalledWith(expect.anything(), expect.objectContaining({ scenarioHandleDigest: null }))
    productMocks.runHabit.mockImplementationOnce(async (input: any) => {
      expect(input.schedulerSnapshot()).toEqual({ childPid: 42, schemaVersion: "supercronic-supervisor-snapshot-v1" })
      await expect(input.submitExternalEvent({ source: "house-health", eventId: "books" })).resolves.toEqual({ shouldWake: true })
      return { ok: true, message: "acceptance health" }
    })
    const cronRun = { agent: "caretaker", habitName: "house-health", trigger: "cron", occurrenceId: "occurrence-1", runnerId: "runner-1", schedulerOrigin }
    await expect(daemonOptions.nativeHabitRunner(cronRun)).resolves.toEqual({ ok: true, message: "acceptance health" })
    expect(productMocks.runHabit).toHaveBeenLastCalledWith(expect.objectContaining(cronRun))
    expect(handleCommand).toHaveBeenCalledWith(expect.objectContaining({ kind: "external.event.submit", source: "house-health", eventId: "books" }))

    handleCommand.mockResolvedValueOnce({ ok: false, error: "evidence rejected" } as never)
    productMocks.runHabit.mockImplementationOnce(async (input: any) => input.submitExternalEvent({ source: "house-health", eventId: "books" }))
    await expect(daemonOptions.nativeHabitRunner({
      agent: "caretaker", habitName: "house-health",
    })).rejects.toThrow("evidence rejected")
    handleCommand.mockResolvedValueOnce({ ok: false } as never)
    productMocks.runHabit.mockImplementationOnce(async (input: any) => input.submitExternalEvent({ source: "house-health", eventId: "books" }))
    await expect(daemonOptions.nativeHabitRunner({
      agent: "caretaker", habitName: "house-health",
    })).rejects.toThrow("house-health could not submit its external event")

    productMocks.scenario = null
    expect(processManagerOptions.agents[0]?.getRuntimeCredentialBootstrap()).toMatchObject({
      agentName: "slugger",
      runtimeConfig: { mailroom: { mailboxAddress: "slugger@ouro.bot" } },
      machineRuntimeConfig: { bluebubbles: { port: 18790 } },
      machineId: expect.any(String),
      providerCredentialRecords: [expect.objectContaining({
        provider: "minimax",
        revision: expect.any(String),
      })],
    })
    const runtimeCredentials = await import("../../../heart/runtime-credentials")
    const providerCredentials = await import("../../../heart/provider-credentials")
    runtimeCredentials.resetRuntimeCredentialConfigCache()
    providerCredentials.resetProviderCredentialCache()
    expect(processManagerOptions.agents[0]?.getRuntimeCredentialBootstrap()).toBeNull()
    // Items the vault confirmed missing travel too, so the worker doesn't ask again.
    runtimeCredentials.applyRuntimeCredentialBootstrapMessage({ type: "ouro.runtimeCredentialBootstrap", agentName: "slugger", absent: ["machineRuntimeConfig"] })
    expect(processManagerOptions.agents[0]?.getRuntimeCredentialBootstrap()).toMatchObject({ agentName: "slugger", absent: ["machineRuntimeConfig"] })
    runtimeCredentials.resetRuntimeCredentialConfigCache()
  })

  it("completes provider credential warm-up and fresh live readiness before opening the daemon", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    writeAgentConfig("slugger")
    let resolveProviderReadiness!: (value: { ok: true }) => void

    const start = vi.fn(async () => undefined)
    const checkAgentConfigWithProviderHealth = checkAgentConfigWithProviderHealthMock.mockImplementation(() => new Promise<{ ok: true }>((resolve) => {
      resolveProviderReadiness = resolve
    }))
    const refreshContextLossSentinel = vi.fn(async () => ({
      verdict: "ready",
      signals: [],
      summary: "deterministic recovery is ready",
    }))

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as any)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = start
        stop = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel,
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger: vi.fn() }))

    await importDaemonEntry()

    await vi.waitFor(() => expect(checkAgentConfigWithProviderHealth).toHaveBeenCalledWith("slugger", expect.any(String), { pingProvider: expect.any(Function), tryBackups: true }))
    expect(productMocks.prepare).not.toHaveBeenCalled()
    expect(start).not.toHaveBeenCalled()
    expect(refreshContextLossSentinel).not.toHaveBeenCalled()

    resolveProviderReadiness({ ok: true })
    await vi.waitFor(() => expect(start).toHaveBeenCalledTimes(1))
    expect(checkAgentConfigWithProviderHealth.mock.invocationCallOrder[0]).toBeLessThan(start.mock.invocationCallOrder[0]!)
    await vi.waitFor(() => {
      expect(refreshContextLossSentinel).toHaveBeenCalledWith("slugger", expect.any(String), expect.objectContaining({ trigger: "daemon_startup" }))
    })
  })

  it("fails closed before daemon startup when provider configuration is unreadable", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    checkAgentConfigWithProviderHealthMock.mockResolvedValue({ ok: false } as any)
    const emitNervesEvent = vi.fn()

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as any)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = vi.fn(async () => undefined)
        stop = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel: vi.fn(async () => ({
        verdict: "ready",
        signals: [],
        summary: "deterministic recovery is ready",
      })),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger: vi.fn() }))

    await importDaemonEntry()

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.provider_readiness_unavailable",
        meta: { agent: "slugger" },
      }))
    })
    expect(refreshProviderCredentialPoolMock).not.toHaveBeenCalled()
  })

  it("redacts thrown provider preparation failures and never opens the daemon", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    writeAgentConfig("slugger")
    checkAgentConfigWithProviderHealthMock.mockRejectedValue(new Error("raw vault token timeout"))
    const emitNervesEvent = vi.fn()

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as any)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = vi.fn(async () => undefined)
        stop = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel: vi.fn(async () => ({
        verdict: "ready",
        signals: [],
        summary: "deterministic recovery is ready",
      })),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger: vi.fn() }))

    await importDaemonEntry()

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.provider_readiness_unavailable",
        meta: { agent: "slugger" },
      }))
    })
    expect(JSON.stringify(emitNervesEvent.mock.calls)).not.toContain("raw vault token")
  })

  it("fails closed on a structured unavailable provider readiness result", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    writeAgentConfig("slugger")
    checkAgentConfigWithProviderHealthMock.mockResolvedValue({ ok: false } as any)
    const emitNervesEvent = vi.fn()

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as any)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = vi.fn(async () => undefined)
        stop = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel: vi.fn(async () => ({
        verdict: "ready",
        signals: [],
        summary: "deterministic recovery is ready",
      })),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger: vi.fn() }))

    await importDaemonEntry()

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.provider_readiness_unavailable",
        meta: { agent: "slugger" },
      }))
    })
  })

  it("does not replace the provider cache when selected-provider readiness is incomplete", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    writeAgentConfig("slugger", { humanProvider: "minimax", agentProvider: "openai-codex" })
    checkAgentConfigWithProviderHealthMock.mockResolvedValue({ ok: false } as any)
    const emitNervesEvent = vi.fn()

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as any)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = vi.fn(async () => undefined)
        stop = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel: vi.fn(async () => ({
        verdict: "ready",
        signals: [],
        summary: "deterministic recovery is ready",
      })),
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger: vi.fn() }))

    const providerCredentials = await import("../../../heart/provider-credentials")
    providerCredentials.resetProviderCredentialCache()
    const minimax = providerCredentials.createProviderCredentialRecord({
      provider: "minimax",
      credentials: { apiKey: "cached-minimax-key" },
      config: {},
      provenance: { source: "manual" },
      now: new Date("2026-04-13T12:00:00.000Z"),
    })
    const openaiCodex = providerCredentials.createProviderCredentialRecord({
      provider: "openai-codex",
      credentials: { oauthAccessToken: "cached-openai-token" },
      config: {},
      provenance: { source: "manual" },
      now: new Date("2026-04-13T12:01:00.000Z"),
    })
    const cached = providerCredentials.cacheProviderCredentialRecords("slugger", [minimax, openaiCodex])

    await importDaemonEntry()

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        event: "daemon.provider_readiness_unavailable",
        meta: { agent: "slugger" },
      }))
    })
    expect(providerCredentials.readProviderCredentialPool("slugger")).toBe(cached)
  })

  async function importDaemonEntryWithFailingSentinel() {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    writeAgentConfig("slugger")
    const checkingProvider = Promise.withResolvers<void>()
    const providerReady = Promise.withResolvers<{ ok: true }>()
    checkAgentConfigWithProviderHealthMock.mockImplementation(() => {
      checkingProvider.resolve()
      return providerReady.promise
    })
    const refreshContextLossSentinel = vi.fn(async () => {
      throw "sentinel offline"
    })
    const errorLogged = Promise.withResolvers<void>()
    const emitNervesEvent = vi.fn(({ event }: { event: string }) => {
      if (event === "daemon.startup_sentinel_error") errorLogged.resolve()
    })

    vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.spyOn(process.stdout, "on").mockImplementation(((_event: string, _cb: () => void) => process.stdout) as any)
    vi.spyOn(process.stderr, "on").mockImplementation(((_event: string, _cb: () => void) => process.stderr) as any)

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = vi.fn(async () => undefined)
        stop = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/context-loss-sentinel", () => ({ refreshContextLossSentinel }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger: vi.fn() }))

    await importDaemonEntry()
    return {
      checkingProvider: checkingProvider.promise,
      finishWarmup: () => providerReady.resolve({ ok: true }),
      refreshContextLossSentinel,
      emitNervesEvent,
      errorLogged: errorLogged.promise,
    }
  }

  describe("with a failing startup Sentinel", () => {
    let startup: Awaited<ReturnType<typeof importDaemonEntryWithFailingSentinel>>

    // 60 s: tooling drain 2026-12-27, keep cold transforms out of the test's 5 s; measured 20 s to import.
    beforeEach(async () => {
      startup = await importDaemonEntryWithFailingSentinel()
    }, 60_000)

    it("logs startup Sentinel failures after provider credential warm-up settles", async () => {
      await startup.checkingProvider
      expect(startup.refreshContextLossSentinel).not.toHaveBeenCalled()
      startup.finishWarmup()
      await startup.errorLogged
      expect(startup.refreshContextLossSentinel).toHaveBeenCalledWith("slugger", expect.any(String), expect.objectContaining({ trigger: "daemon_startup" }))
      expect(startup.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "error",
        event: "daemon.startup_sentinel_error",
        meta: {
          agent: "slugger",
          error: "Sentinel refresh failed: sentinel offline",
        },
      }))
    })
  })

  it("routes pulse alerts through canonical private wake commands", async () => {
    const { expectedAlertId, sendDaemonCommand } = await importDaemonEntryWithPulseDispatch({
      socketPath: "/tmp/ouro-pulse-private-wake.sock",
    })

    expect(sendDaemonCommand).toHaveBeenCalledWith(
      "/tmp/ouro-pulse-private-wake.sock",
      {
        kind: "private.wake",
        agent: "slugger",
        reason: "pulse alert for ouroboros: missing github-copilot creds",
        triggerSource: "pulse-alert",
        budgetClass: "scheduled",
        idempotencyKey: `pulse:slugger:${expectedAlertId}`,
        originRefs: [
          { kind: "pulse-alert", id: expectedAlertId },
          { kind: "agent", id: "ouroboros" },
        ],
      },
    )
    expect(sendDaemonCommand).not.toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({ kind: "inner.wake" }),
    )
  })

  it("records failed pulse private wake dispatches", async () => {
    const { emitNervesEvent, expectedAlertId, sendDaemonCommand } = await importDaemonEntryWithPulseDispatch({
      socketPath: "/tmp/ouro-pulse-failed-wake.sock",
      sendDaemonCommand: vi.fn(async () => {
        throw new Error("pulse socket write failed")
      }),
    })

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.pulse_private_wake_dispatch_error",
        meta: {
          agent: "slugger",
          triggerSource: "pulse-alert",
          idempotencyKey: `pulse:slugger:${expectedAlertId}`,
          originRefs: [
            { kind: "pulse-alert", id: expectedAlertId },
            { kind: "agent", id: "ouroboros" },
          ],
          socketPath: "/tmp/ouro-pulse-failed-wake.sock",
          error: "pulse socket write failed",
        },
      }))
    })
    expect(sendDaemonCommand).not.toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({ kind: "inner.wake" }),
    )
  })

  it("records raw failed pulse private wake dispatch values", async () => {
    const { emitNervesEvent, expectedAlertId } = await importDaemonEntryWithPulseDispatch({
      socketPath: "/tmp/ouro-pulse-raw-failed-wake.sock",
      sendDaemonCommand: vi.fn(async () => {
        throw "raw pulse socket failure"
      }),
    })

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.pulse_private_wake_dispatch_error",
        meta: {
          agent: "slugger",
          triggerSource: "pulse-alert",
          idempotencyKey: `pulse:slugger:${expectedAlertId}`,
          originRefs: [
            { kind: "pulse-alert", id: expectedAlertId },
            { kind: "agent", id: "ouroboros" },
          ],
          socketPath: "/tmp/ouro-pulse-raw-failed-wake.sock",
          error: "raw pulse socket failure",
        },
      }))
    })
  })

  it("routes habit scheduler fires through canonical private wake commands", async () => {
    const { processManagerSendToAgent, schedulerOptions, sendDaemonCommand } = await importDaemonEntryWithHabitDispatch({
      socketPath: "/tmp/ouro-habit-private-wake.sock",
    })

    schedulerOptions.onHabitFire("heartbeat", "overdue", {
      occurrenceId: "overdue:first-run:30m",
    })

    expect(sendDaemonCommand).toHaveBeenCalledWith(
      "/tmp/ouro-habit-private-wake.sock",
      expect.objectContaining({
        kind: "private.wake",
        agent: "slugger",
        reason: "habit heartbeat fired by overdue",
        triggerSource: "habit-overdue",
        budgetClass: "scheduled",
        originRefs: [
          { kind: "habit", id: "heartbeat" },
          { kind: "habit-trigger", id: "overdue" },
          { kind: "habit-occurrence", id: "overdue:first-run:30m" },
          { kind: "daemon-entry", id: "habit-scheduler" },
        ],
      }),
    )
    expect(sendDaemonCommand).toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({
        idempotencyKey: "habit:slugger:heartbeat:overdue:overdue:first-run:30m",
      }),
    )
    expect(sendDaemonCommand).not.toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({ kind: "inner.wake" }),
    )
    expect(processManagerSendToAgent).not.toHaveBeenCalled()
  })

  it("records failed habit private wake dispatches", async () => {
    const { emitNervesEvent, processManagerSendToAgent, schedulerOptions, sendDaemonCommand } =
      await importDaemonEntryWithHabitDispatch({
        socketPath: "/tmp/ouro-habit-failed-wake.sock",
        sendDaemonCommand: vi.fn(async () => {
          throw new Error("habit socket write failed")
        }),
      })

    schedulerOptions.onHabitFire("heartbeat", "overdue", {
      occurrenceId: "overdue:first-run:30m",
    })

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.habit_private_wake_dispatch_error",
        meta: expect.objectContaining({
          agent: "slugger",
          habitName: "heartbeat",
          trigger: "overdue",
          triggerSource: "habit-overdue",
          socketPath: "/tmp/ouro-habit-failed-wake.sock",
          error: "habit socket write failed",
        }),
      }))
    })
    expect(sendDaemonCommand).toHaveBeenCalledWith(
      "/tmp/ouro-habit-failed-wake.sock",
      expect.objectContaining({ kind: "private.wake" }),
    )
    expect(processManagerSendToAgent).not.toHaveBeenCalled()
  })

  it("records raw failed habit private wake dispatch values", async () => {
    const { emitNervesEvent, schedulerOptions } =
      await importDaemonEntryWithHabitDispatch({
        socketPath: "/tmp/ouro-habit-raw-failed-wake.sock",
        sendDaemonCommand: vi.fn(async () => {
          throw "raw habit socket failure"
        }),
      })

    schedulerOptions.onHabitFire("heartbeat", "overdue", {
      occurrenceId: "overdue:first-run:30m",
    })

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "error",
        component: "daemon",
        event: "daemon.habit_private_wake_dispatch_error",
        meta: expect.objectContaining({
          agent: "slugger",
          habitName: "heartbeat",
          trigger: "overdue",
          triggerSource: "habit-overdue",
          socketPath: "/tmp/ouro-habit-raw-failed-wake.sock",
          error: "raw habit socket failure",
        }),
      }))
    })
  })

  it("routes RSVP scheduler fires through typed habit pokes instead of private-runtime wakes", async () => {
    const { processManagerSendToAgent, schedulerOptions, sendDaemonCommand } = await importDaemonEntryWithHabitDispatch({
      socketPath: "/tmp/ouro-rsvp-habit-poke.sock",
    })

    schedulerOptions.onHabitFire("rsvp-wedding", "overdue", {
      occurrenceId: "overdue:first-run:0 10 * * *",
    })

    expect(sendDaemonCommand).toHaveBeenCalledWith(
      "/tmp/ouro-rsvp-habit-poke.sock",
      {
        kind: "habit.poke",
        agent: "slugger",
        habitName: "rsvp-wedding",
        trigger: "overdue",
        occurrenceId: "overdue:first-run:0 10 * * *",
      },
    )
    expect(sendDaemonCommand).not.toHaveBeenCalledWith(
      expect.any(String),
      expect.objectContaining({
        kind: "private.wake",
        originRefs: expect.arrayContaining([{ kind: "habit", id: "rsvp-wedding" }]),
      }),
    )
    expect(processManagerSendToAgent).not.toHaveBeenCalled()
  })

  it("routes the product's own habit from every scheduler source through the native habit command", async () => {
    const { schedulerOptions, sendDaemonCommand } = await importDaemonEntryWithHabitDispatch({
      socketPath: "/tmp/ouro-house-health-poke.sock",
      agent: "caretaker",
    })

    schedulerOptions.onHabitFire("house-health", "overdue", { occurrenceId: "overdue:first-run:15m" })

    expect(sendDaemonCommand).toHaveBeenCalledWith("/tmp/ouro-house-health-poke.sock", {
      kind: "habit.poke",
      agent: "caretaker",
      habitName: "house-health",
      trigger: "overdue",
      occurrenceId: "overdue:first-run:15m",
    })
    expect(sendDaemonCommand).not.toHaveBeenCalledWith(expect.any(String), expect.objectContaining({ kind: "private.wake" }))
  })

  it("lets privateRuntime explicitly allow autonomous private-runtime startup", async () => {
    const { processManagerOptions } =
      await importDaemonEntryWithPrivateRuntimeConfig({ autoStart: true, source: "privateRuntime" })

    expect(processManagerOptions.agents).toEqual([expect.objectContaining({
      name: "slugger",
      entry: "heart/agent-entry.js",
      channel: "private-runtime",
      autoStart: true,
      getRuntimeCredentialBootstrap: expect.any(Function),
    })])
  })

  it("wires daemon.stop command cleanup to stop entrypoint timers before exiting", async () => {
    vi.resetModules()
    vi.useFakeTimers()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const daemonCtor = vi.fn()
    const healthMonitorStopPeriodicChecks = vi.fn()
    const exitSpy = vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((
      _event: string,
      _cb: () => void,
    ) => process) as any)

    class MockOuroDaemon {
      constructor(_opts: unknown) {
        daemonCtor(_opts)
      }
      start = start
      stop = stop
    }

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: MockOuroDaemon,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
        sendToAgent = vi.fn()
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return { ...actual, homedir: () => testHomeRoot }
    })
    vi.doMock("../../../heart/daemon/health-monitor", () => ({
      HealthMonitor: class MockHealthMonitor {
        runChecks = vi.fn(async () => [])
        startPeriodicChecks = vi.fn()
        stopPeriodicChecks = healthMonitorStopPeriodicChecks
      },
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    try {
      await importDaemonEntry()
      await vi.waitFor(() => expect(habitSchedulerStartMock).toHaveBeenCalled())

      const daemonOptions = daemonCtor.mock.calls[0]?.[0] as {
        onStopCommandComplete: () => Promise<void>
      }
      expect(typeof daemonOptions.onStopCommandComplete).toBe("function")

      await Promise.all([daemonOptions.onStopCommandComplete(), daemonOptions.onStopCommandComplete()])

      expect(habitSchedulerStopWatchMock).toHaveBeenCalledTimes(1)
      expect(habitSchedulerStopMock).toHaveBeenCalledTimes(1)
      expect(healthMonitorStopPeriodicChecks).toHaveBeenCalledTimes(1)
      const healthPath = path.join(testHomeRoot, ".ouro-cli", "daemon-health.json")
      const healthState = JSON.parse(fs.readFileSync(healthPath, "utf-8")) as { status: string }
      expect(healthState.status).toBe("down")
      expect(writeDaemonTombstoneMock).not.toHaveBeenCalled()
      expect(exitSpy).not.toHaveBeenCalled()

      await vi.advanceTimersByTimeAsync(100)

      expect(exitSpy).toHaveBeenCalledTimes(1)
      expect(exitSpy).toHaveBeenCalledWith(0)
    } finally {
      argvSpy.mockRestore()
      vi.useRealTimers()
    }
  })

  it("discovers managed agents from ~/AgentBundles instead of hardcoding them", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["Juno", "Northstar", "slugger"])

    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-entry-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    fs.mkdirSync(bundlesRoot, { recursive: true })
    for (const [name, enabled] of [
      ["Juno", true],
      ["Northstar", true],
      ["slugger", true],
      ["Disabled", false],
    ] as const) {
      const agentRoot = path.join(bundlesRoot, `${name}.ouro`)
      fs.mkdirSync(agentRoot, { recursive: true })
      fs.writeFileSync(
        path.join(agentRoot, "agent.json"),
        JSON.stringify({
          version: 1,
          enabled,
          provider: "anthropic",
          phrases: { thinking: ["t"], tool: ["x"], followup: ["f"] },
        }, null, 2) + "\n",
        "utf-8",
      )
    }

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const daemonCtor = vi.fn()
    const processManagerCtor = vi.fn()
    const schedulerCtor = vi.fn()
    const schedulerStart = vi.fn()
    const schedulerStop = vi.fn()
    const schedulerReconcile = vi.fn(async () => undefined)
    const schedulerRecordTaskRun = vi.fn(async () => undefined)
    const senseManagerCtor = vi.fn()

    vi.spyOn(process, "on").mockImplementation(((
      _event: string,
      _cb: () => void,
    ) => process) as any)

    class MockOuroDaemon {
      constructor(options: unknown) {
        daemonCtor(options)
      }
      start = start
      stop = stop
    }

    class MockProcessManager {
      constructor(options: unknown) {
        processManagerCtor(options)
      }
      listAgentSnapshots = vi.fn(() => [])
    }

    class MockScheduler {
      constructor(options: unknown) {
        schedulerCtor(options)
      }
      listJobs = vi.fn(() => [{ id: "slugger:nightly", schedule: "0 8 * * *", lastRun: null }])
      triggerJob = vi.fn(async (jobId: string) => ({ ok: true, message: `triggered scheduled job: ${jobId}` }))
      start = schedulerStart
      stop = schedulerStop
      reconcile = schedulerReconcile
      recordTaskRun = schedulerRecordTaskRun
    }

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return { ...actual, homedir: () => homeRoot }
    })
    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: MockOuroDaemon,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: MockProcessManager,
    }))
    vi.doMock("../../../heart/daemon/task-scheduler", () => ({
      TaskDrivenScheduler: MockScheduler,
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        constructor(options: unknown) {
          senseManagerCtor(options)
        }
        listSenseRows = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await importDaemonEntry()

    const daemonOptions = daemonCtor.mock.calls[0]?.[0] as {
      scheduler: {
        listJobs: () => unknown[]
        triggerJob: (jobId: string) => Promise<{ ok: boolean; message: string }>
        triggerHabitJob: (jobId: string) => Promise<{ ok: boolean; message: string }>
        start: () => void
        stop: () => void
        reconcile: () => Promise<void>
        recordTaskRun: (agent: string, taskId: string) => Promise<void>
      }
    }
    expect(daemonOptions.scheduler.listJobs()).toEqual([
      { id: "slugger:nightly", schedule: "0 8 * * *", lastRun: null },
    ])
    await expect(daemonOptions.scheduler.triggerJob("slugger:nightly")).resolves.toEqual({
      ok: true,
      message: "triggered scheduled job: slugger:nightly",
    })
    await expect(daemonOptions.scheduler.triggerHabitJob("slugger:missing:cadence")).resolves.toEqual({
      ok: false,
      message: "unknown habit job: slugger:missing:cadence",
    })
    daemonOptions.scheduler.start()
    daemonOptions.scheduler.stop()
    await daemonOptions.scheduler.reconcile()
    await daemonOptions.scheduler.recordTaskRun("slugger", "nightly")
    expect(schedulerStart).toHaveBeenCalledTimes(1)
    expect(schedulerStop).toHaveBeenCalledTimes(1)
    expect(schedulerReconcile).toHaveBeenCalledTimes(1)
    expect(schedulerRecordTaskRun).toHaveBeenCalledWith("slugger", "nightly")

    await Promise.resolve()

    expect(processManagerCtor).toHaveBeenCalledWith(
      expect.objectContaining({
        agents: [
          expect.objectContaining({ name: "Juno" }),
          expect.objectContaining({ name: "Northstar" }),
          expect.objectContaining({ name: "slugger" }),
        ],
      }),
    )
    expect(schedulerCtor).toHaveBeenCalledWith(
      expect.objectContaining({
        agents: ["Juno", "Northstar", "slugger"],
      }),
    )
    expect(senseManagerCtor).toHaveBeenCalledWith(
      expect.objectContaining({
        agents: ["Juno", "Northstar", "slugger"],
      }),
    )

    argvSpy.mockRestore()
  })

  it("refreshes Sentinel on daemon startup and wires daemon-health Sentinel checks", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger", "ouroboros"])

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const healthMonitorCtor = vi.fn()
    const refreshContextLossSentinel = vi.fn(async () => ({
      verdict: "ready",
      signals: [] as Array<{ verdictImpact: string; source: { kind: string } }>,
      summary: "Sentinel ready",
    }))
    vi.spyOn(process, "on").mockImplementation(((
      _event: string,
      _cb: () => void,
    ) => process) as any)

    class MockOuroDaemon {
      start = start
      stop = stop
    }

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: MockOuroDaemon,
    }))
    const displaceAgent = vi.fn(async () => { throw new Error("already stopping") })
    const checkAgentHomes = vi.fn(async () => ({
      health: { name: "agent-home", status: "ok", message: "every running agent is homed here" },
      displaced: [] as string[],
    }))
    vi.doMock("../../../heart/daemon/agent-home", () => ({ checkAgentHomes }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        listAgentSnapshots = vi.fn(() => [])
        sendToAgent = vi.fn()
        displaceAgent = displaceAgent
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../heart/daemon/health-monitor", () => ({
      HealthMonitor: class MockHealthMonitor {
        constructor(options: unknown) {
          healthMonitorCtor(options)
        }
        runChecks = vi.fn(async () => [])
        startPeriodicChecks = vi.fn()
        stopPeriodicChecks = vi.fn()
      },
    }))
    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return { ...actual, homedir: () => testHomeRoot }
    })
    vi.doMock("../../../heart/context-loss-sentinel", () => ({
      refreshContextLossSentinel,
    }))
    const sendDaemonCommand = vi.fn(async () => ({ ok: true, data: { decision: { executable: true } } }))
    vi.doMock("../../../heart/daemon/socket-client", () => ({ sendDaemonCommand }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await importDaemonEntry()
    await vi.waitFor(() => expect(refreshContextLossSentinel).toHaveBeenCalled())

    const bundlesRoot = path.join(testHomeRoot, "AgentBundles")
    expect(refreshContextLossSentinel).toHaveBeenCalledWith(
      "slugger",
      path.join(bundlesRoot, "slugger.ouro"),
      expect.objectContaining({ trigger: "daemon_startup" }),
    )
    expect(refreshContextLossSentinel).toHaveBeenCalledWith(
      "ouroboros",
      path.join(bundlesRoot, "ouroboros.ouro"),
      expect.objectContaining({ trigger: "daemon_startup" }),
    )

    const healthOptions = healthMonitorCtor.mock.calls[0]?.[0] as {
      sentinelChecker?: (resultsSoFar?: unknown[]) => Promise<Array<{ name: string; status: string; message: string }>>
      afterChecks?: (results: unknown[]) => Promise<void>
    }
    expect(typeof healthOptions.sentinelChecker).toBe("function")

    refreshContextLossSentinel.mockClear()
    await healthOptions.sentinelChecker?.()
    expect(refreshContextLossSentinel).toHaveBeenCalledWith(
      "slugger",
      path.join(bundlesRoot, "slugger.ouro"),
      expect.objectContaining({ trigger: "daemon_health" }),
    )
    expect(refreshContextLossSentinel).toHaveBeenCalledWith(
      "ouroboros",
      path.join(bundlesRoot, "ouroboros.ouro"),
      expect.objectContaining({ trigger: "daemon_health" }),
    )

    refreshContextLossSentinel.mockClear()
    refreshContextLossSentinel.mockImplementation(async (agent: string) => ({
      verdict: agent === "slugger" ? "watch" : "blocked",
      signals: agent === "slugger" ? [] : [
        { verdictImpact: "blocked", source: { kind: "daemon-health" } },
        { verdictImpact: "blocked", source: { kind: "context-loss-gauntlet" } },
      ],
      summary: agent === "slugger" ? "provider readiness is stale" : "recovery checkpoint is blocked",
    }))
    const daemonHealthResults = [{ name: "disk-space", status: "ok", message: "disk ok" }]
    await expect(healthOptions.sentinelChecker?.(daemonHealthResults)).resolves.toEqual([
      {
        name: "context-loss-sentinel:slugger",
        status: "warn",
        message: "Sentinel watch: provider readiness is stale",
      },
      {
        name: "context-loss-sentinel:ouroboros",
        status: "critical",
        message: "Sentinel blocked: recovery checkpoint is blocked",
      },
      { name: "agent-home", status: "ok", message: "every running agent is homed here" },
    ])
    expect(refreshContextLossSentinel).toHaveBeenCalledWith(
      "slugger",
      path.join(bundlesRoot, "slugger.ouro"),
      { trigger: "daemon_health", daemonHealthResults },
    )

    refreshContextLossSentinel.mockImplementation(async () => ({
      verdict: "blocked",
      signals: [{ verdictImpact: "blocked", source: { kind: "context-loss-gauntlet" }, meta: { onlyOwnBlocker: true } }, { verdictImpact: "blocked", source: { kind: "daemon-health" } }],
      summary: "disk is full",
    }))
    expect((await healthOptions.sentinelChecker?.())?.[0]).toEqual({ name: "context-loss-sentinel:slugger", status: "critical", message: "Sentinel blocked: disk is full", repeatsOthers: true })

    refreshContextLossSentinel.mockClear()
    refreshContextLossSentinel.mockImplementation(async (agent: string) => {
      throw agent === "slugger" ? new Error("sentinel exploded") : "offline"
    })
    await expect(healthOptions.sentinelChecker?.()).resolves.toEqual([
      {
        name: "context-loss-sentinel:slugger",
        status: "critical",
        message: "Sentinel refresh failed: sentinel exploded",
      },
      {
        name: "context-loss-sentinel:ouroboros",
        status: "critical",
        message: "Sentinel refresh failed: offline",
      },
      { name: "agent-home", status: "ok", message: "every running agent is homed here" },
    ])

    // #4336: a Sentinel that keeps failing reaches its own agent, not only the daemon's log.
    const notesFor = (agent: string): string[] => {
      const dir = path.join(bundlesRoot, `${agent}.ouro`, "state", "pending", "self", "inner", "dialog")
      return fs.existsSync(dir) ? fs.readdirSync(dir).map((file) => JSON.parse(fs.readFileSync(path.join(dir, file), "utf-8")).content as string) : []
    }
    const checkEveryMinute = async (minutes: number): Promise<void> => {
      for (let i = 0; i < minutes; i += 1) {
        clock += 60_000
        await healthOptions.afterChecks!(await healthOptions.sentinelChecker!())
      }
    }
    let clock = Date.parse("2026-12-10T08:00:00.000Z")
    const nowSpy = vi.spyOn(Date, "now").mockImplementation(() => clock)
    await checkEveryMinute(30)
    expect(notesFor("slugger")).toEqual([expect.stringContaining("Sentinel refresh failed: sentinel exploded")])
    expect(notesFor("slugger")[0]).toContain("since 2026-12-10T08:01:00.000Z")
    expect(notesFor("ouroboros")).toEqual([expect.stringContaining("Sentinel refresh failed: offline")])
    expect(sendDaemonCommand).toHaveBeenCalledTimes(2)
    expect(sendDaemonCommand).toHaveBeenCalledWith("/tmp/ouroboros-daemon.sock", expect.objectContaining({ kind: "private.wake", agent: "slugger", triggerSource: "daemon-health" }))

    argvSpy.mockRestore()

    checkAgentHomes.mockResolvedValueOnce({
      health: { name: "agent-home", status: "critical", message: "lease conflict: stopped slugger" },
      displaced: ["slugger"],
    })
    const conflictResults = await healthOptions.sentinelChecker?.()
    expect(conflictResults?.at(-1)).toEqual({ name: "agent-home", status: "critical", message: "lease conflict: stopped slugger" })
    expect(displaceAgent).toHaveBeenCalledWith("slugger", "slugger is homed on another machine")
    // Nothing more goes to an agent stopped here; the one still running hears about the machine.
    await checkEveryMinute(70)
    for (let i = 0; i < 16; i += 1) {
      clock += 60_000
      await healthOptions.afterChecks!([{ name: "disk-space", status: "critical", message: "disk is full" }])
    }
    nowSpy.mockRestore()
    expect(sendDaemonCommand.mock.calls.filter((call: unknown[]) => (call[1] as { agent: string }).agent === "slugger")).toHaveLength(1)
    expect(notesFor("slugger")).toHaveLength(1)
    expect(notesFor("ouroboros").join("\n")).toContain("disk is full")
    expect(checkAgentHomes).toHaveBeenCalledWith(expect.objectContaining({ managedAgents: ["slugger", "ouroboros"], bundlesRoot }))
  })

  it("emits error and exits when daemon start fails", async () => {
    vi.resetModules()

    const start = vi.fn(async () => {
      throw new Error("boom")
    })
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const daemonCtor = vi.fn()
    const processManagerCtor = vi.fn()
    const exitSpy = vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    const originalSetTimeout = globalThis.setTimeout
    const forcedExitTimers: Array<ReturnType<typeof setTimeout>> = []
    vi.spyOn(globalThis, "setTimeout").mockImplementation(((handler: any, timeout?: any, ...args: any[]) => {
      const timer = originalSetTimeout(handler, timeout, ...args)
      if (timeout === 5_000) forcedExitTimers.push(timer)
      return timer
    }) as typeof setTimeout)
    const clearTimeoutSpy = vi.spyOn(globalThis, "clearTimeout")
    vi.spyOn(process, "on").mockImplementation(((
      _event: string,
      _cb: () => void,
    ) => process) as any)

    class MockOuroDaemon {
      constructor(_opts: unknown) {
        daemonCtor(_opts)
      }
      start = start
      stop = stop
    }

    class MockProcessManager {
      listAgentSnapshots = vi.fn(() => [])
      constructor(_opts: unknown) {
        processManagerCtor(_opts)
      }
    }

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: MockOuroDaemon,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: MockProcessManager,
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "daemon-entry.js",
      "--socket",
      "/tmp/custom.sock",
    ])

    await importDaemonEntry()
    await Promise.resolve()
    await Promise.resolve()

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({ event: "daemon.entry_error" }),
    )
    expect(writeDaemonTombstoneMock).toHaveBeenCalledWith(
      "startupFailure",
      expect.objectContaining({ message: "boom" }),
    )
    expect(configureDaemonRuntimeLogger).toHaveBeenCalledWith("daemon")
    expect(processManagerCtor).toHaveBeenCalledTimes(1)
    expect(daemonCtor).toHaveBeenCalledTimes(1)
    expect(stop).toHaveBeenCalled()
    expect(forcedExitTimers).toHaveLength(1)
    expect(clearTimeoutSpy).toHaveBeenCalledWith(forcedExitTimers[0])
    expect(exitSpy).toHaveBeenCalledWith(1)

    argvSpy.mockRestore()
  })

  it("degrades recoverable habit bootstrap failures instead of taking the fatal startupFailure path", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    habitSchedulerStartMock.mockImplementationOnce(() => {
      throw new Error("launchctl unavailable")
    })

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    const healthMonitorStartPeriodicChecks = vi.fn()
    const exitSpy = vi.spyOn(process, "exit").mockImplementation(((code?: number) => code as never) as any)
    vi.spyOn(process, "on").mockImplementation(((
      _event: string,
      _cb: () => void,
    ) => process) as any)

    class MockOuroDaemon {
      start = start
      stop = stop
    }

    class MockProcessManager {
      listAgentSnapshots = vi.fn(() => [])
      sendToAgent = vi.fn()
    }

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: MockOuroDaemon,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: MockProcessManager,
    }))
    vi.doMock("../../../heart/daemon/health-monitor", () => ({
      HealthMonitor: class MockHealthMonitor {
        runChecks = vi.fn(async () => [])
        startPeriodicChecks = healthMonitorStartPeriodicChecks
        stopPeriodicChecks = vi.fn()
      },
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    await importDaemonEntry()
    await vi.waitFor(() => expect(start).toHaveBeenCalledTimes(1))
    expect(habitSchedulerStartMock).toHaveBeenCalledTimes(1)
    expect(habitSchedulerStartPeriodicReconciliationMock).not.toHaveBeenCalled()
    expect(habitSchedulerWatchMock).not.toHaveBeenCalled()
    expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "daemon.bootstrap_degraded",
      meta: expect.objectContaining({
        component: "habits:slugger",
        error: "launchctl unavailable",
        guidance: expect.stringContaining("slugger"),
      }),
    }))
    expect(emitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({
      event: "daemon.entry_error",
    }))
    expect(healthMonitorStartPeriodicChecks).toHaveBeenCalledWith(60_000)
    expect(writeDaemonTombstoneMock).not.toHaveBeenCalledWith(
      "startupFailure",
      expect.anything(),
    )
    expect(stop).not.toHaveBeenCalled()
    expect(exitSpy).not.toHaveBeenCalledWith(1)
  })

  it("falls back to default socket when --socket value is blank", async () => {
    vi.resetModules()

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    vi.spyOn(process, "on").mockImplementation(((
      _event: string,
      _cb: () => void,
    ) => process) as any)

    class MockOuroDaemon {
      start = start
      stop = stop
    }

    class MockProcessManager {
      listAgentSnapshots = vi.fn(() => [])
    }

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: MockOuroDaemon,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: MockProcessManager,
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "daemon-entry.js",
      "--socket",
      "   ",
    ])

    await importDaemonEntry()
    await Promise.resolve()

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "daemon.entry_start",
        meta: expect.objectContaining({
          socketPath: "/tmp/ouroboros-daemon.sock",
          entryPath: expect.stringContaining("daemon-entry.js"),
          mode: expect.stringMatching(/^(dev|production)$/),
        }),
      }),
    )
    expect(configureDaemonRuntimeLogger).toHaveBeenCalledWith("daemon")

    argvSpy.mockRestore()
  })

  it("emits dev mode indicator event when running from a dev context", async () => {
    vi.resetModules()

    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()
    vi.spyOn(process, "on").mockImplementation(((
      _event: string,
      _cb: () => void,
    ) => process) as any)

    class MockOuroDaemon {
      start = start
      stop = stop
    }

    class MockProcessManager {
      listAgentSnapshots = vi.fn(() => [])
    }

    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: MockOuroDaemon,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: MockProcessManager,
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        listSenseRows = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))
    vi.doMock("../../../heart/daemon/runtime-mode", () => ({
      detectRuntimeMode: () => "dev",
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])

    await importDaemonEntry()
    await Promise.resolve()

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        event: "daemon.dev_mode_indicator",
        message: expect.stringContaining("[dev] running from"),
        meta: expect.objectContaining({
          repoRoot: expect.any(String),
        }),
      }),
    )

    argvSpy.mockRestore()
  })

  it("propagates small-host worker limits from service.json to DaemonProcessManager and DaemonSenseManager and treats idle-unloaded workers as healthy", async () => {
    vi.resetModules()
    listEnabledBundleAgentsMock.mockReturnValue(["slugger"])
    const cliHome = path.join(testHomeRoot, ".ouro-cli")
    fs.mkdirSync(cliHome, { recursive: true })
    fs.writeFileSync(
      path.join(cliHome, "service.json"),
      JSON.stringify({
        schemaVersion: 1,
        init: "sysv",
        path: "/etc/init.d/S99ouro",
        socketPath: "/tmp/small-host.sock",
        supervision: { maxOldSpaceMb: 160, workerIdleMinutes: 10 },
      }),
      "utf-8",
    )

    const processManagerCtor = vi.fn()
    const senseManagerCtor = vi.fn()
    const start = vi.fn(async () => undefined)
    const stop = vi.fn(async () => undefined)
    const emitNervesEvent = vi.fn()
    const configureDaemonRuntimeLogger = vi.fn()

    vi.spyOn(process, "on").mockImplementation(((_event: string, _cb: () => void) => process) as any)
    vi.doMock("../../../heart/daemon/daemon", () => ({
      OuroDaemon: class MockOuroDaemon {
        start = start
        stop = stop
      },
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        listAgentSnapshots = vi.fn(() => [
          {
            name: "slugger",
            channel: "private-runtime",
            autoStart: true,
            status: "stopped",
            pid: null,
            restartCount: 0,
            startedAt: null,
            lastCrashAt: null,
            backoffMs: 1000,
            lastExitCode: 0,
            lastSignal: null,
            errorReason: null,
            fixHint: null,
            idleUnloaded: true,
          },
        ])
        sendToAgent = vi.fn()
      },
    }))
    vi.doMock("../../../heart/daemon/sense-manager", () => ({
      DaemonSenseManager: class MockSenseManager {
        constructor(options: unknown) {
          senseManagerCtor(options)
        }
        listSenseRows = vi.fn(() => [])
        listHealthProbes = vi.fn(() => [])
        startAutoStartSenses = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
      },
    }))
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js", "--socket", "/tmp/small-host.sock"])
    const execArgvSpy = vi.spyOn(process, "execArgv", "get").mockReturnValue([])

    await importDaemonEntry()
    await Promise.resolve()

    expect(processManagerCtor).toHaveBeenCalledWith(expect.objectContaining({
      workerMaxOldSpaceMb: 160,
      workerIdleMs: 600_000,
      // A second runtime beside the daemon doesn't fit on a small host, so its worker runs inside it.
      agents: expect.arrayContaining([expect.objectContaining({ startInProcess: expect.any(Function) })]),
    }))
    const [{ startInProcess }] = (processManagerCtor.mock.calls[0]![0] as { agents: Array<{ startInProcess: () => { pid?: number } | null }> }).agents
    expect(startInProcess()?.pid).toBeUndefined()
    // Senses inherit the heap cap but do not get idle unload (long-lived listeners stay up).
    expect(senseManagerCtor).toHaveBeenCalledWith(expect.objectContaining({
      workerMaxOldSpaceMb: 160,
    }))
    expect(senseManagerCtor.mock.calls[0]?.[0]).not.toHaveProperty("workerIdleMs")

    argvSpy.mockRestore()
    execArgvSpy.mockRestore()
  })
})
