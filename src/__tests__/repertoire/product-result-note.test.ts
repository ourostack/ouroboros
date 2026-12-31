import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it } from "vitest"

import { getAgentRoot } from "../../heart/identity"
import { loadProduct, PRODUCT_SEAM_VERSION } from "../../heart/product/active"
import type { ProductToolCall, ProductTools } from "../../heart/product/types"
import { registerGlobalLogSink, type LogEvent } from "../../nerves"
import { execTool, type ToolContext } from "../../repertoire/tools"

/** The agent hears from its product about a call it just made with one of core's tools (ourostack/butler#480). */
describe("a product's note on a tool's result", () => {
  let home: string
  let file: string
  let ctx: ToolContext
  let calls: ProductToolCall[]

  const load = (tools: Partial<ProductTools>) => loadProduct("/opt/example/dist/product.js", () => ({
    product: { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper"], tools: { definitions: [], ...tools } },
  }))
  const write = (content = "his own words", context = ctx) => execTool("write_file", { path: file, content }, context)

  beforeEach(() => {
    home = fs.mkdtempSync(path.join(os.tmpdir(), "result-note-"))
    fs.writeFileSync(path.join(home, "agent.json"), "{}")
    file = path.join(home, "notes.md")
    ctx = { signin: async () => undefined, agentName: "helper", agentRoot: home } as ToolContext
    calls = []
  })
  afterEach(() => {
    loadProduct(undefined)
    fs.rmSync(home, { recursive: true, force: true })
  })

  it("comes after the tool's own result, once the call has happened", async () => {
    load({})
    const plain = await write()
    load({ resultNote: (call) => { calls.push(call); return `The release owns this file, now ${fs.readFileSync(file, "utf8")}.` } })
    expect(await write("new")).toBe(`${plain}\n\nThe release owns this file, now new.`)
    expect(calls).toEqual([{ agentName: "helper", agentRoot: home, name: "write_file", args: { path: file, content: "new" } }])
  })

  it("adds nothing when the product has nothing to say", async () => {
    load({})
    const plain = await write()
    for (const nothing of [undefined, ""]) {
      load({ resultNote: () => nothing })
      expect(await write()).toBe(plain)
    }
  })

  it("never shows a saved key", async () => {
    load({ resultNote: () => "It holds 3f9a0c77d1e24b5ea6.", hiddenValues: () => [{ name: "the key", value: "3f9a0c77d1e24b5ea6" }] })
    expect(await write()).toMatch(/\n\nIt holds \[hidden: the key; read it into a variable\]\.$/)
  })

  it("leaves the result as it is when the product fails, and logs why", async () => {
    load({})
    const plain = await write()
    const events: LogEvent[] = []
    const stop = registerGlobalLogSink((entry) => { events.push(entry) })
    try {
      load({ resultNote: () => { throw new Error("no release here") } })
      expect(await write()).toBe(plain)
    } finally {
      stop()
    }
    expect(fs.readFileSync(file, "utf8")).toBe("his own words")
    expect(events.filter((event) => event.event === "daemon.product_hook_error").map((event) => event.meta))
      .toEqual([expect.objectContaining({ productId: "example", hook: "tools.resultNote", agent: "helper", reason: "no release here" })])
  })

  it("asks nobody when the caller has no agent, and finds the agent's home when the caller names none", async () => {
    load({ resultNote: (call) => { calls.push(call); return "noted" } })
    const argv = process.argv
    process.argv = argv.slice(0, 2)
    try {
      expect(await execTool("read_file", { path: path.join(home, "agent.json") })).toBe("{}")
    } finally {
      process.argv = argv
    }
    expect(calls).toEqual([])
    expect(await execTool("read_file", { path: path.join(home, "agent.json") }, { signin: async () => undefined, agentName: "helper" } as ToolContext)).toBe("{}\n\nnoted")
    expect(calls[0]!.agentRoot).toBe(getAgentRoot("helper"))
  })
})
