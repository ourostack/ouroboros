import * as fs from "node:fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

vi.mock("node:fs", async (original) => ({ ...await original<typeof fs>() }))
vi.mock("../../nerves/runtime", () => ({ emitNervesEvent: vi.fn() }))

let agentRoot = ""
vi.mock("../../heart/identity", () => ({ getAgentRoot: () => agentRoot, getAgentName: () => "sanctuary" }))

// Telegram dedupes on the owner-notice effect key, as the real sense does.
const telegram = vi.hoisted(() => ({ seen: new Set<string>(), messages: [] as Array<{ noticeId: string; text: string }>, reached: "owner", failures: 0 }))
vi.mock("../../senses/telegram", () => ({
  sendTelegramOwnerNoticeWithDetail: async (_agent: string, input: { noticeId: string; text: string }) => {
    if (telegram.failures > 0) {
      telegram.failures--
      throw new Error("telegram down")
    }
    if (telegram.seen.has(input.noticeId)) return { status: "sent", reached: telegram.reached, detail: "Sent to the owner; the owner may not have seen it yet." }
    telegram.seen.add(input.noticeId)
    telegram.messages.push({ noticeId: input.noticeId, text: input.text })
    return { status: "sent", reached: telegram.reached, detail: "Sent to the owner; the owner may not have seen it yet." }
  },
}))

import { FileFriendStore } from "@ouro.bot/friends"
import { FileOutboxStore } from "../../a2a/outbox-store"
import { replaySinkPath, replayWindowPath } from "../../a2a/replay-harness"
import { awaitingToolDefinitions, resetAwaitToolDeps, setAwaitToolDeps } from "../../repertoire/tools-awaiting"
import { mockOwners } from "../test-helpers/replay-owners"

const fileAwaitDef = awaitingToolDefinitions.find((d) => d.tool.function.name === "await_condition")!
const resolveAwaitDef = awaitingToolDefinitions.find((d) => d.tool.function.name === "resolve_await")!

const a2aCtx = {
  currentSession: { friendId: "peer", channel: "a2a", key: "conv-1", sessionPath: "" },
  relationshipAuthorization: { requestId: "req-1", authorizedContextScopes: [], advertisedToolNames: ["await_condition", "resolve_await"], authorizeTool: vi.fn() },
} as any
const ASK = {
  name: "chef_show_s2_landed",
  verdict: "ask_owner",
  observation: "Chef S2 stalled at 75.9% with no peers for 4 days",
  question: "Chef S2 has been stuck at 75.9% with no peers for 4 days. What should I do?",
  choices: ["keep waiting", "look for another release", "give up"],
}
const EXPECTED_TEXT = "Chef S2 has been stuck at 75.9% with no peers for 4 days. What should I do?\n\n- keep waiting\n- look for another release\n- give up\n\n(about the request from Claude Code)"

function parse(result: unknown): Record<string, any> {
  return JSON.parse(result as string)
}

function openReplayWindow(): void {
  const dir = path.dirname(replayWindowPath(agentRoot))
  fs.mkdirSync(dir, { recursive: true })
  fs.writeFileSync(replayWindowPath(agentRoot), JSON.stringify({ friends: { peer: { expiresAt: new Date(Date.now() + 600_000).toISOString() } } }))
  fs.chmodSync(dir, 0o755)
  fs.chmodSync(replayWindowPath(agentRoot), 0o644)
  mockOwners(fs, (file) => (file.startsWith(dir) ? 0 : fs.statSync(file).uid))
}

