import { beforeEach, describe, expect, it, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import type { FriendRecord } from "@ouro.bot/friends"
import { useRelationshipRoles } from "../test-helpers/relationship-roles"

useRelationshipRoles()

const mockTaskModule = {
  getBoard: vi.fn(),
  createTask: vi.fn(),
  updateStatus: vi.fn(),
  boardStatus: vi.fn(),
  boardAction: vi.fn(),
  boardDeps: vi.fn(),
  boardSessions: vi.fn(),
}

let agentRoot = ""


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
    getAgentRoot: vi.fn(() => agentRoot),
    getRepoRoot: vi.fn(() => "/mock/repo"),
    getAgentBundlesRoot: vi.fn(() => "/mock/AgentBundles"),
    resetIdentity: vi.fn(),
  }
})

function makeFriend(overrides: Partial<FriendRecord> = {}): FriendRecord {
  return {
    id: "friend-1",
    name: "Jordan",
    role: "friend",
    trustLevel: "friend",
    connections: [],
    externalIds: [],
    tenantMemberships: [],
    toolPreferences: {},
    notes: {
      role: { value: "engineer", savedAt: "2026-03-06T00:00:00.000Z" },
    },
    totalTokens: 0,
    createdAt: "2026-03-06T00:00:00.000Z",
    updatedAt: "2026-03-06T00:00:00.000Z",
    schemaVersion: 1,
    ...overrides,
  }
}

