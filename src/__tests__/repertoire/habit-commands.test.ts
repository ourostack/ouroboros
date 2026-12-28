import { spawn, type ChildProcess } from "node:child_process"
import { once } from "node:events"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import { listProcesses, stopProcessTree } from "../../repertoire/stop-process-tree"

const started: ChildProcess[] = []
let home: string
let folder: string

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), "habit-commands-"))
  folder = path.join(home, ".ouro-cli", "daemon", "habit-commands")
  vi.stubEnv("HOME", home)
})
afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllEnvs()
  for (const child of started.splice(0)) child.kill("SIGKILL")
  fs.rmSync(home, { recursive: true, force: true })
})

/** The module as a new process has it: it knows only what was saved. */
async function fresh() {
  vi.resetModules()
  return import("../../repertoire/habit-commands")
}

const SLEEP = "setTimeout(() => {}, 60000)"
const WITH_CHILD = `const { spawn } = require("node:child_process"); const child = spawn(process.execPath, ["-e", "${SLEEP}"], { detached: true, stdio: "ignore" }); console.log(process.pid, child.pid); ${SLEEP}`

/** A command in a group of its own, with a child in a session of its own. */
async function command() {
  const child = spawn(process.execPath, ["-e", WITH_CHILD], { detached: true, stdio: ["ignore", "pipe", "inherit"] })
  started.push(child)
  const [line] = await once(child.stdout!, "data")
  return { pid: child.pid!, pids: String(line).trim().split(" ").map(Number) }
}
const alive = (pid: number) => listProcesses().some((row) => row.pid === pid && !row.ended)
const allGone = (pids: number[]) => vi.waitFor(() => expect(pids.filter(alive)).toEqual([]), { timeout: 5000 })
const recordOf = (pid: number) => path.join(folder, `${pid}.json`)