describe("ask_owner through the real A2A owner deliverer", () => {
  beforeEach(async () => {
    vi.clearAllMocks()
    telegram.seen.clear()
    telegram.messages.length = 0
    telegram.reached = "owner"
    telegram.failures = 0
    agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "ask-owner-a2a-"))
    resetAwaitToolDeps()
    setAwaitToolDeps({ buildDeliveryDeps: () => ({ agentName: "sanctuary", queuePending: vi.fn() }) })
    await new FileFriendStore(path.join(agentRoot, "friends")).put("peer", { id: "peer", name: "Claude Code", trustLevel: "family", admissionState: "active", externalIds: [], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: "2026-10-01T00:00:00.000Z", updatedAt: "2026-10-01T00:00:00.000Z", schemaVersion: 1 } as any)
    await fileAwaitDef.handler({ name: "chef_show_s2_landed", condition: "Chef season 2 is in the library", cadence: "30m" }, a2aCtx)
  })
  afterEach(() => {
    vi.restoreAllMocks()
    resetAwaitToolDeps()
    fs.rmSync(agentRoot, { recursive: true, force: true })
  })

  it("scenario: the Chef stall tick asks Ari in his own words, with every choice, and the await closes", async () => {
    const result = parse(await resolveAwaitDef.handler(ASK, a2aCtx))

    expect(result).toMatchObject({ asked: true, alert: { status: "delivered_now" } })
    expect(telegram.messages).toHaveLength(1)
    expect(telegram.messages[0]!.text).toBe(EXPECTED_TEXT)
    expect(telegram.messages[0]!.text).not.toMatch(/Follow-up|asked the owner/u)
    expect(fs.existsSync(path.join(agentRoot, "awaiting", "chef_show_s2_landed.md"))).toBe(false)
    expect(fs.readFileSync(path.join(agentRoot, "awaiting", ".done", "chef_show_s2_landed.md"), "utf-8")).toContain("status: asked_owner")
  })

  describe("filed by an agent the owner sent nothing through (no request id)", () => {
    const plainCtx = { currentSession: a2aCtx.currentSession } as any
    const ASKED = "I've asked my owner and will let you know."
    const ON_ITS_WAY = "This needs my owner's decision. My question is on its way to them, and I'll let you know."
    const outbox = () => new FileOutboxStore(agentRoot).list("peer").entries.map((entry) => entry.body)
    beforeEach(async () => {
      expect(parse(await fileAwaitDef.handler({ name: "plain", condition: "Chef season 2 is in the library", cadence: "30m" }, plainCtx))).not.toHaveProperty("error")
    })

    it.each([
      ["owner", 0, { asked: true, alert: { status: "delivered_now" } }, ASKED],
      ["main_agent", 0, { asked: false, alert: { status: "sent_to_main_agent" } }, ON_ITS_WAY],
      ["held", 0, { asked: false, alert: { status: "held" } }, ON_ITS_WAY],
      // The first owner send fails, so the direct one after it settles what the agent hears.
      ["owner", 1, { asked: true, alert: { status: "failed" } }, ASKED],
      ["held", 1, { asked: false, alert: { status: "failed" } }, ON_ITS_WAY],
    ] as const)("tells the agent what became of the question: %s after %i failed sends", async (reached, failures, expected, told) => {
      telegram.reached = reached
      telegram.failures = failures
      expect(parse(await resolveAwaitDef.handler({ ...ASK, name: "plain" }, plainCtx))).toMatchObject(expected)
      expect(telegram.messages).toHaveLength(1)
      expect(outbox()).toEqual([told])
    })

    it("tells the agent nothing while the owner can't be asked, and leaves the await open", async () => {
      telegram.failures = 2
      expect(parse(await resolveAwaitDef.handler({ ...ASK, name: "plain" }, plainCtx))).toMatchObject({ code: "owner-unreachable" })
      expect(outbox()).toEqual([])
      expect(fs.existsSync(path.join(agentRoot, "awaiting", "plain.md"))).toBe(true)
    })
  })

  it("keeps a release test's question out of the owner's chat when its own file can't be written", async () => {
    openReplayWindow()
    fs.writeFileSync(path.join(path.dirname(replayWindowPath(agentRoot)), "identities.json"), JSON.stringify({ friends: { peer: {} } }))
    fs.mkdirSync(replaySinkPath(agentRoot), { recursive: true })
    expect(parse(await resolveAwaitDef.handler(ASK, a2aCtx))).toMatchObject({ code: "owner-unreachable", error: expect.stringContaining("release test's own file") })
    expect(telegram.messages).toEqual([])
    expect(fs.existsSync(path.join(agentRoot, "awaiting", "chef_show_s2_landed.md"))).toBe(true)
  })

  it("sends exactly one Telegram message when a crash between send and archive is retried", async () => {
    const unlink = vi.spyOn(fs, "unlinkSync").mockImplementationOnce(() => { throw new Error("crash before the await was archived") })
    await expect(resolveAwaitDef.handler(ASK, a2aCtx)).rejects.toThrow(/crash/u)
    expect(unlink).toHaveBeenCalled()
    expect(fs.existsSync(path.join(agentRoot, "awaiting", "chef_show_s2_landed.md"))).toBe(true)
    expect(telegram.messages).toHaveLength(1)

    expect(parse(await resolveAwaitDef.handler(ASK, a2aCtx)).asked).toBe(true)
    expect(telegram.messages).toHaveLength(1)
    expect(fs.existsSync(path.join(agentRoot, "awaiting", "chef_show_s2_landed.md"))).toBe(false)
  })

  it("writes exactly one replay sink line, with the same text, when a crash between send and archive is retried", async () => {
    openReplayWindow()
    vi.spyOn(fs, "unlinkSync").mockImplementationOnce(() => { throw new Error("crash before the await was archived") })
    await expect(resolveAwaitDef.handler(ASK, a2aCtx)).rejects.toThrow(/crash/u)
    expect(parse(await resolveAwaitDef.handler(ASK, a2aCtx)).asked).toBe(true)

    const lines = fs.readFileSync(replaySinkPath(agentRoot), "utf8").trim().split("\n").map((line) => JSON.parse(line))
    expect(lines).toHaveLength(1)
    expect(lines[0]).toMatchObject({ friendId: "peer", text: EXPECTED_TEXT, noticeId: expect.stringMatching(/^await:chef_show_s2_landed:asked_owner:/u) })
    expect(telegram.messages).toHaveLength(0)
  })
})
