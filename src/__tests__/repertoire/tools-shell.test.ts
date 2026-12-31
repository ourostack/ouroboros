import { describe, it, expect, vi, beforeEach, afterEach } from "vitest"

vi.mock("fs", () => ({
  // The guard's realpath walk: nothing in this file is a link.
  realpathSync: Object.assign(vi.fn((p: string) => p), { native: vi.fn((p: string) => p) }),
  existsSync: vi.fn(),
  readFileSync: vi.fn(),
  writeFileSync: vi.fn(),
  readdirSync: vi.fn(),
  mkdirSync: vi.fn(),
  rmSync: vi.fn(),
}))

// Hard-mock the daemon socket client. The runtime guard in socket-client.ts
// already prevents real socket calls under vitest (by detecting process.argv),
// but the explicit mock lets tests that care assert on call counts and avoids
// the per-file allowlist in test-isolation.contract.test.ts.
vi.mock("../../heart/daemon/socket-client", () => ({
  DEFAULT_DAEMON_SOCKET_PATH: "/tmp/ouroboros-test-mock.sock",
  sendDaemonCommand: vi.fn().mockResolvedValue({ ok: true }),
  checkDaemonSocketAlive: vi.fn().mockResolvedValue(false),
  requestInnerWake: vi.fn().mockResolvedValue(null),
}))

vi.mock("child_process", () => ({
  exec: vi.fn(),
  execFile: vi.fn(),
  spawnSync: vi.fn(),
  spawn: vi.fn(),
}))

// stop-process-tree.test.ts covers it, with real processes.
vi.mock("../../repertoire/stop-process-tree", () => ({
  endWithUs: vi.fn(() => vi.fn()),
  groupRemains: vi.fn(() => true),
  inLaunchdJob: vi.fn(() => false),
  stopProcessTree: vi.fn(async () => undefined),
}))

const habitOver = vi.hoisted(() => vi.fn())
// habit-commands.test.ts covers it, with real processes.
vi.mock("../../repertoire/habit-commands", () => ({
  habitCommandStarted: vi.fn(() => habitOver),
}))

// running-commands.test.ts covers it, with real processes.
vi.mock("../../repertoire/running-commands", () => ({
  commandIsKept: vi.fn(() => false),
  commandStarted: vi.fn(() => vi.fn()),
  commandsHaveEnded: vi.fn(() => false),
}))

vi.mock("../../repertoire/skills", () => ({
  listSkills: vi.fn(),
  loadSkill: vi.fn(),
}))

// Use real shell-sessions module (not mocked) so we test actual behavior
// But we mock child_process.spawn which it uses internally

vi.mock("../../repertoire/graph-client", () => ({
  getProfile: vi.fn(),
  graphRequest: vi.fn(),
}))

vi.mock("../../repertoire/ado-client", () => ({
  queryWorkItems: vi.fn(),
  adoRequest: vi.fn(),
  discoverOrganizations: vi.fn(),
}))

vi.mock("../../repertoire/github-client", () => ({
  githubRequest: vi.fn(),
}))

const mockTaskModule = {
  getBoard: vi.fn(),
  createTask: vi.fn(),
  updateStatus: vi.fn(),
  boardStatus: vi.fn(),
  boardAction: vi.fn(),
  boardDeps: vi.fn(),
  boardSessions: vi.fn(),
}


vi.mock("../../heart/identity", () => {
  const DEFAULT_AGENT_CONTEXT = {
    maxTokens: 80000,
    contextMargin: 20,
  }
  return {
    DEFAULT_AGENT_CONTEXT,
    loadAgentConfig: vi.fn(() => ({
      name: "testagent",
      provider: "minimax",
      context: { ...DEFAULT_AGENT_CONTEXT },
    })),
    getAgentName: vi.fn(() => "testagent"),
    getAgentRoot: vi.fn(() => "/mock/repo/testagent"),
    getRepoRoot: vi.fn(() => "/mock/repo"),
    getAgentRepoWorkspacesRoot: vi.fn(() => "/mock/repo/testagent/state/workspaces"),
    HARNESS_CANONICAL_REPO_URL: "https://github.com/ourostack/ouroboros.git",
    resetIdentity: vi.fn(),
  }
})

import { exec, execFile, spawn } from "child_process"
import { getAgentName, getAgentRoot, loadAgentConfig } from "../../heart/identity"
import { EventEmitter } from "events"
import { getEventListeners } from "node:events"
import { PassThrough } from "node:stream"
import { resetShellSessions } from "../../repertoire/shell-sessions"
import { habitCommandStarted } from "../../repertoire/habit-commands"
import { commandIsKept, commandsHaveEnded } from "../../repertoire/running-commands"
import { endWithUs, groupRemains, stopProcessTree } from "../../repertoire/stop-process-tree"

const SHELL_OWNER = { agentName: "testagent", agentRoot: "/mock/repo/testagent" }

