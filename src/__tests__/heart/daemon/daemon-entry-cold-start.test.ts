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
const LIMITED = { ok: false, classification: "usage-limit", message: "400 You have reached your specified workspace API usage limits" } as const
const { answers, asked, start, exit, tombstone, health } = vi.hoisted(() => ({
  answers: new Map<string, unknown>(),
  asked: vi.fn(),
  start: vi.fn(async () => undefined),
  exit: vi.fn(),
  tombstone: vi.fn(),
  health: {
    read: null as null | (() => { degraded: Array<{ component: string; reason: string }> }),
    written: [] as Array<{ status: string; degraded: Array<{ component: string; reason: string }> }>,
  },
}))

vi.mock("../../../heart/provider-ping-child", () => ({
  pingProviderInChild: vi.fn(async (provider: string) => { asked(); return answers.get(provider) }),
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
  DaemonHealthWriter: class { writeHealth(state: (typeof health.written)[number]): void { health.written.push(state) } },
  createHealthNervesSink: (_writer: unknown, read: typeof health.read) => { health.read = read; return () => undefined },
  startDaemonHealthHeartbeat: (writer: { writeHealth: (state: unknown) => void }, read: () => unknown) => { writer.writeHealth(read()); return () => undefined },
}))

// 20 s: butler-sanctuary 12-29, each test loads the whole daemon, 3.6 s on a busy Mac; guess, as in daemon-command-plane-branches
describe("a cold start with the main provider out of credit", { timeout: 20_000 }, () => {
  const realHome = process.env.HOME
  let home: string

  beforeEach(() => {
    vi.resetModules()
    home = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cold-start-"))
    process.env.HOME = home
    answers.clear()
    health.written.length = 0
    for (const spy of [asked, start, exit, tombstone]) spy.mockReset()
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
    expect(health.written.map((state) => state.status)).not.toContain("down")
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

  it.each([["exhausted credit", SPENT], ["a usage limit", LIMITED]])("refuses to start without a fallback, saying why and never that it is healthy: %s", async (_name, answer) => {
    answers.set("anthropic", answer)
    await coldStart()
    expect(start).not.toHaveBeenCalled()
    expect(exit).toHaveBeenCalledWith(1)
    const said = (tombstone.mock.calls[0] as unknown as [string, Error])[1].message
    expect(said).toContain(`butler: outward provider anthropic / opus failed live check: ${answer.message}`)
    expect(said).toContain("human-choice: ouro repair --agent butler (After adding credit, or once the limit resets, check again)")
    expect(health.written.map((state) => state.status)).toEqual(["down"])
    expect(health.written[0]!.degraded).toEqual([expect.objectContaining({
      component: "provider:butler",
      reason: expect.stringMatching(new RegExp(`${answer.message}.*Add credit or wait for the limit to reset`)),
    })])
  })

  it.each(["auth-failure", "unknown"])("says a refused key failed its check without repeating the provider, which may quote the key: %s", async (classification) => {
    answers.set("anthropic", { ok: false, classification, message: "401 invalid x-api-key: sk-ant-1234" })
    await coldStart()
    expect(exit).toHaveBeenCalledWith(1)
    const said = (tombstone.mock.calls[0] as unknown as [string, Error])[1].message
    expect(said).toContain("butler: outward provider anthropic / opus failed live check\n")
    expect(said + JSON.stringify(health.written)).not.toContain("sk-ant-1234")
    expect(health.written).toEqual([expect.objectContaining({ status: "down", degraded: [expect.objectContaining({ component: "provider:butler", reason: expect.stringContaining("failed live check") })] })])
  })

  it.each(["healthy", "down"])("a %s file left by a killed run says down, with its reasons, before the provider is asked", async (status) => {
    const left = {
      status, mode: "production", pid: 7, startedAt: "2026-12-27T00:00:00.000Z", uptimeSeconds: 9, safeMode: null,
      degraded: [{ component: "provider:butler", reason: "the last reason", since: "2026-12-27T00:00:00.000Z" }], agents: {}, habits: {},
    }
    fs.mkdirSync(path.join(home, ".ouro-cli"), { recursive: true })
    fs.writeFileSync(path.join(home, ".ouro-cli", "daemon-health.json"), JSON.stringify(left))
    answers.set("anthropic", SPENT)
    const beforeAsking: unknown[][] = []
    asked.mockImplementation(() => { beforeAsking.push([...health.written]) })
    await coldStart()
    expect(beforeAsking[0]).toEqual(status === "down" ? [] : [{ ...left, status: "down" }])
    expect(health.written.map((state) => state.status)).not.toContain("healthy")
  })
})
