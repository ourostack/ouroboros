import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { getChannelCapabilities } from "@ouro.bot/friends"
import { resetIdentity, setAgentName } from "../../heart/identity"
import { loadRelationshipCapabilityRegistry } from "../../repertoire/relationship-authorization"
import { baseToolDefinitions, restTool, type ToolContext, type ToolDefinition } from "../../repertoire/tools-base"
import { buildToolResultSummary, execTool, executeTool, getToolsForChannel, preflightToolCall, reduceToolSelection, resolveToolDefinition, selectToolsForChannel, ToolSelectionError } from "../../repertoire/tools"
import { McpCallRejectedError, mcpToolsAsDefinitions } from "../../repertoire/mcp-tools"
import { teamsToolDefinitions } from "../../repertoire/tools-teams"
import { makeMcpView, MCP_CONTEXT, MCP_OWNER, shutdownMcpFixtures } from "./mcp-fixture"
import * as identity from "../../heart/identity"
import * as guardrails from "../../repertoire/guardrails"
import { SAMPLE_BUNDLE, sampleToolsWithCeiling, useSampleProduct } from "../test-helpers/sample-product"

// These turns are the sample product's agent's, so the product is loaded as on its image. Its rule for a household friend
// or an event turn is a ceiling: only what the packaged profile lists, whatever the turn's own list says.
const registry = loadRelationshipCapabilityRegistry(SAMPLE_BUNDLE)
useSampleProduct({ tools: sampleToolsWithCeiling })

const OWNER_ADDITIONS = [
  "shell", "shell_status", "shell_tail", "read_file", "write_file", "edit_file", "glob", "grep",
  "web_search", "search_facts", "consult_diary", "consult_notes", "get_friend_note",
  "session_summary", "query_session", "set_reasoning_effort", "restart_runtime", "revive_sense",
]
const temporaryDefinitions: ToolDefinition[] = []

function relationshipContext(profileId: string, extra: string[] = []): ToolContext {
  return {
    ...MCP_CONTEXT, agentName: "caretaker",
    relationshipAuthorization: {
      profileId,
      authorizedContextScopes: [],
      advertisedToolNames: [...registry.profiles[profileId]!.toolNames, ...extra],
      authorizeTool: vi.fn(async () => ({ allowed: true, receiptId: "relationship-fixture", profileVersion: 8 })),
    },
  }
}

function schemas(context: ToolContext, view?: ReturnType<typeof makeMcpView>, capabilities?: ReadonlySet<string>) {
  return Reflect.apply(getToolsForChannel, undefined, [
    getChannelCapabilities(context.relationshipAuthorization?.profileId === "sample-event" ? "inner" : "telegram"),
    undefined, undefined, capabilities, view, undefined, context,
  ]) as ReturnType<typeof getToolsForChannel>
}

function addProbe() {
  const handler = vi.fn(async () => "handler ran")
  const definition: ToolDefinition = {
    tool: {
      type: "function",
      function: {
        name: "turn_selection_probe",
        description: "Read the controlled fixture",
        parameters: {
          type: "object", properties: { value: { type: "string" } },
          required: ["value"], additionalProperties: false,
        },
      },
    },
    handler,
  }
  baseToolDefinitions.push(definition)
  temporaryDefinitions.push(definition)
  return { definition, handler }
}

describe("settle's check-back", () => {
  beforeEach(() => setAgentName("caretaker"))
  afterEach(() => resetIdentity())
  const settleProperties = (context: ToolContext) =>
    Object.keys((schemas(context).find((tool) => tool.function.name === "settle")!.function.parameters as { properties: object }).properties)

  it("offers check_back_at and condition wherever await_condition is offered", () => {
    for (const profileId of ["sample-owner", "sample-household", "sample-agent-peer"]) {
      expect(settleProperties(relationshipContext(profileId))).toEqual(["answer", "intent", "check_back_at", "condition"])
    }
    const settle = schemas(relationshipContext("sample-owner")).find((tool) => tool.function.name === "settle")!
    expect(settle.function.description).toMatch(/^delivers answer to the person.* with check_back_at and condition, it also files an await that wakes at that time/)
  })

  it("offers plain settle to a turn that may not file await_condition", () => {
    const context = relationshipContext("sample-household")
    const authorization = context.relationshipAuthorization!
    const withoutAwait = { ...context, relationshipAuthorization: { ...authorization, advertisedToolNames: authorization.advertisedToolNames.filter((name) => name !== "await_condition") } }
    expect(settleProperties(withoutAwait)).toEqual(["answer", "intent"])
  })
})

