import { spawn, type ChildProcess } from "node:child_process"
import { once } from "node:events"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import { listProcesses, stopProcessTree } from "../../repertoire/stop-process-tree"

vi.mock("../../heart/identity", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../heart/identity")>(),
  loadAgentConfig: () => ({}),
}))

const SLEEP = "setTimeout(() => {}, 60000)"
const ends: Array<() => Promise<void> | void> = []
let home: string
let folder: string

beforeEach(() => {
  home = fs.mkdtempSync(path.join(os.tmpdir(), "running-commands-"))
  folder = path.join(home, ".ouro-cli", "daemon", "replacing-ouros")
  vi.stubEnv("HOME", home)
})
afterEach(async () => {
  vi.restoreAllMocks()
  for (const end of ends.splice(0)) await end()
  vi.doUnmock("../../repertoire/stop-process-tree")
  vi.doUnmock("../../heart/habits/habit-lifecycle")
  vi.unstubAllEnvs()
  fs.rmSync(home, { recursive: true, force: true })
})

/** The modules as a new process has them. */
async function fresh() {
  vi.resetModules()
  const commands = await import("../../repertoire/running-commands")
  const { shellToolDefinitions } = await import("../../repertoire/tools-shell")
  const { setAgentName } = await import("../../heart/identity")
  setAgentName("butler")
  const shell = (args: Record<string, unknown>, signal?: AbortSignal) =>
    shellToolDefinitions[0].handler({ timeout_ms: 60_000, ...args } as never, { signin: async () => undefined, agentName: "butler", agentRoot: home, signal } as never)
  return { ...commands, shell }
}

const alive = (pid: number) => listProcesses().some((row) => row.pid === pid && !row.ended)

/** Runs `source` through the shell tool, and gives the numbers it writes once it is up. */
async function run(shell: (args: Record<string, unknown>, signal?: AbortSignal) => Promise<unknown>, name: string, more: Record<string, unknown> = {}, source = "say([process.pid])", signal?: AbortSignal) {
  fs.writeFileSync(path.join(home, `${name}.cjs`), `
    const { spawn } = require("node:child_process")
    const say = (pids) => require("node:fs").writeFileSync("${name}", pids.join(" ") + ".")
    ${source}
    ${SLEEP}
  `)
  const result = Promise.resolve(shell({ command: `"${process.execPath}" ${name}.cjs`, ...more }, signal)).catch((error: Error) => error.message)
  const pids = await vi.waitFor(() => {
    const text = fs.readFileSync(path.join(home, name), "utf8")
    expect(text).toMatch(/\.$/)
    return text.slice(0, -1).split(" ").map(Number)
  }, { timeout: 10_000 })
  ends.push(async () => { for (const pid of pids) if (alive(pid)) await stopProcessTree(pid) })
  return { result, pids }
}

const WITH_CHILD = `const child = spawn(process.execPath, ["-e", "${SLEEP}"], { stdio: "ignore" }); say([process.pid, child.pid])`

