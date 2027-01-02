import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

let root: string

beforeEach(() => {
  root = fs.mkdtempSync(path.join(os.tmpdir(), "unknown-agent-"))
  // `off` is turned off and `notes` isn't an agent.
  for (const [folder, config] of [["ada.ouro", { enabled: true }], ["off.ouro", { enabled: false }], ["notes", null]] as const) {
    fs.mkdirSync(path.join(root, folder))
    if (config) fs.writeFileSync(path.join(root, folder, "agent.json"), JSON.stringify({ version: 2, ...config }))
  }
})

afterEach(() => fs.rmSync(root, { recursive: true, force: true }))

function shell(): OuroCliDeps {
  return {
    socketPath: path.join(root, "no.sock"),
    bundlesRoot: root,
    homeDir: root,
    sendCommand: vi.fn(async () => ({ ok: true, summary: "ok" })),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => ""),
    promptInput: vi.fn(async () => ""),
    promptSecret: vi.fn(async () => ""),
  }
}

describe("a command given an agent name nobody here has", () => {
  it.each([
    ["reads records", ["friend", "list", "--agent", "Nobody"]],
    ["would make the folder", ["friend", "create", "--name", "Ari", "--agent", "Nobody"]],
    ["sets up a tool for it", ["setup", "--tool", "claude-code", "--agent", "Nobody"]],
    ["would ask for a key first", ["connect", "search", "--agent", "Nobody"]],
    ["opens its vault", ["vault", "status", "--agent", "Nobody"]],
    ["names it with --to", ["msg", "--to", "Nobody", "hi"]],
  ])("refuses when it %s", async (_which, args) => {
    const deps = shell()
    await expect(runOuroCli(args, deps)).rejects.toMatchObject({
      code: "no-agent",
      message: "There is no agent named Nobody here. Agents here: ada, off.",
    })
    for (const untouched of [deps.writeStdout, deps.sendCommand, deps.promptInput, deps.promptSecret, deps.fallbackPendingMessage]) {
      expect(untouched).not.toHaveBeenCalled()
    }
    expect(fs.readdirSync(root).sort()).toEqual(["ada.ouro", "notes", "off.ouro"])
  })

  it.each([
    ["status", ["status", "--agent", "SerpentGuide"]],
    ["msg", ["msg", "--to", "SerpentGuide", "hi"]],
    ["repair", ["repair", "--agent", "SerpentGuide"]],
    ["mcp list", ["mcp", "list", "--agent", "SerpentGuide"]],
  ])("says SerpentGuide isn't an agent here when ouro %s names it beside an ouro-v2 agent", async (_which, args) => {
    fs.writeFileSync(path.join(root, "ada.ouro", "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
    const deps = shell()
    await expect(runOuroCli(args, deps)).rejects.toMatchObject({
      code: "no-agent",
      message: expect.stringMatching(/^There is no agent named SerpentGuide (to run )?here\. Agents here: ada\.$/),
    })
    expect(deps.sendCommand).not.toHaveBeenCalled()
  })

  it("still answers for an agent that is turned off", async () => {
    await expect(runOuroCli(["friend", "list", "--agent", "off"], shell())).resolves.toContain("no friends")
  })

  it("lets a hook through without touching anything, so the coding tool carries on", async () => {
    const deps = shell()
    await expect(runOuroCli(["hook", "session-start", "--agent", "Nobody"], deps)).resolves.toBe(JSON.stringify({ continue: true }))
    expect(deps.sendCommand).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(root, "Nobody.ouro"))).toBe(false)
  })
})
