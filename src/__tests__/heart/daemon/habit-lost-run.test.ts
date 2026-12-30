import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { OuroDaemon } from "../../../heart/daemon/daemon"
import { cadenceDueSinceMs, evaluateCadenceDue } from "../../../heart/daemon/cadence"
import { buildHabitPrivateWakeCommand } from "../../../heart/daemon/habit-private-wake"
import { PrivateRuntimeDispatchTimeoutError } from "../../../heart/daemon/process-manager"
import { parseHabitFile } from "../../../heart/habits/habit-parser"
import { applyHabitRuntimeState, readHabitLastRun, writeHabitLastRun } from "../../../heart/habits/habit-runtime-state"
import type { HabitRunTrigger } from "../../../arc/flight-recorder"

const CADENCE = "0 9 * * *"
const at = (hour: number, minute: number, day = 9): number => new Date(2026, 6, day, hour, minute).getTime()

describe("a habit run cut off by a stop or a crash", () => {
  let bundlesRoot: string
  let agentRoot: string

  beforeEach(() => {
    bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "habit-lost-run-"))
    agentRoot = path.join(bundlesRoot, "slugger.ouro")
    habit(CADENCE)
    writeHabitLastRun(agentRoot, "brief", new Date(at(9, 2, 8)).toISOString())
  })

  afterEach(() => {
    vi.useRealTimers()
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  function habit(cadence: string, created: string | null = "2026-06-01"): void {
    fs.mkdirSync(path.join(agentRoot, "habits"), { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "habits", "brief.md"), `---\ntitle: brief\ncadence: ${cadence}\nstatus: active\n${created === null ? "" : `created: ${created}\n`}---\n\nSend the brief.`)
  }

  /** A habit with no run yet, whose file was written at `writtenMs`. */
  function neverRun(cadence: string, created: string | null, writtenMs: number): void {
    fs.rmSync(path.join(agentRoot, "state"), { recursive: true })
    habit(cadence, created)
    fs.utimesSync(path.join(agentRoot, "habits", "brief.md"), new Date(writtenMs), new Date(writtenMs))
  }

  /** A daemon that has just started, whose worker answers each run with `run`. */
  function daemon(run: () => Promise<void>) {
    const dispatchToAgent = vi.fn(run)
    const created = new OuroDaemon({
      socketPath: path.join(bundlesRoot, "daemon.sock"),
      bundlesRoot,
      processManager: {
        listAgentSnapshots: () => [{ name: "slugger", channel: "private-runtime", status: "running", startedAt: "" }],
        startAgent: async () => undefined,
        dispatchToAgent,
      },
      scheduler: { listJobs: () => [], triggerJob: async () => ({ ok: true, message: "" }) },
      healthMonitor: { runChecks: async () => [] },
      router: { send: async () => ({ id: "m", queuedAt: "" }), pollInbox: () => [] },
      externalEventRoot: null,
      privateRuntimePolicyDeps: {
        resolveProviderLane: () => ({ lane: "inner", provider: "minimax", model: "m", source: "agent.json", credentialRevision: "r" }),
      },
    } as never)
    return {
      dispatchToAgent,
      send: (command: Parameters<OuroDaemon["handleCommand"]>[0]) => created.handleCommand(command),
      /** What the scheduler's overdue check, or launchd, sends at `ms`. */
      async wake(ms: number, trigger: HabitRunTrigger = "overdue"): Promise<unknown> {
        vi.useFakeTimers({ toFake: ["Date"], now: ms })
        const file = path.join(agentRoot, "habits", "brief.md")
        const { cadence, lastRun, created: made } = applyHabitRuntimeState(agentRoot, parseHabitFile(fs.readFileSync(file, "utf-8"), file))
        if (trigger !== "overdue") return created.handleCommand({ kind: "habit.poke", agent: "slugger", habitName: "brief", trigger })
        const due = evaluateCadenceDue(cadence, lastRun, ms, made)
        if (!due?.due) return "not due"
        return created.handleCommand(buildHabitPrivateWakeCommand({
          agent: "slugger", habitName: "brief", trigger, sourceRef: { kind: "daemon-entry", id: "habit-scheduler" }, occurrenceId: due.occurrenceId!,
        }))
      },
    }
  }

  const cutOff = async (): Promise<void> => { throw new Error("Managed agent 'slugger' disconnected") }
  const neverAnswers = (): Promise<void> => new Promise(() => undefined)
  const endsWell = async (): Promise<void> => writeHabitLastRun(agentRoot, "brief", new Date().toISOString())

  it("runs again the same day after a restart, once, and not after it ended well", async () => {
    void daemon(neverAnswers).wake(at(9, 1))
    await vi.waitFor(() => expect(fs.readFileSync(path.join(agentRoot, "state", "private-runtime", "decisions.jsonl"), "utf-8")).toContain("fixed-daily"))

    const restarted = daemon(endsWell)
    await expect(restarted.wake(at(9, 10))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
    expect(restarted.dispatchToAgent).toHaveBeenCalledWith("slugger", expect.objectContaining({ type: "habit", habitName: "brief", trigger: "overdue" }))
    await expect(restarted.wake(at(9, 15))).resolves.toBe("not due")
    await expect(restarted.wake(at(9, 1, 10))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
    expect(restarted.dispatchToAgent).toHaveBeenCalledTimes(2)
  })

  it("isn't tried a third time that day when the second run is cut off too, and is due as usual the next day", async () => {
    await expect(daemon(cutOff).wake(at(9, 1))).rejects.toThrow("disconnected")
    await expect(daemon(cutOff).wake(at(9, 10))).rejects.toThrow("disconnected")
    const third = daemon(endsWell)
    await expect(third.wake(at(9, 20))).resolves.toMatchObject({ message: expect.stringContaining("duplicate") })
    expect(third.dispatchToAgent).not.toHaveBeenCalled()
    await expect(third.wake(at(9, 1, 10))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
  })

  it("counts launchd's run as the first, so the overdue check's run is the only other one", async () => {
    await expect(daemon(cutOff).wake(at(9, 0), "launchd")).rejects.toThrow("disconnected")
    await expect(daemon(cutOff).wake(at(9, 5))).rejects.toThrow("disconnected")
    const third = daemon(endsWell)
    await expect(third.wake(at(9, 10))).resolves.toMatchObject({ message: expect.stringContaining("duplicate") })
    expect(third.dispatchToAgent).not.toHaveBeenCalled()
  })

  it("runs again when only its worker died, and leaves a run alone while it is going or once it ended", async () => {
    const crashed = daemon(cutOff)
    await expect(crashed.wake(at(9, 1))).rejects.toThrow("disconnected")
    crashed.dispatchToAgent.mockImplementation(neverAnswers)
    void crashed.wake(at(9, 6))
    await vi.waitFor(() => expect(crashed.dispatchToAgent).toHaveBeenCalledTimes(2))
    await expect(crashed.wake(at(9, 11))).resolves.toMatchObject({ message: expect.stringContaining("still going") })

    fs.rmSync(path.join(agentRoot, "state", "private-runtime"), { recursive: true })
    const going = daemon(neverAnswers)
    void going.wake(at(9, 1))
    await vi.waitFor(() => expect(going.dispatchToAgent).toHaveBeenCalledTimes(1))
    await expect(going.wake(at(9, 6))).resolves.toMatchObject({ message: expect.stringContaining("still going") })
    expect(going.dispatchToAgent).toHaveBeenCalledTimes(1)
  })

  it.each([
    ["was cancelled, failed or lost its worker", false, "woke private runtime for slugger"],
    ["ended well but wasn't recorded as done", true, "duplicate"],
  ] as const)("leaves a run that was slow to answer alone until it is over: it %s", async (_name, endedWell, then) => {
    let over!: (endedWell: boolean) => void
    const slow = daemon(async () => { throw new PrivateRuntimeDispatchTimeoutError("timed out", new Promise((resolve) => { over = resolve })) })
    await expect(slow.wake(at(9, 1))).rejects.toThrow("timed out")
    await expect(slow.wake(at(9, 10))).resolves.toMatchObject({ message: expect.stringContaining("still going") })
    over(endedWell)
    await Promise.resolve()
    slow.dispatchToAgent.mockImplementation(endsWell)
    await expect(slow.wake(at(9, 15))).resolves.toMatchObject({ message: expect.stringContaining(then) })
    await expect(slow.wake(at(9, 1, 10))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
  })

  it.each(["launchd", "manual"] as const)("never follows a %s run that is still going with a second one", async (trigger) => {
    if (trigger === "manual") await expect(daemon(cutOff).wake(at(9, 1))).rejects.toThrow("disconnected")
    let finish!: () => void
    const running = daemon(() => new Promise((resolve) => { finish = resolve }))
    const first = running.wake(at(9, 5), trigger)
    await vi.waitFor(() => expect(running.dispatchToAgent).toHaveBeenCalledTimes(1))
    await expect(running.wake(at(9, 10))).resolves.toMatchObject({ message: expect.stringContaining("still going") })
    vi.setSystemTime(at(9, 12))
    await endsWell()
    finish()
    await first
    await expect(running.wake(at(9, 15))).resolves.toBe("not due")
    expect(running.dispatchToAgent).toHaveBeenCalledTimes(1)
  })

  it("isn't repeated when it ended but couldn't be recorded as done", async () => {
    const unrecorded = daemon(async () => undefined)
    await unrecorded.wake(at(9, 1))
    await expect(unrecorded.wake(at(9, 6))).resolves.toMatchObject({ message: expect.stringContaining("duplicate") })
    expect(unrecorded.dispatchToAgent).toHaveBeenCalledTimes(1)
  })

  it("doesn't run again when the habit was done by hand since the check that sent the wake", async () => {
    await expect(daemon(cutOff).wake(at(9, 1))).rejects.toThrow("disconnected")
    const restarted = daemon(endsWell)
    const late = buildHabitPrivateWakeCommand({
      agent: "slugger", habitName: "brief", trigger: "overdue", sourceRef: { kind: "daemon-entry", id: "habit-scheduler" },
      occurrenceId: evaluateCadenceDue(CADENCE, readHabitLastRun(agentRoot, "brief"), at(9, 1))!.occurrenceId!,
    })
    await restarted.wake(at(9, 9), "manual")
    expect(restarted.dispatchToAgent).toHaveBeenCalledTimes(1)
    await expect(restarted.send(late)).resolves.toMatchObject({ message: expect.stringContaining("duplicate") })
    expect(restarted.dispatchToAgent).toHaveBeenCalledTimes(1)
  })

  it("measures an interval habit from its last completed run", async () => {
    habit("1d")
    const lastRun = new Date(at(9, 2, 8)).toISOString()
    expect(cadenceDueSinceMs("1d", lastRun, at(9, 3))).toBe(Date.parse(lastRun))
    expect(cadenceDueSinceMs("1d", null, at(9, 3))).toBe(0)
    expect(cadenceDueSinceMs(CADENCE, lastRun, at(9, 3))).toBe(at(9, 0))
    await expect(daemon(cutOff).wake(at(9, 3))).rejects.toThrow("disconnected")
    await expect(daemon(endsWell).wake(at(9, 10))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
  })

  // 9 July 2026 is a Thursday, so the last Monday is the 6th.
  it("runs a weekly habit whose Monday was missed or cut off, once, on the day the Mac is back", async () => {
    habit("0 9 * * 1")
    writeHabitLastRun(agentRoot, "brief", new Date(at(9, 2, -1)).toISOString())
    await expect(daemon(cutOff).wake(at(9, 0, 6), "launchd")).rejects.toThrow("disconnected")

    const back = daemon(endsWell)
    await expect(back.wake(at(11, 0, 9))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
    await expect(back.wake(at(11, 5, 9))).resolves.toBe("not due")
    await expect(back.wake(at(9, 1, 13))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
    expect(back.dispatchToAgent).toHaveBeenCalledTimes(2)
  })

  it("doesn't try a weekly habit a third time that week when the second run is cut off too", async () => {
    habit("0 9 * * 1")
    writeHabitLastRun(agentRoot, "brief", new Date(at(9, 2, -1)).toISOString())
    await expect(daemon(cutOff).wake(at(9, 1, 6))).rejects.toThrow("disconnected")
    await expect(daemon(cutOff).wake(at(9, 10, 6))).rejects.toThrow("disconnected")
    const third = daemon(endsWell)
    await expect(third.wake(at(9, 20, 7))).resolves.toMatchObject({ message: expect.stringContaining("duplicate") })
    await expect(third.wake(at(9, 1, 13))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
  })

  it.each([["says when it was made", "2026-07-06"], ["doesn't", null]])("catches up a weekly habit whose first run was cut off, when it %s", async (_name, made) => {
    neverRun("0 9 * * 1", made, at(8, 0, 6))
    await expect(daemon(cutOff).wake(at(9, 1, 6))).rejects.toThrow("disconnected")
    await expect(daemon(endsWell).wake(at(8, 0, 7))).resolves.toMatchObject({ message: "woke private runtime for slugger" })
  })

  it.each([
    ["launchd", ["overdue", "overdue"]],
    ["the overdue check", ["launchd", "launchd"]],
  ] as const)("isn't tried a third time when %s wakes a weekly habit whose two runs were cut off", async (_name, lost) => {
    habit("0 9 * * mon")
    writeHabitLastRun(agentRoot, "brief", new Date(at(9, 2, -1)).toISOString())
    for (const [minute, trigger] of lost.entries()) await expect(daemon(cutOff).wake(at(8, 45 + minute, 7), trigger)).rejects.toThrow("disconnected")
    const third = daemon(endsWell)
    await expect(third.wake(at(9, 0, 7), lost[0] === "launchd" ? "overdue" : "launchd")).resolves.toMatchObject({ message: expect.stringContaining("already tried twice") })
    expect(third.dispatchToAgent).not.toHaveBeenCalled()
    await expect(third.wake(at(9, 0, 13), "launchd")).resolves.toMatchObject({ message: "woke private runtime for slugger" })
  })

  it("runs a daily habit on launchd's wake the day after launchd's two runs were cut off", async () => {
    for (const minute of [0, 5]) await expect(daemon(cutOff).wake(at(9, minute), "launchd")).rejects.toThrow("disconnected")
    await expect(daemon(endsWell).wake(at(9, 0, 10), "launchd")).resolves.toMatchObject({ message: "woke private runtime for slugger" })
  })

  it.each(["overdue", "launchd"] as const)("runs a new interval habit again an interval after its first runs were all cut off, on %s's wake", async (trigger) => {
    neverRun("1d", null, at(9, 0, 6))
    await expect(daemon(cutOff).wake(at(9, 0, 6), trigger)).rejects.toThrow("disconnected")
    await expect(daemon(cutOff).wake(at(9, 5, 6), trigger)).rejects.toThrow("disconnected")
    const later = daemon(endsWell)
    await later.wake(at(9, 10, 6), trigger)
    await later.wake(at(8, 55, 7), trigger)
    expect(later.dispatchToAgent).not.toHaveBeenCalled()
    await expect(later.wake(at(9, 1, 7), trigger)).resolves.toMatchObject({ message: "woke private runtime for slugger" })
    await later.wake(at(9, 11, 7), trigger)
    expect(later.dispatchToAgent).toHaveBeenCalledTimes(1)
  })

  it("runs a new interval habit once an interval while its runs keep being cut off", async () => {
    neverRun("1d", "2026-07-06", at(9, 0, 6))
    const failing = daemon(cutOff)
    for (const day of [6, 7, 8]) for (const minute of [0, 5, 10]) await failing.wake(at(9, minute, day)).catch(() => undefined)
    expect(failing.dispatchToAgent).toHaveBeenCalledTimes(4)
  })

  it.each([["run this week", true], ["never run, made since Monday", false]])("doesn't run a weekly habit on a day launchd wakes it early: %s", async (_name, ran) => {
    habit("0 9 * * 1", "2026-07-07")
    if (ran) writeHabitLastRun(agentRoot, "brief", new Date(at(9, 2, 6)).toISOString())
    else fs.rmSync(path.join(agentRoot, "state"), { recursive: true })
    const early = daemon(endsWell)
    await expect(early.wake(at(9, 0, 8), "launchd")).resolves.toMatchObject({ message: expect.stringContaining("not due yet") })
    expect(early.dispatchToAgent).not.toHaveBeenCalled()
    await expect(early.wake(at(9, 0, 13), "launchd")).resolves.toMatchObject({ message: "woke private runtime for slugger" })
  })
})
