import { beforeEach, describe, expect, it, vi } from "vitest"

/** Loads the sample product into this test's fresh modules, as its image does: its status section comes from it. */
async function loadSampleProduct(): Promise<void> {
  const { loadSampleProductNow } = await import("../test-helpers/sample-product")
  await loadSampleProductNow()
}

function makeEmptyBoard() {
  return {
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
    activeBridges: [],
  }
}

const getBoardMock = vi.fn(() => makeEmptyBoard())
const listSessionActivityMock = vi.fn<typeof import("../../heart/session-activity").listSessionActivity>(() => [
  {
    friendId: "friend-1",
    friendName: "Ari",
    channel: "bluebubbles",
    key: "chat:any;-;owner@example.test",
    sessionPath: "/mock/agent-root/state/sessions/friend-1/bluebubbles/chat.json",
    lastActivityAt: "2026-03-21T17:36:03.760Z",
    lastActivityMs: Date.parse("2026-03-21T17:36:03.760Z"),
    activitySource: "friend-facing",
    lastInboundAt: "2026-03-21T17:36:03.760Z",
    lastOutboundAt: "2026-03-21T17:40:03.760Z",
    lastReplyAt: "2026-03-21T17:40:03.760Z",
    unansweredInboundCount: 0,
  },
  {
    friendId: "friend-2",
    friendName: "Jordan",
    channel: "teams",
    key: "thread-1",
    sessionPath: "/mock/agent-root/state/sessions/friend-2/teams/thread-1.json",
    lastActivityAt: "2026-03-21T19:36:03.760Z",
    lastActivityMs: Date.parse("2026-03-21T19:36:03.760Z"),
    activitySource: "friend-facing",
    lastInboundAt: "2026-03-21T19:36:03.760Z",
    lastOutboundAt: null,
    lastReplyAt: null,
    unansweredInboundCount: 1,
  },
])
const readPendingObligationsMock = vi.fn(() => [
  {
    id: "ob-current",
    origin: { friendId: "friend-1", channel: "cli", key: "session" },
    content: "close the loop visibly",
    status: "investigating",
    currentSurface: { kind: "coding", label: "codex coding-083" },
    currentArtifact: null,
    nextAction: "let coding-083 inspect and report back",
    latestNote: "coding lane opened",
    createdAt: "2026-03-21T20:00:00.000Z",
    updatedAt: "2026-03-21T20:01:00.000Z",
  },
])
const listCodingSessionsMock = vi.fn(() => [
  {
    id: "coding-083",
    runner: "codex",
    workdir: "/mock/workspaces/ouroboros",
    taskRef: "inspect-family-status",
    status: "running",
    stdoutTail: "",
    stderrTail: "",
    pid: 83,
    startedAt: "2026-03-21T20:00:00.000Z",
    lastActivityAt: "2026-03-21T20:02:00.000Z",
    endedAt: null,
    restartCount: 0,
    lastExitCode: null,
    lastSignal: null,
    failure: null,
    originSession: { friendId: "friend-1", channel: "cli", key: "session" },
  },
  {
    id: "coding-001",
    runner: "claude",
    workdir: "/mock/workspaces/ouroboros",
    taskRef: "old-fix",
    status: "completed",
    stdoutTail: "done",
    stderrTail: "",
    pid: 1,
    startedAt: "2026-03-21T10:00:00.000Z",
    lastActivityAt: "2026-03-21T10:10:00.000Z",
    endedAt: "2026-03-21T10:10:00.000Z",
    restartCount: 0,
    lastExitCode: 0,
    lastSignal: null,
    failure: null,
    originSession: { friendId: "friend-1", channel: "bluebubbles", key: "chat:any;-;owner@example.test" },
  },
])
const listBackgroundOperationsMock = vi.fn(() => [])
const sessionFs = vi.hoisted(() => ({
  existsSync: vi.fn(),
  statSync: vi.fn(),
  readFileSync: vi.fn(),
  writeFileSync: vi.fn(),
  readdirSync: vi.fn(),
  mkdirSync: vi.fn(),
}))
vi.mock("fs", () => sessionFs)

vi.mock("child_process", () => ({
  execSync: vi.fn(),
  spawnSync: vi.fn(),
}))

vi.mock("../../repertoire/skills", () => ({
  listSkills: vi.fn(),
  loadSkill: vi.fn(),
}))