describe.skipIf(process.platform === "win32")("the commands habits run", () => {
  it("a stop ends the shell tool's command and what it started, for that agent only", async () => {
    const commands = await fresh()
    const { shellToolDefinitions } = await import("../../repertoire/tools-shell")
    const { setAgentName } = await import("../../heart/identity")
    setAgentName("butler")
    const out = path.join(home, "pids")
    fs.writeFileSync(path.join(home, "work.js"), WITH_CHILD)
    const run = shellToolDefinitions[0].handler(
      { command: `"${process.execPath}" work.js > pids`, cwd: home, timeout_ms: 60_000 } as never,
      { signin: async () => undefined, habitSession: { habitName: "daily" } } as never,
    )
    const ended = expect(run).rejects.toThrow("command-cancelled")
    await vi.waitFor(() => expect(fs.readFileSync(out, "utf8")).toContain("\n"), { timeout: 10_000 })
    const pids = fs.readFileSync(out, "utf8").trim().split(" ").map(Number)
    expect(fs.readdirSync(folder)).toHaveLength(1)

    await commands.stopHabitCommands("another")
    expect(pids.every(alive)).toBe(true)
    await commands.stopHabitCommands("butler")
    await ended
    await allGone(pids)
    expect(fs.readdirSync(folder)).toEqual([])
  }, 30_000)

  it("the next run stops what a crash left of this habit, and nothing else", async () => {
    const [left, other, reused] = await Promise.all([command(), command(), command()])
    const crashed = await fresh()
    crashed.habitCommandStarted("butler", "daily", left.pid, () => undefined)
    crashed.habitCommandStarted("butler", "weekly", other.pid, () => undefined)
    crashed.habitCommandStarted("butler", "daily", reused.pid, () => undefined)
    // A later program that got the number of a command that had ended.
    fs.writeFileSync(recordOf(reused.pid), fs.readFileSync(recordOf(reused.pid), "utf8").replace(/"startedAt":"/, "$&another "))
    fs.writeFileSync(path.join(folder, "12.json"), "{")

    await (await fresh()).stopLeftHabitCommands("butler", "daily")
    await allGone(left.pids)
    expect([...other.pids, ...reused.pids].every(alive)).toBe(true)
    expect(fs.readdirSync(folder).sort()).toEqual(["12.json", `${other.pid}.json`].sort())
    await Promise.all([other, reused].map(({ pid }) => stopProcessTree(pid)))
    await allGone([...other.pids, ...reused.pids])
  }, 30_000)

  it("leaves alone a command that is replacing the daemon, and the next run waits for that", async () => {
    const [{ pid, pids }, ouro] = await Promise.all([command(), command()])
    const commands = await fresh()
    commands.keepHabitCommandAroundUs() // nothing is noted, so there is nothing to look for
    const dailyStop = vi.fn()
    const dailyOver = commands.habitCommandStarted("butler", "daily", pid, dailyStop)
    // This process stands in for an ouro that a habit's command runs.
    const group = listProcesses().find((row) => row.pid === process.pid)!.group
    let over!: (ended: boolean) => void
    const stop = vi.fn(() => over(true))
    over = commands.habitCommandStarted("butler", "update", group, stop)
    commands.keepHabitCommandAroundUs()
    const kept = JSON.parse(fs.readFileSync(recordOf(group), "utf8"))
    expect(kept.keptBy).toMatchObject({ pid: process.pid })
    expect(JSON.parse(fs.readFileSync(recordOf(pid), "utf8"))).not.toHaveProperty("keptBy")
    const stopping = commands.stopHabitCommands("butler")
    expect(dailyStop).toHaveBeenCalledOnce()
    expect(stop).not.toHaveBeenCalled()
    dailyOver(false)
    await stopping
    // That ouro has ended and this daemon runs on, so a later stop ends the command.
    fs.writeFileSync(recordOf(group), JSON.stringify({ ...kept, keptBy: { ...kept.keptBy, startedAt: "earlier" } }))
    await commands.stopHabitCommands("butler")
    expect(stop).toHaveBeenCalledOnce()

    commands.habitCommandStarted("butler", "ouro", ouro.pid, () => undefined)
    const { startedAt } = JSON.parse(fs.readFileSync(recordOf(ouro.pid), "utf8"))
    const record = JSON.parse(fs.readFileSync(recordOf(pid), "utf8"))
    fs.writeFileSync(recordOf(pid), JSON.stringify({ ...record, keptBy: { pid: ouro.pid, startedAt } }))
    const next = await fresh()
    await expect(next.stopLeftHabitCommands("butler", "daily", AbortSignal.abort(new Error("stopping")))).rejects.toThrow("stopping")
    const waited = next.stopLeftHabitCommands("butler", "daily")
    expect(pids.every(alive)).toBe(true)
    await stopProcessTree(ouro.pid)
    await waited
    await allGone([...pids, ...ouro.pids])
  }, 30_000)

  it("does not wait for good for an ouro that hangs", async () => {
    const [left, ouro] = await Promise.all([command(), command()])
    const commands = await fresh()
    commands.habitCommandStarted("butler", "daily", left.pid, () => undefined)
    commands.habitCommandStarted("butler", "ouro", ouro.pid, () => undefined)
    const { startedAt } = JSON.parse(fs.readFileSync(recordOf(ouro.pid), "utf8"))
    const record = JSON.parse(fs.readFileSync(recordOf(left.pid), "utf8"))
    fs.writeFileSync(recordOf(left.pid), JSON.stringify({ ...record, keptBy: { pid: ouro.pid, startedAt } }))
    const next = await fresh()
    const now = Date.now()
    vi.spyOn(Date, "now").mockReturnValueOnce(now - 3_600_000)
    await next.stopLeftHabitCommands("butler", "daily")
    await allGone(left.pids)
    expect(ouro.pids.every(alive)).toBe(true)
    await stopProcessTree(ouro.pid)
  }, 30_000)

  it("never stops a command that this daemon itself was started by", async () => {
    // An `ouro up` in the command starts the daemon, so the command is above it. Here it is above this process.
    const group = listProcesses().find((row) => row.pid === process.pid)!.group
    const commands = await fresh()
    commands.habitCommandStarted("butler", "daily", group, () => undefined)
    const kill = vi.spyOn(process, "kill").mockReturnValue(true)
    await expect(commands.stopLeftHabitCommands("butler", "daily", AbortSignal.abort(new Error("stopping")))).rejects.toThrow("stopping")
    const now = Date.now()
    vi.spyOn(Date, "now").mockReturnValueOnce(now - 3_600_000)
    await expect(commands.stopLeftHabitCommands("butler", "daily")).rejects.toThrow("started this daemon")
    expect(kill).not.toHaveBeenCalled()
    expect(fs.existsSync(recordOf(group))).toBe(true)
  })

  it("stops what is left of a command whose shell has ended, but not after another boot", async () => {
    const shell = spawn("/bin/sh", ["-c", `read go; "${process.execPath}" -e "${SLEEP}" & echo $!`], { detached: true, stdio: ["pipe", "pipe", "inherit"] })
    started.push(shell)
    const commands = await fresh()
    commands.habitCommandStarted("butler", "daily", shell.pid!, () => undefined)
    const exited = once(shell, "exit")
    shell.stdin.end("go\n")
    const [line] = await once(shell.stdout, "data")
    await exited
    const left = Number(String(line))
    const file = recordOf(shell.pid!)
    const record = fs.readFileSync(file, "utf8")

    fs.writeFileSync(file, JSON.stringify({ ...JSON.parse(record), boot: "earlier" }))
    await (await fresh()).stopLeftHabitCommands("butler", "daily")
    expect(alive(left)).toBe(true)
    fs.writeFileSync(file, record)
    await (await fresh()).stopLeftHabitCommands("butler", "daily")
    await allGone([left])
  }, 30_000)

  it("on a Mac, notes a start time that reads the same in every language and time zone", async () => {
    const platform = Object.getOwnPropertyDescriptor(process, "platform")!
    const run = vi.fn((file: string, _args: string[], options: { env?: NodeJS.ProcessEnv }) => {
      if (file.endsWith("sysctl")) return "BOOT\n"
      return options.env?.LC_ALL === "C" && options.env.TZ === "UTC" ? "Wed Dec 23 21:26:38 2026\n" : "Mi. 23 Dez. 13:26:38 2026\n"
    })
    vi.doMock("child_process", async () => ({ ...await vi.importActual<object>("child_process"), execFileSync: run }))
    try {
      const commands = await fresh()
      Object.defineProperty(process, "platform", { ...platform, value: "darwin" })
      commands.habitCommandStarted("butler", "daily", 41, () => undefined)(false)
      expect(JSON.parse(fs.readFileSync(recordOf(41), "utf8"))).toMatchObject({ boot: "BOOT", startedAt: "Wed Dec 23 21:26:38 2026" })
      run.mockReturnValueOnce("")
      commands.habitCommandStarted("butler", "daily", 42, () => undefined)(false)
      run.mockImplementationOnce(() => { throw new Error("no such process") })
      commands.habitCommandStarted("butler", "daily", 43, () => undefined)(false)
      expect(fs.readdirSync(folder)).toEqual(["41.json"])
    } finally {
      Object.defineProperty(process, "platform", platform)
      vi.doUnmock("child_process")
    }
  })

  it("a worker told to end ends its habits' commands first, and starts no more", async () => {
    const commands = await fresh()
    const kill = vi.spyOn(process, "kill").mockReturnValue(true)
    const listeners = process.listenerCount("SIGTERM")
    commands.endHabitCommandsOnTerm()
    expect(process.listenerCount("SIGTERM")).toBe(listeners)
    const over = commands.habitCommandStarted("butler", "daily", process.pid, vi.fn())
    const onTerm = process.listeners("SIGTERM").at(-1) as () => void
    onTerm()
    onTerm()
    expect(commands.habitCommandsHaveEnded()).toBe(true)
    expect(kill).not.toHaveBeenCalled()
    over(true)
    await vi.waitFor(() => expect(kill.mock.calls).toEqual([[process.pid, "SIGTERM"]]))
    expect(process.listenerCount("SIGTERM")).toBe(listeners)
  })

  it("still stops a command it could not note", async () => {
    fs.mkdirSync(path.dirname(folder), { recursive: true })
    fs.writeFileSync(folder, "")
    const commands = await fresh()
    let over!: (ended: boolean) => void
    const stop = vi.fn(() => over(true))
    over = commands.habitCommandStarted("butler", "daily", process.pid, stop)
    commands.keepHabitCommandAroundUs()
    await commands.stopHabitCommands("butler")
    expect(stop).toHaveBeenCalledOnce()
  })

  it("keeps the record of a command that would not stop, and notes none that has already gone", async () => {
    const { pid, pids } = await command()
    const commands = await fresh()
    commands.habitCommandStarted("butler", "daily", pid, () => undefined)(false)
    expect(fs.existsSync(recordOf(pid))).toBe(true)
    await stopProcessTree(pid)
    await allGone(pids)
    fs.rmSync(recordOf(pid))
    commands.habitCommandStarted("butler", "daily", pid, () => undefined)
    expect(fs.existsSync(recordOf(pid))).toBe(false)
  })
})
