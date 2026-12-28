import { afterEach, describe, expect, it, vi } from "vitest"
import { spawn, type ChildProcess } from "node:child_process"
import { once } from "node:events"

import { commandsAreLeftRunning, endWithUs, groupRemains, leaveCommandsRunning, listProcesses, parseProcStat, parsePsRow, processTree, stopProcessTree } from "../../repertoire/stop-process-tree"

const started: ChildProcess[] = []
afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllEnvs()
  for (const child of started.splice(0)) child.kill("SIGKILL")
})

/** A process in a group of its own, that starts `children` more, each in a session of its own. */
async function command(children = 0): Promise<{ child: ChildProcess; pids: number[] }> {
  const child = spawn(process.execPath, ["-e", `
    const { spawn } = require("node:child_process")
    const pids = Array.from({ length: ${children} }, () => spawn(process.execPath, ["-e", "setTimeout(() => {}, 60000)"], { detached: true, stdio: "ignore" }).pid)
    console.log([process.pid, ...pids].join(" "))
    setTimeout(() => {}, 60000)
  `], { detached: true, stdio: ["ignore", "pipe", "inherit"] })
  started.push(child)
  const [line] = await once(child.stdout!, "data")
  return { child, pids: String(line).trim().split(" ").map(Number) }
}
const denied = Object.assign(new Error("denied"), { code: "EPERM" })
const gone = (pid: number) => !listProcesses().some((row) => row.pid === pid && !row.ended)

describe.skipIf(process.platform === "win32")("stopping a command and what it started", () => {
  it("ends children in sessions of their own and leaves an unrelated process alone", async () => {
    const [{ child, pids }, other] = await Promise.all([command(2), command()])
    await stopProcessTree(child.pid!)
    await vi.waitFor(() => expect(pids.map(gone)).toEqual([true, true, true]), { timeout: 5000 })
    // The group is empty once Node has collected the stopped process.
    await vi.waitFor(() => expect(groupRemains(child.pid!)).toBe(false), { timeout: 5000 })
    expect(groupRemains(other.child.pid!)).toBe(true)
  })

  it("still ends the group when processes can't be listed", async () => {
    const { child } = await command()
    const exit = once(child, "exit")
    await stopProcessTree(child.pid!, () => { throw new Error("no process list") })
    expect(await exit).toEqual([null, "SIGTERM"])
  })

  it.each([
    ["lets a command tidy up", "process.exit(7)", [7, null]],
    ["kills one that won't end", "", [null, "SIGKILL"]],
  ])("%s", async (_, onAsked, ended) => {
    const child = spawn(process.execPath, ["-e", `process.on("SIGTERM", () => { ${onAsked} }); console.log("ready"); setTimeout(() => {}, 60000)`], { detached: true, stdio: ["ignore", "pipe", "inherit"] })
    started.push(child)
    await once(child.stdout!, "data")
    const exit = once(child, "exit")
    await stopProcessTree(child.pid!)
    expect(await exit).toEqual(ended)
  })

  it("finds what a stopped child's own group holds, looks until nothing is new, and kills each once found", async () => {
    const kill = vi.spyOn(process, "kill").mockReturnValue(true)
    const rows = [
      { pid: 50, parent: 1, group: 40, ended: false }, // its parent has ended, its group is a child's
      { pid: 40, parent: 30, group: 40, ended: false },
      { pid: 30, parent: 9, group: 30, ended: false },
      { pid: 60, parent: 30, group: 30, ended: true },
      { pid: 70, parent: 9, group: 70, ended: false }, // somebody else's
    ]
    await stopProcessTree(30, () => rows)
    const killed = kill.mock.calls.filter(([, signal]) => signal === "SIGKILL").map(([pid]) => pid)
    expect(killed).toEqual([-30, 30, 40, 50])
  })

  it("says why when the system refuses to stop a process that still runs, and not when it has ended", async () => {
    const kill = vi.spyOn(process, "kill").mockImplementation(() => { throw denied })
    const row = { pid: 30, parent: 9, group: 30, ended: false }
    await expect(stopProcessTree(30, () => [row])).rejects.toThrow("denied")
    kill.mockClear()
    const list = () => [{ ...row, ended: kill.mock.calls.some(([, signal]) => signal === "SIGKILL") }]
    await expect(stopProcessTree(30, list)).resolves.toBeUndefined()
    await expect(stopProcessTree(30, () => { throw new Error("no process list") })).rejects.toThrow("denied")
    expect(groupRemains(30)).toBe(true)
  })

  it("doesn't signal a number again once it has gone", async () => {
    let asked = false
    const kill = vi.spyOn(process, "kill").mockImplementation((pid, signal) => {
      if (signal === "SIGCONT") asked = true
      if (asked && Math.abs(pid) === 30) throw Object.assign(new Error("gone"), { code: "ESRCH" })
      return true
    })
    const rows = [{ pid: 30, parent: 9, group: 30, ended: false }, { pid: 40, parent: 30, group: 40, ended: false }]
    await stopProcessTree(30, () => asked ? rows.slice(1) : rows)
    expect(kill.mock.calls.filter(([, signal]) => signal === "SIGKILL")).toEqual([[40, "SIGKILL"]])
    expect(kill.mock.calls.filter(([pid, signal]) => pid === 30 && signal === 0)).toHaveLength(1)
  })

  it("leaves a running command alone when this process exits, unless launchd would have ended it", () => {
    const before = process.listenerCount("exit")
    vi.stubEnv("XPC_SERVICE_NAME", "0")
    endWithUs(30)()
    expect(process.listenerCount("exit")).toBe(before)
  })

  it("knows when this process is shutting down", () => {
    expect(commandsAreLeftRunning()).toBe(false)
    leaveCommandsRunning()
    expect(commandsAreLeftRunning()).toBe(true)
  })

  it("under launchd, ends a running command when this process exits, and forgets it once it has ended", () => {
    vi.stubEnv("XPC_SERVICE_NAME", "bot.ouro.daemon")
    const kill = vi.spyOn(process, "kill").mockReturnValue(true)
    const before = process.listenerCount("exit")
    const [first, second] = [endWithUs(30), endWithUs(40)]
    expect(process.listenerCount("exit")).toBe(before + 1)
    first()
    process.listeners("exit").at(-1)!(0)
    expect(kill).toHaveBeenCalledExactlyOnceWith(-40, "SIGKILL")
    second()
    expect(process.listenerCount("exit")).toBe(before)
  })
})

