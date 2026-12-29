import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import { CriticalHealthNotices, type CriticalHealthWakeCommand } from "../../../heart/daemon/critical-health-notices"
import type { DaemonHealthResult, DaemonResponse } from "../../../heart/daemon/daemon"
import { claimPending } from "../../../mind/pending"

const MIN = 60_000
const T0 = Date.parse("2026-12-10T08:00:00.000Z")
const SENTINEL = "context-loss-sentinel:slugger"

const critical = (message = "Sentinel refresh failed: lock is empty", name = SENTINEL): DaemonHealthResult => ({ name, status: "critical", message })
const ok = (name = SENTINEL): DaemonHealthResult => ({ name, status: "ok", message: "Sentinel ready" })
const woken = async (): Promise<DaemonResponse> => ({ ok: true, data: { decision: { executable: true } } })

describe("critical health notices", () => {
  let root: string
  let now: number
  let agents: string[]
  let machineAgent: string | undefined
  let wake: ReturnType<typeof vi.fn<(command: CriticalHealthWakeCommand) => Promise<DaemonResponse>>>
  let notices: CriticalHealthNotices

  const agentRoot = (agent: string): string => path.join(root, `${agent}.ouro`)
  const pendingDir = (agent = "slugger"): string => path.join(agentRoot(agent), "state", "pending", "self", "inner", "dialog")
  const stateFile = (): string => path.join(agentRoot("slugger"), "state", "critical-health.json")
  const start = (): CriticalHealthNotices => new CriticalHealthNotices({ agents: () => agents, machineAgent: () => machineAgent, agentRoot, wake, now: () => now })
  const notes = (agent = "slugger"): string[] => fs.existsSync(pendingDir(agent))
    ? fs.readdirSync(pendingDir(agent)).sort().map((file) => JSON.parse(fs.readFileSync(path.join(pendingDir(agent), file), "utf-8")).content as string)
    : []
  const read = (): void => fs.rmSync(pendingDir(), { recursive: true, force: true })
  const checks = async (count: number, ...results: DaemonHealthResult[]): Promise<void> => {
    for (let i = 0; i < count; i += 1) {
      await notices.check(results)
      now += MIN
    }
  }

  beforeEach(() => {
    root = fs.mkdtempSync(path.join(os.tmpdir(), "critical-health-"))
    now = T0
    agents = ["slugger", "ouroboros"]
    machineAgent = "ouroboros"
    wake = vi.fn(woken)
    notices = start()
  })
  afterEach(() => fs.rmSync(root, { recursive: true, force: true }))

  it("tells the agent once when a result stays critical and once when it clears", async () => {
    await checks(15, critical())
    expect(notes()).toEqual([])
    await checks(1, critical(`failed again\n${"x".repeat(400)}`))
    expect(notes()).toHaveLength(1)
    expect(notes()[0]).toContain(`"${SENTINEL}" has been critical for 15 min, since 2026-12-10T08:00:00.000Z`)
    expect(notes()[0].split("\n")[1]).toMatch(/^It says: failed again x+…$/)
    expect(wake).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ kind: "private.wake", agent: "slugger", triggerSource: "daemon-health", budgetClass: "scheduled" }))
    read()

    await checks(120, critical())
    expect(notes()).toEqual([])
    await checks(2, ok())
    expect(notes()).toEqual([])
    await checks(30, ok())
    expect(notes()).toEqual([`The daemon's health check "${SENTINEL}" is no longer critical. It was critical from 2026-12-10T08:00:00.000Z to 2026-12-10T10:16:00.000Z, 2 h 16 min.\nIt says: Sentinel ready`])
    expect(wake).toHaveBeenCalledTimes(2)
    expect(notes("ouroboros")).toEqual([])
  })

  it("keeps the start time and what was told across a restart", async () => {
    await checks(8, critical())
    notices = start()
    await checks(8, critical())
    expect(notes()).toHaveLength(1)
    expect(notes()[0]).toContain("since 2026-12-10T08:00:00.000Z")
    read()
    now += 3 * 60 * MIN
    notices = start()
    await checks(5, critical())
    expect(notes()).toEqual([])
    notices = start()
    await checks(3, ok())
    expect(notes()).toEqual([expect.stringContaining("critical from 2026-12-10T08:00:00.000Z")])
  })

  it("keeps the time a result cleared when it restarts before saying so", async () => {
    await checks(16, critical())
    read()
    await checks(1, ok())
    notices = start()
    now += 30 * MIN
    await checks(1, ok())
    expect(notes()).toEqual([expect.stringContaining("to 2026-12-10T08:16:00.000Z, 16 min")])
  })

  it("treats flapping as one incident and says nothing of a short one", async () => {
    await checks(5, critical())
    await checks(5, ok())
    expect(notes()).toEqual([])
    for (let i = 0; i < 20; i += 1) {
      await checks(1, critical())
      await checks(1, ok())
    }
    expect(notes()).toHaveLength(1)
  })

  it("doesn't count time nobody watched before the agent was told", async () => {
    await checks(2, critical())
    now += 60 * MIN
    await checks(1, critical())
    expect(notes()).toEqual([])
    await checks(15, critical())
    expect(notes()).toEqual([expect.stringContaining("since 2026-12-10T09:02:00.000Z")])
  })

  it("says when a cleared result is still a warning, and when it is no longer checked", async () => {
    const probe = "sense-probe:mcp-canary:slugger"
    await checks(16, critical(), critical("no answer", probe))
    read()
    await checks(3, { name: SENTINEL, status: "warn", message: "Sentinel watch: stale" })
    expect(notes()).toHaveLength(2)
    expect(notes().join("\n")).toContain(`"${SENTINEL}" is no longer critical, but still a warning.`)
    expect(notes().join("\n")).toContain(`no longer runs the health check "${probe}"`)
  })

  it("gives a machine-wide result to the machine's agent, and to nobody when there is none", async () => {
    await checks(16, critical("disk usage critical", "disk-space"))
    expect(notes("ouroboros")).toEqual([expect.stringContaining('"disk-space"')])
    expect(notes()).toEqual([])
    machineAgent = undefined
    await checks(16, critical("no agents", "agent-processes"))
    expect(notes("ouroboros").join("\n")).not.toContain("agent-processes")
  })

  it("wakes the agent again hourly while its note is unread, whatever the last wake said", async () => {
    wake.mockRejectedValueOnce(new Error("socket closed"))
      .mockResolvedValueOnce({ ok: false, error: "no such agent" })
      .mockResolvedValueOnce({ ok: true, message: "denied" })
      .mockResolvedValueOnce({ ok: true })
    await checks(16 + 4 * 60, critical())
    expect(wake).toHaveBeenCalledTimes(5)
    expect(new Set(wake.mock.calls.map(([command]) => command.idempotencyKey)).size).toBe(5)
    read()
    await checks(120, critical())
    expect(wake).toHaveBeenCalledTimes(5)
  })

  it("keeps waking the agent when a turn that held the note failed", async () => {
    await checks(16, critical())
    const claimed = claimPending(pendingDir())
    await checks(5, critical())
    claimed.release()
    expect(wake).toHaveBeenCalledTimes(1)
    await checks(60, critical())
    expect(wake).toHaveBeenCalledTimes(2)
  })

  it("doesn't open an incident for a result that only repeats others", async () => {
    await checks(30, critical("disk usage critical", "disk-space"), { ...critical("Sentinel blocked"), repeatsOthers: true })
    expect(notes()).toEqual([])
    expect(notes("ouroboros")).toHaveLength(1)
  })

  it("counts an incident as over once its result only repeats others", async () => {
    const disk = critical("disk usage critical", "disk-space")
    const repeats = { ...critical("Sentinel blocked: disk"), repeatsOthers: true as const }
    await checks(1, disk, critical())
    await checks(30, disk, repeats)
    expect(notes()).toEqual([])
    await checks(16, disk, critical())
    await checks(3, disk, repeats)
    expect(notes()).toEqual([expect.stringContaining("has been critical"), expect.stringContaining("no longer has a problem of its own")])
  })

  it("hands a machine-wide incident to the new machine's agent with its start time", async () => {
    const disk = critical("disk usage critical", "disk-space")
    await checks(120, disk)
    machineAgent = "slugger"
    notices = start()
    await checks(1, disk)
    expect(notes()).toEqual([expect.stringContaining("since 2026-12-10T08:00:00.000Z")])
    await checks(10, disk)
    expect(notes("ouroboros")).toHaveLength(1)
    await checks(3, ok("disk-space"))
    expect(notes("ouroboros")).toEqual([expect.anything(), expect.stringContaining('"disk-space" is no longer critical')])
    expect(notes()).toHaveLength(2)
  })

  it("hands over the start time that was told even when nothing was checked for an hour", async () => {
    const disk = critical("disk usage critical", "disk-space")
    await checks(20, disk)
    now += 60 * MIN
    await checks(5, disk)
    machineAgent = "slugger"
    await checks(1, disk)
    expect(notes()).toEqual([expect.stringContaining("since 2026-12-10T08:00:00.000Z")])
  })

  it.each(["slugger", "ouroboros"])("ignores an old incident brought back by a returning agent, telling %s about the new one", async (told) => {
    const disk = critical("disk usage critical", "disk-space")
    await checks(20, disk)
    agents = ["slugger"]
    await checks(5, ok("disk-space"))
    await checks(5, disk)
    agents = ["slugger", "ouroboros"]
    machineAgent = told
    notices = start()
    await checks(5, disk)
    expect(notes("slugger")).toEqual([])
    await checks(10, disk)
    expect(notes(told).at(-1)).toContain("since 2026-12-10T08:25:00.000Z")
  })

  it("says nothing more to an agent that stopped running here, and forgets its incidents", async () => {
    const disk = critical("disk usage critical", "disk-space")
    await checks(120, disk)
    agents = ["slugger"]
    machineAgent = "slugger"
    notices = start()
    await checks(1, disk)
    expect(notes()).toEqual([expect.stringContaining("since 2026-12-10T08:00:00.000Z")])
    await checks(4, ok("disk-space"))
    await checks(5, disk)
    expect(notes()).toHaveLength(2)
    expect(notes("ouroboros")).toHaveLength(1)
  })

  it("gives an agent that joins during an incident its start time", async () => {
    const disk = critical("disk usage critical", "disk-space")
    agents = ["ouroboros"]
    await checks(120, disk)
    agents = ["slugger"]
    machineAgent = "slugger"
    await checks(1, disk)
    expect(notes()).toEqual([expect.stringContaining("since 2026-12-10T08:00:00.000Z")])
  })

  it("tries again when the note can't be queued, and other agents still hear", async () => {
    fs.mkdirSync(path.join(agentRoot("slugger"), "state"), { recursive: true })
    fs.writeFileSync(path.join(agentRoot("slugger"), "state", "pending"), "in the way")
    await checks(17, critical(), critical("offline", "context-loss-sentinel:ouroboros"))
    expect(notes("ouroboros")).toHaveLength(1)
    fs.rmSync(path.join(agentRoot("slugger"), "state", "pending"))
    await checks(1, critical())
    expect(notes()).toEqual([expect.stringContaining("since 2026-12-10T08:00:00.000Z")])
  })

  it("still tells the agent once when its state can't be saved", async () => {
    fs.mkdirSync(stateFile(), { recursive: true })
    await checks(40, critical())
    expect(notes()).toHaveLength(1)
  })

  it.each([
    ["not an object", "[]"],
    ["another version", JSON.stringify({ schemaVersion: 2 })],
    ["bad fields", JSON.stringify({ schemaVersion: 1, incidents: { [SENTINEL]: { since: "yesterday" } }, unread: [3], wakes: "x", lastWakeAt: 4, wokenFor: 5 })],
    ["missing fields", JSON.stringify({ schemaVersion: 1 })],
  ])("starts afresh from saved state that is %s", async (_label, text) => {
    fs.mkdirSync(path.dirname(stateFile()), { recursive: true })
    fs.writeFileSync(stateFile(), text)
    await checks(16, critical())
    expect(notes()).toHaveLength(1)
  })
})
