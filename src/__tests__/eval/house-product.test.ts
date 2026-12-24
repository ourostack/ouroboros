import * as fs from "node:fs"
import * as path from "node:path"
import { afterEach, describe, expect, it } from "vitest"
import { product } from "../../eval/house/product"
import { loadProduct, productEvalHouse, productToolSelection } from "../../heart/product/active"
import type { ToolDefinition } from "../../repertoire/tools-base"

const REPO = path.resolve(__dirname, "../../..")
const read = (name: string) => JSON.parse(fs.readFileSync(path.join(REPO, name), "utf8"))

afterEach(() => { loadProduct(undefined) })

describe("the eval's household agent", () => {
  it("is the product the agent image names, and gives a run its house", async () => {
    expect(read("deploy/eval/container-runtime.json").product).toBe("/opt/ouro/dist/eval/house/product.js")
    loadProduct("/opt/ouro/dist/eval/house/product.js", () => ({ product }))
    expect(await productEvalHouse("sanctuary")).toEqual({ agentName: "sanctuary", ownerProfileId: "sanctuary-owner", toolContext: { answerGates: { sourceGrounding: { command: expect.any(RegExp) }, brevity: true } } })
  })

  it("has a profile in its bundle for each role it names", () => {
    expect(Object.keys(read("src/eval/house/bundle/tool-profiles.json").profiles).sort()).toEqual(Object.values(product.relationships!).sort())
  })

  it("serves its owner as an owner, with no host behind it", async () => {
    const telegram = product.senses!.telegram!
    expect(telegram.readiness({ runtime: { ok: true, config: {} }, machine: { ok: false, config: {} } }).configured).toBe(true)
    expect(telegram.repairHint("sanctuary")).toContain("Nothing to repair")
    const session = await telegram.ownerSession!("sanctuary")
    expect(session.profileId).toBe("sanctuary-owner")
    expect(await session.collectToolReceipts(async () => "ran", { toolResultDigests: [] })).toEqual({ result: "ran" })
    expect(session.hostApprovals.start({} as never)).toBeNull()
    expect(() => session.groundedReply("house_status", {})).toThrow("no grounded reply for house_status")
    expect(() => session.control({} as never)).toThrow("no local owner control")
  })

  it("offers a relationship's turn the harness's tools and its MCP servers', and adds nothing to its own turns", () => {
    loadProduct("/opt/ouro/dist/eval/house/product.js", () => ({ product }))
    const [core, mcp] = ["core_tool", "mcp_tool"].map((name) => ({ tool: { function: { name } } }) as ToolDefinition)
    const input = { channel: "telegram", providerCapabilities: undefined, context: { agentName: "sanctuary" }, core: [core!], mcp: [mcp!] }
    expect(productToolSelection("sanctuary", { ...input, relationshipScoped: true })).toEqual([core, mcp])
    expect(productToolSelection("sanctuary", { ...input, relationshipScoped: false })).toEqual([])
  })
})