function mockShellOutput(output: string) {
  vi.mocked(exec).mockImplementation(((_command, _options, callback) => {
    queueMicrotask(() => callback(null, output, ""))
    return {}
  }) as typeof exec)
}

/** The shell a call with a context starts: it prints what `output` makes of the command, and ends well. */
function spawnPrinting(output: (command: string) => string) {
  vi.mocked(spawn).mockImplementation(((_file: string, args: string[]) => {
    const child = Object.assign(new EventEmitter(), { stdout: new EventEmitter(), stderr: new EventEmitter() })
    queueMicrotask(() => {
      child.stdout.emit("data", Buffer.from(output(args.at(-1)!)))
      child.emit("close", 0, null)
    })
    return child
  }) as never)
}

describe("shell tool", () => {
  let execTool: (name: string, args: any, ctx?: any) => Promise<string>

  it.each(["missing-name", "missing-root", "missing-both"].flatMap((missing) => ["shell", "shell_status", "shell_tail"].map((name) => ({ missing, name }))))(
    "refuses $name before borrowing ambient ownership: $missing",
    async ({ missing, name }) => {
      const { shellToolDefinitions } = await import("../../repertoire/tools-shell")
      const tool = shellToolDefinitions.find((entry) => entry.tool.function.name === name)!
      const context = {
        signin: async () => undefined,
        ...(missing === "missing-name" || missing === "missing-both" ? {} : { agentName: "owner-a" }),
        ...(missing === "missing-root" || missing === "missing-both" ? {} : { agentRoot: "/bundles/a.ouro" }),
        relationshipAuthorization: {
          advertisedToolNames: [name], authorizedContextScopes: [],
          authorizeTool: () => ({ allowed: true as const, receiptId: "fixture" }),
        },
      }
      vi.mocked(getAgentName).mockClear()
      vi.mocked(getAgentRoot).mockClear()
      vi.mocked(loadAgentConfig).mockClear()
      vi.mocked(spawn).mockClear()
      mockShellOutput("wrong ambient output")
      await expect(Promise.resolve().then(() => tool.handler({ command: "printf fixture", id: "foreign" }, context)))
        .rejects.toThrow(/explicit.*owner|owner.*required/i)
      expect(getAgentName).not.toHaveBeenCalled()
      expect(getAgentRoot).not.toHaveBeenCalled()
      expect(loadAgentConfig).not.toHaveBeenCalled()
      expect(spawn).not.toHaveBeenCalled()
      expect(exec).not.toHaveBeenCalled()
    },
  )

  afterEach(() => {
    vi.restoreAllMocks()
  })

  beforeEach(async () => {
    vi.resetModules()
    resetShellSessions()
    vi.mocked(exec).mockReset()
    vi.mocked(loadAgentConfig).mockReset().mockReturnValue({
      name: "testagent",
      provider: "minimax",
      context: { maxTokens: 80000, contextMargin: 20 },
    } as any)
    mockTaskModule.getBoard.mockReset().mockReturnValue({
      compact: "[Tasks] drafting:0 processing:0 validating:0 collaborating:0 paused:0 blocked:0 done:0",
      full: "no tasks found",
      byStatus: { drafting: [], processing: [], validating: [], collaborating: [], paused: [], blocked: [], done: [], cancelled: [] },
      actionRequired: [],
      unresolvedDependencies: [],
      activeSessions: [],
    })
    mockTaskModule.createTask.mockReset()
    mockTaskModule.updateStatus.mockReset()
    mockTaskModule.boardStatus.mockReset().mockReturnValue([])
    mockTaskModule.boardAction.mockReset().mockReturnValue([])
    mockTaskModule.boardDeps.mockReset().mockReturnValue([])
    mockTaskModule.boardSessions.mockReset().mockReturnValue([])
    const config = await import("../../heart/config")
    config.resetConfigCache()
    const tools = await import("../../repertoire/tools")
    execTool = tools.execTool
  })

  // ── Unit 3.1a: Configurable Shell Timeout ──

  describe("configurable timeout", () => {
    it.each([false, true])("surfaces unavailable explicit-owner configuration without a foreground effect: explicit=%s", async (explicit) => {
      const error = new Error("configuration unavailable")
      vi.mocked(loadAgentConfig).mockImplementation(() => { throw error })
      mockShellOutput("legacy foreground")
      if (explicit) {
        await expect(execTool("shell", { command: "pwd" }, { ...SHELL_OWNER, signin: async () => undefined })).rejects.toBe(error)
        expect(exec).not.toHaveBeenCalled()
        expect(spawn).not.toHaveBeenCalled()
      } else {
        expect(await execTool("shell", { command: "pwd" })).toBe("legacy foreground")
        expect(exec).toHaveBeenCalledWith("pwd", expect.objectContaining({ timeout: 30000 }), expect.any(Function))
      }
    })

    it("keeps legacy root-only context while naming its ambient owner explicitly", async () => {
      spawnPrinting(() => "legacy foreground")
      await execTool("shell", { command: "pwd" }, { signin: async () => undefined, agentRoot: "/legacy/root" })
      expect(loadAgentConfig).toHaveBeenCalledWith({ agentName: "testagent", agentRoot: "/legacy/root" })
    })

    it("shell tool schema includes optional timeout_ms parameter", async () => {
      const toolsBase = await import("../../repertoire/tools-base")
      const shellDef = toolsBase.baseToolDefinitions.find(
        (d) => d.tool.function.name === "shell",
      )
      expect(shellDef).toBeDefined()
      const props = shellDef!.tool.function.parameters?.properties as any
      expect(props.timeout_ms).toBeDefined()
      expect(props.timeout_ms.type).toBe("number")
      expect(props.timeout_ms.description).toContain("Timeout in milliseconds")
    })

    it("uses default timeout (30000ms) when no timeout_ms provided", async () => {
      mockShellOutput("ok")
      await execTool("shell", { command: "echo hi" })
      expect(exec).toHaveBeenCalledWith("echo hi", expect.objectContaining({ timeout: 30000 }), expect.any(Function))
    })

    it("uses custom timeout_ms when provided", async () => {
      mockShellOutput("ok")
      await execTool("shell", { command: "sleep 5", timeout_ms: "60000" })
      expect(exec).toHaveBeenCalledWith("sleep 5", expect.objectContaining({ timeout: 60000 }), expect.any(Function))
    })

    it("clamps timeout_ms to maximum cap of 600000ms", async () => {
      mockShellOutput("ok")
      await execTool("shell", { command: "long-task", timeout_ms: "999999" })
      expect(exec).toHaveBeenCalledWith("long-task", expect.objectContaining({ timeout: 600000 }), expect.any(Function))
    })

    it("uses default timeout when timeout_ms is 0", async () => {
      mockShellOutput("ok")
      await execTool("shell", { command: "echo hi", timeout_ms: "0" })
      expect(exec).toHaveBeenCalledWith("echo hi", expect.objectContaining({ timeout: 30000 }), expect.any(Function))
    })

    it("uses default timeout when timeout_ms is negative", async () => {
      mockShellOutput("ok")
      await execTool("shell", { command: "echo hi", timeout_ms: "-5000" })
      expect(exec).toHaveBeenCalledWith("echo hi", expect.objectContaining({ timeout: 30000 }), expect.any(Function))
    })

    it("uses agent config shell.defaultTimeout when set", async () => {
      vi.mocked(loadAgentConfig).mockReturnValue({
        name: "testagent",
        provider: "minimax",
        context: { maxTokens: 80000, contextMargin: 20 },
        shell: { defaultTimeout: 45000 },
      } as any)
      // Re-import to pick up new config
      vi.resetModules()
      const config = await import("../../heart/config")
      config.resetConfigCache()
      const tools = await import("../../repertoire/tools")
      mockShellOutput("ok")
      await tools.execTool("shell", { command: "echo hi" })
      expect(exec).toHaveBeenCalledWith("echo hi", expect.objectContaining({ timeout: 45000 }), expect.any(Function))
    })

    it("timeout_ms overrides agent config default", async () => {
      vi.mocked(loadAgentConfig).mockReturnValue({
        name: "testagent",
        provider: "minimax",
        context: { maxTokens: 80000, contextMargin: 20 },
        shell: { defaultTimeout: 45000 },
      } as any)
      vi.resetModules()
      const config = await import("../../heart/config")
      config.resetConfigCache()
      const tools = await import("../../repertoire/tools")
      mockShellOutput("ok")
      await tools.execTool("shell", { command: "echo hi", timeout_ms: "10000" })
      expect(exec).toHaveBeenCalledWith("echo hi", expect.objectContaining({ timeout: 10000 }), expect.any(Function))
    })

    it("agent config defaultTimeout is also capped at 600000ms", async () => {
      vi.mocked(loadAgentConfig).mockReturnValue({
        name: "testagent",
        provider: "minimax",
        context: { maxTokens: 80000, contextMargin: 20 },
        shell: { defaultTimeout: 900000 },
      } as any)
      vi.resetModules()
      const config = await import("../../heart/config")
      config.resetConfigCache()
      const tools = await import("../../repertoire/tools")
      mockShellOutput("ok")
      await tools.execTool("shell", { command: "echo hi" })
      expect(exec).toHaveBeenCalledWith("echo hi", expect.objectContaining({ timeout: 600000 }), expect.any(Function))
    })
  })

  describe("stopping a foreground turn", () => {
    const platform = Object.getOwnPropertyDescriptor(process, "platform")!
    afterEach(() => {
      Object.defineProperty(process, "platform", platform)
      vi.useRealTimers()
    })

    async function fixture(os: NodeJS.Platform = "linux", pid = 12345, pipe: PassThrough | null | undefined = undefined) {
      const { shellToolDefinitions } = await import("../../repertoire/tools-shell")
      const { ChildProcess } = await vi.importActual<typeof import("child_process")>("child_process")
      const child = Object.assign(new ChildProcess(), {
        pid, stdout: pipe === null ? null! : new PassThrough(), stderr: pipe === null ? null! : new PassThrough(), exitCode: null, signalCode: null, unref: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValueOnce(child)
      const kill = vi.mocked(stopProcessTree).mockReset().mockResolvedValue(undefined)
      const controller = new AbortController()
      Object.defineProperty(process, "platform", { value: os })
      const result = shellToolDefinitions[0].handler({ command: "fixture" }, { signin: async () => undefined, signal: controller.signal })
      return { child, controller, kill, result }
    }

    it("does not signal a group if the shell failed to start", async () => {
      const { child, controller, kill, result } = await fixture("linux", 0)
      controller.abort()
      child.emit("error", Object.assign(new Error(), { code: "ENOENT" }))
      child.emit("close", -2, null)
      await expect(result).rejects.toThrow("command-not-started")
      expect(kill).not.toHaveBeenCalled()
    })

    it("says a command could not start when Node gives it no pipes", async () => {
      const { child, controller, result } = await fixture("linux", 0, null)
      child.emit("error", Object.assign(new Error(), { code: "EMFILE" }))
      await expect(result).rejects.toThrow("command-not-started")
      expect(getEventListeners(controller.signal, "abort")).toHaveLength(0)
    })

    it("leaves a command running when it outlives this process", async () => {
      const { child, controller, kill, result } = await fixture()
      vi.mocked(commandIsKept).mockReturnValueOnce(true)
      controller.abort()
      child.stdout.write("replaced it")
      child.emit("close", 0, null)
      expect(await result).toBe("replaced it")
      expect(kill).not.toHaveBeenCalled()
    })

    it("stops a habit's command when asked, and keeps its record when that fails", async () => {
      const { shellToolDefinitions } = await import("../../repertoire/tools-shell")
      const { child, controller, result } = await fixture()
      child.emit("close", 0, null)
      await result
      expect(habitCommandStarted).not.toHaveBeenCalled()
      controller.abort()

      const habit = { signin: async () => undefined, habitSession: { habitName: "daily" } } as never
      for (const [stopError, ended] of [[undefined, true], [new Error("denied"), false]] as const) {
        const { ChildProcess } = await vi.importActual<typeof import("child_process")>("child_process")
        vi.mocked(spawn).mockReturnValueOnce(Object.assign(new ChildProcess(), { pid: 43, stdout: new PassThrough(), stderr: new PassThrough(), exitCode: null, signalCode: null, unref: vi.fn() }) as never)
        if (stopError) vi.mocked(stopProcessTree).mockRejectedValueOnce(stopError)
        const run = shellToolDefinitions[0].handler({ command: "fixture" }, habit)
        expect(habitCommandStarted).toHaveBeenLastCalledWith("testagent", "daily", 43, expect.any(Function))
        vi.mocked(habitCommandStarted).mock.lastCall![3]()
        await expect(run).rejects.toThrow(stopError ? "could not stop the command" : "command-cancelled")
        expect(habitOver).toHaveBeenLastCalledWith(ended)
      }

      vi.mocked(spawn).mockClear()
      vi.mocked(commandsHaveEnded).mockReturnValueOnce(true)
      await expect(shellToolDefinitions[0].handler({ command: "fixture" }, habit)).rejects.toThrow("did not start")
      expect(spawn).not.toHaveBeenCalled()
    })

    it("still accepts a stop when the owner's default disables the timeout", async () => {
      vi.useFakeTimers()
      vi.mocked(loadAgentConfig).mockReturnValueOnce({ ...loadAgentConfig(), shell: { defaultTimeout: 0 } })
      const { child, controller, kill, result } = await fixture()
      await vi.advanceTimersByTimeAsync(100)
      expect(kill).not.toHaveBeenCalled()
      controller.abort()
      child.emit("close", null, "SIGKILL")
      await expect(result).rejects.toThrow("command-cancelled")
    })

    it("reports a failed stop instead of claiming the command stopped", async () => {
      const { controller, kill, result } = await fixture()
      kill.mockRejectedValueOnce(Object.assign(new Error("denied"), { code: "EPERM" }))
      controller.abort()
      await expect(result).rejects.toThrow(/the turn was cancelled, but could not stop.*denied/)
    })

    it("names the timeout when what ran past it could not be stopped", async () => {
      vi.useFakeTimers()
      const { kill, result } = await fixture()
      kill.mockRejectedValueOnce(new Error("denied"))
      const said = expect(result).rejects.toThrow(/ran past 30000 ms, but could not stop.*denied/)
      await vi.advanceTimersByTimeAsync(30000)
      await said
    })

    it("names the overflow when what overflowed could not be stopped", async () => {
      const { child, kill, result } = await fixture()
      kill.mockRejectedValueOnce(new Error("denied"))
      child.stderr.write(Buffer.alloc(16 * 1024 * 1024 + 1, "a"))
      await expect(result).rejects.toThrow(/exceeded the output buffer, but could not stop.*denied/)
    })

    it("does not signal a group that emptied after its shell ended", async () => {
      const { controller, kill, child, result } = await fixture()
      child.emit("exit", 0, null)
      Object.assign(child, { exitCode: 0 })
      vi.mocked(groupRemains).mockReturnValueOnce(false)
      controller.abort()
      await expect(result).rejects.toThrow(/still holds its output open/)
      expect(kill).not.toHaveBeenCalled()
    })

    it("says so when only a process it can't trace holds the output open", async () => {
      const { controller, kill, child, result } = await fixture()
      vi.mocked(groupRemains).mockReturnValueOnce(false)
      child.emit("exit", 0, null)
      controller.abort()
      await expect(result).rejects.toThrow(/could not stop.*still holds its output open/)
      expect(kill).not.toHaveBeenCalled()
      expect(vi.mocked(endWithUs).mock.results.at(-1)!.value).toHaveBeenCalled()
    })

    it("keeps the output bound and the first stop reason when cancellation follows overflow", async () => {
      const { writeFileSync } = await import("fs")
      const { controller, kill, child, result } = await fixture()
      const limit = 16 * 1024 * 1024
      child.stdout.write(Buffer.alloc(limit + 1, "a"))
      child.stdout.emit("data", Buffer.from("should not reach the saved output"))
      controller.abort()
      child.emit("close", null, "SIGKILL")
      await expect(result).rejects.toThrow(/exceeded the output buffer/)
      expect(vi.mocked(writeFileSync).mock.lastCall?.[1]).toHaveLength(limit)
      expect(kill).toHaveBeenCalledExactlyOnceWith(child.pid)
    })

    it.each([true, false])("targets only the child's tree on Windows and reports failure (stopped: %s)", async (stopped) => {
      const { controller, kill, child, result } = await fixture("win32")
      controller.abort()
      expect(kill).not.toHaveBeenCalled()
      expect(execFile).toHaveBeenCalledWith(expect.stringMatching(/\\System32\\taskkill\.exe$/), ["/PID", String(child.pid), "/T", "/F"], expect.objectContaining({ windowsHide: true }), expect.any(Function))
      const callback = vi.mocked(execFile).mock.lastCall!.at(-1)
      if (typeof callback === "function") callback(stopped ? null : new Error("denied"), "", "")
      child.emit("close", 1, null)
      await expect(result).rejects.toThrow(stopped ? "command-cancelled" : "could not stop")
    })

    it("does not pass an exited shell's PID to taskkill", async () => {
      const { controller, child, result } = await fixture("win32")
      vi.mocked(execFile).mockClear()
      Object.assign(child, { exitCode: 0 })
      controller.abort()
      expect(execFile).not.toHaveBeenCalled()
      await expect(result).rejects.toThrow("the shell has already exited")
    })
  })

  // ── Unit 3.2a: Background Shell Mode ──

  describe("background mode", () => {
    it("confines each process record to the initiating name and root before projecting output", async () => {
      const shellSessions = await import("../../repertoire/shell-sessions")
      const owner = { agentName: "owner-a", agentRoot: "/bundles/a.ouro" }
      const originalOwner = { ...owner }
      const other = { agentName: "owner-b", agentRoot: "/bundles/b.ouro" }
      const proc = Object.assign(new EventEmitter(), {
        pid: 90123, stdout: new EventEmitter(), stderr: new EventEmitter(), kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(proc as ReturnType<typeof spawn>)
      const a = shellSessions.spawnBackgroundShell("private command a", owner)
      const b = shellSessions.spawnBackgroundShell("private command b", other)
      proc.stdout.emit("data", Buffer.from("private output"))
      owner.agentRoot = other.agentRoot

      expect(shellSessions.listShellSessions(originalOwner).map((entry) => entry.id)).toEqual([a.id])
      for (const wrong of [other, owner, { ...originalOwner, agentName: other.agentName }]) {
        expect(shellSessions.getShellSession(a.id, wrong)).toBeUndefined()
        expect(shellSessions.tailShellSession(a.id, wrong)).toBeUndefined()
      }
      expect(shellSessions.getShellSession(a.id, originalOwner)?.command).toBe("private command a")
      expect(shellSessions.tailShellSession(a.id, originalOwner)).toBe("private output")
      expect(shellSessions.listShellSessions(other).map((entry) => entry.id)).toEqual([b.id])
      expect(JSON.stringify(shellSessions.getShellSession(a.id, originalOwner))).not.toContain(originalOwner.agentRoot)
      expect(JSON.stringify(shellSessions.getShellSession(a.id, originalOwner))).not.toContain(originalOwner.agentName)
      shellSessions.resetShellSessions()
    })

    it("reauthorizes status and tail before reading the process registry", async () => {
      const shellSessions = await import("../../repertoire/shell-sessions")
      const { shellToolDefinitions } = await import("../../repertoire/tools-shell")
      const list = vi.spyOn(shellSessions, "listShellSessions")
      const get = vi.spyOn(shellSessions, "getShellSession")
      const tail = vi.spyOn(shellSessions, "tailShellSession")
      const context = {
        ...SHELL_OWNER, signin: async () => undefined,
        toolSelection: { ordinary: shellToolDefinitions, engine: [] },
        relationshipAuthorization: {
          profileId: "test-owner", authorizedContextScopes: [],
          advertisedToolNames: ["shell_status", "shell_tail"],
          authorizeTool: vi.fn(() => ({ allowed: false as const, reason: "revoked" })),
        },
      }
      expect(await execTool("shell_status", {}, context)).toContain("revoked")
      expect(await execTool("shell_status", { id: "owned" }, context)).toContain("revoked")
      expect(await execTool("shell_tail", { id: "owned" }, context)).toContain("revoked")
      expect(list).not.toHaveBeenCalled()
      expect(get).not.toHaveBeenCalled()
      expect(tail).not.toHaveBeenCalled()
    })

    it("uses the initiating owner's shell defaults rather than the ambient config", async () => {
      vi.mocked(loadAgentConfig).mockImplementation((owner) => ({
        name: "testagent", provider: "minimax", context: { maxTokens: 80000, contextMargin: 20 },
        shell: { defaultTimeout: owner?.agentRoot === "/bundles/a.ouro" ? 47000 : 30000 },
      }) as ReturnType<typeof loadAgentConfig>)
      spawnPrinting(() => "owned foreground")
      const timer = vi.spyOn(globalThis, "setTimeout")
      const owner = { agentName: "owner-a", agentRoot: "/bundles/a.ouro" }
      expect(await execTool("shell", { command: "pwd" }, { ...owner, signin: async () => undefined })).toBe("owned foreground")
      expect(loadAgentConfig).toHaveBeenCalledWith(owner)
      expect(timer).toHaveBeenCalledWith(expect.any(Function), 47000)
      timer.mockRestore()
    })

    it("shell tool schema includes optional background parameter", async () => {
      const toolsBase = await import("../../repertoire/tools-base")
      const shellDef = toolsBase.baseToolDefinitions.find(
        (d) => d.tool.function.name === "shell",
      )
      expect(shellDef).toBeDefined()
      const props = shellDef!.tool.function.parameters?.properties as any
      expect(props.background).toBeDefined()
      expect(props.background.type).toBe("boolean")
    })

    it("background=true returns immediately with process ID and status", async () => {
      const mockProc = Object.assign(new EventEmitter(), {
        pid: 12345,
        stdout: Object.assign(new EventEmitter(), { on: vi.fn() }),
        stderr: Object.assign(new EventEmitter(), { on: vi.fn() }),
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      const result = await execTool("shell", { command: "sleep 100", background: true })
      const parsed = JSON.parse(result)
      expect(parsed.id).toBeDefined()
      expect(typeof parsed.id).toBe("string")
      expect(parsed.command).toBe("sleep 100")
      expect(parsed.status).toBe("running")
    })

    it("non-background execution still returns the completed command output", async () => {
      mockShellOutput("sync output")
      const result = await execTool("shell", { command: "echo hi" })
      expect(result).toBe("sync output")
      expect(exec).toHaveBeenCalled()
    })

    it("shell_status tool is registered", async () => {
      const toolsBase = await import("../../repertoire/tools-base")
      const statusDef = toolsBase.baseToolDefinitions.find(
        (d) => d.tool.function.name === "shell_status",
      )
      expect(statusDef).toBeDefined()
      expect(statusDef!.tool.function.parameters?.properties).toHaveProperty("id")
    })

    it("shell_tail tool is registered", async () => {
      const toolsBase = await import("../../repertoire/tools-base")
      const tailDef = toolsBase.baseToolDefinitions.find(
        (d) => d.tool.function.name === "shell_tail",
      )
      expect(tailDef).toBeDefined()
      expect(tailDef!.tool.function.parameters?.properties).toHaveProperty("id")
      expect(tailDef!.tool.function.parameters?.required).toContain("id")
    })

    it("shell_status without id lists all background processes", async () => {
      // Start a background process first
      const mockProc = Object.assign(new EventEmitter(), {
        pid: 99999,
        stdout: Object.assign(new EventEmitter(), { on: vi.fn() }),
        stderr: Object.assign(new EventEmitter(), { on: vi.fn() }),
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)
      await execTool("shell", { command: "sleep 100", background: true })

      const result = await execTool("shell_status", {})
      const parsed = JSON.parse(result)
      expect(Array.isArray(parsed)).toBe(true)
      expect(parsed.length).toBeGreaterThanOrEqual(1)
      expect(parsed[0]).toHaveProperty("id")
      expect(parsed[0]).toHaveProperty("command")
      expect(parsed[0]).toHaveProperty("status")
    })

    it("shell_status with id returns specific process info", async () => {
      const mockProc = Object.assign(new EventEmitter(), {
        pid: 11111,
        stdout: Object.assign(new EventEmitter(), { on: vi.fn() }),
        stderr: Object.assign(new EventEmitter(), { on: vi.fn() }),
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)
      const bgResult = await execTool("shell", { command: "sleep 50", background: true })
      const { id } = JSON.parse(bgResult)

      const result = await execTool("shell_status", { id })
      const parsed = JSON.parse(result)
      expect(parsed.id).toBe(id)
      expect(parsed.command).toBe("sleep 50")
      expect(parsed.status).toBe("running")
    })

    it("shell_status with unknown id returns not found", async () => {
      const result = await execTool("shell_status", { id: "nonexistent-id" })
      expect(result).toContain("not found")
    })

    it("shell_tail returns recent output from background process", async () => {
      const stdoutEmitter = new EventEmitter()
      const stderrEmitter = new EventEmitter()
      const mockProc = Object.assign(new EventEmitter(), {
        pid: 22222,
        stdout: stdoutEmitter,
        stderr: stderrEmitter,
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)
      await execTool("shell", { command: "echo hello", background: true })

      // Simulate stdout data
      stdoutEmitter.emit("data", Buffer.from("hello world\n"))

      const toolsBase = await import("../../repertoire/tools-base")
      const tailDef = toolsBase.baseToolDefinitions.find(
        (d) => d.tool.function.name === "shell_tail",
      )
      expect(tailDef).toBeDefined()
    })

    it("shell_tail with unknown id returns not found", async () => {
      const result = await execTool("shell_tail", { id: "nonexistent-id" })
      expect(result).toContain("not found")
    })

    it("shell_tail returns buffered stdout from background process", async () => {
      const { spawnBackgroundShell, tailShellSession } = await import("../../repertoire/shell-sessions")
      const stdoutEmitter = new EventEmitter()
      const stderrEmitter = new EventEmitter()
      const procEmitter = new EventEmitter()
      const mockProc = Object.assign(procEmitter, {
        pid: 33333,
        stdout: stdoutEmitter,
        stderr: stderrEmitter,
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      const session = spawnBackgroundShell("echo test", SHELL_OWNER)

      // Simulate stdout data
      stdoutEmitter.emit("data", Buffer.from("line one\nline two\n"))

      const output = tailShellSession(session.id, SHELL_OWNER)
      expect(output).toContain("line one")
      expect(output).toContain("line two")
    })

    it("process close event updates status to exited with exit code", async () => {
      const { spawnBackgroundShell, getShellSession } = await import("../../repertoire/shell-sessions")
      const stdoutEmitter = new EventEmitter()
      const stderrEmitter = new EventEmitter()
      const procEmitter = new EventEmitter()
      const mockProc = Object.assign(procEmitter, {
        pid: 44444,
        stdout: stdoutEmitter,
        stderr: stderrEmitter,
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      const session = spawnBackgroundShell("exit 0", SHELL_OWNER)
      expect(session.status).toBe("running")

      // Simulate process close
      procEmitter.emit("close", 0)

      const updated = getShellSession(session.id, SHELL_OWNER)
      expect(updated!.status).toBe("exited")
      expect(updated!.exitCode).toBe(0)
    })

    it("resetShellSessions kills running processes and clears map", async () => {
      const shellSessions = await import("../../repertoire/shell-sessions")
      const procEmitter = new EventEmitter()
      const mockKill = vi.fn()
      const mockProc = Object.assign(procEmitter, {
        pid: 55555,
        stdout: new EventEmitter(),
        stderr: new EventEmitter(),
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: mockKill,
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      shellSessions.spawnBackgroundShell("sleep 999", SHELL_OWNER)
      const before = shellSessions.listShellSessions(SHELL_OWNER)
      expect(before.length).toBe(1)

      shellSessions.resetShellSessions()
      expect(mockKill).toHaveBeenCalled()

      const after = shellSessions.listShellSessions(SHELL_OWNER)
      expect(after.length).toBe(0)
    })

    it("output buffer caps at MAX_OUTPUT_LINES", async () => {
      const shellSessions = await import("../../repertoire/shell-sessions")
      const stdoutEmitter = new EventEmitter()
      const procEmitter = new EventEmitter()
      const mockProc = Object.assign(procEmitter, {
        pid: 66666,
        stdout: stdoutEmitter,
        stderr: new EventEmitter(),
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      const session = shellSessions.spawnBackgroundShell("generate-lots", SHELL_OWNER)

      // Emit 250 lines (over the 200 cap)
      const bigOutput = Array.from({ length: 250 }, (_, i) => `line-${i}`).join("\n")
      stdoutEmitter.emit("data", Buffer.from(bigOutput))

      const output = shellSessions.tailShellSession(session.id, SHELL_OWNER, 300)
      const lines = output!.split("\n").filter((l) => l.length > 0)
      expect(lines.length).toBeLessThanOrEqual(200)
    })

    it("stderr output is also captured", async () => {
      const shellSessions = await import("../../repertoire/shell-sessions")
      const stdoutEmitter = new EventEmitter()
      const stderrEmitter = new EventEmitter()
      const procEmitter = new EventEmitter()
      const mockProc = Object.assign(procEmitter, {
        pid: 77777,
        stdout: stdoutEmitter,
        stderr: stderrEmitter,
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      const session = shellSessions.spawnBackgroundShell("some-cmd", SHELL_OWNER)
      stderrEmitter.emit("data", Buffer.from("error output\n"))

      const output = shellSessions.tailShellSession(session.id, SHELL_OWNER)
      expect(output).toContain("error output")
    })

    it("appendOutput skips leading empty lines when output is empty", async () => {
      const shellSessions = await import("../../repertoire/shell-sessions")
      const stdoutEmitter = new EventEmitter()
      const procEmitter = new EventEmitter()
      const mockProc = Object.assign(procEmitter, {
        pid: 90001,
        stdout: stdoutEmitter,
        stderr: new EventEmitter(),
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      const session = shellSessions.spawnBackgroundShell("cmd", SHELL_OWNER)

      // Emit data that splits into an empty first line (output is empty, line is empty -> skip)
      stdoutEmitter.emit("data", Buffer.from("\nfirst real line\n"))

      const output = shellSessions.tailShellSession(session.id, SHELL_OWNER)
      // The first empty line should be skipped, only "first real line" and trailing empty
      expect(output).not.toMatch(/^\n/)
    })

    it("resetShellSessions skips kill for already-exited processes", async () => {
      const shellSessions = await import("../../repertoire/shell-sessions")
      const procEmitter = new EventEmitter()
      const mockKill = vi.fn()
      const mockProc = Object.assign(procEmitter, {
        pid: 90002,
        stdout: new EventEmitter(),
        stderr: new EventEmitter(),
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: mockKill,
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      shellSessions.spawnBackgroundShell("done-cmd", SHELL_OWNER)
      // Simulate process exiting
      procEmitter.emit("close", 0)

      shellSessions.resetShellSessions()
      // kill should NOT have been called since process already exited
      expect(mockKill).not.toHaveBeenCalled()
    })

    it("shell_tail returns (no output yet) when buffer is empty", async () => {
      const shellSessions = await import("../../repertoire/shell-sessions")
      const procEmitter = new EventEmitter()
      const mockProc = Object.assign(procEmitter, {
        pid: 88888,
        stdout: new EventEmitter(),
        stderr: new EventEmitter(),
        stdin: { write: vi.fn(), end: vi.fn() },
        kill: vi.fn(),
      })
      vi.mocked(spawn).mockReturnValue(mockProc as any)

      const session = shellSessions.spawnBackgroundShell("silent-cmd", SHELL_OWNER)

      const result = await execTool("shell_tail", { id: session.id })
      expect(result).toBe("(no output yet)")
    })
  })

  // ── Unit 3.3a: Destructive Pattern Detection ──

  describe("destructive pattern detection", () => {
    it("detects rm -rf / as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("rm -rf /")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects rm -rf ~ as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("rm -rf ~")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects git push --force as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("git push --force")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects git reset --hard as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("git reset --hard")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects fork bomb as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns(":(){ :|:& };:")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects > /dev/sda as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("> /dev/sda")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects git clean -f as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("git clean -f")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects git branch -D as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("git branch -D feature/old")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects git checkout . as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("git checkout .")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("detects git stash drop as destructive", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("git stash drop")
      expect(patterns.length).toBeGreaterThan(0)
    })

    it("does NOT flag git push origin main (not destructive)", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("git push origin main")
      expect(patterns.length).toBe(0)
    })

    it("does NOT flag rm file.txt (single file, not recursive root)", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("rm file.txt")
      expect(patterns.length).toBe(0)
    })

    it("does NOT flag rm -rf ./build (scoped to project dir)", async () => {
      const { detectDestructivePatterns } = await import("../../repertoire/shell-sessions")
      const patterns = detectDestructivePatterns("rm -rf ./build")
      expect(patterns.length).toBe(0)
    })

    it("shell handler includes warning in result for destructive commands", async () => {
      mockShellOutput("pushed")
      const result = await execTool("shell", { command: "cd /mock/repo && git reset --hard HEAD~1" })
      expect(result).toContain("pushed")
      expect(result).toContain("destructive pattern detected")
    })

    it("shell handler does NOT block execution of destructive commands (friction only)", async () => {
      mockShellOutput("executed")
      const result = await execTool("shell", { command: "cd /mock/repo && git reset --hard HEAD~1" })
      // The command still executes (returns its output) -- detection is friction, not a gate
      expect(result).toContain("executed")
      expect(result).toContain("destructive pattern detected")
    })

    it("non-destructive commands have no warning appended", async () => {
      mockShellOutput("clean output")
      const result = await execTool("shell", { command: "echo hello" })
      expect(result).toBe("clean output")
      expect(result).not.toContain("destructive")
    })
  })
})
