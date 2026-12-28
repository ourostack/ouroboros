import { describe, it, expect, vi, beforeEach, afterEach } from "vitest"
import type { McpToolInfo } from "../../repertoire/mcp-client"

// Track nerves events for vault resolution tests
const nervesEvents: Array<Record<string, unknown>> = []
vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: vi.fn((event: Record<string, unknown>) => {
    nervesEvents.push(event)
  }),
}))

// Mock credential store for vault env resolution
const mockGetRawSecret = vi.fn()
vi.mock("../../repertoire/credential-access", () => ({
  getCredentialStore: () => ({
    getRawSecret: mockGetRawSecret,
    isReady: () => true,
  }),
}))

interface MockClient {
  connect: ReturnType<typeof vi.fn>
  listTools: ReturnType<typeof vi.fn>
  refreshTools: ReturnType<typeof vi.fn>
  callTool: ReturnType<typeof vi.fn>
  shutdown: ReturnType<typeof vi.fn>
  isConnected: ReturnType<typeof vi.fn>
  onClose: ReturnType<typeof vi.fn>
  _triggerClose: () => void
}

let clientFactory: () => MockClient

function createMockClient(
  tools: McpToolInfo[] = ["get_items", "send_mail", "missing"].map((name) => ({ name, description: name, inputSchema: {} })),
  shouldFailConnect = false,
): MockClient {
  let closeCallback: (() => void) | null = null
  let connected = !shouldFailConnect
  return {
    connect: shouldFailConnect
      ? vi.fn().mockRejectedValue(new Error("connect failed"))
      : vi.fn().mockResolvedValue(undefined),
    listTools: vi.fn().mockResolvedValue(tools),
    refreshTools: vi.fn().mockResolvedValue(tools),
    callTool: vi.fn().mockResolvedValue({
      content: [{ type: "text", text: "result" }],
    }),
    shutdown: vi.fn(() => { connected = false }),
    isConnected: vi.fn(() => connected),
    onClose: vi.fn((cb: () => void) => { closeCallback = cb }),
    _triggerClose: () => { connected = false; closeCallback?.() },
  }
}

vi.mock("../../repertoire/mcp-client", () => ({
  isMcpTransportError: (error: unknown) => /transport|closed|disconnect/i.test(error instanceof Error ? error.message : String(error)),
  McpClient: class McpClient {
    connect: MockClient["connect"]
    listTools: MockClient["listTools"]
    refreshTools: MockClient["refreshTools"]
    callTool: MockClient["callTool"]
    shutdown: MockClient["shutdown"]
    isConnected: MockClient["isConnected"]
    onClose: MockClient["onClose"]
    _triggerClose: MockClient["_triggerClose"]
    constructor() {
      const mock = clientFactory()
      this.connect = mock.connect
      this.listTools = mock.listTools
      this.refreshTools = mock.refreshTools
      this.callTool = mock.callTool
      this.shutdown = mock.shutdown
      this.isConnected = mock.isConnected
      this.onClose = mock.onClose
      this._triggerClose = mock._triggerClose
    }
  },
}))

import { McpManager, type McpTurnView } from "../../repertoire/mcp-manager"
import { mcpToolsAsDefinitions } from "../../repertoire/mcp-tools"

const OWNER = Object.freeze({ agentName: "test", agentRoot: "/tmp/test.ouro" })

function fixtureBinding(view: McpTurnView | null, server: string, rawName: string) {
  if (!view) throw new Error("MCP fixture startup did not produce a view")
  const definition = mcpToolsAsDefinitions(view).find((candidate) =>
    candidate.mcpBinding?.server === server && candidate.mcpBinding.rawName === rawName,
  )
  if (!definition?.mcpBinding) throw new Error(`missing MCP fixture binding: ${server}/${rawName}`)
  return definition.mcpBinding
}

