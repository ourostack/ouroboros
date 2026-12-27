import { beforeEach, describe, expect, it, vi } from "vitest"
import { EventEmitter } from "events"

import {
  DaemonProcessManager,
  type DaemonManagedAgent,
  PrivateRuntimeDispatchTimeoutError,
} from "../../../heart/daemon/process-manager"
import * as nervesRuntime from "../../../nerves/runtime"

class MockChild extends EventEmitter {
  connected = true
  pid = 4321
  kill = vi.fn((_signal?: string) => {
    this.connected = false
    this.emit("exit", 0, null)
    return true
  })
  send = vi.fn((_message: unknown, _callback?: (error: Error | null) => void) => true)
}

type AgentRuntimeStateForTest = {
  snapshot: {
    errorReason: string | null
    fixHint: string | null
  }
  crashTimestamps: number[]
  orchestratedRestartTimestamps: number[]
  respawnLoopTripped: boolean
  restartTimer: unknown | null
  cooldownTimer: unknown | null
}

function createDeferred<T>(): { promise: Promise<T>; resolve: (value: T | PromiseLike<T>) => void } {
  let resolve!: (value: T | PromiseLike<T>) => void
  const promise = new Promise<T>((res) => {
    resolve = res
  })
  return { promise, resolve }
}

describe("daemon process manager", () => {
  const spawn = vi.fn()
  const now = vi.fn()
  const timers: Array<{ delay: number; cb: () => void }> = []

  const setTimeoutFn = vi.fn((cb: () => void, delay: number) => {
    timers.push({ delay, cb })
    return timers.length
  })
  const clearTimeoutFn = vi.fn()
  const agents: DaemonManagedAgent[] = [
    { name: "slugger", entry: "heart/agent-entry.js", channel: "cli", autoStart: true },
    { name: "ouroboros", entry: "heart/agent-entry.js", channel: "cli", autoStart: false },
  ]

  beforeEach(() => {
    spawn.mockReset()
    now.mockReset()
    setTimeoutFn.mockClear()
    clearTimeoutFn.mockReset()
    timers.length = 0
  })

  it("stops a displaced agent and never starts it again", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const onSnapshotChange = vi.fn()
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, onSnapshotChange })

    await manager.startAgent("slugger")
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")

    await manager.displaceAgent("slugger", "slugger is homed on another machine")
    await manager.displaceAgent("slugger", "ignored second reason")

    const snapshot = manager.getAgentSnapshot("slugger")
    expect(child.kill).toHaveBeenCalledTimes(1)
    expect(snapshot).toEqual(expect.objectContaining({
      status: "stopped",
      autoStart: false,
      errorReason: "slugger is homed on another machine",
    }))
    await manager.startAgent("slugger")
    await manager.restartAgent("slugger")
    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
  })

  it("starts only autoStart agents on boot", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAutoStartAgents()

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(spawn).toHaveBeenCalledWith(
      "node",
      [expect.stringContaining("heart/agent-entry.js"), "--agent", "slugger"],
      expect.objectContaining({ cwd: expect.any(String) }),
    )
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
    expect(manager.getAgentSnapshot("ouroboros")?.status).toBe("stopped")
  })

  it("triggers autoStart agents without awaiting worker startup", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    manager.triggerAutoStartAgents()
    await Promise.resolve()

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
    expect(manager.getAgentSnapshot("ouroboros")?.status).toBe("stopped")
  })

  it("contains thrown trigger startup failures per autoStart agent", async () => {
    const onSnapshotChange = vi.fn()
    spawn
      .mockImplementationOnce(() => {
        throw new Error("spawn exploded")
      })
      .mockImplementationOnce(() => {
        throw "raw spawn failure"
      })
    now.mockReturnValue(1_000)

    const first = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      statusWriter: () => {},
      onSnapshotChange,
    })
    const second = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      statusWriter: () => {},
      onSnapshotChange,
    })

    first.triggerAutoStartAgents()
    second.triggerAutoStartAgents()
    await Promise.resolve()

    expect(first.getAgentSnapshot("slugger")?.status).toBe("crashed")
    expect(first.getAgentSnapshot("slugger")?.errorReason).toContain("spawn exploded")
    expect(second.getAgentSnapshot("slugger")?.status).toBe("crashed")
    expect(second.getAgentSnapshot("slugger")?.errorReason).toContain("raw spawn failure")
    expect(first.getAgentSnapshot("ouroboros")?.status).toBe("stopped")
    expect(onSnapshotChange).toHaveBeenCalled()
  })

  it("notifies onSnapshotChange after startAgent succeeds", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const onSnapshotChange = vi.fn()

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      onSnapshotChange,
    })

    await manager.startAgent("slugger")

    // The startAgent path emits at least one snapshot change for the
    // running state. Multiple emissions are fine — the writer dedups.
    expect(onSnapshotChange).toHaveBeenCalled()
    const lastCall = onSnapshotChange.mock.calls[onSnapshotChange.mock.calls.length - 1]
    expect(lastCall?.[0].name).toBe("slugger")
    expect(lastCall?.[0].status).toBe("running")
  })

  it("logs why a sense says it is exiting, even when the message arrives after the exit", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const emit = vi.spyOn(nervesRuntime, "emitNervesEvent")
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")
    for (const other of [null, "not an object", { type: "ouro.exitReason" }]) child.emit("message", other)
    child.emit("exit", 1, null)
    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: "too-late", ok: true })
    child.emit("message", { type: "ouro.exitReason", reason: "no owner on record, token 12345678:abcdefghijklmnopqrstuvwxyz0123456789" })
    expect(emit.mock.calls.map(([event]) => event).filter((event) => event.event === "daemon.agent_exit_reason")).toEqual([expect.objectContaining({
      level: "error", message: "slugger stopped because of an error: no owner on record, token [REDACTED:telegram_bot_token]", meta: { error: "no owner on record, token [REDACTED:telegram_bot_token]", agent: "slugger", pid: 4321 },
    })])
    emit.mockRestore()
  })

  it("sends runtime credential bootstrap over IPC after spawning", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents: [{
        name: "slugger:bluebubbles",
        agentArg: "slugger",
        entry: "senses/bluebubbles/entry.js",
        channel: "bluebubbles",
        autoStart: true,
        getRuntimeCredentialBootstrap: () => ({
          agentName: "slugger",
          runtimeConfig: { mailroom: { mailboxAddress: "slugger@ouro.bot" } },
          machineRuntimeConfig: { bluebubbles: { serverUrl: "http://localhost:1234", password: "pw" } },
          machineId: "machine_test",
          providerCredentialRecords: [{
            provider: "openai-codex",
            revision: "vault_test",
            updatedAt: "2026-04-14T12:00:00.000Z",
            credentials: { oauthAccessToken: "codex-token" },
            config: {},
            provenance: { source: "auth-flow", updatedAt: "2026-04-14T12:00:00.000Z" },
          }],
        }),
      }],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger:bluebubbles")

    expect(child.send).toHaveBeenCalledWith({
      type: "ouro.runtimeCredentialBootstrap",
      agentName: "slugger",
      runtimeConfig: { mailroom: { mailboxAddress: "slugger@ouro.bot" } },
      machineRuntimeConfig: { bluebubbles: { serverUrl: "http://localhost:1234", password: "pw" } },
      machineId: "machine_test",
      providerCredentialRecords: [{
        provider: "openai-codex",
        revision: "vault_test",
        updatedAt: "2026-04-14T12:00:00.000Z",
        credentials: { oauthAccessToken: "codex-token" },
        config: {},
        provenance: { source: "auth-flow", updatedAt: "2026-04-14T12:00:00.000Z" },
      }],
    })
  })

  it("rereads the vault on restart, so the new worker gets config written since the daemon started", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(1_000)
    let cached: Record<string, unknown> = { mailroom: { mailboxAddress: "slugger@ouro.bot" } }
    const refreshRuntimeCredentials = vi.fn(async () => {
      cached = { mailroom: { mailboxAddress: "slugger@ouro.bot", outbound: { transport: "azure-communication-services" } } }
    })
    const manager = new DaemonProcessManager({
      agents: [{
        name: "slugger",
        entry: "heart/agent-entry.js",
        channel: "private-runtime",
        autoStart: true,
        getRuntimeCredentialBootstrap: () => ({ agentName: "slugger", machineId: "machine_test", runtimeConfig: cached }),
        refreshRuntimeCredentials,
      }],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    expect(refreshRuntimeCredentials).not.toHaveBeenCalled()
    await manager.restartAgent("slugger")

    expect(refreshRuntimeCredentials).toHaveBeenCalledTimes(1)
    expect(second.send).toHaveBeenCalledWith(expect.objectContaining({
      type: "ouro.runtimeCredentialBootstrap",
      runtimeConfig: { mailroom: { mailboxAddress: "slugger@ouro.bot", outbound: { transport: "azure-communication-services" } } },
    }))
  })

  it("tells a managed process which credential items the vault confirmed missing", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents: [{
        name: "slugger",
        agentArg: "slugger",
        entry: "heart/agent-entry.js",
        channel: "private-runtime",
        autoStart: true,
        getRuntimeCredentialBootstrap: () => ({ agentName: "slugger", machineId: "machine_test", absent: ["machineRuntimeConfig"] }),
      }],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")

    expect(child.send).toHaveBeenCalledWith({
      type: "ouro.runtimeCredentialBootstrap",
      agentName: "slugger",
      machineId: "machine_test",
      absent: ["machineRuntimeConfig"],
    })
  })

  it("continues startup when runtime credential bootstrap IPC send throws", async () => {
    const child = new MockChild()
    child.send.mockImplementation(() => {
      throw "ipc closed"
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents: [{
        name: "slugger:bluebubbles",
        agentArg: "slugger",
        entry: "senses/bluebubbles/entry.js",
        channel: "bluebubbles",
        autoStart: true,
        getRuntimeCredentialBootstrap: () => ({
          agentName: "slugger",
          machineRuntimeConfig: { bluebubbles: { serverUrl: "http://localhost:1234", password: "pw" } },
        }),
      }],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await expect(manager.startAgent("slugger:bluebubbles")).resolves.not.toThrow()

    expect(child.send).toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger:bluebubbles")?.status).toBe("running")
  })

  it("sends runtime credential bootstrap without provider records", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents: [{
        name: "slugger:bluebubbles",
        agentArg: "slugger",
        entry: "senses/bluebubbles/entry.js",
        channel: "bluebubbles",
        autoStart: true,
        getRuntimeCredentialBootstrap: () => ({
          agentName: "slugger",
          machineRuntimeConfig: { bluebubbles: { serverUrl: "http://localhost:1234", password: "pw" } },
        }),
      }],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger:bluebubbles")

    expect(child.send).toHaveBeenCalledWith({
      type: "ouro.runtimeCredentialBootstrap",
      agentName: "slugger",
      machineRuntimeConfig: { bluebubbles: { serverUrl: "http://localhost:1234", password: "pw" } },
    })
    expect(manager.getAgentSnapshot("slugger:bluebubbles")?.status).toBe("running")
  })

  it("sends provider credential bootstrap without unrelated runtime fields", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const providerCredentialRecords = [{
      provider: "openai-codex" as const,
      revision: "vault_test",
      updatedAt: "2026-04-14T12:00:00.000Z",
      credentials: { oauthAccessToken: "codex-token" },
      config: {},
      provenance: { source: "auth-flow" as const, updatedAt: "2026-04-14T12:00:00.000Z" },
    }]

    const manager = new DaemonProcessManager({
      agents: [{
        name: "slugger:mail",
        agentArg: "slugger",
        entry: "senses/mail-entry.js",
        channel: "mail",
        autoStart: true,
        getRuntimeCredentialBootstrap: () => ({
          agentName: "slugger",
          providerCredentialRecords,
        }),
      }],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger:mail")

    expect(child.send).toHaveBeenCalledWith({
      type: "ouro.runtimeCredentialBootstrap",
      agentName: "slugger",
      providerCredentialRecords,
    })
  })

  it("records Error details when runtime credential bootstrap IPC send throws an Error", async () => {
    const child = new MockChild()
    child.send.mockImplementation(() => {
      throw new Error("ipc closed")
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents: [{
        name: "slugger:bluebubbles",
        agentArg: "slugger",
        entry: "senses/bluebubbles/entry.js",
        channel: "bluebubbles",
        autoStart: true,
        getRuntimeCredentialBootstrap: () => ({
          agentName: "slugger",
          machineRuntimeConfig: { bluebubbles: { serverUrl: "http://localhost:1234", password: "pw" } },
        }),
      }],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await expect(manager.startAgent("slugger:bluebubbles")).resolves.not.toThrow()

    expect(child.send).toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger:bluebubbles")?.status).toBe("running")
  })

  it("notifies onSnapshotChange when configCheck fails (sets errorReason and fixHint)", async () => {
    const onSnapshotChange = vi.fn()
    const configCheck = vi.fn().mockReturnValue({
      ok: false,
      error: "missing github-copilot creds",
      fix: "run `ouro auth ouroboros --provider github-copilot`",
    })

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
      onSnapshotChange,
    })

    await manager.startAgent("slugger")

    expect(spawn).not.toHaveBeenCalled()
    expect(onSnapshotChange).toHaveBeenCalled()
    const snap = manager.getAgentSnapshot("slugger")
    expect(snap?.status).toBe("crashed")
    expect(snap?.errorReason).toBe("missing github-copilot creds")
    expect(snap?.fixHint).toContain("ouro auth")
  })

  it("does not start duplicate config checks while an agent is already starting", async () => {
    const deferred = createDeferred<{ ok: boolean }>()
    const configCheck = vi.fn(() => deferred.promise)
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
    })

    const firstStart = manager.startAgent("slugger")
    await Promise.resolve()
    await manager.startAgent("slugger")

    expect(configCheck).toHaveBeenCalledTimes(1)
    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("starting")

    deferred.resolve({ ok: true })
    await firstStart

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
  })

  it("does not cancel a pending startup when restartAgent is called during config check", async () => {
    const deferred = createDeferred<{ ok: boolean }>()
    const configCheck = vi.fn(() => deferred.promise)
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
    })

    const start = manager.startAgent("slugger")
    await Promise.resolve()
    await manager.restartAgent("slugger")

    expect(configCheck).toHaveBeenCalledTimes(1)
    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("starting")

    deferred.resolve({ ok: true })
    await start

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
  })

  it("skips config validation for restart paths that already refreshed credentials", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(1_000)
    const configCheck = vi.fn(() => {
      throw new Error("config check should be skipped")
    })

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
    })

    await manager.startAgent("slugger", { skipConfigCheck: true })
    await manager.restartAgent("slugger", { skipConfigCheck: true })

    expect(configCheck).not.toHaveBeenCalled()
    expect(first.kill).toHaveBeenCalledWith("SIGTERM")
    expect(spawn).toHaveBeenCalledTimes(2)
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: second.pid,
      errorReason: null,
      fixHint: null,
    }))
  })

  it("recovers a stale pending startup without letting the old check spawn later", async () => {
    const staleCheck = createDeferred<{ ok: boolean }>()
    const freshChild = new MockChild()
    const configCheck = vi.fn()
      .mockReturnValueOnce(staleCheck.promise)
      .mockReturnValueOnce({ ok: true })
    spawn.mockReturnValue(freshChild)
    now
      .mockReturnValueOnce(1_000)
      .mockReturnValueOnce(2_500)
      .mockReturnValueOnce(2_500)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      startupStaleAfterMs: 1_000,
      statusWriter: () => {},
    })

    const originalStart = manager.startAgent("slugger")
    await Promise.resolve()
    await manager.restartAgent("slugger")

    expect(configCheck).toHaveBeenCalledTimes(2)
    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")

    staleCheck.resolve({ ok: true })
    await originalStart

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")?.pid).toBe(freshChild.pid)
  })

  it("does not spawn after stopAgent is called during a pending config check", async () => {
    const deferred = createDeferred<{ ok: boolean }>()
    const configCheck = vi.fn(() => deferred.promise)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
    })

    const start = manager.startAgent("slugger")
    await Promise.resolve()
    await manager.stopAgent("slugger")
    deferred.resolve({ ok: true })
    await start

    expect(configCheck).toHaveBeenCalledTimes(1)
    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
  })

  it("terminates a child spawned by a startup attempt that became stale", async () => {
    const staleChild = new MockChild()
    staleChild.kill.mockImplementation(() => {
      throw new Error("sigterm denied")
    })
    const freshChild = new MockChild()
    let manager!: DaemonProcessManager
    let restartPromise: Promise<void> | null = null
    let spawnCount = 0
    spawn.mockImplementation(() => {
      spawnCount += 1
      if (spawnCount === 1) {
        restartPromise = manager.restartAgent("slugger")
        return staleChild
      }
      return freshChild
    })
    now
      .mockReturnValueOnce(1_000)
      .mockReturnValue(3_000)

    manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: vi.fn(() => ({ ok: true })),
      startupStaleAfterMs: 1_000,
      statusWriter: () => {},
    })

    await manager.startAgent("slugger")
    await restartPromise

    expect(staleChild.kill).toHaveBeenCalledWith("SIGTERM")
    expect(spawn).toHaveBeenCalledTimes(2)
    expect(manager.getAgentSnapshot("slugger")?.pid).toBe(freshChild.pid)
  })

  it("does not spawn when stopAgent is requested after config validation but before spawn", async () => {
    now.mockReturnValue(1_000)
    let manager!: DaemonProcessManager
    const existsSync = vi.fn(() => {
      void manager.stopAgent("slugger")
      return true
    })

    manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      existsSync,
      configCheck: vi.fn(() => ({ ok: true })),
      statusWriter: () => {},
    })

    await manager.startAgent("slugger")

    expect(existsSync).toHaveBeenCalled()
    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
  })

  it("records thrown string config check failures as agent-local crashes", async () => {
    const configCheck = vi.fn().mockRejectedValue("raw config failure")

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
    })

    await manager.startAgent("slugger")

    expect(spawn).not.toHaveBeenCalled()
    const snap = manager.getAgentSnapshot("slugger")
    expect(snap?.status).toBe("crashed")
    expect(snap?.errorReason).toContain("raw config failure")
    expect(manager.getAgentSnapshot("ouroboros")?.status).toBe("stopped")
  })

  it("turns thrown config checks into per-agent crashed snapshots", async () => {
    const onSnapshotChange = vi.fn()
    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: async () => {
        throw new Error("provider vault read hung up")
      },
      statusWriter: () => {},
      onSnapshotChange,
    })

    await expect(manager.startAgent("slugger")).resolves.not.toThrow()

    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("crashed")
    expect(manager.getAgentSnapshot("slugger")?.errorReason).toContain("provider vault read hung up")
    expect(manager.getAgentSnapshot("ouroboros")?.status).toBe("stopped")
    expect(onSnapshotChange).toHaveBeenCalled()
  })

  it("leaves an agent stopped when configCheck asks to skip startup", async () => {
    const onSnapshotChange = vi.fn()
    const configCheck = vi.fn().mockReturnValue({
      ok: false,
      skip: true,
      error: "bluebubbles is enabled but not attached on this machine",
    })

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
      onSnapshotChange,
    })

    await manager.startAgent("slugger")

    expect(spawn).not.toHaveBeenCalled()
    expect(onSnapshotChange).toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")).toEqual(
      expect.objectContaining({
        status: "stopped",
        errorReason: null,
        fixHint: null,
      }),
    )
  })

  it("uses a default skip message when configCheck omits one", async () => {
    const configCheck = vi.fn().mockReturnValue({ ok: false, skip: true })

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
    })

    await manager.startAgent("slugger")

    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
  })

  it("clears errorReason and fixHint when a later configCheck passes (recovery)", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const configCheck = vi.fn()
      .mockReturnValueOnce({ ok: false, error: "broken", fix: "fix it" })
      .mockReturnValueOnce({ ok: true })

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck,
      statusWriter: () => {},
    })

    await manager.startAgent("slugger")
    expect(manager.getAgentSnapshot("slugger")?.errorReason).toBe("broken")

    await manager.startAgent("slugger")
    expect(manager.getAgentSnapshot("slugger")?.errorReason).toBeNull()
    expect(manager.getAgentSnapshot("slugger")?.fixHint).toBeNull()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
  })

  it("notifies onSnapshotChange after stopAgent", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const onSnapshotChange = vi.fn()

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      onSnapshotChange,
    })

    await manager.startAgent("slugger")
    onSnapshotChange.mockClear()
    await manager.stopAgent("slugger")

    expect(onSnapshotChange).toHaveBeenCalled()
    const lastCall = onSnapshotChange.mock.calls[onSnapshotChange.mock.calls.length - 1]
    expect(lastCall?.[0].name).toBe("slugger")
    expect(lastCall?.[0].status).toBe("stopped")
  })

  it("swallows errors from onSnapshotChange so they don't break lifecycle code", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const onSnapshotChange = vi.fn().mockImplementation(() => {
      throw new Error("observer exploded")
    })

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      onSnapshotChange,
    })

    await expect(manager.startAgent("slugger")).resolves.not.toThrow()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
  })

  it("restarts crashed agents with exponential backoff", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      initialBackoffMs: 250,
      maxBackoffMs: 2_000,
    })

    await manager.startAgent("slugger")
    first.emit("exit", 1, null)

    expect(timers[0]?.delay).toBe(250)

    timers[0]?.cb()
    expect(spawn).toHaveBeenCalledTimes(2)
  })

  it("stops restarting after max restarts per hour (cooldown recovery scheduled)", async () => {
    const first = new MockChild()
    spawn.mockReturnValue(first)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 0,
    })

    await manager.startAgent("slugger")
    first.emit("exit", 1, null)

    expect(manager.getAgentSnapshot("slugger")?.status).toBe("crashed")
    // No immediate restart timer, but cooldown recovery is scheduled (default 5min)
    expect(timers.every((t) => t.delay >= 5 * 60 * 1_000)).toBe(true)
  })

  it("supports explicit stop and restart", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    await manager.restartAgent("slugger")

    expect(first.kill).toHaveBeenCalledWith("SIGTERM")
    expect(spawn).toHaveBeenCalledTimes(2)

    await manager.stopAgent("slugger")
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
  })

  it("does not spawn a replacement until the old worker has exited", async () => {
    const first = new MockChild()
    first.pid = 111
    first.kill.mockImplementation(() => {
      first.connected = false
      return true
    })
    const second = new MockChild()
    second.pid = 222
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    const restart = manager.restartAgent("slugger")
    await Promise.resolve()

    expect(first.kill).toHaveBeenCalledWith("SIGTERM")
    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: 111,
    }))

    first.emit("exit", 0, "SIGTERM")
    await restart

    expect(spawn).toHaveBeenCalledTimes(2)
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: 222,
    }))
  })

  it("does not respawn a non-autostart worker after an unexpected crash exit", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValueOnce(1_000).mockReturnValue(2_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("ouroboros")
    child.emit("exit", 1, null)

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(timers).toHaveLength(0)
    expect(manager.getAgentSnapshot("ouroboros")).toEqual(expect.objectContaining({
      autoStart: false,
      status: "stopped",
      pid: null,
      lastExitCode: 1,
      lastSignal: null,
      restartCount: 0,
    }))
  })

  it("respawns an autostart worker after an unsolicited clean exit", async () => {
    const first = new MockChild()
    const replacement = new MockChild()
    replacement.pid = 222
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(replacement)
    now.mockReturnValueOnce(1_000).mockReturnValue(10_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      initialBackoffMs: 100,
    })

    await manager.startAgent("slugger")
    first.emit("exit", 0, null)

    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      autoStart: true,
      status: "starting",
      pid: null,
      lastExitCode: 0,
      lastSignal: null,
      restartCount: 1,
    }))
    expect(timers).toEqual([expect.objectContaining({ delay: 100 })])

    timers[0]?.cb()
    await vi.waitFor(() => expect(spawn).toHaveBeenCalledTimes(2))
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: 222,
    }))
  })

  it("waits out the cooldown after repeated clean exits, with truthful unexpected-exit diagnostics", async () => {
    const children = [new MockChild(), new MockChild(), new MockChild()]
    spawn.mockImplementation(() => children.shift()!)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      initialBackoffMs: 10,
      maxRestartsPerHour: 2,
    })

    await manager.startAgent("slugger")
    for (let index = 0; index < 3; index += 1) {
      const activeChild = index === 0 ? spawn.mock.results[0]?.value as MockChild : spawn.mock.results[index]?.value as MockChild
      activeChild.emit("exit", 0, null)
      if (index < 2) timers[index]?.cb()
    }

    const snapshot = manager.getAgentSnapshot("slugger")
    expect(snapshot).toEqual(expect.objectContaining({
      status: "crashed",
      lastCrashAt: null,
    }))
    expect(snapshot?.errorReason).toContain("unexpected-exit restart limit (2/hr)")
    expect(snapshot?.errorReason).not.toMatch(/missing credentials|bad provider|agent crashed/)
    expect(snapshot?.fixHint).toContain("Inspect daemon logs")
    expect(spawn).toHaveBeenCalledTimes(3)
  })

  it("cancels a pending clean-exit respawn on explicit stop", async () => {
    const first = new MockChild()
    spawn.mockReturnValue(first)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })

    await manager.startAgent("slugger")
    first.emit("exit", 0, null)
    await manager.stopAgent("slugger")

    expect(clearTimeoutFn).toHaveBeenCalledWith(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
    expect(spawn).toHaveBeenCalledTimes(1)
  })

  it("cancels a pending clean-exit respawn on stopAll and fences its stale callback", async () => {
    const first = new MockChild()
    spawn.mockReturnValue(first)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })

    await manager.startAgent("slugger")
    first.emit("exit", 0, null)
    await manager.stopAll()
    timers[0]?.cb()
    await Promise.resolve()

    expect(clearTimeoutFn).toHaveBeenCalledWith(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
    expect(spawn).toHaveBeenCalledTimes(1)
  })

  it("cancels a pending clean-exit respawn on manual restart without double-spawning", async () => {
    const first = new MockChild()
    const replacement = new MockChild()
    replacement.pid = 222
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(replacement)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })

    await manager.startAgent("slugger")
    first.emit("exit", 0, null)
    await manager.restartAgent("slugger")
    timers[0]?.cb()
    await Promise.resolve()

    expect(clearTimeoutFn).toHaveBeenCalledWith(1)
    expect(spawn).toHaveBeenCalledTimes(2)
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({ status: "running", pid: 222 }))
  })

  it("does not respawn a non-autostart worker after an external signal", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValueOnce(1_000).mockReturnValue(2_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("ouroboros")
    child.emit("exit", null, "SIGTERM")

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(timers).toHaveLength(0)
    expect(manager.getAgentSnapshot("ouroboros")).toEqual(expect.objectContaining({
      autoStart: false,
      status: "stopped",
      pid: null,
      lastExitCode: null,
      lastSignal: "SIGTERM",
      restartCount: 0,
    }))
  })

  it("ignores repeated stale exits after a drained child was replaced", async () => {
    const first = new MockChild()
    first.pid = 111
    first.kill.mockImplementation(() => {
      first.connected = false
      return true
    })
    const second = new MockChild()
    second.pid = 222
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    const restart = manager.restartAgent("slugger")
    await Promise.resolve()

    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: 111,
    }))

    first.emit("exit", null, "SIGTERM")
    await restart

    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: 222,
    }))

    first.emit("exit", null, "SIGTERM")

    timers[0]?.cb()

    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: 222,
      errorReason: null,
    }))
    expect(timers).toHaveLength(1)
    expect(clearTimeoutFn).toHaveBeenCalledWith(1)
  })

  it("lists snapshots and stops all managed agents", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    expect(manager.listAgentSnapshots().map((snapshot) => snapshot.name)).toEqual(["slugger", "ouroboros"])
    expect(manager.listAgentSnapshots().map((snapshot) => [snapshot.name, snapshot.autoStart])).toEqual([
      ["slugger", true],
      ["ouroboros", false],
    ])

    await manager.stopAll()
    expect(child.kill).toHaveBeenCalledWith("SIGTERM")
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
  })

  it("signals every managed worker before reporting a timed-out stopAll drain", async () => {
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation(() => {
      hung.connected = false
      return true
    })
    const drained = new MockChild()
    drained.pid = 222
    spawn.mockReturnValueOnce(hung).mockReturnValueOnce(drained)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      stopTimeoutMs: 25,
    })

    await manager.startAgent("slugger")
    await manager.startAgent("ouroboros")
    const stopping = manager.stopAll()
    const stopError = stopping.catch((error: unknown) => error)
    await Promise.resolve()

    expect(hung.kill).toHaveBeenCalledWith("SIGTERM")
    expect(drained.kill).toHaveBeenCalledWith("SIGTERM")
    expect(manager.getAgentSnapshot("ouroboros")?.status).toBe("stopped")

    expect(timers).toHaveLength(1)
    timers[0]?.cb()
    // Past the stop timeout it is sent SIGKILL, and given the kill timeout to exit.
    expect(hung.kill).toHaveBeenLastCalledWith("SIGKILL")
    expect(timers[1]?.delay).toBe(2_000)
    timers[1]?.cb()
    await expect(stopError).resolves.toEqual(expect.objectContaining({
      message: expect.stringContaining("failed to stop 1 managed worker(s)"),
    }))

    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: 111,
      errorReason: expect.stringContaining("replacement was not started"),
    }))
  })

  it("does not let an in-flight restart install a replacement after stopAll begins", async () => {
    const first = new MockChild()
    first.pid = 111
    first.kill.mockImplementation(() => {
      first.connected = false
      return true
    })
    const replacement = new MockChild()
    replacement.pid = 222
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(replacement)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    const restarting = manager.restartAgent("slugger")
    await Promise.resolve()
    const stopping = manager.stopAll()
    await Promise.resolve()

    expect(spawn).toHaveBeenCalledTimes(1)
    first.emit("exit", 0, "SIGTERM")
    await Promise.all([restarting, stopping])

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "stopped",
      pid: null,
    }))
  })

  it("keeps direct starts and restarts fenced after terminal stopAll", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    await manager.stopAll()
    await manager.startAgent("slugger")
    await manager.restartAgent("slugger")

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "stopped",
      pid: null,
    }))
  })

  it("resets restart delay after a stable unsolicited clean exit", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(0)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      initialBackoffMs: 100,
      maxBackoffMs: 1_000,
      stabilityThresholdMs: 10,
    })

    await manager.startAgent("slugger")
    first.emit("exit", 1, null)
    expect(manager.getAgentSnapshot("slugger")?.backoffMs).toBe(200)

    now.mockReturnValue(20)
    timers[0]?.cb()
    now.mockReturnValue(40)
    second.emit("exit", 0, null)

    expect(manager.getAgentSnapshot("slugger")?.status).toBe("starting")
    expect(timers.at(-1)?.delay).toBe(100)
    expect(manager.getAgentSnapshot("slugger")?.backoffMs).toBe(200)
  })

  it("keeps the worker tracked when stopAgent cannot send SIGTERM", async () => {
    const child = new MockChild()
    child.kill.mockImplementation(() => {
      throw new Error("kill-failed")
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    await expect(manager.stopAgent("slugger")).rejects.toThrow("failed to send SIGTERM")

    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: child.pid,
      errorReason: expect.stringContaining("worker remains tracked"),
    }))
    expect(timers).toHaveLength(0)
  })

  it("does not replace a worker when SIGTERM is rejected", async () => {
    const child = new MockChild()
    child.pid = undefined as unknown as number
    child.kill.mockReturnValue(false)
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    await expect(manager.restartAgent("slugger")).rejects.toThrow("rejected SIGTERM")

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: null,
      fixHint: expect.stringContaining("PID unknown"),
    }))
    expect(timers).toHaveLength(0)
  })

  it("times out a stop without overlapping workers and clears the failure after a late exit", async () => {
    const child = new MockChild()
    child.pid = 111
    child.kill.mockImplementation(() => {
      child.connected = false
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      stopTimeoutMs: 25,
    })

    await manager.startAgent("slugger")
    const restart = manager.restartAgent("slugger")
    const rejection = expect(restart).rejects.toThrow("did not exit within 25ms")
    await Promise.resolve()

    expect(timers).toHaveLength(1)
    expect(timers[0]?.delay).toBe(25)
    timers[0]?.cb()
    expect(child.kill).toHaveBeenLastCalledWith("SIGKILL")
    timers[1]?.cb()
    await rejection

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "running",
      pid: 111,
      errorReason: expect.stringContaining("replacement was not started"),
      fixHint: expect.stringContaining("retry only after"),
    }))

    child.emit("exit", 0, "SIGTERM")
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
      status: "stopped",
      pid: null,
      errorReason: null,
      fixHint: null,
    }))
  })

  it.each([
    ["refuses", () => false],
    ["throws on", () => { throw new Error("EPERM") }],
  ])("reports the stop as failed at once when the worker %s SIGKILL", async (_label, onKill) => {
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation((signal?: string) => (signal === "SIGKILL" ? onKill() : true))
    spawn.mockReturnValue(hung)
    now.mockReturnValue(1_000)
    const nerves = await import("../../../nerves/runtime")
    const spy = vi.spyOn(nerves, "emitNervesEvent")
    try {
      const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25 })
      await manager.startAgent("slugger")
      const stop = manager.stopAgent("slugger")
      const rejection = expect(stop).rejects.toThrow("SIGKILL could not be sent")
      await Promise.resolve()
      timers[0]?.cb()
      await rejection
      expect(timers).toHaveLength(1)
      expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({ status: "running", pid: 111 }))
      expect(spy).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.agent_stop_escalated",
        message: "managed agent ignored SIGTERM past the stop timeout; SIGKILL could not be sent",
        meta: expect.objectContaining({ killAccepted: false }),
      }))
      expect(spy).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.agent_stop_timeout",
        meta: expect.not.objectContaining({ killTimeoutMs: expect.anything() }),
      }))
    } finally {
      spy.mockRestore()
    }
  })

  it("kills what a worker that ignored SIGTERM started, so none of it outlives the worker", async () => {
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation((signal?: string) => {
      if (signal === "SIGKILL") hung.emit("exit", null, "SIGKILL")
      return true
    })
    spawn.mockReturnValue(hung)
    now.mockReturnValue(1_000)
    // The worker started sync's git detached (200, with ssh 201 in its group) and a helper (300) in the daemon's group.
    const listProcesses = vi.fn(() => [
      { pid: 100, ppid: 1, pgid: 100 },
      { pid: 111, ppid: 100, pgid: 100 },
      { pid: 200, ppid: 111, pgid: 200 },
      { pid: 201, ppid: 200, pgid: 200 },
      { pid: 300, ppid: 111, pgid: 100 },
      { pid: 400, ppid: 1, pgid: 400 },
    ])
    const killProcess = vi.fn()
    const nerves = await import("../../../nerves/runtime")
    const events = vi.spyOn(nerves, "emitNervesEvent")
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25, listProcesses, killProcess })
    await manager.startAgent("slugger")
    const stop = manager.stopAgent("slugger")
    await Promise.resolve()
    expect(listProcesses).not.toHaveBeenCalled()
    timers[0]?.cb()
    let stopped = false
    void stop.then(() => { stopped = true })
    await new Promise((resolve) => setImmediate(resolve))

    // SIGTERM first, so a child that relays signals (sudo, to the ssh it runs) can pass it on; SIGKILL after a grace.
    expect(hung.kill).toHaveBeenLastCalledWith("SIGKILL")
    expect(killProcess.mock.calls).toEqual([[-200, "SIGTERM"], [300, "SIGTERM"]])
    expect(events).toHaveBeenCalledWith(expect.objectContaining({ event: "daemon.agent_stop_reaped_children", meta: expect.objectContaining({ pid: 111, groups: 1, processes: 1 }) }))
    // The stop is not over until the SIGKILL pass has run, so a daemon exiting or a replacement starting can't race it.
    expect(stopped).toBe(false)
    const grace = timers.find((timer) => timer.delay === 1_000)
    expect(grace).toBeDefined()
    grace!.cb()
    await stop
    expect(killProcess.mock.calls.slice(2)).toEqual([[-200, "SIGKILL"], [300, "SIGKILL"]])
    // The table is read again before SIGKILL, so only what is still the worker's is signalled.
    expect(listProcesses).toHaveBeenCalledTimes(2)
    events.mockRestore()
  })

  it("sends the grace SIGKILL only to what is still the worker's when the table is read again", async () => {
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation((signal?: string) => {
      if (signal === "SIGKILL") hung.emit("exit", null, "SIGKILL")
      return true
    })
    spawn.mockReturnValue(hung)
    now.mockReturnValue(1_000)
    const before = [
      { pid: 111, ppid: 100, pgid: 100 },
      { pid: 200, ppid: 111, pgid: 200 },
      { pid: 300, ppid: 111, pgid: 100 },
    ]
    // After SIGTERM both exited, and the system handed 300 to an unrelated process.
    const after = [{ pid: 300, ppid: 1, pgid: 300 }]
    const listProcesses = vi.fn().mockReturnValueOnce(before).mockReturnValueOnce(after)
    const killProcess = vi.fn()
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25, listProcesses, killProcess })
    await manager.startAgent("slugger")
    const stop = manager.stopAgent("slugger")
    await Promise.resolve()
    timers[0]?.cb()
    timers.find((timer) => timer.delay === 1_000)!.cb()
    await stop

    expect(killProcess.mock.calls).toEqual([[-200, "SIGTERM"], [300, "SIGTERM"]])
  })

  it("does not signal real processes for workers a test spawned, unless told to", async () => {
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation((signal?: string) => {
      if (signal === "SIGKILL") hung.emit("exit", null, "SIGKILL")
      return true
    })
    spawn.mockReturnValue(hung)
    now.mockReturnValue(1_000)
    const realKill = vi.spyOn(process, "kill")
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25, reapGraceMs: 50, listProcesses: () => [{ pid: 111, ppid: 100, pgid: 100 }, { pid: 2_000_000, ppid: 111, pgid: 100 }] })
    await manager.startAgent("slugger")
    const stop = manager.stopAgent("slugger")
    await Promise.resolve()
    timers[0]?.cb()
    timers.find((timer) => timer.delay === 50)!.cb()
    await stop
    expect(realKill).not.toHaveBeenCalled()
    realKill.mockRestore()
  })

  it("reads no process table for a worker whose pid is unknown", async () => {
    const hung = new MockChild()
    ;(hung as { pid?: number }).pid = undefined
    hung.kill.mockImplementation((signal?: string) => {
      if (signal === "SIGKILL") hung.emit("exit", null, "SIGKILL")
      return true
    })
    spawn.mockReturnValue(hung)
    now.mockReturnValue(1_000)
    const listProcesses = vi.fn(() => [])
    const killProcess = vi.fn()
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25, listProcesses, killProcess })
    await manager.startAgent("slugger")
    const stop = manager.stopAgent("slugger")
    await Promise.resolve()
    timers[0]?.cb()
    await stop
    expect(hung.kill).toHaveBeenLastCalledWith("SIGKILL")
    expect(listProcesses).not.toHaveBeenCalled()
    expect(killProcess).not.toHaveBeenCalled()
  })

  it("leaves a worker's children alone when SIGKILL could not be sent to it", async () => {
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation((signal?: string) => signal !== "SIGKILL")
    spawn.mockReturnValue(hung)
    now.mockReturnValue(1_000)
    const killProcess = vi.fn()
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25, listProcesses: () => [{ pid: 111, ppid: 100, pgid: 100 }, { pid: 200, ppid: 111, pgid: 200 }], killProcess })
    await manager.startAgent("slugger")
    const stop = manager.stopAgent("slugger").catch((error: unknown) => error)
    await Promise.resolve()
    timers[0]?.cb()
    await expect(stop).resolves.toEqual(expect.objectContaining({ message: expect.stringContaining("SIGKILL could not be sent") }))
    expect(killProcess).not.toHaveBeenCalled()
  })

  it("counts a worker that exits a moment after SIGKILL as stopped", async () => {
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation(() => true)
    spawn.mockReturnValue(hung)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25, killTimeoutMs: 500 })
    await manager.startAgent("slugger")
    const stop = manager.stopAgent("slugger")
    await Promise.resolve()
    timers[0]?.cb()
    expect(hung.kill).toHaveBeenLastCalledWith("SIGKILL")
    expect(timers[1]?.delay).toBe(500)
    hung.emit("exit", null, "SIGKILL")
    await stop
    // The kill timeout firing after the exit changes nothing.
    timers[1]?.cb()
    expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({ status: "stopped", pid: null, errorReason: null }))
  })

  it("counts a worker as stopped when its exit is seen in the same moment the kill timeout fires", async () => {
    // A busy daemon runs its due timers before it notices a child's exit, so the kill timeout can fire first even
    // though the worker died at once. The stop waits for the exit already queued before calling itself failed.
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation(() => true)
    spawn.mockReturnValue(hung)
    now.mockReturnValue(1_000)
    const nerves = await import("../../../nerves/runtime")
    const spy = vi.spyOn(nerves, "emitNervesEvent")
    try {
      const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25 })
      await manager.startAgent("slugger")
      const stop = manager.stopAgent("slugger")
      await Promise.resolve()
      timers[0]?.cb()
      timers[1]?.cb()
      hung.emit("exit", null, "SIGKILL")
      await expect(stop).resolves.toBeUndefined()
      expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({ status: "stopped", pid: null, errorReason: null }))
      expect(spy).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.agent_stop_escalated",
        message: "managed agent ignored SIGTERM past the stop timeout; sent SIGKILL",
        meta: expect.objectContaining({ killAccepted: true }),
      }))
      expect(spy).not.toHaveBeenCalledWith(expect.objectContaining({ event: "daemon.agent_stop_timeout" }))
    } finally {
      spy.mockRestore()
    }
  })

  it("kills a worker that ignores SIGTERM once the stop timeout passes, and then starts its replacement", async () => {
    const hung = new MockChild()
    hung.pid = 111
    hung.kill.mockImplementation((signal?: string) => {
      // Like a sense stuck in a turn: SIGTERM does nothing, SIGKILL ends it.
      if (signal === "SIGKILL") {
        hung.connected = false
        hung.emit("exit", null, "SIGKILL")
      }
      return true
    })
    const replacement = new MockChild()
    replacement.pid = 222
    spawn.mockReturnValueOnce(hung).mockReturnValueOnce(replacement)
    now.mockReturnValue(1_000)
    const events: string[] = []
    const nerves = await import("../../../nerves/runtime")
    const spy = vi.spyOn(nerves, "emitNervesEvent").mockImplementation((event) => { events.push(event.event) })

    try {
      const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, stopTimeoutMs: 25 })
      await manager.startAgent("slugger")
      const restart = manager.restartAgent("slugger")
      await Promise.resolve()

      expect(hung.kill).toHaveBeenCalledWith("SIGTERM")
      expect(timers[0]?.delay).toBe(25)
      timers[0]?.cb()
      expect(hung.kill).toHaveBeenLastCalledWith("SIGKILL")
      await restart

      expect(events).toContain("daemon.agent_stop_escalated")
      expect(spawn).toHaveBeenCalledTimes(2)
      expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({ status: "running", pid: 222, errorReason: null }))
    } finally {
      spy.mockRestore()
    }
  })

  it("clears scheduled restart timers before manual restarts", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      initialBackoffMs: 30,
      maxBackoffMs: 30,
    })

    await manager.startAgent("slugger")
    first.emit("exit", 1, null)
    await manager.startAgent("slugger")

    expect(clearTimeoutFn).toHaveBeenCalled()
    expect(spawn).toHaveBeenCalledTimes(2)
  })

  it("throws for unknown managed agents", async () => {
    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await expect(manager.startAgent("ghost")).rejects.toThrow("Unknown managed agent 'ghost'.")
  })

  it("resets cooldown, crash, and respawn-loop state for operator sense revive", () => {
    const cooldownTimer = { kind: "cooldown" }
    const restartTimer = { kind: "restart" }
    const senseAgents: DaemonManagedAgent[] = [
      { name: "slugger", entry: "heart/agent-entry.js", channel: "cli", autoStart: false },
      { name: "slugger:bluebubbles", entry: "heart/sense-entry.js", channel: "bluebubbles", autoStart: false },
    ]
    const manager = new DaemonProcessManager({
      agents: senseAgents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })
    const states = (manager as unknown as { agents: Map<string, AgentRuntimeStateForTest> }).agents
    const state = states.get("slugger:bluebubbles")
    if (!state) throw new Error("missing bluebubbles state")
    state.crashTimestamps = [1_000, 2_000]
    state.respawnLoopTripped = true
    state.restartTimer = restartTimer
    state.cooldownTimer = cooldownTimer
    state.orchestratedRestartTimestamps = [3_000, 4_000]
    state.snapshot.errorReason = "respawn loop detected: refusing further restarts"
    state.snapshot.fixHint = "investigate the root cause then run `ouro up` to resume"

    manager.resetAgentFailureState("slugger:bluebubbles")

    expect(clearTimeoutFn).toHaveBeenCalledWith(cooldownTimer)
    expect(clearTimeoutFn).toHaveBeenCalledWith(restartTimer)
    expect(state.crashTimestamps).toEqual([])
    expect(state.respawnLoopTripped).toBe(false)
    expect(state.restartTimer).toBeNull()
    expect(state.cooldownTimer).toBeNull()
    expect(state.orchestratedRestartTimestamps).toEqual([])
    expect(manager.getAgentSnapshot("slugger:bluebubbles")?.errorReason).toBeNull()
    expect(manager.getAgentSnapshot("slugger:bluebubbles")?.fixHint).toBeNull()
  })

  it("does not spawn again when startAgent is called while already running", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    await manager.startAgent("slugger")

    expect(spawn).toHaveBeenCalledTimes(1)
  })

  it("passes custom env to spawned process and normalizes missing pid to null", async () => {
    const pidlessChild = new MockChild()
    ;(pidlessChild as any).pid = undefined
    spawn.mockReturnValue(pidlessChild)
    now.mockReturnValue(1_000)

    const envAgents: DaemonManagedAgent[] = [
      { name: "slugger", entry: "heart/agent-entry.js", channel: "cli", autoStart: true, env: { TEST_FLAG: "1" } },
    ]

    const manager = new DaemonProcessManager({
      agents: envAgents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")

    expect(spawn).toHaveBeenCalledWith(
      "node",
      [expect.stringContaining("heart/agent-entry.js"), "--agent", "slugger"],
      expect.objectContaining({
        env: expect.objectContaining({ TEST_FLAG: "1" }),
      }),
    )
    expect(manager.getAgentSnapshot("slugger")?.pid).toBeNull()
  })

  it("passes agentArg through to spawned sense processes", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents: [
        {
          name: "slugger:bluebubbles",
          agentArg: "slugger",
          entry: "senses/bluebubbles/entry.js",
          channel: "bluebubbles",
          autoStart: true,
        },
      ],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger:bluebubbles")
    child.emit("exit", 1, null)
    await manager.stopAgent("slugger:bluebubbles")

    expect(spawn).toHaveBeenCalledWith(
      "node",
      [expect.stringContaining("senses/bluebubbles/entry.js"), "--agent", "slugger"],
      expect.objectContaining({ stdio: ["ignore", "ignore", "ignore", "ipc"] }),
    )
    expect(now).toHaveBeenCalled()
    expect(setTimeoutFn).toHaveBeenCalled()
    expect(clearTimeoutFn).toHaveBeenCalled()
  })

  it("uses dynamic managed-agent args at spawn time", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    let currentArgs = ["--port", "19991"]
    const manager = new DaemonProcessManager({
      agents: [
        {
          name: "slugger:a2a",
          agentArg: "slugger",
          entry: "senses/a2a-entry.js",
          channel: "a2a",
          autoStart: true,
          args: ["--port", "stale"],
          getArgs: () => currentArgs,
        },
      ],
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })
    currentArgs = ["--port", "20001", "--path", "/fresh-a2a"]

    await manager.startAgent("slugger:a2a")

    expect(spawn).toHaveBeenCalledWith(
      "node",
      [expect.stringContaining("senses/a2a-entry.js"), "--agent", "slugger", "--port", "20001", "--path", "/fresh-a2a"],
      expect.objectContaining({ stdio: ["ignore", "ignore", "ignore", "ipc"] }),
    )
  })

  it("uses default spawn, clock, and timer helpers when none are injected", async () => {
    vi.resetModules()
    const spawnedChild = new MockChild()
    const defaultSpawn = vi.fn(() => spawnedChild)
    const dateNowSpy = vi.spyOn(Date, "now").mockReturnValue(1_000)
    const setTimeoutSpy = vi.spyOn(globalThis, "setTimeout").mockImplementation((((cb: () => void) => {
      timers.push({ delay: 123, cb })
      return 99
    }) as unknown) as typeof setTimeout)
    const clearTimeoutSpy = vi.spyOn(globalThis, "clearTimeout").mockImplementation((() => undefined) as typeof clearTimeout)

    vi.doMock("child_process", () => ({
      spawn: defaultSpawn,
    }))

    const { DaemonProcessManager: DefaultedProcessManager } = await import("../../../heart/daemon/process-manager")
    const manager = new DefaultedProcessManager({
      agents,
      initialBackoffMs: 123,
      maxBackoffMs: 123,
    })

    await manager.startAgent("slugger")
    spawnedChild.emit("exit", 1, null)
    await manager.startAgent("slugger")

    expect(defaultSpawn).toHaveBeenCalledWith(
      "node",
      [expect.stringContaining("heart/agent-entry.js"), "--agent", "slugger"],
      expect.objectContaining({ cwd: expect.any(String) }),
    )
    expect(dateNowSpy).toHaveBeenCalled()
    expect(setTimeoutSpy).toHaveBeenCalled()
    expect(clearTimeoutSpy).toHaveBeenCalledWith(99)
  })

  it("keeps increased restart delay after short unsolicited clean exits and handles null startedAt", async () => {
    const first = new MockChild()
    const second = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
    now.mockReturnValue(0)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      initialBackoffMs: 100,
      maxBackoffMs: 1_000,
      stabilityThresholdMs: 10,
    })

    await manager.startAgent("slugger")
    first.emit("exit", 1, null)
    expect(manager.getAgentSnapshot("slugger")?.backoffMs).toBe(200)

    timers[0]?.cb()
    const snapshot = manager.getAgentSnapshot("slugger")
    if (!snapshot) throw new Error("missing slugger snapshot")
    snapshot.startedAt = null
    now.mockReturnValue(3)
    second.emit("exit", 0, null)

    expect(manager.getAgentSnapshot("slugger")?.status).toBe("starting")
    expect(timers.at(-1)?.delay).toBe(200)
    expect(manager.getAgentSnapshot("slugger")?.backoffMs).toBe(400)
  })

  it("spawns agents with ipc stdio channel", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")

    expect(spawn).toHaveBeenCalledWith(
      "node",
      expect.any(Array),
      expect.objectContaining({
        stdio: ["ignore", "ignore", "ignore", "ipc"],
      }),
    )
  })

  it("sends IPC message to running agent via sendToAgent", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    manager.sendToAgent("slugger", { type: "heartbeat" })

    expect(child.send).toHaveBeenCalledWith({ type: "heartbeat" })
  })

  it("queues IPC messages sent while startup is still in flight", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const gate = createDeferred<{ ok: boolean }>()

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: () => gate.promise,
    })

    const start = manager.startAgent("slugger")
    await Promise.resolve()

    manager.sendToAgent("slugger", { type: "message" })
    expect(child.send).not.toHaveBeenCalled()

    gate.resolve({ ok: true })
    await start

    expect(child.send).toHaveBeenCalledWith({ type: "message" })
  })

  it("caps IPC messages queued during startup to the newest pending items", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const gate = createDeferred<{ ok: boolean }>()

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: () => gate.promise,
    })

    const start = manager.startAgent("slugger")
    await Promise.resolve()

    for (let seq = 0; seq < 22; seq += 1) {
      manager.sendToAgent("slugger", { type: "message", seq })
    }

    gate.resolve({ ok: true })
    await start

    expect(child.send).toHaveBeenCalledTimes(20)
    expect(child.send).not.toHaveBeenCalledWith({ type: "message", seq: 0 })
    expect(child.send).not.toHaveBeenCalledWith({ type: "message", seq: 1 })
    expect(child.send).toHaveBeenNthCalledWith(1, { type: "message", seq: 2 })
  })

  it("continues startup when flushing a queued IPC message throws", async () => {
    const child = new MockChild()
    child.send.mockImplementationOnce(() => { throw new Error("flush-failed") })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const gate = createDeferred<{ ok: boolean }>()

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: () => gate.promise,
    })

    const start = manager.startAgent("slugger")
    await Promise.resolve()

    manager.sendToAgent("slugger", { type: "message" })
    gate.resolve({ ok: true })
    await start

    expect(child.send).toHaveBeenCalledWith({ type: "message" })
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
  })

  it("formats non-Error queued IPC flush failures without aborting startup", async () => {
    const child = new MockChild()
    child.send.mockImplementationOnce(() => { throw "raw-flush-failed" })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const gate = createDeferred<{ ok: boolean }>()

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: () => gate.promise,
    })

    const start = manager.startAgent("slugger")
    await Promise.resolve()

    manager.sendToAgent("slugger", { type: "message" })
    gate.resolve({ ok: true })
    await start

    expect(child.send).toHaveBeenCalledWith({ type: "message" })
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
  })

  it("sendToAgent swallows errors when agent has no process", async () => {
    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    expect(() => manager.sendToAgent("slugger", { type: "heartbeat" })).not.toThrow()
  })

  it("sendToAgent swallows errors when child.send throws", async () => {
    const child = new MockChild()
    child.send.mockImplementation(() => { throw new Error("send-failed") })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    expect(() => manager.sendToAgent("slugger", { type: "poke" })).not.toThrow()
  })

  it("resolves acknowledged dispatch only from the current child exact result", async () => {
    const child = new MockChild()
    child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(null)
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")

    const dispatch = manager.dispatchToAgent("slugger", { type: "message" }, { timeoutMs: 480_000 })
    const message = child.send.mock.calls.at(-1)?.[0] as { dispatchId: string }
    let settled = false
    void dispatch.then(() => { settled = true })
    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: "other", ok: true })
    await Promise.resolve()
    expect(settled).toBe(false)

    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: message.dispatchId, ok: true })
    await expect(dispatch).resolves.toBeUndefined()
    expect(clearTimeoutFn).toHaveBeenCalled()
  })

  it("times out, cancels, and fences a late acknowledged dispatch result", async () => {
    const child = new MockChild()
    child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(null)
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")

    const dispatch = manager.dispatchToAgent("slugger", { type: "message" }, { timeoutMs: 100 })
    const message = child.send.mock.calls.at(-1)?.[0] as { dispatchId: string }
    expect(timers.at(-1)?.delay).toBe(100)
    timers.at(-1)?.cb()

    await expect(dispatch).rejects.toThrow(/timed out/u)
    expect(child.send).toHaveBeenCalledWith({ type: "ouro.privateRuntimeDispatchCancel", dispatchId: message.dispatchId })
    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: message.dispatchId, ok: true })
    await Promise.resolve()
  })

  it("ignores malformed, stale, and already-settled acknowledged dispatch signals", async () => {
    const staleChild = new MockChild()
    const currentChild = new MockChild()
    let sendCallback: ((error: Error | null) => void) | undefined
    currentChild.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      sendCallback = callback
      return true
    })
    spawn.mockReturnValueOnce(staleChild).mockReturnValueOnce(currentChild)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")
    await manager.restartAgent("slugger")

    staleChild.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: "stale", ok: true })
    currentChild.emit("message", null)
    currentChild.emit("message", {})

    const dispatch = manager.dispatchToAgent("slugger", { type: "message" })
    const message = currentChild.send.mock.calls.at(-1)?.[0] as { dispatchId: string }
    currentChild.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: message.dispatchId, ok: false, error: "   " })
    await expect(dispatch).rejects.toThrow("private-runtime dispatch failed")

    sendCallback?.(new Error("late IPC callback"))
  })

  it("tells whoever waited for a timed-out dispatch when its turn is over", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")
    const timedOut = async () => {
      const dispatch = manager.dispatchToAgent("slugger", { type: "habit" }, { timeoutMs: 10 }).catch((error) => error)
      const { dispatchId } = child.send.mock.calls.at(-1)?.[0] as { dispatchId: string }
      timers.at(-1)?.cb()
      const error = await dispatch
      expect(error).toBeInstanceOf(PrivateRuntimeDispatchTimeoutError)
      return { dispatchId, over: (error as PrivateRuntimeDispatchTimeoutError).over }
    }
    const [well, cancelled, lost] = [await timedOut(), await timedOut(), await timedOut()]
    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: well.dispatchId, ok: true })
    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: cancelled.dispatchId, ok: false, error: "cancelled" })
    await expect(well.over).resolves.toBe(true)
    await expect(cancelled.over).resolves.toBe(false)
    child.emit("exit", 1, null)
    await expect(lost.over).resolves.toBe(false)
  })

  it("drops a timed-out startup dispatch when startup eventually succeeds", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const gate = createDeferred<{ ok: boolean }>()
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, configCheck: () => gate.promise })
    const start = manager.startAgent("slugger")
    await Promise.resolve()

    const dispatch = manager.dispatchToAgent("slugger", { type: "message" }, { timeoutMs: 10 })
    const dispatchResult = dispatch.catch((error) => error)
    const timeout = timers.at(-1)?.cb
    timeout?.()
    timeout?.()
    await expect(dispatchResult).resolves.toEqual(expect.objectContaining({ message: "Private-runtime dispatch timed out after 10ms." }))

    gate.resolve({ ok: true })
    await start
    expect(child.send).not.toHaveBeenCalledWith(expect.objectContaining({ type: "message" }), expect.any(Function))
  })

  it("handles both acknowledged and fire-and-forget startup queue eviction", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const firstGate = createDeferred<{ ok: boolean }>()
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, configCheck: () => firstGate.promise })
    const firstStart = manager.startAgent("slugger")
    await Promise.resolve()

    const evictedDispatch = manager.dispatchToAgent("slugger", { type: "message" })
    for (let index = 0; index < 19; index += 1) manager.sendToAgent("slugger", { type: "poke", index })
    manager.sendToAgent("slugger", { type: "poke", index: 19 })
    await expect(evictedDispatch).rejects.toThrow(/queue evicted/u)

    firstGate.resolve({ ok: false })
    await firstStart

    const secondGate = createDeferred<{ ok: boolean }>()
    const secondManager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, configCheck: () => secondGate.promise })
    const secondStart = secondManager.startAgent("slugger")
    await Promise.resolve()
    for (let index = 0; index < 20; index += 1) secondManager.sendToAgent("slugger", { type: "poke", index })
    const retainedDispatch = secondManager.dispatchToAgent("slugger", { type: "message" })
    secondGate.resolve({ ok: false })
    await secondStart
    await expect(retainedDispatch).rejects.toThrow(/startup ended/u)
  })

  it("tolerates callback failure followed by a synchronous send throw", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")
    child.send.mockImplementationOnce((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(new Error("callback won"))
      throw new Error("throw came second")
    })

    await expect(manager.dispatchToAgent("slugger", { type: "message" })).rejects.toThrow("callback won")
  })

  it("leaves dispatches owned by another child untouched during child-scoped rejection", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")
    const dispatch = manager.dispatchToAgent("slugger", { type: "message" })
    const message = child.send.mock.calls.at(-1)?.[0] as { dispatchId: string }
    const state = (manager as unknown as { agents: Map<string, unknown> }).agents.get("slugger")

    ;(manager as unknown as { rejectPendingDispatchesForChild: (state: unknown, child: null, error: Error) => void })
      .rejectPendingDispatchesForChild(state, null, new Error("startup-only rejection"))

    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: message.dispatchId, ok: true })
    await expect(dispatch).resolves.toBeUndefined()
  })

  it("rejects acknowledged dispatch on negative ACK, async send failure, and child exit", async () => {
    const child = new MockChild()
    child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(null)
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")

    const denied = manager.dispatchToAgent("slugger", { type: "message" })
    const deniedMessage = child.send.mock.calls.at(-1)?.[0] as { dispatchId: string }
    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: deniedMessage.dispatchId, ok: false, error: "worker failed" })
    await expect(denied).rejects.toThrow("worker failed")

    child.send.mockImplementationOnce((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(new Error("ipc callback failed"))
      return false
    })
    await expect(manager.dispatchToAgent("slugger", { type: "message" })).rejects.toThrow("ipc callback failed")

    child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(null)
      return true
    })
    const exited = manager.dispatchToAgent("slugger", { type: "message" })
    child.emit("exit", 1, null)
    await expect(exited).rejects.toThrow(/exited before acknowledged dispatch/u)
  })

  it("rejects acknowledged dispatch when IPC send throws synchronously", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")

    child.send.mockImplementationOnce(() => { throw new Error("sync IPC failure") })
    await expect(manager.dispatchToAgent("slugger", { type: "message" })).rejects.toThrow("sync IPC failure")

    child.send.mockImplementationOnce(() => { throw "raw sync IPC failure" })
    await expect(manager.dispatchToAgent("slugger", { type: "message" })).rejects.toThrow("raw sync IPC failure")
  })

  it("rejects every outstanding acknowledged dispatch when the managed agent is stopped", async () => {
    const child = new MockChild()
    child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(null)
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")

    const first = manager.dispatchToAgent("slugger", { type: "message", seq: 1 })
    const second = manager.dispatchToAgent("slugger", { type: "message", seq: 2 })
    const stop = manager.stopAgent("slugger")

    await expect(first).rejects.toThrow(/stopped before acknowledged dispatch/u)
    await expect(second).rejects.toThrow(/stopped before acknowledged dispatch/u)
    await stop
  })

  it("rejects every acknowledged dispatch immediately when the current child disconnects", async () => {
    const child = new MockChild()
    child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(null)
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")

    const first = manager.dispatchToAgent("slugger", { type: "message", seq: 1 })
    const second = manager.dispatchToAgent("slugger", { type: "message", seq: 2 })
    child.connected = false
    child.emit("disconnect")

    await expect(first).rejects.toThrow(/disconnected before acknowledged dispatch/u)
    await expect(second).rejects.toThrow(/disconnected before acknowledged dispatch/u)
    await expect(manager.dispatchToAgent("slugger", { type: "message", seq: 3 })).rejects.toThrow(/unavailable for acknowledged dispatch/u)
    expect(clearTimeoutFn).toHaveBeenCalledTimes(3)
  })

  it("ignores a stale child's disconnect without settling the current child's dispatch", async () => {
    const staleChild = new MockChild()
    const currentChild = new MockChild()
    for (const child of [staleChild, currentChild]) {
      child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
        callback?.(null)
        return true
      })
    }
    spawn.mockReturnValueOnce(staleChild).mockReturnValueOnce(currentChild)
    now.mockReturnValue(1_000)
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn })
    await manager.startAgent("slugger")
    await manager.restartAgent("slugger")

    const dispatch = manager.dispatchToAgent("slugger", { type: "message" })
    const message = currentChild.send.mock.calls.at(-1)?.[0] as { dispatchId: string }
    let settled = false
    void dispatch.then(() => { settled = true })
    staleChild.emit("disconnect")
    await Promise.resolve()
    expect(settled).toBe(false)

    currentChild.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: message.dispatchId, ok: true })
    await expect(dispatch).resolves.toBeUndefined()
  })

  it("rejects and removes every acknowledged dispatch when in-flight startup fails", async () => {
    const child = new MockChild()
    child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(null)
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const gate = createDeferred<{ ok: boolean; error?: string }>()
    const configCheck = vi.fn()
      .mockImplementationOnce(() => gate.promise)
      .mockResolvedValue({ ok: true })
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, configCheck })
    const start = manager.startAgent("slugger")
    await Promise.resolve()

    const first = manager.dispatchToAgent("slugger", { type: "message", seq: 1 })
    const second = manager.dispatchToAgent("slugger", { type: "message", seq: 2 })
    manager.sendToAgent("slugger", { type: "poke" })
    gate.resolve({ ok: false, error: "provider unavailable" })
    await start

    await expect(first).rejects.toThrow(/startup ended before acknowledged dispatch/u)
    await expect(second).rejects.toThrow(/startup ended before acknowledged dispatch/u)
    expect(clearTimeoutFn).toHaveBeenCalledTimes(2)

    await manager.startAgent("slugger")
    expect(child.send).toHaveBeenCalledTimes(1)
    expect(child.send).toHaveBeenCalledWith({ type: "poke" })
  })

  it("retains an acknowledged dispatch across startup and rejects it if the startup queue evicts it", async () => {
    const child = new MockChild()
    child.send.mockImplementation((_message: unknown, callback?: (error: Error | null) => void) => {
      callback?.(null)
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)
    const gate = createDeferred<{ ok: boolean }>()
    const manager = new DaemonProcessManager({ agents, spawn, now, setTimeoutFn, clearTimeoutFn, configCheck: () => gate.promise })
    const start = manager.startAgent("slugger")
    await Promise.resolve()

    const first = manager.dispatchToAgent("slugger", { type: "message", seq: 0 })
    const later = Array.from({ length: 20 }, (_, index) => manager.dispatchToAgent("slugger", { type: "message", seq: index + 1 }))
    await expect(first).rejects.toThrow(/queue evicted/u)

    gate.resolve({ ok: true })
    await start
    const lastMessage = child.send.mock.calls.at(-1)?.[0] as { dispatchId: string }
    child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: lastMessage.dispatchId, ok: true })
    await expect(later.at(-1)).resolves.toBeUndefined()
    for (const pending of later.slice(0, -1)) pending.catch(() => undefined)
    child.emit("exit", 1, null)
  })

  it("skips spawn and sets crashed when configCheck returns not ok", async () => {
    now.mockReturnValue(1_000)
    const stderrSpy = vi.spyOn(process.stderr, "write").mockImplementation(() => true)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: async () => ({ ok: false, error: "selected provider failed health check", fix: "run ouro auth --agent slugger --provider openai-codex" }),
    })

    await manager.startAgent("slugger")

    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("crashed")
    expect(manager.getAgentSnapshot("slugger")?.errorReason).toBe("selected provider failed health check")
    expect(manager.getAgentSnapshot("slugger")?.fixHint).toContain("openai-codex")
    expect(stderrSpy).toHaveBeenCalledWith(expect.stringContaining("selected provider failed health check"))
    expect(stderrSpy).toHaveBeenCalledWith(expect.stringContaining("run ouro auth --agent slugger --provider openai-codex"))
    stderrSpy.mockRestore()
  })

  it("skips spawn when configCheck fails without fix message", async () => {
    now.mockReturnValue(1_000)
    const stderrSpy = vi.spyOn(process.stderr, "write").mockImplementation(() => true)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: () => ({ ok: false, error: "bad config" }),
    })

    await manager.startAgent("slugger")

    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("crashed")
    // Should write error but no fix line
    expect(stderrSpy).toHaveBeenCalledWith(expect.stringContaining("bad config"))
    stderrSpy.mockRestore()
  })

  it("uses fallback error message when configCheck returns no error string", async () => {
    now.mockReturnValue(1_000)
    const stderrSpy = vi.spyOn(process.stderr, "write").mockImplementation(() => true)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: () => ({ ok: false }),
    })

    await manager.startAgent("slugger")

    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("crashed")
    stderrSpy.mockRestore()
  })

  it("swallows statusWriter errors so config failures still update the snapshot", async () => {
    now.mockReturnValue(1_000)
    const statusWriter = vi.fn(() => {
      throw new Error("status-writer-failed")
    })

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: () => ({ ok: false, error: "missing creds", fix: "run ouro auth" }),
      statusWriter,
    })

    await expect(manager.startAgent("slugger")).resolves.not.toThrow()

    expect(spawn).not.toHaveBeenCalled()
    expect(statusWriter).toHaveBeenCalledWith(expect.stringContaining("[daemon] slugger: missing creds"))
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("crashed")
    expect(manager.getAgentSnapshot("slugger")?.fixHint).toContain("ouro auth")
  })

  it("swallows non-Error statusWriter throws so config failures still update the snapshot", async () => {
    now.mockReturnValue(1_000)
    const statusWriter = vi.fn(() => {
      throw "status-writer-string"
    })

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: () => ({ ok: false, error: "missing creds" }),
      statusWriter,
    })

    await expect(manager.startAgent("slugger")).resolves.not.toThrow()

    expect(spawn).not.toHaveBeenCalled()
    expect(statusWriter).toHaveBeenCalledWith(expect.stringContaining("[daemon] slugger: missing creds"))
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("crashed")
  })

  it("proceeds with spawn when configCheck returns ok", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      configCheck: async () => {
        expect(spawn).not.toHaveBeenCalled()
        return { ok: true }
      },
    })

    await manager.startAgent("slugger")

    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
  })

  it("sendToAgent throws for unknown agent", async () => {
    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    expect(() => manager.sendToAgent("ghost", { type: "heartbeat" })).toThrow("Unknown managed agent 'ghost'.")
  })

  it("prunes restart history outside the one-hour window", async () => {
    const first = new MockChild()
    const second = new MockChild()
    const third = new MockChild()
    spawn.mockReturnValueOnce(first).mockReturnValueOnce(second).mockReturnValueOnce(third)

    const nowValues = [0, 0, 0, 3_700_000, 3_700_000]
    now.mockImplementation(() => nowValues.shift() ?? 3_700_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      maxRestartsPerHour: 1,
      initialBackoffMs: 10,
      maxBackoffMs: 10,
    })

    await manager.startAgent("slugger")
    first.emit("exit", 1, null)
    timers[0]?.cb()

    second.emit("exit", 1, null)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("starting")
    expect(manager.getAgentSnapshot("slugger")?.restartCount).toBe(2)
  })

  it("sets status to crashed and does not spawn when entry script path does not exist", async () => {
    const existsSync = vi.fn(() => false)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      existsSync,
    })

    await manager.startAgent("slugger")

    expect(spawn).not.toHaveBeenCalled()
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("crashed")
  })

  it("proceeds normally when entry script path exists", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    const existsSync = vi.fn(() => true)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
      existsSync,
    })

    await manager.startAgent("slugger")

    expect(existsSync).toHaveBeenCalledWith(expect.stringContaining("heart/agent-entry.js"))
    expect(spawn).toHaveBeenCalledTimes(1)
    expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
  })

  it("stores lastExitCode and lastSignal on crash", async () => {
    const child = new MockChild()
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    child.emit("exit", 137, "SIGKILL")

    const snapshot = manager.getAgentSnapshot("slugger")
    expect(snapshot?.lastExitCode).toBe(137)
    expect(snapshot?.lastSignal).toBe("SIGKILL")
  })

  it("stores lastExitCode as null on graceful exit with null code", async () => {
    const child = new MockChild()
    child.kill.mockImplementation(() => {
      child.connected = false
      child.emit("exit", null, null)
      return true
    })
    spawn.mockReturnValue(child)
    now.mockReturnValue(1_000)

    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    await manager.startAgent("slugger")
    // Simulate a graceful stop (stopRequested flag via stopAgent)
    await manager.stopAgent("slugger")

    const snapshot = manager.getAgentSnapshot("slugger")
    expect(snapshot?.lastExitCode).toBeNull()
    expect(snapshot?.lastSignal).toBeNull()
  })

  it("initializes lastExitCode and lastSignal as null", () => {
    const manager = new DaemonProcessManager({
      agents,
      spawn,
      now,
      setTimeoutFn,
      clearTimeoutFn,
    })

    const snapshot = manager.getAgentSnapshot("slugger")
    expect(snapshot?.lastExitCode).toBeNull()
    expect(snapshot?.lastSignal).toBeNull()
  })

  /**
   * Respawn-loop guard — regression coverage for the 2026-05-11 incident.
   *
   * The HTTP health probe was misfiring during BB sense's legitimate long
   * operations (VLM image describe). Every minute it triggered
   * `restartAgent` via `senseManager.restartSense`. Slugger's BB sense was
   * SIGTERM'd mid-work ~60 times per hour. The recovery loop re-injected
   * the same user message into the BB session every cycle — Ari saw his
   * messages echoed back to Slugger 76+ times.
   *
   * The aggressive HTTP probe is gone (see sense-manager.ts), but the
   * guard remains as defense-in-depth: any future cause of a tight
   * restart loop is bounded at MAX restarts in WINDOW.
   */
  describe("respawn-loop guard", () => {
    it("allows normal restart cadence (under the threshold)", async () => {
      let t = 1_000
      now.mockImplementation(() => (t += 1_000))
      const child = new MockChild()
      spawn.mockReturnValue(child)

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
      })
      await manager.startAutoStartAgents()

      // 4 restarts in quick succession — under the 5/window threshold.
      for (let i = 0; i < 4; i++) {
        spawn.mockReturnValue(new MockChild())
        await manager.restartAgent("slugger")
      }

      const snapshot = manager.getAgentSnapshot("slugger")
      expect(snapshot?.errorReason).toBeNull()
      // 1 initial start + 4 restarts = 5 spawn calls
      expect(spawn.mock.calls.length).toBeGreaterThanOrEqual(4)
    })

    it("trips after MAX restarts in WINDOW and refuses further restarts", async () => {
      let t = 1_000
      now.mockImplementation(() => (t += 1_000))
      spawn.mockImplementation(() => new MockChild())

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
      })
      await manager.startAutoStartAgents()

      // 5 restarts → fills the window; 6th must trip the guard.
      for (let i = 0; i < 5; i++) {
        await manager.restartAgent("slugger")
      }
      const spawnsBeforeTrip = spawn.mock.calls.length

      // 6th call: guard trips, no further spawns.
      await manager.restartAgent("slugger")
      // The guard refuses to spawn — count must not increase.
      expect(spawn.mock.calls.length).toBe(spawnsBeforeTrip)

      const snapshot = manager.getAgentSnapshot("slugger")
      expect(snapshot?.errorReason).toMatch(/respawn loop/i)
      expect(snapshot?.fixHint).toMatch(/ouro up/i)
    })

    it("after tripping, subsequent restartAgent calls are no-ops", async () => {
      let t = 1_000
      now.mockImplementation(() => (t += 1_000))
      spawn.mockImplementation(() => new MockChild())

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
      })
      await manager.startAutoStartAgents()

      for (let i = 0; i < 6; i++) {
        await manager.restartAgent("slugger")
      }
      const spawnsAfterTrip = spawn.mock.calls.length

      // Repeated restart attempts after trip don't spawn anything more.
      for (let i = 0; i < 5; i++) {
        await manager.restartAgent("slugger")
      }
      // Count is unchanged — the guard rejects every call.
      expect(spawn.mock.calls.length).toBe(spawnsAfterTrip)
    })

    it("startAgent bypasses the guard — operator can resume after a trip via ouro down + ouro up", async () => {
      let t = 1_000
      now.mockImplementation(() => (t += 1_000))
      spawn.mockImplementation(() => new MockChild())

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
      })
      await manager.startAutoStartAgents()

      // Trip the guard.
      for (let i = 0; i < 6; i++) {
        await manager.restartAgent("slugger")
      }

      // Operator flow: `ouro down` then `ouro up`. Neither call is gated by
      // the respawn-loop guard; the guard only blocks restartAgent.
      await manager.stopAgent("slugger")
      const spawnsBeforeUp = spawn.mock.calls.length
      await manager.startAgent("slugger")

      expect(spawn.mock.calls.length).toBeGreaterThan(spawnsBeforeUp)
      const snapshot = manager.getAgentSnapshot("slugger")
      expect(snapshot?.status).toBe("running")
    })

    it("trip clears automatically once all timestamps age out of the window", async () => {
      let t = 0
      now.mockImplementation(() => t)
      spawn.mockImplementation(() => new MockChild())

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
      })
      t = 1_000
      await manager.startAutoStartAgents()

      // 6 quick restarts — trips the guard.
      for (let i = 0; i < 6; i++) {
        t += 1_000
        await manager.restartAgent("slugger")
      }
      const trippedSnap = manager.getAgentSnapshot("slugger")
      expect(trippedSnap?.errorReason).toMatch(/respawn loop/i)

      // Jump forward past the window — old timestamps age out, trip self-clears.
      t += 12 * 60_000

      // First restartAgent call after the window detects the empty array and
      // clears the trip. Without something else to spawn, expect status update.
      await manager.restartAgent("slugger")
      const clearedSnap = manager.getAgentSnapshot("slugger")
      expect(clearedSnap?.errorReason).toBeNull()

      // Subsequent restarts work normally again, up to the threshold.
      for (let i = 0; i < 3; i++) {
        t += 1_000
        await manager.restartAgent("slugger")
      }
      expect(manager.getAgentSnapshot("slugger")?.errorReason).toBeNull()
    })
  })

  describe("small-host worker heap cap propagation", () => {
    it("propagates --max-old-space-size from daemonExecArgv to spawned workers", async () => {
      const child = new MockChild()
      spawn.mockReturnValue(child)
      now.mockReturnValue(1_000)

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
        daemonExecArgv: ["--max-old-space-size=160"],
        daemonNodeOptions: undefined,
      })

      await manager.startAgent("slugger")
      expect(spawn).toHaveBeenCalledWith(
        "node",
        ["--max-old-space-size=160", expect.stringContaining("heart/agent-entry.js"), "--agent", "slugger"],
        expect.any(Object),
      )
    })

    it("respects explicit workerMaxOldSpaceMb override and explicit null disable", async () => {
      spawn.mockImplementation(() => new MockChild())
      now.mockReturnValue(1_000)

      const overridden = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
        workerMaxOldSpaceMb: 128,
        daemonExecArgv: ["--max-old-space-size=160"],
      })
      await overridden.startAgent("slugger")
      expect(spawn).toHaveBeenNthCalledWith(
        1,
        "node",
        ["--max-old-space-size=128", expect.stringContaining("heart/agent-entry.js"), "--agent", "slugger"],
        expect.any(Object),
      )

      const disabled = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
        workerMaxOldSpaceMb: null,
        daemonExecArgv: ["--max-old-space-size=160"],
      })
      await disabled.startAgent("slugger")
      expect(spawn).toHaveBeenNthCalledWith(
        2,
        "node",
        [expect.stringContaining("heart/agent-entry.js"), "--agent", "slugger"],
        expect.any(Object),
      )
    })

    it("avoids duplicating --max-old-space-size when child NODE_OPTIONS already sets the same cap, and restores it if child env strips NODE_OPTIONS", async () => {
      spawn.mockImplementation(() => new MockChild())
      now.mockReturnValue(1_000)

      const matchingEnvAgents: DaemonManagedAgent[] = [
        {
          name: "slugger",
          entry: "heart/agent-entry.js",
          channel: "private-runtime",
          autoStart: true,
          env: { NODE_OPTIONS: "--max-old-space-size=160" },
        },
        {
          name: "stripped",
          entry: "heart/agent-entry.js",
          channel: "private-runtime",
          autoStart: false,
          env: { NODE_OPTIONS: "--require foo.js" },
        },
      ]

      const manager = new DaemonProcessManager({
        agents: matchingEnvAgents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
        daemonExecArgv: [],
        daemonNodeOptions: "--max-old-space-size=160",
      })

      await manager.startAgent("slugger")
      expect(spawn).toHaveBeenNthCalledWith(
        1,
        "node",
        [expect.stringContaining("heart/agent-entry.js"), "--agent", "slugger"],
        expect.any(Object),
      )

      await manager.startAgent("stripped")
      expect(spawn).toHaveBeenNthCalledWith(
        2,
        "node",
        ["--max-old-space-size=160", expect.stringContaining("heart/agent-entry.js"), "--agent", "stripped"],
        expect.any(Object),
      )
    })
  })

  describe("opt-in idle worker unload", () => {
    it("is disabled by default when workerIdleMs is omitted", async () => {
      const child = new MockChild()
      spawn.mockReturnValue(child)
      now.mockReturnValue(1_000)

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
      })

      await manager.startAgent("slugger")
      expect(setTimeoutFn).not.toHaveBeenCalled()
      expect(manager.getAgentSnapshot("slugger")?.idleUnloaded).toBeUndefined()
    })

    it("unloads an idle worker without crash penalty and restarts it on demand", async () => {
      const first = new MockChild()
      const second = new MockChild()
      spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
      now.mockReturnValue(1_000)
      const onSnapshotChange = vi.fn()

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
        workerIdleMs: 600_000,
        onSnapshotChange,
      })

      await manager.startAgent("slugger")
      expect(timers).toHaveLength(1)
      expect(timers[0]?.delay).toBe(600_000)

      // Calling startAgent while already running refreshes the idle timer without respawning.
      await manager.startAgent("slugger")
      expect(spawn).toHaveBeenCalledTimes(1)
      expect(clearTimeoutFn).toHaveBeenCalled()
      expect(timers).toHaveLength(2)

      // sendToAgent also resets the idle timer.
      manager.sendToAgent("slugger", { type: "poke" })
      expect(timers).toHaveLength(3)

      // Fire the latest idle timer -> clean graceful unload with zero crash/restart penalty.
      const emitSpy = vi.spyOn(nervesRuntime, "emitNervesEvent")
      timers[2]?.cb()
      await Promise.resolve()

      const unloaded = manager.getAgentSnapshot("slugger")
      expect(first.kill).toHaveBeenCalledWith("SIGTERM")
      expect(emitSpy).toHaveBeenCalledWith(expect.objectContaining({
        component: "daemon",
        event: "daemon.agent_idle_unloaded",
        meta: expect.objectContaining({ agent: "slugger", pid: 4321, idleMs: 600_000 }),
      }))
      emitSpy.mockRestore()
      expect(unloaded).toEqual(expect.objectContaining({
        status: "stopped",
        pid: null,
        restartCount: 0,
        lastCrashAt: null,
        errorReason: null,
        idleUnloaded: true,
      }))

      // Next wake/start spawns a fresh worker and clears idleUnloaded.
      await manager.startAgent("slugger")
      expect(spawn).toHaveBeenCalledTimes(2)
      expect(manager.getAgentSnapshot("slugger")).toEqual(expect.objectContaining({
        status: "running",
        pid: 4321,
      }))
      expect(manager.getAgentSnapshot("slugger")?.idleUnloaded).toBeUndefined()

      // Explicit stopAgent clears the idle timer and does not mark idleUnloaded.
      await manager.stopAgent("slugger")
      expect(manager.getAgentSnapshot("slugger")?.idleUnloaded).toBeUndefined()
    })

    it("does not unload while an acknowledged dispatch is in flight, and arms the timer once it finishes", async () => {
      const child = new MockChild()
      spawn.mockReturnValue(child)
      now.mockReturnValue(1_000)

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
        workerIdleMs: 600_000,
      })

      await manager.startAgent("slugger")
      expect(timers).toHaveLength(1)

      const dispatch = manager.dispatchToAgent("slugger", { type: "message" }, { timeoutMs: 120_000 })
      // The idle timer was cancelled while the dispatch is active; only the dispatch timeout timer was added.
      expect(clearTimeoutFn).toHaveBeenCalledWith(1)
      expect(timers).toHaveLength(2)
      expect(timers[1]?.delay).toBe(120_000)

      const sent = child.send.mock.calls[0]?.[0] as { dispatchId: string }
      child.emit("message", { type: "ouro.privateRuntimeDispatchResult", dispatchId: sent.dispatchId, ok: true })
      await dispatch

      // Once the last dispatch completes, a fresh idle timer is armed.
      expect(timers).toHaveLength(3)
      expect(timers[2]?.delay).toBe(600_000)

      // Unloads cleanly once idle expires after work settles.
      timers[2]?.cb()
      await Promise.resolve()
      expect(manager.getAgentSnapshot("slugger")?.idleUnloaded).toBe(true)
    })

    it("awaits an in-flight idle unload before starting a replacement worker on demand", async () => {
      const first = new MockChild()
      first.kill.mockImplementation(() => true) // defer exit to simulate shutdown grace
      const second = new MockChild()
      spawn.mockReturnValueOnce(first).mockReturnValueOnce(second)
      now.mockReturnValue(1_000)

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
        workerIdleMs: 600_000,
      })

      await manager.startAgent("slugger")
      // Trigger idle unload; child has not exited yet.
      timers[0]?.cb()
      expect(first.kill).toHaveBeenCalledWith("SIGTERM")

      // A wake arrives while the old child is still exiting.
      const restartPromise = manager.startAgent("slugger")
      expect(spawn).toHaveBeenCalledTimes(1)

      // Old child finishes exiting cleanly -> startAgent spawns the replacement.
      first.connected = false
      first.emit("exit", 0, null)
      await restartPromise

      expect(spawn).toHaveBeenCalledTimes(2)
      expect(manager.getAgentSnapshot("slugger")?.status).toBe("running")
      expect(manager.getAgentSnapshot("slugger")?.idleUnloaded).toBeUndefined()
    })

    it("swallows stopAgent errors during idle unload and cleans up timers on stopAll", async () => {
      const failing = new MockChild()
      failing.kill.mockImplementation(() => false)
      spawn.mockReturnValue(failing)
      now.mockReturnValue(1_000)

      const manager = new DaemonProcessManager({
        agents,
        spawn,
        now,
        setTimeoutFn,
        clearTimeoutFn,
        workerIdleMs: 600_000,
      })

      await manager.startAgent("slugger")
      timers[0]?.cb()
      await Promise.resolve()
      await Promise.resolve()

      expect(manager.getAgentSnapshot("slugger")?.errorReason).toContain("rejected SIGTERM")
      expect(manager.getAgentSnapshot("slugger")?.idleUnloaded).toBeUndefined()

      // Allow stopAll to clean up gracefully.
      failing.kill.mockImplementation(() => {
        failing.connected = false
        failing.emit("exit", 0, null)
        return true
      })
      await manager.stopAll()
      expect(manager.getAgentSnapshot("slugger")?.status).toBe("stopped")
      expect(manager.getAgentSnapshot("slugger")?.idleUnloaded).toBeUndefined()
    })
  })
})
