import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import * as identity from "../../heart/identity"
import { callerRung, canSendCodingInput, FAMILY_ONLY_ARGUMENTS, guardMcpArgs, OWNER_ONLY_WRITE_TOOLS, REPLAY_REFUSED_WRITE_TOOLS } from "../../repertoire/mcp-write-guard"
import { awaitingToolDefinitions } from "../../repertoire/tools-awaiting"
import { useRelationshipRoles } from "../test-helpers/relationship-roles"

useRelationshipRoles()

let root: string
beforeEach(() => {
  root = fs.mkdtempSync(path.join(os.tmpdir(), "mcp-guard-"))
  fs.mkdirSync(path.join(root, "state", "replay"), { recursive: true })
  fs.writeFileSync(path.join(root, "state", "replay", "identities.json"), JSON.stringify({ friends: { "replay-1": {} } }))
})
afterEach(() => { vi.restoreAllMocks(); fs.rmSync(root, { recursive: true, force: true }) })

const ctxFor = (friendId: string, profileId = "sanctuary-agent-peer", name = "Friend", trustLevel?: string) => ({
  signin: async () => undefined, agentRoot: root, context: { friend: { id: friendId, name, ...(trustLevel ? { trustLevel } : {}) } },
  relationshipAuthorization: { profileId, authorizedContextScopes: [], advertisedToolNames: [], authorizeTool: () => ({ allowed: false as const, reason: "x" }) },
}) as any
const write = { kind: "movie", action: "set_upgrade", dry_run: false, owner_words: "do it" }

describe("coding input authority", () => {
  it("reserves workers without a known turn for unrestricted family and the agent's own turns", () => {
    const self = { signin: async () => undefined }
    const family = { ...ctxFor("sam", undefined, "Sam", "family"), relationshipAuthorization: undefined }
    expect(canSendCodingInput(family, undefined)).toBe(true)
    expect(canSendCodingInput(self, undefined)).toBe(true)
    expect(canSendCodingInput({ ...self, currentSession: { channel: "inner", key: "dialog", friendId: "self" } }, undefined)).toBe(true)
    expect(canSendCodingInput({ ...self, currentSession: { channel: "teams", key: "chat", friendId: "other" } }, undefined)).toBe(false)
    expect(canSendCodingInput(undefined, undefined)).toBe(false)
    expect(canSendCodingInput(ctxFor("sam", "sanctuary-owner"), undefined)).toBe(false)
    expect(canSendCodingInput({ ...family, context: { ...family.context, isGroupChat: true } }, undefined)).toBe(false)
    expect(canSendCodingInput({ ...ctxFor("replay-1", undefined, "Test", "family"), relationshipAuthorization: undefined }, undefined)).toBe(false)
  })

  it("checks the speaker, current trust and tool list even when the same person returns", () => {
    const sender = ctxFor("sam")
    sender.relationshipAuthorization.advertisedToolNames = ["coding_send_input", "read"]
    const launch = { id: "sam", trust: "friend", rung: "friend", tools: ["read"], replay: false }
    expect(canSendCodingInput(sender, JSON.stringify(launch))).toBe(true)
    for (const change of [
      { id: "other" }, { trust: "family", rung: "family" }, { tools: ["read", "write"] }, { tools: undefined }, { relayed: true },
    ]) {
      expect(canSendCodingInput(sender, JSON.stringify({ ...launch, ...change }))).toBe(false)
    }
    expect(canSendCodingInput(sender, "unreadable")).toBe(false)
    expect(canSendCodingInput(sender, "null")).toBe(false)
    expect(canSendCodingInput({ ...sender, context: { ...sender.context, isGroupChat: true } }, JSON.stringify(launch))).toBe(false)
    expect(canSendCodingInput(ctxFor("replay-1"), JSON.stringify({ ...launch, id: "replay-1", tools: [] }))).toBe(false)
  })

  it("uses the relationship actor and keeps relayed owner commands at friend trust", () => {
    const sender = ctxFor("owner", "sanctuary-owner")
    delete sender.context
    sender.relationshipAuthorization.actor = { friendId: "owner", trustLevel: "family", sessionEventId: "event" }
    const launch = { id: "owner", trust: "family", rung: "family", tools: [] }
    expect(canSendCodingInput(sender, JSON.stringify(launch))).toBe(true)
    sender.relationshipAuthorization.relayed = true
    expect(canSendCodingInput(sender, JSON.stringify(launch))).toBe(false)
    expect(canSendCodingInput(sender, JSON.stringify({ ...launch, trust: "friend", rung: "friend", relayed: true }))).toBe(true)
  })
})