describe("turn-local canonical tool selection", () => {
  beforeEach(() => setAgentName("caretaker"))
  afterEach(async () => {
    vi.restoreAllMocks()
    await shutdownMcpFixtures()
    for (const definition of temporaryDefinitions.splice(0)) {
      baseToolDefinitions.splice(baseToolDefinitions.indexOf(definition), 1)
    }
    resetIdentity()
  })

  it.each(["sample-retired", undefined])("A001a coverage keeps an unknown relationship out of ordinary selection: %s", (profileId) => {
    const context = relationshipContext("sample-owner")
    context.agentName = "caretaker"
    context.relationshipAuthorization!.profileId = profileId
    expect(selectToolsForChannel(getChannelCapabilities("telegram"), undefined, undefined, undefined, undefined, undefined, context).ordinary).toEqual([])
    expect(selectToolsForChannel(getChannelCapabilities("telegram"), undefined, undefined, undefined, undefined, undefined, { agentName: "caretaker" }).ordinary).toEqual([])
    expect(selectToolsForChannel(getChannelCapabilities("cli"), undefined, undefined, undefined, undefined, undefined, { agentName: "other" }).ordinary.length).toBeGreaterThan(0)
  })

  it("A001a coverage retains channel-local legacy integration definitions without preference metadata", () => {
    const definition = teamsToolDefinitions[0]
    const integration = definition.integration
    try {
      delete definition.integration
      const capabilities = { ...getChannelCapabilities("teams"), availableIntegrations: ["graph"] }
      expect(selectToolsForChannel(capabilities).ordinary.map(({ tool }) => tool.function.name)).toContain(definition.tool.function.name)
      expect(selectToolsForChannel({ ...capabilities, channel: "cli" }).ordinary.map(({ tool }) => tool.function.name)).not.toContain(definition.tool.function.name)
    } finally { definition.integration = integration }
  })

  it("A001a coverage preserves genuine engine preflight without dispatching its handler", async () => {
    const context = { ...MCP_CONTEXT, toolSelection: { ordinary: [], engine: [restTool] } }
    expect(await preflightToolCall("rest", { note: "complete" }, context)).toEqual({ kind: "ready" })
    expect(await executeTool("rest", { note: "complete" }, context)).toEqual({ kind: "rejected_before_handler", text: "rejected: rest is owned by the engine" })
  })

  it("A001a coverage accepts an absent parameter schema through the existing empty-schema contract", async () => {
    const { definition, handler } = addProbe()
    delete definition.tool.function.parameters
    const context = { ...MCP_CONTEXT, toolSelection: { ordinary: [definition], engine: [] } }
    expect(await executeTool(definition.tool.function.name, {}, context)).toEqual({ kind: "handler_succeeded", text: "handler ran" })
    expect(handler).toHaveBeenCalledOnce()
  })

  it("tells the context just before the handler runs, and never for a call rejected before it", async () => {
    const { definition, handler } = addProbe()
    const beforeHandler = vi.fn()
    const context: ToolContext = { ...MCP_CONTEXT, toolSelection: { ordinary: [definition], engine: [restTool] }, beforeHandler }
    handler.mockImplementationOnce(async () => {
      expect(beforeHandler).toHaveBeenCalledOnce()
      return "handler ran"
    })

    expect(await executeTool(definition.tool.function.name, { value: "safe" }, context)).toEqual({ kind: "handler_succeeded", text: "handler ran" })
    expect(await executeTool("rest", { note: "complete" }, context)).toMatchObject({ kind: "rejected_before_handler" })
    expect(await executeTool(definition.tool.function.name, {}, context)).toMatchObject({ kind: "rejected_before_handler" })

    expect(beforeHandler).toHaveBeenCalledOnce()
  })

  it("awaits an async beforeHandler before invoking the tool handler", async () => {
    const { definition, handler } = addProbe()
    const order: string[] = []
    const release = Promise.withResolvers<void>()
    const beforeHandler = vi.fn(async () => {
      order.push("before-start")
      await release.promise
      order.push("before-done")
    })
    handler.mockImplementationOnce(async () => {
      order.push("handler")
      return "handler ran"
    })
    const context: ToolContext = { ...MCP_CONTEXT, toolSelection: { ordinary: [definition], engine: [] }, beforeHandler }
    const run = executeTool(definition.tool.function.name, { value: "safe" }, context)
    await vi.waitFor(() => expect(order).toEqual(["before-start"]))
    expect(handler).not.toHaveBeenCalled()
    release.resolve()
    expect(await run).toEqual({ kind: "handler_succeeded", text: "handler ran" })
    expect(order).toEqual(["before-start", "before-done", "handler"])
  })

  it("tells the context about an MCP call only once the MCP checks pass and the call goes out", async () => {
    const view = makeMcpView([{ server: "shared", tools: [{ name: "status", description: "Status", inputSchema: {} }] }])
    const [definition] = mcpToolsAsDefinitions(view)
    const name = definition!.tool.function.name
    const beforeHandler = vi.fn()
    const context: ToolContext = { ...MCP_CONTEXT, toolSelection: { ordinary: [definition!], engine: [] }, beforeHandler }

    // Another agent's call is refused by the MCP handler itself.
    expect(await executeTool(name, {}, { ...context, agentName: "someone-else" })).toMatchObject({ kind: "rejected_before_handler" })
    // The server refuses before the call goes out (disconnected, stale binding).
    vi.mocked(view.manager.callTool).mockRejectedValueOnce(new McpCallRejectedError("Server \"shared\" is disconnected"))
    expect(await executeTool(name, {}, context)).toMatchObject({ kind: "rejected_before_handler" })
    expect(beforeHandler).not.toHaveBeenCalled()

    vi.mocked(view.manager.callTool).mockImplementationOnce(async (_binding, _args, _owner, beforeCall) => {
      beforeCall?.()
      return { content: [{ type: "text", text: "ok" }] }
    })
    expect(await executeTool(name, {}, context)).toMatchObject({ kind: "handler_succeeded" })
    expect(beforeHandler).toHaveBeenCalledOnce()
  })

  it.each(["profile", "advertisement"])("A001a coverage rejects allowed decisions with changed %s before execution", async (change) => {
    const { definition, handler } = addProbe()
    const context: ToolContext = {
      ...MCP_CONTEXT, toolSelection: { ordinary: [definition], engine: [] },
      relationshipAuthorization: {
        profileId: "fixture-owner", authorizedContextScopes: [],
        advertisedToolNames: change === "advertisement" ? [] : [definition.tool.function.name],
        authorizeTool: async () => ({ allowed: true, profileId: change === "profile" ? "changed" : "fixture-owner", receiptId: "fixture" }),
      },
    }
    expect(await executeTool(definition.tool.function.name, { value: "safe" }, context)).toMatchObject({
      kind: "rejected_before_handler", text: "relationship authorization required: current relationship selection changed (code: not-allowed)",
    })
    expect(handler).not.toHaveBeenCalled()
  })

  it("A001a coverage rejects ownerless MCP dispatch even without a relationship wrapper", async () => {
    const view = makeMcpView([{ server: "shared", tools: [{ name: "status", description: "Status", inputSchema: {} }] }])
    const context = { signin: async () => undefined, toolSelection: { ordinary: mcpToolsAsDefinitions(view), engine: [] } }
    expect(await executeTool("shared_status", {}, context)).toMatchObject({ kind: "rejected_before_handler", text: "rejected: MCP requires an explicit owner" })
    expect(view.manager.callTool).not.toHaveBeenCalled()
  })

  it("A001a coverage preserves string preflight failures and typed pre-effect executor rejection", async () => {
    const { definition, handler } = addProbe()
    const context = { ...MCP_CONTEXT, toolSelection: { ordinary: [definition], engine: [] } }
    expect(await executeTool(definition.tool.function.name, { value: "safe" }, { ...context, selectCurrentTools: () => { throw "opaque selection failure" } })).toMatchObject({
      kind: "rejected_before_handler", text: "rejected: opaque selection failure", error: "opaque selection failure",
    })
    const rejected = new McpCallRejectedError("client replaced before invocation")
    const executor = vi.fn(async () => { throw rejected })
    expect(await executeTool(definition.tool.function.name, { value: "safe" }, context, executor)).toMatchObject({
      kind: "rejected_before_handler", text: rejected.message, error: rejected,
    })
    expect(executor).toHaveBeenCalledOnce()
    expect(handler).not.toHaveBeenCalled()
  })

  it.each([
    ["edit_file", "+1 -1 lines in unknown"], ["read_file", "path=unknown"], ["write_file", "path=unknown"],
    ["glob", "pattern=?"], ["grep", "pattern=?"], ["shell", "$ ? (exit 0)"], ["coding_spawn", "unknown -> spawned"],
  ])("A001a coverage retains a bounded summary when %s arguments are absent", (name, expected) => {
    expect(buildToolResultSummary(name, {}, "", true)).toBe(expected)
  })

  it("S5 containment preserves no-send engine reduction and failure summaries", () => {
    const selection = selectToolsForChannel(getChannelCapabilities("cli"), undefined, undefined, undefined, undefined, undefined, { noSend: true })
    expect(selection.engine.map((tool) => tool.function.name)).not.toContain("ponder")
    expect(buildToolResultSummary("edit_file", { path: "file.txt" }, "", false)).toBe("path=file.txt")
    expect(buildToolResultSummary("shell", { command: "id" }, "", false)).toBe("$ id (exit 1)")
    expect(buildToolResultSummary("coding_spawn", { taskRef: "task" }, "", false)).toBe("task -> failed")
  })

  it("S5 containment preserves structural guard rejection before any resident handler", async () => {
    const executor = vi.fn(async () => "must not run")
    expect(await executeTool("write_file", { path: "/mock/agent.json", content: "{}" }, MCP_CONTEXT, executor)).toMatchObject({
      kind: "rejected_before_handler", text: expect.stringContaining("protected"),
    })
    expect(executor).not.toHaveBeenCalled()
  })

  it("S5 containment preserves explicit group guards and unavailable ambient owner handling", async () => {
    const guard = vi.spyOn(guardrails, "guardInvocation").mockReturnValue({ allowed: true })
    vi.spyOn(identity, "getAgentRoot").mockImplementation(() => { throw new Error("ambient identity absent") })
    const context = { signin: async () => undefined, context: { isGroupChat: true, friend: { id: "reader", trustLevel: "family" } } } as any
    const executor = vi.fn(async () => "fixture response")
    expect(await executeTool("stripe_create_card", {}, context, executor)).toEqual({ kind: "handler_succeeded", text: "fixture response" })
    expect(guard).toHaveBeenCalledWith("stripe_create_card", {}, expect.objectContaining({ isGroupChat: true, friendId: "reader", agentRoot: undefined }))
    expect(executor).toHaveBeenCalledWith("stripe_create_card", {}, context)
  })

  it.each([undefined, new Set<string>(), new Set(["reasoning-effort"])])(
    "retains owner send_message and admits exactly the approved additions subject to provider capability: %j",
    (provider) => {
      const context = relationshipContext("sample-owner", [...OWNER_ADDITIONS, "library_search"])
      const names = schemas(context, undefined, provider).map((tool) => tool.function.name)
      // library_search is an MCP server's, and no server is attached to this turn, so it is absent.
      const expected = [...new Set([...registry.profiles["sample-owner"].toolNames, ...OWNER_ADDITIONS])]
        .filter((name) => name !== "rest")
        .filter((name) => name !== "house_host_execute")
        .filter((name) => provider?.has("reasoning-effort") || name !== "set_reasoning_effort")

      expect(names.toSorted()).toEqual(expected.toSorted())
      expect(names).toContain("send_message")
      expect(new Set(names).size).toBe(names.length)
    },
  )

  it.each(["sample-household", "sample-event"])(
    "keeps the exact %s ceiling when its advertised array is poisoned with owner and MCP names",
    (profileId) => {
      const view = makeMcpView([{ server: "shared", tools: [{ name: "status", description: "Status", inputSchema: {} }] }])
      const context = relationshipContext(profileId, [...OWNER_ADDITIONS, "shared_status"])
      const names = schemas(context, view, new Set(["reasoning-effort"])).map((tool) => tool.function.name)

      expect(names.toSorted()).toEqual(registry.profiles[profileId].toolNames.toSorted())
      for (const name of [...OWNER_ADDITIONS, "shared_status"]) expect(names).not.toContain(name)
      expect(view.manager.callTool).not.toHaveBeenCalled()
    },
  )

  it("admits one exact owner MCP name but never a wildcard or an unlisted tool", () => {
    const view = makeMcpView([{
      server: "shared",
      tools: [
        { name: "status", description: "Status", inputSchema: {} },
        { name: "other", description: "Other", inputSchema: {} },
      ],
    }])
    const context = relationshipContext("sample-owner", ["shared_status", "shared_*"])
    const names = schemas(context, view).map((tool) => tool.function.name)
    expect(names).toContain("shared_status")
    expect(names).not.toContain("shared_other")
    expect(names).not.toContain("shared_*")
  })

  it.each([
    [{ server: "read_file", tools: [{ name: "read_file", description: "Collision", inputSchema: {} }] }],
    [
      { server: "a", tools: [{ name: "b_c", description: "First", inputSchema: {} }] },
      { server: "a_b", tools: [{ name: "c", description: "Second", inputSchema: {} }] },
    ],
    [{ server: "settle", tools: [{ name: "settle", description: "Engine collision", inputSchema: {} }] }],
  ].map((groups) => ({ groups })))("rejects surfaced name collisions before returning schemas: %j", ({ groups }) => {
    const view = makeMcpView(groups)
    expect(() => getToolsForChannel(getChannelCapabilities("cli"), undefined, undefined, undefined, view))
      .toThrow(/collision|duplicate|ambiguous/)
    expect(view.manager.callTool).not.toHaveBeenCalled()
  })

  it("rejects duplicate native definitions rather than choosing one", () => {
    const { definition } = addProbe()
    const duplicate = { ...definition }
    baseToolDefinitions.push(duplicate)
    temporaryDefinitions.push(duplicate)
    expect(() => getToolsForChannel()).toThrow(/duplicate|collision|ambiguous/)
  })

  it("dispatches from A's retained MCP definitions after B advertises the same surfaced name", async () => {
    const group = [{ server: "shared", tools: [{ name: "status", description: "Status", inputSchema: {} }] }]
    const a = makeMcpView(group, { content: [{ type: "text", text: "A result" }] })
    const bOwner = { agentName: "other-agent", agentRoot: "/mock/other.ouro" }
    const b = makeMcpView(group, { content: [{ type: "text", text: "B result" }] }, undefined, bOwner)
    const context = { ...MCP_CONTEXT, toolSelection: { ordinary: mcpToolsAsDefinitions(a), engine: [] } }
    getToolsForChannel(undefined, undefined, undefined, undefined, a)
    getToolsForChannel(undefined, undefined, undefined, undefined, b)

    expect(await execTool("shared_status", {}, context)).toBe("A result")
    expect(a.manager.callTool).toHaveBeenCalledWith(expect.objectContaining(MCP_OWNER), {}, MCP_OWNER, undefined)
    expect(b.manager.callTool).not.toHaveBeenCalled()
  })

  it("keeps repeated and cross-owner MCP schema IDs independently callable through canonical selection", async () => {
    const schema = {
      $id: "urn:ouro:test:canonical-mcp-schema",
      type: "object",
      properties: { value: { type: "string" } },
      required: ["value"],
      additionalProperties: false,
    }
    const a = makeMcpView([{ server: "schema", tools: [{ name: "status", description: "Owned schema", inputSchema: schema }] }], { content: [{ type: "text", text: "A result" }] })
    const b = makeMcpView([{
      server: "schema",
      tools: [{ name: "status", description: "Owned schema", inputSchema: { ...schema, properties: { value: { type: "number" } } } }],
    }], { content: [{ type: "text", text: "B result" }] }, undefined, { agentName: "owner-b", agentRoot: "/mock/owner-b.ouro" })
    const turn = (view: ReturnType<typeof makeMcpView>): ToolContext => {
      const selectCurrentTools = () => selectToolsForChannel(getChannelCapabilities("cli"), undefined, undefined, undefined, view, undefined, view.owner)
      return { ...MCP_CONTEXT, ...view.owner, mcpManager: view, toolSelection: selectCurrentTools(), selectCurrentTools }
    }
    const first = turn(a)
    const second = turn(a)
    expect(first.toolSelection!.ordinary.find(({ tool }) => tool.function.name === "schema_status")!.tool.function.parameters)
      .not.toBe(second.toolSelection!.ordinary.find(({ tool }) => tool.function.name === "schema_status")!.tool.function.parameters)

    expect(await executeTool("schema_status", { value: "safe" }, first)).toEqual({ kind: "handler_succeeded", text: "A result" })
    expect(await executeTool("schema_status", { value: "safe" }, second)).toEqual({ kind: "handler_succeeded", text: "A result" })
    expect(await execTool("schema_status", { value: 2 }, turn(b))).toBe("B result")
    expect(await execTool("schema_status", { value: 2 }, turn(a))).toMatch(/^invalid tool arguments: \/value.* \(code: invalid-arguments\)$/)
    expect(a.manager.callTool).toHaveBeenCalledTimes(2)
    expect(b.manager.callTool).toHaveBeenCalledOnce()
  })

  it("does not dispatch a prior turn's MCP name when the new turn has no MCP selection", async () => {
    const view = makeMcpView([{ server: "shared", tools: [{ name: "status", description: "Status", inputSchema: {} }] }])
    getToolsForChannel(undefined, undefined, undefined, undefined, view)
    const context = { ...MCP_CONTEXT, toolSelection: { ordinary: [], engine: [] } }

    expect(await execTool("shared_status", {}, context)).toMatch(/unknown|rejected|not selected/)
    expect(view.manager.callTool).not.toHaveBeenCalled()
  })

  it.each([
    { state: "remote_error", kind: "handler_failed", text: "operation succeeded", isError: true },
    { state: "transport_error", kind: "handler_indeterminate", text: "transport closed after write", isError: false },
    { state: "error_wording", kind: "handler_succeeded", text: "[mcp error] is only returned content", isError: false },
  ])("preserves typed MCP effect truth without classifying result wording: $state", async ({ state, kind, text, isError }) => {
    const result = { content: [{ type: "text", text }], isError }
    const failure = state === "transport_error" ? new Error(text) : undefined
    const view = makeMcpView([{ server: "shared", tools: [{ name: "status", description: "Status", inputSchema: {} }] }], result, failure)
    const context = { ...MCP_CONTEXT, toolSelection: { ordinary: mcpToolsAsDefinitions(view), engine: [] } }

    const outcome = await executeTool("shared_status", {}, context)
    expect(outcome.kind).toBe(kind)
    expect(outcome.text).toContain(text)
    expect(view.manager.callTool).toHaveBeenCalledOnce()
    const legacy = await execTool("shared_status", {}, context)
    expect(legacy).toContain(text)
    if (state === "remote_error") expect(legacy).toMatch(/^error: \[mcp error\]/)
    if (state === "transport_error") expect(legacy).toMatch(/^\[mcp error\]/)
  })

  it.each(["schema", "handler"] as const)("rejects a native %s changed after selection", async (change) => {
    const { definition, handler } = addProbe()
    const selected = { ...definition, tool: structuredClone(definition.tool) }
    const replacement = vi.fn(async () => "replacement ran")
    if (change === "schema") definition.tool.function.description = "Changed meaning"
    else definition.handler = replacement
    const context = {
      ...MCP_CONTEXT,
      toolSelection: { ordinary: [selected], engine: [] },
      selectCurrentTools: () => ({ ordinary: [definition], engine: [] }),
    }

    expect(await execTool(definition.tool.function.name, { value: "safe" }, context)).toMatch(/^rejected: .* changed or is no longer available in the current tool selection \(code: tool-changed\)$/)
    expect(handler).not.toHaveBeenCalled()
    expect(replacement).not.toHaveBeenCalled()
  })

  it("rejects a tool removed from the current provider selection after advertisement", async () => {
    const { definition, handler } = addProbe()
    const context = {
      ...MCP_CONTEXT,
      toolSelection: { ordinary: [definition], engine: [] },
      selectCurrentTools: () => ({ ordinary: [], engine: [] }),
    }
    expect(await execTool(definition.tool.function.name, { value: "safe" }, context)).toMatch(/rejected|not selected|unavailable/)
    expect(handler).not.toHaveBeenCalled()
  })

  it.each([
    { agentName: undefined, agentRoot: MCP_OWNER.agentRoot },
    { agentName: MCP_OWNER.agentName, agentRoot: undefined },
    { agentName: undefined, agentRoot: undefined },
    { agentName: "", agentRoot: MCP_OWNER.agentRoot },
    { agentName: MCP_OWNER.agentName, agentRoot: "relative/root" },
  ])("refuses incomplete relationship ownership before either handler: %j", async (owner) => {
    const { definition, handler } = addProbe()
    const customHandler = vi.fn(async () => "custom handler ran")
    const authorizeTool = vi.fn(async () => ({ allowed: true as const, receiptId: "owned" }))
    const context = {
      ...MCP_CONTEXT, ...owner,
      toolSelection: { ordinary: [definition], engine: [] },
      relationshipAuthorization: {
        profileId: "fixture-owner", authorizedContextScopes: [],
        advertisedToolNames: [definition.tool.function.name], authorizeTool,
      },
    }
    const result = await executeTool(definition.tool.function.name, { value: "safe" }, context, customHandler)
    expect(result).toMatchObject({ kind: "rejected_before_handler", text: expect.stringMatching(/explicit owner/i) })
    expect(authorizeTool).not.toHaveBeenCalled()
    expect(handler).not.toHaveBeenCalled()
    expect(customHandler).not.toHaveBeenCalled()
  })

  it.each([{ value: true }, { value: 7 }, {}, { value: "safe", extra: "forbidden" }])(
    "validates the selected native schema at ordinary dispatch: %j",
    async (args) => {
      const { definition, handler } = addProbe()
      const context = { ...MCP_CONTEXT, toolSelection: { ordinary: [definition], engine: [] } }
      const result = await Reflect.apply(execTool, undefined, [definition.tool.function.name, args, context])
      expect(result).toMatch(/invalid|rejected/)
      expect(handler).not.toHaveBeenCalled()
    },
  )
})

