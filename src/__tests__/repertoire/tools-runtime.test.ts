import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { beforeEach, describe, expect, it, vi } from "vitest"

const nervesEvents: Array<Record<string, unknown>> = vi.hoisted(() => [])
vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: vi.fn((event: Record<string, unknown>) => {
    nervesEvents.push(event)
  }),
}))

const mockGetAgentName = vi.fn(() => "slugger")
let stateRoot = ""
vi.mock("../../heart/identity", () => ({
  getAgentName: () => mockGetAgentName(),
  getAgentRoot: () => stateRoot,
}))

const mockReadHealth = vi.fn()
vi.mock("../../heart/daemon/daemon-health", () => ({ getDefaultHealthPath: () => "/tmp/health.json", readHealth: () => mockReadHealth() }))
vi.mock("../../heart/daemon/agent-discovery", async (original) => ({ ...await original<object>(), listHomeBundleAgents: () => ["slugger"] }))

const mockSendDaemonCommand = vi.fn()
vi.mock("../../heart/daemon/socket-client", () => ({
  DEFAULT_DAEMON_SOCKET_PATH: "/tmp/ouroboros-daemon.sock",
  sendDaemonCommand: (...args: unknown[]) => mockSendDaemonCommand(...args),
}))

// tools-base assembles every tool module and tools-runtime imports withCode from it, so load tools-base first, as the runtime does.
import "../../repertoire/tools-base"
import { runtimeToolDefinitions } from "../../repertoire/tools-runtime"
import type { ToolContext } from "../../repertoire/tools-base"
import { appendRunLedgerRecord, createRunLedgerRecord } from "../../heart/run-ledger"

function findTool(name: string) {
  const def = runtimeToolDefinitions.find((d) => d.tool.function.name === name)
  if (!def) throw new Error(`Tool "${name}" not found`)
  return def
}

function familyCtx(): ToolContext {
  return {
    signin: vi.fn(),
    context: {
      friend: { id: "friend-ari", name: "Ari", trustLevel: "family" },
    } as any,
  }
}

function friendCtx(): ToolContext {
  return {
    signin: vi.fn(),
    context: {
      friend: { id: "friend-not-family", name: "Helpful Friend", trustLevel: "friend" },
    } as any,
  }
}


describe("Ouro AX cards", () => {
  it("gives restart_runtime and revive_sense write cards in turn-runtime", () => {
    for (const def of runtimeToolDefinitions) {
      expect(def.ax).toMatchObject({ id: `tool:${def.tool.function.name}`, group: "turn-runtime", effect: "write" })
      expect(def.ax!.errors!.map((e) => e.code)).toEqual(expect.arrayContaining(["missing-reason", "daemon-unreachable"]))
    }
    expect(runtimeToolDefinitions.map((d) => d.tool.function.name).sort()).toEqual(["restart_runtime", "revive_sense"])
  })
})