describe("notes/friend tools", () => {
  beforeEach(() => {
    agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "tools-notes-friend-"))
    fs.mkdirSync(path.join(agentRoot, "desk", "_record", "diary"), { recursive: true })
    fs.mkdirSync(path.join(agentRoot, "friends"), { recursive: true })

    mockTaskModule.getBoard.mockReset().mockReturnValue({
      compact: "",
      full: "",
      byStatus: {
        drafting: [],
        processing: [],
        validating: [],
        collaborating: [],
        paused: [],
        blocked: [],
        done: [],
        cancelled: [],
      },
      actionRequired: [],
      unresolvedDependencies: [],
      activeSessions: [],
    })
    mockTaskModule.createTask.mockReset()
    mockTaskModule.updateStatus.mockReset().mockReturnValue({ ok: true, from: "drafting", to: "processing", archived: [] })
    mockTaskModule.boardStatus.mockReset().mockReturnValue([])
    mockTaskModule.boardAction.mockReset().mockReturnValue([])
    mockTaskModule.boardDeps.mockReset().mockReturnValue([])
    mockTaskModule.boardSessions.mockReset().mockReturnValue([])
  })

  it("diary_write writes a diary entry through execTool", async () => {
    const { execTool } = await import("../../repertoire/tools")

    const result = await execTool("diary_write", { entry: "Ari prefers terse progress updates", about: "ari" })

    expect(result.toLowerCase()).toContain("saved")

    const factsPath = path.join(agentRoot, "desk", "_record", "diary", "facts.jsonl")
    const raw = fs.readFileSync(factsPath, "utf8").trim()
    expect(raw.length).toBeGreaterThan(0)
    const saved = JSON.parse(raw.split("\n")[0]) as {
      text: string
      source: string
      about?: string
      embedding: number[]
    }

    expect(saved.text).toBe("Ari prefers terse progress updates")
    expect(saved.source).toBe("tool:diary_write")
    expect(saved.about).toBe("ari")
    expect(Array.isArray(saved.embedding)).toBe(true)
  })

  it("diary_write validates entry argument", async () => {
    const { execTool } = await import("../../repertoire/tools")

    const result = await execTool("diary_write", { entry: "   " })
    expect(result.toLowerCase()).toContain("entry")
    expect(result.toLowerCase()).toContain("required")
  })

  it("diary_write validates missing entry argument", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const result = await execTool("diary_write", {})
    expect(result.toLowerCase()).toContain("entry")
    expect(result.toLowerCase()).toContain("required")
  })

  it("diary_write ignores non-string about values", async () => {
    const { execTool } = await import("../../repertoire/tools")

    await execTool("diary_write", { entry: "Persist without about", about: { bad: "value" } as unknown as string })
    const factsPath = path.join(agentRoot, "desk", "_record", "diary", "facts.jsonl")
    const saved = JSON.parse(fs.readFileSync(factsPath, "utf8").trim().split("\n")[0]) as {
      about?: string
    }
    expect(saved.about).toBeUndefined()
  })

  it("consult_diary returns recent diary facts when no query is provided", async () => {
    const { execTool } = await import("../../repertoire/tools")
    fs.writeFileSync(path.join(agentRoot, "desk", "_record", "diary", "facts.jsonl"), [
      JSON.stringify({ id: "older", text: "Older fact", source: "test", about: "record", createdAt: "2026-06-08T10:00:00.000Z", embedding: [] }),
      JSON.stringify({ id: "newer", text: "Newer fact", source: "test", about: "record", createdAt: "2026-06-08T11:00:00.000Z", embedding: [] }),
    ].join("\n"), "utf8")

    const result = JSON.parse(await execTool("consult_diary", { limit: "not-a-number" })) as { items: Array<{ text: string; about?: string }> }

    expect(result.items).toHaveLength(2)
    expect(result.items[0].text).toBe("Newer fact")
    expect(result.items[0].about).toBe("record")

    const defaultLimitResult = JSON.parse(await execTool("consult_diary", {})) as { items: Array<{ text: string }> }
    expect(defaultLimitResult.items).toHaveLength(2)
  })

  it("consult_diary searches diary facts when a query is provided", async () => {
    const { execTool } = await import("../../repertoire/tools")
    fs.writeFileSync(path.join(agentRoot, "desk", "_record", "diary", "facts.jsonl"), [
      JSON.stringify({ id: "pizza", text: "Ari likes mushroom pizza", source: "test", createdAt: "2026-06-08T10:00:00.000Z", embedding: [], provenance: { tool: "diary_write", channel: "cli" } }),
      JSON.stringify({ id: "typescript", text: "Ari prefers strict TypeScript checks", source: "test", createdAt: "2026-06-08T11:00:00.000Z", embedding: [] }),
    ].join("\n"), "utf8")

    const result = JSON.parse(await execTool("consult_diary", { query: "pizza", limit: "100" })) as { items: Array<{ text: string; provenance?: unknown }> }

    expect(result.items.map((item) => item.text)).toContain("Ari likes mushroom pizza")
    expect(result.items.map((item) => item.text)).not.toContain("Ari prefers strict TypeScript checks")
    expect(result.items[0].provenance).toEqual({ tool: "diary_write", channel: "cli" })
  })

  it("consult_diary returns an error string when diary facts cannot be read", async () => {
    const { execTool } = await import("../../repertoire/tools")
    fs.mkdirSync(path.join(agentRoot, "desk", "_record", "diary", "facts.jsonl"), { recursive: true })

    const result = await execTool("consult_diary", { limit: "1" })

    expect(result).toContain("error:")
  })

  it("get_friend_note returns a specific friend record via friendStore", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const friend = makeFriend({ id: "friend-lookup", name: "Jordan Lee" })

    const friendStore = {
      get: vi.fn(async (id: string) => (id === "friend-lookup" ? friend : null)),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
    }

    const result = await execTool("get_friend_note", { friendId: "friend-lookup" }, {
      signin: async () => undefined,
      friendStore,
    })

    expect(result).toContain("Jordan Lee")
    expect(result).toContain("friend-lookup")
    expect(result).toContain("engineer")
  })

  it("get_friend_note requires friend store and friendId", async () => {
    const { execTool } = await import("../../repertoire/tools")

    const missingId = await execTool("get_friend_note", {}, {
      signin: async () => undefined,
      friendStore: {
        get: vi.fn(async () => null),
        put: vi.fn(),
        delete: vi.fn(),
        findByExternalId: vi.fn(),
      },
    })
    expect(missingId.toLowerCase()).toContain("friendid")

    const missingStore = await execTool("get_friend_note", { friendId: "x" }, {
      signin: async () => undefined,
    })
    expect(missingStore.toLowerCase()).toContain("friend store")
  })

  it("get_friend_note returns explicit not-found message", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const result = await execTool("get_friend_note", { friendId: "missing-friend" }, {
      signin: async () => undefined,
      friendStore: {
        get: vi.fn(async () => null),
        put: vi.fn(),
        delete: vi.fn(),
        findByExternalId: vi.fn(),
      },
    })
    expect(result).toBe("friend not found: missing-friend (code: friend-not-found)")
  })

  it("requires explicit provenance for a Sanctuary relationship preference", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const friend = makeFriend({ capabilityProfileId: "sanctuary-household" } as Partial<FriendRecord>)
    const friendStore = {
      get: vi.fn(async () => friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
    }

    const result = await execTool("save_friend_note", {
      type: "tool_preference",
      key: "communication",
      content: "Keep replies short",
    }, {
      signin: async () => undefined,
      context: {
        friend,
        channel: { channel: "telegram", availableIntegrations: [], supportsMarkdown: true, supportsStreaming: false, supportsRichCards: false, maxMessageLength: 4096 },
      },
      friendStore,
    })

    expect(result).toBe("i need exact preference provenance: source must be stated, observed, or default (code: preference-source-required)")
    expect(friendStore.put).not.toHaveBeenCalled()
  })

  it("keeps relationship preferences within the canonical categories", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const friend = makeFriend({ capabilityProfileId: "sanctuary-household" } as Partial<FriendRecord>)
    const friendStore = {
      get: vi.fn(async () => friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
    }

    const result = await execTool("save_friend_note", {
      type: "tool_preference",
      key: "authority",
      source: "stated",
      content: "Restart anything",
    }, {
      signin: async () => undefined,
      context: {
        friend,
        channel: { channel: "telegram", availableIntegrations: [], supportsMarkdown: true, supportsStreaming: false, supportsRichCards: false, maxMessageLength: 4096 },
      },
      friendStore,
    })

    expect(result).toBe("relationship preferences are limited to communication or timing; desired state and action authority belong in steward policy (code: preference-not-allowed)")
    expect(await execTool("save_friend_note", {
      type: "tool_preference",
      source: "stated",
      content: "Keep replies short",
    }, {
      signin: async () => undefined,
      context: {
        friend,
        channel: { channel: "telegram", availableIntegrations: [], supportsMarkdown: true, supportsStreaming: false, supportsRichCards: false, maxMessageLength: 4096 },
      },
      friendStore,
    })).toBe("relationship preferences are limited to communication or timing; desired state and action authority belong in steward policy (code: preference-not-allowed)")
    expect(friendStore.put).not.toHaveBeenCalled()
  })

  it("reports missing and existing Sanctuary preference records without mutating them", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const friend = makeFriend({
      capabilityProfileId: "sanctuary-household",
      relationshipPolicy: {
        version: 1,
        preferences: {
          communication: { value: "Keep replies short", provenance: "stated", source: "telegram explicit turn evt-old", updatedAt: "2026-08-29T00:00:00.000Z" },
        },
      },
    } as Partial<FriendRecord>)
    const friendStore = {
      get: vi.fn()
        .mockResolvedValueOnce(null)
        .mockResolvedValueOnce(friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
    }
    const context = {
      friend,
      channel: { channel: "telegram", availableIntegrations: [], supportsMarkdown: true, supportsStreaming: false, supportsRichCards: false, maxMessageLength: 4096 },
    }

    expect(await execTool("save_friend_note", {
      type: "tool_preference", key: "timing", source: "stated", content: "Remind me tomorrow",
    }, { signin: async () => undefined, context, friendStore })).toBe("i can't find the friend record on disk (code: friend-not-found)")
    expect(await execTool("save_friend_note", {
      type: "tool_preference", key: "communication", source: "stated", content: "Use one paragraph",
    }, { signin: async () => undefined, context, friendStore })).toBe("relationship preference 'communication' already exists; call again with override: true to replace it (code: override-required)")
    expect(friendStore.put).not.toHaveBeenCalled()
  })

  it.each([
    ["observed", "observed pattern"],
    ["default", "default fallback"],
  ] as const)("records %s Sanctuary preference provenance from the exact session", async (source, sourceKind) => {
    const { execTool } = await import("../../repertoire/tools")
    const friend = makeFriend({ capabilityProfileId: "sanctuary-household" } as Partial<FriendRecord>)
    const friendStore = {
      get: vi.fn(async () => friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
    }

    const result = await execTool("save_friend_note", {
      type: "tool_preference",
      key: "communication",
      source,
      content: "Keep replies short",
    }, {
      signin: async () => undefined,
      context: {
        friend,
        channel: { channel: "telegram", availableIntegrations: [], supportsMarkdown: true, supportsStreaming: false, supportsRichCards: false, maxMessageLength: 4096 },
      },
      agentName: "testagent", agentRoot,
      currentSession: { friendId: friend.id, channel: "telegram", key: "owner" },
      relationshipAuthorization: {
        actor: { friendId: friend.id, trustLevel: "family", sessionEventId: "evt-preference" },
        authorizedContextScopes: [],
        advertisedToolNames: ["save_friend_note"],
        authorizeTool: async () => ({ allowed: true as const, receiptId: "owner" }),
      },
      friendStore,
    })

    expect(result).toContain(`source=telegram ${sourceKind} evt-preference`)
    expect(result).toContain(`provenance=${source}`)
    expect(friendStore.put).toHaveBeenCalledOnce()
  })

  it("labels a stated Sanctuary preference honestly when no session provenance is available", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const friend = makeFriend({ capabilityProfileId: "sanctuary-household" } as Partial<FriendRecord>)
    const friendStore = {
      get: vi.fn(async () => friend),
      put: vi.fn(),
      delete: vi.fn(),
      findByExternalId: vi.fn(),
    }

    const result = await execTool("save_friend_note", {
      type: "tool_preference", key: "timing", source: "stated", content: "Tomorrow morning",
    }, {
      signin: async () => undefined,
      context: {
        friend,
        channel: { channel: "telegram", availableIntegrations: [], supportsMarkdown: true, supportsStreaming: false, supportsRichCards: false, maxMessageLength: 4096 },
      },
      friendStore,
    })

    expect(result).toContain("source=relationship explicit turn unknown-event")
    expect(friendStore.put).toHaveBeenCalledOnce()
  })

  it("friend_list lists all friends sorted by name with default limit", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const friends: FriendRecord[] = [
      makeFriend({ id: "f-a", name: "Bea", trustLevel: "family" }),
      makeFriend({ id: "f-b", name: "Aria", trustLevel: "friend" }),
      makeFriend({ id: "f-c", name: "Cleo", trustLevel: "stranger" }),
    ]
    const result = await execTool("friend_list", {}, {
      signin: async () => undefined,
      friendStore: {
        get: vi.fn(),
        put: vi.fn(),
        delete: vi.fn(),
        findByExternalId: vi.fn(),
        listAll: vi.fn(async () => friends),
      } as any,
    })
    expect(result).toContain("3 friends")
    expect(result.indexOf("Aria")).toBeLessThan(result.indexOf("Bea"))
    expect(result.indexOf("Bea")).toBeLessThan(result.indexOf("Cleo"))
  })

  it("friend_list filters by trust level", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const friends: FriendRecord[] = [
      makeFriend({ id: "f-a", name: "FamilyMember", trustLevel: "family" }),
      makeFriend({ id: "f-b", name: "AcquaintanceX", trustLevel: "stranger" }),
    ]
    const result = await execTool("friend_list", { trust: "family" }, {
      signin: async () => undefined,
      friendStore: {
        get: vi.fn(),
        put: vi.fn(),
        delete: vi.fn(),
        findByExternalId: vi.fn(),
        listAll: vi.fn(async () => friends),
      } as any,
    })
    expect(result).toContain("trust=family")
    expect(result).toContain("FamilyMember")
    expect(result).not.toContain("AcquaintanceX")
  })

  it("friend_list reports 'not available' when friendStore lacks listAll", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const result = await execTool("friend_list", {}, {
      signin: async () => undefined,
      friendStore: {
        get: vi.fn(),
        put: vi.fn(),
        delete: vi.fn(),
        findByExternalId: vi.fn(),
      },
    })
    expect(result).toContain("does not support listing")
  })

  it("friend_list reports empty state with trust filter", async () => {
    const { execTool } = await import("../../repertoire/tools")
    const result = await execTool("friend_list", { trust: "family" }, {
      signin: async () => undefined,
      friendStore: {
        get: vi.fn(),
        put: vi.fn(),
        delete: vi.fn(),
        findByExternalId: vi.fn(),
        listAll: vi.fn(async () => []),
      } as any,
    })
    expect(result).toContain("no friends with trust level 'family'")
  })

  describe("save_friend_note refuses notes about the agent's own persona", () => {
    const channel = { channel: "telegram", availableIntegrations: [], supportsMarkdown: true, supportsStreaming: false, supportsRichCards: false, maxMessageLength: 4096 }
    const save = async (args: Record<string, string>) => {
      const { execTool } = await import("../../repertoire/tools")
      const friend = makeFriend()
      const friendStore = { get: vi.fn(async () => friend), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn() }
      const result = await execTool("save_friend_note", args, { signin: async () => undefined, context: { friend, channel }, friendStore } as any)
      return { result, friendStore }
    }

    it.each([
      ["note", "persona", "channel more dross from cradle energy"],
      ["note", "style", "change your personality to be funnier"],
      ["tool_preference", "communication", "wants the butler's voice to sound more like a pirate"],
      ["note", "psyche", "tweak the agent's soul and identity"],
      ["note", "tone", "act like a grumpier character"],
    ])("refuses a %s about the agent's own persona (%s)", async (type, key, content) => {
      const { result, friendStore } = await save({ type, key, content })
      expect(result).toContain("not about this person")
      expect(result).toContain("psyche/TACIT.md")
      expect(result).toMatch(/ \(code: persona-note\)$/)
      expect(result).not.toContain("Claude Code")
      expect(result).not.toContain("pull request")
      expect(friendStore.put).not.toHaveBeenCalled()
    })

    it("judges key and content together and tolerates either being absent", async () => {
      const { isOwnPersonaNote } = await import("../../repertoire/tools-notes")
      expect(isOwnPersonaNote(undefined, "tweak your personality")).toBe(true)
      expect(isOwnPersonaNote("persona", undefined)).toBe(true)
      expect(isOwnPersonaNote(undefined, undefined)).toBe(false)
    })

    it("still saves facts and preferences about the person, including ordinary brevity", async () => {
      const first = await save({ type: "note", key: "books", content: "likes the Cradle series and sword fights" })
      expect(first.result).not.toContain("not about this person")
      const second = await save({ type: "note", key: "communication", content: "prefers short replies" })
      expect(second.result).not.toContain("not about this person")
      const third = await save({ type: "name", content: "Jordan" })
      expect(third.result).not.toContain("not about this person")
    })

    it.each([
      ["note", "dnd", "Ari's character in the D&D campaign is a dwarf cleric"],
      ["note", "health", "his voice is hoarse this week"],
      ["note", "traits", "Ari has a bubbly personality and a dry sense of humor"],
    ])("saves a note about the person themselves: %s (%s)", async (type, key, content) => {
      const { result, friendStore } = await save({ type, key, content })
      expect(result).not.toContain("not about this person")
      expect(friendStore.put).toHaveBeenCalled()
    })

    it("says in the refusal that a note about the person is fine and only the agent's persona is refused", async () => {
      const { result } = await save({ type: "note", key: "persona", content: "x" })
      expect(result).toContain("a note about the person themselves")
      expect(result).toContain("saves normally")
    })

    it("refuses persona keys on their own", async () => {
      const { isOwnPersonaNote } = await import("../../repertoire/tools-notes")
      for (const key of ["persona", "Personality", " psyche ", "soul"]) expect(isOwnPersonaNote(key, "x"), key).toBe(true)
      expect(isOwnPersonaNote("personal", "x")).toBe(false)
    })
  })

  describe("reachChannel preference", () => {
    const channel = { channel: "bluebubbles" as const, availableIntegrations: [], supportsMarkdown: false, supportsStreaming: false, supportsRichCards: false, maxMessageLength: 4096 }
    function storeFor(friend: FriendRecord) {
      return { get: vi.fn(async () => friend), put: vi.fn(), delete: vi.fn(), findByExternalId: vi.fn() }
    }
    function actor(friend: FriendRecord, trustLevel: "family" | "friend") {
      return {
        actor: { friendId: friend.id, trustLevel, sessionEventId: "evt-reach" },
        authorizedContextScopes: [],
        advertisedToolNames: ["save_friend_note"],
        authorizeTool: async () => ({ allowed: true as const, receiptId: "reach" }),
      }
    }

    it("saves reachChannel for a non-Sanctuary family friend into relationshipPolicy.preferences", async () => {
      const { execTool } = await import("../../repertoire/tools")
      const friend = makeFriend({ trustLevel: "family" })
      const friendStore = storeFor(friend)
      const result = await execTool("save_friend_note", { type: "tool_preference", key: "reachChannel", source: "stated", content: "bluebubbles" }, {
        signin: async () => undefined,
        context: { friend, channel },
        currentSession: { friendId: friend.id, channel: "bluebubbles", key: "chat_any;-;ari" },
        agentName: "testagent", agentRoot,
        relationshipAuthorization: actor(friend, "family"),
        friendStore,
      })
      expect(result).toContain("category=reachChannel; value=bluebubbles")
      expect(friendStore.put).toHaveBeenCalledOnce()
      const stored = friendStore.put.mock.calls[0][1] as FriendRecord
      expect(stored.relationshipPolicy?.preferences.reachChannel).toMatchObject({ value: "bluebubbles", provenance: "stated", source: "bluebubbles explicit turn evt-reach" })
      expect(stored.toolPreferences).toEqual({})
    })

    it("refuses an unknown reachChannel value", async () => {
      const { execTool } = await import("../../repertoire/tools")
      const friend = makeFriend({ trustLevel: "family" })
      const friendStore = storeFor(friend)
      const result = await execTool("save_friend_note", { type: "tool_preference", key: "reachChannel", source: "stated", content: "carrier pigeon" }, {
        signin: async () => undefined, context: { friend, channel }, friendStore,
      })
      expect(result).toBe("i can only reach people on bluebubbles or teams (code: invalid-reach-channel)")
      expect(friendStore.put).not.toHaveBeenCalled()
      const empty = await execTool("save_friend_note", { type: "tool_preference", key: "reachChannel", source: "stated" }, {
        signin: async () => undefined, context: { friend, channel }, friendStore,
      })
      expect(empty).toBe("i can only reach people on bluebubbles or teams (code: invalid-reach-channel)")
      expect(friendStore.put).not.toHaveBeenCalled()
    })

    it("requires source for reachChannel", async () => {
      const { execTool } = await import("../../repertoire/tools")
      const friend = makeFriend({ trustLevel: "family" })
      const friendStore = storeFor(friend)
      const result = await execTool("save_friend_note", { type: "tool_preference", key: "reachChannel", content: "teams" }, {
        signin: async () => undefined, context: { friend, channel }, friendStore,
      })
      expect(result).toBe("i need exact preference provenance: source must be stated, observed, or default (code: preference-source-required)")
      expect(friendStore.put).not.toHaveBeenCalled()
    })

    it("a friend-trust speaker may save their own reachChannel", async () => {
      const { execTool } = await import("../../repertoire/tools")
      const friend = makeFriend()
      const friendStore = storeFor(friend)
      const result = await execTool("save_friend_note", { type: "tool_preference", key: "reachChannel", source: "stated", content: "teams" }, {
        signin: async () => undefined, context: { friend, channel }, agentName: "testagent", agentRoot, relationshipAuthorization: actor(friend, "friend"), friendStore,
      })
      expect(result).toContain("category=reachChannel; value=teams")
      expect(friendStore.put).toHaveBeenCalledOnce()
    })

    it.each([
      ["their preference in someone else's chat", { type: "tool_preference", key: "timing", source: "stated", content: "late" }, "someone-else"],
      ["a preference of another kind", { type: "tool_preference", key: "role", source: "stated", content: "runs the house" }, undefined],
      ["a plain note about themselves", { type: "note", key: "role", content: "runs the house" }, undefined],
    ])("a friend-trust speaker may not save %s", async (_what, args, speakerId) => {
      const { execTool } = await import("../../repertoire/tools")
      const friend = makeFriend()
      const friendStore = storeFor(friend)
      const result = await execTool("save_friend_note", args as Record<string, string>, {
        signin: async () => undefined, context: { friend, channel }, agentName: "testagent", agentRoot, relationshipAuthorization: actor(speakerId ? makeFriend({ id: speakerId }) : friend, "friend"), friendStore,
      })
      expect(result).toBe("household members may only save their own communication or timing preferences; preferences never grant authority (code: preference-not-allowed)")
      expect(friendStore.put).not.toHaveBeenCalled()
    })

    it("a Sanctuary friend may save reachChannel", async () => {
      const { execTool } = await import("../../repertoire/tools")
      const friend = makeFriend({ capabilityProfileId: "sanctuary-household" } as Partial<FriendRecord>)
      const friendStore = storeFor(friend)
      const result = await execTool("save_friend_note", { type: "tool_preference", key: "reachChannel", source: "stated", content: "bluebubbles" }, {
        signin: async () => undefined, context: { friend, channel }, friendStore,
      })
      expect(result).toContain("category=reachChannel; value=bluebubbles")
      expect((friendStore.put.mock.calls[0][1] as FriendRecord).relationshipPolicy?.preferences.reachChannel?.value).toBe("bluebubbles")
    })

    it("asks for override before replacing an existing reachChannel", async () => {
      const { execTool } = await import("../../repertoire/tools")
      const { withRelationshipPreference } = await import("../../repertoire/relationship-authorization")
      const friend = withRelationshipPreference(makeFriend({ trustLevel: "family" }), { category: "reachChannel", value: "teams", provenance: "stated", source: "earlier" })
      const friendStore = storeFor(friend)
      const result = await execTool("save_friend_note", { type: "tool_preference", key: "reachChannel", source: "stated", content: "bluebubbles" }, {
        signin: async () => undefined, context: { friend, channel }, friendStore,
      })
      expect(result).toBe("relationship preference 'reachChannel' already exists; call again with override: true to replace it (code: override-required)")
      expect(friendStore.put).not.toHaveBeenCalled()
    })

    it("names reachChannel and its values in the tool description", async () => {
      const { REACH_CHANNELS } = await import("../../heart/reach-channel")
      const { notesToolDefinitions } = await import("../../repertoire/tools-notes")
      expect(REACH_CHANNELS).toEqual(["bluebubbles", "teams"])
      const fn = notesToolDefinitions.find((def) => def.tool.function.name === "save_friend_note")!.tool.function
      expect(fn.description).toContain("reachChannel")
      expect(JSON.stringify(fn.parameters)).toContain("reachChannel")
    })
  })
})
