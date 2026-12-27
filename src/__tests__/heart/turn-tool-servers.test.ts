import { afterEach, describe, expect, it, vi } from "vitest"
import { TurnToolServers } from "../../heart/turn-tool-servers"
import type { McpServerView, McpTurnView } from "../../repertoire/mcp-manager"
import { makeMcpView, shutdownMcpFixtures } from "../repertoire/mcp-fixture"

const starting = { state: "starting" as const, reason: "it took too long to start" }

function viewOf(...servers: Array<{ server: string; missing?: McpServerView["missing"]; pluginId?: string; tools?: McpServerView["tools"] }>): McpTurnView {
  const view = makeMcpView(servers.map((entry) => ({ server: entry.server, tools: [], pluginId: entry.pluginId })))
  return { ...view, entries: view.entries.map((entry, index) => ({ ...entry, ...servers[index] })) }
}

describe("the tool servers a turn began without", () => {
  afterEach(shutdownMcpFixtures)

  it("has nothing to say or do when every server is up, or there are none", async () => {
    for (const view of [undefined, viewOf({ server: "ado" })]) {
      const servers = new TurnToolServers(view, () => true)
      expect(servers.view).toBe(view)
      expect(servers.refresh()).toBe(false)
      expect(servers.note(new Map())).toBeNull()
      expect(await servers.waitFor(["ado_get"])).toBe(false)
    }
  })

  it("finds the server a tool's name belongs to, the closest one when two fit", () => {
    const servers = new TurnToolServers(viewOf({ server: "ado", missing: starting }, { server: "ado_test", missing: starting }, { server: "desk", pluginId: "desk", missing: starting }), () => true)
    expect(servers.serverFor("ado_get")?.server).toBe("ado")
    expect(servers.serverFor("ado_test_get")?.server).toBe("ado_test")
    expect(servers.serverFor("mcp__desk__task_create")?.server).toBe("desk")
    expect(servers.serverFor("shell")).toBeUndefined()
  })

  it("doesn't wait on, or name, a tool the turn may not use", async () => {
    const tool = (name: string) => ({ name, description: name, inputSchema: {} })
    const view = viewOf({ server: "media", missing: starting })
    vi.spyOn(view.manager, "refreshMissing").mockReturnValue(viewOf({ server: "media", tools: [tool("queue"), tool("delete")] }))
    const wait = vi.spyOn(view.manager, "waitForStart").mockResolvedValue(undefined)
    const servers = new TurnToolServers(view, (fits) => ["media_queue"].some(fits))
    expect(servers.serverFor("media_queue")?.server).toBe("media")
    expect(servers.serverFor("media_delete")).toBeUndefined()
    expect(await servers.waitFor(["media_delete"])).toBe(false)
    expect(wait).not.toHaveBeenCalled()
    expect(servers.refresh()).toBe(true)
    expect(servers.note(new Map([["media_queue", { mcpServer: "media" }], ["shell", {}]]))).toBe('[runtime] The tool server "media" is up now, and its tools are here: media_queue.')
    expect([servers.joinedLate("media"), servers.joinedLate("ado"), servers.joinedLate(undefined)]).toEqual([true, false, false])
  })

  it("says a server that came up has no tools when it has none, and says it once", () => {
    const view = viewOf({ server: "ado", missing: starting })
    vi.spyOn(view.manager, "refreshMissing").mockReturnValue(viewOf({ server: "ado" }))
    const servers = new TurnToolServers(view, () => true)
    expect(servers.refresh()).toBe(true)
    expect(servers.note(new Map())).toBe('[runtime] The tool server "ado" is up now, and it has no tools for this turn.')
    servers.told()
    expect(servers.note(new Map())).toBeNull()
  })
})
