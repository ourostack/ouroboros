import { spawnSync } from "node:child_process"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it } from "vitest"

const entry = path.resolve("dist/heart/daemon/ouro-entry.js")

describe.skipIf(process.platform === "win32")("ouro without a terminal", () => {
  let home: string

  function agent(name: string, v2: boolean): void {
    const root = path.join(home, "AgentBundles", `${name}.ouro`)
    fs.mkdirSync(path.join(root, "state"), { recursive: true })
    const lane = { provider: "anthropic", model: "test" }
    fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({
      version: 2, enabled: true, sync: { enabled: true }, outward: lane, inner: lane,
    }))
    if (v2) fs.writeFileSync(path.join(root, "state", "daemon.json"), JSON.stringify({ pid: process.pid }))
  }

  function run(args: string[], script: string) {
    fs.writeFileSync(path.join(home, "ouro-v2"), `#!/bin/sh\n${script}\n`, { mode: 0o755 })
    const result = spawnSync(process.execPath, [entry, ...args], {
      cwd: home, env: { HOME: home, PATH: home, TMPDIR: home }, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"],
    })
    if (result.error) throw result.error
    return result
  }

  beforeEach(() => {
    home = fs.mkdtempSync(path.resolve(os.tmpdir(), "ouro-repair-"))
    agent("Ada", true)
  })
  afterEach(() => fs.rmSync(home, { recursive: true, force: true }))

  it("prints the unanswered v1 steps, repairs the v2 agent and exits with work left", () => {
    agent("Old Agent", false)
    const { status, stdout, stderr } = run(["repair"], `
      [ "$*" = "doctor --fix --probe --bundle $HOME/AgentBundles/Ada.ouro" ] || exit 1
      echo "Ada repaired"
    `)
    expect(stdout, stderr).toContain("Ada repaired")
    expect(stdout).toContain("ouro vault create --agent 'Old Agent'")
    expect(stdout).toContain("ouro vault recover --agent 'Old Agent' --from <json>")
    expect(stdout).not.toMatch(/Choose|Skip for now/)
    expect(status).toBe(3)
  })

  it.each([
    { args: ["check", "--lane", "inner"], what: "inner" },
    { args: ["auth", "verify", "--provider", "anthropic"], what: "anthropic" },
    { args: ["repair"], what: "models" },
  ])("announces $args before ouro-v2 answers and leaves stdout alone", ({ args, what }) => {
    const { status, stdout, stderr } = run([...args, "--agent", "Ada"], `
      echo "connection refused" >&2
      echo '{"ok":false}'
      exit 1
    `)
    const [progress, failure] = stderr.trim().split("\n")
    expect(progress).toContain("Ada")
    expect(progress).toContain(what)
    expect(failure).toBe("connection refused")
    expect(JSON.parse(stdout)).toEqual({ ok: false })
    expect(status).toBe(1)
  })
})
