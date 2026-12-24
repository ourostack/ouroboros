import { describe, it, expect, vi, beforeEach, onTestFinished } from "vitest"
import { loadSampleProductNow, tokenlessTelegram } from "../test-helpers/sample-product"
import { emitNervesEvent } from "../../nerves/runtime"

// ── Mocks ────────────────────────────────────────────────────────

vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: vi.fn(),
}))

const mockGetAgentRoot = vi.fn().mockReturnValue("/mock/agent-root")
const mockGetAgentName = vi.fn().mockReturnValue("test-agent")
const mockLoadAgentConfig = vi.fn().mockReturnValue({
  senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: false }, voice: { enabled: false }, a2a: { enabled: false }, workbench: { enabled: false } },
})

vi.mock("../../heart/identity", () => ({
  getAgentRoot: () => mockGetAgentRoot(),
  getAgentName: () => mockGetAgentName(),
  loadAgentConfig: () => mockLoadAgentConfig(),
}))

const mockFindBridgesForSession = vi.fn().mockReturnValue([])
vi.mock("../../heart/bridges/manager", () => ({
  createBridgeManager: () => ({ findBridgesForSession: mockFindBridgesForSession }),
}))

const mockListSessionActivity = vi.fn().mockReturnValue([])
vi.mock("../../heart/session-activity", () => ({
  listSessionActivity: (...args: any[]) => mockListSessionActivity(...args),
}))

const mockListTargetSessionCandidates = vi.fn().mockResolvedValue([])
vi.mock("../../heart/target-resolution", () => ({
  listTargetSessionCandidates: (...args: any[]) => mockListTargetSessionCandidates(...args),
}))

const mockReadPendingObligations = vi.fn().mockReturnValue([])
const mockListActiveReturnObligations = vi.fn().mockReturnValue([])
vi.mock("../../arc/obligations", () => ({
  readPendingObligations: (...args: any[]) => mockReadPendingObligations(...args),
  listActiveReturnObligations: (...args: any[]) => mockListActiveReturnObligations(...args),
}))

const mockListSessions = vi.fn().mockReturnValue([])
vi.mock("../../repertoire/coding", () => ({
  getCodingSessionManager: () => ({ listSessions: mockListSessions }),
}))

const mockReadPrivateRuntimeRawData = vi.fn().mockReturnValue({
  pendingMessages: [],
  turns: [],
  runtimeState: null,
})
const mockDerivePrivateRuntimeStatus = vi.fn().mockReturnValue({
  processing: "idle",
  queue: "clear",
})
const mockDeriveInnerJob = vi.fn().mockReturnValue({
  status: "idle",
  content: null,
  origin: null,
  mode: "reflect",
  obligationStatus: null,
  surfacedResult: null,
  queuedAt: null,
  startedAt: null,
  surfacedAt: null,
})
const mockGetPrivateRuntimeSessionPath = vi.fn().mockReturnValue("/mock/private-runtime-session")
vi.mock("../../heart/daemon/thoughts", () => ({
  readPrivateRuntimeRawData: (...args: any[]) => mockReadPrivateRuntimeRawData(...args),
  derivePrivateRuntimeStatus: (...args: any[]) => mockDerivePrivateRuntimeStatus(...args),
  deriveInnerJob: (...args: any[]) => mockDeriveInnerJob(...args),
  getPrivateRuntimeSessionPath: (...args: any[]) => mockGetPrivateRuntimeSessionPath(...args),
}))

vi.mock("../../mind/pending", () => ({
  getPrivateRuntimePendingDir: () => "/mock/pending",
}))

const mockReadRecentEpisodes = vi.fn().mockReturnValue([])
vi.mock("../../arc/episodes", () => ({
  readRecentEpisodes: (...args: any[]) => mockReadRecentEpisodes(...args),
}))

const mockReadActiveCares = vi.fn().mockReturnValue([])
vi.mock("../../arc/cares", () => ({
  readActiveCares: (...args: any[]) => mockReadActiveCares(...args),
}))

const mockGetSyncConfig = vi.fn().mockReturnValue({ enabled: false, remote: "origin" })
const mockLoadConfig = vi.fn().mockReturnValue({
  teams: {},
  bluebubbles: {},
})
vi.mock("../../heart/config", () => ({
  getSyncConfig: () => mockGetSyncConfig(),
  loadConfig: () => mockLoadConfig(),
}))

