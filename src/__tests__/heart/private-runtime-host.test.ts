import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const runPrivateRuntimeTurn = vi.fn()
const hasPendingMessages = vi.fn(() => false)
vi.mock("../../senses/private-runtime", () => ({ runPrivateRuntimeTurn }))
vi.mock("../../mind/pending", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../mind/pending")>(),
  hasPendingMessages,
}))

import { getAgentName, getAgentRoot, resetIdentity, runAsAgent, setAgentName } from "../../heart/identity"
import { crashJobOfStrayError, createPrivateRuntimeMessageHandler, startPrivateRuntimeInProcess } from "../../heart/private-runtime-host"
import { JobCrashedError, withTurnExecutionLease } from "../../heart/turn-execution-lease"
import { DaemonProcessManager } from "../../heart/daemon/process-manager"

function gate() {
  let open!: () => void
  const opened = new Promise<void>((resolve) => { open = resolve })
  return { open, opened }
}

const markFile = () => path.join(getAgentRoot("butler"), "state", "job-in-daemon")

function manager() {
  const spawn = vi.fn()
  return {
    spawn,
    manager: new DaemonProcessManager({
      agents: [{
        name: "butler", entry: "heart/agent-entry.js", channel: "private-runtime", autoStart: false,
        startInProcess: () => startPrivateRuntimeInProcess("butler"),
      }],
      spawn,
      workerIdleMs: 5,
      stopTimeoutMs: 200,
    }),
  }
}

const stopHabitCommands = vi.hoisted(() => vi.fn(async (_agent: string) => undefined))
vi.mock("../../repertoire/habit-commands", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../repertoire/habit-commands")>(),
  stopHabitCommands,
}))