describe.skipIf(process.platform === "win32")("the commands a stopping process runs", () => {
  it("end, except the one that runs the ouro replacing it, and none starts after", async () => {
    const { shell, endCommands, startOf } = await fresh()
    const turn = new AbortController()
    const plain = await run(shell, "plain", {}, WITH_CHILD) // a turn nobody can cancel, such as a heartbeat
    const update = await run(shell, "update", {}, WITH_CHILD, turn.signal)
    const back = await run(shell, "back", { background: true }, WITH_CHILD)
    fs.mkdirSync(folder, { recursive: true })
    fs.writeFileSync(path.join(folder, String(update.pids[1])), startOf(update.pids[1])!)

    const ended = endCommands()
    expect(endCommands()).toBe(ended)
    turn.abort() // The turn ends with the process, and that must not stop it either.
    await ended
    expect(await plain.result).toContain("command-cancelled")
    expect([...plain.pids, ...back.pids].filter(alive)).toEqual([])
    expect(update.pids.every(alive)).toBe(true)
    await expect(shell({ command: "touch started" })).rejects.toThrow("did not start")
    await expect(shell({ command: "touch started", background: true })).rejects.toThrow("Ouro is stopping")
    expect(fs.existsSync(path.join(home, "started"))).toBe(false)
  }, 40_000)

  it("a background command's child that ignores signals is killed after its shell has ended", async () => {
    const { shell, endCommands } = await fresh()
    const deaf = `const child = spawn(process.execPath, ["-e", "process.on('SIGTERM', () => {}); console.log('up'); ${SLEEP}"], { stdio: ["ignore", "pipe", "ignore"] }); child.stdout.once("data", () => say([process.pid, child.pid]))`
    const { pids } = await run(shell, "back", { background: true }, deaf)
    await endCommands()
    expect(pids.filter(alive)).toEqual([])
  }, 30_000)

  it("a background command is followed after its shell has ended, until what it left running ends", async () => {
    const looks: boolean[] = []
    vi.doMock("../../repertoire/stop-process-tree", async (importOriginal) => {
      const real = await importOriginal<typeof import("../../repertoire/stop-process-tree")>()
      return { ...real, groupRemains: (group: number) => { looks.push(real.groupRemains(group)); return looks.at(-1) } }
    })
    const { shell, endCommands, endCommandsOnTerm } = await fresh()
    const listeners = process.listenerCount("SIGTERM")
    endCommandsOnTerm()
    await shell({ command: "while [ -e brief.txt ] && [ ! -e enough ]; do sleep 0.1; done > brief.txt 2>&1 &", background: true })
    // Once as the shell ends and once after: a command that ended by itself could be gone before the second look.
    await vi.waitFor(() => expect(looks).toEqual([true, true]))
    expect(process.listenerCount("SIGTERM")).toBe(listeners + 1)
    fs.writeFileSync(path.join(home, "enough"), "")
    await vi.waitFor(() => expect(process.listenerCount("SIGTERM")).toBe(listeners), { timeout: 10_000 })

    const { pids } = await run(shell, "server", { background: true, command: `"${process.execPath}" server.cjs > log.txt 2>&1 &` })
    const { listShellSessions } = await import("../../repertoire/shell-sessions")
    await vi.waitFor(() => expect(listShellSessions({ agentName: "butler", agentRoot: home }).map(({ status }) => status)).toEqual(["exited", "exited"]), { timeout: 10_000 })
    expect(pids.every(alive)).toBe(true)
    await endCommands()
    expect(pids.filter(alive)).toEqual([])
  }, 40_000)

  it("a background command that can't be stopped doesn't keep the process from ending", async () => {
    const stopProcessTree = vi.fn().mockRejectedValue(new Error("not permitted"))
    vi.doMock("../../repertoire/stop-process-tree", async (importOriginal) => ({ ...await importOriginal<object>(), stopProcessTree }))
    const { shell, endCommands } = await fresh()
    const { pids } = await run(shell, "back", { background: true })
    await endCommands()
    expect(stopProcessTree).toHaveBeenCalledOnce()
    expect(pids.every(alive)).toBe(true)
  }, 30_000)

  it("a background command stays in the group launchd clears when the daemon runs as its job", async () => {
    vi.stubEnv("XPC_SERVICE_NAME", "bot.ouro.daemon")
    const { shell, endCommands } = await fresh()
    const { pids } = await run(shell, "server", { background: true })
    const groupOf = (pid: number) => listProcesses().find((row) => row.pid === pid)?.group
    expect(groupOf(pids[0])).toBe(groupOf(process.pid))
    await endCommands()
    expect(pids.filter(alive)).toEqual([])
  }, 30_000)

  it("a habit's command that is left alone isn't stopped with the habits either", async () => {
    const { shell, endCommands, startOf } = await fresh()
    const { habitCommandStarted, stopHabitCommands } = await import("../../repertoire/habit-commands")
    const { pids } = await run(shell, "update", {}, WITH_CHILD)
    const stop = vi.fn()
    habitCommandStarted("butler", "daily", pids[0], stop)
    fs.mkdirSync(folder, { recursive: true })
    fs.writeFileSync(path.join(folder, String(pids[1])), startOf(pids[1])!)
    await endCommands()
    await stopHabitCommands("butler")
    expect(stop).not.toHaveBeenCalled()
  }, 30_000)

  it("are not spared by an ouro that has gone, whose file is cleared", async () => {
    const { shell, endCommands } = await fresh()
    const { pids } = await run(shell, "plain")
    const gone = spawn("true")
    await once(gone, "exit")
    fs.mkdirSync(folder, { recursive: true })
    fs.writeFileSync(path.join(folder, String(gone.pid)), "earlier")
    fs.writeFileSync(path.join(folder, String(pids[0])), "another program that had this number")
    fs.writeFileSync(path.join(folder, "12.new"), "")
    await endCommands()
    expect(pids.filter(alive)).toEqual([])
    expect(fs.readdirSync(folder)).toEqual(["12.new"])
  }, 30_000)

  it("are all left when the one to spare can't be told", async () => {
    vi.doMock("../../repertoire/stop-process-tree", async (importOriginal) => ({
      ...await importOriginal<object>(), listProcesses: () => { throw new Error("no ps") },
    }))
    const commands = await fresh()
    const stop = vi.fn()
    commands.commandStarted(41, stop)
    commands.markReplacingOuro()
    await commands.endCommands()
    expect(stop).not.toHaveBeenCalled()
    expect(commands.commandIsKept(41)).toBe(true)
  })

  it("are killed as the process exits when they are too slow to end", async () => {
    const { commandStarted, endCommands } = await fresh()
    const listeners = process.listenerCount("exit")
    const overs = [41, 42].map((pid) => commandStarted(pid, vi.fn()))
    const ended = endCommands()
    const kill = vi.spyOn(process, "kill").mockReturnValue(true)
    overs[0]()
    process.listeners("exit").at(-1)!(0)
    expect(kill.mock.calls).toEqual([[-42, "SIGKILL"], [42, "SIGKILL"]])
    overs[1]()
    await ended
    expect(process.listenerCount("exit")).toBe(listeners)
  })

  it("end before a process that only listens while one runs", async () => {
    const { commandStarted, commandsHaveEnded, endCommandsOnTerm } = await fresh()
    const kill = vi.spyOn(process, "kill").mockReturnValue(true)
    const listeners = process.listenerCount("SIGTERM")
    endCommandsOnTerm()
    expect(process.listenerCount("SIGTERM")).toBe(listeners)
    const over = commandStarted(41, vi.fn())
    const closed = process.listeners("SIGHUP").at(-1) as (signal: string) => void
    closed("SIGHUP")
    closed("SIGHUP")
    expect(commandsHaveEnded()).toBe(true)
    expect(kill).not.toHaveBeenCalled()
    over()
    await vi.waitFor(() => expect(kill.mock.calls).toEqual([[process.pid, "SIGHUP"]]))
    expect(process.listenerCount("SIGTERM")).toBe(listeners)
  })
})

