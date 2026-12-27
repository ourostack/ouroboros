/** `ouro mcp call` typed in a turn's shell meets the same guard as a tool call in that turn (ourostack/ouroboros#3598). */
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { TURN_ENV, turnEnv } from "../../repertoire/mcp-write-guard"
import { resetShellSessions } from "../../repertoire/shell-sessions"
import { shellToolDefinitions } from "../../repertoire/tools-shell"

const callTool = vi.hoisted(() => vi.fn())
vi.mock("../../repertoire/mcp-manager", () => {
  const tool = (name: string, ...properties: string[]) => ({ name, description: "Does it.", inputSchema: { type: "object", properties: Object.fromEntries(properties.map((key) => [key, {}])) } })
  const entry = (server: string, tools: object[]) => ({ server, tools, source: "builtin", configDigest: "a".repeat(64), generation: 1 })
  return {
    getSharedMcpManager: vi.fn(async (owner: object) => ({ manager: { callTool }, owner, entries: [
      entry("media", [tool("media_quality_profile", "dry_run"), tool("media_fill_missing"), tool("media_request"), { name: "media_plain" }]),
      entry("browser", [tool("navigate")]),
    ] })),
    shutdownSharedMcpManager: vi.fn(),
  }
})

import { OuroDaemon } from "../../heart/daemon/daemon"

const shell = shellToolDefinitions.find((definition) => definition.tool.function.name === "shell")!
let root: string

beforeEach(() => {
  callTool.mockReset().mockResolvedValue({ content: [{ type: "text", text: "ran" }] })
  root = fs.mkdtempSync(path.join(os.tmpdir(), "mcp-call-shell-"))
  fs.writeFileSync(path.join(root, "agent.json"), "{}")
  fs.mkdirSync(path.join(root, "state", "replay"), { recursive: true })
  fs.writeFileSync(path.join(root, "state", "replay", "identities.json"), JSON.stringify({ friends: { "replay-1": {} } }))
})
afterEach(() => { resetShellSessions(); fs.rmSync(root, { recursive: true, force: true }) })

const turn = (trustLevel?: string, more: object = {}, id = "f-1") => ({
  signin: async () => undefined, agentName: "ada", agentRoot: root,
  ...(trustLevel ? { context: { friend: { id, name: "Maya", trustLevel }, isGroupChat: false } } : {}), ...more,
}) as never

/** What a command in that turn's shell finds in OURO_TURN, asked of the real shell tool. */
async function shellTurn(ctx: never): Promise<string> {
  vi.spyOn(await import("../../heart/identity"), "loadAgentConfig").mockReturnValue({} as never)
  return await shell.handler({ command: `printf %s "$${TURN_ENV}"` }, ctx) as string
}

async function call(given: string | undefined, tool: string, args: object = {}, server = "media") {
  const daemon = new OuroDaemon({ socketPath: path.join(root, "d.sock"), bundlesRoot: root } as never)
  return await daemon.handleCommand({ kind: "mcp.call", agent: "ada", server, tool, args: JSON.stringify(args), ...(given === undefined ? {} : { turn: given }) })
}

const sent = () => callTool.mock.calls.map(([, args]) => args)