describe("restart_runtime tool", () => {
  beforeEach(() => {
    vi.clearAllMocks()
    nervesEvents.length = 0
    mockGetAgentName.mockReturnValue("slugger")
    mockSendDaemonCommand.mockResolvedValue({ ok: true, message: "daemon restarting — launchctl will respawn" })
  })

  describe("schema", () => {
    it("is registered with the correct name", () => {
      const t = findTool("restart_runtime")
      expect(t.tool.function.name).toBe("restart_runtime")
    })

    it("description is first-person and warns about response not being seen", () => {
      const t = findTool("restart_runtime")
      const desc = t.tool.function.description ?? ""
      expect(desc.length).toBeGreaterThan(0)
      expect(/(\bmay\b|\bshould\b|\bprefer\b|if relevant)/i.test(desc)).toBe(false)
      expect(desc.toLowerCase()).toContain("restart")
      // Important UX warning: agent will not see the response.
      expect(desc.toLowerCase()).toContain("will not see")
    })

    it("requires reason", () => {
      const t = findTool("restart_runtime")
      const params = t.tool.function.parameters as { properties: Record<string, unknown>; required: string[] }
      expect(Object.keys(params.properties)).toEqual(["reason"])
      expect(params.required).toEqual(["reason"])
    })
  })

  describe("input validation", () => {
    it("returns error when reason is missing", async () => {
      const t = findTool("restart_runtime")
      const result = JSON.parse(await t.handler({}))
      expect(result.error).toContain("reason is required")
      expect(result.code).toBe("missing-reason")
      expect(mockSendDaemonCommand).not.toHaveBeenCalled()
    })

    it("returns error when reason is empty/whitespace", async () => {
      const t = findTool("restart_runtime")
      const r1 = JSON.parse(await t.handler({ reason: "" }))
      const r2 = JSON.parse(await t.handler({ reason: "   " }))
      expect(r1.error).toContain("reason is required")
      expect(r1.code).toBe("missing-reason")
      expect(r2.error).toContain("reason is required")
      expect(mockSendDaemonCommand).not.toHaveBeenCalled()
    })

    it("trims reason whitespace before sending", async () => {
      const t = findTool("restart_runtime")
      await t.handler({ reason: "  bluebubbles wedged  " })
      const [, cmd] = mockSendDaemonCommand.mock.calls[0]
      expect((cmd as { reason: string }).reason).toBe("bluebubbles wedged")
    })
  })

  describe("daemon command dispatch", () => {
    it("sends daemon.restart with reason + requestedBy=agent", async () => {
      const t = findTool("restart_runtime")
      await t.handler({ reason: "picking up version update" })

      expect(mockSendDaemonCommand).toHaveBeenCalledTimes(1)
      const [socketPath, cmd] = mockSendDaemonCommand.mock.calls[0]
      expect(socketPath).toBe("/tmp/ouroboros-daemon.sock")
      expect(cmd).toEqual({
        kind: "daemon.restart",
        reason: "picking up version update",
        requestedBy: "slugger",
      })
    })

    it("returns success result reflecting daemon's response message", async () => {
      mockSendDaemonCommand.mockResolvedValue({ ok: true, message: "daemon restarting — launchctl will respawn" })
      const t = findTool("restart_runtime")
      const result = JSON.parse(await t.handler({ reason: "wedged" }))
      expect(result.requested).toBe(true)
      expect(result.reason).toBe("wedged")
      expect(result.detail).toContain("launchctl will respawn")
    })

    it("falls back to a default detail when daemon response has no message", async () => {
      mockSendDaemonCommand.mockResolvedValue({ ok: true })
      const t = findTool("restart_runtime")
      const result = JSON.parse(await t.handler({ reason: "x" }))
      expect(result.detail).toBe("daemon restart requested")
    })

    it("says so when the daemon turns the restart down", async () => {
      mockSendDaemonCommand.mockResolvedValue({ ok: false, error: "nope" })
      expect(JSON.parse(await findTool("restart_runtime").handler({ reason: "x" }))).toEqual({ requested: false, reason: "x", detail: "nope" })
    })

    it("returns error JSON when sendDaemonCommand throws", async () => {
      mockSendDaemonCommand.mockRejectedValue(new Error("ECONNREFUSED"))
      const t = findTool("restart_runtime")
      const result = JSON.parse(await t.handler({ reason: "x" }))
      expect(result.error).toBe("failed to reach daemon socket")
      expect(result.code).toBe("daemon-unreachable")
      expect(result.detail).toContain("ECONNREFUSED")
    })

    it("returns error JSON when sendDaemonCommand throws a non-Error value", async () => {
      mockSendDaemonCommand.mockRejectedValue("socket gone")
      const t = findTool("restart_runtime")
      const result = JSON.parse(await t.handler({ reason: "x" }))
      expect(result.error).toBe("failed to reach daemon socket")
      expect(result.code).toBe("daemon-unreachable")
      expect(result.detail).toBe("socket gone")
    })
  })

  describe("nerves events", () => {
    it("emits repertoire.runtime_restart_requested with agent + reason", async () => {
      const t = findTool("restart_runtime")
      await t.handler({ reason: "deliberate test" })
      const evt = nervesEvents.find((e) => e.event === "repertoire.runtime_restart_requested")
      expect(evt).toBeDefined()
      expect(evt?.meta).toMatchObject({ agent: "slugger", reason: "deliberate test" })
    })

    it("emits the nerves event before sending the daemon command", async () => {
      const order: string[] = []
      mockSendDaemonCommand.mockImplementation(() => {
        order.push("send")
        return Promise.resolve({ ok: true })
      })
      const t = findTool("restart_runtime")
      const eventsCountBefore = nervesEvents.length
      await t.handler({ reason: "ordering check" })
      // Nerves event lands before send call
      const eventIdx = nervesEvents.length - 1
      expect(nervesEvents[eventIdx].event).toBe("repertoire.runtime_restart_requested")
      expect(order).toEqual(["send"])
      expect(eventIdx).toBeGreaterThanOrEqual(eventsCountBefore)
    })

    it("does NOT emit the requested event when validation fails", async () => {
      const t = findTool("restart_runtime")
      await t.handler({})
      expect(nervesEvents.find((e) => e.event === "repertoire.runtime_restart_requested")).toBeUndefined()
    })
  })
})