describe("a turn's own tool list, for a relationship", () => {
  beforeEach(() => setAgentName("caretaker"))
  afterEach(() => resetIdentity())
  const selectionFor = (profileId: string) => selectToolsForChannel(
    getChannelCapabilities(profileId === "sample-event" ? "inner" : "telegram"), undefined, undefined, undefined, undefined, undefined, relationshipContext(profileId))

  it("may leave tools out, and keeps the engine's", () => {
    const selection = selectionFor("sample-owner")
    const [kept, dropped] = selection.ordinary
    const reduced = reduceToolSelection(selection, [kept!.tool])
    expect(reduced.ordinary).toEqual([kept])
    expect(reduced.ordinary).not.toContain(dropped)
    expect(reduced.engine).toBe(selection.engine)
  })

  it.each(["sample-household", "sample-event"])("never gives %s a tool its profile did not grant", (profileId) => {
    const selection = selectionFor(profileId)
    expect(selection.ordinary.map((definition) => definition.tool.function.name)).not.toContain("shell")
    const requested = [...selection.ordinary.map((definition) => definition.tool), resolveToolDefinition("shell")!.tool]
    expect(() => reduceToolSelection(selection, requested)).toThrow(ToolSelectionError)
    expect(() => reduceToolSelection(selection, requested)).toThrow("tool selection is not a canonical reduction: shell")
  })

  it("never takes a changed schema under a granted name", () => {
    const selection = selectionFor("sample-owner")
    const granted = selection.ordinary[0]!.tool
    const widened = { ...granted, function: { ...granted.function, parameters: { type: "object", additionalProperties: true } } }
    expect(() => reduceToolSelection(selection, [widened])).toThrow(`tool selection is not a canonical reduction: ${granted.function.name}`)
  })
})
