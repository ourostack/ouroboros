import { afterEach, describe, expect, it, vi } from "vitest"

function runtimeCredentialMock(overrides: Record<string, unknown> = {}) {
  const mock: Record<string, unknown> = {
    applyRuntimeCredentialBootstrapMessage: vi.fn(() => false),
    waitForRuntimeCredentialBootstrap: vi.fn(async () => false),
    readRuntimeCredentialConfig: vi.fn(() => ({ ok: false, reason: "missing" })),
    readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/machine", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
    refreshRuntimeCredentialConfig: vi.fn(async () => ({ ok: false, reason: "missing" })),
    refreshMachineRuntimeCredentialConfig: vi.fn(async () => ({ ok: false, reason: "missing" })),
    ...overrides,
  }
  // Settled here means "loaded": these tests model a vault that never confirmed an absence.
  const read = (kind: string) => (kind === "runtimeConfig" ? mock.readRuntimeCredentialConfig : mock.readMachineRuntimeCredentialConfig) as (agent: string) => { ok: boolean }
  return {
    runtimeCredentialConfigSettled: vi.fn((agent: string, kind: string) => read(kind)(agent).ok),
    ...mock,
  }
}

function providerCredentialPool() {
  return {
    ok: true,
    poolPath: "vault:slugger:providers/*",
    pool: {
      schemaVersion: 1,
      updatedAt: "2026-07-07T00:00:00.000Z",
      providers: {
        minimax: {
          provider: "minimax",
          revision: "vault_test",
          updatedAt: "2026-07-07T00:00:00.000Z",
          credentials: { apiKey: "test-key" },
          config: {},
          provenance: { source: "manual", updatedAt: "2026-07-07T00:00:00.000Z" },
        },
      },
    },
  }
}

function providerCredentialMock(overrides: Record<string, unknown> = {}) {
  return {
    readProviderCredentialPool: vi.fn(() => providerCredentialPool()),
    refreshProviderCredentialPool: vi.fn(async () => providerCredentialPool()),
    ...overrides,
  }
}

function mockProviderCredentialModule(overrides: Record<string, unknown> = {}) {
  const module = providerCredentialMock(overrides)
  vi.doMock("../../heart/provider-credentials", () => module)
  return module
}

function mockAgentConfigProvider(options: {
  humanProvider?: string
  agentProvider?: string
} = {}) {
  const readAgentConfigForAgent = vi.fn(() => ({
    config: {
      humanFacing: { provider: options.humanProvider ?? "minimax", model: "MiniMax-M2.5" },
      agentFacing: { provider: options.agentProvider ?? "minimax", model: "MiniMax-M2.5" },
    },
  }))
  vi.doMock("../../heart/auth/auth-flow", () => ({ readAgentConfigForAgent }))
  return { readAgentConfigForAgent }
}

function createWorkerControllerMock() {
  return {
    run: vi.fn(async () => undefined),
    handleMessage: vi.fn(async () => undefined),
    cancelMessage: vi.fn(() => false),
  }
}

function mockWorkerModules(
  startPrivateRuntimeWorker = vi.fn(async () => createWorkerControllerMock()),
  options: { mockProviderCredentials?: boolean } = {},
) {
  vi.doMock("../../senses/private-runtime-worker", () => ({ startPrivateRuntimeWorker }))
  if (options.mockProviderCredentials !== false) mockProviderCredentialModule()
  return { startPrivateRuntimeWorker }
}

