import * as fs from "fs"
import * as os from "os"
import * as path from "path"

import { afterEach, beforeEach, describe, expect, it } from "vitest"

const { launchEdge, openTab } = require(path.resolve(__dirname, "../../../scripts/edge-devtools.cjs"))

// A stand-in for the browser launchEdge returns: it records the DevTools calls openTab makes and keeps the one
// credential the virtual authenticator holds, so getCredentials/count() reflect add and remove. setCount() stands in for
// the authenticator bumping its own counter when a page uses the key. No real Edge, no network.
function fakeBrowser() {
  const calls: Array<[string, any]> = []
  let held: Array<{ credentialId: string; signCount: number }> = []
  const send = async (method: string, params: any = {}) => {
    calls.push([method, params])
    if (method === "Target.createTarget") return { targetId: "t" }
    if (method === "Target.attachToTarget") return { sessionId: "s" }
    if (method === "WebAuthn.addVirtualAuthenticator") return { authenticatorId: "k" }
    if (method === "WebAuthn.addCredential") held = [{ credentialId: params.credential.credentialId, signCount: params.credential.signCount }]
    if (method === "WebAuthn.removeCredential") held = []
    if (method === "WebAuthn.getCredentials") return { credentials: held }
    return {}
  }
  return { send, calls, setCount: (n: number) => { if (held[0]) held[0].signCount = n } }
}
const addedCounts = (calls: Array<[string, any]>) => calls.filter(([m]) => m === "WebAuthn.addCredential").map(([, p]) => p.credential.signCount)
const removals = (calls: Array<[string, any]>) => calls.filter(([m]) => m === "WebAuthn.removeCredential")
const KEY = { credentialId: "cred", rpId: "github.com", privateKey: "pk", isResidentCredential: true }

describe("openTab", () => {
  it("keeps a disposable tab in its off-the-record browser context", async () => {
    const browser = fakeBrowser()
    await openTab(browser, { browserContextId: "disposable" })
    expect(browser.calls[0]).toEqual(["Target.createTarget", { url: "about:blank", browserContextId: "disposable" }])
  })

  it("adds an agent-only key once from the clock and leaves arm() a no-op, never touching a vault", async () => {
    const before = Math.floor(Date.now() / 1000)
    const browser = fakeBrowser()
    const tab = await openTab(browser, { credential: KEY })
    await tab.arm()
    await tab.arm()
    const counts = addedCounts(browser.calls)
    expect(counts).toHaveLength(1) // added once at creation; arm() does nothing for an agent-only key
    expect(counts[0]).toBeGreaterThanOrEqual(before) // a clock value, not a small enrolment counter
    expect(removals(browser.calls)).toHaveLength(0)
  })

  it("sends exactly the number a shared key's next() saved, a fresh one reset before each press", async () => {
    const saved: number[] = []
    const shared = { next: async () => { const n = 42 + saved.length; saved.push(n); return n } }
    const browser = fakeBrowser()
    const tab = await openTab(browser, { credential: KEY, transport: "internal", shared })
    expect(addedCounts(browser.calls)).toEqual([]) // a shared key is left out until arm() adds it with a saved number
    await tab.arm()
    await tab.arm()
    // The authenticator adds one for each assertion, so a saved number N is set as N - 1 and sent as N.
    expect(addedCounts(browser.calls)).toEqual([41, 42])
    expect(saved).toEqual([42, 43])
    expect(removals(browser.calls)).toHaveLength(2) // each arm removes any earlier credential before adding it back
  })

  it("tells next() the count the authenticator has reached, so a stray extra assertion is caught up", async () => {
    const observed: number[] = []
    const shared = { next: async (o: number) => { observed.push(o); return 50 + observed.length } }
    const browser = fakeBrowser()
    const tab = await openTab(browser, { credential: KEY, transport: "internal", shared })
    await tab.arm() // nothing held yet → 0
    browser.setCount(70) // the page used the key more than once; its counter is now past what we set
    expect(await tab.count()).toBe(70)
    await tab.arm() // reads 70 and hands it to next()
    expect(observed).toEqual([0, 70])
  })

  it("does not reset or press when a shared key's save fails", async () => {
    const shared = { next: async () => { throw new Error("the save did not land") } }
    const browser = fakeBrowser()
    const tab = await openTab(browser, { credential: KEY, transport: "internal", shared })
    await expect(tab.arm()).rejects.toThrow("the save did not land")
    expect(addedCounts(browser.calls)).toEqual([]) // no credential ever added: next() runs and throws before the add
    expect(removals(browser.calls)).toHaveLength(0)
  })
})