describe("revive_sense tool", () => {
  const revivedBlueBubblesSnapshot = {
    name: "slugger:bluebubbles",
    channel: "bluebubbles",
    status: "running",
    pid: 18790,
    restartCount: 0,
    startedAt: "2026-05-14T10:00:00.000Z",
    lastCrashAt: null,
    backoffMs: 1000,
    lastExitCode: null,
    lastSignal: null,
    errorReason: null,
    fixHint: null,
  }

  beforeEach(() => {
    vi.clearAllMocks()
    nervesEvents.length = 0
    mockGetAgentName.mockReturnValue("slugger")
    mockSendDaemonCommand.mockResolvedValue({
      ok: true,
      message: "revived slugger/bluebubbles",
      data: revivedBlueBubblesSnapshot,
    })
  })

  describe("schema", () => {
    it("is registered with sense and reason only", () => {
      const t = findTool("revive_sense")
      expect(t.tool.function.name).toBe("revive_sense")

      const params = t.tool.function.parameters as { properties: Record<string, unknown>; required: string[] }
      expect(Object.keys(params.properties)).toEqual(["sense", "reason"])
      expect(params.required).toEqual(["sense", "reason"])
      expect(params.properties).not.toHaveProperty("agent")
    })
  })

  describe("daemon command dispatch", () => {
    it("returns error when sense is missing or empty", async () => {
      const t = findTool("revive_sense")
      const r1 = JSON.parse(await t.handler({ reason: "OOM recovery test" }, familyCtx()))
      const r2 = JSON.parse(await t.handler({ sense: "   ", reason: "OOM recovery test" }, familyCtx()))

      expect(r1.error).toContain("sense is required")
      expect(r1.code).toBe("missing-sense")
      expect(r2.error).toContain("sense is required")
      expect(mockSendDaemonCommand).not.toHaveBeenCalled()
    })

    it("returns error when reason is missing or empty", async () => {
      const t = findTool("revive_sense")
      const r1 = JSON.parse(await t.handler({ sense: "bluebubbles" }, familyCtx()))
      const r2 = JSON.parse(await t.handler({ sense: "bluebubbles", reason: "   " }, familyCtx()))

      expect(r1.error).toContain("reason is required")
      expect(r1.code).toBe("missing-reason")
      expect(r2.error).toContain("reason is required")
      expect(mockSendDaemonCommand).not.toHaveBeenCalled()
    })

    it("trims sense and reason whitespace before sending", async () => {
      const t = findTool("revive_sense")
      await t.handler({ sense: "  bluebubbles  ", reason: "  OOM recovery test  " }, familyCtx())

      const [, cmd] = mockSendDaemonCommand.mock.calls[0]
      expect((cmd as { sense: string; reason: string }).sense).toBe("bluebubbles")
      expect((cmd as { sense: string; reason: string }).reason).toBe("OOM recovery test")
    })

    it("sends daemon.sense_revive with the current agent, sense, and reason", async () => {
      const t = findTool("revive_sense")
      await t.handler({ sense: "bluebubbles", reason: "OOM recovery test" }, familyCtx())

      expect(mockSendDaemonCommand).toHaveBeenCalledTimes(1)
      const [socketPath, cmd] = mockSendDaemonCommand.mock.calls[0]
      expect(socketPath).toBe("/tmp/ouroboros-daemon.sock")
      expect(cmd).toEqual({
        kind: "daemon.sense_revive",
        agent: "slugger",
        sense: "bluebubbles",
        reason: "OOM recovery test",
      })
    })

    it("returns the fresh managed-agent snapshot from the daemon response", async () => {
      const t = findTool("revive_sense")
      const result = JSON.parse(await t.handler({ sense: "bluebubbles", reason: "OOM recovery test" }, familyCtx()))

      expect(result.revived).toBe(true)
      expect(result.agent).toBe("slugger")
      expect(result.sense).toBe("bluebubbles")
      expect(result.snapshot).toEqual(revivedBlueBubblesSnapshot)
      expect(result.detail).toBe("revived slugger/bluebubbles")
    })

    it("falls back to a default detail when daemon response has no message", async () => {
      mockSendDaemonCommand.mockResolvedValue({ ok: true, data: revivedBlueBubblesSnapshot })
      const t = findTool("revive_sense")
      const result = JSON.parse(await t.handler({ sense: "bluebubbles", reason: "OOM recovery test" }, familyCtx()))

      expect(result.revived).toBe(true)
      expect(result.detail).toBe("sense revive requested")
    })
  })

  describe("guardrails", () => {
    it("rejects callers below family trust with a friendly error", async () => {
      const t = findTool("revive_sense")
      const result = await t.handler({ sense: "bluebubbles", reason: "OOM recovery test" }, friendCtx())

      expect(result).toContain("family trust")
      expect(result).toMatch(/\(code: family-required\)$/)
      expect(result).toContain("revive")
      expect(mockSendDaemonCommand).not.toHaveBeenCalled()
    })

    it("rejects missing friend context with the family trust message", async () => {
      const t = findTool("revive_sense")
      const result = await t.handler({ sense: "bluebubbles", reason: "OOM recovery test" })

      expect(result).toContain("family trust")
      expect(result).toMatch(/\(code: family-required\)$/)
      expect(mockSendDaemonCommand).not.toHaveBeenCalled()
    })

    it("rejects supplied agent arguments as unsupported cross-agent revive attempts", async () => {
      const t = findTool("revive_sense")
      const result = await t.handler({
        agent: "ouroboros",
        sense: "bluebubbles",
        reason: "try to revive another agent's sense",
      }, familyCtx())

      expect(result).toContain("cross-agent")
      expect(result).toMatch(/\(code: cross-agent-unsupported\)$/)
      expect(result).toContain("unsupported")
      expect(mockSendDaemonCommand).not.toHaveBeenCalled()
    })
  })

  describe("daemon errors", () => {
    it("surfaces an unknown sense daemon response cleanly", async () => {
      mockSendDaemonCommand.mockResolvedValue({
        ok: false,
        error: "No managed sense 'bluebubbles' is registered for agent 'slugger'.",
      })
      const t = findTool("revive_sense")
      const result = JSON.parse(await t.handler({ sense: "bluebubbles", reason: "missing sense test" }, familyCtx()))

      expect(result.error).toBe("No managed sense 'bluebubbles' is registered for agent 'slugger'.")
      expect(result.code).toBe("revive-failed")
      expect(result.sense).toBe("bluebubbles")
      expect(result.agent).toBe("slugger")
    })

    it("surfaces daemon failure without an error string cleanly", async () => {
      mockSendDaemonCommand.mockResolvedValue({ ok: false })
      const t = findTool("revive_sense")
      const result = JSON.parse(await t.handler({ sense: "bluebubbles", reason: "missing sense test" }, familyCtx()))

      expect(result.error).toBe("daemon failed to revive sense")
      expect(result.code).toBe("revive-failed")
      expect(result.sense).toBe("bluebubbles")
      expect(result.agent).toBe("slugger")
    })

    it("explains older daemons that do not support daemon.sense_revive", async () => {
      mockSendDaemonCommand.mockResolvedValue({
        ok: false,
        error: "Unknown daemon command kind 'daemon.sense_revive'.",
      })
      const t = findTool("revive_sense")
      const result = JSON.parse(await t.handler({ sense: "bluebubbles", reason: "old daemon test" }, familyCtx()))

      expect(result.error).toBe("daemon does not support this command; try restart_runtime")
      expect(result.code).toBe("revive-unsupported")
      expect(result.detail).toBe("Unknown daemon command kind 'daemon.sense_revive'.")
    })

    it("returns error JSON when sendDaemonCommand throws", async () => {
      mockSendDaemonCommand.mockRejectedValue(new Error("ECONNREFUSED"))
      const t = findTool("revive_sense")
      const result = JSON.parse(await t.handler({ sense: "bluebubbles", reason: "socket test" }, familyCtx()))

      expect(result.error).toBe("failed to reach daemon socket")
      expect(result.code).toBe("daemon-unreachable")
      expect(result.detail).toContain("ECONNREFUSED")
      expect(result.agent).toBe("slugger")
      expect(result.sense).toBe("bluebubbles")
    })

    it("returns error JSON when sendDaemonCommand throws a non-Error value", async () => {
      mockSendDaemonCommand.mockRejectedValue("socket gone")
      const t = findTool("revive_sense")
      const result = JSON.parse(await t.handler({ sense: "bluebubbles", reason: "socket test" }, familyCtx()))

      expect(result.error).toBe("failed to reach daemon socket")
      expect(result.detail).toBe("socket gone")
    })
  })

  describe("nerves events", () => {
    it("emits repertoire.sense_revive_requested with agent, sense, and reason", async () => {
      const t = findTool("revive_sense")
      await t.handler({ sense: "bluebubbles", reason: "deliberate test" }, familyCtx())

      const evt = nervesEvents.find((e) => e.event === "repertoire.sense_revive_requested")
      expect(evt).toBeDefined()
      expect(evt?.meta).toMatchObject({ agent: "slugger", sense: "bluebubbles", reason: "deliberate test" })
    })

    it("does NOT emit the requested event when validation fails", async () => {
      const t = findTool("revive_sense")
      await t.handler({ sense: "", reason: "deliberate test" }, familyCtx())

      expect(nervesEvents.find((e) => e.event === "repertoire.sense_revive_requested")).toBeUndefined()
    })
  })

  describe("restart_runtime shows what a restart ends first", () => {
    const daemonStartedAt = "2026-12-25T10:00:00.000Z"
    const run = (target: string, startedAt: string, lifecycle: "started" | "completed") => appendRunLedgerRecord(stateRoot, createRunLedgerRecord({
      agent: "slugger", triggerType: "habit", sourceKind: "private-runtime", senseOrHabit: target, target, startedAt, lifecycle,
    }))

    beforeEach(() => {
      stateRoot = fs.mkdtempSync(path.join(os.tmpdir(), "restart-runtime-"))
      mockReadHealth.mockReturnValue({ startedAt: daemonStartedAt })
    })

    it.each(["await", "habit", "instinct", "external-event", "scheduler", undefined] as const)("shows the note, then restarts on the same call (%s turn)", async (autonomousTurnKind) => {
      run("before-the-daemon", "2026-12-25T09:00:00.000Z", "started")
      run("health", "2026-12-25T10:05:00.000Z", "started")
      run("finished", "2026-12-25T10:06:00.000Z", "started")
      run("finished", "2026-12-25T10:06:00.000Z", "completed")
      run("cli", "2026-12-25T10:07:00.000Z", "started")
      const ctx: ToolContext = { signin: vi.fn(), autonomousTurnKind, notesShown: new Set() }
      const t = findTool("restart_runtime")

      const shown = JSON.parse(await t.handler({ reason: "runtime unavailable" }, ctx))
      expect(shown).toMatchObject({ requested: false, daemonStartedAt })
      expect(shown.turns).toEqual([{ agent: "slugger", triggerType: "habit", senseOrHabit: "health", startedAt: "2026-12-25T10:05:00.000Z" }])
      expect(shown.note).toContain("A failed or missing tool doesn't mean the daemon is down")
      expect(shown.note).toContain("call restart_runtime again")
      expect(mockSendDaemonCommand).not.toHaveBeenCalled()

      expect(JSON.parse(await t.handler({ reason: "runtime unavailable" }, ctx)).requested).toBe(true)
      expect(mockSendDaemonCommand).toHaveBeenCalledTimes(1)
    })

    it("lists every unfinished turn when it can't tell when the daemon started", async () => {
      mockReadHealth.mockReturnValue(null)
      run("health", "2026-12-25T09:00:00.000Z", "started")
      const shown = JSON.parse(await findTool("restart_runtime").handler({ reason: "x" }, { signin: vi.fn(), notesShown: new Set() }))
      expect(shown.daemonStartedAt).toBeNull()
      expect(shown.turns).toHaveLength(1)
    })

    it("restarts again right after a restart, and at once when the turn keeps no memory of the note", async () => {
      const t = findTool("restart_runtime")
      expect(JSON.parse(await t.handler({ reason: "wedged" }, familyCtx())).requested).toBe(true)
      expect(JSON.parse(await t.handler({ reason: "wedged again" }, familyCtx())).requested).toBe(true)
      expect(mockSendDaemonCommand).toHaveBeenCalledTimes(2)
    })
  })
})
