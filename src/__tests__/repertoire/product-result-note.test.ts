import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it } from "vitest"

import { getAgentRoot } from "../../heart/identity"
import { loadProduct, PRODUCT_SEAM_VERSION } from "../../heart/product/active"
import type { ProductToolCall, ProductTools } from "../../heart/product/types"
import { registerGlobalLogSink, type LogEvent } from "../../nerves"
import { McpCallRejectedError } from "../../repertoire/mcp-tools"
import { executeTool, type ToolContext } from "../../repertoire/tools"

/** The agent hears from its product about a call it makes with one of core's tools (ourostack/butler#480). */
describe("a product's note on a tool call", () => {
  const KEY = "3f9a0c77d1e24b5ea6"
  let home: string
  let file: string
  let notes: string[]
  let ctx: ToolContext

  const load = (tools: Partial<ProductTools>) => loadProduct("/opt/example/dist/product.js", () => ({
    product: { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper"], tools: { definitions: [], ...tools } },
  }))
  const content = () => fs.readFileSync(file, "utf8")
  /** As a product uses it: it looks at its file before and after. */
  const watching: ProductTools["resultNote"] = () => {
    const before = content()
    return () => content() === before ? undefined : `The release owns this file, now ${content()}.`
  }
  const run = (name: string, args: Record<string, string>, executor?: Parameters<typeof executeTool>[3]) => executeTool(name, args, ctx, executor)
  const failingHook = async (resultNote: ProductTools["resultNote"], tools: Partial<ProductTools> = {}) => {
    const events: LogEvent[] = []
    const stop = registerGlobalLogSink((entry) => { events.push(entry) })
    try {
      load({ resultNote, ...tools })
      expect((await run("write_file", { path: file, content: "new" })).kind).toBe("handler_succeeded")
    } finally {
      stop()
    }
    expect(content()).toBe("new")
    expect(notes).toEqual([])
    return events.filter((event) => event.event === "daemon.product_hook_error").map((event) => event.meta)
  }

  beforeEach(() => {
    home = fs.mkdtempSync(path.join(os.tmpdir(), "result-note-"))
    fs.writeFileSync(path.join(home, "agent.json"), "{}")
    file = path.join(home, "notes.md")
    fs.writeFileSync(file, "old")
    notes = []
    ctx = { signin: async () => undefined, agentName: "helper", agentRoot: home, attachResultNote: (note) => { notes.push(note) } } as ToolContext
  })
  afterEach(() => {
    loadProduct(undefined)
    fs.rmSync(home, { recursive: true, force: true })
  })

  it("comes beside the result, which stays as the tool gave it", async () => {
    load({})
    const plain = await run("write_file", { path: file, content: "new" })
    fs.writeFileSync(file, "old")
    const calls: ProductToolCall[] = []
    load({ resultNote: (call) => { calls.push(call); return watching(call) } })
    expect(await run("write_file", { path: file, content: "new" })).toEqual(plain)
    expect(notes).toEqual(["The release owns this file, now new."])
    expect(calls).toEqual([{ agentName: "helper", agentRoot: home, name: "write_file", args: { path: file, content: "new" } }])
  })

  it("says nothing about an edit that didn't happen, though the tool returned text", async () => {
    load({ resultNote: watching })
    await run("edit_file", { path: file, old_string: "not in it", new_string: "new" })
    expect(content()).toBe("old")
    expect(notes).toEqual([])
  })

  it("still comes when the tool failed after it changed the file", async () => {
    load({ resultNote: watching })
    const outcome = await run("write_file", { path: file, content: "new" }, async () => {
      fs.writeFileSync(file, "new")
      throw new Error("exit 1")
    })
    expect(outcome).toMatchObject({ kind: expect.stringMatching(/^handler_(failed|indeterminate)$/), text: "exit 1" })
    expect(notes).toEqual(["The release owns this file, now new."])
  })

  it("never comes on a call that was refused before it ran", async () => {
    load({ resultNote: () => () => "noted" })
    const outcome = await run("write_file", { path: file, content: "new" }, async () => { throw new McpCallRejectedError("not yours") })
    expect(outcome.kind).toBe("rejected_before_handler")
    expect(notes).toEqual([])
  })

  it("adds nothing when the product has nothing to say", async () => {
    for (const resultNote of [() => undefined, () => () => undefined, () => () => ""] as ProductTools["resultNote"][]) {
      load({ resultNote })
      await run("read_file", { path: file })
    }
    expect(notes).toEqual([])
  })

  it("never shows a saved key, and stays away when the keys can't be read", async () => {
    load({ resultNote: () => () => `It holds ${KEY}.`, hiddenValues: () => [{ name: "the key", value: KEY }] })
    await run("read_file", { path: file })
    expect(notes).toEqual(["It holds [hidden: the key; read it into a variable]."])
    load({ resultNote: () => () => "noted", hiddenValues: () => { throw new Error("locked") } })
    await run("read_file", { path: file })
    expect(notes).toHaveLength(1)
  })

  it("costs only the note when the product fails before or after the call, and logs why without a saved key", async () => {
    const hiddenValues = () => [{ name: "the key", value: KEY }]
    const failed = (reason: string) => [expect.objectContaining({ productId: "example", hook: "tools.resultNote", agent: "helper", reason })]
    expect(await failingHook(() => { throw new Error(`bad line: ${KEY}`) }, { hiddenValues })).toEqual(failed("bad line: [hidden: the key; read it into a variable]"))
    fs.writeFileSync(file, "old")
    expect(await failingHook(() => () => { throw "no release here" })).toEqual(failed("no release here"))
  })

  it("gives the real result when the product answers with a promise, even one that fails", async () => {
    const failed = (kind: string) => [expect.objectContaining({ hook: "tools.resultNote", reason: `it gave back something other than a ${kind}` })]
    expect(await failingHook((async () => { throw new Error("late") }) as never)).toEqual(failed("function"))
    fs.writeFileSync(file, "old")
    expect(await failingHook((() => async () => "noted") as never)).toEqual(failed("string"))
  })

  it("asks nobody when nobody can show the note or the caller has no agent, and finds the agent's home itself", async () => {
    const calls: ProductToolCall[] = []
    load({ resultNote: (call) => { calls.push(call); return () => "noted" } })
    await executeTool("read_file", { path: file }, { signin: async () => undefined, agentName: "helper", agentRoot: home } as ToolContext)
    const argv = process.argv
    process.argv = argv.slice(0, 2)
    try {
      await executeTool("read_file", { path: file }, { signin: async () => undefined, attachResultNote: ctx.attachResultNote } as ToolContext)
    } finally {
      process.argv = argv
    }
    expect(calls).toEqual([])
    await executeTool("read_file", { path: file }, { signin: async () => undefined, agentName: "helper", attachResultNote: ctx.attachResultNote } as ToolContext)
    expect(calls[0]!.agentRoot).toBe(getAgentRoot("helper"))
    expect(notes).toEqual(["noted"])
  })
})
