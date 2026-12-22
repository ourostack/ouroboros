import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { loadButlerProductNow } from "../../test-helpers/butler-product"

function writeAgentJson(root: string, agent: string, payload: unknown): void {
  const agentRoot = path.join(root, `${agent}.ouro`)
  fs.mkdirSync(agentRoot, { recursive: true })
  fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify(payload, null, 2) + "\n", "utf-8")
}

async function cacheRuntimeConfig(agent: string, payload: Record<string, unknown>): Promise<void> {
  const { cacheRuntimeCredentialConfig } = await import("../../../heart/runtime-credentials")
  cacheRuntimeCredentialConfig(agent, payload, new Date(0))
}

async function cacheMachineRuntimeConfig(agent: string, payload: Record<string, unknown>): Promise<void> {
  const { cacheMachineRuntimeCredentialConfig } = await import("../../../heart/runtime-credentials")
  cacheMachineRuntimeCredentialConfig(agent, payload, new Date(0), "machine_test")
}

async function cacheProviderCredentials(agent: string): Promise<void> {
  const { cacheProviderCredentialRecords, createProviderCredentialRecord } = await import("../../../heart/provider-credentials")
  cacheProviderCredentialRecords(agent, [
    createProviderCredentialRecord({
      provider: "openai-codex",
      credentials: { oauthAccessToken: "codex-token" },
      config: {},
      provenance: { source: "auth-flow" },
      now: new Date(0),
    }),
  ], new Date(0))
}