vi.mock("../../heart/identity", () => ({
  getAgentRoot: vi.fn(() => "/mock/agent-root"),
  getAgentName: vi.fn(() => "slugger"),
  loadAgentConfig: vi.fn(() => ({
    provider: "anthropic",
    humanFacing: { provider: "minimax", model: "MiniMax-M3" },
    agentFacing: { provider: "minimax", model: "MiniMax-M3" },
    context: { maxTokens: 80000, contextMargin: 20 },
    phrases: { thinking: [], tool: [], followup: [] },
  })),
  DEFAULT_AGENT_CONTEXT: { maxTokens: 80000, contextMargin: 20 },
}))

vi.mock("../../heart/session-activity", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../heart/session-activity")>()
  return {
    ...actual,
    listSessionActivity: listSessionActivityMock,
  }
})

vi.mock("../../heart/daemon/thoughts", () => ({
  extractThoughtResponseFromMessages: vi.fn(() => null),
  formatSurfacedValue: vi.fn((value) => value),
  getPrivateRuntimeSessionPath: vi.fn(() => "/mock/agent-root/state/sessions/self/inner/dialog.json"),
  readPrivateRuntimeStatus: vi.fn(() => ({
    queue: "clear",
    wake: "clear",
    processing: "started",
    surfaced: "nothing recent",
  })),
  readPrivateRuntimeRawData: vi.fn(() => ({
    pendingMessages: [],
    turns: [],
    runtimeState: null,
  })),
  derivePrivateRuntimeStatus: vi.fn(() => ({
    queue: "clear",
    wake: "clear",
    processing: "started",
    surfaced: "nothing recent",
    origin: null,
    contentSnippet: null,
    obligationPending: false,
  })),
  deriveInnerJob: vi.fn(() => ({
    status: "running",
    content: "inspect family-status world-state",
    origin: null,
    mode: "reflect",
    obligationStatus: "active",
    surfacedResult: null,
    queuedAt: null,
    startedAt: "2026-03-21T20:00:00.000Z",
    surfacedAt: null,
  })),
}))

vi.mock("../../heart/bridges/manager", () => ({
  createBridgeManager: vi.fn(() => ({
    findBridgesForSession: vi.fn(() => []),
  })),
  formatBridgeStatus: vi.fn(() => "bridge"),
}))

vi.mock("../../arc/obligations", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../arc/obligations")>()
  return {
    ...actual,
    createObligation: vi.fn(),
    readPendingObligations: readPendingObligationsMock,
  }
})

vi.mock("../../repertoire/coding", () => ({
  getCodingSessionManager: vi.fn(() => ({
    listSessions: listCodingSessionsMock,
  })),
}))

vi.mock("../../heart/background-operations", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../heart/background-operations")>()),
  listBackgroundOperations: listBackgroundOperationsMock,
}))