describe("ouro mcp call from a turn's shell", () => {
  it("refuses a friend what only family may do, and says why and what works", async () => {
    const answer = await call(await shellTurn(turn("friend")), "media_quality_profile", { action: "set_upgrade" })
    expect(answer).toEqual({ ok: false, error: "media/media_quality_profile did not run, because only family may run it for real. A call from a turn's shell has that turn's trust, which here is friend. You can also pass dry_run: true to preview it, or have someone with family trust ask for it in their own chat with you." })
    expect((await call(await shellTurn(turn("friend")), "media_fill_missing", { retry_blocklisted: ["x"] })).error).toContain("only family may use its retry_blocklisted argument")
    expect(callTool).not.toHaveBeenCalled()
    expect(await call(await shellTurn(turn("friend")), "media_quality_profile", { dry_run: true })).toMatchObject({ ok: true })
    expect(sent()).toEqual([{ dry_run: true, caller: "f-1 (Maya)" }])
  })

  it("runs for family and in the agent's own turn, as in the turn", async () => {
    expect(await call(await shellTurn(turn("family")), "media_quality_profile", { dry_run: false })).toMatchObject({ ok: true })
    expect(await call(await shellTurn(turn()), "media_quality_profile", { dry_run: false })).toMatchObject({ ok: true })
    expect(sent()).toEqual([{ dry_run: false, caller: "f-1 (Maya)" }, { dry_run: false, caller: "unknown" }])
  })

  it("leaves a person at a terminal as they were", async () => {
    expect(await call(undefined, "media_quality_profile", { dry_run: false })).toMatchObject({ ok: true })
    expect(sent()).toEqual([{ dry_run: false }])
  })

  it("keeps a rehearsal a rehearsal, even once its details are out of date", async () => {
    const rehearsal = turn("family", {}, "replay-1")
    for (const given of [await shellTurn(rehearsal), turnEnv(rehearsal, -1)[TURN_ENV]!]) {
      expect((await call(given, "media_request")).error).toContain("Nothing ran")
    }
    expect(callTool).not.toHaveBeenCalled()
    await call(await shellTurn(rehearsal), "media_quality_profile", { dry_run: false })
    expect(sent()).toEqual([{ dry_run: true, caller: "replay-1 (Maya)" }])
  })

  it.each(["", "not json", "null", "5", "{}", '{"trust":"root"}', '{"trust":"family","until":"soon"}', '{"trust":"family","until":1}', '{"trust":"own","rung":"family","until":1}'])("counts broken or outdated details as a friend's: %s", async (given) => {
    const answer = await call(given, "media_quality_profile")
    expect(answer.error).toContain("(OURO_TURN) are broken or out of date, so the call counts as a friend's. To use your turn's own trust, run it in a new shell call. A person whose terminal an agent opened can quit it, open it again themselves and run this there.")
    expect(callTool).not.toHaveBeenCalled()
    expect(await call(given, "media_plain")).toMatchObject({ ok: true })
  })

  it("never lifts a turn: another engine's own turn, an acquaintance, or a rung the trust doesn't have", async () => {
    for (const given of ['{"trust":"own"}', '{"trust":"friend","rung":"family"}']) expect((await call(given, "media_quality_profile")).ok).toBe(false)
    for (const given of ['{"trust":"acquaintance"}', '{"trust":"stranger","until":1}']) expect((await call(given, "media_plain")).error).toContain("media/media_plain did not run: i'd need a closer friend")
    expect(callTool).not.toHaveBeenCalled()
  })

  it("keeps the browser out of group chats, and a relationship to the tools its profile lists", async () => {
    const group = turn("family", { context: { friend: { id: "f-1", name: "Maya", trustLevel: "family" }, isGroupChat: true } })
    expect((await call(await shellTurn(group), "navigate", {}, "browser")).error).toContain("1:1 conversations")
    expect(await call(await shellTurn(turn("family")), "navigate", {}, "browser")).toMatchObject({ ok: true })
    const related = (names: string[], actor?: object) => turn(undefined, { relationshipAuthorization: { advertisedToolNames: names, actor } })
    expect((await call(await shellTurn(related(["shell"])), "media_plain")).error).toContain("its relationship's profile doesn't list it")
    expect(await call(await shellTurn(related(["shell", "media_plain"], { friendId: "f-2", trustLevel: "friend" })), "media_plain")).toMatchObject({ ok: true })
  })

  it("gives a command its turn when the turn can be cancelled, as every live turn can", async () => {
    const given = await shellTurn(turn("friend", { signal: new AbortController().signal }))
    expect(JSON.parse(given)).toMatchObject({ trust: "friend", until: expect.any(Number) })
    expect((await call(given, "media_quality_profile", { dry_run: false })).error).toContain("only family may run it for real")
    expect(callTool).not.toHaveBeenCalled()
  })

  it("keeps a family turn's trust when the agent's default sets no time limit", async () => {
    vi.spyOn(await import("../../heart/identity"), "loadAgentConfig").mockReturnValue({ shell: { defaultTimeout: 0 } } as never)
    const given = await shell.handler({ command: `printf %s "$${TURN_ENV}"` }, turn("family")) as string
    expect(await call(given, "media_quality_profile", { dry_run: false })).toMatchObject({ ok: true })
  })

  it("gives a background command its turn too, with no end time, since nothing stops it", async () => {
    const given = path.join(root, "turn.json")
    await shell.handler({ command: `printf %s "$${TURN_ENV}" > turn.json.tmp && mv turn.json.tmp turn.json`, background: true } as never, turn("friend"))
    await vi.waitFor(() => expect(fs.existsSync(given)).toBe(true), { timeout: 10_000 })
    const details = fs.readFileSync(given, "utf8")
    expect(JSON.parse(details)).toEqual({ trust: "friend", rung: "friend", replay: false, group: false, id: "f-1", name: "Maya" })
    expect((await call(details, "media_quality_profile")).ok).toBe(false)
    expect(JSON.parse(await shellTurn(turn("friend"))).until).toBeGreaterThan(Date.now())
  })
})
