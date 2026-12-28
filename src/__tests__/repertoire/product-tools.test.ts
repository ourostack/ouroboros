import { afterEach, describe, expect, it, vi } from "vitest"
import { getChannelCapabilities } from "@ouro.bot/friends"
import { loadProduct, PRODUCT_SEAM_VERSION } from "../../heart/product/active"
import type { OuroProduct, ProductToolSelectionInput } from "../../heart/product/types"
import { executeTool, registeredToolDefinitions, selectToolsForChannel, ToolSelectionError, type ToolContext, type ToolDefinition } from "../../repertoire/tools"

/** Core's side of a product's tools (J3), with a fixture product: registration, selection, and the dispatcher's `authorize`. */
const PATH = "/opt/example/dist/product.js"

function probe(name: string, authorize?: ToolDefinition["authorize"]) {
  const handler = vi.fn(async () => `${name} ran`)
  const definition: ToolDefinition = {
    tool: { type: "function", function: { name, description: "a fixture tool", parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"], additionalProperties: false } } },
    ax: { id: `tool:${name}`, group: "turn-files", when: "Never: a fixture.", effect: "read", errors: [] },
    handler,
    ...(authorize ? { authorize } : {}),
  }
  return { definition, handler }
}

function useProduct(tools: NonNullable<OuroProduct["tools"]>): void {
  loadProduct(PATH, () => ({ product: { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper"], tools } }))
}

function select(channel: string, context: Partial<ToolContext> = {}) {
  return selectToolsForChannel(getChannelCapabilities(channel as never), undefined, undefined, undefined, undefined, undefined, { agentName: "helper", agentRoot: "/bundles/helper.ouro", ...context } as ToolContext)
}

const names = (selection: { ordinary: readonly ToolDefinition[] }) => selection.ordinary.map((definition) => definition.tool.function.name)

afterEach(() => { loadProduct(undefined) })

describe("a product's tools", () => {
  it("are registered while the product is loaded, and offered only when its selection returns them", () => {
    const { definition } = probe("helper_probe")
    expect(registeredToolDefinitions()).not.toContain(definition)
    useProduct({ definitions: [definition] })
    expect(registeredToolDefinitions()).toContain(definition)
    expect(names(select("inner"))).not.toContain("helper_probe")
    useProduct({ definitions: [definition], select: () => [definition] })
    expect(names(select("inner"))).toContain("helper_probe")
    expect(names(selectToolsForChannel(getChannelCapabilities("inner"), undefined, undefined, undefined, undefined, undefined, { agentName: "slugger" }))).not.toContain("helper_probe")
  })

  it("collide with core's tools at selection", () => {
    const { definition } = probe("read_file")
    useProduct({ definitions: [definition] })
    expect(() => select("cli")).toThrow(ToolSelectionError)
  })

  it("may add core's own registered tools, and copies of the product's with the same handler, but nothing else", () => {
    const { definition } = probe("helper_probe")
    const seen: ProductToolSelectionInput[] = []
    useProduct({ definitions: [definition], select: (input) => { seen.push(input); return [input.core.find((core) => core.tool.function.name === "read_file")!, Object.freeze({ ...definition })] } })
    expect(names(select("inner")).slice(-2)).toEqual(["helper_probe", "surface"])
    expect(names(select("inner")).filter((name) => name === "read_file")).toEqual(["read_file"])
    expect(seen[0]).toMatchObject({ channel: "inner", relationshipScoped: false, context: { agentName: "helper" } })
    expect(seen[0]!.mcp).toEqual([])
    const stranger = probe("helper_probe").definition
    useProduct({ definitions: [definition], select: () => [stranger] })
    expect(() => select("inner")).toThrow("the product selected a tool that isn't registered: helper_probe")
    useProduct({ definitions: [definition], select: () => [probe("unlisted").definition] })
    expect(() => select("inner")).toThrow(ToolSelectionError)
  })

  it("may describe a core tool in the product's own words, in its place on an ordinary turn and on a relationship's, where it runs", async () => {
    const relationships = { owner: "boss", household: "guest", event: "alarm", agentPeer: "colleague" }
    const words = "Reads what this house shares."
    const describe = (input: ProductToolSelectionInput) => {
      const core = input.core.find((definition) => definition.tool.function.name === "read_file")!
      // The rest of the copy is ignored: a product can't take a core tool's checks away.
      return [core, { ...core, riskProfile: undefined, requiredCapability: "approval-continuation" as const, tool: { ...core.tool, function: { ...core.tool.function, description: words, parameters: {} } } }]
    }
    const load = (tools: NonNullable<OuroProduct["tools"]>) => loadProduct(PATH, () => ({ product: { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper"], relationships, tools } }))
    const readFile = (selection: ReturnType<typeof select>) => selection.ordinary.filter((definition) => definition.tool.function.name === "read_file").map((definition) => definition.tool.function.description)
    load({ definitions: [] })
    const plain = names(select("inner"))
    load({ definitions: [], relationshipScoped: true, select: describe })
    expect(readFile(select("inner"))).toEqual([words])
    expect(names(select("inner"))).toEqual(plain)
    const registered = registeredToolDefinitions().find((definition) => definition.tool.function.name === "read_file")!
    const offered = select("inner").ordinary.find((definition) => definition.tool.function.name === "read_file")!
    expect({ ...offered, tool: registered.tool }).toEqual(registered)
    expect(offered.tool.function.parameters).toEqual(registered.tool.function.parameters)
    const ctx = { signin: async () => undefined, agentName: "helper", agentRoot: "/bundles/helper.ouro",
      relationshipAuthorization: { profileId: "boss", authorizedContextScopes: [], advertisedToolNames: ["read_file"], authorizeTool: vi.fn(async () => ({ allowed: true as const, receiptId: "r", profileVersion: 1 })) } } as unknown as ToolContext
    ctx.toolSelection = select("telegram", ctx)
    expect(readFile(ctx.toolSelection)).toEqual([words])
    for (const context of [ctx, { ...ctx, selectCurrentTools: () => select("telegram", ctx) } as ToolContext]) {
      expect(await executeTool("read_file", { path: "/bundles/helper.ouro/not-there" }, context)).not.toMatchObject({ kind: "rejected_before_handler" })
    }
  })

  it("scope the agent's remote and relationship turns to a relationship when the product says so", () => {
    useProduct({ definitions: [] })
    expect(select("telegram").ordinary.length).toBeGreaterThan(0)
    useProduct({ definitions: [], relationshipScoped: true })
    expect(select("telegram").ordinary).toEqual([])
    expect(select("cli").ordinary.length).toBeGreaterThan(0)
    const relationshipAuthorization = { profileId: "household", authorizedContextScopes: [], advertisedToolNames: ["read_file"], authorizeTool: vi.fn() }
    expect(select("cli", { relationshipAuthorization } as never).ordinary).toEqual([])
  })

  it("scope a turn whose profile holds a role, and leave any other profile to its own tool list", () => {
    // shell is in core's own menu but never in a scoped one, so it shows which of the two the turn was given.
    const offered = (profileId: string) => names(select("cli", { relationshipAuthorization: { profileId, authorizedContextScopes: [], advertisedToolNames: ["query_active_work", "shell"], authorizeTool: vi.fn() } } as never)).sort()
    expect(offered("guest")).toEqual(["query_active_work", "shell"])
    const relationships = { owner: "boss", household: "guest", event: "alarm", agentPeer: "colleague" }
    const base = { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper"] as [string], relationships }
    loadProduct(PATH, () => ({ product: base }))
    expect(offered("guest")).toEqual([])
    loadProduct(PATH, () => ({ product: { ...base, tools: { definitions: [], select: (input) => input.relationshipScoped ? input.core.filter((core) => core.tool.function.name === "query_active_work") : [] } } }))
    expect(offered("guest")).toEqual(["query_active_work"])
    expect(offered("reader")).toEqual(["query_active_work", "shell"])
  })

  it("reach a guest only when the profile for guests lists them, in the menu and when called by name", async () => {
    const listed = probe("house_status"), kept = probe("house_ledger")
    loadProduct(PATH, () => ({ product: { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper"] as [string],
      relationships: { owner: "boss", household: "guest", event: "alarm", agentPeer: "colleague" },
      tools: { definitions: [listed.definition, kept.definition], select: () => [listed.definition, kept.definition] } } }))
    const turn = (trustLevel: string, profileId: string, advertisedToolNames = ["house_status"]) => ({
      signin: async () => undefined, agentName: "helper", agentRoot: "/bundles/helper.ouro", context: { friend: { id: "maya", name: "Maya", trustLevel }, channel: getChannelCapabilities("telegram") },
      relationshipAuthorization: { profileId, authorizedContextScopes: [], advertisedToolNames, authorizeTool: vi.fn(async () => ({ allowed: true as const, receiptId: "r", profileVersion: 1 })) },
    }) as unknown as ToolContext
    const offered = (ctx: ToolContext) => names(select("telegram", ctx)).filter((name) => name.startsWith("house_"))
    expect(offered(turn("friend", "guest"))).toEqual(["house_status"])
    expect(offered(turn("family", "guest", ["house_status", "house_ledger"]))).toEqual(["house_status", "house_ledger"])
    // A profile the product gives no role is not a grant.
    expect(offered(turn("friend", "reader"))).toEqual([])
    expect(offered(turn("family", "reader"))).toEqual(["house_status"])

    const ctx = turn("friend", "guest")
    ctx.toolSelection = select("telegram", ctx)
    expect(await executeTool("house_ledger", { value: "x" }, ctx)).toMatchObject({ kind: "rejected_before_handler" })
    expect(kept.handler).not.toHaveBeenCalled()
    expect(await executeTool("house_status", { value: "x" }, ctx)).toMatchObject({ text: "house_status ran" })
  })

  it("re-select a relationship turn's tools at dispatch for a relationship-scoped product", async () => {
    useProduct({ definitions: [], relationshipScoped: true })
    const authorizeTool = vi.fn(async () => ({ allowed: true as const, receiptId: "r", profileVersion: 1 }))
    const ctx = { signin: async () => undefined, agentName: "helper", agentRoot: "/bundles/helper.ouro", toolSelection: select("cli"),
      relationshipAuthorization: { profileId: "household", authorizedContextScopes: [], advertisedToolNames: ["read_file"], authorizeTool } } as unknown as ToolContext
    // Unscoped when selected, but the dispatcher's fresh selection for this relationship has no tools, so the call is refused.
    const outcome = await executeTool("read_file", { path: "/bundles/helper.ouro/agent.json" }, ctx)
    expect(outcome).toMatchObject({ kind: "rejected_before_handler", text: expect.stringContaining("(code: tool-changed)") })
  })
})

describe("a tool's own authorize", () => {
  function relationshipCall(definition: ToolDefinition) {
    const authorizeTool = vi.fn(async () => ({ allowed: true as const, receiptId: "r", profileVersion: 1 }))
    const ctx = { signin: async () => undefined, agentName: "helper", agentRoot: "/bundles/helper.ouro",
      relationshipAuthorization: { profileId: "owner", authorizedContextScopes: [], advertisedToolNames: [definition.tool.function.name], authorizeTool } } as unknown as ToolContext
    ctx.toolSelection = select("inner", ctx)
    return { ctx, authorizeTool }
  }

  it("rejects the call before the relationship is asked and before the handler", async () => {
    const authorize = vi.fn(async () => { throw new Error("not this turn (code: probe-denied)") })
    const { definition, handler } = probe("guarded_probe", authorize)
    useProduct({ definitions: [definition], select: () => [definition] })
    const { ctx, authorizeTool } = relationshipCall(definition)
    const outcome = await executeTool("guarded_probe", { value: "x" }, ctx)
    expect(outcome).toEqual({ kind: "rejected_before_handler", text: "rejected: not this turn (code: probe-denied)", error: expect.any(Error) })
    expect(authorize).toHaveBeenCalledWith(ctx, { value: "x" })
    expect(handler).not.toHaveBeenCalled()
    expect(authorizeTool).not.toHaveBeenCalled()
  })

  it("leaves relationship authorization and a frozen copy in the selection to core, unless the tool authorizes the relationship itself", async () => {
    const authorize = vi.fn(async () => undefined)
    const plain = probe("guarded_probe", authorize)
    useProduct({ definitions: [plain.definition], select: () => [plain.definition] })
    const first = relationshipCall(plain.definition)
    expect(first.ctx.toolSelection!.ordinary).not.toContain(plain.definition)
    expect(await executeTool("guarded_probe", { value: "x" }, first.ctx)).toEqual({ kind: "handler_succeeded", text: "guarded_probe ran" })
    expect(first.authorizeTool).toHaveBeenCalledOnce()

    const owning = probe("owning_probe", authorize)
    owning.definition.authorizesRelationship = true
    useProduct({ definitions: [owning.definition], select: () => [owning.definition] })
    const second = relationshipCall(owning.definition)
    // The selection keeps the definition itself, so an authorization can be bound to it.
    expect(second.ctx.toolSelection!.ordinary).toContain(owning.definition)
    expect(await executeTool("owning_probe", { value: "x" }, second.ctx)).toEqual({ kind: "handler_succeeded", text: "owning_probe ran" })
    expect(second.authorizeTool).not.toHaveBeenCalled()
  })

  it("is asked only after the arguments match the schema", async () => {
    const authorize = vi.fn(async () => undefined)
    const { definition, handler } = probe("guarded_probe", authorize)
    useProduct({ definitions: [definition], select: () => [definition] })
    const ctx = { signin: async () => undefined, agentName: "helper", agentRoot: "/bundles/helper.ouro" } as ToolContext
    ctx.toolSelection = select("inner", ctx)
    expect(await executeTool("guarded_probe", {}, ctx)).toMatchObject({ kind: "rejected_before_handler", text: expect.stringContaining("(code: invalid-arguments)") })
    expect(authorize).not.toHaveBeenCalled()
    expect(await executeTool("guarded_probe", { value: "x" }, ctx)).toEqual({ kind: "handler_succeeded", text: "guarded_probe ran" })
    expect(authorize).toHaveBeenCalledOnce()
    expect(handler).toHaveBeenCalledOnce()
  })
})

describe("a product's additions to a scoped turn", () => {
  it("are dropped when core scoped the turn to nothing", () => {
    const { definition } = probe("helper_probe")
    useProduct({ definitions: [definition], relationshipScoped: true, select: () => [definition] })
    expect(select("telegram").ordinary).toEqual([])
    expect(names(select("inner"))).toContain("helper_probe")
  })
})

describe("a product tool with a standing permission", () => {
  const denied = { agentName: "helper", routineActionSelection: { kind: "denied", reason: "the permission expired" } } as unknown as ToolContext

  it("never runs once the permission is denied, and says why", async () => {
    const { definition, handler } = probe("helper_restart")
    useProduct({ definitions: [{ ...definition, standingGrant: async () => null }] })
    const result = await executeTool("helper_restart", { value: "calendar" }, denied)
    expect(result).toMatchObject({ kind: "rejected_before_handler" })
    expect(JSON.parse((result as { text: string }).text)).toEqual({ ok: false, error: { code: "routine_action_denied", message: "the permission expired", degraded: true } })
    expect(handler).not.toHaveBeenCalled()
  })

  it("is the only kind a denial stops", async () => {
    const { definition, handler } = probe("helper_read")
    useProduct({ definitions: [definition] })
    await executeTool("helper_read", { value: "calendar" }, denied)
    expect(handler).toHaveBeenCalledOnce()
  })
})