describe("agent entrypoint", () => {
  afterEach(() => {
    vi.restoreAllMocks()
  })

  it("starts the canonical private-runtime worker", async () => {
    vi.resetModules()

    const { startPrivateRuntimeWorker } = mockWorkerModules()
    const configureCliRuntimeLogger = vi.fn()
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock())

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    await import("../../heart/agent-entry")

    await vi.waitFor(() => {
      expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1)
    })
    argvSpy.mockRestore()
  })

  it("ends its habits' commands before it exits, on a signal or when the daemon goes", async () => {
    vi.resetModules()
    mockWorkerModules()
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger: vi.fn() }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock())
    let ended!: () => void
    const endHabitCommands = vi.fn(() => new Promise<void>((resolve) => { ended = resolve }))
    const endHabitCommandsOnTerm = vi.fn()
    vi.doMock("../../repertoire/habit-commands", () => ({ endHabitCommands, endHabitCommandsOnTerm }))
    vi.spyOn(process, "argv", "get").mockReturnValue(["node", "agent-entry.js", "--agent", "slugger"])
    const exit = vi.spyOn(process, "exit").mockReturnValue(undefined as never)
    // The entry listens once per process, so give it a process of its own.
    const key = Symbol.for("ouro.agentEntry.ipcState")
    const globals = globalThis as unknown as Record<symbol, unknown>
    const state = globals[key]
    delete globals[key]
    const before = { message: process.listeners("message"), disconnect: process.listeners("disconnect") }
    try {
      await import("../../heart/agent-entry")
      expect(endHabitCommandsOnTerm).toHaveBeenCalledOnce()
      const onDisconnect = process.listeners("disconnect").find((each) => !before.disconnect.includes(each))!
      onDisconnect()
      await Promise.resolve()
      expect(exit).not.toHaveBeenCalled()
      ended()
      await vi.waitFor(() => expect(exit).toHaveBeenCalledWith(0))
    } finally {
      for (const each of process.listeners("message")) if (!before.message.includes(each)) process.removeListener("message", each)
      for (const each of process.listeners("disconnect")) if (!before.disconnect.includes(each)) process.removeListener("disconnect", each)
      globals[key] = state
      vi.doUnmock("../../repertoire/habit-commands")
    }
  })

  it("starts unified agent runtime when --agent is present", async () => {
    vi.resetModules()

    const { startPrivateRuntimeWorker } = mockWorkerModules()
    const configureCliRuntimeLogger = vi.fn()
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock())

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    await import("../../heart/agent-entry")

    expect(configureCliRuntimeLogger).toHaveBeenCalledWith("self")
    await vi.waitFor(() => {
      expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1)
    })
    argvSpy.mockRestore()
  })

  it("continues startup when runtime config refresh is unavailable", async () => {
    vi.resetModules()

    const { startPrivateRuntimeWorker } = mockWorkerModules()
    const configureCliRuntimeLogger = vi.fn()
    const refreshRuntimeCredentialConfig = vi.fn(async () => {
      throw new Error("vault locked")
    })
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      refreshRuntimeCredentialConfig,
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    await import("../../heart/agent-entry")

    await vi.waitFor(() => {
      expect(refreshRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", { preserveCachedOnFailure: true })
      expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1)
    })
    argvSpy.mockRestore()
  })

  it("waits for runtime config refresh before starting unified agent runtime", async () => {
    vi.resetModules()

    const { startPrivateRuntimeWorker } = mockWorkerModules()
    const configureCliRuntimeLogger = vi.fn()
    let resolveRuntimeRefresh!: () => void
    const runtimeRefresh = new Promise<{ ok: false; reason: "missing" }>((resolve) => {
      resolveRuntimeRefresh = () => resolve({ ok: false, reason: "missing" })
    })
    const refreshRuntimeCredentialConfig = vi.fn(() => runtimeRefresh)
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      refreshRuntimeCredentialConfig,
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    await import("../../heart/agent-entry")

    await vi.waitFor(() => {
      expect(refreshRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", { preserveCachedOnFailure: true })
    })
    expect(startPrivateRuntimeWorker).not.toHaveBeenCalled()
    resolveRuntimeRefresh()
    await vi.waitFor(() => expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1))
    argvSpy.mockRestore()
  })

  it("accepts daemon runtime bootstrap before starting work", async () => {
    vi.resetModules()

    const { startPrivateRuntimeWorker } = mockWorkerModules()
    const configureCliRuntimeLogger = vi.fn()
    const refreshRuntimeCredentialConfig = vi.fn(async () => ({ ok: false, reason: "missing" }))
    const refreshMachineRuntimeCredentialConfig = vi.fn(async () => ({ ok: false, reason: "missing" }))
    const waitForRuntimeCredentialBootstrap = vi.fn(async () => true)
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      waitForRuntimeCredentialBootstrap,
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/machine", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      refreshRuntimeCredentialConfig,
      refreshMachineRuntimeCredentialConfig,
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    await import("../../heart/agent-entry")

    await vi.waitFor(() => {
      expect(waitForRuntimeCredentialBootstrap).toHaveBeenCalledWith("slugger")
      expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1)
    })
    expect(refreshRuntimeCredentialConfig).not.toHaveBeenCalled()
    expect(refreshMachineRuntimeCredentialConfig).not.toHaveBeenCalled()
    argvSpy.mockRestore()
  })

  it("buffers work messages that arrive while credential bootstrap is still pending", async () => {
    vi.resetModules()

    ;(globalThis as unknown as Record<symbol, unknown>)[Symbol.for("ouro.agentEntry.ipcState")] = {
      bufferedRuntimeCredentialMessages: [],
      bufferedMessages: [],
      installed: false,
      workerMessageHandler: null,
    }
    let messageHandler: ((message: unknown) => void) | undefined
    const processOnSpy = vi.spyOn(process, "on").mockImplementation(((event: string, handler: (...args: unknown[]) => void) => {
      if (event === "message") messageHandler = handler
      return process
    }) as never)
    const controller = createWorkerControllerMock()
    let resolveWorkerStart!: (value: typeof controller) => void
    const workerStart = new Promise<typeof controller>((resolve) => {
      resolveWorkerStart = resolve
    })
    const startPrivateRuntimeWorker = vi.fn(() => workerStart)
    mockWorkerModules(startPrivateRuntimeWorker)
    const configureCliRuntimeLogger = vi.fn()
    let resolveBootstrap!: (value: boolean) => void
    const waitForRuntimeCredentialBootstrap = vi.fn(() => new Promise<boolean>((resolve) => {
      resolveBootstrap = resolve
    }))
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      waitForRuntimeCredentialBootstrap,
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/machine", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    try {
      await import("../../heart/agent-entry")

      await vi.waitFor(() => {
        expect(waitForRuntimeCredentialBootstrap).toHaveBeenCalledWith("slugger")
      })
      expect(messageHandler).toEqual(expect.any(Function))
      messageHandler?.({
        type: "ouro.runtimeCredentialBootstrap",
        agentName: "slugger",
        runtimeConfig: { mailroom: { mailboxAddress: "slugger@ouro.bot" } },
      })
      messageHandler?.([])
      messageHandler?.({ type: "poke", taskId: "testflight-feedback" })
      resolveBootstrap(true)

      await vi.waitFor(() => {
        expect(startPrivateRuntimeWorker).toHaveBeenCalledWith({
          attachProcessListeners: false,
          bufferedMessages: [],
        })
      })

      resolveWorkerStart(controller)
      await vi.waitFor(() => {
        expect((globalThis as unknown as Record<symbol, { workerMessageHandler: unknown }>)[Symbol.for("ouro.agentEntry.ipcState")].workerMessageHandler).toEqual(expect.any(Function))
      })

      messageHandler?.({ type: "message" })
      await vi.waitFor(() => {
        expect(controller.handleMessage).toHaveBeenCalledWith({ type: "message" })
      })

      messageHandler?.({ type: "chat" })
      await vi.waitFor(() => {
        expect(controller.handleMessage).toHaveBeenCalledWith({ type: "chat" })
      })
    } finally {
      argvSpy.mockRestore()
      processOnSpy.mockRestore()
    }
  })

  it("applies credential bootstrap that arrives before the credential waiter attaches", async () => {
    vi.resetModules()

    const bootstrapMessage = {
      type: "ouro.runtimeCredentialBootstrap",
      agentName: "slugger",
      runtimeConfig: { mailroom: { mailboxAddress: "slugger@ouro.bot" } },
      providerCredentialRecords: [{
        provider: "minimax",
        revision: "vault_test",
        updatedAt: "2026-07-07T00:00:00.000Z",
        credentials: { apiKey: "test-key" },
        config: {},
        provenance: { source: "manual", updatedAt: "2026-07-07T00:00:00.000Z" },
      }],
    }
    const otherAgentBootstrapMessage = {
      type: "ouro.runtimeCredentialBootstrap",
      agentName: "fresh-agent",
      runtimeConfig: { mailroom: { mailboxAddress: "fresh-agent@ouro.bot" } },
    }
    const staleBootstrapMessage = {
      type: "ouro.runtimeCredentialBootstrap",
      agentName: "slugger",
      runtimeConfig: { mailroom: { mailboxAddress: "stale@ouro.bot" } },
    }
    const workMessage = { type: "poke", taskId: "testflight-feedback" }
    ;(globalThis as unknown as Record<symbol, unknown>)[Symbol.for("ouro.agentEntry.ipcState")] = {
      bufferedRuntimeCredentialMessages: [],
      bufferedMessages: [],
      installed: false,
      workerMessageHandler: null,
    }
    const processOnSpy = vi.spyOn(process, "on").mockImplementation(((event: string, handler: (...args: unknown[]) => void) => {
      if (event === "message") {
        handler(otherAgentBootstrapMessage)
        handler(bootstrapMessage)
        handler(staleBootstrapMessage)
        handler(workMessage)
      }
      return process
    }) as never)
    const controller = createWorkerControllerMock()
    const startPrivateRuntimeWorker = vi.fn(async () => controller)
    mockWorkerModules(startPrivateRuntimeWorker)
    const configureCliRuntimeLogger = vi.fn()
    const applyRuntimeCredentialBootstrapMessage = vi.fn((message: unknown) => message === bootstrapMessage)
    const waitForRuntimeCredentialBootstrap = vi.fn(async () => false)
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      applyRuntimeCredentialBootstrapMessage,
      waitForRuntimeCredentialBootstrap,
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/machine", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    try {
      await import("../../heart/agent-entry")

      await vi.waitFor(() => {
        expect(applyRuntimeCredentialBootstrapMessage).toHaveBeenCalledWith(bootstrapMessage)
        expect(applyRuntimeCredentialBootstrapMessage).toHaveBeenCalledWith(staleBootstrapMessage)
        expect(applyRuntimeCredentialBootstrapMessage).not.toHaveBeenCalledWith(otherAgentBootstrapMessage)
        expect(waitForRuntimeCredentialBootstrap).not.toHaveBeenCalled()
        expect(startPrivateRuntimeWorker).toHaveBeenCalledWith({
          attachProcessListeners: false,
          bufferedMessages: [],
        })
        expect(controller.handleMessage).toHaveBeenCalledWith(workMessage)
      })
    } finally {
      argvSpy.mockRestore()
      processOnSpy.mockRestore()
    }
  })

  it("waits for provider credentials before flushing buffered private-runtime work", async () => {
    vi.resetModules()

    ;(globalThis as unknown as Record<symbol, unknown>)[Symbol.for("ouro.agentEntry.ipcState")] = {
      bufferedRuntimeCredentialMessages: [],
      bufferedMessages: [],
      installed: false,
      workerMessageHandler: null,
    }
    let messageHandler: ((message: unknown) => void) | undefined
    const processOnSpy = vi.spyOn(process, "on").mockImplementation(((event: string, handler: (...args: unknown[]) => void) => {
      if (event === "message") messageHandler = handler
      return process
    }) as never)
    const controller = createWorkerControllerMock()
    const startPrivateRuntimeWorker = vi.fn(async () => controller)
    mockWorkerModules(startPrivateRuntimeWorker, { mockProviderCredentials: false })
    const configureCliRuntimeLogger = vi.fn()
    let resolveProviderRefresh!: (value: ReturnType<typeof providerCredentialPool>) => void
    const providerRefresh = new Promise<ReturnType<typeof providerCredentialPool>>((resolve) => {
      resolveProviderRefresh = resolve
    })
    const readProviderCredentialPool = vi.fn(() => ({
      ok: false,
      reason: "missing",
      poolPath: "vault:slugger:providers/*",
      error: "provider credentials have not been loaded from vault",
    }))
    const refreshProviderCredentialPool = vi.fn(() => providerRefresh)
    mockProviderCredentialModule({
      readProviderCredentialPool,
      refreshProviderCredentialPool,
    })
    mockAgentConfigProvider()
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/machine", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    try {
      await import("../../heart/agent-entry")

      await vi.waitFor(() => {
        expect(refreshProviderCredentialPool).toHaveBeenCalledWith("slugger", {
          preserveCachedOnFailure: true,
          providers: ["minimax"],
        })
      })
      messageHandler?.({ type: "poke", taskId: "testflight-feedback" })
      expect(startPrivateRuntimeWorker).not.toHaveBeenCalled()

      resolveProviderRefresh(providerCredentialPool())

      await vi.waitFor(() => {
        expect(startPrivateRuntimeWorker).toHaveBeenCalledWith({
          attachProcessListeners: false,
          bufferedMessages: [],
        })
        expect(controller.handleMessage).toHaveBeenCalledWith({ type: "poke", taskId: "testflight-feedback" })
      })
    } finally {
      argvSpy.mockRestore()
      processOnSpy.mockRestore()
    }
  })

  it("waits for machine runtime credentials before flushing buffered private-runtime work", async () => {
    vi.resetModules()

    ;(globalThis as unknown as Record<symbol, unknown>)[Symbol.for("ouro.agentEntry.ipcState")] = {
      bufferedRuntimeCredentialMessages: [],
      bufferedMessages: [],
      installed: false,
      workerMessageHandler: null,
    }
    let messageHandler: ((message: unknown) => void) | undefined
    const processOnSpy = vi.spyOn(process, "on").mockImplementation(((event: string, handler: (...args: unknown[]) => void) => {
      if (event === "message") messageHandler = handler
      return process
    }) as never)
    const controller = createWorkerControllerMock()
    const startPrivateRuntimeWorker = vi.fn(async () => controller)
    mockWorkerModules(startPrivateRuntimeWorker)
    const configureCliRuntimeLogger = vi.fn()
    let resolveMachineRefresh!: () => void
    const machineRefresh = new Promise((resolve) => {
      resolveMachineRefresh = () => resolve({
        ok: true,
        itemPath: "runtime/machine",
        config: { jellyfin: { userId: "b".repeat(32), accessToken: "a".repeat(32), folderIds: "library-a,library-b" } },
        revision: "rev",
        updatedAt: "2026-05-08T00:00:00.000Z",
      })
    })
    const refreshMachineRuntimeCredentialConfig = vi.fn(() => machineRefresh)
    vi.doMock("../../heart/machine-identity", () => ({
      loadOrCreateMachineIdentity: vi.fn(() => ({ machineId: "machine-test" })),
    }))
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: false, reason: "missing", itemPath: "runtime/machine", error: "missing" })),
      refreshMachineRuntimeCredentialConfig,
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    try {
      await import("../../heart/agent-entry")

      await vi.waitFor(() => {
        expect(refreshMachineRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", "machine-test", { preserveCachedOnFailure: true })
      })
      messageHandler?.({ type: "poke", taskId: "testflight-feedback" })
      expect(startPrivateRuntimeWorker).not.toHaveBeenCalled()

      resolveMachineRefresh()

      await vi.waitFor(() => {
        expect(startPrivateRuntimeWorker).toHaveBeenCalledWith({
          attachProcessListeners: false,
          bufferedMessages: [],
        })
        expect(controller.handleMessage).toHaveBeenCalledWith({ type: "poke", taskId: "testflight-feedback" })
      })
    } finally {
      argvSpy.mockRestore()
      processOnSpy.mockRestore()
    }
  })

  it("continues startup when machine runtime credential refresh is unavailable", async () => {
    vi.resetModules()

    const controller = createWorkerControllerMock()
    const startPrivateRuntimeWorker = vi.fn(async () => controller)
    mockWorkerModules(startPrivateRuntimeWorker)
    const configureCliRuntimeLogger = vi.fn()
    const refreshMachineRuntimeCredentialConfig = vi.fn(async () => {
      throw new Error("vault locked")
    })
    vi.doMock("../../heart/machine-identity", () => ({
      loadOrCreateMachineIdentity: vi.fn(() => ({ machineId: "machine-test" })),
    }))
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: false, reason: "missing", itemPath: "runtime/machine", error: "missing" })),
      refreshMachineRuntimeCredentialConfig,
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    try {
      await import("../../heart/agent-entry")

      await vi.waitFor(() => {
        expect(refreshMachineRuntimeCredentialConfig).toHaveBeenCalledWith("slugger", "machine-test", { preserveCachedOnFailure: true })
        expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1)
      })
    } finally {
      argvSpy.mockRestore()
    }
  })

  it("refreshes selected lane providers when cached provider credentials are incomplete", async () => {
    vi.resetModules()

    const controller = createWorkerControllerMock()
    const startPrivateRuntimeWorker = vi.fn(async () => controller)
    mockWorkerModules(startPrivateRuntimeWorker, { mockProviderCredentials: false })
    const configureCliRuntimeLogger = vi.fn()
    const refreshProviderCredentialPool = vi.fn(async () => providerCredentialPool())
    mockProviderCredentialModule({
      readProviderCredentialPool: vi.fn(() => ({
        ok: true,
        poolPath: "vault:slugger:providers/*",
        pool: {
          schemaVersion: 1,
          updatedAt: "2026-07-07T00:00:00.000Z",
          providers: {
            anthropic: {
              provider: "anthropic",
              revision: "vault_anthropic",
              updatedAt: "2026-07-07T00:00:00.000Z",
              credentials: { setupToken: "test-token" },
              config: {},
              provenance: { source: "manual", updatedAt: "2026-07-07T00:00:00.000Z" },
            },
          },
        },
      })),
      refreshProviderCredentialPool,
    })
    mockAgentConfigProvider({ humanProvider: "minimax", agentProvider: "openai-codex" })
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/machine", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    try {
      await import("../../heart/agent-entry")

      await vi.waitFor(() => {
        expect(refreshProviderCredentialPool).toHaveBeenCalledWith("slugger", {
          preserveCachedOnFailure: true,
          providers: ["minimax", "openai-codex"],
        })
      })
      expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1)
    } finally {
      argvSpy.mockRestore()
    }
  })

  it("continues startup without provider refresh when selected lane providers cannot be read", async () => {
    vi.resetModules()

    const controller = createWorkerControllerMock()
    const startPrivateRuntimeWorker = vi.fn(async () => controller)
    mockWorkerModules(startPrivateRuntimeWorker, { mockProviderCredentials: false })
    const configureCliRuntimeLogger = vi.fn()
    const emitNervesEvent = vi.fn()
    const refreshProviderCredentialPool = vi.fn(async () => providerCredentialPool())
    mockProviderCredentialModule({
      readProviderCredentialPool: vi.fn(() => ({
        ok: false,
        reason: "missing",
        poolPath: "vault:slugger:providers/*",
        error: "provider credentials have not been loaded from vault",
      })),
      refreshProviderCredentialPool,
    })
    vi.doMock("../../heart/auth/auth-flow", () => ({
      readAgentConfigForAgent: vi.fn(() => {
        throw new Error("agent config missing")
      }),
    }))
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/machine", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    try {
      await import("../../heart/agent-entry")

      await vi.waitFor(() => {
        expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
          level: "warn",
          event: "senses.provider_refresh_skipped",
          meta: expect.objectContaining({
            agentName: "slugger",
            error: "agent config missing",
          }),
        }))
        expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1)
      })
      expect(refreshProviderCredentialPool).not.toHaveBeenCalled()
    } finally {
      argvSpy.mockRestore()
    }
  })

  it("continues startup when provider credential refresh is unavailable", async () => {
    vi.resetModules()

    const controller = createWorkerControllerMock()
    const startPrivateRuntimeWorker = vi.fn(async () => controller)
    mockWorkerModules(startPrivateRuntimeWorker, { mockProviderCredentials: false })
    const configureCliRuntimeLogger = vi.fn()
    const refreshProviderCredentialPool = vi.fn(async () => {
      throw new Error("vault locked")
    })
    mockProviderCredentialModule({
      readProviderCredentialPool: vi.fn(() => ({
        ok: false,
        reason: "unavailable",
        poolPath: "vault:slugger:providers/*",
        error: "vault locked",
      })),
      refreshProviderCredentialPool,
    })
    mockAgentConfigProvider()
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/config", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, itemPath: "runtime/machine", config: {}, revision: "rev", updatedAt: "2026-05-08T00:00:00.000Z" })),
    }))

    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    try {
      await import("../../heart/agent-entry")

      await vi.waitFor(() => {
        expect(refreshProviderCredentialPool).toHaveBeenCalledWith("slugger", {
          preserveCachedOnFailure: true,
          providers: ["minimax"],
        })
        expect(startPrivateRuntimeWorker).toHaveBeenCalledTimes(1)
      })
    } finally {
      argvSpy.mockRestore()
    }
  })

  it("fails fast when --agent is missing", async () => {
    vi.resetModules()

    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined)
    const exitError = new Error("process.exit")
    const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => { throw exitError }) as never)
    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue(["node", "agent-entry.js"])

    await expect(import("../../heart/agent-entry")).rejects.toBe(exitError)
    expect(exitSpy).toHaveBeenCalledWith(1)
    expect(consoleError).toHaveBeenCalledWith(
      expect.stringContaining("Missing required --agent"),
    )

    argvSpy.mockRestore()
    exitSpy.mockRestore()
    consoleError.mockRestore()
  })

  it("prints worker startup errors and exits", async () => {
    vi.resetModules()

    const startPrivateRuntimeWorker = vi.fn(async () => {
      throw new Error("worker failed")
    })
    mockWorkerModules(startPrivateRuntimeWorker)
    const configureCliRuntimeLogger = vi.fn()
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock())

    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined)
    const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => undefined) as never)
    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    await import("../../heart/agent-entry")
    await vi.waitFor(() => {
      expect(consoleError).toHaveBeenCalledWith("worker failed")
      expect(exitSpy).toHaveBeenCalledWith(1)
    })

    argvSpy.mockRestore()
    exitSpy.mockRestore()
    consoleError.mockRestore()
  })

  it("stringifies non-Error worker startup failures", async () => {
    vi.resetModules()

    const startPrivateRuntimeWorker = vi.fn(async () => {
      throw "worker string failure"
    })
    mockWorkerModules(startPrivateRuntimeWorker)
    const configureCliRuntimeLogger = vi.fn()
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock())

    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined)
    const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => undefined) as never)
    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue([
      "node",
      "agent-entry.js",
      "--agent",
      "slugger",
    ])

    await import("../../heart/agent-entry")
    await vi.waitFor(() => {
      expect(consoleError).toHaveBeenCalledWith("worker string failure")
      expect(exitSpy).toHaveBeenCalledWith(1)
    })

    argvSpy.mockRestore()
    exitSpy.mockRestore()
    consoleError.mockRestore()
  })

  it("awaits the product's source readiness and exact worker completion before acknowledging dispatch", async () => {
    vi.resetModules()
    ;(globalThis as unknown as Record<symbol, unknown>)[Symbol.for("ouro.agentEntry.ipcState")] = {
      bufferedRuntimeCredentialMessages: [], bufferedMessages: [], installed: false, workerMessageHandler: null,
    }
    let messageHandler: ((message: unknown) => void) | undefined
    const processOnSpy = vi.spyOn(process, "on").mockImplementation(((event: string, handler: (...args: unknown[]) => void) => {
      if (event === "message") messageHandler = handler
      return process
    }) as never)
    const controller = createWorkerControllerMock()
    const readiness = new Promise<void>((resolve) => { (globalThis as any).__resolveSourceReadiness = resolve })
    const sourceReady = vi.fn(() => readiness)
    const { startPrivateRuntimeWorker } = mockWorkerModules(vi.fn(async () => controller))
    vi.doMock("../../nerves/cli-logging", () => ({ configureCliRuntimeLogger: vi.fn() }))
    const emitNervesEvent = vi.fn()
    vi.doMock("../../nerves/runtime", () => ({ emitNervesEvent }))
    vi.doMock("../../heart/runtime-credentials", () => runtimeCredentialMock({
      waitForRuntimeCredentialBootstrap: vi.fn(async () => true),
      readRuntimeCredentialConfig: vi.fn(() => ({ ok: true, config: {}, revision: "rev" })),
      readMachineRuntimeCredentialConfig: vi.fn(() => ({ ok: true, config: {}, revision: "rev" })),
    }))
    const originalSend = process.send
    const send = vi.fn()
    process.send = send as typeof process.send
    const argvSpy = vi.spyOn(process, "argv", "get").mockReturnValue(["node", "agent-entry.js", "--agent", "caretaker"])

    try {
      await import("../../heart/agent-entry")
      // The image names the sample product, which declares house-health's readiness (loaded in this module graph).
      await (await import("../test-helpers/sample-product")).loadSampleProductNow({ eventSources: { "house-health": { ready: sourceReady } } })
      await vi.waitFor(() => expect(startPrivateRuntimeWorker).toHaveBeenCalledOnce())
      // Separate "the entry has not finished installing its worker handler" from "the dispatch was dropped":
      // a timeout here means the import chain stalled; a later timeout means the readiness call never ran.
      const ipcState = (globalThis as unknown as Record<symbol, { workerMessageHandler: unknown }>)[Symbol.for("ouro.agentEntry.ipcState")]
      await vi.waitFor(() => expect(ipcState.workerMessageHandler, "agent-entry worker handler not installed").not.toBeNull())
      messageHandler?.({ type: "message", dispatchId: "dispatch-cancelled", externalEvent: { source: "house-health" } })
      await vi.waitFor(() => expect(sourceReady).toHaveBeenCalledWith("caretaker"))
      expect(controller.handleMessage).not.toHaveBeenCalled()
      expect(send).not.toHaveBeenCalled()

      messageHandler?.({ type: "ouro.privateRuntimeDispatchCancel", dispatchId: "dispatch-cancelled" })
      ;(globalThis as any).__resolveSourceReadiness()
      await new Promise((resolve) => setTimeout(resolve, 0))
      expect(controller.handleMessage).not.toHaveBeenCalled()
      expect(send).not.toHaveBeenCalled()

      messageHandler?.({ type: "message", dispatchId: "dispatch-1", externalEvent: { source: "house-health" } })
      await vi.waitFor(() => expect(controller.handleMessage).toHaveBeenCalledOnce())
      await vi.waitFor(() => expect(send).toHaveBeenCalledWith({ type: "ouro.privateRuntimeDispatchResult", dispatchId: "dispatch-1", ok: true }))

      controller.handleMessage.mockRejectedValueOnce(new Error("secret provider payload"))
      messageHandler?.({ type: "message", dispatchId: "dispatch-2" })
      await vi.waitFor(() => expect(send).toHaveBeenCalledWith({
        type: "ouro.privateRuntimeDispatchResult",
        dispatchId: "dispatch-2",
        ok: false,
        error: "private-runtime worker failed; inspect the worker's redacted runtime diagnostics",
      }))
      expect(JSON.stringify(send.mock.calls)).not.toContain("secret provider payload")

      controller.handleMessage.mockRejectedValueOnce(new Error("[human-required] secret provider payload"))
      messageHandler?.({ type: "message", dispatchId: "dispatch-3" })
      await vi.waitFor(() => expect(send).toHaveBeenCalledWith({
        type: "ouro.privateRuntimeDispatchResult",
        dispatchId: "dispatch-3",
        ok: false,
        error: "[human-required] Private-runtime work needs human repair; inspect the agent's redacted runtime diagnostics.",
      }))
      expect(JSON.stringify(send.mock.calls)).not.toContain("[human-required] secret provider payload")

      for (const [dispatchId, failure, expected] of [
        ["dispatch-agent-runnable", new Error("[agent-runnable] secret repair payload"), "[agent-runnable] Private-runtime work failed; inspect the agent's redacted runtime diagnostics and run the indicated repair."],
        ["dispatch-human-choice", new Error("[human-choice] secret choice payload"), "[human-choice] Private-runtime work needs an explicit human decision; inspect the agent's redacted runtime diagnostics."],
        ["dispatch-string", "secret string payload", "private-runtime worker failed; inspect the worker's redacted runtime diagnostics"],
      ] as const) {
        controller.handleMessage.mockRejectedValueOnce(failure)
        messageHandler?.({ type: "message", dispatchId })
        await vi.waitFor(() => expect(send).toHaveBeenCalledWith({
          type: "ouro.privateRuntimeDispatchResult",
          dispatchId,
          ok: false,
          error: expected,
        }))
      }
      expect(JSON.stringify(send.mock.calls)).not.toContain("secret repair payload")
      expect(JSON.stringify(send.mock.calls)).not.toContain("secret choice payload")
      expect(JSON.stringify(send.mock.calls)).not.toContain("secret string payload")

      const workerCallsBeforeLegacyExternalEvent = controller.handleMessage.mock.calls.length
      messageHandler?.({ type: "message", externalEvent: { source: "house-health" } })
      await vi.waitFor(() => expect(controller.handleMessage).toHaveBeenCalledTimes(workerCallsBeforeLegacyExternalEvent + 1))

      controller.handleMessage.mockRejectedValueOnce("legacy string failure")
      messageHandler?.({ type: "message" })
      await vi.waitFor(() => expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.private_runtime_dispatch_error",
        meta: expect.objectContaining({ agentName: "caretaker", error: "legacy string failure" }),
      })))

      controller.handleMessage.mockRejectedValueOnce(new Error("legacy Error failure"))
      messageHandler?.({ type: "message" })
      await vi.waitFor(() => expect(emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "senses.private_runtime_dispatch_error",
        meta: expect.objectContaining({ agentName: "caretaker", error: "legacy Error failure" }),
      })))

      messageHandler?.({ type: "ouro.privateRuntimeDispatchCancel", dispatchId: "dispatch-queued" })
      await vi.waitFor(() => expect(controller.cancelMessage).toHaveBeenCalledWith("dispatch-queued"))
    } finally {
      process.send = originalSend
      delete (globalThis as any).__resolveSourceReadiness
      processOnSpy.mockRestore()
      argvSpy.mockRestore()
    }
  })
})