describe("query_active_work tool", () => {
  beforeEach(() => {
    vi.resetModules()
    getBoardMock.mockReset()
    getBoardMock.mockImplementation(() => makeEmptyBoard())
    listSessionActivityMock.mockReset()
    listSessionActivityMock.mockImplementation(() => [
      {
        friendId: "friend-1",
        friendName: "Ari",
        channel: "bluebubbles",
        key: "chat:any;-;owner@example.test",
        sessionPath: "/mock/agent-root/state/sessions/friend-1/bluebubbles/chat.json",
        lastActivityAt: "2026-03-21T17:36:03.760Z",
        lastActivityMs: Date.parse("2026-03-21T17:36:03.760Z"),
        activitySource: "friend-facing",
        lastInboundAt: "2026-03-21T17:36:03.760Z",
        lastOutboundAt: "2026-03-21T17:40:03.760Z",
        lastReplyAt: "2026-03-21T17:40:03.760Z",
        unansweredInboundCount: 0,
      },
      {
        friendId: "friend-2",
        friendName: "Jordan",
        channel: "teams",
        key: "thread-1",
        sessionPath: "/mock/agent-root/state/sessions/friend-2/teams/thread-1.json",
        lastActivityAt: "2026-03-21T19:36:03.760Z",
        lastActivityMs: Date.parse("2026-03-21T19:36:03.760Z"),
        activitySource: "friend-facing",
        lastInboundAt: "2026-03-21T19:36:03.760Z",
        lastOutboundAt: null,
        lastReplyAt: null,
        unansweredInboundCount: 1,
      },
    ])
    readPendingObligationsMock.mockReset()
    readPendingObligationsMock.mockImplementation(() => [
      {
        id: "ob-current",
        origin: { friendId: "friend-1", channel: "cli", key: "session" },
        content: "close the loop visibly",
        status: "investigating",
        currentSurface: { kind: "coding", label: "codex coding-083" },
        currentArtifact: null,
        nextAction: "let coding-083 inspect and report back",
        latestNote: "coding lane opened",
        createdAt: "2026-03-21T20:00:00.000Z",
        updatedAt: "2026-03-21T20:01:00.000Z",
      },
    ])
    listCodingSessionsMock.mockReset()
    listCodingSessionsMock.mockImplementation(() => [
      {
        id: "coding-083",
        runner: "codex",
        workdir: "/mock/workspaces/ouroboros",
        taskRef: "inspect-family-status",
        status: "running",
        stdoutTail: "",
        stderrTail: "",
        pid: 83,
        startedAt: "2026-03-21T20:00:00.000Z",
        lastActivityAt: "2026-03-21T20:02:00.000Z",
        endedAt: null,
        restartCount: 0,
        lastExitCode: null,
        lastSignal: null,
        failure: null,
        originSession: { friendId: "friend-1", channel: "cli", key: "session" },
      },
      {
        id: "coding-001",
        runner: "claude",
        workdir: "/mock/workspaces/ouroboros",
        taskRef: "old-fix",
        status: "completed",
        stdoutTail: "done",
        stderrTail: "",
        pid: 1,
        startedAt: "2026-03-21T10:00:00.000Z",
        lastActivityAt: "2026-03-21T10:10:00.000Z",
        endedAt: "2026-03-21T10:10:00.000Z",
        restartCount: 0,
        lastExitCode: 0,
        lastSignal: null,
        failure: null,
        originSession: { friendId: "friend-1", channel: "bluebubbles", key: "chat:any;-;owner@example.test" },
      },
    ])
    listBackgroundOperationsMock.mockReset()
    listBackgroundOperationsMock.mockImplementation(() => [])
  })

  it("is registered in baseToolDefinitions", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")
    expect(tool).toBeDefined()
    expect(tool!.tool.function.parameters).toMatchObject({
      type: "object",
      properties: {},
    })
  })

  it.each([false, true])("lists a follow-up i promised, with when it is due, with product sections: %s", async (product) => {
    const identity = await import("../../heart/identity")
    vi.mocked(identity.getAgentName).mockReturnValue(product ? "caretaker" : "slugger")
    if (product) await loadSampleProduct()
    sessionFs.readdirSync.mockImplementation((dir: string) => String(dir).replaceAll("\\", "/").endsWith("/awaiting") ? ["check-back-1.md"] : [])
    sessionFs.readFileSync.mockImplementation((file: string) => {
      if (String(file).replaceAll("\\", "/").endsWith("/awaiting/check-back-1.md")) return "---\ncondition: the build finished\nwake_at: 2026-03-22T09:00:00.000Z\nstatus: pending\n---\n"
      throw new Error("ENOENT")
    })
    try {
      const { baseToolDefinitions } = await import("../../repertoire/tools-base")
      const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!
      const result = await tool.handler({}, { signin: async () => undefined })
      expect(result).toContain("## what i'm waiting on\n- check-back-1: the build finished (due 2026-03-22T09:00:00.000Z)")
      if (product) expect(result).toContain("sample status all 0+10")
      else expect(result).not.toContain("sample status")
    } finally {
      vi.mocked(identity.getAgentName).mockReturnValue("slugger")
      sessionFs.readdirSync.mockReset()
      sessionFs.readFileSync.mockReset()
    }
  })

  it("returns one top-level live world-state surface", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!

    const result = await tool.handler({}, {
      signin: async () => undefined,
      currentSession: {
        friendId: "friend-1",
        channel: "cli",
        key: "session",
      },
    } as any)

    expect(result).toContain("this is my current top-level live world-state.")
    expect(result).toContain("## what i'm holding")
    expect(result).toContain("this is my top-level live world-state right now.")
    expect(result).toContain("## contact timing")
    expect(result).toContain("freshest friend-facing contact: Jordan/teams/thread-1")
    expect(result).toContain("1 unanswered inbound message")
    expect(result).toContain("## live coding work")
    expect(result).toContain("codex coding-083")
    expect(result).toContain("## other active sessions")
    expect(result).toContain("- Jordan/teams/thread-1: [active]")
    expect(result).not.toContain("Ari/bluebubbles/chat:any;-;owner@example.test")
    expect(result).not.toContain("coding-001")
  })

  it("shows who still needs a reply after a release, irrespective of peer, channel or age", async ({ onTestFinished }) => {
    const { listSessionActivity } = await vi.importActual<typeof import("../../heart/session-activity")>("../../heart/session-activity")
    listSessionActivityMock.mockImplementation(listSessionActivity)
    listCodingSessionsMock.mockReturnValue([])
    readPendingObligationsMock.mockReturnValue([])
    const now = Date.now()
    const old = now - 8 * 24 * 60 * 60 * 1000
    const question = { role: "user", content: "(replay) what time is it?" }
    const reply = { role: "assistant", content: "10:02" }
    const settle = { role: "assistant", content: null, toolCalls: [
      { id: "final", type: "function", function: { name: "settle", arguments: '{"answer":"10:02","intent":"complete"}' } },
    ] }
    const delivered = { role: "tool", toolCallId: "final", content: "(delivered)" }
    const prepared = { ...delivered, content: "(reply prepared; delivery unconfirmed)" }
    const fromPeer = (id: string, answered: boolean) => ({ ...question, provenance: { inbound: { messageId: `a2a:${id}`, answered } } })
    const root = "/mock/agent-root/state/sessions"
    const files = new Map<string, { mtime: Date; data: string }>()
    function chat(path: string, events: object[], at = now) {
      const mtime = new Date(at)
      files.set(`${root}/${path}.json`, {
        mtime,
        data: JSON.stringify({ version: 2, events, projection: {}, state: { lastFriendActivityAt: mtime.toISOString() } }),
      })
    }
    sessionFs.existsSync.mockImplementation((path: string) => path === root)
    sessionFs.readdirSync.mockImplementation((dir: string) => [...new Set([...files.keys()]
      .filter((file) => file.startsWith(`${dir}/`)).map((file) => file.slice(dir.length + 1).split("/")[0]))])
    sessionFs.statSync.mockImplementation((path: string) => {
      const { mtime } = files.get(path)!
      return { mtime, mtimeMs: mtime.getTime() }
    })
    sessionFs.readFileSync.mockImplementation((path: string) => files.get(path)?.data ?? "{}")
    onTestFinished(() => { for (const mock of Object.values(sessionFs)) mock.mockReset() })
    const { sessionToolDefinitions } = await import("../../repertoire/tools-session")
    const tool = sessionToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!
    chat("peer/a2a/finished", [question, settle, delivered])
    chat("peer/a2a/filed", [{ role: "user", content: "file an await named replay_plain_sample" }, reply])
    chat("peer/telegram/settled", [question, reply])
    chat("peer/cli/empty", [])
    expect(await tool.handler({})).not.toMatch(/other active sessions|contact timing|peer\//)

    // Match the size of the release peer's directory in #3795.
    for (let i = 0; i < 3842; i++) chat(`peer/a2a/release-${i}`, [fromPeer(`release-${i}`, true), settle, prepared])
    chat("peer/a2a/waiting", [question])
    chat("peer/a2a/refused", [question, settle, { ...delivered, content: "rejected: nothing was sent." }])
    chat("peer/a2a/unconfirmed", [fromPeer("lost", false), settle, prepared])
    chat("peer/a2a/disconnected", [fromPeer("disconnected", false), reply])
    chat("peer/teams/reopened", [question, settle, delivered, question])
    chat("other/a2a/last-week", [question], old)
    chat("other/telegram/older", [question], old)
    chat("peer/mcp/checking", [question, { role: "assistant", content: null, toolCalls: [
      { id: "call", type: "function", function: { name: "lookup", arguments: "{}" } },
    ] }, { role: "tool", toolCallId: "call", content: "10:02" }])
    chat("peer/cli/notice", [question, { ...reply, provenance: { outbound: { origin: "proactive", deliveryId: "notice" } } }])
    chat("peer/telegram/promised_result", [question, settle, delivered], old)
    const origin = { friendId: "peer", channel: "telegram", key: "promised:result" }
    readPendingObligationsMock.mockReturnValue([{
      id: "owed", origin, owedTo: origin, status: "pending", content: "send the report", createdAt: new Date(old).toISOString(),
    }])
    sessionFs.readFileSync.mockClear()
    const result = await tool.handler({})
    expect(sessionFs.readFileSync.mock.calls.filter(([file]) => file === "/mock/agent-root/friends/peer.json")).toHaveLength(1)
    expect(result).not.toMatch(/release-\d+|finished|filed|settled|empty/)
    expect(result).toContain("send the report")
    const sessions = result.split("## other active sessions\n")[1]!.split("\n\n")[0]!
    expect(sessions.split("\n").map((row) => row.split(": [")[0]).sort()).toEqual([
      "- other/a2a/last-week", "- other/telegram/older", "- peer/a2a/disconnected", "- peer/a2a/refused", "- peer/a2a/unconfirmed",
      "- peer/a2a/waiting", "- peer/cli/notice",
      "- peer/mcp/checking", "- peer/teams/reopened", "- peer/telegram/promised:result",
    ])
  })

  it("adds the product's status sections only for the agent the product runs", async () => {
    const identity = await import("../../heart/identity")
    vi.mocked(identity.getAgentName).mockReturnValue("caretaker")
    await loadSampleProduct()
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!
    const result = await tool.handler({}, { signin: async () => undefined } as any)
    expect(result).toContain("this is my current top-level live world-state.")
    expect(result).toMatch(/\n\nsample status all 0\+10$/u)
    vi.mocked(identity.getAgentName).mockReturnValue("slugger")
    await expect(tool.handler({}, { signin: async () => undefined } as any)).resolves.not.toContain("sample status")
  })

  it("bounds and defaults the product's status paging arguments at the tool boundary", async () => {
    const identity = await import("../../heart/identity")
    vi.mocked(identity.getAgentName).mockReturnValue("caretaker")
    await loadSampleProduct()
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!

    const clamped = await tool.handler({ section: "events", offset: "99999", limit: "0" }, { signin: async () => undefined } as any)
    const defaulted = await tool.handler({ section: "events", offset: "invalid", limit: "invalid" }, { signin: async () => undefined } as any)

    expect(clamped).toContain("sample status events 10000+1")
    expect(defaulted).toContain("sample status events 0+10")
    vi.mocked(identity.getAgentName).mockReturnValue("slugger")
  })

  it("shows other live work even without a current session", async () => {
    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!

    const result = await tool.handler({}, {
      signin: async () => undefined,
    } as any)

    expect(result).toContain("this is my current top-level live world-state.")
    expect(result).toContain("## other active sessions")
    expect(result).toContain("friend-1/cli/session")
  })

  it("treats idle inner processing as idle instead of forcing a running lane", async () => {
    const thoughts = await import("../../heart/daemon/thoughts")
    vi.mocked(thoughts.derivePrivateRuntimeStatus).mockImplementation(() => ({
      queue: "clear",
      wake: "clear",
      processing: "clear",
      surfaced: "nothing recent",
      origin: null,
      contentSnippet: null,
      obligationPending: false,
    }))
    vi.mocked(thoughts.deriveInnerJob).mockImplementation(() => ({
      status: "idle",
      content: null,
      origin: null,
      mode: "reflect",
      obligationStatus: null,
      surfacedResult: null,
      queuedAt: null,
      startedAt: null,
      surfacedAt: null,
    }))

    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!

    const result = await tool.handler({}, {
      signin: async () => undefined,
      currentSession: {
        friendId: "friend-1",
        channel: "cli",
        key: "session",
      },
    } as any)

    expect(result).toContain("this is my current top-level live world-state.")
    expect(result).not.toContain("thinking through something privately")
  })

  it("falls back cleanly when obligations, coding, or task state cannot be read", async () => {
    listSessionActivityMock.mockImplementation(() => {
      throw new Error("activity unavailable")
    })
    readPendingObligationsMock.mockImplementation(() => {
      throw new Error("obligations unavailable")
    })
    listCodingSessionsMock.mockImplementation(() => {
      throw new Error("coding unavailable")
    })
    getBoardMock.mockImplementation(() => {
      throw new Error("board unavailable")
    })

    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!

    const result = await tool.handler({}, {
      signin: async () => undefined,
      currentSession: {
        friendId: "friend-1",
        channel: "cli",
        key: "session",
      },
    } as any)

    expect(result).toContain("this is my current top-level live world-state.")
    expect(result).toContain("## what i'm holding")
    expect(result).not.toContain("## live coding work")
    expect(result).not.toContain("## return obligations")
  })

  it("filters out stale obligation surfaces that are no longer backed by live work", async () => {
    readPendingObligationsMock.mockImplementation(() => [
      {
        id: "ob-stale-coding",
        origin: { friendId: "friend-1", channel: "cli", key: "session" },
        content: "finish harness-maintenance-live-status-loop and bring the result back",
        status: "investigating",
        currentSurface: { kind: "coding", label: "codex coding-083" },
        latestNote: "coding session completed; merge/update still pending",
        createdAt: "2020-03-21T20:00:00.000Z",
        updatedAt: "2020-03-21T20:27:30.594Z",
      },
      {
        id: "ob-stale-pending",
        origin: { friendId: "friend-1", channel: "cli", key: "session" },
        content: "status-block injection is still active",
        status: "pending",
        createdAt: "2020-03-21T20:00:00.000Z",
        updatedAt: "2020-03-21T20:28:30.594Z",
      },
    ])
    listCodingSessionsMock.mockImplementation(() => [])

    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!

    const result = await tool.handler({}, {
      signin: async () => undefined,
      currentSession: {
        friendId: "friend-1",
        channel: "cli",
        key: "session",
      },
    } as any)

    expect(result).toContain("i'm in a conversation on cli/session.")
    expect(result).not.toContain("coding-083")
    expect(result).not.toContain("status-block injection is still active")
    expect(result).not.toContain("## return obligations")
  })

  it("keeps a recent coding obligation visible even before a merge artifact exists", async () => {
    const recentIso = new Date().toISOString()
    readPendingObligationsMock.mockImplementation(() => [
      {
        id: "ob-recent-coding",
        origin: { friendId: "friend-1", channel: "cli", key: "session" },
        content: "inspect the current family-status issue",
        status: "investigating",
        currentSurface: { kind: "coding", label: "codex coding-083" },
        latestNote: "coding session completed; merge/update still pending",
        createdAt: recentIso,
        updatedAt: recentIso,
      },
    ])
    listCodingSessionsMock.mockImplementation(() => [])

    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!

    const result = await tool.handler({}, {
      signin: async () => undefined,
      currentSession: {
        friendId: "friend-1",
        channel: "cli",
        key: "session",
      },
    } as any)

    expect(result).toContain("codex coding-083")
    expect(result).toContain("## return obligations")
  })

  it("reports whole-self status including active background operations", async () => {
    listBackgroundOperationsMock.mockReturnValue([
      {
        schemaVersion: 1,
        id: "op_mail_backfill_1",
        kind: "mail.backfill-indexes",
        title: "mail index repair",
        status: "running",
        agentName: "slugger",
        summary: "backfilling hosted message indexes",
        detail: "indexed 500 of 16616",
        progress: {
          current: 500,
          total: 16616,
          unit: "blobs",
        },
        failure: {
          class: "transient-storage-read",
          retryDisposition: "retry-safe",
          hint: "likely transient hosted read failure",
        },
        createdAt: "2026-04-23T22:40:00.000Z",
        startedAt: "2026-04-23T22:40:05.000Z",
        updatedAt: "2026-04-23T22:40:30.000Z",
        remediation: [
          "rerun the hosted index repair to retry remaining blobs",
        ],
      },
      {
        schemaVersion: 1,
        id: "op_mail_backfill_done",
        kind: "mail.backfill-indexes",
        title: "mail index repair",
        status: "succeeded",
        agentName: "slugger",
        summary: "hosted mail index repair finished",
        createdAt: "2026-04-23T22:00:00.000Z",
        finishedAt: "2026-04-23T22:10:00.000Z",
        updatedAt: "2026-04-23T22:10:00.000Z",
      },
    ])

    const { baseToolDefinitions } = await import("../../repertoire/tools-base")
    const tool = baseToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")!

    const result = await tool.handler({}, {
      signin: async () => undefined,
      currentSession: {
        friendId: "friend-1",
        channel: "cli",
        key: "session",
      },
    } as any)

    expect(result).toContain("## background operations")
    expect(result).toContain("[running] mail index repair")
    expect(result).toContain("operation: op_mail_backfill_1")
    expect(result).toContain("backfilling hosted message indexes")
    expect(result).toContain("indexed 500 of 16616")
    expect(result).toContain("started: 2026-04-23T22:40:05.000Z")
    expect(result).toContain("updated: 2026-04-23T22:40:30.000Z")
    expect(result).toContain("failure class: transient-storage-read")
    expect(result).toContain("retry: retry-safe")
    expect(result).toContain("recovery: likely transient hosted read failure")
    expect(result).toContain("rerun the hosted index repair to retry remaining blobs")
    expect(result).toContain("[succeeded] mail index repair")
    expect(result).toContain("hosted mail index repair finished")
    expect(result).toContain("next: monitor the mail index repair operation and react when it changes")
    expect(result).toContain("next: review the completed mail index repair operation and continue")
  })
})
