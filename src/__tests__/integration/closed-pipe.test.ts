import { spawn } from "node:child_process"
import { once } from "node:events"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { text } from "node:stream/consumers"
import { afterEach, describe, expect, it } from "vitest"

const ENTRY = path.join(process.cwd(), "dist", "heart", "daemon", "ouro-entry.js")

const roots: string[] = []
afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

// With stderr closed, a crash is as quiet as a refusal and has the same exit code, so this writes it down.
function crashLog(home: string): { args: string[]; read: () => string } {
  const said = path.join(home, "crash.txt")
  const hook = path.join(home, "crash.cjs")
  const write = `require("node:fs").writeFileSync(${JSON.stringify(said)}, String(e.stack))`
  fs.writeFileSync(hook, `process.on("uncaughtExceptionMonitor", (e) => ${write})`)
  return { args: ["--require", hook], read: () => (fs.existsSync(said) ? fs.readFileSync(said, "utf-8") : "") }
}

describe("ouro with a reader that has gone, as in `ouro help | head -1`", () => {
  it.each([
    [["help"], "stdout", 0],
    // Refused by the gate, which leaves the process to end by itself: `process.exit` would hide the write error.
    [["msg", "--to", "inbox-agent", "hello"], "stderr", 1],
    [["hook", "post-tool-use", "--agent", "pipe-standin"], "stdout", 0],
  ] as const)("%j with %s closed ends quietly with its own exit code", async (args, closed, exitCode) => {
    const home = fs.mkdtempSync(path.resolve(os.tmpdir(), "ouro-closed-pipe-"))
    roots.push(home)
    const crash = crashLog(home)
    const child = spawn(process.execPath, [...crash.args, ENTRY, ...args], {
      cwd: home,
      env: { ...process.env, HOME: home, TMPDIR: home },
      stdio: ["ignore", "pipe", "pipe"],
    })
    // Closed before the command has loaded, so its first write already has no reader.
    child[closed].destroy()
    const said = text(closed === "stdout" ? child.stderr : child.stdout)
    const [code] = await once(child, "close")
    expect(await said).toBe("")
    expect(crash.read()).toBe("")
    expect(code).toBe(exitCode)
  })

  it("stops following", async () => {
    const home = fs.mkdtempSync(path.resolve(os.tmpdir(), "ouro-closed-pipe-"))
    roots.push(home)
    const bundle = path.join(home, "AgentBundles", "pipe-standin.ouro")
    fs.mkdirSync(bundle, { recursive: true })
    fs.writeFileSync(path.join(bundle, "agent.json"), JSON.stringify({ version: 2, enabled: true }))
    const child = spawn(process.execPath, [ENTRY, "thoughts", "--agent", "pipe-standin", "--follow"], {
      cwd: home,
      env: { ...process.env, HOME: home, TMPDIR: home },
      stdio: ["ignore", "pipe", "pipe"],
    })
    child.stdout.destroy()
    const said = text(child.stderr)
    const [code] = await once(child, "close")
    expect(await said).toBe("")
    expect(code).toBe(0)
  })
})
