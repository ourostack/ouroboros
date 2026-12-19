import { spawn, spawnSync, type ChildProcess } from "node:child_process"
import { once } from "node:events"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { setTimeout as delay } from "node:timers/promises"
import { afterEach, describe, expect, it } from "vitest"

// What starting Ouro may cost. `ouro --version` and an agentless daemon must
// not load product SDKs that only some agents use; those load on the path that
// needs them. The caps are a ratchet: when a change makes startup leaner, lower
// them to the new numbers plus a little headroom; never raise one to make a
// change pass. The edge-benchmark workflow reports the same numbers per host.
const PRODUCT_SDKS = [
  "stripe",
  "@azure/storage-blob",
  "@azure/identity",
  "@azure/core-rest-pipeline",
  "mailparser",
  "smtp-server",
  "@microsoft/teams.apps",
  "@microsoft/teams.api",
  "@microsoft/teams.graph",
  // Model SDKs and the agent tool registry's libraries load with the first
  // turn or ping, in the process that runs it.
  "openai",
  "@anthropic-ai/sdk",
  "ajv",
  "fast-glob",
  "ws",
  // The SQLite driver loads with the first database a store opens.
  "better-sqlite3",
]
const CAPS = {
  version: { modules: 265, maxRssMb: 125 },
  daemon: { modules: 275, maxRssMb: 130 },
}

const REPO_ROOT = process.cwd()
const CENSUS = path.resolve(__dirname, "fixtures", "module-census.cjs")
const ENTRY = path.join(REPO_ROOT, "dist", "heart", "daemon", "ouro-entry.js")
const DAEMON_ENTRY = path.join(REPO_ROOT, "dist", "heart", "daemon", "daemon-entry.js")

interface Census {
  modules: number
  packages: Record<string, number>
  maxRssKb: number
}

const roots: string[] = []
afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

function sandbox(): { home: string; env: NodeJS.ProcessEnv; censusPath: string } {
  // The child changes cwd, so even a relative TMPDIR must yield absolute paths.
  const root = fs.mkdtempSync(path.resolve(os.tmpdir(), "ouro-lean-startup-"))
  roots.push(root)
  const home = path.join(root, "home")
  fs.mkdirSync(home)
  const censusPath = path.join(root, "census.json")
  return { home, censusPath, env: { ...process.env, HOME: home, TMPDIR: root, OURO_CENSUS_OUT: censusPath } }
}

function readCensus(file: string): Census {
  return JSON.parse(fs.readFileSync(file, "utf8")) as Census
}

function expectLean(census: Census, cap: { modules: number; maxRssMb: number }): void {
  const loadedSdks = PRODUCT_SDKS.filter((name) => census.packages[name])
  expect(loadedSdks, "product SDKs loaded at startup").toEqual([])
  expect(census.modules, `modules loaded (${JSON.stringify(census.packages)})`).toBeLessThanOrEqual(cap.modules)
  // maxRSS is kilobytes on Linux and bytes on macOS.
  const maxRssMb = process.platform === "darwin" ? census.maxRssKb / 1024 / 1024 : census.maxRssKb / 1024
  expect(maxRssMb, "peak RSS in MB").toBeLessThanOrEqual(cap.maxRssMb)
}

async function waitUntil(done: () => boolean, timeoutMs: number): Promise<void> {
  const deadline = performance.now() + timeoutMs
  while (!done() && performance.now() < deadline) await delay(50)
}

async function checkDaemonStartup(child: ChildProcess, socketPath: string, timeoutMs = 60_000): Promise<void> {
  const exited = () => child.exitCode !== null || child.signalCode !== null
  let startupError: Error | undefined
  child.on("error", (error) => { startupError = error })
  try {
    await waitUntil(() => !!startupError || exited() || fs.existsSync(socketPath), timeoutMs)
    if (startupError) throw startupError
    if (exited()) throw new Error(`daemon exited before opening its socket (${child.signalCode ?? child.exitCode})`)
    expect(fs.existsSync(socketPath), "daemon opened its socket").toBe(true)
  } finally {
    if (child.pid !== undefined) {
      // TERM lets the census hook write its report. A sent signal doesn't mean the child exited.
      for (const signal of ["SIGTERM", "SIGKILL"] as const) {
        if (exited()) break
        child.kill(signal)
        await waitUntil(exited, 2_000)
      }
      expect.soft(exited(), `daemon ${child.pid} did not exit after SIGKILL`).toBe(true)
    }
  }
}

describe("lean startup", () => {
  it("`ouro --version` loads no product SDKs and stays under its module and memory caps", () => {
    const { home, env, censusPath } = sandbox()
    const result = spawnSync(process.execPath, ["--require", CENSUS, ENTRY, "--version"], { cwd: home, env, encoding: "utf8" })
    expect(result.status, result.stderr).toBe(0)
    expectLean(readCensus(censusPath), CAPS.version)
  })

  it("an agentless daemon loads no product SDKs and stays under its module and memory caps", async () => {
    const { home, env, censusPath } = sandbox()
    // Bind inside the private cwd. An absolute path can exceed the Unix socket length limit.
    const socket = "daemon.sock"
    const child = spawn(process.execPath, ["--require", CENSUS, DAEMON_ENTRY, "--socket", socket], { cwd: home, env, stdio: "ignore" })
    await checkDaemonStartup(child, path.join(home, socket))
    expectLean(readCensus(censusPath), CAPS.daemon)
  })

  it("reports the spawn error when the daemon cannot start", async () => {
    const { home, env } = sandbox()
    const child = spawn(path.join(home, "missing"), [], { cwd: home, env, stdio: "ignore" })
    await expect(checkDaemonStartup(child, path.join(home, "daemon.sock"), 1_000)).rejects.toMatchObject({ code: "ENOENT" })
  })

  it("reports an early exit instead of waiting for the socket deadline", async () => {
    const { home, env } = sandbox()
    const child = spawn(process.execPath, ["-e", "process.exit(42)"], { cwd: home, env, stdio: "ignore" })
    await expect(checkDaemonStartup(child, path.join(home, "daemon.sock"), 2_000)).rejects.toThrow(/exited.*42/)
  })

  it.each(["SIGTERM", "SIGKILL"] as const)("reaps a never-ready daemon with %s and keeps the socket failure", async (signal) => {
    const { home, env } = sandbox()
    const script = `
      if (process.argv[1] === "SIGKILL") process.on("SIGTERM", () => {})
      setTimeout(() => process.exit(99), 10_000)
      process.send("started")
    `
    const child = spawn(process.execPath, ["-e", script, signal], { cwd: home, env, stdio: ["ignore", "ignore", "ignore", "ipc"] })
    try {
      // Start the short readiness deadline only after the TERM handler is installed.
      await once(child, "message", { signal: AbortSignal.timeout(5_000) })
      await expect(checkDaemonStartup(child, path.join(home, "daemon.sock"), 50)).rejects.toThrow("daemon opened its socket")
      expect(child.signalCode).toBe(signal)
    } finally {
      if (child.pid && child.exitCode === null && child.signalCode === null) {
        child.kill("SIGKILL")
        await once(child, "exit", { signal: AbortSignal.timeout(2_000) })
      }
    }
  }, 15_000)
})