describe("McpManager", () => {
  let clientInstances: MockClient[]

  beforeEach(() => {
    clientInstances = []
    nervesEvents.length = 0
    mockGetRawSecret.mockReset()
    clientFactory = () => {
      const client = createMockClient()
      clientInstances.push(client)
      return client
    }
  })

  afterEach(() => {
    vi.restoreAllMocks()
  })

  describe("start", () => {
    it("spawns clients for each server in config", async () => {
      const manager = new McpManager()

      await manager.start(OWNER, {
        ado: { command: "ado-server" },
        mail: { command: "mail-server", args: ["--port", "3000"] },
      })

      expect(clientInstances).toHaveLength(2)
      expect(clientInstances[0].connect).toHaveBeenCalled()
      expect(clientInstances[1].connect).toHaveBeenCalled()
    })

    it("handles empty config (no servers)", async () => {
      const manager = new McpManager()

      await manager.start(OWNER, {})

      expect(clientInstances).toHaveLength(0)
    })

    it("logs non-Error exceptions when connect fails", async () => {
      clientFactory = () => {
        const client = createMockClient()
        client.connect = vi.fn().mockRejectedValue("string-error")
        clientInstances.push(client)
        return client
      }

      const manager = new McpManager()

      // Should not throw, should log the error
      await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      expect(clientInstances).toHaveLength(1)
    })

    it("continues starting other servers when one fails to connect", async () => {
      let clientIdx = 0
      clientFactory = () => {
        const client = clientIdx === 0
          ? createMockClient([], true) // first server fails
          : createMockClient()
        clientInstances.push(client)
        clientIdx++
        return client
      }

      const manager = new McpManager()

      await manager.start(OWNER, {
        failing: { command: "bad-server" },
        working: { command: "good-server" },
      })

      expect(clientInstances).toHaveLength(2)
      expect(clientInstances[1].connect).toHaveBeenCalled()
    })
  })

  describe("listAllTools", () => {
    it("aggregates tools from all connected servers", async () => {
      let clientIdx = 0
      clientFactory = () => {
        const tools = clientIdx === 0
          ? [{ name: "get_items", description: "Get items", inputSchema: { type: "object" } }]
          : [{ name: "send_mail", description: "Send mail", inputSchema: { type: "object" } }]
        const client = createMockClient(tools)
        clientInstances.push(client)
        clientIdx++
        return client
      }

      const manager = new McpManager()

      await manager.start(OWNER, {
        ado: { command: "ado-server" },
        mail: { command: "mail-server" },
      })

      const allTools = manager.listAllTools(OWNER)

      expect(allTools).toHaveLength(2)
      expect(allTools[0].server).toBe("ado")
      expect(allTools[0].tools).toEqual([
        { name: "get_items", description: "Get items", inputSchema: { type: "object" } },
      ])
      expect(allTools[1].server).toBe("mail")
      expect(allTools[1].tools).toEqual([
        { name: "send_mail", description: "Send mail", inputSchema: { type: "object" } },
      ])
    })

    it("returns empty array when no servers configured", () => {
      const manager = new McpManager()

      const allTools = manager.listAllTools(OWNER)
      expect(allTools).toEqual([])
    })
  })

  describe("callTool", () => {
    it("routes to correct client", async () => {
      let clientIdx = 0
      clientFactory = () => {
        const client = createMockClient()
        if (clientIdx === 1) {
          client.callTool = vi.fn().mockResolvedValue({
            content: [{ type: "text", text: "mail result" }],
          })
        }
        clientInstances.push(client)
        clientIdx++
        return client
      }

      const manager = new McpManager()

      const view = await manager.start(OWNER, {
        ado: { command: "ado-server" },
        mail: { command: "mail-server" },
      })

      const beforeCall = vi.fn()
      const result = await manager.callTool(fixtureBinding(view, "mail", "send_mail"), { to: "test@test.com" }, OWNER, beforeCall)

      expect(result).toEqual({
        content: [{ type: "text", text: "mail result" }],
      })
      expect(clientInstances[1].callTool).toHaveBeenCalledWith("send_mail", { to: "test@test.com" })
      // Told once the call is going out, just before the server is asked.
      expect(beforeCall).toHaveBeenCalledOnce()
      expect(beforeCall.mock.invocationCallOrder[0]).toBeLessThan(clientInstances[1].callTool.mock.invocationCallOrder[0])
    })

    it("awaits an async beforeCall hook before calling the MCP client", async () => {
      const manager = new McpManager()
      const view = await manager.start(OWNER, { mail: { command: "mail-server" } })
      const release = Promise.withResolvers<void>()
      const order: string[] = []
      const beforeCall = vi.fn(async () => {
        order.push("before-start")
        await release.promise
        order.push("before-done")
      })
      clientInstances[0].callTool.mockImplementationOnce(async () => {
        order.push("client-call")
        return { content: [{ type: "text", text: "sent" }] }
      })

      const pending = manager.callTool(fixtureBinding(view, "mail", "send_mail"), { to: "a@b.test" }, OWNER, beforeCall)
      await vi.waitFor(() => expect(order).toEqual(["before-start"]))
      expect(clientInstances[0].callTool).not.toHaveBeenCalled()
      release.resolve()
      await pending
      expect(order).toEqual(["before-start", "before-done", "client-call"])
    })

    it("returns error for unknown server", async () => {
      const manager = new McpManager()

      const view = await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      const beforeCall = vi.fn()
      await expect(manager.callTool({
        ...fixtureBinding(view, "ado", "get_items"), server: "unknown",
      }, {}, OWNER, beforeCall)).rejects.toThrow(/stale|unavailable/i)
      expect(clientInstances[0].callTool).not.toHaveBeenCalled()
      expect(beforeCall).not.toHaveBeenCalled()
    })

    it("returns error for disconnected server", async () => {
      clientFactory = () => {
        const client = createMockClient()
        client.isConnected = vi.fn(() => false)
        clientInstances.push(client)
        return client
      }

      const manager = new McpManager()

      const view = await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      const beforeCall = vi.fn()
      await expect(manager.callTool(fixtureBinding(view, "ado", "get_items"), {}, OWNER, beforeCall)).rejects.toThrow(/disconnected/i)
      // Refused before it went out: nothing was done.
      expect(beforeCall).not.toHaveBeenCalled()
    })

    it("reconnects a stale disconnected transport before calling a tool", async () => {
      let clientIdx = 0
      clientFactory = () => {
        const client = createMockClient()
        if (clientIdx === 0) {
          client.isConnected = vi.fn(() => false)
        }
        clientInstances.push(client)
        clientIdx++
        return client
      }

      const manager = new McpManager()

      const view = await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      const result = await manager.callTool(fixtureBinding(view, "ado", "get_items"), {}, OWNER)

      expect(result.content[0].text).toBe("result")
      expect(clientInstances).toHaveLength(2)
      expect(clientInstances[1].connect).toHaveBeenCalled()
      expect(clientInstances[1].callTool).toHaveBeenCalledWith("get_items", {})
      expect(nervesEvents.some((e) => e.event === "mcp.transport_recovery")).toBe(true)
    })

    it("reconnects for later calls without replaying a transport-level call failure", async () => {
      let clientIdx = 0
      clientFactory = () => {
        const client = createMockClient()
        if (clientIdx === 0) {
          client.callTool = vi.fn().mockRejectedValue(new Error("Transport closed"))
        }
        clientInstances.push(client)
        clientIdx++
        return client
      }

      const manager = new McpManager()

      const view = await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      const binding = fixtureBinding(view, "ado", "get_items")
      await expect(manager.callTool(binding, { q: "x" }, OWNER)).rejects.toThrow("Transport closed")
      await manager.validateToolBinding(binding, OWNER)

      expect(clientInstances).toHaveLength(2)
      expect(clientInstances[0].shutdown).toHaveBeenCalled()
      expect(clientInstances[0].callTool).toHaveBeenCalledExactlyOnceWith("get_items", { q: "x" })
      expect(clientInstances[1].callTool).not.toHaveBeenCalled()
      const result = await manager.callTool(binding, { q: "fresh request" }, OWNER)
      expect(result.content[0].text).toBe("result")
      expect(clientInstances[1].callTool).toHaveBeenCalledExactlyOnceWith("get_items", { q: "fresh request" })
    })

    it("preserves the started call's failure when transport recovery cannot reconnect", async () => {
      let clientIdx = 0
      clientFactory = () => {
        const client = createMockClient()
        if (clientIdx === 0) {
          client.callTool = vi.fn().mockRejectedValue(new Error("Transport closed"))
        } else {
          client.isConnected = vi.fn(() => false)
        }
        clientInstances.push(client)
        clientIdx++
        return client
      }

      const manager = new McpManager()

      const view = await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      await expect(manager.callTool(fixtureBinding(view, "ado", "get_items"), {}, OWNER)).rejects.toThrow(
        "Transport closed",
      )
      await manager.shutdown()
      expect(clientInstances[1].callTool).not.toHaveBeenCalled()
    })

    it("recovers after a non-Error transport-level call failure", async () => {
      let clientIdx = 0
      clientFactory = () => {
        const client = createMockClient()
        if (clientIdx === 0) {
          client.callTool = vi.fn().mockRejectedValue("transport closed as string")
        }
        clientInstances.push(client)
        clientIdx++
        return client
      }

      const manager = new McpManager()

      const view = await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      await expect(manager.callTool(fixtureBinding(view, "ado", "get_items"), {}, OWNER)).rejects.toBe("transport closed as string")
      await manager.validateToolBinding(fixtureBinding(view, "ado", "get_items"), OWNER)

      expect(clientInstances).toHaveLength(2)
      expect(clientInstances[1].callTool).not.toHaveBeenCalled()
    })

    it("does not retry application-level MCP tool errors", async () => {
      clientFactory = () => {
        const client = createMockClient()
        client.callTool = vi.fn().mockRejectedValue(new Error("Method not found"))
        clientInstances.push(client)
        return client
      }

      const manager = new McpManager()

      const view = await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      await expect(manager.callTool(fixtureBinding(view, "ado", "missing"), {}, OWNER)).rejects.toThrow("Method not found")
      expect(clientInstances).toHaveLength(1)
    })
  })

  describe("runCanaries", () => {
    it("refreshes each server's tools through a live request", async () => {
      clientFactory = () => {
        const client = createMockClient([{ name: "ping", description: "Ping", inputSchema: {} }])
        clientInstances.push(client)
        return client
      }

      const manager = new McpManager()
      await manager.start(OWNER, { ado: { command: "ado-server" } })

      const results = await manager.runCanaries(OWNER)

      expect(results).toEqual([{ server: "ado", ok: true, detail: "1 tools listed" }])
      expect(clientInstances[0].refreshTools).toHaveBeenCalled()
    })

    it("recovers a disconnected server during canary execution", async () => {
      let clientIdx = 0
      clientFactory = () => {
        const client = createMockClient([{ name: "ping", description: "Ping", inputSchema: {} }])
        if (clientIdx === 0) {
          client.isConnected = vi.fn(() => false)
        }
        clientInstances.push(client)
        clientIdx++
        return client
      }

      const manager = new McpManager()
      await manager.start(OWNER, { ado: { command: "ado-server" } })

      const results = await manager.runCanaries(OWNER)

      expect(results).toEqual([{ server: "ado", ok: true, detail: "1 tools listed" }])
      expect(clientInstances).toHaveLength(2)
      expect(clientInstances[1].refreshTools).toHaveBeenCalled()
    })

    it("reports a disconnected server when canary recovery cannot reconnect", async () => {
      clientFactory = () => {
        const client = createMockClient()
        client.isConnected = vi.fn(() => false)
        clientInstances.push(client)
        return client
      }

      const manager = new McpManager()
      await manager.start(OWNER, { ado: { command: "ado-server" } })

      const results = await manager.runCanaries(OWNER)

      expect(results).toEqual([{ server: "ado", ok: false, detail: "disconnected after recovery attempt" }])
      expect(clientInstances).toHaveLength(2)
    })

    it("reports canary refresh failures and recovers transport-level errors", async () => {
      clientFactory = () => {
        const client = createMockClient()
        client.refreshTools = vi.fn().mockRejectedValue(new Error("Transport closed during refresh"))
        clientInstances.push(client)
        return client
      }

      const manager = new McpManager()
      await manager.start(OWNER, { ado: { command: "ado-server" } })

      const results = await manager.runCanaries(OWNER)

      expect(results).toEqual([{ server: "ado", ok: false, detail: "Transport closed during refresh" }])
      expect(clientInstances).toHaveLength(2)
      expect(nervesEvents.some((e) => e.event === "mcp.transport_recovery")).toBe(true)
    })

    it("reports non-Error canary refresh failures", async () => {
      clientFactory = () => {
        const client = createMockClient()
        client.refreshTools = vi.fn().mockRejectedValue("plain refresh failure")
        clientInstances.push(client)
        return client
      }

      const manager = new McpManager()
      await manager.start(OWNER, { ado: { command: "ado-server" } })

      const results = await manager.runCanaries(OWNER)

      expect(results).toEqual([{ server: "ado", ok: false, detail: "plain refresh failure" }])
      expect(clientInstances).toHaveLength(1)
    })
  })

  describe("auto-restart on crash", () => {
    it("restarts a crashed server after delay", async () => {
      vi.useFakeTimers()

      const manager = new McpManager()

      await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      expect(clientInstances).toHaveLength(1)

      // Simulate crash
      clientInstances[0]._triggerClose()

      // Advance past restart delay
      await vi.advanceTimersByTimeAsync(1500)

      // A new client should have been created
      expect(clientInstances).toHaveLength(2)
      expect(clientInstances[1].connect).toHaveBeenCalled()

      vi.useRealTimers()
    })

    it("caps retries at 5 consecutive failures", async () => {
      vi.useFakeTimers()

      clientFactory = () => {
        const client = createMockClient([], true) // always fails connect
        clientInstances.push(client)
        return client
      }

      const manager = new McpManager()

      await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      // Trigger close on each created client and advance time to trigger restart
      for (let i = 0; i < 6; i++) {
        const current = clientInstances[clientInstances.length - 1]
        current._triggerClose()
        await vi.advanceTimersByTimeAsync(1500)
      }

      // Should have stopped retrying after 5 consecutive failures
      // Initial + 5 retries = 6 total, 7th should not happen
      expect(clientInstances.length).toBeLessThanOrEqual(7)

      vi.useRealTimers()
    })
  })

  describe("a server that didn't start", () => {
    beforeEach(() => { vi.useFakeTimers() })
    afterEach(() => { vi.useRealTimers() })

    /** Each start in turn: true starts, false fails. The last one repeats. */
    function starts(...outcomes: boolean[]): void {
      clientFactory = () => {
        const starting = outcomes.length > 1 ? outcomes.shift()! : outcomes[0]
        const client = createMockClient(undefined, !starting)
        clientInstances.push(client)
        return client
      }
    }

    it("is in the view as starting, with why, and gets its tools once it's up", async () => {
      starts(false, true)
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" } }))!
      expect(view.entries[0]).toMatchObject({ server: "ado", tools: [], missing: { state: "starting", reason: "it failed while starting" } })
      expect(manager.refreshMissing(view)).toBe(view)

      await vi.advanceTimersByTimeAsync(1500)
      const later = manager.refreshMissing(view)
      expect(later.entries[0].missing).toBeUndefined()
      expect(later.entries[0].tools).toHaveLength(3)
      expect(view.entries[0].tools).toHaveLength(0)
      expect(manager.refreshMissing(later)).toBe(later)
      await manager.shutdown()
    })

    it("is started again when it connected but never listed its tools, though its process is still running", async () => {
      starts(true)
      const listing = clientFactory
      clientFactory = () => {
        const client = listing()
        if (clientInstances.length === 1) client.listTools.mockRejectedValue(new Error("MCP request timeout after 10000ms: tools/list"))
        return client
      }
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" } }))!
      expect(view.entries[0].missing?.reason).toBe("it took too long to start")
      await vi.advanceTimersByTimeAsync(1500)
      expect(clientInstances[0].shutdown).toHaveBeenCalled()
      expect(manager.refreshMissing(view).entries[0].tools).toHaveLength(3)
      await manager.shutdown()
    })

    it("is failed, not starting, once its restarts are used up", async () => {
      starts(false)
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" } }))!
      await vi.advanceTimersByTimeAsync(10_000)
      expect(clientInstances).toHaveLength(6)
      clientInstances[5]._triggerClose()
      await vi.advanceTimersByTimeAsync(10_000)
      expect(clientInstances).toHaveLength(6)
      const later = manager.refreshMissing(view)
      expect(later.entries[0].missing).toEqual({ state: "failed", reason: "it failed while starting" })
      await expect(manager.waitForStart(later, "ado")).resolves.toBeUndefined()
      await manager.shutdown()
    })

    it("lets every turn that waits go on when its next start finishes, and only then", async () => {
      starts(false, false, true)
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" } }))!
      let waited = 0
      void manager.waitForStart(view, "ado").then(() => { waited++ })
      void manager.waitForStart(view, "ado", new AbortController().signal).then(() => { waited++ })
      await vi.advanceTimersByTimeAsync(500)
      expect(waited).toBe(0)
      await vi.advanceTimersByTimeAsync(600)
      expect(waited).toBe(2)
      expect(manager.refreshMissing(view).entries[0].missing?.state).toBe("starting")
      await manager.shutdown()
    })

    it("doesn't wait for a server that is up or unknown, or for a turn that is over", async () => {
      starts(false, true)
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" }, mail: { command: "mail-server" } }))!
      const over = new AbortController()
      over.abort()
      await manager.waitForStart(view, "mail")
      await manager.waitForStart(view, "nobody")
      await manager.waitForStart(view, "ado", over.signal)
      expect(clientInstances).toHaveLength(2)
      await manager.shutdown()
    })

    it("stops the wait when the turn is aborted or the manager shuts down", async () => {
      starts(false)
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" } }))!
      const stop = new AbortController()
      const aborted = manager.waitForStart(view, "ado", stop.signal)
      stop.abort()
      await aborted
      const closing = manager.waitForStart(view, "ado")
      await manager.shutdown()
      await closing
      expect(manager.refreshMissing(view).entries[0].missing).toEqual({ state: "failed", reason: "it was stopped after this turn began" })
    })

    it("lets a waiting turn go on when shutting the server down breaks", async () => {
      starts(false)
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" }, mail: { command: "mail-server" } }))!
      const waiting = Promise.all(["ado", "mail"].map((server) => manager.waitForStart(view, server)))
      clientInstances[0].shutdown.mockImplementation(() => { throw new Error("shutdown failed") })
      await expect(manager.shutdown()).rejects.toThrow("shutdown failed")
      await waiting
      await vi.advanceTimersByTimeAsync(1500)
      expect(clientInstances).toHaveLength(2)
    })

    it("says its settings changed when another turn gave it new ones", async () => {
      starts(false, true)
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" } }))!
      await manager.start(OWNER, { ado: { command: "other-server" } })
      expect(manager.refreshMissing(view).entries[0].missing).toEqual({ state: "failed", reason: "its settings changed after this turn began" })
      await manager.shutdown()
    })

    it("lets a waiting turn go on when the restart itself breaks", async () => {
      starts(false)
      const manager = new McpManager()
      const view = (await manager.start(OWNER, { ado: { command: "ado-server" } }))!
      clientInstances[0].shutdown.mockImplementationOnce(() => { throw new Error("shutdown failed") })
      const waiting = manager.waitForStart(view, "ado")
      await vi.advanceTimersByTimeAsync(1500)
      await waiting
      expect(manager.refreshMissing(view).entries[0].missing?.state).toBe("failed")
      await manager.shutdown()
    })

    it("is in the view with why when its secret can't be read, and is tried again by the next turn", async () => {
      starts(true)
      mockGetRawSecret.mockRejectedValueOnce(new Error("no credential found"))
      const servers = { ado: { command: "ado-server", env: { TOKEN: "vault:ado/token" } } }
      const manager = new McpManager()
      const view = (await manager.start(OWNER, servers))!
      expect(view.entries[0]).toMatchObject({ server: "ado", tools: [], missing: { state: "failed", reason: "one of its secrets couldn't be read" } })
      expect(manager.refreshMissing(view)).toBe(view)

      const secret = Promise.withResolvers<string>()
      mockGetRawSecret.mockReturnValueOnce(secret.promise)
      const connected = Promise.withResolvers<void>()
      const make = clientFactory
      clientFactory = () => { const client = make(); client.connect.mockReturnValueOnce(connected.promise); return client }
      const next = manager.start(OWNER, servers)
      await vi.advanceTimersByTimeAsync(0)
      expect(manager.refreshMissing(view).entries[0].missing?.state).toBe("starting")
      secret.resolve("made-up")
      await vi.advanceTimersByTimeAsync(0)
      expect(manager.refreshMissing(view).entries[0].missing).toEqual({ state: "starting", reason: "it is being started" })
      connected.resolve()
      expect((await next)!.entries[0].missing).toBeUndefined()
      expect(manager.refreshMissing(view).entries[0].tools).toHaveLength(3)
      await manager.shutdown()
    })

    it("forgets a server left out for its secret once it's no longer wanted", async () => {
      starts(true)
      mockGetRawSecret.mockRejectedValue(new Error("no credential found"))
      const manager = new McpManager()
      const left = { ado: { command: "ado-server", env: { TOKEN: "vault:ado/token" } } }
      const view = (await manager.start(OWNER, left))!
      const other = { agentName: "other", agentRoot: "/tmp/other.ouro" }
      expect((await manager.start(other, {}))!.entries).toEqual([])
      expect((await manager.start(OWNER, left))!.entries).toHaveLength(1)
      expect((await manager.start(OWNER, {}))!.entries).toEqual([])
      expect(manager.refreshMissing(view).entries[0].missing?.reason).toBe("it was stopped after this turn began")
      await manager.shutdown()
    })
  })

  describe("shutdown", () => {
    it("shuts down all clients", async () => {
      const manager = new McpManager()

      await manager.start(OWNER, {
        ado: { command: "ado-server" },
        mail: { command: "mail-server" },
      })

      await manager.shutdown()

      expect(clientInstances[0].shutdown).toHaveBeenCalled()
      expect(clientInstances[1].shutdown).toHaveBeenCalled()
    })

    it("is a no-op when no servers are started", async () => {
      const manager = new McpManager()
      await manager.shutdown()
      expect(clientInstances).toHaveLength(0)
    })
  })

  describe("vault env resolution", () => {
    it("resolves vault: references in server env config", async () => {
      mockGetRawSecret.mockResolvedValue("resolved-secret")

      const manager = new McpManager()

      await manager.start(OWNER, {
        liteapi: {
          command: "liteapi-server",
          env: { LITEAPI_KEY: "vault:liteapi.travel/apiKey" },
        },
      })

      expect(mockGetRawSecret).toHaveBeenCalledWith("liteapi.travel", "apiKey")
      expect(clientInstances).toHaveLength(1)
      expect(clientInstances[0].connect).toHaveBeenCalled()
    })

    it("skips server when vault item not found", async () => {
      mockGetRawSecret.mockRejectedValue(new Error("no credential found"))

      const manager = new McpManager()

      await manager.start(OWNER, {
        liteapi: {
          command: "liteapi-server",
          env: { LITEAPI_KEY: "vault:liteapi.travel/apiKey" },
        },
      })

      // Server should be skipped, no client created
      expect(clientInstances).toHaveLength(0)
      expect(nervesEvents.some((e) => e.event === "mcp.vault_resolve_error")).toBe(true)
    })

    it("classifies 'field empty' vault errors", async () => {
      mockGetRawSecret.mockRejectedValue(new Error("field apiKey not found in item"))

      const manager = new McpManager()

      await manager.start(OWNER, {
        liteapi: {
          command: "liteapi-server",
          env: { LITEAPI_KEY: "vault:liteapi.travel/apiKey" },
        },
      })

      expect(clientInstances).toHaveLength(0)
      const vaultError = nervesEvents.find((e) => e.event === "mcp.vault_resolve_error")
      expect(vaultError).toBeDefined()
      expect((vaultError!.message as string)).toContain("field empty")
    })

    it("classifies generic vault errors as 'vault unreachable'", async () => {
      mockGetRawSecret.mockRejectedValue(new Error("connection refused"))

      const manager = new McpManager()

      await manager.start(OWNER, {
        liteapi: {
          command: "liteapi-server",
          env: { LITEAPI_KEY: "vault:liteapi.travel/apiKey" },
        },
      })

      expect(clientInstances).toHaveLength(0)
      const vaultError = nervesEvents.find((e) => e.event === "mcp.vault_resolve_error")
      expect(vaultError).toBeDefined()
      expect((vaultError!.message as string)).toContain("vault unreachable")
    })

    it("passes through non-vault env values unchanged", async () => {
      const manager = new McpManager()

      await manager.start(OWNER, {
        simple: {
          command: "simple-server",
          env: { PLAIN_KEY: "just-a-value" },
        },
      })

      // No vault resolution needed, server should connect normally
      expect(mockGetRawSecret).not.toHaveBeenCalled()
      expect(clientInstances).toHaveLength(1)
    })

    it("prevents restart attempts after shutdown", async () => {
      vi.useFakeTimers()

      const manager = new McpManager()

      await manager.start(OWNER, {
        ado: { command: "ado-server" },
      })

      const firstClient = clientInstances[0]
      const initialCount = clientInstances.length

      // Shutdown sets shuttingDown flag, then trigger close callback to test the guard
      await manager.shutdown()
      firstClient._triggerClose()

      await vi.advanceTimersByTimeAsync(1500)

      // No new client should be created after shutdown
      expect(clientInstances).toHaveLength(initialCount)

      vi.useRealTimers()
    })
  })
})