describe("daemon sense manager", () => {
  it.each(["during-refresh", "before-autostart", "retry-pending"] as const)("never revives a quiesced Shepherd %s", async stage => {
    vi.useFakeTimers()
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "shepherd-quiescence-race-"))
    const config = (enabled: boolean) => writeAgentJson(bundlesRoot, "slugger", {
      version: 1, enabled: true, provider: "anthropic", senses: { shepherd: { enabled } },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    config(true)
    const missing = { ok: false as const, reason: "unavailable", itemPath: "fixture", error: "locked" }
    const ready = { ok: true as const, config: {} }
    const machineReady = { ok: true as const, config: { cmux: { socketCapability: "v1.a.b" } } }
    let resolve!: (value: typeof ready | typeof missing) => void
    const held = new Promise<typeof ready | typeof missing>(yes => { resolve = yes })
    const refresh = vi.fn(() => held)
    const startAgent = vi.fn(async () => {})
    const snapshot = { name: "slugger:shepherd", status: "running", pid: 42 as number | null }
    const stopAgent = vi.fn(async () => { snapshot.status = "stopped"; snapshot.pid = null })
    let check!: (name: string) => Promise<{ ok: boolean; skip?: boolean; error?: string }>
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => missing,
      readMachineRuntimeCredentialConfig: () => missing,
      refreshRuntimeCredentialConfig: refresh,
      refreshMachineRuntimeCredentialConfig: async () => stage === "retry-pending" ? missing : machineReady,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class {
        constructor(options: { configCheck: typeof check }) { check = options.configCheck }
        startAgent = startAgent
        stopAgent = stopAgent
        startAutoStartAgents = vi.fn(async () => {})
        stopAll = vi.fn(async () => {})
        listAgentSnapshots = () => [snapshot]
      },
    }))
    try {
      const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
      const manager = new DaemonSenseManager({ agents: ["slugger"], bundlesRoot })
      expect(await check("slugger:shepherd")).toMatchObject({ ok: false, skip: true })
      if (stage !== "during-refresh") {
        resolve(stage === "retry-pending" ? missing : ready)
        for (let turn = 0; turn < 6; turn++) await Promise.resolve()
        expect(vi.getTimerCount()).toBeGreaterThan(0)
      }
      config(false)
      expect(await manager.quiesceShepherd("slugger")).toMatchObject({ processState: "stopped" })
      expect(stopAgent).toHaveBeenCalledWith("slugger:shepherd")
      if (stage === "during-refresh") resolve(ready)
      await vi.advanceTimersByTimeAsync(60_000)
      expect(startAgent).not.toHaveBeenCalled()
      expect(refresh).toHaveBeenCalledOnce()
      expect(await check("slugger:shepherd")).toMatchObject({ ok: false, skip: true, error: expect.stringContaining("quiesced") })
      await manager.stopAll()
    } finally { vi.useRealTimers() }
  })

  it("refreshes Sanctuary Telegram machine inventory on cold startup, retry and revival", async () => {
    vi.useFakeTimers()
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "gateway-sense-refresh-"))
    writeAgentJson(bundlesRoot, "sanctuary", { version: 1, enabled: true, provider: "anthropic", senses: { telegram: { enabled: true } }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] } })
    const runtime = { ok: true, config: {} }
    let available = false
    let machine: Record<string, unknown> = { ok: false, reason: "unavailable", itemPath: "vault:sanctuary:runtime/machines/sanctuary/config", error: "vault locked" }
    const refreshMachine = vi.fn(async () => {
      if (available) machine = { ok: true, config: {} }
      return machine
    })
    const startAgent = vi.fn(async () => undefined)
    let check!: (name: string) => Promise<{ ok: boolean }>
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => runtime,
      readMachineRuntimeCredentialConfig: () => machine,
      refreshRuntimeCredentialConfig: async () => runtime,
      refreshMachineRuntimeCredentialConfig: refreshMachine,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class {
        constructor(options: { configCheck: typeof check }) { check = options.configCheck }
        startAutoStartAgents = vi.fn(async () => undefined)
        startAgent = startAgent
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    try {
      await loadButlerProductNow()
      const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
      const manager = new DaemonSenseManager({ agents: ["sanctuary"], bundlesRoot })
      await manager.startAutoStartSenses()
      expect(refreshMachine).toHaveBeenCalledOnce()
      expect((await check("sanctuary:telegram")).ok).toBe(false)
      await vi.advanceTimersByTimeAsync(0)
      const attempts = refreshMachine.mock.calls.length
      available = true
      await vi.advanceTimersByTimeAsync(60_000)
      expect(refreshMachine.mock.calls.length).toBeGreaterThan(attempts)
      expect(startAgent).toHaveBeenCalledWith("sanctuary:telegram")
      expect(await check("sanctuary:telegram")).toEqual({ ok: true })
      refreshMachine.mockClear()
      await manager.reviveSense("sanctuary", "telegram")
      expect(refreshMachine).toHaveBeenCalledOnce()
      await manager.stopAll()
      writeAgentJson(bundlesRoot, "other", { version: 1, enabled: true, provider: "anthropic", senses: { telegram: { enabled: true } }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] } })
      const ordinary = new DaemonSenseManager({ agents: ["other"], bundlesRoot })
      refreshMachine.mockClear()
      await ordinary.startAutoStartSenses()
      expect(refreshMachine).not.toHaveBeenCalled()
      await ordinary.stopAll()
    } finally { vi.useRealTimers(); fs.rmSync(bundlesRoot, { recursive: true, force: true }) }
  })
  it("starts tokenless Sanctuary Telegram through the real daemon preflight, with no direct-token fallback", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "gateway-sense-manager-"))
    writeAgentJson(bundlesRoot, "sanctuary", { version: 1, enabled: true, provider: "anthropic", senses: { telegram: { enabled: true } }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] } })
    let runtime: Record<string, unknown> = { ok: true, config: {} }
    let machine: Record<string, unknown> = { ok: true, config: {} }
    let check!: (name: string) => Promise<{ ok: boolean }>
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => runtime,
      readMachineRuntimeCredentialConfig: () => machine,
      refreshRuntimeCredentialConfig: async () => runtime,
      refreshMachineRuntimeCredentialConfig: async () => machine,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class {
        constructor(options: { configCheck: typeof check }) { check = options.configCheck }
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    try {
      await loadButlerProductNow()
      const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
      new DaemonSenseManager({ agents: ["sanctuary"], bundlesRoot })
      expect(await check("sanctuary:telegram")).toEqual({ ok: true })
      for (const token of ["revoked-token", "", undefined]) {
        runtime = { ok: true, config: { telegramBotToken: token } }
        expect((await check("sanctuary:telegram")).ok).toBe(false)
        runtime = { ok: true, config: {} }
        machine = { ok: true, config: { telegramBotToken: token } }
        expect((await check("sanctuary:telegram")).ok).toBe(false)
        machine = { ok: true, config: {} }
      }
      runtime = { ok: false, reason: "missing", itemPath: "vault:sanctuary:runtime/config" }
      expect((await check("sanctuary:telegram")).ok).toBe(false)
      runtime = { ok: true, config: {} }
      machine = { ok: false, reason: "missing", itemPath: "vault:sanctuary:runtime/machines/sanctuary/config" }
      // The Butler's own repair line, never core's: core's would tell it to restore the token the gateway holds.
      expect(await check("sanctuary:telegram")).toEqual({
        ok: false,
        skip: true,
        error: "telegram is enabled for sanctuary but runtime credentials are not ready: root authority migration requires available tokenless credential inventories",
        fix: "Agent-runnable: complete or recover the root authority migration; do not restore a resident Telegram token.",
      })
    } finally { fs.rmSync(bundlesRoot, { recursive: true, force: true }) }
  })
  afterEach(() => {
    vi.restoreAllMocks()
    vi.doUnmock("../../../heart/runtime-credentials")
    vi.doUnmock("../../../heart/daemon/process-manager")
    vi.doUnmock("../../../heart/daemon/http-health-probe")
    vi.resetModules()
  })

  it("delegates lifecycle to the injected process manager and falls back to default senses when agent config is missing", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ agent: "slugger", sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({ agent: "slugger", sense: "teams", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ agent: "slugger", sense: "bluebubbles", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ agent: "slugger", sense: "mail", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ agent: "slugger", sense: "voice", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])

    await manager.startAutoStartSenses()
    await manager.stopAll()

    expect(processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    expect(processManager.stopAll).toHaveBeenCalledTimes(1)
  })

  it("uses the process-manager trigger hook for nonblocking sense autostart", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      triggerAutoStartAgents: vi.fn(),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    manager.triggerAutoStartSenses()

    await vi.waitFor(() => {
      expect(processManager.triggerAutoStartAgents).toHaveBeenCalledTimes(1)
    })
    expect(processManager.startAutoStartAgents).not.toHaveBeenCalled()
  })

  it("reports enabled A2A as a daemon-managed ready sense", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: false },
        mail: { enabled: false },
        voice: { enabled: false },
        a2a: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      a2a: {
        port: 19999,
        path: "agent-a2a",
        publicUrl: "https://agent.example",
      },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toContainEqual(expect.objectContaining({
      agent: "slugger",
      sense: "a2a",
      status: "ready",
      detail: "https://agent.example/agent-a2a",
    }))
  })

  it("reports enabled A2A with default path and local port when no public URL is configured", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: false },
        mail: { enabled: false },
        voice: { enabled: false },
        a2a: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      a2a: { port: 19998 },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toContainEqual(expect.objectContaining({
      agent: "slugger",
      sense: "a2a",
      status: "ready",
      detail: ":19998 /a2a",
    }))
  })

  it("reports enabled Workbench bundle config as stale cleanup state", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-workbench-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: false },
        mail: { enabled: false },
        voice: { enabled: false },
        a2a: { enabled: false },
        telegram: { enabled: false },
        workbench: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toContainEqual(expect.objectContaining({
      agent: "slugger",
      sense: "workbench",
      status: "needs_config",
      detail: "stale agent.json Workbench entry; run 'ouro connect workbench' to clean it and use runtime injection",
    }))
  })

  it("reports a stale Workbench MCP entry as cleanup state even when senses.workbench is disabled", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-workbench-stale-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: false },
        mail: { enabled: false },
        voice: { enabled: false },
        a2a: { enabled: false },
        telegram: { enabled: false },
        workbench: { enabled: false },
      },
      mcpServers: {
        ouro_workbench: { command: 42, args: [] },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toContainEqual(expect.objectContaining({
      agent: "slugger",
      sense: "workbench",
      enabled: true,
      status: "needs_config",
      detail: "stale agent.json Workbench entry; run 'ouro connect workbench' to clean it and use runtime injection",
    }))
  })

  it("reports an explicitly disabled Workbench entry as runtime-injected, not stale", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-workbench-disabled-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 2,
      enabled: true,
      humanFacing: { provider: "anthropic", model: "claude-opus-5-5" },
      agentFacing: { provider: "anthropic", model: "claude-opus-5-5" },
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        workbench: { enabled: false },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toContainEqual(expect.objectContaining({
      agent: "slugger",
      sense: "workbench",
      enabled: false,
      status: "disabled",
      detail: "runtime-injected by Workbench app; no agent.json entry required",
    }))
  })

  it("reports stale Workbench MCP entries as cleanup state when the senses block is absent", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-workbench-no-senses-stale-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      mcpServers: {
        ouro_workbench: { command: 42, args: [] },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toContainEqual(expect.objectContaining({
      agent: "slugger",
      sense: "workbench",
      enabled: true,
      status: "needs_config",
      detail: "stale agent.json Workbench entry; run 'ouro connect workbench' to clean it and use runtime injection",
    }))
  })

  it("reports Workbench as runtime-injected when no senses block and no stale MCP entry exist", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-workbench-no-senses-clean-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toContainEqual(expect.objectContaining({
      agent: "slugger",
      sense: "workbench",
      enabled: false,
      status: "disabled",
      detail: "runtime-injected by Workbench app; no agent.json entry required",
    }))
  })

  it("builds A2A managed process args from defaults when machine config is missing or malformed", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: false },
        mail: { enabled: false },
        voice: { enabled: false },
        a2a: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    writeAgentJson(bundlesRoot, "curie", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: false },
        mail: { enabled: false },
        voice: { enabled: false },
        a2a: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("curie", { a2a: [] as unknown })
    const processManagerCtor = vi.fn()

    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))

    const { defaultA2APort } = await import("../../../a2a/config")
    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    new DaemonSenseManager({
      agents: ["slugger", "curie"],
      bundlesRoot,
    })

    const managedAgents = (processManagerCtor.mock.calls[0]?.[0] as {
      agents: Array<{ name: string; args?: string[] }>
    }).agents
    expect(managedAgents.find((agent) => agent.name === "slugger:a2a")?.args)
      .toEqual(["--port", String(defaultA2APort("slugger")), "--path", "/a2a"])
    expect(managedAgents.find((agent) => agent.name === "curie:a2a")?.args)
      .toEqual(["--port", String(defaultA2APort("curie")), "--path", "/a2a"])
  })

  it("refreshes A2A machine runtime config before trigger autostart computes process args", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        a2a: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    let machineRuntimeConfig: Record<string, unknown> = {}
    const triggerArgs = vi.fn()
    const refreshMachineRuntimeCredentialConfig = vi.fn(async () => {
      machineRuntimeConfig = {
        a2a: {
          host: "127.0.0.1",
          port: 20001,
          path: "fresh-a2a",
          publicUrl: "https://fresh.example",
        },
      }
      return {
        ok: true as const,
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        config: machineRuntimeConfig,
        revision: "runtime_test",
        updatedAt: new Date(0).toISOString(),
      }
    })

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(private readonly options: unknown) {}
        startAutoStartAgents = vi.fn(async () => undefined)
        triggerAutoStartAgents = vi.fn(() => {
          const a2aAgent = (this.options as {
            agents: Array<{ name: string; args?: string[]; getArgs?: () => string[] }>
          }).agents.find((agent) => agent.name === "slugger:a2a")
          triggerArgs(a2aAgent?.getArgs?.() ?? a2aAgent?.args)
        })
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: (agentName: string) => ({
        ok: true,
        itemPath: `vault:${agentName}:runtime/config`,
        config: {},
        revision: "runtime_cached",
        updatedAt: new Date(0).toISOString(),
      }),
      readMachineRuntimeCredentialConfig: (agentName: string) => ({
        ok: true,
        itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
        config: machineRuntimeConfig,
        revision: "machine_cached",
        updatedAt: new Date(0).toISOString(),
      }),
      refreshRuntimeCredentialConfig: vi.fn(async (agentName: string) => ({
        ok: true,
        itemPath: `vault:${agentName}:runtime/config`,
        config: {},
        revision: "runtime_refreshed",
        updatedAt: new Date(0).toISOString(),
      })),
      refreshMachineRuntimeCredentialConfig,
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
    })

    manager.triggerAutoStartSenses()

    await vi.waitFor(() => {
      expect(refreshMachineRuntimeCredentialConfig).toHaveBeenCalled()
      expect(triggerArgs).toHaveBeenCalledWith([
        "--port",
        "20001",
        "--host",
        "127.0.0.1",
        "--path",
        "/fresh-a2a",
        "--base-url",
        "https://fresh.example",
      ])
    })
  })

  it("restarts managed sense workers through the process manager when available", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      restartAgent: vi.fn(async () => undefined),
      startAgent: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    await manager.restartSense("slugger:bluebubbles")

    expect(processManager.restartAgent).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(processManager.startAgent).not.toHaveBeenCalled()
  })

  it("falls back to starting a managed sense worker when restart is unavailable", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      startAgent: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    await manager.restartSense("slugger:bluebubbles")

    expect(processManager.startAgent).toHaveBeenCalledWith("slugger:bluebubbles")
  })

  it("revives an enabled managed sense through the sense process manager", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: { serverUrl: "http://127.0.0.1:1234", password: "pw" },
      bluebubblesChannel: { port: 18789, webhookPath: "/bluebubbles-webhook" },
    })
    let snapshotRunning = false
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      resetAgentFailureState: vi.fn(),
      startAgent: vi.fn(async () => {
        snapshotRunning = true
      }),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => snapshotRunning ? [{ name: "slugger:bluebubbles", status: "running" }] : []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    const row = await manager.reviveSense("slugger", "bluebubbles")

    expect(processManager.resetAgentFailureState).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(row).toEqual(expect.objectContaining({
      agent: "slugger",
      sense: "bluebubbles",
      status: "running",
      detail: ":18789 /bluebubbles-webhook",
    }))
  })

  async function blueBubblesManager(bluebubbles: Record<string, unknown>, machine: Record<string, unknown> | null) {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: { bluebubbles },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    if (machine) await cacheMachineRuntimeConfig("slugger", machine)
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      resetAgentFailureState: vi.fn(),
      startAgent: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }
    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    return { manager: new DaemonSenseManager({ agents: ["slugger"], bundlesRoot, processManager }), processManager }
  }

  const attached = {
    bluebubbles: { serverUrl: "http://127.0.0.1:1234", password: "pw" },
    bluebubblesChannel: { port: 18789, webhookPath: "/bluebubbles-webhook" },
  }

  it("never starts an attached BlueBubbles sense when the agent declares no host account", async () => {
    const { manager, processManager } = await blueBubblesManager({ enabled: true }, attached)

    const row = await manager.reviveSense("slugger", "bluebubbles")

    expect(processManager.startAgent).not.toHaveBeenCalled()
    expect(processManager.resetAgentFailureState).not.toHaveBeenCalled()
    expect(row?.detail).toContain('BlueBubbles refused for agent "slugger": no host account is declared')
  })

  it("starts BlueBubbles for a declared host in another macOS account, leaving the account check to each send", async () => {
    const { manager, processManager } = await blueBubblesManager({ enabled: true, hostUsername: "not-this-account-xyz" }, attached)

    await manager.reviveSense("slugger", "bluebubbles")

    expect(processManager.startAgent).toHaveBeenCalledWith("slugger:bluebubbles")
  })

  it("refreshes stale machine runtime facts before reviving a local managed sense", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    const runtimeConfig = {
      ok: true,
      itemPath: "vault:slugger:runtime/config",
      config: {},
      revision: "runtime_test",
      updatedAt: new Date(0).toISOString(),
    }
    const missingMachineConfig = {
      ok: false,
      reason: "missing",
      itemPath: "vault:slugger:runtime/machines/machine_test/config",
      error: "missing",
    }
    const refreshedMachineConfig = {
      ok: true,
      itemPath: "vault:slugger:runtime/machines/machine_test/config",
      config: {
        bluebubbles: { serverUrl: "http://127.0.0.1:1234", password: "pw" },
        bluebubblesChannel: { port: 18791, webhookPath: "/bluebubbles-webhook" },
      },
      revision: "runtime_machine_test",
      updatedAt: new Date(0).toISOString(),
    }
    let machineRuntimeConfig = missingMachineConfig
    const refreshRuntimeCredentialConfig = vi.fn(async () => runtimeConfig)
    const refreshMachineRuntimeCredentialConfig = vi.fn(async () => {
      machineRuntimeConfig = refreshedMachineConfig
      return refreshedMachineConfig
    })
    vi.doMock("../../../heart/runtime-credentials", async () => {
      const actual = await vi.importActual<typeof import("../../../heart/runtime-credentials")>("../../../heart/runtime-credentials")
      return {
        ...actual,
        readRuntimeCredentialConfig: vi.fn(() => runtimeConfig),
        refreshRuntimeCredentialConfig,
        readMachineRuntimeCredentialConfig: vi.fn(() => machineRuntimeConfig),
        refreshMachineRuntimeCredentialConfig,
      }
    })
    let snapshotRunning = false
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      resetAgentFailureState: vi.fn(),
      startAgent: vi.fn(async () => {
        snapshotRunning = true
      }),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => snapshotRunning ? [{ name: "slugger:bluebubbles", status: "running" }] : []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    expect(manager.listSenseRows()).toContainEqual(expect.objectContaining({
      agent: "slugger",
      sense: "bluebubbles",
      status: "not_attached",
      detail: "not attached on this machine",
    }))

    const row = await manager.reviveSense("slugger", "bluebubbles")

    expect(refreshRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", { preserveCachedOnFailure: true })
    expect(refreshMachineRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", expect.any(String), { preserveCachedOnFailure: true })
    expect(processManager.resetAgentFailureState).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(row).toEqual(expect.objectContaining({
      agent: "slugger",
      sense: "bluebubbles",
      status: "running",
      detail: ":18791 /bluebubbles-webhook",
    }))
  })

  it("uses cached machine runtime facts when reviving a non-local managed sense", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    const runtimeConfig = {
      ok: true,
      itemPath: "vault:slugger:runtime/config",
      config: {
        mailroom: {
          mailboxAddress: "slugger@example.com",
          privateKeys: { default: "key" },
        },
      },
      revision: "runtime_test",
      updatedAt: new Date(0).toISOString(),
    }
    const machineRuntimeConfig = {
      ok: true,
      itemPath: "vault:slugger:runtime/machines/machine_test/config",
      config: {},
      revision: "runtime_machine_test",
      updatedAt: new Date(0).toISOString(),
    }
    const refreshRuntimeCredentialConfig = vi.fn(async () => runtimeConfig)
    const readMachineRuntimeCredentialConfig = vi.fn(() => machineRuntimeConfig)
    const refreshMachineRuntimeCredentialConfig = vi.fn(async () => machineRuntimeConfig)
    vi.doMock("../../../heart/runtime-credentials", async () => {
      const actual = await vi.importActual<typeof import("../../../heart/runtime-credentials")>("../../../heart/runtime-credentials")
      return {
        ...actual,
        readRuntimeCredentialConfig: vi.fn(() => runtimeConfig),
        refreshRuntimeCredentialConfig,
        readMachineRuntimeCredentialConfig,
        refreshMachineRuntimeCredentialConfig,
      }
    })
    let snapshotRunning = false
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      resetAgentFailureState: vi.fn(),
      startAgent: vi.fn(async () => {
        snapshotRunning = true
      }),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => snapshotRunning ? [{ name: "slugger:mail", status: "running" }] : []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    const row = await manager.reviveSense("slugger", "mail")

    expect(refreshRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", { preserveCachedOnFailure: true })
    expect(readMachineRuntimeCredentialConfig).toHaveBeenCalledWith("slugger")
    expect(refreshMachineRuntimeCredentialConfig).not.toHaveBeenCalled()
    expect(processManager.resetAgentFailureState).toHaveBeenCalledWith("slugger:mail")
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger:mail")
    expect(row).toEqual(expect.objectContaining({
      agent: "slugger",
      sense: "mail",
      status: "running",
      detail: "slugger@example.com",
    }))
  })

  it("returns null for sense revive requests outside an enabled sense context", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        bluebubbles: { enabled: false },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      resetAgentFailureState: vi.fn(),
      startAgent: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => [{ name: "slugger:bluebubbles", status: "running" }]),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    await expect(manager.reviveSense("slugger", "unknown" as never)).resolves.toBeNull()
    await expect(manager.reviveSense("missing", "bluebubbles")).resolves.toBeNull()
    await expect(manager.reviveSense("slugger", "bluebubbles")).resolves.toBeNull()
    expect(processManager.resetAgentFailureState).not.toHaveBeenCalled()
    expect(processManager.startAgent).not.toHaveBeenCalled()
  })

  it("reviveSense tolerates minimal injected process managers", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: { serverUrl: "http://127.0.0.1:1234", password: "pw" },
      bluebubblesChannel: { port: 18790, webhookPath: "/custom-webhook" },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => [{ name: "slugger:bluebubbles", status: "running" }]),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })

    const row = await manager.reviveSense("slugger", "bluebubbles")

    expect(row).toEqual(expect.objectContaining({
      agent: "slugger",
      sense: "bluebubbles",
      status: "running",
      detail: ":18790 /custom-webhook",
    }))
  })

  it("returns null when a revived enabled sense has no matching process snapshot yet", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: { serverUrl: "http://127.0.0.1:1234", password: "pw" },
      bluebubblesChannel: { port: 18791, webhookPath: "/bluebubbles-webhook" },
    })
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      resetAgentFailureState: vi.fn(),
      startAgent: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager,
    })
    vi.spyOn(manager, "listSenseRows").mockReturnValue([])

    const row = await manager.reviveSense("slugger", "bluebubbles")

    expect(processManager.resetAgentFailureState).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(processManager.startAgent).toHaveBeenCalledWith("slugger:bluebubbles")
    expect(row).toBeNull()
  })

  it("contains fallback sense autostart errors", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const firstProcessManager = {
      startAutoStartAgents: vi.fn(async () => {
        throw new Error("sense worker start boom")
      }),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }
    const secondProcessManager = {
      startAutoStartAgents: vi.fn(async () => {
        throw "sense worker start raw"
      }),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const first = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: firstProcessManager,
    })
    const second = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: secondProcessManager,
    })

    first.triggerAutoStartSenses()
    second.triggerAutoStartSenses()

    await vi.waitFor(() => {
      expect(firstProcessManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
      expect(secondProcessManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    })
  })

  it("contains trigger-time sense config refresh failures and still attempts autostart", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const emitNervesEvent = vi.fn()
    const processManager = {
      startAutoStartAgents: vi.fn(async () => undefined),
      stopAll: vi.fn(async () => undefined),
      listAgentSnapshots: vi.fn(() => []),
    }

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })
    vi.doMock("../../../nerves/runtime", () => ({
      emitNervesEvent,
    }))
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: (agentName: string) => ({
        ok: true,
        itemPath: `vault:${agentName}:runtime/config`,
        config: {
          mailroom: {
            mailboxAddress: "slugger@ouro.bot",
            privateKeys: { mail_slugger_primary: "secret" },
          },
        },
        revision: "runtime_cached",
        updatedAt: new Date(0).toISOString(),
      }),
      readMachineRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
        error: "missing",
      }),
      refreshRuntimeCredentialConfig: vi.fn(async () => {
        throw new Error("refresh offline")
      }),
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      processManager,
    })

    manager.triggerAutoStartSenses()

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "channel.daemon_sense_autostart_error",
        message: "sense config refresh failed",
      }))
      expect(processManager.startAutoStartAgents).toHaveBeenCalledTimes(1)
    })
  })

  it("retries transient portable runtime config failures and starts the managed sense after recovery", async () => {
    vi.useFakeTimers()
    try {
      const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
      writeAgentJson(bundlesRoot, "slugger", {
        version: 1,
        enabled: true,
        provider: "anthropic",
        senses: {
          cli: { enabled: true },
          mail: { enabled: true },
        },
        phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
      })

      const runtimeUnavailable = {
        ok: false as const,
        reason: "unavailable" as const,
        itemPath: "vault:slugger:runtime/config",
        error: "bw CLI error: get item timed out",
      }
      const runtimeReady = {
        ok: true as const,
        itemPath: "vault:slugger:runtime/config",
        config: {
          mailroom: {
            mailboxAddress: "slugger@ouro.bot",
            privateKeys: { mail_slugger_primary: "secret" },
          },
        },
        revision: "runtime_ready",
        updatedAt: new Date(0).toISOString(),
      }
      const machineMissing = {
        ok: false as const,
        reason: "missing" as const,
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        error: "missing",
      }
      let cachedRuntime = runtimeUnavailable
      const refreshRuntimeCredentialConfig = vi.fn(async () => {
        if (refreshRuntimeCredentialConfig.mock.calls.length === 1) return runtimeUnavailable
        cachedRuntime = runtimeReady
        return runtimeReady
      })
      const startAgent = vi.fn(async () => undefined)
      let processManagerOptions: any

      vi.doMock("../../../heart/runtime-credentials", () => ({
        readRuntimeCredentialConfig: vi.fn(() => cachedRuntime),
        refreshRuntimeCredentialConfig,
        readMachineRuntimeCredentialConfig: vi.fn(() => machineMissing),
        refreshMachineRuntimeCredentialConfig: vi.fn(async () => machineMissing),
      }))
      vi.doMock("../../../heart/daemon/process-manager", () => ({
        DaemonProcessManager: class MockProcessManager {
          constructor(options: unknown) {
            processManagerOptions = options
          }
          startAgent = startAgent
          startAutoStartAgents = vi.fn(async () => undefined)
          triggerAutoStartAgents = vi.fn()
          stopAll = vi.fn(async () => undefined)
          listAgentSnapshots = vi.fn(() => [])
        },
      }))

      const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
      new DaemonSenseManager({ agents: ["slugger"], bundlesRoot })

      const first = await processManagerOptions.configCheck("slugger:mail")
      const second = await processManagerOptions.configCheck("slugger:mail")

      expect(first).toEqual(expect.objectContaining({ ok: false, skip: true }))
      expect(second).toEqual(expect.objectContaining({ ok: false, skip: true }))
      expect(refreshRuntimeCredentialConfig).toHaveBeenCalledTimes(1)

      await Promise.resolve()
      await vi.advanceTimersByTimeAsync(1_000)

      expect(refreshRuntimeCredentialConfig).toHaveBeenCalledTimes(2)
      await vi.waitFor(() => {
        expect(startAgent).toHaveBeenCalledWith("slugger:mail")
      })
    } finally {
      vi.useRealTimers()
    }
  })

  it("retries transient machine runtime config failures for local managed senses", async () => {
    vi.useFakeTimers()
    try {
      const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
      const bundlesRoot = path.join(homeRoot, "AgentBundles")
      writeAgentJson(bundlesRoot, "slugger", {
        version: 1,
        enabled: true,
        provider: "anthropic",
        senses: {
          cli: { enabled: true },
          voice: { enabled: true },
        },
        phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
      })

      const runtimeReady = {
        ok: true as const,
        itemPath: "vault:slugger:runtime/config",
        config: {
          integrations: {
            elevenLabsApiKey: "eleven-secret",
            elevenLabsVoiceId: "voice_123",
          },
        },
        revision: "runtime_ready",
        updatedAt: new Date(0).toISOString(),
      }
      const machineUnavailable = {
        ok: false as const,
        reason: "unavailable" as const,
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        error: "bw CLI error: get item timed out",
      }
      const machineReady = {
        ok: true as const,
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        config: {
          voice: {
            whisperCliPath: "/usr/local/bin/whisper",
            whisperModelPath: "/models/ggml.bin",
          },
        },
        revision: "machine_ready",
        updatedAt: new Date(0).toISOString(),
      }
      let cachedMachine = machineUnavailable
      const refreshMachineRuntimeCredentialConfig = vi.fn(async () => {
        if (refreshMachineRuntimeCredentialConfig.mock.calls.length === 1) return machineUnavailable
        cachedMachine = machineReady
        return machineReady
      })
      const startAgent = vi.fn(async () => undefined)
      let processManagerOptions: any

      vi.doMock("os", async () => {
        const actual = await vi.importActual<typeof import("os")>("os")
        return {
          ...actual,
          homedir: () => homeRoot,
        }
      })
      vi.doMock("../../../heart/runtime-credentials", () => ({
        readRuntimeCredentialConfig: vi.fn(() => runtimeReady),
        refreshRuntimeCredentialConfig: vi.fn(async () => runtimeReady),
        readMachineRuntimeCredentialConfig: vi.fn(() => cachedMachine),
        refreshMachineRuntimeCredentialConfig,
      }))
      vi.doMock("../../../heart/daemon/process-manager", () => ({
        DaemonProcessManager: class MockProcessManager {
          constructor(options: unknown) {
            processManagerOptions = options
          }
          startAgent = startAgent
          startAutoStartAgents = vi.fn(async () => undefined)
          triggerAutoStartAgents = vi.fn()
          stopAll = vi.fn(async () => undefined)
          listAgentSnapshots = vi.fn(() => [])
        },
      }))

      const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
      new DaemonSenseManager({ agents: ["slugger"] })

      const first = await processManagerOptions.configCheck("slugger:voice")

      expect(first).toEqual(expect.objectContaining({ ok: false, skip: true }))
      expect(refreshMachineRuntimeCredentialConfig).toHaveBeenCalledTimes(1)

      await Promise.resolve()
      await vi.advanceTimersByTimeAsync(1_000)

      expect(refreshMachineRuntimeCredentialConfig).toHaveBeenCalledTimes(2)
      await vi.waitFor(() => {
        expect(startAgent).toHaveBeenCalledWith("slugger:voice")
      })
    } finally {
      vi.useRealTimers()
    }
  })

  it("clears pending transient config retry timers on stop", async () => {
    vi.useFakeTimers()
    try {
      const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
      writeAgentJson(bundlesRoot, "slugger", {
        version: 1,
        enabled: true,
        provider: "anthropic",
        senses: {
          cli: { enabled: true },
          mail: { enabled: true },
        },
        phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
      })

      const runtimeUnavailable = {
        ok: false as const,
        reason: "unavailable" as const,
        itemPath: "vault:slugger:runtime/config",
        error: "bw CLI error: get item timed out",
      }
      const machineMissing = {
        ok: false as const,
        reason: "missing" as const,
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        error: "missing",
      }
      const refreshRuntimeCredentialConfig = vi.fn(async () => runtimeUnavailable)
      const stopAll = vi.fn(async () => undefined)
      let processManagerOptions: any

      vi.doMock("../../../heart/runtime-credentials", () => ({
        readRuntimeCredentialConfig: vi.fn(() => runtimeUnavailable),
        refreshRuntimeCredentialConfig,
        readMachineRuntimeCredentialConfig: vi.fn(() => machineMissing),
        refreshMachineRuntimeCredentialConfig: vi.fn(async () => machineMissing),
      }))
      vi.doMock("../../../heart/daemon/process-manager", () => ({
        DaemonProcessManager: class MockProcessManager {
          constructor(options: unknown) {
            processManagerOptions = options
          }
          startAgent = vi.fn(async () => undefined)
          startAutoStartAgents = vi.fn(async () => undefined)
          triggerAutoStartAgents = vi.fn()
          stopAll = stopAll
          listAgentSnapshots = vi.fn(() => [])
        },
      }))

      const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
      const manager = new DaemonSenseManager({ agents: ["slugger"], bundlesRoot })

      await processManagerOptions.configCheck("slugger:mail")
      await Promise.resolve()
      expect(refreshRuntimeCredentialConfig).toHaveBeenCalledTimes(1)

      await manager.stopAll()
      await vi.advanceTimersByTimeAsync(1_000)

      expect(stopAll).toHaveBeenCalledTimes(1)
      expect(refreshRuntimeCredentialConfig).toHaveBeenCalledTimes(1)
    } finally {
      vi.useRealTimers()
    }
  })

  it("reports needs_config for Teams and not_attached for local BlueBubbles when vault runtime/config is missing", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive" }),
      expect.objectContaining({ sense: "teams", status: "needs_config", detail: "missing vault runtime/config (slugger)" }),
      expect.objectContaining({ sense: "bluebubbles", status: "not_attached", detail: "not attached on this machine" }),
      expect.objectContaining({ sense: "mail", status: "needs_config", detail: "missing vault runtime/config (slugger)" }),
      expect.objectContaining({ sense: "voice", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("does NOT register a BlueBubbles HTTP health probe (regression: 2026-05-11 wedge)", async () => {
    // Background: the BB sense used to be probed via GET /health every 60s with
    // a 5s timeout. The probe interfered with legitimate long operations like
    // VLM image describe (20+ s), triggering a death spiral of mid-work
    // SIGTERMs. Probe registration was removed; this test pins that decision
    // so a future refactor doesn't silently re-introduce it. See
    // src/heart/daemon/sense-manager.ts `listHealthProbes()`.
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "bb-secret",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/bb-hook",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    const probes = manager.listHealthProbes()
    // No HTTP probe for the BB sense: process supervision catches dead
    // processes. The one probe reads the listener's proof file and never
    // calls into the listener, so a busy listener is never killed for it.
    expect(probes.map((probe) => probe.name)).toEqual(["bluebubbles-proof:slugger"])
    expect(await probes[0]!.check()).toEqual({ ok: true })
  })

  it("skips BlueBubbles health probes when this machine is not attached", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listHealthProbes()).toEqual([])
  })

  it("fails a health check for an enabled sense whose process has crashed, until it is back", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", { version: 1, enabled: true, provider: "anthropic", senses: { a2a: { enabled: true } } })
    const crash = { name: "slugger:a2a", status: "crashed", errorReason: "agent exited unexpectedly" as string | null }
    const snapshots = [crash]
    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: { startAutoStartAgents: async () => undefined, stopAll: async () => undefined, listAgentSnapshots: () => snapshots },
    })

    const [probe] = manager.listHealthProbes()
    expect(probe!.name).toBe("process:slugger:a2a")
    // The process manager is already retrying it, so the health monitor only reports it.
    expect(probe!.managedName).toBeUndefined()
    expect(await probe!.check()).toEqual({ ok: false, detail: "agent exited unexpectedly" })
    crash.errorReason = null
    expect(await manager.listHealthProbes()[0]!.check()).toEqual({ ok: false, detail: "slugger:a2a is not running" })

    crash.status = "running"
    expect(manager.listHealthProbes()).toEqual([])
  })

  it("uses configured details, ignores malformed snapshot ids, and marks non-running daemon senses as error", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheRuntimeConfig("slugger", {
      teams: {
        clientId: "cid",
        clientSecret: "secret",
        tenantId: "tenant",
      },
      teamsChannel: {
        port: 5000,
      },
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: {
          mail_slugger_primary: "secret",
        },
      },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:teams", status: "crashed" },
          { name: "slugger:bluebubbles", status: "running" },
          { name: "slugger:cli", status: "running" },
          { name: "bad-format", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({ sense: "teams", status: "error", detail: ":5000" }),
      expect.objectContaining({ sense: "bluebubbles", status: "running", detail: ":18888 /hooks/bb" }),
      expect.objectContaining({ sense: "mail", status: "ready", detail: "slugger@ouro.bot" }),
      expect.objectContaining({ sense: "voice", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("runs the Shepherd sense from this machine's socket auth and names the human repair when it is missing", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const agentJson = { version: 1, enabled: true, provider: "anthropic", senses: { cli: { enabled: true }, shepherd: { enabled: true } }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] } }
    for (const agent of ["ready", "halfset", "absent"]) writeAgentJson(bundlesRoot, agent, agentJson)
    await cacheMachineRuntimeConfig("ready", { cmux: { socketCapability: "v1.a.b" } })
    await cacheMachineRuntimeConfig("halfset", { cmux: { socketPath: "/s.sock" } })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["ready", "halfset", "absent"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [{ name: "ready:shepherd", status: "running" }, { name: "absent:shepherd", status: "stopped" }],
      },
    })

    const rows = manager.listSenseRows().filter((row) => row.sense === "shepherd")
    expect(rows).toEqual([
      expect.objectContaining({ agent: "ready", status: "running", detail: "cmux socket auth: capability" }),
      expect.objectContaining({ agent: "halfset", status: "needs_config", detail: "missing cmux.socketCapability" }),
      expect.objectContaining({ agent: "absent", status: "not_attached" }),
    ])
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("runs the app-sessions sense on every machine, showing its last snapshot in the row", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", { version: 1, enabled: true, provider: "anthropic", senses: { cli: { enabled: true }, "app-sessions": { enabled: true } }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] } })
    let processManagerOptions: any
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) { processManagerOptions = options }
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [{ name: "slugger:app-sessions", status: "running" }])
      },
    }))
    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const { writeSnapshot } = await import("../../../senses/app-sessions/store")
    const manager = new DaemonSenseManager({ agents: ["slugger"], bundlesRoot })
    expect(processManagerOptions.agents.map((entry: { name: string; entry: string }) => [entry.name, entry.entry])).toEqual([["slugger:app-sessions", "senses/app-sessions-entry.js"]])
    expect(await processManagerOptions.configCheck("slugger:app-sessions")).toEqual({ ok: true })
    expect(manager.listSenseRows().find((entry) => entry.sense === "app-sessions")).toEqual(expect.objectContaining({ status: "running", detail: "no snapshot yet" }))
    writeSnapshot(path.join(bundlesRoot, "slugger.ouro"), { at: new Date().toISOString(), appRunning: true, counts: { working: 1, idle: 2, waiting: 0, stuck: 0 }, sessions: [], stuck: [] })
    expect(manager.listSenseRows().find((entry) => entry.sense === "app-sessions")!.detail).toMatch(/^1 working, 0 waiting, 0 stuck, 2 idle, as of /)
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("lists the sessions waiting on the owner under the app-sessions row", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", { version: 1, enabled: true, provider: "anthropic", senses: { cli: { enabled: true }, "app-sessions": { enabled: true } }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] } })
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({ agents: ["slugger"], bundlesRoot })
    const row = () => manager.listSenseRows().find((entry) => entry.sense === "app-sessions")!
    expect(row().lines).toBeUndefined()
    const now = Date.now()
    const { writeSnapshot } = await import("../../../senses/app-sessions/store")
    writeSnapshot(path.join(bundlesRoot, "slugger.ouro"), {
      at: new Date(now).toISOString(), appRunning: true, counts: { working: 0, idle: 0, waiting: 1, stuck: 0 }, sessions: [], stuck: [],
      waitingPrompts: [{ session: "1a2b3c4d-0000", name: "Babysitter", requestId: "r1", what: "run a shell command", since: now - 5 * 60_000 }],
    })
    expect(row().lines).toEqual(["waiting on you: 1a2b3c4d (Babysitter) for 5 min: run a shell command"])
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("ignores wake runners in agent.json, which Shepherd delivers now, and flags a retired issueDrains list", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const agentJson = (appSessions: unknown) => ({ version: 1, enabled: true, provider: "anthropic", senses: { cli: { enabled: true }, "app-sessions": appSessions }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] } })
    writeAgentJson(bundlesRoot, "slugger", agentJson({ enabled: true, wakeRunners: [{ name: "drains", command: ["node", "drains.js", "poll"] }] }))
    writeAgentJson(bundlesRoot, "badger", agentJson({ enabled: true, digest: "nope" }))
    writeAgentJson(bundlesRoot, "ferret", agentJson({ enabled: true, issueDrains: [{ repo: "a/b", session: "s" }] }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({ agents: ["slugger", "badger", "ferret"], bundlesRoot })
    const row = (agent: string) => manager.listSenseRows().find((entry) => entry.agent === agent && entry.sense === "app-sessions")!
    expect(row("slugger").lines).toBeUndefined()
    expect(row("badger").lines).toBeUndefined()
    expect(row("ferret").lines).toEqual([expect.stringContaining("issueDrains in agent.json is retired and no longer polled")])
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("reports Shepherd as blocked when the machine vault item cannot be read", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", { version: 1, enabled: true, provider: "anthropic", senses: { cli: { enabled: true }, shepherd: { enabled: true } }, phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] } })
    vi.doMock("../../../heart/runtime-credentials", async (importOriginal) => ({
      ...await importOriginal<typeof import("../../../heart/runtime-credentials")>(),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: false, reason: "unavailable", itemPath: "vault:slugger:runtime/machines/m/config", error: "vault locked" })),
    }))
    let processManagerOptions: any
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) { processManagerOptions = options }
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({ agents: ["slugger"], bundlesRoot })
    const row = manager.listSenseRows().find((entry) => entry.sense === "shepherd")
    expect(row).toEqual(expect.objectContaining({ status: "needs_config" }))
    expect(row!.detail).toContain("vault locked")
    expect(processManagerOptions.agents.map((entry: { name: string; entry: string }) => [entry.name, entry.entry])).toEqual([["slugger:shepherd", "senses/shepherd-entry.js"]])
    const check = await processManagerOptions.configCheck("slugger:shepherd")
    expect(check).toMatchObject({ ok: false, skip: true })
    expect(check.fix).toContain("in a cmux terminal run 'ouro vault config set --agent slugger --scope machine --key cmux.socketCapability")
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("reports voice as running when ElevenLabs and local Whisper.cpp settings are configured", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        voice: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheRuntimeConfig("slugger", {
      integrations: {
        elevenLabsApiKey: "eleven-key",
        elevenLabsVoiceId: "voice_123",
      },
    })
    await cacheMachineRuntimeConfig("slugger", {
      voice: {
        whisperCliPath: "/opt/whisper.cpp/main",
        whisperModelPath: "/models/ggml-base.en.bin",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:voice", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({ sense: "teams", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "bluebubbles", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "mail", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "voice", status: "running", detail: "local Whisper.cpp STT + ElevenLabs TTS" }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("reports when the managed Twilio phone transport is attached to voice", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        voice: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheRuntimeConfig("slugger", {
      integrations: {
        elevenLabsApiKey: "eleven-key",
        elevenLabsVoiceId: "voice_123",
      },
    })
    await cacheMachineRuntimeConfig("slugger", {
      voice: {
        whisperCliPath: "/opt/whisper.cpp/main",
        whisperModelPath: "/models/ggml-base.en.bin",
        twilioPublicUrl: "https://voice.example.test",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:voice", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toContainEqual(
      expect.objectContaining({
        sense: "voice",
        status: "running",
        detail: "local Whisper.cpp STT + ElevenLabs TTS; Twilio phone transport attached",
      }),
    )
  })

  it("reports OpenAI Realtime as the configured Twilio phone voice engine", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        voice: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheRuntimeConfig("slugger", {
      integrations: {
        openaiApiKey: "openai-key",
      },
    })
    await cacheMachineRuntimeConfig("slugger", {
      voice: {
        twilioPublicUrl: "https://voice.example.test",
        twilioTransportMode: "media-stream",
        twilioConversationEngine: "openai-realtime",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:voice", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toContainEqual(
      expect.objectContaining({
        sense: "voice",
        status: "running",
        detail: "OpenAI Realtime speech-to-speech; Twilio phone transport attached",
      }),
    )
  })

  it("reports OpenAI SIP as the configured Twilio phone voice engine", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        voice: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheRuntimeConfig("slugger", {
      integrations: {
        openaiApiKey: "openai-key",
      },
      voice: {
        openaiSipProjectId: "proj_test",
        openaiSipWebhookSecret: "whsec_test",
      },
    })
    await cacheMachineRuntimeConfig("slugger", {
      voice: {
        twilioPublicUrl: "https://voice.example.test",
        twilioConversationEngine: "openai-sip",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:voice", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toContainEqual(
      expect.objectContaining({
        sense: "voice",
        status: "running",
        detail: "OpenAI Realtime SIP speech-to-speech; Twilio phone transport attached",
      }),
    )
  })

  it("reports voice setup gaps from portable and machine runtime config separately", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        voice: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheRuntimeConfig("slugger", {
      integrations: {
        elevenLabsApiKey: "eleven-key",
        elevenLabsVoiceId: "voice_123",
      },
    })
    await cacheMachineRuntimeConfig("slugger", {
      voice: {
        whisperCliPath: "/opt/whisper.cpp/main",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "voice")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "missing voice.whisperModelPath",
      }),
    )
  })

  it("reports voice portable runtime trouble after the local Whisper.cpp attachment exists", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        voice: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      voice: {
        whisperCliPath: "/opt/whisper.cpp/main",
        whisperModelPath: "/models/ggml-base.en.bin",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "voice")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "missing vault runtime/config (slugger)",
      }),
    )
  })

  it("reports voice machine runtime trouble after the portable ElevenLabs credential exists", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        voice: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => ({
        ok: true,
        itemPath: "vault:slugger:runtime/config",
        revision: "runtime_voice",
        updatedAt: "2026-05-07T08:00:00.000Z",
        config: {
          integrations: {
            elevenLabsApiKey: "eleven-key",
            elevenLabsVoiceId: "voice_123",
          },
        },
      }),
      readMachineRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "unavailable",
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        error: "machine runtime config is malformed",
      }),
      refreshRuntimeCredentialConfig: vi.fn(),
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "voice")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "vault runtime/machines/machine_test/config unavailable (machine runtime config is malformed)",
      }),
    )
  })

  it("surfaces upstream BlueBubbles runtime failures even when the listener process is still running", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "error",
        detail: "upstream unreachable: connect ECONNREFUSED http://localhost:1234",
        lastCheckedAt: freshCheckedAt,
        pendingRecoveryCount: 2,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "error",
        detail: expect.stringContaining("upstream unreachable"),
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("keeps BlueBubbles marked running when runtime state reports the upstream as healthy", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        lastCheckedAt: freshCheckedAt,
        pendingRecoveryCount: 0,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "running",
        detail: ":18888 /hooks/bb",
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it.each([
    ["blocked", "error"],
    ["blocked without a detail", "error"],
    ["ok", "running"],
    ["blocked while the upstream is down", "error"],
  ] as const)("shows BlueBubbles as an error while its sends are recorded as blocked, though the upstream answers (send health %s)", async (sendStatus, rowStatus) => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: { serverUrl: "http://localhost:1234", password: "pw" },
      bluebubblesChannel: { port: 18888, webhookPath: "/hooks/bb" },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    const upstreamDown = sendStatus === "blocked while the upstream is down"
    fs.writeFileSync(path.join(runtimeDir, "runtime.json"), JSON.stringify({
      upstreamStatus: upstreamDown ? "error" : "ok", detail: upstreamDown ? "connect ECONNREFUSED" : "upstream reachable", lastCheckedAt: new Date().toISOString(), pendingRecoveryCount: 0,
    }))
    const sentDetail = "BlueBubbles could not send: macOS has not allowed BlueBubbles to control Messages"
    let blockedDetail = "BlueBubbles sends are failing"
    if (sendStatus === "blocked without a detail") {
      fs.writeFileSync(path.join(runtimeDir, "send-health.json"), JSON.stringify({ status: "blocked", code: "host_automation_denied" }))
    } else {
      // Written by the sense's own recorder, so the path and shape the daemon reads are the ones a send writes.
      const { recordBlueBubblesSendBlocked, recordBlueBubblesSendDelivered } = await import("../../../senses/bluebubbles/send-health")
      const agentRoot = path.join(bundlesRoot, "slugger.ouro")
      recordBlueBubblesSendBlocked("slugger", { code: "host_automation_denied", detail: sentDetail }, agentRoot, () => Date.parse("2026-11-23T03:47:23.000Z"))
      if (sendStatus === "ok") recordBlueBubblesSendDelivered("slugger", "apple-script", agentRoot)
      blockedDetail = `${sentDetail} (failing since 2026-11-23T03:47:23.000Z)`
    }

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [{ name: "slugger:bluebubbles", status: "running" }],
      },
    })

    const row = manager.listSenseRows().find((entry) => entry.sense === "bluebubbles")
    expect(row).toMatchObject({ status: rowStatus })
    if (upstreamDown) {
      // An unreachable BlueBubbles is the more basic failure, and explains failing sends.
      expect(row).toMatchObject({ detail: "connect ECONNREFUSED", failureLayer: "upstream" })
    } else if (sendStatus !== "ok") {
      expect(row).toMatchObject({
        detail: blockedDetail,
        lastFailure: blockedDetail,
        failureLayer: "send",
        recoveryAction: "fix what the detail names on the BlueBubbles host; sends are still tried, and the next one that goes through clears this",
      })
    } else {
      expect(row).toMatchObject({ detail: ":18888 /hooks/bb" })
      expect(row?.failureLayer).toBeUndefined()
    }
  })

  it("marks BlueBubbles unhealthy when fresh healthy runtime state has no running listener snapshot", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        lastCheckedAt: freshCheckedAt,
        pendingRecoveryCount: 0,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "error",
        detail: "BlueBubbles listener is not running",
        recoveryAction: "daemon process manager will restart the BlueBubbles listener after an unsolicited exit",
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("marks BlueBubbles unhealthy when fresh runtime state has pending recovery", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "upstream reachable but iMessage is not caught up; 3 recovery item(s) queued",
        lastCheckedAt: freshCheckedAt,
        pendingRecoveryCount: 3,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "error",
        detail: "upstream reachable but iMessage is not caught up; 3 recovery item(s) queued",
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("surfaces BlueBubbles proof metadata and oldest pending recovery age", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    const oldestPendingAt = new Date(Date.now() - 120_000).toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "upstream reachable but iMessage is not caught up; 1 recovery item(s) queued",
        lastCheckedAt: freshCheckedAt,
        proofMethod: "bluebubbles.checkHealth",
        pendingRecoveryCount: 1,
        failedRecoveryCount: 0,
        oldestPendingRecoveryAt: oldestPendingAt,
        oldestPendingRecoveryAgeMs: 120_000,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "bluebubbles")).toEqual(
      expect.objectContaining({
        status: "error",
        proofMethod: "bluebubbles.checkHealth",
        lastProofAt: freshCheckedAt,
        oldestPendingRecoveryAt: oldestPendingAt,
        oldestPendingRecoveryAgeMs: 120_000,
        pendingRecoveryCount: 1,
        recoveryAction: "queued recovery will retry; inspect BlueBubbles inbound/recovery sidecar logs if age keeps growing",
      }),
    )
  })

  describe("a turn that stops moving on another sense", () => {
    async function a2aManager(snapshot: { status: string; startedAt?: string | null; pid?: number | null }) {
      const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-turn-watch-"))
      writeAgentJson(bundlesRoot, "slugger", {
        version: 1,
        enabled: true,
        provider: "anthropic",
        senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: false }, voice: { enabled: false }, a2a: { enabled: true } },
        phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
      })
      await cacheMachineRuntimeConfig("slugger", { a2a: { port: 19998 } })
      const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
      const manager = new DaemonSenseManager({
        agents: ["slugger"],
        bundlesRoot,
        processManager: {
          startAutoStartAgents: async () => undefined,
          stopAll: async () => undefined,
          listAgentSnapshots: () => [{ name: "slugger:a2a", pid: process.pid, ...snapshot }],
        },
      })
      const turnsDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "a2a", "turns-in-flight")
      fs.mkdirSync(turnsDir, { recursive: true })
      const writeTurn = (startedAgoMs: number, quietForMs: number, name = `${process.pid}-1.json`, pid = process.pid) => fs.writeFileSync(path.join(turnsDir, name), JSON.stringify({
        pid,
        sessionKey: "peer",
        startedAt: new Date(Date.now() - startedAgoMs).toISOString(),
        lastProgressAt: new Date(Date.now() - quietForMs).toISOString(),
        toolsRunning: 0,
      }))
      return { manager, writeTurn }
    }
    const row = (manager: { listSenseRows(): Array<{ sense: string }> }) => manager.listSenseRows().find((entry) => entry.sense === "a2a")

    it("shows the sense as an error once a turn has gone quiet for five minutes", async () => {
      const { manager, writeTurn } = await a2aManager({ status: "running", startedAt: new Date(Date.now() - 3_600_000).toISOString() })
      writeTurn(10 * 60_000, 6 * 60_000)
      expect(row(manager)).toEqual(expect.objectContaining({
        status: "error",
        failureLayer: "live_turn_stall",
        activeTurnCount: 1,
        stalledTurnCount: 1,
        oldestActiveTurnAgeMs: expect.any(Number),
        detail: "1 turn has recorded no progress for 6m",
        lastFailure: "1 turn has recorded no progress for 6m",
        recoveryAction: "look in the sense's log for the turn's last step; restarting the sense ends the turn",
      }))
    })

    it("says when the stalled turn runs outside the sense's worker, where a restart won't end it", async () => {
      const { manager, writeTurn } = await a2aManager({ status: "running", startedAt: null, pid: 4242 })
      writeTurn(10 * 60_000, 6 * 60_000)
      expect(row(manager)).toEqual(expect.objectContaining({
        status: "error",
        recoveryAction: `look in the sense's log for the turn's last step; the turn in process ${process.pid} runs outside the sense's worker and ends only with that process`,
      }))
    })

    it("names both remedies when stalled turns sit in the worker and outside it", async () => {
      const { manager, writeTurn } = await a2aManager({ status: "running", startedAt: null, pid: process.ppid })
      writeTurn(10 * 60_000, 6 * 60_000, "in-worker.json", process.ppid)
      writeTurn(10 * 60_000, 6 * 60_000, "outside.json")
      expect(row(manager)).toEqual(expect.objectContaining({
        stalledTurnCount: 2,
        recoveryAction: `look in the sense's log for the turn's last step; restarting the sense ends the worker's turn; the turn in process ${process.pid} runs outside the sense's worker and ends only with that process`,
      }))
    })

    it("doesn't guess where the turn runs when the worker's pid is unknown", async () => {
      const { manager, writeTurn } = await a2aManager({ status: "running", startedAt: null, pid: null })
      writeTurn(10 * 60_000, 6 * 60_000)
      expect(row(manager)).toEqual(expect.objectContaining({
        recoveryAction: `look in the sense's log for the turn's last step; the turn runs in process ${process.pid}; if that is the sense's worker, restarting the sense ends it`,
      }))
    })

    it("shows a turn that is still moving without calling the sense broken", async () => {
      const { manager, writeTurn } = await a2aManager({ status: "running", startedAt: new Date(Date.now() - 3_600_000).toISOString() })
      writeTurn(10 * 60_000, 60_000)
      const current = row(manager)
      expect(current).toEqual(expect.objectContaining({ status: "running", activeTurnCount: 1, stalledTurnCount: 0, detail: ":19998 /a2a" }))
      expect(current).not.toHaveProperty("failureLayer")
    })

    it("ignores turns while the sense isn't running, and turns left from before its process started", async () => {
      const stopped = await a2aManager({ status: "stopped" })
      stopped.writeTurn(10 * 60_000, 6 * 60_000)
      expect(row(stopped.manager)).not.toHaveProperty("stalledTurnCount")
      const restarted = await a2aManager({ status: "running", startedAt: new Date(Date.now() - 60_000).toISOString() })
      restarted.writeTurn(10 * 60_000, 6 * 60_000)
      expect(row(restarted.manager)).toEqual(expect.objectContaining({ status: "running" }))
      expect(row(restarted.manager)).not.toHaveProperty("stalledTurnCount")
    })

    it("counts every turn when the process start time is unknown", async () => {
      const { manager, writeTurn } = await a2aManager({ status: "running", startedAt: null })
      writeTurn(10 * 60_000, 6 * 60_000)
      writeTurn(20 * 60_000, 12 * 60_000, `${process.pid}-2.json`)
      expect(row(manager)).toEqual(expect.objectContaining({ status: "error", stalledTurnCount: 2, detail: "2 turns have recorded no progress for 12m" }))
    })
  })

  it("marks BlueBubbles unhealthy when a fresh runtime state reports a stalled live turn", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    const oldestActiveTurnStartedAt = new Date(Date.now() - 180_000).toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "iMessage live turn appears stalled; 1 active turn(s) older than 90000ms",
        lastCheckedAt: freshCheckedAt,
        proofMethod: "bluebubbles.checkHealth",
        pendingRecoveryCount: 0,
        failedRecoveryCount: 0,
        activeTurnCount: 1,
        stalledTurnCount: 1,
        oldestActiveTurnStartedAt,
        oldestActiveTurnAgeMs: 180_000,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "bluebubbles")).toEqual(
      expect.objectContaining({
        status: "error",
        failureLayer: "live_turn_stall",
        activeTurnCount: 1,
        stalledTurnCount: 1,
        oldestActiveTurnStartedAt,
        oldestActiveTurnAgeMs: 180_000,
      }),
    )
  })

  it("keeps BlueBubbles running while surfacing quarantined recovery failures", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "2 message(s) unrecoverable this cycle; upstream ok",
        lastCheckedAt: freshCheckedAt,
        pendingRecoveryCount: 0,
        failedRecoveryCount: 2,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "running",
        detail: "2 message(s) unrecoverable this cycle; upstream ok",
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("marks BlueBubbles unhealthy when fresh healthy runtime state has a crashed listener snapshot", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
        lastCheckedAt: freshCheckedAt,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "crashed" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "error",
        detail: "BlueBubbles listener is not running",
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("ignores healthy BlueBubbles runtime state when it lacks a freshness timestamp", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        pendingRecoveryCount: 0,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "crashed" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "error",
        detail: ":18888 /hooks/bb",
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("ignores healthy BlueBubbles runtime state when its freshness timestamp is invalid", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        lastCheckedAt: "not-a-timestamp",
        pendingRecoveryCount: 0,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "crashed" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "error",
        detail: ":18888 /hooks/bb",
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("falls back to the BlueBubbles process snapshot when runtime state is fresh but inconclusive", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    const freshCheckedAt = new Date().toISOString()
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      bluebubblesChannel: {
        port: 18888,
        webhookPath: "/hooks/bb",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "maybe",
        detail: "startup health probe pending",
        lastCheckedAt: freshCheckedAt,
        pendingRecoveryCount: 0,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "running" },
        ],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive", detail: "local interactive terminal" }),
      expect.objectContaining({
        sense: "teams",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "bluebubbles",
        status: "running",
        detail: ":18888 /hooks/bb",
      }),
      expect.objectContaining({
        sense: "mail",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({
        sense: "voice",
        status: "disabled",
        detail: "not enabled in agent.json",
      }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("builds managed sense processes from enabled configured senses when no process manager is injected", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
        mail: { enabled: true },
        telegram: { enabled: true },
        a2a: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    writeAgentJson(bundlesRoot, "ouroboros", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: false },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheRuntimeConfig("slugger", {
      teams: {
        clientId: "cid",
        clientSecret: "secret",
        tenantId: "tenant",
      },
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: {
          mail_slugger_primary: "secret",
        },
      },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      a2a: {
        host: "127.0.0.1",
        port: 19991,
        path: "agent-a2a",
        publicUrl: "https://agent.example",
      },
      unraidGraphqlUrl: "http://sanctuary/graphql",
      unraidReadApiKey: "read-key",
      unraidWriteApiKey: "write-key",
    })
    await cacheProviderCredentials("slugger")

    const processManagerCtor = vi.fn()

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })

    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger", "ouroboros"],
    })

    expect(processManagerCtor).toHaveBeenCalledWith(
      expect.objectContaining({
        agents: [
          expect.objectContaining({ name: "slugger:teams", agentArg: "slugger", entry: "senses/teams-entry.js" }),
          expect.objectContaining({ name: "slugger:bluebubbles", agentArg: "slugger", entry: "senses/bluebubbles/entry.js" }),
          expect.objectContaining({ name: "slugger:mail", agentArg: "slugger", entry: "senses/mail-entry.js" }),
          expect.objectContaining({
            name: "slugger:a2a",
            agentArg: "slugger",
            entry: "senses/a2a-entry.js",
            args: ["--port", "19991", "--host", "127.0.0.1", "--path", "/agent-a2a", "--base-url", "https://agent.example"],
          }),
          expect.objectContaining({ name: "slugger:telegram", agentArg: "slugger", entry: "senses/telegram-entry.js" }),
        ],
      }),
    )
    const bluebubblesAgent = (processManagerCtor.mock.calls[0]?.[0] as {
      agents: Array<{ name: string; getRuntimeCredentialBootstrap?: () => unknown }>
    }).agents.find((agent) => agent.name === "slugger:bluebubbles")
    const telegramAgent = (processManagerCtor.mock.calls[0]?.[0] as {
      agents: Array<{ name: string; getRuntimeCredentialBootstrap?: () => unknown }>
    }).agents.find((agent) => agent.name === "slugger:telegram")
    const teamsAgent = (processManagerCtor.mock.calls[0]?.[0] as {
      agents: Array<{ name: string; getRuntimeCredentialBootstrap?: () => unknown }>
    }).agents.find((agent) => agent.name === "slugger:teams")
    const mailAgent = (processManagerCtor.mock.calls[0]?.[0] as {
      agents: Array<{ name: string; getRuntimeCredentialBootstrap?: () => unknown }>
    }).agents.find((agent) => agent.name === "slugger:mail")
    expect(bluebubblesAgent?.getRuntimeCredentialBootstrap?.()).toEqual({
      agentName: "slugger",
      runtimeConfig: {
        teams: {
          clientId: "cid",
          clientSecret: "secret",
          tenantId: "tenant",
        },
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: {
            mail_slugger_primary: "secret",
          },
        },
      },
      machineRuntimeConfig: {
        bluebubbles: {
          serverUrl: "http://localhost:1234",
          password: "pw",
        },
        a2a: {
          host: "127.0.0.1",
          port: 19991,
          path: "agent-a2a",
          publicUrl: "https://agent.example",
        },
        unraidGraphqlUrl: "http://sanctuary/graphql",
        unraidReadApiKey: "read-key",
        unraidWriteApiKey: "write-key",
      },
      machineId: expect.stringMatching(/^machine_/),
      providerCredentialRecords: [
        expect.objectContaining({
          provider: "openai-codex",
          credentials: { oauthAccessToken: "codex-token" },
          config: {},
          provenance: expect.objectContaining({ source: "auth-flow" }),
        }),
      ],
    })
    expect(telegramAgent?.getRuntimeCredentialBootstrap?.()).toEqual(expect.objectContaining({
      machineRuntimeConfig: expect.objectContaining({
        unraidGraphqlUrl: "http://sanctuary/graphql",
        unraidReadApiKey: "read-key",
        unraidWriteApiKey: "write-key",
      }),
      machineId: expect.stringMatching(/^machine_/),
    }))
    // Chat-turn tools use the same machine attachment as standalone senses.
    expect(teamsAgent?.getRuntimeCredentialBootstrap?.()).toEqual(bluebubblesAgent?.getRuntimeCredentialBootstrap?.())
    expect(mailAgent?.getRuntimeCredentialBootstrap?.()).toEqual(bluebubblesAgent?.getRuntimeCredentialBootstrap?.())
    expect(manager.listSenseRows().find((row) => row.agent === "ouroboros" && row.sense === "teams")).toEqual(
      expect.objectContaining({ status: "disabled" }),
    )
  })

  it("returns no runtime credential bootstrap when no cached config is available", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const processManagerCtor = vi.fn()

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    new DaemonSenseManager({
      agents: ["slugger"],
    })

    const mailAgent = (processManagerCtor.mock.calls[0]?.[0] as {
      agents: Array<{ name: string; getRuntimeCredentialBootstrap?: () => unknown }>
    }).agents.find((agent) => agent.name === "slugger:mail")
    expect(mailAgent?.getRuntimeCredentialBootstrap?.()).toBeNull()
    // A vault-confirmed absence is worth sending: the sense needn't ask the vault again.
    const runtimeCredentials = await import("../../../heart/runtime-credentials")
    runtimeCredentials.applyRuntimeCredentialBootstrapMessage({ type: "ouro.runtimeCredentialBootstrap", agentName: "slugger", absent: ["runtimeConfig"] })
    expect(mailAgent?.getRuntimeCredentialBootstrap?.()).toMatchObject({ agentName: "slugger", absent: ["runtimeConfig"] })
    runtimeCredentials.resetRuntimeCredentialConfigCache()
  })

  it("uses cached runtime config for default sense checks, refreshes in the background, and returns sense-specific repair hints", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
        mail: { enabled: true },
        voice: { enabled: true },
        telegram: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    let runtimeConfig: Record<string, unknown> = {
      teams: {
        clientId: "cid",
        clientSecret: "secret",
        tenantId: "tenant",
      },
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        privateKeys: {
          mail_slugger_primary: "secret",
        },
      },
      integrations: {
        elevenLabsApiKey: "eleven-key",
        elevenLabsVoiceId: "voice_123",
      },
      telegramBotToken: "123456:private-bot-token",
      telegramAuthorizedUserId: "424242",
      telegramAuthorizedChatId: "424242",
    }
    let machineRuntimeConfig: Record<string, unknown> | null = {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
        password: "pw",
      },
      voice: {
        whisperCliPath: "/opt/whisper.cpp/main",
        whisperModelPath: "/models/ggml-base.en.bin",
      },
    }

    const processManagerCtor = vi.fn()

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })

    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))

    const refreshRuntimeCredentialConfig = vi.fn(async (agentName: string) => ({
      ok: true,
      itemPath: `vault:${agentName}:runtime/config`,
      config: runtimeConfig,
      revision: "runtime_test",
      updatedAt: new Date(0).toISOString(),
    }))
    const refreshMachineRuntimeCredentialConfig = vi.fn(async (agentName: string) => machineRuntimeConfig
      ? {
          ok: true,
          itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
          config: machineRuntimeConfig,
          revision: "runtime_machine_test",
          updatedAt: new Date(0).toISOString(),
        }
      : {
          ok: false,
          reason: "missing",
          itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
          error: "missing",
        })

    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: (agentName: string) => ({
        ok: true,
        itemPath: `vault:${agentName}:runtime/config`,
        config: runtimeConfig,
        revision: "runtime_test",
        updatedAt: new Date(0).toISOString(),
      }),
      refreshRuntimeCredentialConfig,
      readMachineRuntimeCredentialConfig: (agentName: string) => machineRuntimeConfig
        ? {
            ok: true,
            itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
            config: machineRuntimeConfig,
            revision: "runtime_machine_test",
            updatedAt: new Date(0).toISOString(),
          }
        : {
            ok: false,
            reason: "missing",
            itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
            error: "missing",
          },
      refreshMachineRuntimeCredentialConfig,
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    new DaemonSenseManager({
      agents: ["slugger"],
    })

    const options = processManagerCtor.mock.calls[0]?.[0] as {
      configCheck: (name: string) => Promise<{ ok: boolean; error?: string; fix?: string; skip?: boolean }>
    }

    await expect(options.configCheck("bad-format")).resolves.toEqual({ ok: true })
    await expect(options.configCheck("missing:teams")).resolves.toEqual({ ok: true })
    await expect(options.configCheck("slugger:teams")).resolves.toEqual({ ok: true })
    await expect(options.configCheck("slugger:mail")).resolves.toEqual({ ok: true })
    await expect(options.configCheck("slugger:voice")).resolves.toEqual({ ok: true })
    await expect(options.configCheck("slugger:telegram")).resolves.toEqual({ ok: true })

    runtimeConfig = {
    }
    const missingTeams = await options.configCheck("slugger:teams")
    expect(missingTeams).toEqual({
      ok: false,
      skip: true,
      error: "teams is enabled for slugger but runtime credentials are not ready: missing teams.clientId/teams.clientSecret/teams.tenantId",
      fix: "Run 'ouro vault config set --agent slugger --key teams.clientId', teams.clientSecret, and teams.tenantId; then run 'ouro up' again.",
    })
    const missingMail = await options.configCheck("slugger:mail")
    expect(missingMail).toEqual({
      ok: false,
      skip: true,
      error: "mail is enabled for slugger but runtime credentials are not ready: missing mailroom.mailboxAddress/mailroom.privateKeys",
      fix: "Agent-runnable: provision Mailroom access with 'ouro connect mail --agent slugger', then restart with 'ouro up'.",
    })
    const missingTelegram = await options.configCheck("slugger:telegram")
    expect(missingTelegram).toEqual({
      ok: false,
      skip: true,
      error: "telegram is enabled for slugger but runtime credentials are not ready: missing runtime/config: telegramBotToken, telegramAuthorizedUserId, telegramAuthorizedChatId",
      fix: "Agent-runnable: store Telegram bot/user/chat coordinates with 'ouro connect telegram --agent slugger', then restart with 'ouro up'.",
    })
    await vi.waitFor(() => {
      expect(refreshRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", { preserveCachedOnFailure: true })
    })

    runtimeConfig = {
      teams: {
        clientId: "cid",
        clientSecret: "secret",
        tenantId: "tenant",
      },
    }
    machineRuntimeConfig = null
    const missingBlueBubbles = await options.configCheck("slugger:bluebubbles")
    expect(missingBlueBubbles).toEqual({
      ok: false,
      skip: true,
      error: "bluebubbles is enabled for slugger but not attached on this machine",
    })

    machineRuntimeConfig = {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
      },
    }
    const incompleteBlueBubbles = await options.configCheck("slugger:bluebubbles")
    expect(incompleteBlueBubbles).toEqual({
      ok: false,
      skip: true,
      error: "bluebubbles is enabled for slugger but runtime credentials are not ready: missing bluebubbles.password",
      fix: "Run 'ouro connect bluebubbles --agent slugger' to attach BlueBubbles on this machine; then run 'ouro up' again.",
    })
    runtimeConfig = {
      integrations: {},
    }
    machineRuntimeConfig = {
      voice: {
        whisperCliPath: "/opt/whisper.cpp/main",
      },
    }
    const incompleteVoice = await options.configCheck("slugger:voice")
    expect(incompleteVoice).toEqual({
      ok: false,
      skip: true,
      error: "voice is enabled for slugger but runtime credentials are not ready: missing integrations.elevenLabsApiKey/integrations.elevenLabsVoiceId/voice.whisperModelPath",
      fix: "Agent-runnable: run 'ouro connect voice --agent slugger' for config guidance; use voice.twilioConversationEngine=openai-sip with voice.openaiRealtimeApiKey, voice.openaiSipProjectId, and voice.openaiSipWebhookSecret for preferred SIP phone voice; use openai-realtime for Media Streams fallback, or save ElevenLabs and local Whisper.cpp settings for cascade fallback; then run 'ouro up' again.",
    })
    await vi.waitFor(() => {
      expect(refreshMachineRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", expect.any(String), { preserveCachedOnFailure: true })
    })
  })

  it("retries skipped sense startup when background runtime refresh restores config", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const processManagerCtor = vi.fn()
    const startAgent = vi.fn(async () => undefined)
    const refreshedConfig = {
      ok: true as const,
      itemPath: "vault:slugger:runtime/config",
      config: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: {
            mail_slugger_primary: "secret",
          },
        },
      },
      revision: "runtime_test",
      updatedAt: new Date(0).toISOString(),
    }
    let resolveRefresh!: (value: typeof refreshedConfig) => void
    const refreshRuntimeCredentialConfig = vi.fn(() => new Promise<typeof refreshedConfig>((resolve) => {
      resolveRefresh = resolve
    }))

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        startAgent = startAgent
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/config`,
        error: "missing",
      }),
      readMachineRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
        error: "missing",
      }),
      refreshRuntimeCredentialConfig,
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    new DaemonSenseManager({
      agents: ["slugger"],
    })

    const options = processManagerCtor.mock.calls[0]?.[0] as {
      configCheck: (name: string) => Promise<{ ok: boolean; error?: string; fix?: string; skip?: boolean }>
    }

    await expect(options.configCheck("slugger:mail")).resolves.toMatchObject({ ok: false, skip: true })
    await expect(options.configCheck("slugger:mail")).resolves.toMatchObject({ ok: false, skip: true })
    expect(refreshRuntimeCredentialConfig).toHaveBeenCalledTimes(1)

    resolveRefresh(refreshedConfig)

    await vi.waitFor(() => {
      expect(startAgent).toHaveBeenCalledWith("slugger:mail")
    })
  })

  it("contains background runtime refresh failures for skipped sense startup", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const processManagerCtor = vi.fn()
    const emitNervesEvent = vi.fn()
    const refreshRuntimeCredentialConfig = vi.fn(async () => {
      throw new Error("vault offline")
    })

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })
    vi.doMock("../../../nerves/runtime", () => ({
      emitNervesEvent,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        startAgent = vi.fn(async () => undefined)
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/config`,
        error: "missing",
      }),
      readMachineRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
        error: "missing",
      }),
      refreshRuntimeCredentialConfig,
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    new DaemonSenseManager({
      agents: ["slugger"],
    })

    const options = processManagerCtor.mock.calls[0]?.[0] as {
      configCheck: (name: string) => Promise<{ ok: boolean; error?: string; fix?: string; skip?: boolean }>
    }

    await expect(options.configCheck("slugger:mail")).resolves.toMatchObject({ ok: false, skip: true })

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "channel.daemon_sense_autostart_error",
        message: "sense config refresh failed",
      }))
    })
  })

  it("contains sense start failures after a background runtime refresh restores config", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const processManagerCtor = vi.fn()
    const emitNervesEvent = vi.fn()
    const startAgent = vi.fn(async () => {
      throw new Error("start failed")
    })
    const refreshRuntimeCredentialConfig = vi.fn(async () => ({
      ok: true as const,
      itemPath: "vault:slugger:runtime/config",
      config: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: {
            mail_slugger_primary: "secret",
          },
        },
      },
      revision: "runtime_test",
      updatedAt: new Date(0).toISOString(),
    }))

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })
    vi.doMock("../../../nerves/runtime", () => ({
      emitNervesEvent,
    }))
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        startAgent = startAgent
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/config`,
        error: "missing",
      }),
      readMachineRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
        error: "missing",
      }),
      refreshRuntimeCredentialConfig,
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    new DaemonSenseManager({
      agents: ["slugger"],
    })

    const options = processManagerCtor.mock.calls[0]?.[0] as {
      configCheck: (name: string) => Promise<{ ok: boolean; error?: string; fix?: string; skip?: boolean }>
    }

    await expect(options.configCheck("slugger:mail")).resolves.toMatchObject({ ok: false, skip: true })

    await vi.waitFor(() => {
      expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "channel.daemon_sense_autostart_error",
        message: "sense autostart failed",
      }))
    })
  })

  it("does not wait for a slow runtime config refresh before skipping a sense startup", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-home-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const processManagerCtor = vi.fn()
    const refreshRuntimeCredentialConfig = vi.fn(() => new Promise(() => undefined))

    vi.doMock("os", async () => {
      const actual = await vi.importActual<typeof import("os")>("os")
      return {
        ...actual,
        homedir: () => homeRoot,
      }
    })
    vi.doMock("../../../heart/daemon/process-manager", () => ({
      DaemonProcessManager: class MockProcessManager {
        constructor(options: unknown) {
          processManagerCtor(options)
        }
        startAutoStartAgents = vi.fn(async () => undefined)
        stopAll = vi.fn(async () => undefined)
        listAgentSnapshots = vi.fn(() => [])
      },
    }))
    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/config`,
        error: "missing",
      }),
      readMachineRuntimeCredentialConfig: (agentName: string) => ({
        ok: false,
        reason: "missing",
        itemPath: `vault:${agentName}:runtime/machines/machine_test/config`,
        error: "missing",
      }),
      refreshRuntimeCredentialConfig,
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    new DaemonSenseManager({
      agents: ["slugger"],
      workerMaxOldSpaceMb: 160,
    })

    const options = processManagerCtor.mock.calls[0]?.[0] as {
      workerMaxOldSpaceMb?: number
      configCheck: (name: string) => Promise<{ ok: boolean; error?: string; fix?: string; skip?: boolean }>
    }
    expect(options.workerMaxOldSpaceMb).toBe(160)

    await expect(options.configCheck("slugger:mail")).resolves.toEqual({
      ok: false,
      skip: true,
      error: "mail is enabled for slugger but runtime credentials are not ready: missing vault runtime/config (slugger)",
      fix: "Agent-runnable: provision Mailroom access with 'ouro connect mail --agent slugger', then restart with 'ouro up'.",
    })
    expect(refreshRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", { preserveCachedOnFailure: true })
  })

  it("treats empty runtime/config objects as missing required config", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
        mail: { enabled: true },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheRuntimeConfig("slugger", {})

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "teams")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "missing teams.clientId/teams.clientSecret/teams.tenantId",
      }),
    )
    expect(manager.listSenseRows().find((row) => row.sense === "bluebubbles")).toEqual(
      expect.objectContaining({
        status: "not_attached",
        detail: "not attached on this machine",
      }),
    )
    expect(manager.listSenseRows().find((row) => row.sense === "mail")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "missing mailroom.mailboxAddress/mailroom.privateKeys",
      }),
    )
  })

  it("reports incomplete BlueBubbles machine attachments as needs_config", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
      },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "bluebubbles")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "missing bluebubbles.password",
      }),
    )
  })

  it("reports missing BlueBubbles config before stale proof or listener facts", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: {
        serverUrl: "http://localhost:1234",
      },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    fs.mkdirSync(runtimeDir, { recursive: true })
    fs.writeFileSync(
      path.join(runtimeDir, "runtime.json"),
      JSON.stringify({
        upstreamStatus: "error",
        detail: "old stale proof should not hide missing config",
        lastCheckedAt: "2026-01-01T00:00:00.000Z",
        proofMethod: "bluebubbles.checkHealth",
        pendingRecoveryCount: 2,
      }, null, 2) + "\n",
      "utf-8",
    )

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [
          { name: "slugger:bluebubbles", status: "crashed" },
        ],
      },
    })

    const row = manager.listSenseRows().find((entry) => entry.sense === "bluebubbles")
    expect(row).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "missing bluebubbles.password",
      }),
    )
    expect(row?.failureLayer).toBeUndefined()
    expect(row?.lastFailure).toBeUndefined()
    expect(row?.proofMethod).toBeUndefined()
  })

  it("reports unavailable BlueBubbles machine attachments distinctly from not_attached", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "missing",
        itemPath: "vault:slugger:runtime/config",
        error: "missing",
      }),
      readMachineRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "unavailable",
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        error: "machine vault locked",
      }),
      refreshRuntimeCredentialConfig: vi.fn(),
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "bluebubbles")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "vault runtime/machines/machine_test/config unavailable (vault locked; run 'ouro vault unlock --agent slugger' if you have the saved secret, or 'ouro vault replace --agent slugger' if none was saved)",
      }),
    )
  })

  it("falls back to runtime/config wording for unavailable runtime item paths without a vault prefix", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: false },
        bluebubbles: { enabled: true, hostUsername: os.userInfo().username },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "missing",
        itemPath: "runtime/config",
        error: "missing",
      }),
      readMachineRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "unavailable",
        itemPath: "runtime/machines/machine_test/config",
        error: "machine vault not ready",
      }),
      refreshRuntimeCredentialConfig: vi.fn(),
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "bluebubbles")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "vault runtime/config unavailable (machine vault not ready)",
      }),
    )
  })

  it("falls back to defaults when senses blocks are malformed", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: [],
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    writeAgentJson(bundlesRoot, "ouroboros", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: [],
        bluebubbles: { enabled: "yes" },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger", "ouroboros"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().filter((row) => row.agent === "slugger")).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive" }),
      expect.objectContaining({ sense: "teams", status: "disabled" }),
      expect.objectContaining({ sense: "bluebubbles", status: "disabled" }),
      expect.objectContaining({ sense: "mail", status: "disabled" }),
      expect.objectContaining({ sense: "voice", status: "disabled" }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
    expect(manager.listSenseRows().filter((row) => row.agent === "ouroboros")).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive" }),
      expect.objectContaining({ sense: "teams", status: "disabled" }),
      expect.objectContaining({ sense: "bluebubbles", status: "disabled" }),
      expect.objectContaining({ sense: "mail", status: "disabled" }),
      expect.objectContaining({ sense: "voice", status: "disabled" }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })

  it("handles missing runtime/config defensively", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: false },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "teams")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "missing vault runtime/config (slugger)",
      }),
    )
  })

  it("reports unavailable runtime/config distinctly from a missing runtime/config item", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: false },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "unavailable",
        itemPath: "vault:slugger:runtime/config",
        error: [
          "Ouro credential vault is locked on this machine for slugger.",
          "",
          "Vault: slugger@ouro.bot at https://vault.ouro.bot",
          "Run `ouro vault unlock --agent slugger` and enter the saved agent vault unlock secret.",
        ].join("\n"),
      }),
      readMachineRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "missing",
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        error: "missing",
      }),
      refreshRuntimeCredentialConfig: vi.fn(),
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "teams")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "vault runtime/config unavailable (vault locked; run 'ouro vault unlock --agent slugger' if you have the saved secret, or 'ouro vault replace --agent slugger' if none was saved)",
      }),
    )
  })

  it("keeps non-lock runtime/config errors compact in sense details", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: false },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "unavailable",
        itemPath: "vault:slugger:runtime/config",
        error: "runtime credential payload\nis malformed",
      }),
      readMachineRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "missing",
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        error: "missing",
      }),
      refreshRuntimeCredentialConfig: vi.fn(),
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "teams")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "vault runtime/config unavailable (runtime credential payload is malformed)",
      }),
    )
  })

  it("uses a stable placeholder when unavailable runtime/config errors are blank", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: {
        cli: { enabled: true },
        teams: { enabled: true },
        bluebubbles: { enabled: false },
      },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })

    vi.doMock("../../../heart/runtime-credentials", () => ({
      readRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "unavailable",
        itemPath: "vault:slugger:runtime/config",
        error: "  \n\t ",
      }),
      readMachineRuntimeCredentialConfig: () => ({
        ok: false,
        reason: "missing",
        itemPath: "vault:slugger:runtime/machines/machine_test/config",
        error: "missing",
      }),
      refreshRuntimeCredentialConfig: vi.fn(),
      refreshMachineRuntimeCredentialConfig: vi.fn(),
    }))

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows().find((row) => row.sense === "teams")).toEqual(
      expect.objectContaining({
        status: "needs_config",
        detail: "vault runtime/config unavailable (unavailable)",
      }),
    )
  })

  it("handles non-Error agent config read failures defensively", async () => {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-bundles-"))

    vi.doMock("fs", async () => {
      const actual = await vi.importActual<typeof import("fs")>("fs")
      return {
        ...actual,
        readFileSync: ((target: fs.PathOrFileDescriptor, encoding?: BufferEncoding) => {
          if (typeof target === "string" && target.endsWith(path.join("slugger.ouro", "agent.json"))) {
            throw "string-agent-read-failure"
          }
          return actual.readFileSync(target, encoding as BufferEncoding)
        }) as typeof fs.readFileSync,
      }
    })

    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [],
      },
    })

    expect(manager.listSenseRows()).toEqual([
      expect.objectContaining({ sense: "cli", status: "interactive" }),
      expect.objectContaining({ sense: "teams", status: "disabled" }),
      expect.objectContaining({ sense: "bluebubbles", status: "disabled" }),
      expect.objectContaining({ sense: "mail", status: "disabled" }),
      expect.objectContaining({ sense: "voice", status: "disabled" }),
      expect.objectContaining({ sense: "a2a", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "telegram", status: "disabled" }),
      expect.objectContaining({ sense: "workbench", status: "disabled", detail: "runtime-injected by Workbench app; no agent.json entry required" }),
      expect.objectContaining({ sense: "shepherd", status: "disabled", detail: "not enabled in agent.json" }),
      expect.objectContaining({ sense: "app-sessions", status: "disabled", detail: "not enabled in agent.json" }),
    ])
  })
})