describe("guardMcpArgs", () => {
  it("only the media quality profile, release profile, audio rule and blocklist tools are owner-only", () => {
    expect([...OWNER_ONLY_WRITE_TOOLS]).toEqual(["media_quality_profile", "media_release_profile", "media_audio_rule", "media_blocklist"])
  })

  it("lets the owner apply and stamps who asked, ignoring any caller the model wrote", () => {
    const out = guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: { ...write, caller: "forged" }, ctx: ctxFor("owner-1", "sanctuary-owner", "Ari") })
    expect(out).toEqual({ args: { ...write, caller: "owner-1 (Ari)" } })
  })

  it("refuses to apply for a caller who is not the owner, but lets them dry run and read", () => {
    expect(JSON.parse(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: write, ctx: ctxFor("peer-1") }).rejected!)).toMatchObject({ result: "family_only", tool: "media_quality_profile", argument: "dry_run" })
    expect(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: { ...write, dry_run: "false" }, ctx: ctxFor("peer-1") })).toMatchObject({ rejected: expect.any(String) })
    // An omitted dry_run counts as applying: only dry_run true is a dry run.
    expect(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: { kind: "movie", action: "set_upgrade" }, ctx: ctxFor("peer-1") })).toHaveProperty("rejected")
    expect(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: { kind: "movie", action: "set_upgrade", dry_run: true }, ctx: ctxFor("peer-1") })).toMatchObject({ args: { caller: "peer-1 (Friend)" } })
    expect(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: { kind: "movie", action: "read", dry_run: false }, ctx: ctxFor("peer-1") })).toHaveProperty("args")
  })

  it("stamps an unknown caller, and a caller with no name, and the actor friend id when there is no friend record", () => {
    expect(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: { dry_run: true }, ctx: undefined })).toEqual({ args: { dry_run: true, caller: "unknown" } })
    const noName = { signin: async () => undefined, context: { friend: { id: "f9" } }, relationshipAuthorization: { profileId: "sanctuary-owner" } } as any
    expect(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: write, ctx: noName })).toMatchObject({ args: { caller: "f9" } })
    const actor = { signin: async () => undefined, relationshipAuthorization: { profileId: "sanctuary-owner", actor: { friendId: "a1" } } } as any
    expect(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: write, ctx: actor })).toMatchObject({ args: { caller: "a1" } })
  })

  it("forces a replay identity to a dry run on any tool that declares dry_run, even for an owner profile", () => {
    const forced = guardMcpArgs({ toolName: "media_diagnose_and_fix", declaresDryRun: true, args: { dry_run: false }, ctx: ctxFor("replay-1", "sanctuary-owner") })
    expect(forced).toEqual({ args: { dry_run: true } })
    expect(guardMcpArgs({ toolName: "media_diagnose_and_fix", declaresDryRun: true, args: {}, ctx: ctxFor("replay-1") })).toEqual({ args: { dry_run: true } })
    expect(guardMcpArgs({ toolName: "media_diagnose_and_fix", declaresDryRun: true, args: { dry_run: true }, ctx: ctxFor("replay-1") })).toEqual({ args: { dry_run: true } })
  })

  it("leaves other callers and tools without dry_run untouched", () => {
    expect(guardMcpArgs({ toolName: "media_diagnose_and_fix", declaresDryRun: true, args: { dry_run: false }, ctx: ctxFor("someone") })).toEqual({ args: { dry_run: false } })
    expect(guardMcpArgs({ toolName: "media_search", declaresDryRun: false, args: { q: "x" }, ctx: ctxFor("replay-1") })).toEqual({ args: { q: "x" } })
    expect(guardMcpArgs({ toolName: "media_diagnose_and_fix", declaresDryRun: true, args: { dry_run: false }, ctx: { signin: async () => undefined } as any })).toEqual({ args: { dry_run: false } })
  })

  it("keeps a reminder filed for a replay identity a rehearsal when it fires, open or closed, and leaves the household's alone", () => {
    fs.mkdirSync(path.join(root, "awaiting", ".done"), { recursive: true })
    const file = (name: string, friendId: string) => fs.writeFileSync(path.join(root, "awaiting", `${name}.md`), `---\ncondition: look again\ncadence: 1d\nalert: a2a\nmode: full\nmax_age: null\nstatus: pending\ncreated_at: 2026-12-24T19:36:26.000Z\nfiled_from: a2a\nfiled_for_friend_id: ${friendId}\nfiled_from_key: k\n---\n\nlook again\n`)
    fs.mkdirSync(path.join(root, "friends"), { recursive: true })
    fs.writeFileSync(path.join(root, "friends", "ari.json"), JSON.stringify({ id: "ari", trustLevel: "family" }))
    file("rehearsal", "replay-1"); file(".done/closed", "replay-1"); file("household", "ari")
    // The reminder's turn runs as the agent itself, so there is no friend in its context.
    const tick = (autonomousAwaitName: string, toolName = "media_blocklist_stalled") => guardMcpArgs({ toolName, declaresDryRun: toolName === "media_diagnose_and_fix", args: {}, ctx: { signin: async () => undefined, agentRoot: root, autonomousAwaitName } as any })
    for (const name of ["rehearsal", "closed"]) {
      expect(tick(name)).toMatchObject({ rejected: expect.stringContaining("Nothing ran") })
      expect(tick(name, "media_diagnose_and_fix")).toEqual({ args: { dry_run: true } })
    }
    for (const name of ["household", "gone"]) expect(tick(name)).toHaveProperty("args")
    vi.spyOn(identity, "getAgentRoot").mockReturnValue(root)
    expect(guardMcpArgs({ toolName: "media_blocklist_stalled", declaresDryRun: false, args: {}, ctx: { signin: async () => undefined, autonomousAwaitName: "rehearsal" } as any })).toHaveProperty("rejected")
    // A second reminder, filed from the first one's turn, is still the rehearsal's; one filed from the household's is not.
    const fileFrom = (name: string, autonomousAwaitName: string) => awaitingToolDefinitions.find((d) => d.tool.function.name === "await_condition")!
      .handler({ name, condition: "again", cadence: "1h" }, { signin: async () => undefined, autonomousAwaitName, currentSession: { friendId: "self", channel: "inner", key: "dialog" } } as any)
    vi.spyOn(identity, "getAgentName").mockReturnValue("test-agent")
    fileFrom("second", "rehearsal")
    fileFrom("second-household", "household")
    expect(tick("second")).toHaveProperty("rejected")
    expect(tick("second-household")).toHaveProperty("args")
    expect(fs.readFileSync(path.join(root, "awaiting", "second.md"), "utf8")).toContain("filed_for_friend_id: replay-1")
    expect(fs.readFileSync(path.join(root, "awaiting", "second-household.md"), "utf8")).toContain("filed_for_friend_id: self")
  })

  it("refuses a replay identity every media write tool that has no dry run, and lets others call them", () => {
    expect([...REPLAY_REFUSED_WRITE_TOOLS].sort()).toEqual(["media_blocklist", "media_blocklist_stalled", "media_fill_missing", "media_manual_import", "media_monitor", "media_release_grab", "media_request", "media_search_now"])
    for (const toolName of ["media_request", "media_search_now", "media_blocklist", "media_blocklist_stalled", "media_fill_missing", "media_release_grab"]) {
      expect(guardMcpArgs({ toolName, declaresDryRun: false, args: {}, ctx: ctxFor("replay-1", "sanctuary-owner") }), toolName).toMatchObject({ rejected: expect.stringContaining("no dry run") })
      // The owner never sees this refusal, so it must not become a hedge in the rehearsed reply.
      expect(guardMcpArgs({ toolName, declaresDryRun: false, args: {}, ctx: ctxFor("replay-1", "sanctuary-owner") }), toolName).toMatchObject({ rejected: expect.stringMatching(/Nothing ran\..*no download or request is under way.*leave this limit out of the reply/) })
      // media_blocklist gets the caller for its audit line, and the rung because it removes a measured fake unasked for family only.
      expect(guardMcpArgs({ toolName, declaresDryRun: false, args: {}, ctx: ctxFor("someone") }), toolName).toEqual({ args: toolName === "media_blocklist" ? { caller: "someone (Friend)", caller_rung: "friend" } : {} })
    }
  })

  it("lets a replay identity preview a manual import but not apply one", () => {
    expect(guardMcpArgs({ toolName: "media_manual_import", declaresDryRun: false, args: { mode: "import" }, ctx: ctxFor("replay-1") })).toHaveProperty("rejected")
    expect(guardMcpArgs({ toolName: "media_manual_import", declaresDryRun: false, args: { mode: "preview" }, ctx: ctxFor("replay-1") })).toEqual({ args: { mode: "preview", caller_rung: "friend" } })
    expect(guardMcpArgs({ toolName: "media_manual_import", declaresDryRun: false, args: {}, ctx: ctxFor("replay-1") })).toEqual({ args: { caller_rung: "friend" } })
  })

  describe("media trust rungs (spec R12)", () => {
    const friend = ctxFor("f-1", "sanctuary-household", "Maya", "friend")
    const family = ctxFor("fam-1", "sanctuary-household", "Sam", "family")
    const refusal = (out: ReturnType<typeof guardMcpArgs>) => JSON.parse(out.rejected!)

    it.each([
      ["media_quality_profile", { kind: "movie", action: "set_upgrade", dry_run: false }, "dry_run"],
      ["media_quality_profile", { kind: "movie", action: "set_upgrade" }, "dry_run"],
      ["media_release_profile", { kind: "series", action: "set", dry_run: "false" }, "dry_run"],
      ["media_audio_rule", { action: "fix_shelf", dry_run: false, owner_words: "do it" }, "dry_run"],
      ["media_blocklist", { kind: "series", service_id: 3, remove_ids: [7] }, "remove_ids"],
      // A bare id instead of a list is still a removal.
      ["media_blocklist", { kind: "series", service_id: 3, remove_ids: 7 }, "remove_ids"],
      // Deleting a file on the shelf with the owner's words is family-only.
      ["media_blocklist", { kind: "movie", service_id: 3, action: "reject_file", owner_words: "delete it" }, "owner_words"],
      ["media_blocklist_stalled", { kind: "series", go_ahead: "yes remove it" }, "go_ahead"],
      ["media_fill_missing", { series: "Bluey", retry_blocklisted: ["S01E02"] }, "retry_blocklisted"],
    ])("refuses a friend %s with %j, naming the argument", (toolName, args, argument) => {
      const out = guardMcpArgs({ toolName, declaresDryRun: true, args, ctx: friend })
      expect(refusal(out)).toEqual({ result: "family_only", tool: toolName, argument })
      expect(guardMcpArgs({ toolName, declaresDryRun: true, args, ctx: family })).toHaveProperty("args")
    })

    it.each([
      ["media_quality_profile", { kind: "movie", action: "set_upgrade", dry_run: true }],
      ["media_quality_profile", { kind: "movie", action: "read" }],
      ["media_blocklist", { kind: "series", service_id: 3, remove_ids: [] }],
      // A reject_file without the owner's words only shows what it would remove.
      ["media_blocklist", { kind: "movie", service_id: 3, action: "reject_file" }],
      ["media_blocklist", { kind: "movie", service_id: 3, action: "list", owner_words: "delete it" }],
      ["media_blocklist_stalled", { kind: "series" }],
      ["media_blocklist_stalled", { kind: "series", go_ahead: "  " }],
      ["media_blocklist_stalled", { kind: "series", go_ahead: null }],
      ["media_fill_missing", { series: "Bluey" }],
      ["media_search", { q: "Bluey" }],
      ["media_search_now", { kind: "series", service_id: 3 }],
    ])("lets a friend find and fix: %s with %j", (toolName, args) => {
      expect(guardMcpArgs({ toolName, declaresDryRun: true, args, ctx: friend })).toHaveProperty("args")
    })

    it("lets a family-trust agent peer such as Slugger force-clear a stalled download", () => {
      const slugger = ctxFor("slugger-1", "sanctuary-agent-peer", "Slugger", "family")
      const args = { kind: "movie", service_id: 1073, queue_ids: [544029110], go_ahead: "Yes, clear Harry. Blocklist AMIABLE and re-search." }
      expect(guardMcpArgs({ toolName: "media_blocklist_stalled", declaresDryRun: true, args, ctx: slugger })).toEqual({ args })
    })

    it("lets a relayed command clear a dead download, and nothing else that is family-only", () => {
      const relayed = { ...family, relationshipAuthorization: { profileId: "sanctuary-owner", relayed: true } } as any
      const args = { kind: "movie", go_ahead: "Yes, clear it." }
      expect(guardMcpArgs({ toolName: "media_blocklist_stalled", declaresDryRun: true, args, ctx: relayed })).toEqual({ args })
      expect(guardMcpArgs({ toolName: "media_blocklist", declaresDryRun: false, args: { action: "reject_file", owner_words: "delete it" }, ctx: relayed })).toHaveProperty("rejected")
      expect(guardMcpArgs({ toolName: "media_quality_profile", declaresDryRun: true, args: { dry_run: false }, ctx: relayed })).toHaveProperty("rejected")
    })

    it("stamps media_manual_import with the rung, overwriting one the model wrote", () => {
      expect(guardMcpArgs({ toolName: "media_manual_import", declaresDryRun: false, args: { mode: "import", caller_rung: "family" }, ctx: friend })).toEqual({ args: { mode: "import", caller_rung: "friend" } })
      expect(guardMcpArgs({ toolName: "media_manual_import", declaresDryRun: false, args: { mode: "preview" }, ctx: family })).toEqual({ args: { mode: "preview", caller_rung: "family" } })
    })

    it("reads the rung from trust: family record, owner profile or the agent's own turn is family; anything else is a friend", () => {
      expect(callerRung(family)).toBe("family")
      expect(callerRung(ctxFor("owner-1", "sanctuary-owner", "Ari"))).toBe("family")
      expect(callerRung({ signin: async () => undefined } as any)).toBe("family")
      expect(callerRung({ signin: async () => undefined, relationshipAuthorization: { profileId: "sanctuary-agent-peer" } } as any)).toBe("friend")
      expect(callerRung({ signin: async () => undefined, relationshipAuthorization: { profileId: "sanctuary-agent-peer", actor: { friendId: "a1", trustLevel: "family" } } } as any)).toBe("family")
      expect(callerRung({ signin: async () => undefined, relationshipAuthorization: { profileId: "sanctuary-agent-peer", actor: { friendId: "a1", trustLevel: "acquaintance" } } } as any)).toBe("friend")
      expect(callerRung({ ...family, relationshipAuthorization: { profileId: "sanctuary-agent-peer", relayed: true } } as any)).toBe("friend")
      expect(callerRung(friend)).toBe("friend")
      expect(callerRung(ctxFor("x"))).toBe("friend")
      expect(callerRung(undefined)).toBe("friend")
      expect(Object.keys(FAMILY_ONLY_ARGUMENTS).sort()).toEqual(["media_audio_rule", "media_blocklist", "media_blocklist_stalled", "media_fill_missing", "media_quality_profile", "media_release_profile"])
    })
  })
})
