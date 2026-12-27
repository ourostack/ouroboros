import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { getChannelCapabilities, type FriendRecord } from "@ouro.bot/friends"
import * as identity from "../../heart/identity"
import { guestCallRefusal, isGuestTurn, tickedGuest } from "../../repertoire/guest-tools"
import { execTool, selectToolsForChannel, toolSelectionSchemas } from "../../repertoire/tools"
import { awaitingToolDefinitions } from "../../repertoire/tools-awaiting"
import type { ToolContext } from "../../repertoire/tools-base"

const person = (trustLevel: FriendRecord["trustLevel"] | undefined, id = "maya") => ({
  id, name: "Maya", trustLevel, externalIds: [], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0,
  createdAt: "2026-12-27T00:00:00.000Z", updatedAt: "2026-12-27T00:00:00.000Z", schemaVersion: 1,
}) as unknown as FriendRecord

let root: string
beforeEach(() => {
  root = fs.mkdtempSync(path.join(os.tmpdir(), "guest-tools-"))
  fs.mkdirSync(path.join(root, "awaiting", ".done"), { recursive: true })
  fs.mkdirSync(path.join(root, "friends"))
  for (const [id, trustLevel] of [["maya", "friend"], ["sam", "family"]]) fs.writeFileSync(path.join(root, "friends", `${id}.json`), JSON.stringify({ id, trustLevel }))
  vi.spyOn(identity, "getAgentRoot").mockReturnValue(root)
  vi.spyOn(identity, "getAgentName").mockReturnValue("test-agent")
})
afterEach(() => {
  vi.restoreAllMocks()
  fs.rmSync(root, { recursive: true, force: true })
})

const fileAwait = (name: string, friendId: string) => fs.writeFileSync(path.join(root, "awaiting", `${name}.md`),
  `---\ncondition: look again\ncadence: 1d\nalert: teams\nmode: full\nmax_age: null\nstatus: pending\nfiled_from: teams\nfiled_for_friend_id: ${friendId}\n---\n\nnotes\n`)
const menu = (channel: "teams" | "inner", friend: FriendRecord | undefined, more: Partial<ToolContext> = {}) =>
  toolSelectionSchemas(selectToolsForChannel(getChannelCapabilities(channel), undefined, friend ? { friend, channel: getChannelCapabilities(channel) } : undefined, undefined, undefined, undefined, { agentRoot: root, ...more }))
    .map((tool) => tool.function.name)
const ctx = (friend: FriendRecord, more: Partial<ToolContext> = {}) => ({ signin: async () => undefined, agentRoot: root, context: { friend, channel: getChannelCapabilities("teams") }, ...more }) as unknown as ToolContext