describe("a BlueBubbles listener whose proof stops updating", () => {
  beforeEach(() => {
    for (const mocked of ["fs", "os", "../../../nerves/runtime", "../../../heart/runtime-credentials", "../../../heart/daemon/process-manager"]) vi.doUnmock(mocked)
    vi.resetModules()
  })

  const MINUTE = 60_000

  // The probe times a proof on the daemon's own clock, the one Node's timers run on, so `clock` stands for it here.
  async function proofWatch(options: { status?: string } = {}) {
    const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sense-manager-stale-proof-"))
    writeAgentJson(bundlesRoot, "slugger", {
      version: 1,
      enabled: true,
      provider: "anthropic",
      senses: { cli: { enabled: true }, bluebubbles: { enabled: true, hostUsername: os.userInfo().username } },
      phrases: { thinking: ["t"], tool: ["t"], followup: ["f"] },
    })
    await cacheMachineRuntimeConfig("slugger", {
      bluebubbles: { serverUrl: "http://localhost:1234", password: "pw" },
      bluebubblesChannel: { port: 18888, webhookPath: "/hooks/bb" },
    })
    const runtimeDir = path.join(bundlesRoot, "slugger.ouro", "state", "senses", "bluebubbles")
    const runtimePath = path.join(runtimeDir, "runtime.json")
    const writeProof = (fields: { checkedAgoMs?: number; heartbeatAgoMs?: number } | string): void => {
      fs.mkdirSync(runtimeDir, { recursive: true })
      fs.writeFileSync(runtimePath, typeof fields === "string" ? fields : JSON.stringify({
        upstreamStatus: "ok",
        detail: "upstream reachable",
        ...(fields.checkedAgoMs === undefined ? {} : { lastCheckedAt: new Date(Date.now() - fields.checkedAgoMs).toISOString() }),
        ...(fields.heartbeatAgoMs === undefined ? {} : { lastHeartbeatAt: new Date(Date.now() - fields.heartbeatAgoMs).toISOString() }),
        proofMethod: "bluebubbles.checkHealth",
        pendingRecoveryCount: 0,
      }))
    }
    const listener = { status: options.status ?? "running", pid: 4242, startedAt: new Date(Date.now() - 60 * MINUTE).toISOString() as string | null }
    const clock = { now: 1_000_000 }
    const { DaemonSenseManager } = await import("../../../heart/daemon/sense-manager")
    const manager = new DaemonSenseManager({
      agents: ["slugger"],
      bundlesRoot,
      monotonicNow: () => clock.now,
      processManager: {
        startAutoStartAgents: async () => undefined,
        stopAll: async () => undefined,
        listAgentSnapshots: () => [{ name: "slugger:bluebubbles", ...listener }],
      },
    })
    const probe = manager.listHealthProbes().find((candidate) => candidate.name === "bluebubbles-proof:slugger")!
    const checkAt = async (minutes: number) => {
      clock.now = 1_000_000 + minutes * MINUTE
      return probe.check()
    }
    return { manager, probe, writeProof, listener, checkAt, runtimePath }
  }

  it("reports a running listener with a stale proof as an error, with the proof's age", async () => {
    const { manager, writeProof } = await proofWatch()
    writeProof({ checkedAgoMs: 20 * MINUTE })
    const row = manager.listSenseRows().find((candidate) => candidate.sense === "bluebubbles")
    expect(row).toEqual(expect.objectContaining({
      status: "error",
      lastFailure: "BlueBubbles proof is stale",
      failureLayer: "proof_freshness",
      proofMethod: "bluebubbles.checkHealth",
      lastProofAt: expect.any(String),
      proofAgeMs: expect.any(Number),
    }))
    expect(row!.proofAgeMs!).toBeGreaterThanOrEqual(20 * MINUTE)
  })

  it("names the health check as the proof while it is fresh, though every write stamps a later heartbeat", async () => {
    const { manager, writeProof } = await proofWatch()
    writeProof({ checkedAgoMs: 20_000, heartbeatAgoMs: 1_000 })
    const row = manager.listSenseRows().find((candidate) => candidate.sense === "bluebubbles")
    expect(row).toEqual(expect.objectContaining({ status: "running", proofMethod: "bluebubbles.checkHealth" }))
    expect(row!.proofAgeMs!).toBeLessThan(20_000)
  })

  it("reports a listener as running while a slow sync keeps its heartbeat fresh", async () => {
    const { manager, writeProof } = await proofWatch()
    writeProof({ checkedAgoMs: 4 * MINUTE, heartbeatAgoMs: 10_000 })
    const row = manager.listSenseRows().find((candidate) => candidate.sense === "bluebubbles")
    expect(row).toEqual(expect.objectContaining({ status: "running", proofMethod: "bluebubbles.syncHeartbeat" }))
    expect(row!.proofAgeMs!).toBeLessThan(90_000)
  })

  it("restarts a listener once this daemon has watched its proof stay unchanged for ten minutes, and says why", async () => {
    const emitted = vi.fn()
    vi.resetModules()
    vi.doMock("../../../nerves/runtime", () => ({ emitNervesEvent: emitted }))
    const { probe, writeProof, checkAt } = await proofWatch()
    expect(probe.managedName).toBe("slugger:bluebubbles")
    writeProof({ checkedAgoMs: 30_000 })
    expect(await checkAt(0)).toEqual({ ok: true })
    expect(await checkAt(9)).toEqual({ ok: true })
    const outcome = await checkAt(10)
    expect(outcome.ok).toBe(false)
    expect(outcome.detail).toBe("BlueBubbles proof has not changed in 10m; restarting the listener")
    expect(emitted).toHaveBeenCalledWith(expect.objectContaining({
      level: "warn",
      event: "daemon.bluebubbles_stale_proof_restart",
      meta: expect.objectContaining({ agent: "slugger", stalledMs: 10 * MINUTE, lastProofAt: expect.any(String), restarts: 1, nextRestartAfterMs: 20 * MINUTE }),
    }))
    vi.doUnmock("../../../nerves/runtime")
    vi.resetModules()
  })

  it("leaves a listener alone after the Mac wakes, however old its proof reads by the wall clock", async () => {
    const { writeProof, checkAt } = await proofWatch()
    // Timers stop while the Mac sleeps, so the listener has not had its turn to write since waking.
    writeProof({ checkedAgoMs: 5 * 60 * MINUTE })
    expect(await checkAt(0)).toEqual({ ok: true })
    expect(await checkAt(1)).toEqual({ ok: true })
  })

  it("waits twice as long after each restart that brings no fresh proof, and starts over once one comes", async () => {
    const { writeProof, checkAt, listener } = await proofWatch()
    writeProof({ checkedAgoMs: 30_000 })
    await checkAt(0)
    expect((await checkAt(10)).ok).toBe(false)
    // The restarted listener cannot write its proof either (a full disk, say).
    listener.pid = 4343
    listener.startedAt = new Date().toISOString()
    expect(await checkAt(11)).toEqual({ ok: true })
    expect(await checkAt(30)).toEqual({ ok: true })
    expect(await checkAt(31)).toEqual(expect.objectContaining({ ok: false }))
    // A restart that is refused leaves the same process; the probe still waits out the longer threshold.
    expect(await checkAt(70)).toEqual({ ok: true })
    expect(await checkAt(71)).toEqual(expect.objectContaining({ ok: false }))
    writeProof({ checkedAgoMs: 0 })
    expect(await checkAt(72)).toEqual({ ok: true })
    expect(await checkAt(81)).toEqual({ ok: true })
    expect(await checkAt(82)).toEqual(expect.objectContaining({ ok: false }))
  })

  it("does not count a runtime.json it cannot parse, which may be mid-write, as a missing proof", async () => {
    const { writeProof, checkAt, runtimePath } = await proofWatch()
    writeProof({ checkedAgoMs: 30_000 })
    const whole = fs.readFileSync(runtimePath, "utf-8")
    expect(await checkAt(0)).toEqual({ ok: true })
    writeProof(whole.slice(0, 40))
    expect(await checkAt(10)).toEqual({ ok: true })
    // Reading it whole again, the proof is the one watched since minute 0.
    writeProof(whole)
    expect((await checkAt(10.5)).ok).toBe(false)
  })

  it("restarts a listener that writes no proof at all for ten minutes", async () => {
    const { checkAt } = await proofWatch()
    expect(await checkAt(0)).toEqual({ ok: true })
    const outcome = await checkAt(10)
    expect(outcome.ok).toBe(false)
    expect(outcome.detail).toBe("the BlueBubbles listener has written no BlueBubbles proof in 10m; restarting it")
  })

  it("watches a listener whose pid and start time are unknown", async () => {
    const { checkAt, listener, writeProof } = await proofWatch()
    ;(listener as { pid: number | null }).pid = null
    listener.startedAt = null
    writeProof({ checkedAgoMs: 30_000 })
    expect(await checkAt(0)).toEqual({ ok: true })
    expect((await checkAt(10)).ok).toBe(false)
  })

  it("leaves a listener that is not running to the process manager", async () => {
    const { checkAt } = await proofWatch({ status: "crashed" })
    expect(await checkAt(0)).toEqual({ ok: true })
    expect(await checkAt(60)).toEqual({ ok: true })
  })
})
