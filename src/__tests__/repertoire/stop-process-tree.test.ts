import { afterEach, describe, expect, it, vi } from "vitest"
import { spawn, type ChildProcess } from "node:child_process"
import { once } from "node:events"

import { endWithUs, groupRemains, listProcesses, parseProcStat, parsePsRow, stopProcessTree } from "../../repertoire/stop-process-tree"

const started: ChildProcess[] = []
afterEach(() => {
  vi.restoreAllMocks()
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
    stopProcessTree(child.pid!)
    await vi.waitFor(() => expect(pids.map(gone)).toEqual([true, true, true]), { timeout: 5000 })
    // The group is empty once Node has collected the stopped process.
    await vi.waitFor(() => expect(groupRemains(child.pid!)).toBe(false), { timeout: 5000 })
    expect(groupRemains(other.child.pid!)).toBe(true)
  })

  it("still ends the group when processes can't be listed", async () => {
    const { child } = await command()
    const exit = once(child, "exit")
    stopProcessTree(child.pid!, () => { throw new Error("no process list") })
    expect(await exit).toEqual([null, "SIGKILL"])
  })

  it("finds what a stopped child's own group holds, looks until nothing is new, and signals each once found", () => {
    const kill = vi.spyOn(process, "kill").mockReturnValue(true)
    const rows = [
      { pid: 50, parent: 1, group: 40, ended: false }, // its parent has ended, its group is a child's
      { pid: 40, parent: 30, group: 40, ended: false },
      { pid: 30, parent: 9, group: 30, ended: false },
      { pid: 60, parent: 30, group: 30, ended: true },
      { pid: 70, parent: 9, group: 70, ended: false }, // somebody else's
    ]
    stopProcessTree(30, () => rows)
    const killed = kill.mock.calls.filter(([, signal]) => signal === "SIGKILL").map(([pid]) => pid)
    expect(killed).toEqual([-30, 30, 40, 50])
  })

  it("says why when the system refuses to stop a process that still runs, and not when it has ended", () => {
    vi.spyOn(process, "kill").mockImplementation(() => { throw denied })
    const row = { pid: 30, parent: 9, group: 30, ended: false }
    expect(() => stopProcessTree(30, () => [row])).toThrow("denied")
    const list = vi.fn().mockReturnValueOnce([row]).mockReturnValue([{ ...row, ended: true }])
    expect(() => stopProcessTree(30, list)).not.toThrow()
    expect(() => stopProcessTree(30, () => { throw new Error("no process list") })).toThrow("denied")
    expect(groupRemains(30)).toBe(true)
  })

  it("ends a running command when this process exits, and forgets it once it has ended", () => {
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