describe("an ouro that replaces the daemon", () => {
  it("says so once, until it exits", async () => {
    const { markReplacingOuro } = await fresh()
    const before = process.listeners("exit")
    markReplacingOuro()
    markReplacingOuro()
    expect(fs.readdirSync(folder)).toEqual([String(process.pid)])
    const added = process.listeners("exit").filter((each) => !before.includes(each))
    expect(added).toHaveLength(1)
    added[0](0)
    expect(fs.readdirSync(folder)).toEqual([])
    process.removeListener("exit", added[0])
  })

  it("still says so when it can't read when it started", async () => {
    vi.doMock("../../heart/habits/habit-lifecycle", async (importOriginal) => ({ ...await importOriginal<object>(), probeHabitProcessStartedAt: () => null }))
    const { markReplacingOuro } = await fresh()
    const platform = process.platform
    const before = process.listeners("exit")
    Object.defineProperty(process, "platform", { value: "linux" })
    try {
      markReplacingOuro()
    } finally {
      Object.defineProperty(process, "platform", { value: platform })
    }
    expect(fs.readFileSync(path.join(folder, String(process.pid)), "utf8")).toBe("")
    for (const each of process.listeners("exit")) if (!before.includes(each)) process.removeListener("exit", each)
  })

  it("carries on when it can't say so", async () => {
    fs.mkdirSync(path.dirname(folder), { recursive: true })
    fs.writeFileSync(folder, "")
    const { markReplacingOuro } = await fresh()
    expect(markReplacingOuro).not.toThrow()
  })
})
