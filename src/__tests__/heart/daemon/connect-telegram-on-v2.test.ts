// `ouro connect telegram` for an agent on ouro-v2 on a Mac, where ouro-v2 sets the channel up itself.
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

const platform = Object.getOwnPropertyDescriptor(process, "platform")!
let dir = ""

beforeEach(() => {
  Object.defineProperty(process, "platform", { ...platform, value: "darwin" })
  dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-telegram-v2-"))
  const root = path.join(dir, "AgentBundles", "ada.ouro")
  fs.mkdirSync(root, { recursive: true })
  const lane = { provider: "minimax", model: "M3" }
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({ version: 2, enabled: true, outward: lane, inner: lane }))
  fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
})

afterEach(() => {
  Object.defineProperty(process, "platform", platform)
  fs.rmSync(dir, { recursive: true, force: true })
})

/** A Mac where doctor says `sense` of Telegram, or where it is off. */
function mac(sense?: { ok: boolean; code: string; says: string; runs_on?: string }, over: Partial<OuroCliDeps> = {}) {
  const captureV2Command = vi.fn(async ([name]: string[]) => {
    const data = name === "senses" ? { senses: [{ id: "telegram", enabled: Boolean(sense) }] }
      : name === "doctor" ? { senses: sense ? [{ sense: "telegram", runs_on: null, ...sense }] : [] }
        : name === "auth" ? { configured: true }
          : { lanes: [{ lane: "outward", provider: "minimax", model: "M3", answered_ms: 1, error: null }] }
    return { exitCode: 0, stdout: JSON.stringify({ data }), stderr: "" }
  })
  const runV2Command = vi.fn(async (): Promise<number | null> => 0)
  const deps = {
    socketPath: "/tmp/ouro-test.sock",
    bundlesRoot: path.join(dir, "AgentBundles"),
    sendCommand: vi.fn(async () => ({ ok: true })),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => ""),
    canAskPerson: () => true,
    promptSecret: vi.fn(async () => " 1:typed "),
    setExitCode: vi.fn(),
    captureV2Command,
    runV2Command,
    ...over,
  } as unknown as OuroCliDeps
  const connect = async (...args: string[]) => {
    const gated = gateCommandArgs(["connect", ...args, "--agent", "ada"], false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, deps)
  }
  return { deps, connect, runV2Command }
}

const handedOver = (token: string) => ["senses", ["senses", "--connect", "telegram", "--bundle", path.join(dir, "AgentBundles", "ada.ouro")], { input: token }]
const cutOff = { ok: false, code: "sense_disconnected", says: "sense-telegram isn't connected" }
const works = { ok: true, code: "sense_ok", says: "last heard 2m ago" }

describe("ouro connect telegram on ouro-v2", () => {
  it("hands ouro-v2 the token, typed or from a file, and leaves the answer to it", async () => {
    const typed = mac()
    expect(await typed.connect("telegram")).toBe("")
    expect(typed.runV2Command.mock.calls).toEqual([handedOver("1:typed")])

    const file = path.join(dir, "token")
    fs.writeFileSync(file, "2:filed\n")
    // A file replaces the token of a channel that already works.
    const filed = mac(works, { canAskPerson: () => false, runV2Command: vi.fn(async () => 1) })
    await filed.connect("telegram", "--api-key-file", file)
    expect(vi.mocked(filed.deps.runV2Command!).mock.calls).toEqual([handedOver("2:filed")])
    expect(filed.deps.setExitCode).toHaveBeenCalledWith(1)
  })

  it("asks for nothing when it works, and says how to give it another bot", async () => {
    const here = mac(works)
    expect(await here.connect("telegram")).toMatch(/^Telegram is set up\. last heard 2m ago\. To give it another bot, run: ouro connect telegram --agent ada --api-key-file /)
    expect(here.runV2Command).not.toHaveBeenCalled()
  })

  it("sets a broken one up again when someone can type the token, and else says how", async () => {
    const here = mac(cutOff)
    await here.connect("telegram")
    expect(here.deps.writeStdout).toHaveBeenCalledWith(expect.stringMatching(/isn't connected\..*press Return and run: ouro repair --agent ada$/))
    expect(here.runV2Command.mock.calls).toEqual([handedOver("1:typed")])

    await expect(mac(cutOff, { canAskPerson: () => false }).connect("telegram")).rejects.toMatchObject({
      code: "sense-not-working", message: expect.stringMatching(/Run: ouro repair --agent ada\n[^]*To set it up again with its bot's token: ouro connect telegram --agent ada --api-key-file /),
    })
    // Nothing is wrong with the bot when the agent just isn't running.
    await expect(mac({ ok: false, code: "daemon_not_running", says: "no daemon" }).connect("telegram")).rejects.toThrow("Run: ouro up --agent ada")
  })

  it("never suggests a second copy while another machine has it", async () => {
    const elsewhere = await mac({ ...works, runs_on: "new-mac" }).connect("telegram")
    expect(elsewhere).toBe("Telegram is set up. Runs on new-mac, so leave it off here.")

    const silent = { ok: false, code: "sense_disconnected", says: "ran on new-mac, which hasn't been heard from lately", runs_on: "new-mac" }
    const only = /only if it is gone from new-mac/
    const typed = mac(silent)
    await typed.connect("telegram")
    expect(typed.deps.writeStdout).toHaveBeenCalledWith(expect.stringMatching(only))
    await expect(mac(silent, { canAskPerson: () => false }).connect("telegram")).rejects.toThrow(only)
  })

  it("without a terminal, says how to pass the token", async () => {
    await expect(mac(undefined, { canAskPerson: () => false }).connect("telegram")).rejects.toMatchObject({
      code: "needs-terminal", message: expect.stringContaining("ouro connect telegram --agent ada --api-key-file"),
    })
  })

  it("offers it in the menu without pressing it on anyone", async () => {
    const menu = (await mac(undefined, { canAskPerson: () => false }).connect()).replace(/\s+/g, " ")
    expect(menu).toMatch(/Telegram ◌ not attached Off\. It needs a bot of its own, .*run: ouro connect telegram --agent ada/)
    expect(menu).toContain("Nothing needs doing")
  })
})
