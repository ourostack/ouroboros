import { describe, expect, it, vi } from "vitest"
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { getEventListeners } from "node:events"

vi.mock("../../heart/identity", () => ({
  DEFAULT_AGENT_CONTEXT: { maxTokens: 80000, contextMargin: 20 },
  getAgentName: () => "shell-fixture",
  getAgentRoot: () => tmpdir(),
  loadAgentConfig: () => ({ shell: { defaultTimeout: 30000 } }),
}))

import { runAgent, type ProviderRuntime } from "../../heart/core"
import { FrontendSessionService } from "../../heart/frontend-session-service"
import { withTurnExecutionLease } from "../../heart/turn-execution-lease"
import { execTool } from "../../repertoire/tools"
import { getShellSession, tailShellSession } from "../../repertoire/shell-sessions"
import { shellToolDefinitions } from "../../repertoire/tools-shell"

const shell = shellToolDefinitions.find(entry => entry.tool.function.name === "shell")!
const nodeCommand = (source: string) => `exec ${JSON.stringify(process.execPath)} -e '${source}'`

describe("foreground shell process boundary", () => {
  it("Stop frees the same chat for its next turn and ends the command, its child and a child in a session of its own", async () => {
    const home = mkdtempSync(join(tmpdir(), "shell-turn-"))
    const owner = { agentName: "shell-fixture", agentRoot: home, signin: async () => undefined }
    // `detached` is setsid on macOS and Linux, and a process group of its own on Windows.
    writeFileSync(join(home, "long.cjs"), `
      const { spawn } = require("node:child_process")
      const start = (detached) => spawn(process.execPath, ["-e", "setTimeout(() => {}, 60000)"], { detached, stdio: "inherit" }).pid
      process.stdout.write("started")
      require("node:fs").writeFileSync("ready", [process.pid, start(false), start(true)].join(" ") + ".")
      setTimeout(() => {}, 60000)
    `)
    const command = `"${process.execPath}" long.cjs`
    const call = (id: string, name: string, args: Record<string, string>) => ({
      content: "", outputItems: [], toolCalls: [{ id, name, arguments: JSON.stringify(args) }],
    })
    const output = vi.fn()
    const provider: ProviderRuntime = {
      id: "minimax", model: "shell-fixture", client: {}, capabilities: new Set(),
      streamTurn: vi.fn()
        .mockResolvedValueOnce(call("long", "shell", { command }))
        .mockResolvedValueOnce(call("next", "shell", { command: "echo ready" }))
        .mockResolvedValueOnce(call("answer", "settle", { answer: "ready", intent: "complete" })),
      appendToolOutput: output, resetTurnState: vi.fn(), ping: vi.fn(), classifyError: () => "unknown",
    }
    const service = new FrontendSessionService({
      runner: ({ signal, channel, userMessage }) => withTurnExecutionLease(async () => {
        const result = await runAgent([{ role: "user", content: userMessage }], {
          onModelStart: vi.fn(), onModelStreamStart: vi.fn(), onTextChunk: vi.fn(), onReasoningChunk: vi.fn(),
          onToolStart: vi.fn(), onToolEnd: vi.fn(), onError: vi.fn(),
        }, channel, signal, { providerRuntimeOverride: provider, toolContext: owner })
        return { response: "", turnOutcome: result.outcome, deliveries: [], deliveryFailures: [], ponderDeferred: false }
      }, signal),
    })
    const chat = { agent: owner.agentName, friendId: "fixture", channel: "cli" as const, sessionKey: "chat", ephemeral: true }
    const first = service.runTurn({ ...chat, turnId: "first", message: "Run the long command" })
    const pids = await vi.waitFor(() => {
      const ready = readFileSync(join(home, "ready"), "utf8").trim()
      expect(ready).toMatch(/^[1-9]\d* [1-9]\d* [1-9]\d*\.$/)
      return ready.slice(0, -1).split(" ").map(Number)
    }, { timeout: 10000 })
    for (const pid of pids) expect(process.kill(pid, 0)).toBe(true)
    const stoppedAt = performance.now()
    expect(service.cancelTurn("first")).toBe(true)
    expect((await first).outcome).toBe("aborted")
    expect(performance.now() - stoppedAt).toBeLessThan(2000)
    expect((await service.runTurn({ ...chat, turnId: "second", message: "Check again" })).outcome).toBe("settled")
    expect(output).toHaveBeenCalledWith("next", expect.stringMatching(/^ready\s*$/))
    expect(output).toHaveBeenCalledWith("long", expect.stringContaining("(code: command-cancelled)\nstdout:\nstarted"))
    await vi.waitFor(() => {
      for (const pid of pids) expect(() => process.kill(pid, 0)).toThrow(expect.objectContaining({ code: "ESRCH" }))
    }, { timeout: 3000 })
  }, 30000)

  it.skipIf(process.platform === "win32").each(["", "exec "])("Stop ends a program that starts its own session as the whole command: %ssetsid", async (exec) => {
    const home = mkdtempSync(join(tmpdir(), "shell-setsid-"))
    writeFileSync(join(home, "own.cjs"), 'require("node:fs").writeFileSync("ready", process.pid + "."); setTimeout(() => {}, 60000)')
    // macOS has no setsid: this does the same, which is to fork only when it leads its group.
    writeFileSync(join(home, "setsid.pl"), "use POSIX; if (getpgrp() == $$) { exit 0 if fork } POSIX::setsid(); exec @ARGV")
    const controller = new AbortController()
    const run = shell.handler({ command: `${exec}perl setsid.pl "${process.execPath}" own.cjs` }, {
      agentName: "shell-fixture", agentRoot: home, signin: async () => undefined, signal: controller.signal,
    })
    const stopped = expect(run).rejects.toThrow("command-cancelled")
    const pid = await vi.waitFor(() => {
      const ready = readFileSync(join(home, "ready"), "utf8")
      expect(ready).toMatch(/^[1-9]\d*\.$/)
      return parseInt(ready, 10)
    }, { timeout: 10000 })
    controller.abort()
    await stopped
    await vi.waitFor(() => expect(() => process.kill(pid, 0)).toThrow(expect.objectContaining({ code: "ESRCH" })), { timeout: 3000 })
  }, 30000)

  it("does not launch a foreground command if the turn stopped before dispatch", async () => {
    const home = mkdtempSync(join(tmpdir(), "shell-before-dispatch-"))
    const context = { signin: async () => undefined, agentName: "shell-fixture", agentRoot: home, signal: AbortSignal.abort() }
    await expect(execTool("shell", { command: "printf unexpected > started" }, context)).rejects.toThrow("command-cancelled")
    expect(existsSync(join(home, "started"))).toBe(false)
  })

  it("lets an explicitly backgrounded job finish after its turn stops", async () => {
    const controller = new AbortController()
    const owner = { agentName: "shell-fixture", agentRoot: tmpdir(), signin: async () => undefined, signal: controller.signal }
    const command = nodeCommand('setTimeout(() => process.stdout.write("finished"), 200)')
    const { id } = JSON.parse(await execTool("shell", { command, background: true }, owner))
    const job = getShellSession(id, owner)!
    expect(job.status).toBe("running")
    controller.abort()
    await vi.waitFor(() => expect(getShellSession(id, owner)).toMatchObject({ status: "exited", exitCode: 0 }), { timeout: 3000 })
    expect(tailShellSession(id, owner)).toBe("finished")
    expect(() => process.kill(job.pid!, 0)).toThrow(expect.objectContaining({ code: "ESRCH" }))
  })

  it("keeps the receiver event loop responsive while a foreground command is running", async () => {
    const events: string[] = []
    const tick = new Promise<void>(resolve => setTimeout(() => { events.push("receiver-tick"); resolve() }, 0))
    const output = await shell.handler({ command: nodeCommand('setTimeout(() => process.stdout.write("finished"), 100)') })
    events.push("shell-completed")
    await tick
    expect(output).toBe("finished")
    expect(events).toEqual(["receiver-tick", "shell-completed"])
  })

  it.each([false, true])("rejects failures with both streams intact (cancellable: %s)", async (cancellable) => {
    const controller = new AbortController()
    const command = nodeCommand('process.stdout.write("partial"); process.stderr.write("failure"); process.exitCode = 7')
    const context = cancellable ? { signin: async () => undefined, signal: controller.signal } : undefined
    await expect(shell.handler({ command }, context)).rejects.toMatchObject({ code: 7, stdout: "partial", stderr: "failure" })
    expect(getEventListeners(controller.signal, "abort")).toHaveLength(0)
  })

  it.each([false, true])("closes unused stdin so foreground commands can finish on EOF (cancellable: %s)", async (cancellable) => {
    const controller = new AbortController()
    const context = cancellable ? { signin: async () => undefined, signal: controller.signal } : undefined
    expect(await shell.handler({
      command: nodeCommand('process.stdin.resume(); process.stdin.on("end", () => process.stdout.write("eof"))'),
      timeout_ms: "500",
    }, context)).toBe("eof")
    expect(getEventListeners(controller.signal, "abort")).toHaveLength(0)
  })

  it.each([false, true])("enforces a foreground timeout without blocking receiver work (cancellable: %s)", async (cancellable) => {
    const controller = new AbortController()
    const context = cancellable ? { signin: async () => undefined, signal: controller.signal } : undefined
    let ticked = false
    const tick = new Promise<void>(resolve => setTimeout(() => { ticked = true; resolve() }, 0))
    await expect(shell.handler({
      command: nodeCommand('setTimeout(() => {}, 5000)'), timeout_ms: "100",
    }, context)).rejects.toThrow("command-timed-out")
    expect(getEventListeners(controller.signal, "abort")).toHaveLength(0)
    expect(ticked).toBe(true)
    await tick
  })
})
