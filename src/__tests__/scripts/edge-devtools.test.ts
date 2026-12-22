import * as fs from "fs"
import * as os from "os"
import * as path from "path"

import { afterEach, describe, expect, it } from "vitest"

const { launchEdge } = require(path.resolve(__dirname, "../../../scripts/edge-devtools.cjs"))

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
server.on("connection", (socket) => socket.on("message", (data) => socket.send(JSON.stringify({ id: JSON.parse(data).id, result: { pid: process.pid } }))))
`

describe("launchEdge", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "edge-devtools-"))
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
})
