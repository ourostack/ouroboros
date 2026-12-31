import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { afterEach, describe, expect, it, vi } from "vitest"

vi.mock("../../../heart/identity", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../../heart/identity")>(),
  getAgentName: () => "shell-fixture",
  getAgentRoot: () => tmpdir(),
  loadAgentConfig: () => ({ shell: { defaultTimeout: 60000 } }),
}))

import { runAgent, type ProviderRuntime } from "../../../heart/core"
import { OuroDaemon } from "../../../heart/daemon/daemon"
import { FrontendSessionService } from "../../../heart/frontend-session-service"
import { listProcesses } from "../../../repertoire/stop-process-tree"

const left: number[] = []
afterEach(() => {
  vi.unstubAllEnvs()
  for (const pid of left.splice(0)) try { process.kill(pid, "SIGKILL") } catch { /* it ended, as it should */ }
})

describe.skipIf(process.platform === "win32")("stopping the daemon while an agent runs a command", () => {
  it("ends the command, a child, one that ignores signals, one in its own session, and a background command", async () => {
    const home = mkdtempSync(join(tmpdir(), "daemon-stop-"))
    vi.stubEnv("HOME", home)
    writeFileSync(join(home, "long.cjs"), `
      const { spawn } = require("node:child_process")
      const start = (source, detached) => spawn(process.execPath, ["-e", source + "; setTimeout(() => {}, 60000); console.log('up')"], { detached, stdio: ["ignore", "pipe", "ignore"] })
      const children = [start("", false), start("process.on('SIGTERM', () => {}); process.on('SIGHUP', () => {})", false), start("", true)]
      Promise.all(children.map((child) => new Promise((up) => child.stdout.once("data", up)))).then(() => {
        require("node:fs").writeFileSync(process.argv[2], [process.pid, ...children.map(({ pid }) => pid)].join(" ") + ".")
      })
      setTimeout(() => {}, 60000)
    `)
    const call = (id: string, args: Record<string, unknown>) => ({
      content: "", outputItems: [], toolCalls: [{ id, name: "shell", arguments: JSON.stringify(args) }],
    })
    const provider: ProviderRuntime = {
      id: "minimax", model: "shell-fixture", client: {}, capabilities: new Set(),
      streamTurn: vi.fn()
        .mockResolvedValueOnce(call("back", { command: `"${process.execPath}" long.cjs back`, background: true }))
        .mockResolvedValueOnce(call("front", { command: `"${process.execPath}" long.cjs front` })),
      appendToolOutput: vi.fn(), resetTurnState: vi.fn(), ping: vi.fn(), classifyError: () => "unknown",
    }
    const service = new FrontendSessionService({
      runner: async ({ signal, channel, userMessage }) => {
        const result = await runAgent([{ role: "user", content: userMessage }], {
          onModelStart: vi.fn(), onModelStreamStart: vi.fn(), onTextChunk: vi.fn(), onReasoningChunk: vi.fn(),
          onToolStart: vi.fn(), onToolEnd: vi.fn(), onError: vi.fn(),
        }, channel, signal, { providerRuntimeOverride: provider, toolContext: { agentName: "shell-fixture", agentRoot: home, signin: async () => undefined } })
        return { response: "", turnOutcome: result.outcome, deliveries: [], deliveryFailures: [], ponderDeferred: false }
      },
    })
    const bundlesRoot = join(home, "bundles")
    mkdirSync(bundlesRoot)
    const daemon = new OuroDaemon({
      socketPath: join(home, "d.sock"),
      bundlesRoot,
      frontendSessionService: service,
      frontendSocketServerFactory: async () => ({ socketPath: join(home, "f.sock"), publish: vi.fn(), stop: async () => undefined }),
      processManager: { listAgentSnapshots: () => [], startAutoStartAgents: async () => undefined, stopAll: async () => undefined },
      scheduler: { listJobs: () => [], reconcile: async () => undefined },
      healthMonitor: { runChecks: async () => [] },
      router: { pollInbox: () => [] },
    } as never)
    await daemon.start()
    const turn = service.runTurn({ agent: "shell-fixture", friendId: "fixture", channel: "cli", sessionKey: "chat", ephemeral: true, turnId: "long", message: "Run the long command" })
    await vi.waitFor(() => expect(["back", "front"].every((name) => existsSync(join(home, name)) && readFileSync(join(home, name), "utf8").endsWith("."))).toBe(true), { timeout: 20_000 })
    const pids = ["back", "front"].flatMap((name) => readFileSync(join(home, name), "utf8").slice(0, -1).split(" ").map(Number))
    left.push(...pids)
    const running = () => listProcesses().filter((row) => pids.includes(row.pid) && !row.ended).map((row) => row.pid)
    expect(running()).toHaveLength(8)

    await daemon.stop()
    // The daemon exits as soon as this returns, so nothing may be left to do.
    expect(running()).toEqual([])
    expect((await turn).outcome).toBe("aborted")
  }, 60_000)
})
