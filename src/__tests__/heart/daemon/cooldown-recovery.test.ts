import { beforeEach, describe, expect, it, vi } from "vitest"
import { EventEmitter } from "events"

import {
  DaemonProcessManager,
  type DaemonManagedAgent,
} from "../../../heart/daemon/process-manager"

class MockChild extends EventEmitter {
  connected = true
  pid = 4321
  kill = vi.fn((_signal?: string) => {
    this.connected = false
    this.emit("exit", 0, null)
    return true
  })
  send = vi.fn(() => true)
}

describe("cooldown recovery", () => {
  const spawn = vi.fn()
  const now = vi.fn()
  const timers: Array<{ delay: number; cb: () => void }> = []

  const setTimeoutFn = vi.fn((cb: () => void, delay: number) => {
    timers.push({ delay, cb })
    return timers.length
  })
  const clearTimeoutFn = vi.fn()
  const agents: DaemonManagedAgent[] = [
    { name: "test-agent", entry: "heart/agent-entry.js", channel: "private-runtime", autoStart: true },
  ]

  // Existing cooldown tests need run duration > 5s to avoid triggering fast-crash detection.
  // This helper returns a now() that advances 10s on each call.
  function stableTime() {
    let t = 0
    return () => (t += 10_000)
  }

  function spawnFreshChildren(): MockChild[] {
    const children: MockChild[] = []
    spawn.mockImplementation(() => {
      const child = new MockChild()
      children.push(child)
      return child
    })
    return children
  }

  beforeEach(() => {
    spawn.mockReset()
    now.mockReset()
    setTimeoutFn.mockClear()
    clearTimeoutFn.mockReset()
    timers.length = 0
  })

  it("schedules cooldown recovery after restart exhaustion", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockImplementation(stableTime())

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 0,
      cooldownRecoveryMs: 30_000,
    })

    await manager.startAgent("test-agent")
    child.emit("exit", 1, null)

    // Should be crashed
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("crashed")

    // A cooldown timer should be scheduled
    // First timer is the cooldown (no restart timer was scheduled since maxRestartsPerHour was 0)
    const cooldownTimer = timers.find((t) => t.delay === 30_000)
    expect(cooldownTimer).toBeDefined()
  })

  it("recovery attempt restarts agent", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockImplementation(stableTime())

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 0,
      cooldownRecoveryMs: 30_000,
    })

    await manager.startAgent("test-agent")
    first.emit("exit", 1, null)

    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("crashed")

    // Fire the cooldown timer
    const cooldownTimer = timers.find((t) => t.delay === 30_000)
    cooldownTimer!.cb()

    // Should attempt restart
    expect(spawn).toHaveBeenCalledTimes(2)
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("running")
  })

  // ouroboros#2105: Butler's A2A exited on every start while the vault answered HTTP 429, used up its three cooldown
  // retries, and stayed down for four days after the vault recovered.
  it.each([
    ["slow", 10_000, 0],
    ["fast", 100, 100],
  ])("keeps retrying a worker whose %s exits outlast any number of cooldowns, one start per cooldown", async (_kind, runMs, maxRestartsPerHour) => {
    let currentTime = 1_000
    now.mockImplementation(() => currentTime)
    const children: MockChild[] = []
    spawn.mockImplementation(() => {
      children.push(new MockChild())
      return children.at(-1)
    })
    const manager = new DaemonProcessManager({
      agents, spawn, now, setTimeoutFn, clearTimeoutFn, maxRestartsPerHour, cooldownRecoveryMs: 300_000,
    })
    const exitAfterRun = () => {
      currentTime += runMs
      children.at(-1)!.emit("exit", 1, null)
    }

    await manager.startAgent("test-agent")
    exitAfterRun()
    while (manager.getAgentSnapshot("test-agent")?.status !== "crashed") {
      timers.pop()!.cb()
      exitAfterRun()
    }

    for (let cycle = 0; cycle < 10; cycle++) {
      const startsBefore = children.length
      const timer = timers.pop()!
      expect(timer.delay).toBe(300_000)
      currentTime += timer.delay
      timer.cb()
      expect(children).toHaveLength(startsBefore + 1)
      expect(manager.getAgentSnapshot("test-agent")?.status).toBe("running")
      if (cycle < 9) {
        exitAfterRun()
        expect(manager.getAgentSnapshot("test-agent")?.status).toBe("crashed")
      }
    }
  })

  it.each([
    ["its config check throws", { configCheck: vi.fn().mockResolvedValueOnce({ ok: true }).mockRejectedValueOnce(new Error("vault down")).mockResolvedValue({ ok: true }) }],
    ["its config check fails", { configCheck: vi.fn().mockResolvedValueOnce({ ok: true }).mockResolvedValueOnce({ ok: false, error: "vault down" }).mockResolvedValue({ ok: true }) }],
    ["its entry script is missing", { existsSync: vi.fn().mockReturnValueOnce(true).mockReturnValueOnce(false).mockReturnValue(true) }],
    ["its arguments can't be built", { agent: { getArgs: vi.fn().mockReturnValueOnce([]).mockImplementationOnce(() => { throw new Error("ENOSPC") }).mockReturnValue([]) } }],
    ["its credentials can't be prepared", { agent: { getRuntimeCredentialBootstrap: vi.fn().mockReturnValueOnce(null).mockImplementationOnce(() => { throw new Error("ENOSPC") }).mockReturnValue(null) } }],
    ["spawn throws", { failSpawn: () => { throw new Error("EAGAIN") } }],
    ["spawn fails asynchronously", { failSpawn: (): MockChild => {
      const child = new MockChild()
      ;(child as { pid?: number }).pid = undefined
      return child
    } }],
  ] as Array<[string, { configCheck?: () => Promise<{ ok: boolean }>; existsSync?: () => boolean; agent?: Partial<DaemonManagedAgent>; failSpawn?: () => MockChild }]>)("retries again when a cooldown start fails because %s", async (_why, { configCheck, existsSync, agent, failSpawn }) => {
    now.mockImplementation(stableTime())
    const first = new MockChild()
    spawn.mockReturnValue(new MockChild())
    spawn.mockReturnValueOnce(first)
    if (failSpawn) spawn.mockImplementationOnce(failSpawn)
    const manager = new DaemonProcessManager({
      agents: [{ ...agents[0]!, ...agent }], spawn, now, setTimeoutFn, clearTimeoutFn, maxRestartsPerHour: 0, cooldownRecoveryMs: 300_000,
      ...(configCheck ? { configCheck } : {}), ...(existsSync ? { existsSync } : {}),
    })
    await manager.startAgent("test-agent")
    first.emit("exit", 1, null)

    timers.pop()!.cb()
    await new Promise((resolve) => setImmediate(resolve))
    const failed = spawn.mock.results[1]?.value as MockChild | undefined
    if (failed instanceof MockChild && failed.pid === undefined) failed.emit("error", new Error("spawn EAGAIN"))
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("crashed")

    const retry = timers.pop()!
    expect(retry.delay).toBe(300_000)
    expect(timers).toHaveLength(0)
    retry.cb()
    await new Promise((resolve) => setImmediate(resolve))
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("running")
  })

  it("leaves a worker stopped when its config check fails after the stop", async () => {
    now.mockImplementation(stableTime())
    let failCheck!: (error: Error) => void
    const configCheck = () => new Promise<{ ok: boolean }>((_resolve, reject) => { failCheck = reject })
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, configCheck })
    const start = manager.startAgent("test-agent")
    await manager.stopAgent("test-agent")
    failCheck(new Error("vault down"))
    await start
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("stopped")
    expect(timers).toHaveLength(0)
    expect(spawn).not.toHaveBeenCalled()
  })

  it("keeps a running worker's status when an abandoned start's config check fails late", async () => {
    let currentTime = 1_000
    now.mockImplementation(() => currentTime)
    spawn.mockImplementation(() => new MockChild())
    let failCheck!: (error: Error) => void
    const configCheck = vi.fn(async (): Promise<{ ok: boolean }> => ({ ok: true }))
      .mockImplementationOnce(() => new Promise((_resolve, reject) => { failCheck = reject }))
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, configCheck, startupStaleAfterMs: 45_000 })
    const abandoned = manager.startAgent("test-agent")
    currentTime += 46_000
    await manager.restartAgent("test-agent")
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("running")
    failCheck(new Error("vault down"))
    await abandoned
    expect(manager.getAgentSnapshot("test-agent")).toMatchObject({ status: "running", errorReason: null })
  })

  it("does not schedule a retry for a worker that isn't started automatically", async () => {
    now.mockImplementation(stableTime())
    spawn.mockImplementation(() => { throw new Error("EAGAIN") })
    const manager = new DaemonProcessManager({ agents: [{ ...agents[0]!, autoStart: false }], spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("test-agent")
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("crashed")
    expect(timers).toHaveLength(0)
  })

  it("starting a worker by hand cancels its pending cooldown", async () => {
    spawn.mockImplementation(() => new MockChild())
    now.mockImplementation(stableTime())
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, maxRestartsPerHour: 0 })
    await manager.startAgent("test-agent")
    ;(spawn.mock.results[0]!.value as MockChild).emit("exit", 1, null)
    clearTimeoutFn.mockClear()

    await manager.startAgent("test-agent")

    expect(clearTimeoutFn).toHaveBeenCalledWith(timers.length)
  })

  it("clearCooldownTimer is called on stopAgent", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockImplementation(stableTime())

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 0,
      cooldownRecoveryMs: 60_000,
    })

    await manager.startAgent("test-agent")
    child.emit("exit", 1, null)

    // Cooldown timer should be scheduled
    expect(timers.some((t) => t.delay === 60_000)).toBe(true)

    // Stop the agent — should clear the cooldown timer
    await manager.stopAgent("test-agent")
    expect(clearTimeoutFn).toHaveBeenCalled()
  })

  it("defaults to 5 minutes cooldown", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockImplementation(stableTime())

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 0,
    })

    await manager.startAgent("test-agent")
    child.emit("exit", 1, null)

    // Default cooldown is 5 minutes (300,000ms)
    const cooldownTimer = timers.find((t) => t.delay === 5 * 60 * 1_000)
    expect(cooldownTimer).toBeDefined()
  })

  it("resets backoff to initial on cooldown recovery", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockImplementation(stableTime())

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 0,
      cooldownRecoveryMs: 10_000,
      initialBackoffMs: 500,
    })

    await manager.startAgent("test-agent")
    first.emit("exit", 1, null)

    // Fire cooldown
    const cooldownTimer = timers.find((t) => t.delay === 10_000)
    cooldownTimer!.cb()

    // backoff should be reset to initial
    expect(manager.getAgentSnapshot("test-agent")?.backoffMs).toBe(500)
  })

  it("marks agent as crashed after 3 consecutive fast crashes (config failure detection)", async () => {
    // Fast crash = exits within 5 seconds of starting
    // After 3 consecutive fast crashes, wait out the cooldown (likely config issue)
    let currentTime = 1_000
    now.mockImplementation(() => currentTime)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 100, // high limit so we hit fast-crash detection first
    })

    const children = spawnFreshChildren()

    // 3 consecutive fast crashes (each runs for 100ms)
    await manager.startAgent("test-agent")
    for (let i = 0; i < 3; i++) {
      currentTime += 100 // 100ms run = fast crash
      children[i].emit("exit", 1, null)

      if (i < 2) {
        // First two: should schedule restart
        expect(manager.getAgentSnapshot("test-agent")?.status).toBe("starting")
        timers[timers.length - 1].cb() // fire restart timer
        await vi.waitFor(() => expect(manager.getAgentSnapshot("test-agent")?.status).toBe("running"))
      }
    }

    // After 3rd fast crash: should be marked crashed until the cooldown
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("crashed")
  })

  it("resets fast-crash counter after a stable run", async () => {
    let currentTime = 1_000
    now.mockImplementation(() => currentTime)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 100,
    })

    const children = spawnFreshChildren()

    // 2 fast crashes
    await manager.startAgent("test-agent")
    for (let i = 0; i < 2; i++) {
      currentTime += 100
      children[i].emit("exit", 1, null)
      timers[timers.length - 1].cb()
      await vi.waitFor(() => expect(manager.getAgentSnapshot("test-agent")?.status).toBe("running"))
    }

    // Then a stable run (10 seconds)
    currentTime += 10_000 // 10s = stable
    children[2].emit("exit", 1, null)

    // Should still be restarting (fast-crash counter reset by stable run)
    expect(manager.getAgentSnapshot("test-agent")?.status).toBe("starting")
  })
})
