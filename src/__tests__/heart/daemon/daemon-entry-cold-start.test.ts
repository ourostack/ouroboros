import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"

/**
 * Starts the daemon's entrypoint from cold with the real provider check, against stand-ins for the vault and the providers.
 * The other daemon-entry tests stub that check, and a turn in a daemon that is already running never makes it, so neither saw
 * that an agent whose main provider had run out of credit could not start (ouroboros#2073).
 */
const SPENT = { ok: false, classification: "usage-limit", message: "400 Your credit balance is too low" } as const
const { answers, start, exit, tombstone, health } = vi.hoisted(() => ({
  answers: new Map<string, unknown>(),
  start: vi.fn(async () => undefined),
  exit: vi.fn(),
  tombstone: vi.fn(),
  health: { read: null as null | (() => { degraded: Array<{ component: string; reason: string }> }) },
}))

vi.mock("../../../heart/provider-ping-child", () => ({
  pingProviderInChild: vi.fn(async (provider: string) => answers.get(provider)),
}))
vi.mock("../../../heart/provider-credentials", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../../heart/provider-credentials")>(),
  refreshProviderCredentialPool: vi.fn(async (_agent: string, options: { providers: string[] }) => ({
    ok: true,
    poolPath: "vault:butler:providers/*",
    pool: {
      schemaVersion: 1,
      updatedAt: "2026-12-27T00:00:00.000Z",
      providers: Object.fromEntries(options.providers.map((provider) => [provider, { provider, revision: `cred_${provider}`, credentials: {}, config: {} }])),
    },
  })),
}))
vi.mock("../../../heart/runtime-credentials", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../../heart/runtime-credentials")>(),
  refreshRuntimeCredentialConfig: vi.fn(async () => undefined),
  refreshMachineRuntimeCredentialConfig: vi.fn(async () => undefined),
}))
vi.mock("../../../heart/daemon/agent-discovery", () => ({
  listHomeBundleAgents: () => ["butler"],
  listAllBundleAgents: () => [],
  readPrivateRuntimeConfig: () => ({ autoStart: true, source: "privateRuntime" }),
}))
vi.mock("../../../heart/daemon/daemon", () => ({ OuroDaemon: class { start = start; stop = vi.fn(async () => undefined) } }))
vi.mock("../../../heart/daemon/process-manager", () => ({ DaemonProcessManager: class { listAgentSnapshots = () => []; sendToAgent = vi.fn() } }))
vi.mock("../../../heart/daemon/sense-manager", () => ({
  DaemonSenseManager: class { listSenseRows = () => []; listHealthProbes = () => []; startAutoStartSenses = vi.fn(async () => undefined); stopAll = vi.fn(async () => undefined) },
}))
vi.mock("../../../heart/daemon/health-monitor", () => ({
  HealthMonitor: class { runChecks = vi.fn(async () => []); startPeriodicChecks = vi.fn(); stopPeriodicChecks = vi.fn() },
}))
vi.mock("../../../heart/habits/habit-scheduler", () => ({
  HabitScheduler: class { start = vi.fn(); stop = vi.fn(); watchForChanges = vi.fn(); stopWatching = vi.fn(); startPeriodicReconciliation = vi.fn() },
}))
vi.mock("../../../heart/awaiting/await-scheduler", () => ({
  AwaitScheduler: class { start = vi.fn(); stop = vi.fn(); watchForChanges = vi.fn(); stopWatching = vi.fn(); startPeriodicReconciliation = vi.fn() },
}))
vi.mock("../../../heart/habits/habit-migration", () => ({ migrateHabitsFromTaskSystem: vi.fn() }))
vi.mock("../../../heart/context-loss-sentinel", () => ({ refreshContextLossSentinel: vi.fn(async () => ({ verdict: "ready", signals: [], summary: "ready" })) }))
vi.mock("../../../heart/daemon/daemon-tombstone", () => ({ writeDaemonTombstone: tombstone }))
vi.mock("../../../heart/daemon/runtime-logging", () => ({ configureDaemonRuntimeLogger: vi.fn() }))
vi.mock("../../../heart/daemon/daemon-health", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../../heart/daemon/daemon-health")>(),
  DaemonHealthWriter: class { writeHealth(): void {} },
  createHealthNervesSink: (_writer: unknown, read: typeof health.read) => { health.read = read; return () => undefined },
  startDaemonHealthHeartbeat: () => () => undefined,
}))

describe("a cold start with the main provider out of credit", () => {
  const realHome = process.env.HOME
  let home: string

  beforeEach(() => {
    vi.resetModules()
    home = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cold-start-"))
    process.env.HOME = home
    answers.clear()
    for (const spy of [start, exit, tombstone]) spy.mockClear()
    vi.spyOn(process, "exit").mockImplementation(exit as never)
    vi.spyOn(process, "on").mockImplementation((() => process) as never)
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "daemon-entry.js"])
  })

  afterEach(() => {
    vi.restoreAllMocks()
    process.env.HOME = realHome
    fs.rmSync(home, { recursive: true, force: true })
  })

  async function coldStart(providerFallback?: unknown): Promise<string[]> {
    const root = path.join(home, "AgentBundles", "butler.ouro")
    fs.mkdirSync(root, { recursive: true })
    fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({
      humanFacing: { provider: "anthropic", model: "opus" },
      agentFacing: { provider: "anthropic", model: "sonnet" },
      ...(providerFallback ? { providerFallback } : {}),
    }))
    await import("../../../heart/daemon/daemon-entry")
    await vi.waitFor(() => expect(start.mock.calls.length + exit.mock.calls.length).toBeGreaterThan(0))
    return health.read!().degraded.map((entry) => `${entry.component} ${entry.reason}`)
  }

  it("starts on a fallback that answers, and says which provider failed and why", async () => {
    answers.set("anthropic", SPENT).set("minimax", { ok: true })
    const degraded = await coldStart([{ provider: "minimax", model: "MiniMax-M3" }])
    expect(start).toHaveBeenCalledTimes(1)
    expect(exit).not.toHaveBeenCalled()
    expect(tombstone).not.toHaveBeenCalled()
    expect(degraded).toEqual([expect.stringMatching(/^backup:butler outward provider anthropic model opus .*credit balance is too low.*minimax \/ MiniMax-M3/)])
  })

  it("stays up, failing its health check, when the fallback fails too", async () => {
    answers.set("anthropic", SPENT).set("minimax", SPENT)
    const degraded = await coldStart([{ provider: "minimax", model: "MiniMax-M3" }])
    expect(start).toHaveBeenCalledTimes(1)
    expect(exit).not.toHaveBeenCalled()
    // `provider:` is what container-healthcheck.ts fails on.
    expect(degraded).toEqual([expect.stringMatching(/^provider:butler .*credit balance is too low/)])
  })

  it("still refuses to start when the agent has no fallback", async () => {
    answers.set("anthropic", SPENT)
    await coldStart()
    expect(start).not.toHaveBeenCalled()
    expect(exit).toHaveBeenCalledWith(1)
  })
})