describe("a private runtime inside the daemon", () => {
  let home: string
  beforeEach(() => {
    home = fs.mkdtempSync(path.join(os.tmpdir(), "in-daemon-"))
    vi.stubEnv("HOME", home)
    runPrivateRuntimeTurn.mockReset().mockResolvedValue({ turnOutcome: "settled" })
    setAgentName("chat-agent")
  })
  afterEach(() => {
    resetIdentity()
    vi.unstubAllEnvs()
    fs.rmSync(home, { recursive: true, force: true })
  })

  it("runs a job without starting a process, and stays up when idle", async () => {
    const { manager: processes, spawn } = manager()
    await processes.startAgent("butler")
    await processes.dispatchToAgent("butler", { type: "message" })
    expect(runPrivateRuntimeTurn).toHaveBeenCalledOnce()
    expect(spawn).not.toHaveBeenCalled()
    await new Promise((resolve) => setTimeout(resolve, 30))
    expect(processes.getAgentSnapshot("butler")).toMatchObject({ status: "running", pid: null })
    await processes.stopAgent("butler")
    expect(processes.getAgentSnapshot("butler")?.status).toBe("stopped")
  })

  it("lets a chat turn start and finish while a job runs, each under its own agent's name", async () => {
    const job = gate()
    const jobStarted = gate()
    const names: string[] = []
    runPrivateRuntimeTurn.mockImplementation(() => withTurnExecutionLease(async () => {
      names.push(getAgentName())
      jobStarted.open()
      await job.opened
      names.push(getAgentName())
      return { turnOutcome: "settled" }
    }))
    const { manager: processes } = manager()
    await processes.startAgent("butler")
    const finished = processes.dispatchToAgent("butler", { type: "message" })
    await jobStarted.opened

    await withTurnExecutionLease(async () => {
      setAgentName("another-agent")
      names.push(getAgentName())
    })
    job.open()
    await finished
    expect(names).toEqual(["butler", "another-agent", "butler"])
    expect(getAgentName()).toBe("another-agent")
    await processes.stopAgent("butler")
  })

  it("reports a failed job and takes the next one", async () => {
    runPrivateRuntimeTurn.mockRejectedValueOnce(new Error("boom"))
    const { manager: processes } = manager()
    await processes.startAgent("butler")
    await processes.dispatchToAgent("butler", { type: "message" }).catch(() => undefined)
    await expect(processes.dispatchToAgent("butler", { type: "message" })).resolves.toBeUndefined()
    expect(runPrivateRuntimeTurn).toHaveBeenCalledTimes(2)
    expect(processes.getAgentSnapshot("butler")?.status).toBe("running")
    await processes.stopAgent("butler")
  })

  it("stops a running job when told to stop, and says it exited only once the job has ended", async () => {
    const started = gate()
    let ended = false
    runPrivateRuntimeTurn.mockImplementation(({ signal }: { signal: AbortSignal }) => new Promise((resolve) => {
      started.open()
      signal.addEventListener("abort", () => setTimeout(() => { ended = true; resolve({ turnOutcome: "aborted" }) }, 20))
    }))
    const { manager: processes } = manager()
    await processes.startAgent("butler")
    processes.dispatchToAgent("butler", { type: "message" }).catch(() => undefined)
    await started.opened
    await processes.stopAgent("butler")
    expect(ended).toBe(true)
  })

  it("is given up on when a job ignores the stop, so the daemon can still go down", async () => {
    const started = gate()
    const job = gate()
    runPrivateRuntimeTurn.mockImplementation(async () => { started.open(); await job.opened })
    const child = startPrivateRuntimeInProcess("butler")!
    const exits = vi.fn()
    const results = vi.fn()
    child.on("exit", exits)
    child.on("message", results)
    const exit = new Promise((resolve) => child.once("exit", (code, signal) => resolve([code, signal])))
    child.send({ type: "message", dispatchId: "one" })
    await started.opened
    child.kill()
    child.kill("SIGKILL")
    expect(await exit).toEqual([null, "SIGKILL"])
    expect(child.connected).toBe(false)
    job.open()
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(exits).toHaveBeenCalledOnce()
    expect(results).not.toHaveBeenCalled()
  })

  it("rests on an earlier heartbeat only while nothing is pending for that agent", async () => {
    runPrivateRuntimeTurn.mockResolvedValue({ turnOutcome: "rested", restStatus: "HEARTBEAT_OK" })
    const child = startPrivateRuntimeInProcess("butler")!
    const results: unknown[] = []
    child.on("message", (message) => results.push(message))
    child.send({ type: "message", dispatchId: "one" })
    await vi.waitFor(() => expect(results).toHaveLength(1))
    expect(hasPendingMessages).toHaveBeenCalledWith(expect.stringContaining("butler.ouro"))
    child.kill()
  })

  it("gets a process of its own after the daemon died during a job, until this daemon has been up ten minutes", async () => {
    // What a daemon that died mid-job leaves behind.
    fs.mkdirSync(path.dirname(markFile()), { recursive: true })
    fs.writeFileSync(markFile(), "")
    const uptime = vi.spyOn(process, "uptime").mockReturnValue(5)
    expect(startPrivateRuntimeInProcess("butler")).toBeNull()

    const { manager: processes, spawn } = manager()
    spawn.mockReturnValue(Object.assign(startPrivateRuntimeInProcess("other")!, { pid: 4321 }))
    await processes.startAgent("butler")
    expect(spawn).toHaveBeenCalledOnce()
    expect(processes.getAgentSnapshot("butler")?.pid).toBe(4321)

    // The spawned worker's own handler, as agent-entry makes it: a job that ends well there proves nothing about the next.
    const reply = vi.fn()
    const handle = createPrivateRuntimeMessageHandler({ agentName: "butler", worker: { run: vi.fn(), cancelMessage: vi.fn(), handleMessage: vi.fn(async () => undefined) }, reply })
    await handle({ type: "message", dispatchId: "one" })
    expect(reply).toHaveBeenCalledWith(expect.objectContaining({ ok: true }))
    uptime.mockReturnValue(599)
    expect(startPrivateRuntimeInProcess("butler")).toBeNull()
    uptime.mockReturnValue(600)
    expect(startPrivateRuntimeInProcess("butler")).not.toBeNull()
    uptime.mockRestore()
  })

  it("keeps its mark while any job runs", async () => {
    const first = gate()
    const second = gate()
    runPrivateRuntimeTurn.mockImplementationOnce(() => first.opened).mockImplementationOnce(() => second.opened)
    const child = startPrivateRuntimeInProcess("butler")!
    child.send({ type: "message", dispatchId: "one" })
    child.send({ type: "message", dispatchId: "two" })
    expect(fs.existsSync(markFile())).toBe(true)
    first.open()
    await vi.waitFor(() => expect(runPrivateRuntimeTurn).toHaveBeenCalledTimes(2))
    expect(fs.existsSync(markFile())).toBe(true)
    second.open()
    await vi.waitFor(() => expect(fs.existsSync(markFile())).toBe(false))
    child.kill()
  })

  it("takes its mark away when stopped on purpose, even if the job outlasts the stop, and starts nothing more", async () => {
    const started = gate()
    const job = gate()
    runPrivateRuntimeTurn.mockImplementation(async () => { started.open(); await job.opened })
    const child = startPrivateRuntimeInProcess("butler")!
    const exit = new Promise((resolve) => child.once("exit", resolve))
    child.send({ type: "message", dispatchId: "one" })
    child.send({ type: "message", dispatchId: "waits" })
    await started.opened
    child.kill()
    expect(fs.existsSync(markFile())).toBe(false)
    child.send({ type: "message", dispatchId: "late" })
    expect(fs.existsSync(markFile())).toBe(false)
    job.open()
    await exit
    expect(runPrivateRuntimeTurn).toHaveBeenCalledOnce()
    expect(fs.existsSync(markFile())).toBe(false)
  })

  it("stops a job whose stray error left it unfinished, and exits as crashed so a new worker takes the next one", async () => {
    const timers = vi.spyOn(globalThis, "setTimeout")
    let reason: unknown
    const restartDaemon = vi.fn()
    runPrivateRuntimeTurn.mockImplementation(({ signal }: { signal: AbortSignal }) => new Promise((_resolve, reject) => {
      signal.addEventListener("abort", () => { reason = signal.reason; reject(signal.reason) })
      // As the daemon's handler does, still inside the job's own timer.
      setTimeout(() => { crashJobOfStrayError(new Error("stray"), restartDaemon); crashJobOfStrayError(new Error("again"), restartDaemon) }, 5)
    }))
    const child = startPrivateRuntimeInProcess("butler")!
    const results: unknown[] = []
    child.on("message", (message) => results.push(message))
    const exit = new Promise((resolve) => child.once("exit", (code) => resolve(code)))
    child.send({ type: "message", dispatchId: "one" })
    child.send({ type: "message", dispatchId: "two" })
    expect(await exit).toBe(1)
    expect(reason).toBeInstanceOf(JobCrashedError)
    expect(results).toEqual([expect.objectContaining({ dispatchId: "one", ok: false }), expect.objectContaining({ dispatchId: "two", ok: false })])
    expect(runPrivateRuntimeTurn).toHaveBeenCalledOnce()
    expect(fs.existsSync(markFile())).toBe(false) // the daemon lived
    const giveUp = timers.mock.calls.find(([, ms]) => ms === 30_000)![0] as () => void
    giveUp()
    timers.mockRestore()
    expect(restartDaemon).not.toHaveBeenCalled()
  })

  it("ends its habits' commands before it says it has stopped", async () => {
    const [job, started, commands] = [gate(), gate(), gate()]
    stopHabitCommands.mockImplementationOnce(() => commands.opened as Promise<undefined>)
    runPrivateRuntimeTurn.mockImplementation(async () => { started.open(); await job.opened })
    const child = startPrivateRuntimeInProcess("butler")!
    const exited = vi.fn()
    child.once("exit", exited)
    child.send({ type: "message" })
    await started.opened
    child.kill()
    expect(stopHabitCommands).toHaveBeenLastCalledWith("butler")
    job.open()
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(exited).not.toHaveBeenCalled()
    commands.open()
    await vi.waitFor(() => expect(exited).toHaveBeenCalledWith(0, null))
  })

  it("asks for a new daemon when that job won't stop, and leaves its mark for it", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout"] })
    const restartDaemon = vi.fn()
    const job = gate()
    const thrown = gate()
    runPrivateRuntimeTurn.mockImplementation(async () => {
      crashJobOfStrayError(new Error("stray"), restartDaemon)
      thrown.open()
      await job.opened
    })
    const child = startPrivateRuntimeInProcess("butler")!
    child.send({ type: "message", dispatchId: "one" })
    await thrown.opened
    vi.advanceTimersByTime(29_999)
    expect(restartDaemon).not.toHaveBeenCalled()
    vi.advanceTimersByTime(1)
    expect(restartDaemon).toHaveBeenCalledOnce()
    child.kill() // the daemon stopping
    expect(fs.existsSync(markFile())).toBe(true)
    vi.useRealTimers()
    job.open()
  })

  it("leaves a stray error alone when it comes from outside a job, after one, or during a stop", async () => {
    const restartDaemon = vi.fn()
    crashJobOfStrayError(new Error("outside"), restartDaemon)
    const late = gate()
    const threw = gate()
    runPrivateRuntimeTurn.mockImplementationOnce(async () => {
      void late.opened.then(() => { crashJobOfStrayError(new Error("after"), restartDaemon); threw.open() })
      return { turnOutcome: "settled" }
    })
    const child = startPrivateRuntimeInProcess("butler")!
    const result = new Promise((resolve) => child.once("message", resolve))
    child.send({ type: "message", dispatchId: "one" })
    await result
    await vi.waitFor(() => expect(fs.existsSync(markFile())).toBe(false))
    late.open()
    await threw.opened
    expect(child.connected).toBe(true)

    const started = gate()
    runPrivateRuntimeTurn.mockImplementationOnce(({ signal }: { signal: AbortSignal }) => new Promise((_resolve, reject) => {
      signal.addEventListener("abort", () => { crashJobOfStrayError(new Error("stopping"), restartDaemon); reject(signal.reason) })
      started.open()
    }))
    const exit = new Promise((resolve) => child.once("exit", (code) => resolve(code)))
    child.send({ type: "message", dispatchId: "two" })
    await started.opened
    child.kill()
    expect(await exit).toBe(0)
  })

  it("still runs a job when its mark can't be written", async () => {
    fs.mkdirSync(getAgentRoot("butler"), { recursive: true })
    fs.writeFileSync(path.dirname(markFile()), "a file where the folder should be")
    const child = startPrivateRuntimeInProcess("butler")!
    const result = new Promise((resolve) => child.once("message", resolve))
    child.send({ type: "message", dispatchId: "one" })
    expect(await result).toMatchObject({ dispatchId: "one", ok: true })
    child.kill()
  })

  it("exits with an error when it can't start", async () => {
    vi.resetModules()
    vi.doMock("../../senses/private-runtime-worker", () => { throw new Error("no worker") })
    const { startPrivateRuntimeInProcess: start } = await import("../../heart/private-runtime-host")
    const child = start("butler")!
    const exit = new Promise((resolve) => child.once("exit", (code) => resolve(code)))
    child.send({ type: "message" })
    expect(await exit).toBe(1)
    vi.doUnmock("../../senses/private-runtime-worker")
  })
})

describe("runAsAgent", () => {
  it("keeps a name set inside it from the rest of the process", () => {
    setAgentName("outside")
    runAsAgent("inside", () => {
      expect(getAgentName()).toBe("inside")
      setAgentName("changed")
      expect(getAgentName()).toBe("changed")
    })
    expect(getAgentName()).toBe("outside")
    resetIdentity()
  })
})
