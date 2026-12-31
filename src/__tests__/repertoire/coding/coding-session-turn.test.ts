/** `ouro mcp call` from a coding session has the trust of the turn that started the session (ourostack/ouroboros#4148). */
import { execFileSync } from "node:child_process"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const getCodingSessionManager = vi.hoisted(() => vi.fn())
vi.mock("../../../repertoire/coding", async (original) => ({ ...await original<object>(), getCodingSessionManager }))

import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { OrcaCodingSessionManager } from "../../../repertoire/coding/orca-manager"
import { spawnCodingProcess } from "../../../repertoire/coding/spawner"
import { codingToolDefinitions } from "../../../repertoire/coding/tools"
import { WorkbenchCodingSessionManager } from "../../../repertoire/coding/workbench-manager"

const spawn = codingToolDefinitions.find((definition) => definition.tool.function.name === "coding_spawn")!
const turn = JSON.stringify({ trust: "friend", rung: "friend", id: "f-1", name: "Maya \\ O'Neil", replay: false, group: false })
const friendsTurn = { signin: async () => undefined, context: { friend: { id: "f-1", name: "Maya \\ O'Neil", trustLevel: "friend" }, isGroupChat: false } } as never
let bundles: string
let stateFile: string

beforeEach(() => {
  for (const name of ["OURO_TURN", "ORCA_TERMINAL_HANDLE", "ORCA_PANE_KEY", "ORCA_AGENT_PANE"]) vi.stubEnv(name, undefined)
  bundles = fs.mkdtempSync(path.join(os.tmpdir(), "coding-turn-"))
  stateFile = path.join(bundles, "ada.ouro", "state/coding/orca-sessions.json")
  fs.mkdirSync(path.join(bundles, "no-coding.ouro"))
})
afterEach(() => { vi.unstubAllEnvs(); fs.rmSync(bundles, { recursive: true, force: true }) })

const spawnFromAFriendsTurn = (runner = "claude") =>
  spawn.handler({ runner, workdir: "/repo", prompt: "Fix it", taskRef: "Fix", scopeFile: "/none", stateFile: "/none" }, friendsTurn)

/** The turn that reaches Ouro's daemon with `ouro mcp call` typed in a process with this environment. */
async function turnOfCallFrom(env: Record<string, string>, bundlesRoot = bundles): Promise<string | undefined> {
  const sendCommand = vi.fn().mockResolvedValue({ ok: true, data: { content: [] } })
  for (const [name, value] of Object.entries(env)) vi.stubEnv(name, value)
  await runOuroCli(["mcp", "call", "media", "media_quality_profile"], { socketPath: "/none.sock", bundlesRoot, sendCommand, writeStdout: vi.fn() } as unknown as OuroCliDeps)
  for (const name of ["OURO_TURN", ...Object.keys(env)]) vi.stubEnv(name, undefined)
  return sendCommand.mock.calls[0][1].turn
}

function orca(duringLaunch: () => Promise<void> = async () => undefined) {
  const worktree = { id: "w", path: "/wt/fix", branch: "fix", isMainWorktree: false }
  let handle = 0
  const cli = {
    showWorktree: async () => worktree,
    launchAgent: async () => ({ worktree, terminalHandle: `term_${++handle}`, promptDelivered: true, detail: "" }),
    listTerminals: async () => [{ handle: `term_${handle}`, tabId: "tab", leafId: "leaf" }],
    listAgents: async () => { await duringLaunch(); return [{ state: "working", paneKey: "tab:leaf" }] },
    readTerminal: async () => ({ status: "running", tail: "" }),
    closeTerminal: vi.fn(async (_handle: string) => undefined),
  }
  const manager = new OrcaCodingSessionManager({ agentName: "ada", cli: cli as never, stateFilePath: stateFile, launchStartTimeoutMs: 0 })
  getCodingSessionManager.mockReturnValue(manager)
  return { manager, cli }
}