const mockReadRuntimeCredentialConfig = vi.fn().mockReturnValue({
  ok: false,
  reason: "missing",
  itemPath: "vault:test-agent:runtime/config",
  error: "missing runtime config",
})
const mockReadMachineRuntimeCredentialConfig = vi.fn().mockReturnValue({
  ok: false,
  reason: "missing",
  itemPath: "vault:test-agent:runtime/machines/<this-machine>/config",
  error: "missing machine runtime config",
})
vi.mock("../../heart/runtime-credentials", () => ({
  readRuntimeCredentialConfig: (...args: any[]) => mockReadRuntimeCredentialConfig(...args),
  readMachineRuntimeCredentialConfig: (...args: any[]) => mockReadMachineRuntimeCredentialConfig(...args),
}))

const mockReadHealth = vi.fn().mockReturnValue(null)
const mockGetDefaultHealthPath = vi.fn().mockReturnValue("/mock/health.json")
vi.mock("../../heart/daemon/daemon-health", () => ({
  readHealth: (...args: any[]) => mockReadHealth(...args),
  getDefaultHealthPath: () => mockGetDefaultHealthPath(),
}))

const baseFlightRecorderResume = {
  schemaVersion: 1,
  hasCompleteState: false,
  canContinue: false,
  missing: ["currentAsk", "nextSafeAction"],
  gaps: [],
  currentAsk: { value: null, confidence: "unknown", sourceEventIds: [] },
  nextSafeAction: { value: null, stopBefore: [], sourceEventIds: [] },
  blockedBecause: [],
  activeObligationIds: [],
  activeReturnObligationIds: [],
  activePacketIds: [],
  openEvolutionCaseIds: [],
  recentClaimIds: [],
  unverifiedClaimIds: [],
  lastSafeCheckpoint: { turnId: null, sessionRef: null, recordedAt: null, sourceEventIds: [] },
  recorderHealth: { status: "degraded", issues: ["latest.json missing"] },
} as const
const mockReadFlightRecorderResume = vi.fn().mockReturnValue(baseFlightRecorderResume)
vi.mock("../../arc/flight-recorder", () => ({
  readFlightRecorderResume: (...args: any[]) => mockReadFlightRecorderResume(...args),
}))

const sentinelReceipt = {
  schemaVersion: 1,
  id: "sentinel-blocked",
  agent: "test-agent",
  trigger: "daemon_health",
  generatedAt: "2026-06-09T17:00:00.000Z",
  verdict: "blocked",
  summary: "blocked: provider:outward live check failed",
  receiptLocator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-blocked.json",
  latestReadyLocator: "arc/flight-recorder/context-loss-sentinel/latest-ready.json",
  recoveryAnchor: {
    kind: "latest-ready",
    currentAsk: "continue Arc Sentinel implementation",
    nextSafeAction: "resume from latest-ready and rerun checks",
    flightRecorderLatestLocator: "arc/flight-recorder/latest.json",
  },
  gauntlet: {
    verdict: "blocked",
    scorePercentage: 70,
    failedChecks: ["provider:outward"],
    warnedChecks: [],
    sourceLocator: "arc/flight-recorder/latest.json",
  },
  signals: [],
  sourceLocators: [
    "arc/flight-recorder/context-loss-sentinel/latest.json",
    "arc/flight-recorder/context-loss-sentinel/latest-ready.json",
  ],
  resumeSnapshot: baseFlightRecorderResume,
} as const
const sentinelView = {
  schemaVersion: 1,
  latest: sentinelReceipt,
  latestReady: {
    ...sentinelReceipt,
    id: "sentinel-ready",
    verdict: "ready",
    summary: "ready: deterministic recovery state is current",
    receiptLocator: "arc/flight-recorder/context-loss-sentinel/receipts/sentinel-ready.json",
    recoveryAnchor: { ...sentinelReceipt.recoveryAnchor, kind: "latest-ready" },
  },
  history: [sentinelReceipt],
  degraded: { issues: [] },
} as const
const mockReadContextLossSentinelView = vi.fn().mockReturnValue(sentinelView)
vi.mock("../../heart/context-loss-sentinel", () => ({
  readContextLossSentinelView: (...args: any[]) => mockReadContextLossSentinelView(...args),
}))

const mockListBackgroundOperations = vi.fn().mockReturnValue([])
vi.mock("../../heart/background-operations", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../heart/background-operations")>()),
  listBackgroundOperations: (...args: any[]) => mockListBackgroundOperations(...args),
}))

const mockExistsSync = vi.fn().mockReturnValue(false)
const defaultReadFileSync = (filePath: string) => {
  // Bundle-meta.json should not exist by default — throw to simulate missing file
  throw new Error("ENOENT: no such file or directory")
}
const mockReadFileSync = vi.fn().mockImplementation(defaultReadFileSync)
vi.mock("fs", () => ({
  existsSync: (...args: any[]) => mockExistsSync(...args),
  readFileSync: (...args: any[]) => mockReadFileSync(...args),
}))

