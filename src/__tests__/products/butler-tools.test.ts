import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest"
import type { ProductRelationshipRole, ProductToolSelectionInput } from "../../heart/product/types"
import { product, selectButlerTools } from "../../products/butler"
import { houseCareToolDefinitions } from "../../repertoire/tools-house-care"
import { stewardPolicyToolDefinition } from "../../repertoire/tools-steward-policy"
import { unraidToolDefinitions } from "../../repertoire/tools-unraid"
import type { ToolDefinition } from "../../repertoire/tools"
import { rootHostToolDefinition } from "../../repertoire/tools-sanctuary-host"
import * as identity from "../../heart/identity"

/** The Butler's tools (J3) and status (J7), as its product registers them. */
function input(overrides: Partial<ProductToolSelectionInput>): ProductToolSelectionInput {
  return {
    channel: "inner", relationshipScoped: false, providerCapabilities: new Set(["approval-continuation"]),
    context: { agentName: "butler" },
    core: [], mcp: [],
    ...overrides,
  }
}

afterEach(() => { vi.restoreAllMocks() })

describe("the Butler's tools", () => {
  it("are the house's own, and scope remote and relationship turns", () => {
    expect(product.tools!.definitions).toEqual([rootHostToolDefinition, ...unraidToolDefinitions, stewardPolicyToolDefinition, ...houseCareToolDefinitions])
    expect(rootHostToolDefinition.authorize).toEqual(expect.any(Function))
    expect(product.tools!.relationshipScoped).toBe(true)
    expect(product.tools!.select).toBe(selectButlerTools)
  })

  it("load without core's tool registry, as every process on the image loads the product", async () => {
    vi.resetModules()
    vi.doMock("../../repertoire/tools-base", () => { throw new Error("the product loaded core's whole tool registry") })
    onTestFinished(() => { vi.doUnmock("../../repertoire/tools-base"); vi.resetModules() })
    expect((await import("../../products/butler")).product.id).toBe("butler")
  })

  it("give the Butler's own unscoped private turns house care, and no other unscoped turn", () => {
    expect(selectButlerTools(input({}))).toEqual(houseCareToolDefinitions)
    expect(selectButlerTools(input({ channel: "cli" }))).toEqual([])
    expect(selectButlerTools(input({ channel: undefined }))).toEqual([])
  })

  it("give each relationship the house's tools and the core and MCP tools its role may use", () => {
    const named = (name: string, mcpBinding?: unknown) => ({ tool: { function: { name } }, mcpBinding }) as unknown as ToolDefinition
    const core = [named("query_active_work"), named("shell"), named("bundle_push"), named("stripe_create_card")]
    const mcp = [named("media_queue", { server: "media", source: "builtin" }), named("media_fake", { server: "media", source: "agent" }), named("notes_read", { server: "notes", source: "builtin" })]
    const menu = (role: ProductRelationshipRole) => selectButlerTools(input({
      channel: "a2a", relationshipScoped: true, core, mcp, context: { agentName: "butler", relationshipAuthorization: { profileId: product.relationships![role], advertisedToolNames: [] } },
    })).map((definition) => definition.tool.function.name)
    const house = [...unraidToolDefinitions, stewardPolicyToolDefinition].map((definition) => definition.tool.function.name)
    const care = ["house_sweep", "house_digest_send"]
    expect(menu("owner")).toEqual(["query_active_work", "shell", ...house, ...care, "bundle_push", "media_queue", "media_fake", "notes_read"])
    expect(menu("agentPeer")).toEqual(["query_active_work", "shell", ...house, ...care, "media_queue", "media_fake", "notes_read"])
    expect(menu("household")).toEqual(["query_active_work", ...house, "media_queue"])
    expect(menu("event")).toEqual(["query_active_work", ...house])
  })

  it("offer the root-host tool in Telegram only to a turn bound to the owner's verified request", () => {
    // By name: the selector offers a frozen copy of the definition, never the definition itself.
    expect(selectButlerTools(input({ channel: "telegram", relationshipScoped: true })).map((definition) => definition.tool.function.name)).not.toContain(rootHostToolDefinition.tool.function.name)
  })

  it("add the Butler's operational status to query_active_work", async () => {
    const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "butler-status-"))
    try {
      vi.spyOn(identity, "getAgentRoot").mockReturnValue(agentRoot)
      const text = await product.status!.activeWorkSections({ agentName: "butler", section: "awaits", offset: 0, limit: 10 })
      expect(text).toBe("## butler operational visibility\n- pending awaits: 0")
    } finally {
      fs.rmSync(agentRoot, { recursive: true, force: true })
    }
  })
})
