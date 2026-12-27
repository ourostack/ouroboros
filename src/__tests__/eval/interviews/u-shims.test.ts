import fs from "node:fs"
import path from "node:path"
import vm from "node:vm"
import { describe, expect, it } from "vitest"

type Port = EventTarget & { onmessage: ((event: { data: unknown }) => void) | null; postMessage: (data: unknown) => void; close: () => void }
type Page = { MessageChannel: new () => { port1: Port; port2: Port } }
const SHIMS = fs.readFileSync(path.resolve(__dirname, "../../../../deploy/eval/u/tools/runtime/shims.js"), "utf8")

/** The stand-ins on a page as bare as jsdom's where they look, with what they build on. */
function page(over: Record<string, unknown> = {}): Page {
  const window = { Element: class {}, document: {}, EventTarget, MessageEvent, setTimeout, ...over }
  vm.runInNewContext(SHIMS, { window })
  return window as unknown as Page
}
const settle = () => new Promise((resolve) => setTimeout(resolve, 20))

describe("the grading page's MessageChannel stand-in", () => {
  it("delivers each message to the other port in a later task, to onmessage and to listeners", async () => {
    const { port1, port2 } = new (page().MessageChannel)()
    const heard: unknown[] = []
    port1.onmessage = (event) => heard.push(["port1", event.data])
    port2.addEventListener("message", (event) => heard.push(["port2", (event as MessageEvent).data]))
    port2.postMessage("a")
    port1.postMessage("b")
    expect(heard).toEqual([])
    await settle()
    expect(heard).toEqual([["port1", "a"], ["port2", "b"]])
  })

  it("gives a closed port nothing more, and still delivers what it had sent", async () => {
    const { port1, port2 } = new (page().MessageChannel)()
    const heard: unknown[] = []
    port1.onmessage = (event) => heard.push(["port1", event.data])
    port2.onmessage = (event) => heard.push(["port2", event.data])
    port1.postMessage("sent before closing")
    port2.postMessage("to a port that closes")
    port1.close()
    port2.postMessage("after")
    await settle()
    expect(heard).toEqual([["port2", "sent before closing"]])
  })

  it("leaves a page's own MessageChannel alone", () => {
    class Own {}
    expect(page({ MessageChannel: Own }).MessageChannel).toBe(Own)
  })
})