// Stands in for Edge: like the real one, it writes its DevTools port into the profile a moment after it starts, and
// leaves the file behind when it quits.
const FAKE_EDGE = `#!${process.execPath}
const fs = require("fs")
const { WebSocketServer } = require(${JSON.stringify(require.resolve("ws"))})
const profile = process.argv.find((a) => a.startsWith("--user-data-dir=")).split("=")[1]
const server = new WebSocketServer({ port: 0, host: "127.0.0.1" }, () => setTimeout(() => {
  fs.mkdirSync(profile, { recursive: true })
  fs.writeFileSync(profile + "/DevToolsActivePort", server.address().port + "\\n/devtools/browser/x")
}, 200))
server.on("connection", (socket) => socket.on("message", (data) => {
  const message = JSON.parse(data)
  socket.send(JSON.stringify({ id: message.id, result: { pid: process.pid, args: process.argv.slice(2) } }))
  if (message.method === "Test.disconnect") socket.close()
}))
`

describe("launchEdge", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "edge-devtools-"))
  beforeEach(() => fs.mkdirSync(dir, { recursive: true }))
  afterEach(() => fs.rmSync(dir, { recursive: true, force: true }))

  it("reaches a new Edge on a profile an earlier one used, and says when Edge can't start", async () => {
    const app = path.join(dir, "edge")
    fs.writeFileSync(app, FAKE_EDGE, { mode: 0o755 })
    const profile = path.join(dir, "profile")
    const pids = []
    for (let run = 0; run < 2; run++) {
      const browser = await launchEdge({ profile, app })
      pids.push((await browser.send("Browser.getVersion")).pid)
      await browser.close()
      expect(fs.existsSync(path.join(profile, "DevToolsActivePort"))).toBe(true)
    }
    expect(new Set(pids).size).toBe(2)

    await expect(launchEdge({ profile, app: path.join(dir, "missing") })).rejects.toThrow("could not start Microsoft Edge")
  })

  it("keeps its unseen page off macOS's lowest priority, where GitHub's sign-in never finished loading on a full Mac", async () => {
    const app = path.join(dir, "edge")
    fs.writeFileSync(app, FAKE_EDGE, { mode: 0o755 })
    const browser = await launchEdge({ profile: path.join(dir, "profile"), app })
    const { args } = await browser.send("Browser.getVersion")
    await browser.close()
    expect(args).toEqual(expect.arrayContaining(["--disable-renderer-backgrounding", "--disable-backgrounding-occluded-windows"]))
  })

  it("runs shutdown once and rejects commands after DevTools disconnects", async () => {
    const app = path.join(dir, "edge")
    fs.writeFileSync(app, FAKE_EDGE, { mode: 0o755 })
    let closedMessage = ""
    const browser = await launchEdge({
      profile: path.join(dir, "profile"), app,
      beforeClose: async (send: (method: string) => Promise<unknown>) => {
        await send("Storage.clearCookies").catch((error: Error) => { closedMessage = error.message; throw error })
      },
    })
    await browser.send("Test.disconnect")
    await new Promise((resolve) => setTimeout(resolve, 50))
    const closing = browser.close()
    expect(browser.close()).toBe(closing)
    await closing
    expect(closedMessage).toBe("Storage.clearCookies: Edge closed")
    await expect(browser.send("Browser.getVersion")).rejects.toThrow("Edge closed")
  })
})
