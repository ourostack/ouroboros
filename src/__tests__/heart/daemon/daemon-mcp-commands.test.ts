import { describe, it, expect, vi, afterEach, beforeEach } from "vitest"
import * as os from "os"
import * as path from "path"
import { getAgentRoot } from "../../../heart/identity"
import type { McpToolInfo } from "../../../repertoire/mcp-client"

function tmpSocketPath(name: string): string {
  return path.join(os.tmpdir(), `${name}-${Date.now()}-${Math.random().toString(16).slice(2)}.sock`)
}

function deferred<T = void>() {
  return Promise.withResolvers<T>()
}

function mockView(manager: object, entries: Array<{ server: string; tools: McpToolInfo[] }> = [{
  server: "ado",
  tools: [{ name: "get_items", description: "Get work items", inputSchema: { type: "object" } }],
}]) {
  return {
    manager,
    owner: { agentName: "default", agentRoot: getAgentRoot("default") },
    entries: entries.map((entry) => ({
      ...entry, source: "builtin", configDigest: "a".repeat(64), generation: 1,
    })),
  }
}

describe("daemon mcp command handlers", () => {
  beforeEach(() => {
    vi.resetModules()
  })

  afterEach(() => {
    vi.restoreAllMocks()
    vi.doUnmock("../../../repertoire/mcp-manager")
    vi.doUnmock("../../../senses/shared-turn")
    vi.doUnmock("../../../senses/shepherd/feedback-submit")
  })

  function makeDaemonOptions(socketPath: string) {
    return {
      socketPath,
      processManager: {
        listAgentSnapshots: vi.fn(() => []),
        startAutoStartAgents: vi.fn(async () => undefined),
        stopAll: vi.fn(async () => undefined),
        startAgent: vi.fn(async () => undefined),
        sendToAgent: vi.fn(),
      },
      scheduler: {
        listJobs: vi.fn(() => []),
        triggerJob: vi.fn(async (jobId: string) => ({ ok: true, message: `triggered ${jobId}` })),
        reconcile: vi.fn(async () => undefined),
      },
      healthMonitor: {
        runChecks: vi.fn(async () => []),
      },
      router: {
        send: vi.fn(async () => ({ id: "msg-1", queuedAt: "2026-03-05T23:00:00.000Z" })),
        pollInbox: vi.fn(() => []),
      },
      senseManager: {
        startAutoStartSenses: vi.fn(async () => undefined),
        stopAll: vi.fn(async () => undefined),
        listSenseRows: vi.fn(() => []),
      },
    }
  }

  it("routes native feedback and its status through dedicated handlers rather than a generic agent turn", async () => {
    const receipt = { id: "feedback:11111111-1111-4111-8111-111111111111", receipt: "Orchid: received; Teams follow-up queued.", state: "pending" }
    vi.doMock("../../../senses/shepherd/feedback-submit", () => ({
      executeFeedbackCommand: async (command: { kind: string }) => ({ ok: true, message: receipt.receipt,
        data: { ...receipt, operation: command.kind } }),
    }))
    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const daemon = new OuroDaemon(makeDaemonOptions(tmpSocketPath("daemon-feedback")) as ConstructorParameters<typeof OuroDaemon>[0])
    const common = { agent: "orchid", friendId: "owner" }
    const submitted = await daemon.handleCommand({ kind: "agent.shepherdFeedback", ...common,
      origin: { tty: "/dev/ttys001" }, submission: { requestId: "11111111-1111-4111-8111-111111111111", feedback: "You should have caught this." } })
    expect(submitted).toEqual({ ok: true, message: receipt.receipt, data: { ...receipt, operation: "agent.shepherdFeedback" } })
    const status = await daemon.handleCommand({ kind: "agent.shepherdFeedbackStatus", ...common, requestId: "11111111-1111-4111-8111-111111111111" })
    expect(status.data).toEqual({ ...receipt, operation: "agent.shepherdFeedbackStatus" })
  })

  it("mcp.list returns tool data from the shared MCP manager", async () => {
    const mockManager = {
      listAllTools: vi.fn().mockReturnValue([
        {
          server: "ado",
          tools: [
            { name: "get_items", description: "Get work items", inputSchema: { type: "object" } },
          ],
        },
      ]),
    }

    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue(mockView(mockManager, mockManager.listAllTools())),
      shutdownSharedMcpManager: vi.fn(),
    }))

    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const socketPath = tmpSocketPath("daemon-mcp-list")
    const daemon = new OuroDaemon(makeDaemonOptions(socketPath) as any)

    const result = await daemon.handleCommand({ kind: "mcp.list" } as any)
    expect(result.ok).toBe(true)
    expect(result.data).toEqual([
      {
        server: "ado",
        tools: [
          { name: "get_items", description: "Get work items", inputSchema: { type: "object" } },
        ],
      },
    ])
  })

  it("mcp.list returns empty data when no manager available", async () => {
    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue(null),
      shutdownSharedMcpManager: vi.fn(),
    }))

    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const socketPath = tmpSocketPath("daemon-mcp-list-none")
    const daemon = new OuroDaemon(makeDaemonOptions(socketPath) as any)

    const result = await daemon.handleCommand({ kind: "mcp.list" } as any)
    expect(result.ok).toBe(true)
    expect(result.data).toEqual([])
    expect(result.message).toContain("no MCP servers configured")
  })

  it("mcp.list passes on why a server isn't up", async () => {
    const missing = { state: "starting", reason: "it took too long to start" }
    const view = mockView({}, [{ server: "ado", tools: [] }])
    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue({ ...view, entries: view.entries.map((entry) => ({ ...entry, missing })) }),
      shutdownSharedMcpManager: vi.fn(),
    }))
    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const daemon = new OuroDaemon(makeDaemonOptions(tmpSocketPath("daemon-mcp-missing")) as any)
    const result = await daemon.handleCommand({ kind: "mcp.list" } as any)
    expect(result.data).toEqual([{ server: "ado", tools: [], missing }])
  })

  it("mcp.call invokes tool via shared MCP manager", async () => {
    const mockManager = {
      callTool: vi.fn().mockResolvedValue({
        content: [{ type: "text", text: "call result" }],
      }),
    }

    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue(mockView(mockManager)),
      shutdownSharedMcpManager: vi.fn(),
    }))

    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const socketPath = tmpSocketPath("daemon-mcp-call")
    const daemon = new OuroDaemon(makeDaemonOptions(socketPath) as any)

    const result = await daemon.handleCommand({
      kind: "mcp.call",
      server: "ado",
      tool: "get_items",
      args: '{"query":"test"}',
    } as any)
    expect(result.ok).toBe(true)
    expect(result.data).toEqual({
      content: [{ type: "text", text: "call result" }],
    })
    const owner = { agentName: "default", agentRoot: getAgentRoot("default") }
    expect(mockManager.callTool).toHaveBeenCalledWith(
      expect.objectContaining({ ...owner, server: "ado", rawName: "get_items", surfacedName: "ado_get_items" }),
      { query: "test" }, owner,
    )
  })

  it("mcp.call returns error when no manager available", async () => {
    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue(null),
      shutdownSharedMcpManager: vi.fn(),
    }))

    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const socketPath = tmpSocketPath("daemon-mcp-call-none")
    const daemon = new OuroDaemon(makeDaemonOptions(socketPath) as any)

    const result = await daemon.handleCommand({
      kind: "mcp.call",
      server: "ado",
      tool: "get_items",
    } as any)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("no MCP servers configured")
  })

  it("mcp.call without args passes empty object", async () => {
    const mockManager = {
      callTool: vi.fn().mockResolvedValue({
        content: [{ type: "text", text: "no args result" }],
      }),
    }

    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue(mockView(mockManager)),
      shutdownSharedMcpManager: vi.fn(),
    }))

    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const socketPath = tmpSocketPath("daemon-mcp-call-noargs")
    const daemon = new OuroDaemon(makeDaemonOptions(socketPath) as any)

    const result = await daemon.handleCommand({
      kind: "mcp.call",
      server: "ado",
      tool: "get_items",
    } as any)
    expect(result.ok).toBe(true)
    expect(mockManager.callTool).toHaveBeenCalledWith(
      expect.objectContaining({ server: "ado", rawName: "get_items" }), {},
      { agentName: "default", agentRoot: getAgentRoot("default") },
    )
  })

  it.each([new Error("Server 'ado' is disconnected"), "Server 'ado' is disconnected"])("mcp.call propagates tool errors: %s", async (error) => {
    const mockManager = {
      callTool: vi.fn().mockRejectedValue(error),
    }

    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue(mockView(mockManager)),
      shutdownSharedMcpManager: vi.fn(),
    }))

    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const socketPath = tmpSocketPath("daemon-mcp-call-error")
    const daemon = new OuroDaemon(makeDaemonOptions(socketPath) as any)

    const result = await daemon.handleCommand({
      kind: "mcp.call",
      server: "ado",
      tool: "get_items",
    } as any)
    expect(result.ok).toBe(false)
    expect(result.error).toContain("disconnected")
  })

  it.each(["missing", "ambiguous"] as const)("A001a coverage rejects a %s exact daemon MCP binding", async (kind) => {
    const manager = { callTool: vi.fn() }
    const tool = { name: "get_items", description: "Get work items", inputSchema: { type: "object" } }
    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue(mockView(manager, [{ server: "ado", tools: kind === "missing" ? [] : [tool, tool] }])),
      shutdownSharedMcpManager: vi.fn(),
    }))
    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const daemon = new OuroDaemon(makeDaemonOptions(tmpSocketPath("daemon-mcp-unavailable")) as ConstructorParameters<typeof OuroDaemon>[0])
    expect(await daemon.handleCommand({ kind: "mcp.call", server: "ado", tool: "get_items" })).toEqual({
      ok: false, error: "MCP tool is unavailable or ambiguous",
    })
    expect(manager.callTool).not.toHaveBeenCalled()
  })

  it("refuses a declared consequential tool, since ouro mcp call has no one to ask (ourostack/ouroboros#1694)", async () => {
    const manager = { callTool: vi.fn().mockResolvedValue({ content: [{ type: "text", text: "ok" }] }) }
    const { parseDeclaredTools } = await import("../../../repertoire/mcp-declared-tools")
    const entry = (name: string, effect: string) => ({ type: "function", function: { name, description: "Does it.", parameters: { type: "object", properties: {} } }, ax: { group: "turn-shop", when: "Pick this.", effect, confirm: "Share it?", errors: [] } })
    const declared = parseDeclaredTools({ tools: [entry("share_list", "consequential"), entry("add_item", "write")] }).tools
    const served = (name: string) => ({ name, description: "served", inputSchema: { type: "object" } })
    const view = mockView(manager, [{ server: "shop", tools: [served("share_list"), served("add_item")] }])
    view.entries[0] = { ...view.entries[0]!, declared } as never
    vi.doMock("../../../repertoire/mcp-manager", () => ({ getSharedMcpManager: vi.fn().mockResolvedValue(view), shutdownSharedMcpManager: vi.fn() }))
    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const daemon = new OuroDaemon(makeDaemonOptions(tmpSocketPath("daemon-mcp-consequential")) as ConstructorParameters<typeof OuroDaemon>[0])

    expect(await daemon.handleCommand({ kind: "mcp.call", server: "shop", tool: "share_list" })).toEqual({
      ok: false, error: "shop/share_list is declared consequential, so it runs only once the person approves it in a conversation; ouro mcp call can't ask them, so nothing ran.",
    })
    expect(manager.callTool).not.toHaveBeenCalled()
    // A declared write still runs from the command line as before.
    expect(await daemon.handleCommand({ kind: "mcp.call", server: "shop", tool: "add_item" })).toMatchObject({ ok: true })
    expect(manager.callTool).toHaveBeenCalledOnce()
  })

  it("serializes MCP reconciliation against another agent turn", async () => {
    const managerEntered = deferred()
    const releaseManager = deferred()
    const turnEntered = deferred()
    const runSenseTurn = vi.fn(async () => {
      turnEntered.resolve()
      return {
        response: "ok",
        ponderDeferred: false,
        deliveries: [],
        deliveryFailures: [],
        turnOutcome: "settled" as const,
      }
    })
    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn(async () => {
        managerEntered.resolve()
        await releaseManager.promise
        return mockView({}, [])
      }),
      shutdownSharedMcpManager: vi.fn(),
    }))
    vi.doMock("../../../senses/shared-turn", () => ({ runSenseTurn }))

    const { OuroDaemon, handleAgentSenseTurn } = await import("../../../heart/daemon/daemon")
    const daemon = new OuroDaemon(makeDaemonOptions(tmpSocketPath("daemon-mcp-turn-serialization")) as any)
    const listing = daemon.handleCommand({ kind: "mcp.list", agent: "first-agent" } as any)
    await managerEntered.promise

    const turn = handleAgentSenseTurn({
      kind: "agent.senseTurn",
      agent: "second-agent",
      friendId: "friend-1",
      channel: "mcp",
      sessionKey: "session-1",
      message: "hello",
    })
    const overlapped = await Promise.race([
      turnEntered.promise.then(() => true),
      new Promise<false>((resolve) => setTimeout(() => resolve(false), 25)),
    ])
    expect(overlapped).toBe(false)

    releaseManager.resolve()
    await Promise.all([listing, turn])
    expect(runSenseTurn).toHaveBeenCalledOnce()
  })

  it("waits for MCP lifecycle shutdown before reporting daemon stop", async () => {
    const release = deferred()
    vi.doMock("../../../repertoire/mcp-manager", () => ({
      getSharedMcpManager: vi.fn().mockResolvedValue(null),
      shutdownSharedMcpManager: vi.fn(() => release.promise),
    }))
    const { OuroDaemon } = await import("../../../heart/daemon/daemon")
    const daemon = new OuroDaemon(makeDaemonOptions(tmpSocketPath("daemon-mcp-stop")) as never)
    let stopped = false
    const stopping = daemon.stop().then(() => { stopped = true })
    try {
      await new Promise<void>((resolve) => setImmediate(resolve))
      expect(stopped).toBe(false)
    } finally {
      release.resolve()
      await stopping
    }
  })
})
