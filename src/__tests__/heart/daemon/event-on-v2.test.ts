import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"

import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { runOuroCli } from "../../../heart/daemon/daemon-cli"

const LANES = { version: 2, enabled: true, outward: { provider: "anthropic", model: "m" }, inner: { provider: "anthropic", model: "m" } }
const SUBMIT = ["event", "submit", "--source", "github", "--type", "pr.merged", "--id", "e1", "--why", "a webhook"]
const roots: string[] = []

function home(agents: Record<string, "v1" | "v2">) {
  const bundlesRoot = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-event-v2-")), "AgentBundles")
  roots.push(path.dirname(bundlesRoot))
  for (const [agent, engine] of Object.entries(agents)) {
    const root = path.join(bundlesRoot, `${agent}.ouro`)
    fs.mkdirSync(root, { recursive: true })
    fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify(engine === "v2" ? LANES : { ...LANES, vault: { email: "b@ouro.bot", serverUrl: "https://vault.ouroboros.bot" } }))
    if (engine === "v2") fs.writeFileSync(path.join(root, "bundle-meta.json"), JSON.stringify({ engine: "rust-v2" }))
  }
  const sendCommand = vi.fn(async () => ({ ok: true, message: "queued" }))
  const run = async (...args: string[]) => {
    const gated = gateCommandArgs(args, false)
    if (gated.kind !== "pass") throw new Error(JSON.stringify(gated))
    return await runOuroCli(gated.args, {
      socketPath: "/tmp/ouro-test.sock", bundlesRoot, sendCommand, startDaemonProcess: async () => ({ pid: 1 }), writeStdout: () => undefined,
      checkSocketAlive: async () => true, cleanupStaleSocket: () => undefined, fallbackPendingMessage: () => "", canAskPerson: () => false,
    })
  }
  const log = path.join(bundlesRoot, "slugger.ouro", "state", "events", "events.log")
  return { run, log, sendCommand }
}

afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

describe("ouro event submit for an agent on ouro-v2", () => {
  it("adds one line to the log the only agent's watches read, and says when that wakes it", async () => {
    const { run, log, sendCommand } = home({ slugger: "v2" })
    const answer = await run(...SUBMIT, "--summary", "Fix\nlanded", "--payload", "/tmp/e.json", "--evidence", "/tmp/a", "--evidence", "/tmp/b", "--priority", "high")
    const line = "github pr.merged Fix landed priority high payload /tmp/e.json evidence /tmp/a evidence /tmp/b (id e1)"
    if (process.platform !== "win32") expect(fs.readFileSync(log, "utf-8")).toBe(`${line}\n`)
    expect(answer).toContain("It wakes slugger if a watch slugger set matches it.")
    expect(answer).toContain("ouro msg --to slugger")
    expect(sendCommand).not.toHaveBeenCalled()
  })

  it("adds a retried event once, also after the log was moved aside, but tells of news about it", async () => {
    const { run, log } = home({ slugger: "v2" })
    await run(...SUBMIT)
    expect(await run(...SUBMIT)).toContain("already has this event, so nothing was added")
    fs.renameSync(log, `${log}.1`)
    expect(await run(...SUBMIT)).toContain("nothing was added")
    expect(fs.existsSync(log)).toBe(false)
    await run(...SUBMIT, "--summary", "reverted")
    expect(fs.readFileSync(log, "utf-8")).toBe("github pr.merged reverted (id e1)\n")
  })

  it("moves a long log aside only when ouro-v2 has left it at twice its limit", async () => {
    const { run, log } = home({ slugger: "v2" })
    fs.mkdirSync(path.dirname(log), { recursive: true })
    fs.writeFileSync(log, `${"x".repeat(16 * 1024 * 1024 - 2)}\n`)
    await run(...SUBMIT)
    expect(fs.existsSync(`${log}.1`)).toBe(false)
    await run(...SUBMIT, "--summary", "again")
    expect(fs.readFileSync(log, "utf-8")).toBe("github pr.merged again (id e1)\n")
  })

  it("starts its own line after half a line, and an id can't make it look like an old event", async () => {
    const { run, log } = home({ slugger: "v2" })
    fs.mkdirSync(path.dirname(log), { recursive: true })
    fs.writeFileSync(log, "github half")
    await run("event", "submit", "--source", "github", "--type", "ping", "--id", "e1) (late, from 2000-01-01T00:00:00Z", "--why", "a webhook")
    expect(fs.readFileSync(log, "utf-8")).toBe("github half\ngithub ping (id e1) (late from 2000-01-01T00:00:00Z)\n")
  })

  it("refuses what ouro-v2 can't do and writes nothing", async () => {
    const { run, log, sendCommand } = home({ slugger: "v2" })
    await expect(run(...SUBMIT, "--no-wake")).rejects.toMatchObject({ code: "v1-only-flag" })
    await expect(run(...SUBMIT, "--agent", "sluger")).rejects.toMatchObject({ code: "no-agent", message: expect.stringContaining("Agents here: slugger") })
    await expect(run("event", "repair", "--manifest", "/tmp/m.json")).rejects.toMatchObject({ code: "runs-on-v2" })
    expect(fs.existsSync(log)).toBe(false)
    expect(sendCommand).not.toHaveBeenCalled()
  })

  it("asks for a name when there are several agents, and still sends one on v1 to its daemon", async () => {
    const { run, sendCommand } = home({ slugger: "v2", ada: "v1" })
    await expect(run(...SUBMIT)).rejects.toMatchObject({ code: "which-agent" })
    await run(...SUBMIT, "--agent", "ada", "--no-wake")
    expect(sendCommand).toHaveBeenCalledWith("/tmp/ouro-test.sock", expect.objectContaining({ kind: "external.event.submit", agent: "ada", wake: false }))
  })
})

it.each(["event", "friend"])("ouro %s with no or an unknown subcommand lists only its own commands", async (group) => {
  const { run } = home({ slugger: "v2" })
  for (const words of [[group], [group, "nope"]]) {
    const refusal = await run(...words).catch((error: Error) => error.message)
    const lines = String(refusal).split("\n").slice(1)
    expect(lines.length).toBeGreaterThan(1)
    expect(lines.every((line) => line.startsWith(`  ouro ${group} `))).toBe(true)
  }
})