// ── Import under test ────────────────────────────────────────────

const { buildTurnContext } = await import("../../heart/turn-context")

// ── Helpers ──────────────────────────────────────────────────────

function makeInput() {
  return {
    currentSession: {
      friendId: "friend-1",
      channel: "cli" as const,
      key: "session-key-1",
      sessionPath: "/mock/session.json",
    },
    channel: "cli" as const,
    friendStore: {
      get: vi.fn().mockResolvedValue(null),
      put: vi.fn().mockResolvedValue(undefined),
      delete: vi.fn().mockResolvedValue(undefined),
      findByExternalId: vi.fn().mockResolvedValue(null),
      hasAnyFriends: vi.fn().mockResolvedValue(false),
      listAll: vi.fn().mockResolvedValue([]),
    },
  }
}

// ── Tests ────────────────────────────────────────────────────────

describe("buildTurnContext", () => {
  beforeEach(() => {
    vi.clearAllMocks()
    mockGetAgentRoot.mockReturnValue("/mock/agent-root")
    mockGetAgentName.mockReturnValue("test-agent")
    mockReadFileSync.mockImplementation(defaultReadFileSync)
    mockFindBridgesForSession.mockReturnValue([])
    mockListSessionActivity.mockReturnValue([])
    mockListTargetSessionCandidates.mockResolvedValue([])
    mockReadPendingObligations.mockReturnValue([])
    mockListActiveReturnObligations.mockReturnValue([])
    mockListSessions.mockReturnValue([])
    mockReadRecentEpisodes.mockReturnValue([])
    mockReadActiveCares.mockReturnValue([])
    mockGetSyncConfig.mockReturnValue({ enabled: false, remote: "origin" })
    mockLoadConfig.mockReturnValue({ teams: {}, bluebubbles: {} })
    mockReadRuntimeCredentialConfig.mockReturnValue({
      ok: false,
      reason: "missing",
      itemPath: "vault:test-agent:runtime/config",
      error: "missing runtime config",
    })
    mockReadMachineRuntimeCredentialConfig.mockReturnValue({
      ok: false,
      reason: "missing",
      itemPath: "vault:test-agent:runtime/machines/<this-machine>/config",
      error: "missing machine runtime config",
    })
    mockReadHealth.mockReturnValue(null)
    mockReadFlightRecorderResume.mockReturnValue(baseFlightRecorderResume)
    mockReadContextLossSentinelView.mockReturnValue(sentinelView)
    mockListBackgroundOperations.mockReturnValue([])
    mockReadPrivateRuntimeRawData.mockReturnValue({
      pendingMessages: [],
      turns: [],
      runtimeState: null,
    })
    mockDerivePrivateRuntimeStatus.mockReturnValue({
      processing: "idle",
      queue: "clear",
    })
    mockDeriveInnerJob.mockReturnValue({
      status: "idle",
      content: null,
      origin: null,
      mode: "reflect",
      obligationStatus: null,
      surfacedResult: null,
      queuedAt: null,
      startedAt: null,
      surfacedAt: null,
    })
  })

  it("returns a complete TurnContext with all default fields", async () => {
    const ctx = await buildTurnContext(makeInput())

    expect(ctx.activeBridges).toEqual([])
    expect(ctx.sessionActivity).toEqual([])
    expect(ctx.targetCandidates).toEqual([])
    expect(ctx.pendingObligations).toEqual([])
    expect(ctx.codingSessions).toEqual([])
    expect(ctx.otherCodingSessions).toEqual([])
    expect(ctx.backgroundOperations).toEqual([])
    expect(ctx.innerWorkState.status).toBe("idle")
    expect(ctx.innerWorkState.hasPending).toBe(false)
    expect(ctx.returnObligations).toEqual([])
    expect(ctx.recentEpisodes).toEqual([])
    expect(ctx.activeCares).toEqual([])
    expect(ctx.syncConfig).toEqual({ enabled: false, remote: "origin" })
    expect(ctx.syncFailure).toBeUndefined()
    expect(ctx.daemonRunning).toBe(false)
    expect(ctx.senseStatusLines).toEqual(expect.arrayContaining([expect.stringContaining("CLI")]))
    expect(ctx.bundleMeta).toBeNull()
    expect(ctx.daemonHealth).toBeNull()
    expect(ctx.flightRecorderResume).toEqual(baseFlightRecorderResume)
  })

  it("emits a nerves event with context metadata", async () => {
    await buildTurnContext(makeInput())

    expect(emitNervesEvent).toHaveBeenCalledWith(
      expect.objectContaining({
        component: "senses",
        event: "senses.turn_context_built",
        meta: expect.objectContaining({
          channel: "cli",
          obligationCount: 0,
          bridgeCount: 0,
          codingSessionCount: 0,
          episodeCount: 0,
        }),
      }),
    )
  })

  it("includes recorded background operations in the returned context", async () => {
    mockListBackgroundOperations.mockReturnValue([
      {
        schemaVersion: 1,
        id: "ambient_mail_import_ready",
        agentName: "test-agent",
        kind: "mail.import-discovered",
        title: "mail import ready",
        status: "queued",
        summary: "recent MBOX archive ready for import",
        createdAt: "2026-04-23T20:08:17.000Z",
        updatedAt: "2026-04-23T20:08:17.000Z",
      },
    ])

    const ctx = await buildTurnContext(makeInput())

    expect(ctx.backgroundOperations).toEqual([
      expect.objectContaining({
        id: "ambient_mail_import_ready",
        kind: "mail.import-discovered",
      }),
    ])
  })

  it("reads only recorded background operations and never scans the home folder", async () => {
    await buildTurnContext(makeInput())

    expect(mockListBackgroundOperations).toHaveBeenCalledTimes(1)
    const [args] = mockListBackgroundOperations.mock.calls[0]!
    expect(Object.keys(args).sort()).toEqual(["agentName", "agentRoot", "limit"])
    expect(args.limit).toBe(5)
  })

  it("populates bridges from bridge manager", async () => {
    const bridge = { id: "b1", state: "active", targetSession: {} }
    mockFindBridgesForSession.mockReturnValue([bridge])

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.activeBridges).toEqual([bridge])
  })

  it("populates pending obligations", async () => {
    const obligation = { id: "ob1", status: "pending", description: "test" }
    mockReadPendingObligations.mockReturnValue([obligation])

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.pendingObligations).toEqual([obligation])
  })

  it("populates return obligations", async () => {
    const retOb = { id: "ro1", origin: "somewhere" }
    mockListActiveReturnObligations.mockReturnValue([retOb])

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.returnObligations).toEqual([retOb])
  })

  it("populates recent episodes and active cares", async () => {
    const episode = { id: "ep1", salience: "normal" }
    const care = { id: "c1", currentRisk: null }
    mockReadRecentEpisodes.mockReturnValue([episode])
    mockReadActiveCares.mockReturnValue([care])

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.recentEpisodes).toEqual([episode])
    expect(ctx.activeCares).toEqual([care])
  })

  it("filters coding sessions by origin session ownership", async () => {
    const input = makeInput()
    const ownSession = {
      id: "cs1",
      status: "running",
      originSession: {
        friendId: input.currentSession.friendId,
        channel: input.currentSession.channel,
        key: input.currentSession.key,
      },
    }
    const otherSession = {
      id: "cs2",
      status: "running",
      originSession: {
        friendId: "other-friend",
        channel: "teams",
        key: "other-key",
      },
    }
    mockListSessions.mockReturnValue([ownSession, otherSession])

    const ctx = await buildTurnContext(input)
    expect(ctx.codingSessions).toEqual([ownSession])
    expect(ctx.otherCodingSessions).toEqual([otherSession])
  })

  it("excludes non-live coding session statuses", async () => {
    mockListSessions.mockReturnValue([
      { id: "cs1", status: "completed", originSession: { friendId: "f", channel: "cli", key: "k" } },
      { id: "cs2", status: "failed", originSession: { friendId: "f", channel: "cli", key: "k" } },
    ])

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.codingSessions).toEqual([])
    expect(ctx.otherCodingSessions).toEqual([])
  })

  it("skips target candidates for inner channel", async () => {
    const input = makeInput()
    input.channel = "inner" as any

    await buildTurnContext(input)
    expect(mockListTargetSessionCandidates).not.toHaveBeenCalled()
  })

  it("handles private-runtime work state with running dialog", async () => {
    mockDerivePrivateRuntimeStatus.mockReturnValue({
      processing: "started",
      queue: "pending",
      origin: { friendId: "f1", channel: "cli", key: "k1" },
      contentSnippet: "thinking about...",
      obligationPending: true,
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.innerWorkState.status).toBe("running")
    expect(ctx.innerWorkState.hasPending).toBe(true)
    expect(ctx.innerWorkState.origin).toEqual({ friendId: "f1", channel: "cli", key: "k1" })
  })

  it("handles errors in individual state reads gracefully", async () => {
    mockListSessionActivity.mockImplementation(() => { throw new Error("session read fail") })
    mockListTargetSessionCandidates.mockRejectedValue(new Error("target fail"))
    mockReadPendingObligations.mockImplementation(() => { throw new Error("obligation fail") })
    mockListSessions.mockImplementation(() => { throw new Error("coding fail") })
    mockListActiveReturnObligations.mockImplementation(() => { throw new Error("return fail") })

    // Should not throw — graceful degradation
    const ctx = await buildTurnContext(makeInput())
    expect(ctx.sessionActivity).toEqual([])
    expect(ctx.targetCandidates).toEqual([])
    expect(ctx.pendingObligations).toEqual([])
    expect(ctx.codingSessions).toEqual([])
    expect(ctx.otherCodingSessions).toEqual([])
    expect(ctx.returnObligations).toEqual([])
  })

  it("handles sync config read failure gracefully", async () => {
    mockGetSyncConfig.mockImplementation(() => { throw new Error("config fail") })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.syncConfig).toEqual({ enabled: false, remote: "origin" })
  })

  it("reads daemon health and Arc resume for prompt pre-reads", async () => {
    const healthState = { habits: {}, degraded: [] }
    const resume = {
      ...baseFlightRecorderResume,
      hasCompleteState: true,
      canContinue: true,
      currentAsk: { value: "finish the migration", confidence: "current", sourceEventIds: ["fr-1"] },
      nextSafeAction: { value: "run the tests", stopBefore: ["merge"], sourceEventIds: ["fr-1"] },
      missing: [],
      recorderHealth: { status: "ok", issues: [] },
    }
    mockReadHealth.mockReturnValue(healthState)
    mockReadFlightRecorderResume.mockReturnValue(resume)

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.daemonHealth).toEqual(healthState)
    expect(ctx.flightRecorderResume).toEqual(resume)
  })

  it("reads Recovery Sentinel latest and latest-ready for prompt pre-reads", async () => {
    const ctx = await buildTurnContext(makeInput())

    expect(mockReadContextLossSentinelView).toHaveBeenCalledWith("/mock/agent-root", { limit: 5 })
    expect((ctx as any).recoverySentinel).toEqual(sentinelView)
  })

  it("handles daemon health read failure gracefully", async () => {
    mockReadHealth.mockImplementation(() => { throw new Error("health fail") })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.daemonHealth).toBeNull()
  })

  it("handles Arc resume read failure gracefully", async () => {
    mockReadFlightRecorderResume.mockImplementation(() => { throw new Error("flight recorder fail") })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.flightRecorderResume.recorderHealth.status).toBe("degraded")
    expect(ctx.flightRecorderResume.recorderHealth.issues[0]).toContain("flight recorder fail")
  })

  it("handles Recovery Sentinel read failure gracefully", async () => {
    mockReadContextLossSentinelView.mockImplementation(() => { throw new Error("sentinel fail") })

    const ctx = await buildTurnContext(makeInput())
    expect((ctx as any).recoverySentinel.latest).toBeNull()
    expect((ctx as any).recoverySentinel.latestReady).toBeNull()
    expect((ctx as any).recoverySentinel.degraded.issues[0]).toContain("sentinel fail")
  })

  it("handles private-runtime work state read failure gracefully", async () => {
    mockReadPrivateRuntimeRawData.mockImplementation(() => { throw new Error("private runtime fail") })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.innerWorkState.status).toBe("idle")
    expect(ctx.innerWorkState.hasPending).toBe(false)
  })

  it("handles daemon socket check failure gracefully", async () => {
    mockExistsSync.mockImplementation(() => { throw new Error("fs fail") })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.daemonRunning).toBe(false)
  })

  it("handles runtime config read failure in sense status lines gracefully", async () => {
    mockLoadConfig.mockImplementation(() => { throw new Error("runtime config fail") })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([])
  })

  it("detects configured senses from runtime config and enabled config", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: true }, bluebubbles: { enabled: true, hostUsername: "clawdbot" }, mail: { enabled: true }, voice: { enabled: true }, a2a: { enabled: true }, workbench: { enabled: true } },
      mcpServers: { ouro_workbench: { command: "/Applications/Ouro Workbench.app/Contents/MacOS/OuroWorkbenchMCP" } },
    })
    mockLoadConfig.mockReturnValue({
      teams: { clientId: "cid", clientSecret: "csecret", tenantId: "tid" },
      bluebubbles: { serverUrl: "http://bb", password: "pass" },
      mailroom: { mailboxAddress: "slugger@ouro.bot", privateKeys: { mail_slugger_primary: "secret" } },
      integrations: { elevenLabsApiKey: "eleven-key", elevenLabsVoiceId: "voice_123" },
      voice: { whisperCliPath: "/opt/whisper", whisperModelPath: "/models/ggml-base.bin" },
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([
      "- CLI: interactive",
      "- Teams: ready",
      "- BlueBubbles: ready",
      "- Mail: ready",
      "- Voice: ready",
      "- A2A: ready",
      "- Telegram: disabled",
      "- shepherd: disabled",
      "- app-sessions: disabled",
      "- Workbench: stale_bundle_entry (runtime-injected when launched by Workbench app; run ouro connect workbench to clean agent.json)",
    ])
  })

  it("shows the app-sessions sense with its last snapshot when it is on", async () => {
    mockLoadAgentConfig.mockReturnValue({ senses: { cli: { enabled: true }, "app-sessions": { enabled: true } } })
    mockLoadConfig.mockReturnValue({})

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toContain("- app-sessions: ready (no snapshot yet; app_sessions_* tools read and write them)")
  })

  it("marks enabled Workbench bundle config as stale state", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: false }, voice: { enabled: false }, a2a: { enabled: false }, workbench: { enabled: true } },
    })
    mockLoadConfig.mockReturnValue({})

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toContain("- Workbench: stale_bundle_entry (runtime-injected when launched by Workbench app; run ouro connect workbench to clean agent.json)")
  })

  it("marks disabled-only raw Workbench bundle placeholders as stale state", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: false }, voice: { enabled: false }, a2a: { enabled: false }, workbench: { enabled: false } },
    })
    mockReadFileSync.mockImplementation((filePath: string) => {
      if (filePath === "/mock/agent-root/agent.json") {
        return JSON.stringify({ senses: { workbench: { enabled: false } } })
      }
      return defaultReadFileSync(filePath)
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toContain("- Workbench: stale_bundle_entry (runtime-injected when launched by Workbench app; run ouro connect workbench to clean agent.json)")
  })

  it("marks raw Workbench MCP-only bundle placeholders as stale state", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: false }, voice: { enabled: false }, a2a: { enabled: false }, workbench: { enabled: false } },
    })
    mockReadFileSync.mockImplementation((filePath: string) => {
      if (filePath === "/mock/agent-root/agent.json") {
        return JSON.stringify({ mcpServers: { ouro_workbench: { command: 42 } } })
      }
      return defaultReadFileSync(filePath)
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toContain("- Workbench: stale_bundle_entry (runtime-injected when launched by Workbench app; run ouro connect workbench to clean agent.json)")
  })

  it("does not mark raw Workbench-free bundle config as stale state", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: false }, voice: { enabled: false }, a2a: { enabled: false }, workbench: { enabled: false } },
    })
    mockReadFileSync.mockImplementation((filePath: string) => {
      if (filePath === "/mock/agent-root/agent.json") {
        return JSON.stringify({ senses: {}, mcpServers: {} })
      }
      return defaultReadFileSync(filePath)
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toContain("- Workbench: disabled (runtime-injected when launched by Workbench app)")
  })

  it("detects Voice as ready when the ElevenLabs voice id is stored in voice config", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: false }, voice: { enabled: true } },
    })
    mockLoadConfig.mockReturnValue({
      integrations: { elevenLabsApiKey: "eleven-key" },
      voice: {
        elevenLabsVoiceId: "voice_123",
        whisperCliPath: "/opt/whisper",
        whisperModelPath: "/models/ggml-base.bin",
      },
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([
      "- CLI: interactive",
      "- Teams: disabled",
      "- BlueBubbles: disabled",
      "- Mail: disabled",
      "- Voice: ready",
      "- A2A: disabled",
      "- Telegram: disabled",
      "- shepherd: disabled",
      "- app-sessions: disabled",
      "- Workbench: disabled (runtime-injected when launched by Workbench app)",
    ])
  })

  it("detects Voice as ready when SIP-native phone voice is configured", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: false }, voice: { enabled: true } },
    })
    mockLoadConfig.mockReturnValue({})
    mockReadRuntimeCredentialConfig.mockReturnValue({
      ok: true,
      config: {
        integrations: { openaiApiKey: "openai-key" },
        voice: {
          openaiSipProjectId: "proj_test",
          openaiSipWebhookSecret: "whsec_test",
        },
      },
      itemPath: "vault:test-agent:runtime/config",
      updatedAt: new Date(0),
    })
    mockReadMachineRuntimeCredentialConfig.mockReturnValue({
      ok: true,
      config: {
        voice: {
          twilioConversationEngine: "openai-sip",
          twilioPublicUrl: "https://voice.example.test",
        },
      },
      itemPath: "vault:test-agent:runtime/machines/machine_test/config",
      updatedAt: new Date(0),
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([
      "- CLI: interactive",
      "- Teams: disabled",
      "- BlueBubbles: disabled",
      "- Mail: disabled",
      "- Voice: ready",
      "- A2A: disabled",
      "- Telegram: disabled",
      "- shepherd: disabled",
      "- app-sessions: disabled",
      "- Workbench: disabled (runtime-injected when launched by Workbench app)",
    ])
  })

  it("detects mail from cached vault runtime credentials when local config is stale", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: false }, mail: { enabled: true } },
    })
    mockLoadConfig.mockReturnValue({})
    mockReadRuntimeCredentialConfig.mockReturnValue({
      ok: true,
      itemPath: "vault:test-agent:runtime/config",
      revision: "runtime_mail",
      updatedAt: "2026-04-28T00:00:00.000Z",
      config: {
        mailroom: {
          mailboxAddress: "slugger@ouro.bot",
          privateKeys: { mail_slugger_primary: "secret" },
        },
      },
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([
      "- CLI: interactive",
      "- Teams: disabled",
      "- BlueBubbles: disabled",
      "- Mail: ready",
      "- Voice: disabled",
      "- A2A: disabled",
      "- Telegram: disabled",
      "- shepherd: disabled",
      "- app-sessions: disabled",
      "- Workbench: disabled (runtime-injected when launched by Workbench app)",
    ])
  })

  it("detects BlueBubbles from cached machine runtime credentials when local config is stale", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: false }, bluebubbles: { enabled: true, hostUsername: "clawdbot" }, mail: { enabled: false } },
    })
    mockLoadConfig.mockReturnValue({})
    mockReadMachineRuntimeCredentialConfig.mockReturnValue({
      ok: true,
      itemPath: "vault:test-agent:runtime/machines/test-machine/config",
      revision: "runtime_bluebubbles",
      updatedAt: "2026-04-28T00:00:00.000Z",
      config: {
        bluebubbles: {
          serverUrl: "http://127.0.0.1:18789",
          password: "secret",
        },
      },
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([
      "- CLI: interactive",
      "- Teams: disabled",
      "- BlueBubbles: ready",
      "- Mail: disabled",
      "- Voice: disabled",
      "- A2A: disabled",
      "- Telegram: disabled",
      "- shepherd: disabled",
      "- app-sessions: disabled",
      "- Workbench: disabled (runtime-injected when launched by Workbench app)",
    ])
  })

  it("does not report BlueBubbles ready when no host account is declared, because every send would be refused", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, bluebubbles: { enabled: true } },
    })
    mockLoadConfig.mockReturnValue({})
    mockReadMachineRuntimeCredentialConfig.mockReturnValue({
      ok: true,
      itemPath: "vault:test-agent:runtime/machines/test-machine/config",
      revision: "runtime_bluebubbles",
      updatedAt: "2026-04-28T00:00:00.000Z",
      config: { bluebubbles: { serverUrl: "http://127.0.0.1:18789", password: "secret" } },
    })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).not.toContain("- BlueBubbles: ready")
  })

  it("reports Shepherd ready only when this machine holds a terminal host connection", async () => {
    mockLoadAgentConfig.mockReturnValue({ senses: { cli: { enabled: true }, shepherd: { enabled: true } } })
    mockLoadConfig.mockReturnValue({})
    mockReadMachineRuntimeCredentialConfig.mockReturnValue({
      ok: true,
      itemPath: "vault:test-agent:runtime/machines/test-machine/config",
      revision: "runtime_cmux",
      updatedAt: "2026-10-10T00:00:00.000Z",
      config: { cmux: { socketCapability: "v1.a.b" } },
    })
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- shepherd: ready")

    mockReadMachineRuntimeCredentialConfig.mockReturnValue({ ok: false, reason: "missing", itemPath: "x", error: "missing" })
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- shepherd: not_attached")

    mockReadMachineRuntimeCredentialConfig.mockReturnValue({ ok: true, itemPath: "x", revision: "r", updatedAt: "2026-10-10T00:00:00.000Z", config: { cmux: { socketPath: "/s.sock" } } })
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- shepherd: needs_config")
  })

  it("detects needs_config when senses enabled but runtime config is incomplete", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { cli: { enabled: true }, teams: { enabled: true }, bluebubbles: { enabled: true, hostUsername: "clawdbot" }, mail: { enabled: true }, voice: { enabled: true } },
    })
    mockLoadConfig.mockReturnValue({ teams: {}, bluebubbles: {} })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([
      "- CLI: interactive",
      "- Teams: needs_config",
      "- BlueBubbles: not_attached",
      "- Mail: needs_config",
      "- Voice: needs_config",
      "- A2A: disabled",
      "- Telegram: disabled",
      "- shepherd: disabled",
      "- app-sessions: disabled",
      "- Workbench: disabled (runtime-injected when launched by Workbench app)",
    ])
  })

  it("distinguishes complete and partially configured Telegram coordinates", async () => {
    mockLoadAgentConfig.mockReturnValue({
      senses: { telegram: { enabled: true } },
    })
    mockReadRuntimeCredentialConfig.mockReturnValue({
      ok: true,
      itemPath: "vault:test-agent:runtime/config",
      revision: "runtime_telegram",
      updatedAt: "2026-08-20T00:00:00.000Z",
      config: {
        telegramBotToken: "token",
        telegramAuthorizedUserId: "42",
        telegramAuthorizedChatId: "7",
      },
    })
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- Telegram: ready")

    mockReadRuntimeCredentialConfig.mockReturnValue({
      ok: true,
      itemPath: "vault:test-agent:runtime/config",
      revision: "runtime_telegram_partial",
      updatedAt: "2026-08-20T00:00:01.000Z",
      config: {
        telegramBotToken: "token",
        telegramAuthorizedUserId: "42",
      },
    })
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- Telegram: needs_config")
  })

  it("reports a product's gateway Telegram as its product judges it: ready without a token, needs_config with one (D-047)", async () => {
    const unload = await loadSampleProductNow(tokenlessTelegram)
    onTestFinished(unload)
    mockGetAgentName.mockReturnValue("caretaker")
    mockLoadAgentConfig.mockReturnValue({ senses: { telegram: { enabled: true } } })
    const runtime = (config: Record<string, unknown>, ok = true) => ok
      ? { ok: true, itemPath: "vault:caretaker:runtime/config", revision: "r", updatedAt: "2026-09-24T00:00:00.000Z", config }
      : { ok: false, reason: "unavailable", itemPath: "vault:caretaker:runtime/config", error: "locked" }
    mockReadRuntimeCredentialConfig.mockReturnValue(runtime({ telegramAuthorizedUserId: "42", telegramAuthorizedChatId: "42" }))
    mockReadMachineRuntimeCredentialConfig.mockReturnValue(runtime({}))
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- Telegram: ready")
    mockReadRuntimeCredentialConfig.mockReturnValue(runtime({ telegramBotToken: "123:leaked", telegramAuthorizedUserId: "42", telegramAuthorizedChatId: "42" }))
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- Telegram: needs_config")
    mockReadRuntimeCredentialConfig.mockReturnValue(runtime({}))
    mockReadMachineRuntimeCredentialConfig.mockReturnValue(runtime({ telegramBotToken: "123:leaked" }))
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- Telegram: needs_config")
    mockReadMachineRuntimeCredentialConfig.mockReturnValue(runtime({}, false))
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- Telegram: needs_config")
    mockReadMachineRuntimeCredentialConfig.mockReturnValue(runtime({}))
    mockReadRuntimeCredentialConfig.mockReturnValue(runtime({}, false))
    expect((await buildTurnContext(makeInput())).senseStatusLines).toContain("- Telegram: needs_config")
    mockGetAgentName.mockReturnValue("test-agent")
  })

  it("uses fallback senses config when config.senses is undefined", async () => {
    mockLoadAgentConfig.mockReturnValue({})

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([
      "- CLI: interactive",
      "- Teams: disabled",
      "- BlueBubbles: disabled",
      "- Mail: disabled",
      "- Voice: disabled",
      "- A2A: disabled",
      "- Telegram: disabled",
      "- shepherd: disabled",
      "- app-sessions: disabled",
      "- Workbench: disabled (runtime-injected when launched by Workbench app)",
    ])
  })

  it("handles malformed runtime config gracefully", async () => {
    mockLoadConfig.mockReturnValue([])

    const ctx = await buildTurnContext(makeInput())
    // Should still produce lines — just with disabled/needs_config
    expect(ctx.senseStatusLines).toEqual(expect.arrayContaining([expect.stringContaining("CLI")]))
  })

  it("handles sense status lines read failure gracefully", async () => {
    mockLoadAgentConfig.mockImplementation(() => { throw new Error("config fail") })

    const ctx = await buildTurnContext(makeInput())
    expect(ctx.senseStatusLines).toEqual([])
  })

  it("includes live coding session statuses: spawning, running, waiting_input, stalled", async () => {
    const sessions = [
      { id: "1", status: "spawning", originSession: { friendId: "f", channel: "cli", key: "k" } },
      { id: "2", status: "running", originSession: { friendId: "f", channel: "cli", key: "k" } },
      { id: "3", status: "waiting_input", originSession: { friendId: "f", channel: "cli", key: "k" } },
      { id: "4", status: "stalled", originSession: { friendId: "f", channel: "cli", key: "k" } },
    ]
    mockListSessions.mockReturnValue(sessions)

    const input = makeInput()
    input.currentSession.friendId = "f"
    input.currentSession.channel = "cli" as any
    input.currentSession.key = "k"

    const ctx = await buildTurnContext(input)
    expect(ctx.codingSessions).toHaveLength(4)
  })
})
