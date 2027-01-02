import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"

const contextLossSentinelMock = vi.hoisted(() => ({
  refreshContextLossSentinel: vi.fn(async () => ({
    verdict: "ready",
    summary: "deterministic recovery is ready",
  })),
}))

const nervesRuntimeMock = vi.hoisted(() => ({
  emitNervesEvent: vi.fn(),
}))

vi.mock("../../../heart/context-loss-sentinel", async () => {
  const actual = await vi.importActual<typeof import("../../../heart/context-loss-sentinel")>(
    "../../../heart/context-loss-sentinel",
  )
  return {
    ...actual,
    refreshContextLossSentinel: contextLossSentinelMock.refreshContextLossSentinel,
  }
})

vi.mock("../../../nerves/runtime", () => nervesRuntimeMock)

import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"

describe("daemon CLI hook execution", () => {
  afterEach(() => {
    vi.restoreAllMocks()
    contextLossSentinelMock.refreshContextLossSentinel.mockClear()
    nervesRuntimeMock.emitNervesEvent.mockClear()
  })

  it("refreshes Sentinel locally for session-start hooks when the daemon socket is absent", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cli-hook-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    const agentRoot = path.join(bundlesRoot, "slugger.ouro")
    fs.mkdirSync(agentRoot, { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), "{}")

    try {
      const deps: OuroCliDeps = {
        socketPath: path.join(homeRoot, "missing.sock"),
        sendCommand: vi.fn(async () => ({ ok: true, summary: "sent" })),
        startDaemonProcess: vi.fn(async () => ({ pid: 12345 })),
        writeStdout: vi.fn(),
        checkSocketAlive: vi.fn(async () => false),
        cleanupStaleSocket: vi.fn(),
        fallbackPendingMessage: vi.fn(() => path.join(homeRoot, "pending.jsonl")),
        bundlesRoot,
      }

      await expect(runOuroCli(["hook", "session-start", "--agent", "slugger"], deps)).resolves.toBe(
        JSON.stringify({ continue: true }),
      )

      expect(contextLossSentinelMock.refreshContextLossSentinel).toHaveBeenCalledWith(
        "slugger",
        agentRoot,
        expect.objectContaining({
          trigger: "session_start",
          gitStatus: expect.any(Function),
        }),
      )
      const hookOptions = contextLossSentinelMock.refreshContextLossSentinel.mock.calls[0]?.[2]
      expect(hookOptions?.gitStatus?.()).toEqual({
        ok: false,
        error: expect.stringContaining("skipped during session-start hook"),
      })
      expect(deps.sendCommand).not.toHaveBeenCalled()
      expect(nervesRuntimeMock.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        component: "daemon",
        event: "daemon.hook_skipped_no_socket",
        meta: expect.objectContaining({
          agent: "slugger",
          eventType: "session-start",
          socketPath: path.join(homeRoot, "missing.sock"),
        }),
      }))
      expect(deps.writeStdout).toHaveBeenCalledWith(JSON.stringify({ continue: true }))
    } finally {
      fs.rmSync(homeRoot, { recursive: true, force: true })
    }
  })

  it("continues session-start hooks when local Sentinel refresh throws", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cli-hook-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    fs.mkdirSync(path.join(bundlesRoot, "slugger.ouro"), { recursive: true })
    fs.writeFileSync(path.join(bundlesRoot, "slugger.ouro", "agent.json"), "{}")
    contextLossSentinelMock.refreshContextLossSentinel.mockRejectedValueOnce(new Error("sentinel unavailable"))

    try {
      const deps: OuroCliDeps = {
        socketPath: path.join(homeRoot, "missing.sock"),
        sendCommand: vi.fn(async () => ({ ok: true, summary: "sent" })),
        startDaemonProcess: vi.fn(async () => ({ pid: 12345 })),
        writeStdout: vi.fn(),
        checkSocketAlive: vi.fn(async () => false),
        cleanupStaleSocket: vi.fn(),
        fallbackPendingMessage: vi.fn(() => path.join(homeRoot, "pending.jsonl")),
        bundlesRoot,
      }

      await expect(runOuroCli(["hook", "session-start", "--agent", "slugger"], deps)).resolves.toBe(
        JSON.stringify({ continue: true }),
      )

      expect(contextLossSentinelMock.refreshContextLossSentinel).toHaveBeenCalledTimes(1)
      expect(nervesRuntimeMock.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        level: "warn",
        component: "daemon",
        event: "daemon.hook_sentinel_refresh_error",
        meta: expect.objectContaining({
          agent: "slugger",
          eventType: "session-start",
          error: "sentinel unavailable",
        }),
      }))
      expect(deps.sendCommand).not.toHaveBeenCalled()
      expect(deps.writeStdout).toHaveBeenCalledWith(JSON.stringify({ continue: true }))
    } finally {
      fs.rmSync(homeRoot, { recursive: true, force: true })
    }
  })

  it("records non-Error Sentinel hook refresh failures as structured text", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cli-hook-"))
    const bundlesRoot = path.join(homeRoot, "AgentBundles")
    fs.mkdirSync(path.join(bundlesRoot, "slugger.ouro"), { recursive: true })
    fs.writeFileSync(path.join(bundlesRoot, "slugger.ouro", "agent.json"), "{}")
    contextLossSentinelMock.refreshContextLossSentinel.mockRejectedValueOnce("lock busy")

    try {
      const deps: OuroCliDeps = {
        socketPath: path.join(homeRoot, "missing.sock"),
        sendCommand: vi.fn(async () => ({ ok: true, summary: "sent" })),
        startDaemonProcess: vi.fn(async () => ({ pid: 12345 })),
        writeStdout: vi.fn(),
        checkSocketAlive: vi.fn(async () => false),
        cleanupStaleSocket: vi.fn(),
        fallbackPendingMessage: vi.fn(() => path.join(homeRoot, "pending.jsonl")),
        bundlesRoot,
      }

      await expect(runOuroCli(["hook", "session-start", "--agent", "slugger"], deps)).resolves.toBe(
        JSON.stringify({ continue: true }),
      )

      expect(nervesRuntimeMock.emitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        event: "daemon.hook_sentinel_refresh_error",
        meta: expect.objectContaining({ error: "lock busy" }),
      }))
    } finally {
      fs.rmSync(homeRoot, { recursive: true, force: true })
    }
  })

  it("uses the default agent bundles root when hook deps do not override it", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cli-hook-"))
    const originalHome = process.env.HOME
    process.env.HOME = homeRoot
    const agentRoot = path.join(homeRoot, "AgentBundles", "slugger.ouro")
    fs.mkdirSync(agentRoot, { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), "{}")

    try {
      const deps: OuroCliDeps = {
        socketPath: path.join(homeRoot, "missing.sock"),
        sendCommand: vi.fn(async () => ({ ok: true, summary: "sent" })),
        startDaemonProcess: vi.fn(async () => ({ pid: 12345 })),
        writeStdout: vi.fn(),
        checkSocketAlive: vi.fn(async () => false),
        cleanupStaleSocket: vi.fn(),
        fallbackPendingMessage: vi.fn(() => path.join(homeRoot, "pending.jsonl")),
      }

      await expect(runOuroCli(["hook", "session-start", "--agent", "slugger"], deps)).resolves.toBe(
        JSON.stringify({ continue: true }),
      )

      expect(contextLossSentinelMock.refreshContextLossSentinel).toHaveBeenCalledWith(
        "slugger",
        agentRoot,
        expect.objectContaining({
          trigger: "session_start",
          gitStatus: expect.any(Function),
        }),
      )
    } finally {
      if (originalHome === undefined) {
        delete process.env.HOME
      } else {
        process.env.HOME = originalHome
      }
      fs.rmSync(homeRoot, { recursive: true, force: true })
    }
  })

  it("does not refresh Sentinel for non-session-start hooks", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cli-hook-"))
    const socketPath = path.join(homeRoot, "daemon.sock")
    fs.writeFileSync(socketPath, "", "utf-8")
    fs.mkdirSync(path.join(homeRoot, "AgentBundles", "slugger.ouro"), { recursive: true })
    fs.writeFileSync(path.join(homeRoot, "AgentBundles", "slugger.ouro", "agent.json"), "{}")

    try {
      const deps: OuroCliDeps = {
        socketPath,
        sendCommand: vi.fn(async () => ({ ok: true, summary: "sent" })),
        startDaemonProcess: vi.fn(async () => ({ pid: 12345 })),
        writeStdout: vi.fn(),
        checkSocketAlive: vi.fn(async () => true),
        cleanupStaleSocket: vi.fn(),
        fallbackPendingMessage: vi.fn(() => path.join(homeRoot, "pending.jsonl")),
        bundlesRoot: path.join(homeRoot, "AgentBundles"),
      }

      await expect(runOuroCli(["hook", "stop", "--agent", "slugger"], deps)).resolves.toBe(
        JSON.stringify({ continue: true }),
      )

      expect(contextLossSentinelMock.refreshContextLossSentinel).not.toHaveBeenCalled()
      expect(deps.sendCommand).toHaveBeenCalledWith(
        socketPath,
        expect.objectContaining({ kind: "message.send", to: "slugger" }),
      )
      const sentCommands = (deps.sendCommand as ReturnType<typeof vi.fn>).mock.calls.map(([, payload]) => payload)
      expect(sentCommands).toContainEqual(expect.objectContaining({
        kind: "private.wake",
        agent: "slugger",
        triggerSource: "dev-tool-hook",
        budgetClass: "interactive",
        reason: expect.stringContaining("stop"),
        originRefs: expect.arrayContaining([
          expect.objectContaining({ kind: "dev-tool-hook", id: "stop" }),
        ]),
      }))
      expect(sentCommands).not.toContainEqual(expect.objectContaining({ kind: "inner.wake" }))
    } finally {
      fs.rmSync(homeRoot, { recursive: true, force: true })
    }
  })

  it("sends one canonical private wake for session-start lifecycle hooks when the daemon socket is present", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cli-hook-"))
    const socketPath = path.join(homeRoot, "daemon.sock")
    fs.writeFileSync(socketPath, "", "utf-8")
    fs.mkdirSync(path.join(homeRoot, "AgentBundles", "slugger.ouro"), { recursive: true })
    fs.writeFileSync(path.join(homeRoot, "AgentBundles", "slugger.ouro", "agent.json"), "{}")

    try {
      const deps: OuroCliDeps = {
        socketPath,
        sendCommand: vi.fn(async () => ({ ok: true, summary: "sent" })),
        startDaemonProcess: vi.fn(async () => ({ pid: 12345 })),
        writeStdout: vi.fn(),
        checkSocketAlive: vi.fn(async () => true),
        cleanupStaleSocket: vi.fn(),
        fallbackPendingMessage: vi.fn(() => path.join(homeRoot, "pending.jsonl")),
        bundlesRoot: path.join(homeRoot, "AgentBundles"),
      }

      await expect(runOuroCli(["hook", "session-start", "--agent", "slugger"], deps)).resolves.toBe(
        JSON.stringify({ continue: true }),
      )

      const sentCommands = (deps.sendCommand as ReturnType<typeof vi.fn>).mock.calls.map(([, payload]) => payload)
      expect(sentCommands).toEqual([
        expect.objectContaining({ kind: "message.send", to: "slugger" }),
        expect.objectContaining({
          kind: "private.wake",
          agent: "slugger",
          triggerSource: "dev-tool-hook",
          budgetClass: "interactive",
          reason: expect.stringContaining("session-start"),
          originRefs: expect.arrayContaining([
            expect.objectContaining({ kind: "dev-tool-hook", id: "session-start" }),
          ]),
        }),
      ])
      expect(sentCommands).not.toContainEqual(expect.objectContaining({ kind: "inner.wake" }))
    } finally {
      fs.rmSync(homeRoot, { recursive: true, force: true })
    }
  })

  it("keeps post-tool-use hook storms queue-only without private-runtime wakes", async () => {
    const homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "daemon-cli-hook-"))
    const socketPath = path.join(homeRoot, "daemon.sock")
    fs.writeFileSync(socketPath, "", "utf-8")
    fs.mkdirSync(path.join(homeRoot, "AgentBundles", "slugger.ouro"), { recursive: true })
    fs.writeFileSync(path.join(homeRoot, "AgentBundles", "slugger.ouro", "agent.json"), "{}")

    try {
      const deps: OuroCliDeps = {
        socketPath,
        sendCommand: vi.fn(async () => ({ ok: true, summary: "sent" })),
        startDaemonProcess: vi.fn(async () => ({ pid: 12345 })),
        writeStdout: vi.fn(),
        checkSocketAlive: vi.fn(async () => true),
        cleanupStaleSocket: vi.fn(),
        fallbackPendingMessage: vi.fn(() => path.join(homeRoot, "pending.jsonl")),
        bundlesRoot: path.join(homeRoot, "AgentBundles"),
      }

      for (let index = 0; index < 25; index += 1) {
        await expect(runOuroCli(["hook", "post-tool-use", "--agent", "slugger"], deps)).resolves.toBe(
          JSON.stringify({ continue: true }),
        )
      }

      const sentCommands = (deps.sendCommand as ReturnType<typeof vi.fn>).mock.calls.map(([, payload]) => payload)
      expect(sentCommands).toHaveLength(25)
      expect(sentCommands).toEqual(
        Array.from({ length: 25 }, () => expect.objectContaining({
          kind: "message.send",
          to: "slugger",
        })),
      )
      expect(sentCommands).not.toContainEqual(expect.objectContaining({ kind: "private.wake" }))
      expect(sentCommands).not.toContainEqual(expect.objectContaining({ kind: "inner.wake" }))
      expect(deps.startDaemonProcess).not.toHaveBeenCalled()
      expect(deps.writeStdout).toHaveBeenCalledTimes(25)
    } finally {
      fs.rmSync(homeRoot, { recursive: true, force: true })
    }
  })
})