describe("a coding session started from a friend's turn", () => {
  it("has that friend's trust in its Orca pane, also after Orca restarts and gives the pane a new handle", async () => {
    const { manager } = orca()
    await spawnFromAFriendsTurn()
    manager.shutdown()
    expect(await turnOfCallFrom({ ORCA_TERMINAL_HANDLE: "term_1", ORCA_PANE_KEY: "tab:leaf" })).toBe(turn)
    expect(await turnOfCallFrom({ ORCA_TERMINAL_HANDLE: "term_new", ORCA_PANE_KEY: "tab:leaf" })).toBe(turn)
    expect(await turnOfCallFrom({ ORCA_AGENT_PANE: "tab:leaf" })).toBe(turn)
    expect(await turnOfCallFrom({ ORCA_TERMINAL_HANDLE: "term_1" })).toBe(turn)
  })

  it("has it while Orca's launch is still being checked, by either of its pane's names", async () => {
    const seen: unknown[] = []
    const { manager } = orca(async () => {
      seen.push(await turnOfCallFrom({ ORCA_TERMINAL_HANDLE: "term_1" }), await turnOfCallFrom({ ORCA_TERMINAL_HANDLE: "term_new", ORCA_PANE_KEY: "tab:leaf" }))
    })
    await spawnFromAFriendsTurn()
    manager.shutdown()
    expect(seen).toEqual([turn, turn])
  })

  it("keeps it when another of the agent's processes saves the sessions it knows", async () => {
    const other = orca().manager
    const { manager } = orca()
    await spawnFromAFriendsTurn()
    await other.spawnSession({ runner: "claude", workdir: "/repo", prompt: "Another job" })
    manager.shutdown()
    other.shutdown()
    expect(JSON.parse(fs.readFileSync(stateFile, "utf8")).records).toHaveLength(1)
    expect(await turnOfCallFrom({ ORCA_TERMINAL_HANDLE: "term_1", ORCA_PANE_KEY: "tab:leaf" })).toBe(turn)
  })

  it("is stopped at once when its turn can't be kept", async () => {
    fs.mkdirSync(path.dirname(stateFile), { recursive: true })
    fs.writeFileSync(path.join(path.dirname(stateFile), "orca-turns"), "in the way")
    const { manager, cli } = orca()
    await expect(spawnFromAFriendsTurn()).rejects.toThrow("so its tab was closed")
    expect(cli.closeTerminal.mock.calls).toEqual([["term_1"]])
    cli.closeTerminal.mockRejectedValueOnce(new Error("busy"))
    await expect(spawnFromAFriendsTurn()).rejects.toThrow("close it by hand")
    expect(manager.listSessions()).toEqual([])
  })

  it("has it in the environment of a local session", () => {
    const spawnFn = vi.fn(() => ({ pid: 1, stdin: { end: vi.fn() } }))
    const request = { runner: "claude" as const, workdir: "/repo", prompt: "Fix it" }
    spawnCodingProcess({ ...request, turn }, { spawnFn: spawnFn as never, baseEnv: {} })
    spawnCodingProcess(request, { spawnFn: spawnFn as never, baseEnv: {} })
    const environments = (spawnFn.mock.calls as unknown as [string, string[], { env: NodeJS.ProcessEnv }][]).map(([, , options]) => options.env)
    expect(environments[0].OURO_TURN).toBe(turn)
    expect(environments[1]).not.toHaveProperty("OURO_TURN")
  })

  it.each([
    ["claude", ["--settings", JSON.stringify({ env: { OURO_TURN: turn } })]],
    ["codex", ["-c", `shell_environment_policy.set.OURO_TURN=${JSON.stringify(turn)}`]],
  ])("has it in Workbench's %s settings, read alike by Workbench and a shell", async (runner, settings) => {
    const createCodingSession = vi.fn().mockRejectedValue(new Error("stop here"))
    getCodingSessionManager.mockReturnValue(new WorkbenchCodingSessionManager({ agentName: "ada", client: { createCodingSession, listSessions: async () => [] } as never }))
    await expect(spawnFromAFriendsTurn(runner)).rejects.toThrow("stop here")
    const { command } = createCodingSession.mock.calls[0][0] as { command: string }
    // Workbench splits at spaces and reads a backslash as "the next character, as it is".
    expect(command.match(/(?:\\.|[^\s\\'"])+/gu)!.map((word) => word.replace(/\\(.)/gu, "$1"))).toEqual([runner, ...settings])
    expect(execFileSync("/bin/sh", ["-c", `${runner}() { printf '%s\\n' "$@"; }; ${command}`], { encoding: "utf8" })).toBe(`${settings.join("\n")}\n`)
  })
})

describe("ouro mcp call in an Orca pane Ouro started no session in", () => {
  it("stays a person's, and a shell's own turn stays first", async () => {
    const pane = { ORCA_TERMINAL_HANDLE: "term_9", ORCA_PANE_KEY: "their:pane" }
    expect(await turnOfCallFrom(pane, path.join(bundles, "none"))).toBeUndefined()
    const { manager } = orca()
    await manager.spawnSession({ runner: "claude", workdir: "/repo", prompt: "Fix it" })
    manager.shutdown()
    expect(await turnOfCallFrom(pane)).toBeUndefined()
    expect(await turnOfCallFrom({ ORCA_PANE_KEY: "tab:leaf" })).toBeUndefined()
    expect(await turnOfCallFrom({ ...pane, OURO_TURN: '{"trust":"family"}' })).toBe('{"trust":"family"}')
  })

  it("counts as a friend's at most when the turn kept for the pane can't be read", async () => {
    fs.mkdirSync(path.join(path.dirname(stateFile), "orca-turns", "term_1"), { recursive: true })
    expect(await turnOfCallFrom({ ORCA_TERMINAL_HANDLE: "term_1" })).toBe("unreadable")
  })
})