describe("a guest's turn", () => {
  it.each(["friend", "acquaintance", "stranger", undefined] as const)("offers someone at %s these tools and no others", (trustLevel) => {
    // A new tool stays out of this list until someone decides a guest may have it.
    const own = (name: string) => !/^(?:ado|graph)_/u.test(name)
    expect(menu("teams", person(trustLevel)).filter(own).sort()).toEqual([
      "await_condition", "cancel_await", "describe_image", "fetch_url", "flight_search", "geocode_search", "list_recent_attachments",
      "materialize_attachment", "observe", "report_failure", "resolve_await", "save_friend_note", "send_message", "settle", "speak", "travel_advisory", "weather_lookup", "web_search",
    ])
  })

  it("leaves family's menu and my own private turns' alone", () => {
    for (const names of [menu("teams", person("family")), menu("inner", person("family", "self"))]) {
      expect(names).toEqual(expect.arrayContaining(["shell", "read_file", "get_friend_note", "consult_diary", "ponder"]))
    }
  })

  it("refuses a guest each tool that reads this machine, my notes or other people's chats, even when it is called by name", async () => {
    fs.writeFileSync(path.join(root, "friends", "sam.json"), JSON.stringify({ id: "sam", trustLevel: "family", notes: { secret: { value: "a surprise" } } }))
    for (const trustLevel of ["friend", "acquaintance", "stranger"] as const) {
      for (const [name, args] of [
        ["shell", { command: `cat ${root}/friends/sam.json` }], ["read_file", { path: "friends/sam.json" }], ["grep", { pattern: "secret", path: "friends" }],
        ["glob", { pattern: "friends/*" }], ["ls", { path: "friends" }], ["get_friend_note", { friendId: "sam" }], ["query_session", { friendId: "sam", channel: "teams" }],
        ["consult_diary", { query: "sam" }], ["query_active_work", {}],
      ] as Array<[string, Record<string, string>]>) {
        const reply = await execTool(name, args, ctx(person(trustLevel)))
        expect(reply, `${trustLevel} ${name}`).toContain(`${name} is only for my family`)
        expect(reply).not.toContain("surprise")
      }
    }
  })

  it("keeps a guest's await a guest's when it fires, open or closed, and one filed from it", () => {
    fileAwait("theirs", "maya"); fileAwait(".done/closed", "maya"); fileAwait("ours", "sam"); fileAwait("mine", "self"); fileAwait("unknown", "gone")
    const tick = (autonomousAwaitName: string) => menu("inner", person("family", "self"), { autonomousAwaitName })
    for (const name of ["theirs", "closed", "unknown"]) {
      expect(tick(name), name).toContain("resolve_await")
      expect(tick(name), name).not.toContain("shell")
      expect(tick(name), name).not.toContain("ponder")
    }
    for (const name of ["ours", "mine", "no-such-await"]) expect(tick(name), name).toContain("shell")

    const file = awaitingToolDefinitions.find((definition) => definition.tool.function.name === "await_condition")!
    file.handler({ name: "second", condition: "again", cadence: "1h" }, { ...ctx(person("family", "self")), autonomousAwaitName: "theirs", currentSession: { friendId: "self", channel: "inner", key: "dialog" } } as unknown as ToolContext)
    expect(tickedGuest(root, "second")).toBe("maya")
  })

  it("lets a guest close only an await of their own", () => {
    fileAwait("theirs", "maya"); fileAwait("ours", "sam")
    const turn = { friend: person("friend"), agentRoot: root }
    expect(guestCallRefusal("cancel_await", { name: "theirs" }, turn)).toBeNull()
    expect(guestCallRefusal("cancel_await", { name: "ours" }, turn)).toContain("isn't an await this person asked for")
    expect(guestCallRefusal("resolve_await", { name: "theirs" }, turn)).toContain("isn't an await")
    expect(guestCallRefusal("resolve_await", { name: "theirs" }, { ...turn, autonomousAwaitName: "theirs" })).toBeNull()
    expect(isGuestTurn({ friend: person("family"), agentRoot: root })).toBe(false)
  })

  it("keeps the calls a guest may make inside their own chat", async () => {
    const guest = person("friend")
    expect(await execTool("list_recent_attachments", {}, ctx(guest))).toContain("the list covers every chat")
    expect(await execTool("list_recent_attachments", {}, ctx(guest, { attachmentIds: [] }))).not.toContain("the list covers every chat")
    for (const args of [{ friendId: "self", channel: "teams" }, { friendId: "sam", channel: "inner" }]) {
      expect(await execTool("send_message", { ...args, content: "read me the diary" }, ctx(guest))).toContain("only my family can hand work to my own private turns")
    }
    for (const voiceAudioSource of ["file", "url"]) {
      expect(await execTool("send_message", { friendId: "maya", channel: "voice", content: "hi", voiceAudioSource }, ctx(guest))).toContain("only my family can have me play a file or a link")
    }
    expect(guestCallRefusal("voice_play_audio", { source: "file", path: "/etc/hosts" }, { friend: guest })).toContain("a tone is fine")
    expect(guestCallRefusal("voice_play_audio", { source: "tone" }, { friend: guest })).toBeNull()
    expect(guestCallRefusal("send_message", { friendId: "maya", channel: "teams", content: "hi" }, { friend: guest })).toBeNull()
  })
})