describe("reading the process list", () => {
  it("finds all a command holds, even through the group of something below it whose parent has ended", () => {
    const row = (pid: number, parent: number, group: number, ended = false) => ({ pid, parent, group, ended })
    // 10 runs `timeout` (11), which leads a group. In it an `ouro up` (12) lost its parent and started a daemon (13).
    const rows = [row(13, 12, 13), row(12, 1, 11), row(11, 10, 11), row(10, 5, 10), row(5, 1, 5), row(14, 10, 10, true), row(20, 1, 20)]
    expect([...processTree(10, rows)].sort()).toEqual([10, 11, 12, 13])
  })

  it("reads a Linux row whose name holds spaces and brackets", () => {
    expect(parseProcStat("812 (tricky) name) S 40 41 42 0")).toEqual({ pid: 812, parent: 40, group: 41, ended: false })
    expect(parseProcStat("813 (sh) Z 40 41 42 0").ended).toBe(true)
    expect(parseProcStat("814 (sh) X 40 41 42 0").ended).toBe(true)
  })

  it("reads a ps row", () => {
    expect(parsePsRow("  812    40    41 Ss+ ")).toEqual({ pid: 812, parent: 40, group: 41, ended: false })
    expect(parsePsRow("812 40 41 Z+").ended).toBe(true)
  })

  it.skipIf(process.platform === "win32")("lists this process on this machine", () => {
    expect(listProcesses()).toContainEqual(expect.objectContaining({ pid: process.pid, parent: process.ppid, ended: false }))
  })

  it.each([
    ["linux", "/proc"],
    ["darwin", "ps"],
  ])("reads %s from %s", async (platform) => {
    const real = Object.getOwnPropertyDescriptor(process, "platform")!
    vi.resetModules()
    vi.doMock("fs", () => ({
      readdirSync: () => ["self", "812", "813"],
      readFileSync: (file: string) => {
        if (file === "/proc/813/stat") throw new Error("it ended")
        return "812 (sh) S 40 41 42 0"
      },
    }))
    vi.doMock("child_process", () => ({ execFileSync: () => "  812 40 41 S\n" }))
    Object.defineProperty(process, "platform", { value: platform })
    try {
      const { listProcesses: list } = await import("../../repertoire/stop-process-tree")
      expect(list()).toEqual([{ pid: 812, parent: 40, group: 41, ended: false }])
    } finally {
      Object.defineProperty(process, "platform", real)
      vi.doUnmock("fs")
      vi.doUnmock("child_process")
    }
  })
})
