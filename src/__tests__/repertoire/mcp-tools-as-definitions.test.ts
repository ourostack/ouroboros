import { afterEach, describe, it, expect, vi, beforeEach } from "vitest"
import { makeMcpView as makeMockMcpManager, MCP_CONTEXT, MCP_OWNER, shutdownMcpFixtures } from "./mcp-fixture"

// Track nerves events
const nervesEvents: Array<Record<string, unknown>> = []
vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: vi.fn((event: Record<string, unknown>) => {
    nervesEvents.push(event)
  }),
}))

import { mcpToolsAsDefinitions, splitMcpContent } from "../../repertoire/mcp-tools"
import { useRelationshipRoles } from "../test-helpers/relationship-roles"

useRelationshipRoles()
afterEach(shutdownMcpFixtures)

describe("mcpToolsAsDefinitions", () => {
  beforeEach(() => {
    vi.clearAllMocks()
    nervesEvents.length = 0
  })

  it("returns empty array when mcpManager has no servers", () => {
    const mgr = makeMockMcpManager([])
    const result = mcpToolsAsDefinitions(mgr)
    expect(result).toEqual([])
  })

  it("returns empty array when mcpManager is null/undefined", () => {
    expect(Reflect.apply(mcpToolsAsDefinitions, undefined, [null])).toEqual([])
    expect(Reflect.apply(mcpToolsAsDefinitions, undefined, [undefined])).toEqual([])
  })

  it("converts a single server's tools into ToolDefinition[] with {server}_{tool} naming", () => {
    const mgr = makeMockMcpManager([{
      server: "browser",
      tools: [
        { name: "navigate", description: "Navigate to URL", inputSchema: { type: "object", properties: { url: { type: "string" } } } },
        { name: "screenshot", description: "Take screenshot", inputSchema: { type: "object", properties: {} } },
      ],
    }])

    const result = mcpToolsAsDefinitions(mgr)

    expect(result).toHaveLength(2)
    expect(result[0].tool.function.name).toBe("browser_navigate")
    expect(result[0].tool.function.description).toBe("Navigate to URL")
    expect(result[0].tool.function.parameters).toEqual({ type: "object", properties: { url: { type: "string" } } })
    expect(result[0].mcpServer).toBe("browser")
    expect(result[0].riskProfile).toEqual({
      mutates: "external_side_effect",
      risk: "high",
      reason: "MCP tools may mutate external systems",
    })

    expect(result[1].tool.function.name).toBe("browser_screenshot")
    expect(result[1].tool.function.description).toBe("Take screenshot")
    expect(result[1].mcpServer).toBe("browser")
  })

  it("marks a tool that only looks things up, by its hint or its name, and leaves what it may do as it was", () => {
    const tool = (name: string, readOnlyHint?: boolean) => ({ name, description: name, inputSchema: { type: "object" }, ...(readOnlyHint === undefined ? {} : { annotations: { readOnlyHint } }) })
    const lookups = [tool("anything", true), tool("search_guests"), tool("getRun"), tool("guest_lookup"), tool("guests_list")]
    const changes = [tool("search_guests_and_tell", undefined), tool("find_or_create_guest"), tool("list_guests_once", false), tool("create_search"), tool("invite_guest"), tool("status_update"), tool("search_replace"), tool("query_execute"), tool("start_search"), tool("clear_search")]
    for (const source of ["plugin", "builtin"] as const) {
      const definitions = mcpToolsAsDefinitions(makeMockMcpManager([{ server: "guests", source, ...(source === "plugin" ? { pluginId: "guests" } : {}), tools: [...lookups, ...changes] }]))
      expect(definitions.filter((definition) => definition.looksUp).map((definition) => definition.mcpBinding!.rawName)).toEqual(lookups.map(({ name }) => name))
      const trusted = source === "builtin" ? ["anything"] : []
      for (const definition of definitions) expect(definition.riskProfile).toMatchObject(trusted.includes(definition.mcpBinding!.rawName) ? { mutates: "none", risk: "low" } : { mutates: "external_side_effect", risk: "high" })
    }
  })

  it("names the built-in Desk's tools mcp__<server>__<tool>, trusts its read-only hints and marks its writes as desk changes", () => {
    const mgr = makeMockMcpManager([{
      server: "desk-ari",
      source: "desk",
      pluginId: "desk",
      tools: [
        { name: "desk_status", description: "Status", inputSchema: { type: "object" }, annotations: { readOnlyHint: true } },
        { name: "task_update", description: "Update", inputSchema: { type: "object" } },
      ],
    }])
    const [status, update] = mcpToolsAsDefinitions(mgr)
    expect(status.tool.function.name).toBe("mcp__desk-ari__desk_status")
    expect(status.riskProfile).toEqual({ mutates: "none", risk: "low", reason: "read-only tool from the agent's own MCP server" })
    expect(update.tool.function.name).toBe("mcp__desk-ari__task_update")
    expect(update.riskProfile).toEqual({
      mutates: "durable_state_write",
      risk: "high",
      reason: "changes a desk through Desk, which commits and pushes the change",
    })
  })

  it("converts multiple servers' tools, each prefixed with server name", () => {
    const mgr = makeMockMcpManager([
      { server: "browser", tools: [{ name: "navigate", description: "Nav", inputSchema: { type: "object" } }] },
      { server: "duffel", tools: [{ name: "search_flights", description: "Search", inputSchema: { type: "object" } }] },
    ])

    const result = mcpToolsAsDefinitions(mgr)

    expect(result).toHaveLength(2)
    expect(result[0].tool.function.name).toBe("browser_navigate")
    expect(result[0].mcpServer).toBe("browser")
    expect(result[1].tool.function.name).toBe("duffel_search_flights")
    expect(result[1].mcpServer).toBe("duffel")
  })

  it("uses fallback description when tool has no description", () => {
    const mgr = makeMockMcpManager([{
      server: "myserver",
      tools: [{ name: "ping", description: "", inputSchema: { type: "object" } }],
    }])

    const result = mcpToolsAsDefinitions(mgr)
    expect(result[0].tool.function.description).toBe("MCP tool: ping (server: myserver)")
  })

  it("uses fallback inputSchema when tool has no inputSchema", () => {
    const tool = { name: "ping", description: "Ping", inputSchema: {} }
    Reflect.deleteProperty(tool, "inputSchema")
    const mgr = makeMockMcpManager([{
      server: "myserver",
      tools: [tool],
    }])

    const result = mcpToolsAsDefinitions(mgr)
    expect(result[0].tool.function.parameters).toEqual({ type: "object", properties: {} })
  })

  it("generated handler calls the owned manager with its advertised binding and returns concatenated text", async () => {
    const mgr = makeMockMcpManager(
      [{ server: "browser", tools: [{ name: "navigate", description: "Nav", inputSchema: { type: "object" } }] }],
      { content: [{ type: "text", text: "hello " }, { type: "text", text: "world" }] },
    )

    const result = mcpToolsAsDefinitions(mgr)
    const output = await result[0].handler({ url: "https://example.com" }, MCP_CONTEXT)

    expect(mgr.manager.callTool).toHaveBeenCalledWith(
      expect.objectContaining({ ...MCP_OWNER, server: "browser", rawName: "navigate", surfacedName: "browser_navigate" }),
      { url: "https://example.com" }, MCP_OWNER, undefined,
    )
    expect(output).toBe("hello world")
  })

  it("handler returns JSON for non-text content items", async () => {
    const mgr = makeMockMcpManager(
      [{ server: "browser", tools: [{ name: "screenshot", description: "SS", inputSchema: { type: "object" } }] }],
      { content: [{ type: "image", text: "" }, { type: "text", text: "done" }] },
    )

    const result = mcpToolsAsDefinitions(mgr)
    const output = await result[0].handler({}, MCP_CONTEXT)

    // Non-text items with empty text still get concatenated, but the full result goes through
    expect(typeof output).toBe("string")
  })

  it("hands MCP image content to the engine's image sink and returns the text", async () => {
    const mgr = makeMockMcpManager(
      [{ server: "housesitter", tools: [{ name: "sitter_screenshot", description: "SS", inputSchema: { type: "object" } }] }],
      { content: [
        { type: "text", text: "front door camera" },
        { type: "image", data: "iVBORw0KGgo=", mimeType: "image/png" },
        { type: "image", data: "/9j/4AAQ", mimeType: "image/jpeg" },
      ] },
    )
    const attachToolImages = vi.fn()

    const [tool] = mcpToolsAsDefinitions(mgr)
    const output = await tool.handler({}, { ...MCP_CONTEXT, attachToolImages })

    expect(output).toBe("front door camera")
    expect(attachToolImages).toHaveBeenCalledWith([
      { data: "iVBORw0KGgo=", mimeType: "image/png" },
      { data: "/9j/4AAQ", mimeType: "image/jpeg" },
    ])
  })

  it("says images were returned when the caller has no image sink", async () => {
    const imageOnly = makeMockMcpManager(
      [{ server: "housesitter", tools: [{ name: "sitter_look", description: "Look", inputSchema: { type: "object" } }] }],
      { content: [{ type: "image", data: "iVBORw0KGgo=", mimeType: "image/png" }] },
    )
    const withText = makeMockMcpManager(
      [{ server: "housesitter", tools: [{ name: "sitter_look", description: "Look", inputSchema: { type: "object" } }] }],
      { content: [{ type: "text", text: "kitchen" }, { type: "image", data: "iVBORw0KGgo=", mimeType: "image/png" }] },
    )

    expect(await mcpToolsAsDefinitions(imageOnly)[0].handler({}, MCP_CONTEXT))
      .toBe("[1 image(s) returned, but this caller can't receive images]")
    expect(await mcpToolsAsDefinitions(withText)[0].handler({}, MCP_CONTEXT))
      .toBe("kitchen\n\n[1 image(s) returned, but this caller can't receive images]")
  })

  it("splitMcpContent keeps only well-formed image parts", () => {
    expect(splitMcpContent([
      { type: "text", text: "a" },
      { type: "text" },
      { type: "image", data: "x", mimeType: "image/png" },
      { type: "image", data: "x" },
      { type: "image", mimeType: "image/png" },
      { type: "image", data: "x", mimeType: "text/plain" },
      { type: "audio", data: "x", mimeType: "audio/wav" },
    ])).toEqual({ text: "a", images: [{ data: "x", mimeType: "image/png" }] })
  })

  it("handler preserves an indeterminate effect when callTool fails", async () => {
    const mgr = makeMockMcpManager(
      [{ server: "browser", tools: [{ name: "navigate", description: "Nav", inputSchema: { type: "object" } }] }],
      undefined,
      new Error("connection refused"),
    )

    const result = mcpToolsAsDefinitions(mgr)
    await expect(result[0].handler({ url: "https://example.com" }, MCP_CONTEXT)).rejects.toMatchObject({
      kind: "handler_indeterminate",
      message: "[mcp error] browser/navigate: connection refused",
    })
  })

  it("emits nerves events for MCP tool start/end on success", async () => {
    const mgr = makeMockMcpManager(
      [{ server: "browser", tools: [{ name: "navigate", description: "Nav", inputSchema: { type: "object" } }] }],
      { content: [{ type: "text", text: "ok" }] },
    )

    const result = mcpToolsAsDefinitions(mgr)
    await result[0].handler({ url: "https://example.com" }, MCP_CONTEXT)

    const startEvent = nervesEvents.find((e) => e.event === "mcp.tool_start")
    const endEvent = nervesEvents.find((e) => e.event === "mcp.tool_end")
    expect(startEvent).toBeDefined()
    expect(startEvent!.component).toBe("repertoire")
    expect((startEvent!.meta as Record<string, unknown>).server).toBe("browser")
    expect((startEvent!.meta as Record<string, unknown>).tool).toBe("navigate")
    expect(endEvent).toBeDefined()
    expect(endEvent!.component).toBe("repertoire")
  })

  it("emits nerves events for MCP tool start/error on failure", async () => {
    const mgr = makeMockMcpManager(
      [{ server: "browser", tools: [{ name: "navigate", description: "Nav", inputSchema: { type: "object" } }] }],
      undefined,
      new Error("timeout"),
    )

    const result = mcpToolsAsDefinitions(mgr)
    await expect(result[0].handler({}, MCP_CONTEXT)).rejects.toMatchObject({ kind: "handler_indeterminate" })

    const startEvent = nervesEvents.find((e) => e.event === "mcp.tool_start")
    const errorEvent = nervesEvents.find((e) => e.event === "mcp.tool_error")
    expect(startEvent).toBeDefined()
    expect(errorEvent).toBeDefined()
    expect(errorEvent!.level).toBe("error")
    expect((errorEvent!.meta as Record<string, unknown>).reason).toBe("timeout")
  })

  it("handler handles non-Error throw values", async () => {
    const mgr = makeMockMcpManager([{
        server: "broken",
        tools: [{ name: "crash", description: "Crash", inputSchema: { type: "object" } }],
      }], undefined, "string-error-value")

    const result = mcpToolsAsDefinitions(mgr)
    await expect(result[0].handler({}, MCP_CONTEXT)).rejects.toMatchObject({
      kind: "handler_indeterminate",
      message: "[mcp error] broken/crash: string-error-value",
    })
  })

  it("tool definition has type 'function'", () => {
    const mgr = makeMockMcpManager([{
      server: "test",
      tools: [{ name: "ping", description: "Ping", inputSchema: { type: "object" } }],
    }])

    const result = mcpToolsAsDefinitions(mgr)
    expect(result[0].tool.type).toBe("function")
  })

  it("marks MCP tools as high-risk external side effects by default", () => {
    const mgr = makeMockMcpManager([{
      server: "calendar",
      tools: [{ name: "create_event", description: "Create event", inputSchema: { type: "object" } }],
    }])

    const result = mcpToolsAsDefinitions(mgr)

    expect(result[0].riskProfile).toEqual({
      mutates: "external_side_effect",
      risk: "high",
      reason: "MCP tools may mutate external systems",
    })
  })

  it("treats a read-only hint as low risk only from the agent's own servers", () => {
    const tools = [
      { name: "lookup", description: "Look up", inputSchema: { type: "object" }, annotations: { readOnlyHint: true } },
      { name: "grab", description: "Grab", inputSchema: { type: "object" }, annotations: { readOnlyHint: false } },
    ]
    const own = mcpToolsAsDefinitions(makeMockMcpManager([{ server: "media", tools }]))
    expect(own[0].riskProfile).toEqual({ mutates: "none", risk: "low", reason: "read-only tool from the agent's own MCP server" })
    expect(own[1].riskProfile).toMatchObject({ risk: "high" })
    const plugin = mcpToolsAsDefinitions(makeMockMcpManager([{ server: "desk", pluginId: "desk", tools }]))
    expect(plugin[0].riskProfile).toMatchObject({ risk: "high" })
    const runtime = mcpToolsAsDefinitions(makeMockMcpManager([{ server: "rt", source: "runtime", tools }]))
    expect(runtime[0].riskProfile).toMatchObject({ risk: "high" })
  })

  it("gives each MCP tool an Ouro AX card, read only when its own server marks it read-only", () => {
    const tools = [
      { name: "lookup", description: "Look up a record. It reads only.", inputSchema: { type: "object" }, annotations: { readOnlyHint: true } },
      { name: "grab", inputSchema: { type: "object" } },
    ]
    const own = mcpToolsAsDefinitions(makeMockMcpManager([{ server: "media", tools }]))
    expect(own[0].ax).toEqual({ id: "tool:media_lookup", group: "mcp:media", when: "Pick this to use media's lookup tool: Look up a record.", effect: "read", errors: [] })
    expect(own[1].ax).toEqual({ id: "tool:media_grab", group: "mcp:media", when: "Pick this to use media's grab tool.", effect: "write", errors: [] })
    const plugin = mcpToolsAsDefinitions(makeMockMcpManager([{ server: "desk", pluginId: "desk", tools }]))
    expect(plugin[0].ax).toMatchObject({ id: "tool:mcp__desk__lookup", effect: "write" })
  })

  describe("double-prefix avoidance", () => {
    it("skips prefix when tool name already starts with server name (e.g. browser_navigate)", () => {
      const mgr = makeMockMcpManager([{
        server: "browser",
        tools: [{ name: "browser_navigate", description: "Navigate", inputSchema: { type: "object" } }],
      }])

      const result = mcpToolsAsDefinitions(mgr)
      expect(result[0].tool.function.name).toBe("browser_navigate")
    })

    it("still prefixes when tool name does NOT start with server name", () => {
      const mgr = makeMockMcpManager([{
        server: "duffel",
        tools: [{ name: "search_flights", description: "Search", inputSchema: { type: "object" } }],
      }])

      const result = mcpToolsAsDefinitions(mgr)
      expect(result[0].tool.function.name).toBe("duffel_search_flights")
    })

    it("still prefixes when server is a prefix of tool name but not at underscore boundary (server='b', tool='browser_navigate')", () => {
      const mgr = makeMockMcpManager([{
        server: "b",
        tools: [{ name: "browser_navigate", description: "Navigate", inputSchema: { type: "object" } }],
      }])

      const result = mcpToolsAsDefinitions(mgr)
      expect(result[0].tool.function.name).toBe("b_browser_navigate")
    })

    it("returns just the tool name when it exactly equals the server name", () => {
      const mgr = makeMockMcpManager([{
        server: "browser",
        tools: [{ name: "browser", description: "Browser tool", inputSchema: { type: "object" } }],
      }])

      const result = mcpToolsAsDefinitions(mgr)
      expect(result[0].tool.function.name).toBe("browser")
    })
  })

  // W6 Unit 9: plugin-sourced servers use the Anthropic public naming
  // convention `mcp__<server>__<tool>`, matching the desk-section.ts prompt
  // and Claude Code's external convention. Builtin servers keep the legacy
  // `<server>_<tool>` shape for backward compatibility.
  describe("plugin-sourced server naming (mcp__<server>__<tool>)", () => {
    it("names plugin tools as mcp__<server>__<tool>", () => {
      const mgr = makeMockMcpManager([{
        server: "desk",
        pluginId: "desk",
        tools: [
          { name: "task_create", description: "Create a task", inputSchema: { type: "object" } },
          { name: "desk_search", description: "Search desk", inputSchema: { type: "object" } },
        ],
      }])

      const result = mcpToolsAsDefinitions(mgr)
      expect(result).toHaveLength(2)
      expect(result[0].tool.function.name).toBe("mcp__desk__task_create")
      // Plugin servers do NOT strip pre-existing server prefix — the mcp__ form
      // is canonical and unambiguous.
      expect(result[1].tool.function.name).toBe("mcp__desk__desk_search")
      expect(result[0].mcpServer).toBe("desk")
    })

    it("handler calls callTool with the original tool name (not the prefixed one)", async () => {
      const mgr = makeMockMcpManager([{
        server: "desk",
        pluginId: "desk",
        tools: [{ name: "task_create", description: "x", inputSchema: { type: "object" } }],
      }], { content: [{ type: "text", text: "ok" }] })

      const result = mcpToolsAsDefinitions(mgr)
      await result[0].handler({}, MCP_CONTEXT)
      // mgr.callTool gets called with the un-prefixed name
      expect(mgr.manager.callTool).toHaveBeenCalledWith(
        expect.objectContaining({ ...MCP_OWNER, server: "desk", rawName: "task_create", source: "plugin" }),
        {}, MCP_OWNER, undefined,
      )
    })

    it("mixes builtin (no pluginId) + plugin tools in one listing", () => {
      const mgr = makeMockMcpManager([
        {
          server: "calc",
          tools: [{ name: "add", description: "Add", inputSchema: { type: "object" } }],
        },
        {
          server: "desk",
          pluginId: "desk",
          tools: [{ name: "task_create", description: "Create", inputSchema: { type: "object" } }],
        },
      ])

      const result = mcpToolsAsDefinitions(mgr)
      expect(result.map((r) => r.tool.function.name).sort()).toEqual([
        "calc_add",
        "mcp__desk__task_create",
      ])
    })
  })

  it("refuses an owner-only write from a caller who is not the owner, before it reaches the server", async () => {
    const mgr = makeMockMcpManager(
      [{ server: "media", tools: [{ name: "media_quality_profile", description: "q", inputSchema: { type: "object", properties: { dry_run: { type: "boolean" } } } }] }],
      { content: [{ type: "text", text: "ok" }] },
    )
    const [tool] = mcpToolsAsDefinitions(mgr)
    const peer = { ...MCP_CONTEXT, relationshipAuthorization: { profileId: "sanctuary-agent-peer", authorizedContextScopes: [], advertisedToolNames: [], authorizeTool: () => ({ allowed: false as const, reason: "x" }) } }
    await expect(tool.handler({ kind: "movie", dry_run: false }, peer as any)).rejects.toMatchObject({ name: "McpCallRejectedError" })
    // Only dry_run true is a dry run (spec R12): an omitted dry_run is refused too.
    await expect(tool.handler({ kind: "movie" }, peer as any)).rejects.toMatchObject({ name: "McpCallRejectedError" })
    await expect(tool.handler({ kind: "movie", dry_run: true }, peer as any)).resolves.toBe("ok")
  })
})
