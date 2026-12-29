import { JobCrashedError } from "../../heart/turn-execution-lease"
import { afterEach, beforeEach, describe, expect, it, onTestFailed, onTestFinished, vi } from "vitest"
import type { ChatCompletionMessageParam } from "openai/resources/chat/completions"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { createRequire, syncBuiltinESMExports } from "node:module"
import type { ChannelCallbacks, RunAgentOptions, RunAgentOutcome } from "../../heart/core"
import type { FriendRecord, ResolvedContext, ChannelCapabilities, SenseType, Channel, FriendStore } from "@ouro.bot/friends"
import type { TrustGateInput, TrustGateResult } from "../../senses/trust-gate"
import type { UsageData } from "../../mind/context"
import type { PendingMessage } from "../../mind/pending"
import * as daemonThoughts from "../../heart/daemon/thoughts"
import * as daemonSocketClient from "../../heart/daemon/socket-client"
import * as identity from "../../heart/identity"
import * as pending from "../../mind/pending"
import * as startOfTurnPacketModule from "../../heart/start-of-turn-packet"
import * as tempoModule from "../../heart/tempo"
import * as temporalViewModule from "../../heart/temporal-view"
import * as presenceModule from "../../arc/presence"
import * as flightRecorderModule from "../../arc/flight-recorder"
import { handleInboundTurn, selectCheckpointCurrentAsk } from "../../senses/pipeline"
import type { InboundTurnInput, InboundTurnResult } from "../../senses/pipeline"
import { readAgentProviderSelectionFixture, writeAgentProviderSelectionFixture, type AgentProviderSelectionFixture } from "../helpers/agent-provider-selection"
import { a003Event, a003RetainedHistoryEnvelope } from "../fixtures/a003-session"
import { parseSessionEnvelope, projectProviderMessages } from "../../heart/session-events"
import { PENDING_MESSAGES_INTRO } from "../../mind/prompt"

const mockEmitNervesEvent = vi.hoisted(() => vi.fn())
const mockFindBridgesForSession = vi.fn()
const mockListTargetSessionCandidates = vi.fn()
const mockListCodingSessions = vi.fn()

vi.mock("../../nerves/runtime", async () => {
  const actual = await vi.importActual<typeof import("../../nerves/runtime")>("../../nerves/runtime")
  return {
    ...actual,
    emitNervesEvent: (event: Parameters<typeof actual.emitNervesEvent>[0]) => {
      mockEmitNervesEvent(event)
      return actual.emitNervesEvent(event)
    },
  }
})

vi.mock("../../heart/daemon/socket-client", () => ({
  requestInnerWake: vi.fn(async () => null),
  requestPrivateWake: vi.fn(async () => null),
  sendDaemonCommand: vi.fn(),
  checkDaemonSocketAlive: vi.fn(),
  DEFAULT_DAEMON_SOCKET_PATH: "/tmp/ouroboros-daemon.sock",
}))

vi.mock("../../heart/bridges/manager", async () => {
  const actual = await vi.importActual<typeof import("../../heart/bridges/manager")>("../../heart/bridges/manager")
  return {
    ...actual,
    createBridgeManager: () => ({
      findBridgesForSession: (...args: any[]) => mockFindBridgesForSession(...args),
    }),
  }
})

vi.mock("../../heart/target-resolution", async () => {
  const actual = await vi.importActual<typeof import("../../heart/target-resolution")>("../../heart/target-resolution")
  return {
    ...actual,
    listTargetSessionCandidates: (...args: any[]) => mockListTargetSessionCandidates(...args),
  }
})

vi.mock("../../repertoire/coding", async () => {
  const actual = await vi.importActual<typeof import("../../repertoire/coding")>("../../repertoire/coding")
  return {
    ...actual,
    getCodingSessionManager: () => ({
      listSessions: (...args: any[]) => mockListCodingSessions(...args),
    }),
  }
})

const mockRunHealthInventory = vi.fn()
const mockRunMachineProviderFailoverInventory = vi.fn()
const mockWriteAgentProviderSelection = vi.fn()
const mockPingProvider = vi.fn()
const mockRefreshProviderCredentialPool = vi.fn()
const mockRefreshOpenAICodexProviderCredentials = vi.fn()
const mockRefreshContextLossSentinel = vi.fn()

function defaultCredentialPool() {
  const stamp = "2026-04-13T05:30:00.000Z"
  const make = (provider: string, credentials: Record<string, string>, config: Record<string, string> = {}) => ({
    provider,
    revision: `cred_${provider.replace(/[^a-z0-9]/gi, "")}`,
    credentials,
    config,
    provenance: { source: "auth-flow" as const, updatedAt: stamp },
    updatedAt: stamp,
  })
  return {
    ok: true as const,
    poolPath: "/mock/pool.json",
    pool: {
      schemaVersion: 1 as const,
      updatedAt: stamp,
      providers: {
        anthropic: make("anthropic", { setupToken: "valid" }),
        "openai-codex": make("openai-codex", { oauthAccessToken: "valid" }),
        minimax: make("minimax", { apiKey: "valid" }),
        azure: make("azure", { apiKey: "valid" }, { endpoint: "https://example", deployment: "gpt-4o-mini", apiVersion: "2025-04-01-preview" }),
        "github-copilot": make("github-copilot", { githubToken: "valid" }, { baseUrl: "https://copilot.example" }),
      },
    },
  }
}
const mockLoadAgentSecrets = vi.fn().mockReturnValue({
  secretsPath: "/mock/secrets.json",
  secrets: {
    providers: {
      anthropic: { model: "claude-opus-4-6", setupToken: "valid" },
      "openai-codex": { model: "gpt-5.4", oauthAccessToken: "valid" },
      minimax: { model: "", apiKey: "" },
      azure: { modelName: "", apiKey: "", endpoint: "", deployment: "", apiVersion: "" },
    },
  },
})

vi.mock("../../heart/provider-ping", async () => {
  const actual = await vi.importActual<typeof import("../../heart/provider-ping")>("../../heart/provider-ping")
  return {
    ...actual,
    runHealthInventory: (...args: any[]) => mockRunHealthInventory(...args),
    pingProvider: (...args: any[]) => mockPingProvider(...args),
  }
})

vi.mock("../../heart/provider-credentials", async () => {
  const actual = await vi.importActual<typeof import("../../heart/provider-credentials")>("../../heart/provider-credentials")
  return {
    ...actual,
    refreshProviderCredentialPool: (...args: any[]) => mockRefreshProviderCredentialPool(...args),
  }
})

vi.mock("../../heart/provider-failover", async () => {
  const actual = await vi.importActual<typeof import("../../heart/provider-failover")>("../../heart/provider-failover")
  return {
    ...actual,
    runMachineProviderFailoverInventory: (...args: any[]) => mockRunMachineProviderFailoverInventory(...args),
  }
})

vi.mock("../../heart/providers/openai-codex-token", async () => {
  const actual = await vi.importActual<typeof import("../../heart/providers/openai-codex-token")>("../../heart/providers/openai-codex-token")
  return {
    ...actual,
    refreshOpenAICodexProviderCredentials: (...args: any[]) => mockRefreshOpenAICodexProviderCredentials(...args),
  }
})

vi.mock("../../heart/context-loss-sentinel", () => ({
  refreshContextLossSentinel: (...args: any[]) => mockRefreshContextLossSentinel(...args),
}))

vi.mock("../../heart/auth/auth-flow", async () => {
  const actual = await vi.importActual<typeof import("../../heart/auth/auth-flow")>("../../heart/auth/auth-flow")
  return {
    ...actual,
    writeAgentProviderSelection: (...args: any[]) => mockWriteAgentProviderSelection(...args),
    loadAgentSecrets: (...args: any[]) => mockLoadAgentSecrets(...args),
  }
})

const mockFileStateCacheClear = vi.fn()
const mockResetSessionModifiedFiles = vi.fn()

vi.mock("../../mind/file-state", () => ({
  fileStateCache: { clear: (...args: any[]) => mockFileStateCacheClear(...args) },
}))

vi.mock("../../mind/scrutiny", () => ({
  resetSessionModifiedFiles: (...args: any[]) => mockResetSessionModifiedFiles(...args),
}))

// The reply gate runs for real unless a test sets one of these.
const replyGateOverrides = vi.hoisted(() => ({
  read: null as null | ((agentName: string) => unknown),
  ask: null as null | ((input: unknown) => Promise<unknown>),
}))
vi.mock("../../senses/reply-gate", async () => {
  const actual = await vi.importActual<typeof import("../../senses/reply-gate")>("../../senses/reply-gate")
  return {
    ...actual,
    readReplyGateConfig: (agentName: string) => replyGateOverrides.read ? replyGateOverrides.read(agentName) : actual.readReplyGateConfig(agentName),
    askReplyGate: (input: Parameters<typeof actual.askReplyGate>[0]) => replyGateOverrides.ask ? replyGateOverrides.ask(input) : actual.askReplyGate(input),
  }
})

const mockBuildTurnContext = vi.fn()
vi.mock("../../heart/turn-context", () => ({
  buildTurnContext: (...args: any[]) => mockBuildTurnContext(...args),
}))

// ── Test helpers ──────────────────────────────────────────────────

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
    notes: {},
    totalTokens: 0,
    createdAt: "2026-03-07T00:00:00.000Z",
    updatedAt: "2026-03-07T00:00:00.000Z",
    schemaVersion: 1,
    ...overrides,
  }
}

function makeCapabilities(overrides: Partial<ChannelCapabilities> = {}): ChannelCapabilities {
  return {
    channel: "cli",
    senseType: "local",
    availableIntegrations: [],
    supportsMarkdown: false,
    supportsStreaming: true,
    supportsRichCards: false,
    maxMessageLength: Infinity,
    ...overrides,
  }
}

function makeCallbacks(): ChannelCallbacks {
  return {
    onModelStart: vi.fn(),
    onModelStreamStart: vi.fn(),
    onTextChunk: vi.fn(),
    onReasoningChunk: vi.fn(),
    onToolStart: vi.fn(),
    onToolEnd: vi.fn(),
    onError: vi.fn(),
  }
}

const usageData: UsageData = {
  input_tokens: 100,
  output_tokens: 50,
  reasoning_tokens: 10,
  total_tokens: 160,
}

function agentProviderSelection(overrides: Partial<AgentProviderSelectionFixture> = {}): AgentProviderSelectionFixture {
  return {
    schemaVersion: 1,
    machineId: "machine_unit7",
    updatedAt: "2026-04-13T05:30:00.000Z",
    lanes: {
      outward: {
        provider: "openai-codex",
        model: "gpt-5.4",
        source: "agent.json",
        updatedAt: "2026-04-13T05:30:00.000Z",
      },
      inner: {
        provider: "openai-codex",
        model: "gpt-5.4",
        source: "agent.json",
        updatedAt: "2026-04-13T05:30:00.000Z",
      },
    },
    readiness: {
      outward: {
        status: "failed",
        provider: "openai-codex",
        model: "gpt-5.4",
        checkedAt: "2026-04-13T05:30:00.000Z",
        credentialRevision: "cred_codex",
        error: "400 status code (no body)",
      },
      inner: {
        status: "ready",
        provider: "openai-codex",
        model: "gpt-5.4",
        checkedAt: "2026-04-13T05:30:00.000Z",
        credentialRevision: "cred_codex",
      },
    },
    ...overrides,
  }
}

function makeStore(friend?: FriendRecord): FriendStore {
  const f = friend ?? makeFriend()
  return {
    get: vi.fn().mockResolvedValue(f),
    put: vi.fn().mockResolvedValue(undefined),
    delete: vi.fn().mockResolvedValue(undefined),
    findByExternalId: vi.fn().mockResolvedValue(f),
    hasAnyFriends: vi.fn().mockResolvedValue(true),
    listAll: vi.fn().mockResolvedValue([f]),
  }
}

function defaultTurnContext() {
  return {
    activeBridges: [] as any[],
    sessionActivity: [] as any[],
    targetCandidates: [] as any[],
    pendingObligations: [] as any[],
    codingSessions: [] as any[],
    otherCodingSessions: [] as any[],
    backgroundOperations: [] as any[],
    innerWorkState: {
      status: "idle" as const,
      hasPending: false,
      job: {
        status: "idle" as const,
        content: null,
        origin: null,
        mode: "reflect" as const,
        obligationStatus: null,
        surfacedResult: null,
        queuedAt: null,
        startedAt: null,
        surfacedAt: null,
      },
    },
    returnObligations: [] as any[],
    recentEpisodes: [] as any[],
    activeCares: [] as any[],
    syncConfig: { enabled: false, remote: "origin" },
    syncFailure: undefined,
    daemonRunning: false,
    senseStatusLines: [] as string[],
    bundleMeta: null,
    daemonHealth: null,
    flightRecorderResume: {
      schemaVersion: 1 as const,
      hasCompleteState: false,
      canContinue: false,
      missing: ["currentAsk", "nextSafeAction"],
      gaps: [],
      currentAsk: { value: null, confidence: "unknown" as const, sourceEventIds: [] },
      nextSafeAction: { value: null, stopBefore: [], sourceEventIds: [] },
      blockedBecause: [],
      activeObligationIds: [],
      activeReturnObligationIds: [],
      activePacketIds: [],
      openEvolutionCaseIds: [],
      recentClaimIds: [],
      unverifiedClaimIds: [],
      lastSafeCheckpoint: { turnId: null, sessionRef: null, recordedAt: null, sourceEventIds: [] },
      recorderHealth: { status: "degraded" as const, issues: ["latest.json missing"] },
    },
  }
}

// ── Default input builder ─────────────────────────────────────────

function makeInput(overrides: Partial<InboundTurnInput> = {}): InboundTurnInput {
  const friend = makeFriend()
  const caps = makeCapabilities()
  const context: ResolvedContext = { friend, channel: caps }

  return {
    channel: "cli" as Channel,
    capabilities: caps,
    messages: [{ role: "user", content: "hello" }] as ChatCompletionMessageParam[],
    continuityIngressTexts: ["hello"],
    callbacks: makeCallbacks(),
    friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
    sessionLoader: {
      loadOrCreate: vi.fn().mockResolvedValue({
        messages: [{ role: "system", content: "You are helpful." }],
        sessionPath: "/tmp/test-session.json",
      }),
    },
    pendingDir: "/tmp/pending",
    friendStore: makeStore(friend),
    // Deps injected for testability
    enforceTrustGate: vi.fn().mockReturnValue({ allowed: true } as TrustGateResult),
    drainPending: vi.fn().mockReturnValue([] as PendingMessage[]),
    runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" }),
    postTurn: vi.fn(),
    accumulateFriendTokens: vi.fn().mockResolvedValue(undefined),
    ...overrides,
  }
}

// ── Tests ────────────────────────────────────────────────────────

describe("selectCheckpointCurrentAsk", () => {
  const frame = (speechKind: "utterance" | "reaction", speech: string[]): NonNullable<RunAgentOptions["orientationFrame"]> => ({
    schemaVersion: 1,
    channel: "bluebubbles",
    ...(speechKind === "reaction" ? { speechKind } : {}),
    currentUserSpeech: speech,
    priorAssistantReferents: [],
    signals: [],
    actionPolicy: { mode: "normal" },
  })

  it("chooses a non-empty current utterance before the frame fallback", () => {
    expect(selectCheckpointCurrentAsk({
      currentUserMessage: "  current utterance  ",
      orientationFrame: frame("utterance", ["frame utterance"]),
    })).toBe("current utterance")
  })

  it("uses frame speech when an utterance frame has no separate current message", () => {
    expect(selectCheckpointCurrentAsk({
      orientationFrame: frame("utterance", ["", "  frame utterance  "]),
    })).toBe("frame utterance")
  })

  it("uses the canonical reaction frame instead of its transport wrapper", () => {
    expect(selectCheckpointCurrentAsk({
      currentUserMessage: "transport wrapper around reaction",
      orientationFrame: frame("reaction", ["", "  canonical reaction description  "]),
    })).toBe("canonical reaction description")
  })

  it("returns null for a reaction without a canonical description", () => {
    expect(selectCheckpointCurrentAsk({
      currentUserMessage: "non-canonical transport wrapper",
      orientationFrame: frame("reaction", ["", "   "]),
    })).toBeNull()
  })

  it("returns null without a current utterance or reaction", () => {
    expect(selectCheckpointCurrentAsk({ currentUserMessage: "   " })).toBeNull()
  })

  it("leaves the recorded ask alone on a habit turn, whose message is its own prompt", () => {
    expect(selectCheckpointCurrentAsk({ currentUserMessage: "## Arc resume\ncurrent ask: x", habitTurn: true })).toBeUndefined()
  })
})

describe("handleInboundTurn", () => {
  beforeEach(() => {
    mockFindBridgesForSession.mockReset().mockReturnValue([])
    mockListTargetSessionCandidates.mockReset().mockResolvedValue([])
    mockListCodingSessions.mockReset().mockReturnValue([])
    mockFileStateCacheClear.mockReset()
    mockResetSessionModifiedFiles.mockReset()
    mockRefreshOpenAICodexProviderCredentials.mockReset()
    mockRefreshContextLossSentinel.mockReset()
    mockEmitNervesEvent.mockReset()
    mockBuildTurnContext.mockReset().mockResolvedValue(defaultTurnContext())
    vi.mocked(daemonSocketClient.requestInnerWake).mockClear()
    vi.mocked(daemonSocketClient.requestPrivateWake).mockClear()
    vi.mocked(daemonSocketClient.sendDaemonCommand).mockClear()
  })

  it("does not wake private runtime solely for ordinary non-private turn awareness", async () => {
    const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
    const input = makeInput({
      channel: "cli",
      capabilities: makeCapabilities({ channel: "cli" }),
    })

    try {
      await handleInboundTurn(input)

      expect(daemonSocketClient.requestInnerWake).not.toHaveBeenCalled()
      expect(daemonSocketClient.requestPrivateWake).not.toHaveBeenCalled()
      expect(daemonSocketClient.sendDaemonCommand).not.toHaveBeenCalledWith(
        expect.any(String),
        expect.objectContaining({ kind: "private.wake" }),
      )
    } finally {
      agentNameSpy.mockRestore()
    }
  })

  // Step 1: friend resolution
  describe("friend resolution", () => {
    it("calls friendResolver.resolve()", async () => {
      const input = makeInput()
      await handleInboundTurn(input)
      expect(input.friendResolver.resolve).toHaveBeenCalledTimes(1)
    })

    it("passes resolved context to trust gate", async () => {
      const friend = makeFriend({ trustLevel: "stranger", name: "Stranger Joe" })
      const caps = makeCapabilities({ channel: "bluebubbles", senseType: "open" })
      const context: ResolvedContext = { friend, channel: caps }
      const input = makeInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        enforceTrustGate: vi.fn().mockReturnValue({
          allowed: false,
          reason: "stranger_first_reply",
          autoReply: "I don't talk to strangers",
        } as TrustGateResult),
      })

      await handleInboundTurn(input)

      expect(input.enforceTrustGate).toHaveBeenCalledTimes(1)
      const gateCall = (input.enforceTrustGate as ReturnType<typeof vi.fn>).mock.calls[0][0] as TrustGateInput
      expect(gateCall.friend).toBe(friend)
      expect(gateCall.senseType).toBe("open")
      expect(gateCall.channel).toBe("bluebubbles")
    })
  })

  // Step 2: trust gate
  describe("trust gate", () => {
    it("calls enforceTrustGate with correct parameters", async () => {
      const friend = makeFriend({ trustLevel: "family" })
      const caps = makeCapabilities({ channel: "teams", senseType: "closed" })
      const context: ResolvedContext = { friend, channel: caps }
      const input = makeInput({
        channel: "teams",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
      })

      await handleInboundTurn(input)

      expect(input.enforceTrustGate).toHaveBeenCalledTimes(1)
      const gateCall = (input.enforceTrustGate as ReturnType<typeof vi.fn>).mock.calls[0][0]
      expect(gateCall.friend).toBe(friend)
      expect(gateCall.channel).toBe("teams")
      expect(gateCall.senseType).toBe("closed")
    })

    it("returns gate rejection when gate blocks (no runAgent call)", async () => {
      const gateResult: TrustGateResult = {
        allowed: false,
        reason: "stranger_first_reply",
        autoReply: "I don't talk to strangers",
      }
      const input = makeInput({
        enforceTrustGate: vi.fn().mockReturnValue(gateResult),
      })

      const result = await handleInboundTurn(input)

      expect(result.gateResult).toEqual(gateResult)
      expect(result.gateResult!.allowed).toBe(false)
      expect(input.runAgent).not.toHaveBeenCalled()
      expect(input.postTurn).not.toHaveBeenCalled()
      expect(input.accumulateFriendTokens).not.toHaveBeenCalled()
    })

    it("returns gate rejection for acquaintance silent drop (no runAgent)", async () => {
      const gateResult: TrustGateResult = {
        allowed: false,
        reason: "acquaintance_group_no_family",
      }
      const input = makeInput({
        enforceTrustGate: vi.fn().mockReturnValue(gateResult),
      })

      const result = await handleInboundTurn(input)

      expect(result.gateResult).toEqual(gateResult)
      expect(input.runAgent).not.toHaveBeenCalled()
    })
  })

  // Step 3: session loading
  describe("session loading", () => {
    it("loads/creates session when gate allows", async () => {
      const input = makeInput()
      await handleInboundTurn(input)
      expect(input.sessionLoader.loadOrCreate).toHaveBeenCalledTimes(1)
    })

    it("does NOT load session when gate rejects", async () => {
      const input = makeInput({
        enforceTrustGate: vi.fn().mockReturnValue({
          allowed: false,
          reason: "stranger_silent_drop",
        } as TrustGateResult),
      })

      await handleInboundTurn(input)

      expect(input.sessionLoader.loadOrCreate).not.toHaveBeenCalled()
    })
  })

  // Step 4: pending drain
  describe("pending drain", () => {
    it("drains pending for the conversation", async () => {
      const input = makeInput({ pendingDir: "/tmp/my-pending" })
      await handleInboundTurn(input)
      expect(input.drainPending).toHaveBeenCalledWith("/tmp/my-pending")
    })

    function claimOf(messages: PendingMessage[] = [{ from: "mail", content: "new mail from Ana", timestamp: 1000 }]) {
      return { messages, settle: vi.fn(), acting: vi.fn(), release: vi.fn() }
    }
    type DispatchingCallbacks = { onToolStart(name: string, args: Record<string, string>): void; onToolDispatch?(name: string): void }
    const startsATool = (outcome: Promise<unknown>) => vi.fn(async (_messages: unknown, callbacks: DispatchingCallbacks) => {
      callbacks.onToolStart("send_mail", { to: "ana" })
      callbacks.onToolDispatch?.("send_mail")
      return outcome
    })

    it("deletes claimed pending messages only once the turn's session is persisted", async () => {
      const claim = claimOf()
      const postTurn = vi.fn(async () => { expect(claim.settle).not.toHaveBeenCalled() })
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), postTurn })

      const result = await handleInboundTurn(input)

      expect(input.drainPending).not.toHaveBeenCalled()
      expect(result.drainedPending).toEqual(claim.messages)
      expect(postTurn).toHaveBeenCalledTimes(1)
      expect(claim.settle).toHaveBeenCalledWith()
      expect(claim.settle.mock.invocationCallOrder.at(-1)).toBeGreaterThan(postTurn.mock.invocationCallOrder[0]!)
      expect(claim.release).not.toHaveBeenCalledWith({ failed: true })
    })

    it.each(["errored", "aborted", "superseded"] as const)("puts claimed pending messages back, without using up a try, when the turn is %s before it acts", async (outcome) => {
      const claim = claimOf()
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome }) })

      await handleInboundTurn(input)

      expect(claim.settle).not.toHaveBeenCalledWith()
      expect(claim.release).toHaveBeenCalledWith({ failed: false })
    })

    it("saves nothing and counts the try when the turn was stopped for a stray error of its own", async () => {
      const claim = claimOf()
      const signal = AbortSignal.abort(new JobCrashedError("stray"))
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), signal, runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "aborted" }) })

      await expect(handleInboundTurn(input)).rejects.toThrow("stray")

      expect(input.postTurn).not.toHaveBeenCalled()
      expect(claim.release).toHaveBeenCalledWith({ failed: true })
    })

    it("puts claimed pending messages back, counting the try, when the turn throws before it acts", async () => {
      const claim = claimOf()
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), runAgent: vi.fn().mockRejectedValue(new Error("provider down")) })

      await expect(handleInboundTurn(input)).rejects.toThrow("provider down")

      expect(claim.settle).not.toHaveBeenCalledWith()
      expect(claim.release).toHaveBeenCalledWith({ failed: true })
    })

    describe("held routine notices", () => {
      const notices: PendingMessage[] = [
        { from: "testagent", friendId: "friend-1", content: "three sign-ins expired; nothing to do yet", timestamp: 1000, disposition: "held_notice" },
        { from: "testagent", friendId: "friend-1", content: "the nightly run finished; nothing needed from you", timestamp: 2000, disposition: "held_notice" },
      ]

      it("puts every held notice into one return summary, not separate messages, and deletes them after the turn", async () => {
        const claim = claimOf(notices)
        const input = makeInput({ drainPending: vi.fn().mockReturnValue([]) }) as any
        input.claimHeldNotices = vi.fn().mockReturnValue(claim)

        await handleInboundTurn(input)

        expect(input.claimHeldNotices).toHaveBeenCalledWith("friend-1")
        const options = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0][4] as RunAgentOptions
        expect(options.pendingMessages).toHaveLength(1)
        const summary = options.pendingMessages![0]!.content
        expect(summary).toContain("Answer their message first, then give them one short summary")
        // The person reads the reply: nothing in the summary asks for a receipt line or internal reference.
        expect(summary).not.toMatch(/H-[0-9a-f]{6}|Held notices:/)
        expect(summary).toContain("three sign-ins expired")
        expect(summary).toContain("the nightly run finished")
        expect(claim.settle).toHaveBeenCalledWith()
      })

      it("leaves the held notices claimed until the sense confirms delivery, then settles once", async () => {
        const claim = claimOf(notices)
        const input = makeInput({ drainPending: vi.fn().mockReturnValue([]) }) as any
        input.claimHeldNotices = vi.fn().mockReturnValue(claim)
        input.confirmHeldNoticeDelivery = true

        const result = await handleInboundTurn(input)

        expect(claim.settle).not.toHaveBeenCalled()
        expect(claim.release).not.toHaveBeenCalled()
        result.heldNoticeDelivery!.confirm()
        expect(claim.settle).toHaveBeenCalledTimes(1)
      })

      it("puts the held notices back when the sense reports delivery failed or unconfirmed", async () => {
        const claim = claimOf(notices)
        const input = makeInput({ drainPending: vi.fn().mockReturnValue([]) }) as any
        input.claimHeldNotices = vi.fn().mockReturnValue(claim)
        input.confirmHeldNoticeDelivery = true

        const result = await handleInboundTurn(input)
        result.heldNoticeDelivery!.release()

        expect(claim.settle).not.toHaveBeenCalled()
        expect(claim.release).toHaveBeenCalledTimes(1)
      })

      it("keeps the held notices when the turn that carried the summary did not finish", async () => {
        const claim = claimOf(notices)
        const input = makeInput({ runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored" }) }) as any
        input.claimHeldNotices = vi.fn().mockReturnValue(claim)

        await handleInboundTurn(input)

        expect(claim.settle).not.toHaveBeenCalled()
        expect(claim.release).toHaveBeenCalled()
      })

      it("keeps the held notices when persisting the turn throws", async () => {
        const claim = claimOf(notices)
        const input = makeInput({ postTurn: vi.fn().mockRejectedValue(new Error("disk full")) }) as any
        input.claimHeldNotices = vi.fn().mockReturnValue(claim)

        await expect(handleInboundTurn(input)).rejects.toThrow("disk full")

        expect(claim.settle).not.toHaveBeenCalled()
        expect(claim.release).toHaveBeenCalled()
      })

      it("adds no summary when nothing is held", async () => {
        const input = makeInput({ drainPending: vi.fn().mockReturnValue([]) }) as any
        input.claimHeldNotices = vi.fn().mockReturnValue(claimOf([]))

        await handleInboundTurn(input)

        const options = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0][4] as RunAgentOptions
        expect(options.pendingMessages ?? []).toEqual([])
      })
    })

    it("counts the try when persisting a finished turn throws before it acted", async () => {
      const claim = claimOf()
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), postTurn: vi.fn().mockRejectedValue(new Error("disk full")) })

      await expect(handleInboundTurn(input)).rejects.toThrow("disk full")

      expect(claim.settle).not.toHaveBeenCalledWith()
      expect(claim.release).toHaveBeenCalledWith({ failed: true })
    })

    it.each([
      ["errors", false, () => startsATool(Promise.resolve({ usage: usageData, outcome: "errored" }))],
      ["throws", true, () => startsATool(Promise.reject(new Error("provider down")))],
    ])("marks claimed pending messages as acted on once a tool reached its handler, and releases them when the turn then %s", async (_how, failed, runAgent) => {
      const claim = claimOf()
      const callbacks = { ...makeCallbacks(), onToolDispatch: vi.fn() }
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), runAgent: runAgent() as InboundTurnInput["runAgent"], callbacks })

      await handleInboundTurn(input).catch(() => undefined)

      expect(callbacks.onToolStart).toHaveBeenCalledWith("send_mail", { to: "ana" })
      expect(callbacks.onToolDispatch).toHaveBeenCalledWith("send_mail")
      // Marked before the handler runs, so a turn after a crash during the tool is told, and after the sense's own hook,
      // which may stop the call.
      expect(claim.acting).toHaveBeenCalledOnce()
      expect(claim.acting.mock.invocationCallOrder[0]).toBeGreaterThan(callbacks.onToolDispatch.mock.invocationCallOrder[0]!)
      expect(claim.settle).not.toHaveBeenCalled()
      expect(claim.release).toHaveBeenCalledWith({ failed })
    })

    it("keeps claimed pending messages unsettled when the sense stops the call before its handler", async () => {
      const claim = claimOf()
      // The sense could not note the send on disk, so the tool never runs and the turn has not acted on the messages.
      const callbacks = { ...makeCallbacks(), onToolDispatch: vi.fn(() => { throw new Error("disk full") }) }
      const runAgent = vi.fn(async (_messages: unknown, turnCallbacks: DispatchingCallbacks) => {
        turnCallbacks.onToolStart("send_mail", { to: "ana" })
        expect(() => turnCallbacks.onToolDispatch?.("send_mail")).toThrow("disk full")
        return { usage: usageData, outcome: "errored", errorClassification: "network-error" }
      })
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), runAgent: runAgent as unknown as InboundTurnInput["runAgent"], callbacks })

      await handleInboundTurn(input)

      expect(claim.settle).not.toHaveBeenCalledWith()
      expect(claim.release).toHaveBeenCalledWith({ failed: false })
    })

    it("waits for an async onToolDispatch hook before marking claimed pending messages as acted on", async () => {
      const claim = claimOf()
      const release = Promise.withResolvers<void>()
      const callbacks = { ...makeCallbacks(), onToolDispatch: vi.fn(() => release.promise) }
      const runAgent = vi.fn(async (_messages: unknown, turnCallbacks: { onToolStart(name: string, args: Record<string, string>): void; onToolDispatch?(name: string): void | Promise<void> }) => {
        turnCallbacks.onToolStart("send_mail", { to: "ana" })
        const dispatched = turnCallbacks.onToolDispatch?.("send_mail")
        expect(claim.acting).not.toHaveBeenCalled()
        release.resolve()
        await dispatched
        expect(claim.acting).toHaveBeenCalledOnce()
        return { usage: usageData, outcome: "errored", errorClassification: "network-error" }
      })
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), runAgent: runAgent as unknown as InboundTurnInput["runAgent"], callbacks })

      await handleInboundTurn(input)

      expect(callbacks.onToolDispatch).toHaveBeenCalledWith("send_mail")
      expect(claim.acting).toHaveBeenCalledOnce()
    })

    it("puts claimed pending messages back when the turn's tool calls were all refused before a handler ran", async () => {
      const claim = claimOf()
      // A refused call (bad arguments, a loop guard, no approval path) or a find_tools lookup is shown as started
      // but never runs, so the turn has not acted on the messages.
      const runAgent = vi.fn(async (_messages: unknown, turnCallbacks: DispatchingCallbacks) => {
        turnCallbacks.onToolStart("send_mail", { to: "ana" })
        turnCallbacks.onToolStart("find_tools", { query: "mail" })
        return { usage: usageData, outcome: "errored", errorClassification: "network-error" }
      })
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), runAgent: runAgent as unknown as InboundTurnInput["runAgent"] })

      await handleInboundTurn(input)

      expect(claim.settle).not.toHaveBeenCalledWith()
      expect(claim.release).toHaveBeenCalledWith({ failed: false })
    })

    it("marks claimed pending messages once, at the first handler dispatch, settles them at the end, and still tells the sense", async () => {
      const claim = claimOf()
      const callbacks = { ...makeCallbacks(), onToolDispatch: vi.fn() }
      const runAgent = vi.fn(async (_messages: unknown, turnCallbacks: DispatchingCallbacks) => {
        turnCallbacks.onToolStart("read_mail", {})
        turnCallbacks.onToolDispatch?.("read_mail")
        turnCallbacks.onToolStart("send_mail", { to: "ana" })
        turnCallbacks.onToolDispatch?.("send_mail")
        return { usage: usageData, outcome: "completed" }
      })
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), runAgent: runAgent as unknown as InboundTurnInput["runAgent"], callbacks })

      await handleInboundTurn(input)

      expect(callbacks.onToolStart).toHaveBeenCalledTimes(2)
      expect(callbacks.onToolDispatch).toHaveBeenCalledTimes(2)
      expect(claim.acting).toHaveBeenCalledOnce()
      expect(claim.acting.mock.invocationCallOrder[0]).toBeGreaterThan(callbacks.onToolDispatch.mock.invocationCallOrder[0]!)
      expect(claim.acting.mock.invocationCallOrder[0]).toBeLessThan(callbacks.onToolDispatch.mock.invocationCallOrder[1]!)
      expect(claim.settle).toHaveBeenCalledOnce()
      expect(claim.settle.mock.invocationCallOrder[0]).toBeGreaterThan(callbacks.onToolDispatch.mock.invocationCallOrder[1]!)
    })

    it("hands the turn every callback the sense gave it, as its own properties", async () => {
      const claim = claimOf()
      const callbacks = { ...makeCallbacks(), onModelStreamStart: vi.fn(), settleOutputMode: "final_only" } as ReturnType<typeof makeCallbacks>
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), callbacks })

      await handleInboundTurn(input)

      const handed = vi.mocked(input.runAgent).mock.calls[0]![1] as unknown as Record<string, unknown>
      // core.ts spreads the callbacks, which copies own properties only.
      const spread = { ...handed }
      for (const key of Object.keys(callbacks)) expect(spread).toHaveProperty(key)
      expect(spread.onModelStreamStart).toBe((callbacks as unknown as Record<string, unknown>).onModelStreamStart)
      expect(spread.settleOutputMode).toBe("final_only")
    })

    // A provider error fails the whole turn, so it never uses up the messages in it: a bare 400 for an oversized prompt
    // once failed every private-runtime turn for a day and set aside all 362 queued messages, an owner's request among them.
    it.each([
      ["an error the provider did not classify", "unknown"],
      ["a network outage", "network-error"],
      ["a rate limit", "rate-limit"],
    ] as const)("does not count the try for %s", async (_case, errorClassification) => {
      const claim = claimOf()
      const input = makeInput({ claimPending: vi.fn().mockReturnValue(claim), runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored", errorClassification }) })

      await handleInboundTurn(input)

      expect(claim.settle).not.toHaveBeenCalledWith()
      expect(claim.release).toHaveBeenCalledWith({ failed: false })
    })

    it("settles an expired claimed pending message at once, so it is archived only once", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "claimed-pending-expiry-"))
      vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const expired: PendingMessage = { from: "mail", content: "old notice", timestamp: 1000, expiresAt: Date.now() - 1 }
      const current: PendingMessage = { from: "mail", content: "new notice", timestamp: 2000 }
      const claim = claimOf([expired, current])
      const input = makeInput({
        claimPending: vi.fn().mockReturnValue(claim),
        pendingDir: path.join(agentRoot, "state", "pending", "self", "inner", "dialog"),
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored" }),
      })

      try {
        await handleInboundTurn(input)

        expect(claim.settle).toHaveBeenCalledWith([expired])
        expect(claim.settle).not.toHaveBeenCalledWith()
        expect(claim.release).toHaveBeenCalledWith({ failed: false })
      } finally {
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it("does NOT drain pending when gate rejects", async () => {
      const input = makeInput({
        enforceTrustGate: vi.fn().mockReturnValue({
          allowed: false,
          reason: "stranger_first_reply",
          autoReply: "no",
        } as TrustGateResult),
      })

      await handleInboundTurn(input)

      expect(input.drainPending).not.toHaveBeenCalled()
    })

    it("includes pending messages in runAgent options when present", async () => {
      const pendingMsgs: PendingMessage[] = [
        { from: "trust-gate", content: "someone tried to reach you", timestamp: 1000 },
        { from: "private-runtime", content: "thought about something", timestamp: 1001 },
      ]
      const input = makeInput({
        drainPending: vi.fn().mockReturnValue(pendingMsgs),
      })

      await handleInboundTurn(input)

      expect(input.runAgent).toHaveBeenCalledTimes(1)
      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      // Pending messages now flow through runAgentOptions.pendingMessages
      expect(options.pendingMessages).toEqual([
        { from: "trust-gate", content: "someone tried to reach you" },
        { from: "private-runtime", content: "thought about something" },
      ])
      // Messages should NOT contain pending content directly
      const messagesArg = runAgentCall[0] as ChatCompletionMessageParam[]
      const allContent = messagesArg.map(m => typeof m.content === "string" ? m.content : "").join("\n")
      expect(allContent).not.toContain("someone tried to reach you")
    })

    it("archives stale voice pending instead of injecting it into a later live call", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "voice-pending-expiry-"))
      const now = Date.parse("2026-05-09T01:30:00.000Z")
      vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      vi.spyOn(Date, "now").mockReturnValue(now)
      const pendingDir = path.join(agentRoot, "state", "pending", "friend-1", "voice", "twilio-phone-friend-1")
      const pendingMsgs: PendingMessage[] = [
        { from: "slugger", content: "old voice thing", timestamp: now - (16 * 60 * 1_000) },
        { from: "slugger", content: "fresh voice thing", timestamp: now - (2 * 60 * 1_000) },
      ]
      const input = makeInput({
        channel: "voice" as Channel,
        capabilities: makeCapabilities({ channel: "voice", senseType: "local" }),
        pendingDir,
        drainPending: vi.fn().mockReturnValue(pendingMsgs),
      })

      try {
        await handleInboundTurn(input)

        const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
        const options = runAgentCall[4] as RunAgentOptions
        expect(options.pendingMessages).toEqual([
          { from: "slugger", content: "fresh voice thing" },
        ])
        const archiveDir = path.join(agentRoot, "state", "pending-expired", "friend-1", "voice", "twilio-phone-friend-1")
        const archiveFiles = fs.readdirSync(archiveDir).filter((file) => file.endsWith(".json"))
        expect(archiveFiles).toHaveLength(1)
        const archived = JSON.parse(fs.readFileSync(path.join(archiveDir, archiveFiles[0]!), "utf-8")) as { content?: string; expirationReason?: string }
        expect(archived.content).toBe("old voice thing")
        expect(archived.expirationReason).toBe("voice_freshness_window")
      } finally {
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it("archives stale generic Telegram outreach while preserving request-bound returns", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "telegram-pending-expiry-"))
      const now = Date.parse("2026-05-09T01:30:00.000Z")
      vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      vi.spyOn(identity, "getAgentName" as any).mockReturnValue("sanctuary")
      vi.spyOn(Date, "now").mockReturnValue(now)
      const pendingDir = path.join(agentRoot, "state", "pending", "friend-1", "telegram", "telegram:777:42")
      const pendingMsgs: PendingMessage[] = [
        { from: "sanctuary", content: "stale all-calm chatter", timestamp: now - (16 * 60 * 1_000) },
        { from: "sanctuary", content: "owed answer", timestamp: now - (16 * 60 * 1_000), requestId: "telegram-inbound:abc" },
        { from: "trust-gate", content: "old admission notice", timestamp: now - (16 * 60 * 1_000) },
      ]
      const input = makeInput({
        channel: "telegram" as Channel,
        capabilities: makeCapabilities({ channel: "telegram", senseType: "remote" }),
        pendingDir,
        drainPending: vi.fn().mockReturnValue(pendingMsgs),
      })

      try {
        await handleInboundTurn(input)

        const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
        const options = runAgentCall[4] as RunAgentOptions
        expect(options.pendingMessages).toEqual([
          { from: "sanctuary", content: "owed answer" },
          { from: "trust-gate", content: "old admission notice" },
        ])
        const archiveDir = path.join(agentRoot, "state", "pending-expired", "friend-1", "telegram", "telegram:777:42")
        const archiveFiles = fs.readdirSync(archiveDir).filter((file) => file.endsWith(".json"))
        expect(archiveFiles).toHaveLength(1)
        const archived = JSON.parse(fs.readFileSync(path.join(archiveDir, archiveFiles[0]!), "utf-8")) as { content?: string; expirationReason?: string }
        expect(archived.content).toBe("stale all-calm chatter")
        expect(archived.expirationReason).toBe("telegram_generic_outreach_freshness_window")
      } finally {
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it("keeps a surface saved for the person's next message on a later Telegram or voice turn, however old", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "deferred-return-expiry-"))
      const now = Date.parse("2026-05-09T01:30:00.000Z")
      vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      vi.spyOn(identity, "getAgentName" as any).mockReturnValue("sanctuary")
      vi.spyOn(Date, "now").mockReturnValue(now)
      const saved: PendingMessage = { from: "sanctuary", friendId: "friend-1", channel: "deferred", key: "return", content: "your sign-in is done", timestamp: now - (3 * 60 * 60 * 1_000) }
      try {
        for (const channel of ["telegram", "voice"] as const) {
          const input = makeInput({
            channel: channel as Channel,
            capabilities: makeCapabilities({ channel, senseType: channel === "voice" ? "local" : "remote" }),
            pendingDir: path.join(agentRoot, "state", "pending", "friend-1", channel, "k"),
            drainPending: vi.fn().mockReturnValue([]),
          }) as any
          input.drainDeferredReturns = vi.fn().mockReturnValue([saved])

          await handleInboundTurn(input)

          const options = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0][4] as RunAgentOptions
          expect(options.pendingMessages, channel).toEqual([{ from: "sanctuary", content: "your sign-in is done" }])
        }
        expect(fs.existsSync(path.join(agentRoot, "state", "pending-expired"))).toBe(false)
      } finally {
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it("does not inject live world-state checkpoint in user messages (moved to system prompt)", async () => {
      const input = makeInput({
        continuityIngressTexts: ["what are you up to?"],
        messages: [{ role: "user", content: "what are you up to?" }] as ChatCompletionMessageParam[],
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const messagesArg = runAgentCall[0] as ChatCompletionMessageParam[]
      const allContent = messagesArg.map((m) => typeof m.content === "string" ? m.content : "").join("\n")
      // world-state no longer prepended to user messages -- now in system prompt via buildSystem
      expect(allContent).not.toContain("## live world-state")
      expect(allContent).toContain("what are you up to?")
    })

    it("drains deferred friend returns before ordinary session pending and exposes the combined batch", async () => {
      const deferredReturns: PendingMessage[] = [
        { from: "testagent", content: "penguins surfaced", timestamp: 999 },
      ]
      const sessionPending: PendingMessage[] = [
        { from: "private-runtime", content: "a local pending note", timestamp: 1000 },
      ]
      const input = makeInput({
        drainPending: vi.fn().mockReturnValue(sessionPending),
      }) as any
      input.drainDeferredReturns = vi.fn().mockReturnValue(deferredReturns)

      const result = await handleInboundTurn(input)

      expect(input.drainDeferredReturns).toHaveBeenCalledWith("friend-1")
      expect((result as any).drainedPending).toEqual([
        ...deferredReturns,
        ...sessionPending,
      ])

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      // Deferred returns should come before session pending in the pendingMessages array
      expect(options.pendingMessages).toEqual([
        { from: "testagent", content: "penguins surfaced" },
        { from: "private-runtime", content: "a local pending note" },
      ])
    })

    it("does not modify messages when pending exists but input.messages is empty", async () => {
      const pendingMsgs: PendingMessage[] = [
        { from: "system", content: "a pending notice", timestamp: 1000 },
      ]
      const input = makeInput({
        messages: [] as ChatCompletionMessageParam[],
        drainPending: vi.fn().mockReturnValue(pendingMsgs),
      })

      await handleInboundTurn(input)

      // runAgent should still be called -- just with session messages and no user messages appended
      expect(input.runAgent).toHaveBeenCalledTimes(1)
    })

    it("pending messages go to runAgentOptions, not user content (multimodal preserved)", async () => {
      const pendingMsgs: PendingMessage[] = [
        { from: "instinct", content: "someone reached out", timestamp: 1000 },
      ]
      const multimodalContent = [
        { type: "text" as const, text: "hello" },
        { type: "image_url" as const, image_url: { url: "https://example.com/img.png" } },
      ]
      const input = makeInput({
        messages: [{ role: "user", content: multimodalContent }] as ChatCompletionMessageParam[],
        drainPending: vi.fn().mockReturnValue(pendingMsgs),
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const msgs = runAgentCall[0] as ChatCompletionMessageParam[]
      // User message should be unchanged -- pending flows through runAgentOptions
      const userMsg = msgs.find(m => m.role === "user" && Array.isArray(m.content))
      expect(userMsg).toBeTruthy()
      const parts = (userMsg as any).content as Array<{ type: string; text?: string }>
      expect(parts[0]).toEqual({ type: "text", text: "hello" })
      expect(parts[1]).toEqual({ type: "image_url", image_url: { url: "https://example.com/img.png" } })
      // Pending messages should be in runAgentOptions, not in session messages
      const options = runAgentCall[4] as RunAgentOptions
      expect(options.pendingMessages).toEqual([
        { from: "instinct", content: "someone reached out" },
      ])
    })

    it("promotes operator CLI pending for self dialog into current user message context", async () => {
      const pendingMsgs: PendingMessage[] = [
        { from: "instinct", content: "background thought", timestamp: 999 },
        { from: "ouro-cli", content: "an earlier request", timestamp: 1000 },
        { from: "ouro-cli", content: "answer this exact operator request", timestamp: 1001 },
      ]
      const input = makeInput({
        channel: "inner" as Channel,
        capabilities: makeCapabilities({ channel: "inner", senseType: "internal" }),
        messages: [{ role: "user", content: "...time passing. anything stirring?" }] as ChatCompletionMessageParam[],
        drainPending: vi.fn().mockReturnValue(pendingMsgs),
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const messagesArg = runAgentCall[0] as ChatCompletionMessageParam[]
      const userMessages = messagesArg.filter((message) => message.role === "user")
      expect(userMessages.map((message) => typeof message.content === "string" ? message.content : "")).toEqual([
        "...time passing. anything stirring?",
        `${PENDING_MESSAGES_INTRO}\n- sent with \`ouro msg\`: an earlier request`,
        "- sent with `ouro msg`: answer this exact operator request",
      ])
      const options = runAgentCall[4] as RunAgentOptions
      expect(options.toolContext?.currentUserMessage).toBe("answer this exact operator request")
      expect(options.orientationFrame?.currentUserSpeech).toEqual([
        "...time passing. anything stirring?", "an earlier request", "answer this exact operator request",
      ])
      expect(options.pendingMessages).toEqual([
        { from: "instinct", content: "background thought" },
      ])
    })

    it("does not modify first message when pending exists but first message is not user role", async () => {
      const pendingMsgs: PendingMessage[] = [
        { from: "system", content: "a pending notice", timestamp: 1000 },
      ]
      const input = makeInput({
        messages: [{ role: "assistant", content: "I'm an assistant message" }] as ChatCompletionMessageParam[],
        drainPending: vi.fn().mockReturnValue(pendingMsgs),
      })

      await handleInboundTurn(input)

      // The assistant message should be appended unchanged (no pending prepended)
      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const msgs = runAgentCall[0] as ChatCompletionMessageParam[]
      const assistantMsg = msgs.find(m => m.role === "assistant" && typeof m.content === "string" && m.content === "I'm an assistant message")
      expect(assistantMsg).toBeTruthy()
    })
  })

  // Step 5: runAgent
  describe("runAgent call", () => {
    it.each((["cli", "teams", "bluebubbles", "mcp", "inner"] as Channel[]).flatMap((channel) =>
      [true, false].map((visible) => ({ channel, visible })),
    ))("D006 forwards retained-history projection visibility $visible into the actual $channel orientation frame", async ({ channel, visible }) => {
      const raw = a003RetainedHistoryEnvelope()
      raw.events.push(
        a003Event(20, "system", "You are helpful."),
        a003Event(21, "assistant", "Current choices:\n1. Current\n2. Fresh"),
      )
      raw.projection = { ...raw.projection, eventIds: visible ? ["evt-000020", "evt-000021"] : ["evt-000020"], trimmed: true }
      const parsed = parseSessionEnvelope(raw)!
      const caps = makeCapabilities({ channel })
      const runAgent = vi.fn<InboundTurnInput["runAgent"]>(async () => ({ outcome: "settled" }))
      const input = makeInput({
        channel, capabilities: caps, runAgent,
        friendResolver: { resolve: vi.fn().mockResolvedValue({ friend: makeFriend(), channel: caps }) },
        messages: [{ role: "user", content: "number 2" }],
        continuityIngressTexts: ["number 2"],
        sessionLoader: { loadOrCreate: vi.fn().mockResolvedValue({
          messages: projectProviderMessages(parsed), sessionPath: "/tmp/test-session.json",
          events: parsed.events, structuredOutputs: parsed.structuredOutputs,
        }) },
      })
      await handleInboundTurn(input)
      expect(runAgent).toHaveBeenCalledOnce()
      const options = runAgent.mock.calls[0]![4]!
      expect(options.orientationFrame?.currentUserSpeech).toEqual(["number 2"])
      expect(options.orientationFrame?.latestStructuredOutput?.sourceEventId).toBe(visible ? "evt-000021" : undefined)
      expect(options.orientationFrame?.actionPolicy.mode).toBe(visible ? "correction_hold" : "normal")
      expect(options.toolContext?.orientationFrame).toBe(options.orientationFrame)
      expect(parsed.events).toEqual(raw.events)
    })

    it.each([["family", true], ["friend", false]] as const)("marks the correction hold advisory only for a %s speaker", async (trustLevel, advisory) => {
      const caps = makeCapabilities({ channel: "teams" })
      const runAgent = vi.fn<InboundTurnInput["runAgent"]>(async () => ({ outcome: "settled" }))
      const input = makeInput({
        channel: "teams", capabilities: caps, runAgent,
        friendResolver: { resolve: vi.fn().mockResolvedValue({ friend: makeFriend({ trustLevel }), channel: caps }) },
        messages: [{ role: "user", content: "no i want that fix done" }],
        continuityIngressTexts: ["no i want that fix done"],
      })
      await handleInboundTurn(input)
      const policy = runAgent.mock.calls[0]![4]!.orientationFrame!.actionPolicy
      expect(policy.mode).toBe("correction_hold")
      expect(policy.mode === "correction_hold" && policy.advisory === true).toBe(advisory)
    })

    it("calls runAgent with session messages, callbacks, channel, signal, options", async () => {
      const signal = new AbortController().signal
      const runAgentOpts: RunAgentOptions = { traceId: "test-trace" }
      const input = makeInput({
        signal,
        runAgentOptions: runAgentOpts,
      })

      await handleInboundTurn(input)

      expect(input.runAgent).toHaveBeenCalledTimes(1)
      const call = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      // call[0] = messages, call[1] = callbacks, call[2] = channel, call[3] = signal, call[4] = options
      expect(call[1]).toBe(input.callbacks)
      expect(call[2]).toBe("cli")
      expect(call[3]).toBe(signal)
      expect(call[4]).toMatchObject({ traceId: "test-trace" })
    })

    it("builds a generic orientation frame from session structured outputs when none is supplied", async () => {
      const input = makeInput({
        messages: [{ role: "user", content: "no, number 4 will be sorted" }] as ChatCompletionMessageParam[],
        continuityIngressTexts: ["no, number 4 will be sorted"],
        sessionLoader: {
          loadOrCreate: vi.fn().mockResolvedValue({
            messages: [{ role: "system", content: "You are helpful." }],
            sessionPath: "/tmp/test-session.json",
            structuredOutputs: [
              {
                schemaVersion: 1,
                id: "structured-evt-000010-1",
                kind: "ordered_list",
                sourceEventId: "evt-000010",
                recordedAt: "2026-05-19T16:12:41.000Z",
                heading: "Gaps:",
                items: [
                  { label: "1", text: "Norwick to Elmford" },
                  { label: "2", text: "Elmford to Lakeside" },
                  { label: "3", text: "Lakeside to Southgate" },
                  { label: "4", text: "Old Mill to QQS" },
                ],
              },
            ],
          }),
        },
      })

      await handleInboundTurn(input)

      const call = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = call[4] as RunAgentOptions
      expect(options.orientationFrame).toMatchObject({
        channel: "cli",
        currentUserSpeech: ["no, number 4 will be sorted"],
        signals: expect.arrayContaining(["structured_referent"]),
        actionPolicy: { mode: "correction_hold" },
        latestStructuredOutput: expect.objectContaining({
          id: "structured-evt-000010-1",
          items: expect.arrayContaining([{ label: "4", text: "Old Mill to QQS" }]),
        }),
      })
      expect(options.toolContext?.orientationFrame).toBe(options.orientationFrame)
    })

    it.each([
      "cli",
      "teams",
      "bluebubbles",
      "mcp",
      "voice",
      "inner",
      "mail",
    ] as Channel[])("builds the generic orientation frame for %s channel turns", async (channel) => {
      const caps = makeCapabilities({ channel })
      const context: ResolvedContext = { friend: makeFriend(), channel: caps }
      const input = makeInput({
        channel,
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        messages: [{ role: "user", content: "same, number 4 is fine" }] as ChatCompletionMessageParam[],
        continuityIngressTexts: ["same, number 4 is fine"],
        sessionLoader: {
          loadOrCreate: vi.fn().mockResolvedValue({
            messages: [{ role: "system", content: "You are helpful." }],
            sessionPath: "/tmp/test-session.json",
            structuredOutputs: [
              {
                schemaVersion: 1,
                id: "structured-evt-000021-1",
                kind: "ordered_list",
                sourceEventId: "evt-000021",
                recordedAt: "2026-05-19T16:12:41.000Z",
                heading: "Options:",
                items: [
                  { label: "1", text: "small patch" },
                  { label: "2", text: "medium patch" },
                  { label: "3", text: "risky rewrite" },
                  { label: "4", text: "defer to human judgement" },
                ],
              },
            ],
          }),
        },
      })

      await handleInboundTurn(input)

      const call = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = call[4] as RunAgentOptions
      expect(options.orientationFrame).toMatchObject({
        channel,
        currentUserSpeech: ["same, number 4 is fine"],
        signals: expect.arrayContaining(["structured_referent"]),
        actionPolicy: {
          mode: "correction_hold",
          blockedMutationKinds: expect.arrayContaining(["durable_state_write", "external_side_effect"]),
        },
        latestStructuredOutput: expect.objectContaining({
          id: "structured-evt-000021-1",
          items: expect.arrayContaining([{ label: "4", text: "defer to human judgement" }]),
        }),
      })
      expect(options.toolContext?.orientationFrame).toBe(options.orientationFrame)
    })

    it("preserves a richer sense-supplied orientation frame", async () => {
      const suppliedFrame: RunAgentOptions["orientationFrame"] = {
        schemaVersion: 1,
        channel: "bluebubbles",
        currentUserSpeech: ["same"],
        priorAssistantReferents: [],
        signals: ["terse_referent"],
        actionPolicy: {
          mode: "correction_hold",
          reason: "Current user speech appears referent-dependent; inspect orientation before mutating durable state.",
          blockedMutationKinds: ["durable_state_write"],
        },
        source: { kind: "bluebubbles", lane: "top_level" },
      }
      const input = makeInput({
        channel: "bluebubbles" as Channel,
        runAgentOptions: { orientationFrame: suppliedFrame },
      })

      await handleInboundTurn(input)

      const call = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = call[4] as RunAgentOptions
      expect(options.orientationFrame).toBe(suppliedFrame)
      expect(options.toolContext?.orientationFrame).toBe(suppliedFrame)
    })

    it("makes a sense-supplied correction hold advisory for a family speaker", async () => {
      // BlueBubbles builds its own frame, so a family speaker's "123456 - go!" used to get a blocking hold.
      const suppliedFrame: RunAgentOptions["orientationFrame"] = {
        schemaVersion: 1,
        channel: "bluebubbles",
        currentUserSpeech: ["123456 - go!"],
        priorAssistantReferents: [],
        signals: ["structured_referent"],
        actionPolicy: {
          mode: "correction_hold",
          reason: "Current user speech appears to correct or revise prior understanding; inspect orientation before mutating durable state.",
          blockedMutationKinds: ["durable_state_write", "external_side_effect"],
        },
        source: { kind: "bluebubbles", lane: "top_level" },
      }
      const input = makeInput({
        channel: "bluebubbles" as Channel,
        runAgentOptions: { orientationFrame: suppliedFrame },
        friendResolver: { resolve: vi.fn().mockResolvedValue({ friend: makeFriend({ trustLevel: "family" }), channel: makeCapabilities() }) },
      })

      await handleInboundTurn(input)

      const options = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0][4] as RunAgentOptions
      expect(options.orientationFrame?.actionPolicy).toMatchObject({ mode: "correction_hold", advisory: true })
      expect(options.orientationFrame?.currentUserSpeech).toEqual(["123456 - go!"])
      expect(options.toolContext?.orientationFrame).toBe(options.orientationFrame)
    })

    it("returns usage data from runAgent", async () => {
      const input = makeInput({
        runAgent: vi.fn().mockResolvedValue({ usage: usageData }),
      })

      const result = await handleInboundTurn(input)

      expect(result.usage).toEqual(usageData)
    })
  })

  // Step 6: postTurn
  describe("postTurn", () => {
    /** Node's own `fs` object, which `fs` and `node:fs` ESM imports both read from after `syncBuiltinESMExports`. */
    const nodeFs = createRequire(__filename)("fs") as typeof fs
    const realFsyncSync = nodeFs.fsyncSync
    /** Checkpoint helper calls whose `finally` has not run yet; a Vitest timeout leaves one running into later cases. */
    let unsettledCheckpointHelpers = 0

    /**
     * Where one checkpoint helper call spends its time: fixed phase labels with elapsed ms, each with the running
     * count and total ms of `fsyncSync` calls. It records no paths, payloads or error text, and adds no syscall: the
     * wrapper times the real call and returns its result or throws its error. The ESM namespace cannot be spied on,
     * and a `vi.mock` would be hoisted over the whole file, so it swaps `fsyncSync` on Node's own `fs` object and
     * syncs the ESM bindings, which reaches `fs` and `node:fs` importers alike, only while this helper runs. It
     * wraps only the real function, never another test's double, and `dispose` puts that function back.
     * `overlapped` says an earlier case's helper was still running, so its fsync calls may be counted here too.
     */
    function checkpointDiagnostics() {
      const began = performance.now()
      const phases: string[] = []
      const overlapped = unsettledCheckpointHelpers > 0
      let fsyncCalls = 0
      let fsyncMs = 0
      let restore: (() => void) | null = null
      if (!vi.isMockFunction(nodeFs.fsyncSync) && nodeFs.fsyncSync === realFsyncSync) {
        nodeFs.fsyncSync = ((fd: number) => {
          const started = performance.now()
          try {
            return realFsyncSync(fd)
          } finally {
            fsyncCalls += 1
            fsyncMs += performance.now() - started
          }
        }) as typeof fs.fsyncSync
        syncBuiltinESMExports()
        restore = () => { nodeFs.fsyncSync = realFsyncSync; syncBuiltinESMExports() }
      }
      const instrumented = restore !== null
      return {
        mark: (label: string) => {
          phases.push(`${label}@${Math.round(performance.now() - began)}ms fsync=${fsyncCalls}/${Math.round(fsyncMs)}ms`)
        },
        report: () => [
          `checkpoint helper timeline (snapshot when reported): ${phases.join(", ") || "none"}`,
          instrumented ? `fsync total ${fsyncCalls} calls, ${Math.round(fsyncMs)}ms` : "fsync not instrumented: fsyncSync was already replaced",
          `overlapped an unsettled earlier case: ${overlapped ? "yes" : "no"}`,
        ].join("; "),
        fsyncCalls: () => fsyncCalls,
        dispose: () => { restore?.(); restore = null },
      }
    }

    async function recordCheckpointWithStaleObligation(options: {
      outcome?: RunAgentOutcome
      throwError?: Error
      messages: ChatCompletionMessageParam[]
      continuityIngressTexts?: string[]
      orientationFrame?: RunAgentOptions["orientationFrame"]
      includeSecondObligation?: boolean
      habitTurn?: boolean
      priorAsk?: string
    }) {
      const diagnostics = checkpointDiagnostics()
      // A timed-out case never reaches this helper's `finally`, so the test's own hooks report and restore too.
      onTestFailed(() => { process.stderr.write(`${diagnostics.report()}\n`) })
      onTestFinished(() => diagnostics.dispose())
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-current-ask-authority-"))
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      unsettledCheckpointHelpers += 1
      try {
        const {
          advanceObligation,
          createObligation,
          readObligation,
        } = await import("../../arc/obligations")
        const { recordFlightRecorderEvent, readFlightRecorderResume } = await import("../../arc/flight-recorder")
        const created = createObligation(agentRoot, {
          origin: { friendId: "friend-1", channel: "cli", key: "checkpoint-authority" },
          content: "continue the stale deployment obligation",
        })
        advanceObligation(agentRoot, created.id, {
          currentArtifact: "stale-deployment.md",
          nextAction: "resume the stale deployment",
        })
        const staleObligations = [readObligation(agentRoot, created.id)!]
        if (options.includeSecondObligation) {
          const second = createObligation(agentRoot, {
            origin: { friendId: "friend-2", channel: "teams", key: "second-obligation" },
            content: "preserve the second stale obligation",
          })
          advanceObligation(agentRoot, second.id, {
            status: "investigating",
            currentArtifact: "second-obligation.md",
            nextAction: "resume the second stale obligation",
          })
          staleObligations.push(readObligation(agentRoot, second.id)!)
        }
        recordFlightRecorderEvent(agentRoot, {
          kind: "claim_recorded",
          summary: "preserve a synthetic recovery reference",
          recentClaimIds: ["claim-current-ask-authority"],
          unverifiedClaimIds: ["claim-current-ask-authority"],
        })
        if (options.priorAsk) {
          recordFlightRecorderEvent(agentRoot, {
            kind: "post_turn_persisted",
            summary: "an earlier turn finished its ask",
            currentAsk: options.priorAsk,
            currentAskHandled: true,
          })
        }
        mockBuildTurnContext.mockResolvedValue({
          ...defaultTurnContext(),
          pendingObligations: staleObligations,
        })
        diagnostics.mark("setup done")
        const postTurn = vi.fn(() => { diagnostics.mark("postTurn called") })
        const thrown = options.throwError
        const input = makeInput({
          messages: options.messages,
          continuityIngressTexts: options.continuityIngressTexts,
          sessionKey: "checkpoint-authority",
          sessionLoader: {
            loadOrCreate: vi.fn().mockResolvedValue({
              messages: [{ role: "system", content: "You are helpful." }],
              sessionPath: path.join(agentRoot, "state", "sessions", "friend-1", "cli", "checkpoint-authority.json"),
              state: { mustResolveBeforeHandoff: true },
            }),
          },
          runAgentOptions: options.orientationFrame || options.habitTurn
            ? {
                ...(options.orientationFrame ? { orientationFrame: options.orientationFrame } : {}),
                ...(options.habitTurn ? { toolContext: { habitSession: {} } as any } : {}),
              }
            : undefined,
          runAgent: vi.fn(async () => {
            diagnostics.mark("runAgent called")
            if (thrown) throw thrown
            return { usage: usageData, outcome: options.outcome! }
          }),
          postTurn,
        })

        let caught: unknown
        diagnostics.mark("turn started")
        try {
          await handleInboundTurn(input)
        } catch (error) {
          caught = error
        }
        diagnostics.mark("turn returned")

        const latestEvent = fs.readdirSync(path.join(agentRoot, "arc", "flight-recorder", "events"))
          .sort()
          .flatMap((fileName) => fs.readFileSync(path.join(agentRoot, "arc", "flight-recorder", "events", fileName), "utf-8")
            .trim()
            .split("\n")
            .filter(Boolean)
            .map((line) => JSON.parse(line)))
          .at(-1)
        const resume = readFlightRecorderResume(agentRoot)
        diagnostics.mark("checkpoint read")
        return {
          caught,
          latestEvent,
          obligationId: created.id,
          obligationIds: staleObligations.map((obligation) => obligation.id),
          postTurn,
          resume,
          diagnostics,
        }
      } finally {
        unsettledCheckpointHelpers -= 1
        diagnostics.dispose()
        agentRootSpy.mockRestore()
        agentNameSpy.mockRestore()
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    }

    describe("checkpoint helper diagnostics", () => {
      it("passes every fsync through to the real call, counts it, and restores fs.fsyncSync", () => {
        const real = fs.fsyncSync
        const diagnostics = checkpointDiagnostics()
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-fsync-diagnostics-"))
        try {
          expect(fs.fsyncSync).not.toBe(real)
          // A descriptor in range but not open: only the real system call answers EBADF, so this proves call-through.
          let code: unknown
          try { fs.fsyncSync(2_147_483_000) } catch (error) { code = (error as NodeJS.ErrnoException).code }
          expect(code).toBe("EBADF")
          const fd = fs.openSync(path.join(dir, "flushed"), "w")
          try { expect(fs.fsyncSync(fd)).toBeUndefined() } finally { fs.closeSync(fd) }
          expect(diagnostics.fsyncCalls()).toBe(2)
        } finally {
          diagnostics.dispose()
          fs.rmSync(dir, { recursive: true, force: true })
        }
        expect(fs.fsyncSync).toBe(real)
        diagnostics.dispose()
        expect(fs.fsyncSync).toBe(real)
      })

      it("sees the checkpoint's own flushes, stays quiet when the turn passes, and restores fs.fsyncSync after a thrown turn", async () => {
        const real = fs.fsyncSync
        const stderr = vi.spyOn(process.stderr, "write")
        try {
          const passed = await recordCheckpointWithStaleObligation({
            outcome: "settled",
            messages: [{ role: "user", content: "handle the current synthetic request" }],
          })
          expect(fs.fsyncSync).toBe(real)
          expect(passed.diagnostics.fsyncCalls()).toBeGreaterThan(0)
          expect(passed.diagnostics.report()).toMatch(new RegExp(
            "^checkpoint helper timeline \\(snapshot when reported\\): setup done@\\d+ms fsync=\\d+/\\d+ms, "
            + "turn started@.*runAgent called@.*postTurn called@.*turn returned@.*checkpoint read@\\d+ms fsync=\\d+/\\d+ms; "
            + "fsync total \\d+ calls, \\d+ms; overlapped an unsettled earlier case: no$",
          ))
          const thrown = await recordCheckpointWithStaleObligation({
            throwError: new Error("synthetic runAgent failure"),
            messages: [{ role: "user", content: "handle the current synthetic request" }],
          })
          expect(thrown.caught).toBeInstanceOf(Error)
          expect(fs.fsyncSync).toBe(real)
          expect(stderr.mock.calls.some(([text]) => String(text).includes("checkpoint helper timeline"))).toBe(false)
        } finally {
          stderr.mockRestore()
        }
      })

      it("leaves an fsync double someone else installed in place", () => {
        const other = vi.fn(realFsyncSync)
        nodeFs.fsyncSync = other as typeof fs.fsyncSync
        syncBuiltinESMExports()
        try {
          const diagnostics = checkpointDiagnostics()
          expect(fs.fsyncSync).toBe(other)
          expect(diagnostics.report()).toContain("fsync not instrumented: fsyncSync was already replaced")
          diagnostics.dispose()
          expect(fs.fsyncSync).toBe(other)
        } finally {
          nodeFs.fsyncSync = realFsyncSync
          syncBuiltinESMExports()
        }
        expect(fs.fsyncSync).toBe(realFsyncSync)
      })
    })

    it("calls postTurn after runAgent with messages and session path and usage", async () => {
      const input = makeInput()

      await handleInboundTurn(input)

      expect(input.postTurn).toHaveBeenCalledTimes(1)
      const call = (input.postTurn as ReturnType<typeof vi.fn>).mock.calls[0]
      // call[0] = messages array, call[1] = session path, call[2] = usage
      expect(Array.isArray(call[0])).toBe(true)
      expect(typeof call[1]).toBe("string")
      expect(call[2]).toEqual(usageData)
    })

    it("calls postTurn AFTER runAgent (ordering)", async () => {
      const callOrder: string[] = []
      const input = makeInput({
        runAgent: vi.fn().mockImplementation(async () => {
          callOrder.push("runAgent")
          return { usage: usageData }
        }),
        postTurn: vi.fn().mockImplementation(() => {
          callOrder.push("postTurn")
        }),
      })

      await handleInboundTurn(input)

      expect(callOrder).toEqual(["runAgent", "postTurn"])
    })

    it("awaits async postTurn before accumulating tokens or resolving the turn", async () => {
      const callOrder: string[] = []
      let resolvePostTurn!: () => void
      const input = makeInput({
        postTurn: vi.fn().mockImplementation(() => new Promise<void>((resolve) => {
          callOrder.push("postTurn-start")
          resolvePostTurn = () => {
            callOrder.push("postTurn-resolve")
            resolve()
          }
        })),
        accumulateFriendTokens: vi.fn().mockImplementation(async () => {
          callOrder.push("accumulateFriendTokens")
        }),
      })

      const turn = handleInboundTurn(input)
      await new Promise((resolve) => setImmediate(resolve))

      expect(input.postTurn).toHaveBeenCalledTimes(1)
      expect(input.accumulateFriendTokens).not.toHaveBeenCalled()
      expect(callOrder).toEqual(["postTurn-start"])

      resolvePostTurn()
      await turn

      expect(input.accumulateFriendTokens).toHaveBeenCalledTimes(1)
      expect(callOrder).toEqual(["postTurn-start", "postTurn-resolve", "accumulateFriendTokens"])
    })

    it("records a post-turn flight recorder checkpoint for normal persisted turns", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-flight-recorder-"))
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      try {
        const { createReturnObligation } = await import("../../arc/obligations")
        createReturnObligation("slugger", {
          id: "return-1",
          origin: { friendId: "friend-1", channel: "cli", key: "arc-test" },
          status: "running",
          delegatedContent: "finish the private check",
          createdAt: Date.now(),
        })
        const input = makeInput({
          messages: [{ role: "user", content: "finish the harness visibility layer" }],
          continuityIngressTexts: ["finish the harness visibility layer"],
          sessionKey: "arc-test",
          sessionLoader: {
            loadOrCreate: vi.fn().mockResolvedValue({
              messages: [{ role: "system", content: "You are helpful." }],
              sessionPath: path.join(agentRoot, "state", "sessions", "friend-1", "cli", "arc-test.json"),
              state: { mustResolveBeforeHandoff: true },
            }),
          },
          runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "observed" }),
        })

        await handleInboundTurn(input)

        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        const resume = readFlightRecorderResume(agentRoot)
        expect(resume.canContinue).toBe(true)
        expect(resume.currentAsk.value).toBe("finish the harness visibility layer")
        expect(resume.nextSafeAction.value).toContain("continue the current held work")
        expect(resume.lastSafeCheckpoint.sessionRef).toBe("friend-1/cli/arc-test")
        expect(resume.activeReturnObligationIds).toEqual(["return-1"])
      } finally {
        agentRootSpy.mockRestore()
        agentNameSpy.mockRestore()
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it.each([
      ["settled" as const, null],
      ["blocked" as const, "agent reported a blocker in this turn"],
      ["superseded" as const, null],
      ["aborted" as const, "turn aborted before a safe continuation was reached"],
      ["errored" as const, "turn errored before a safe continuation was reached"],
      ["observed" as const, null],
      ["rested" as const, null],
    ])("records current utterance instead of stale obligation for %s", async (outcome, expectedBlocker) => {
      const checkpoint = await recordCheckpointWithStaleObligation({
        outcome,
        messages: [{ role: "user", content: "handle the current synthetic request" }],
        continuityIngressTexts: undefined,
      })

      expect(checkpoint.caught).toBeUndefined()
      expect(checkpoint.resume.currentAsk.value).toBe("handle the current synthetic request")
      expect(checkpoint.resume.activeObligationIds).toContain(checkpoint.obligationId)
      expect(checkpoint.resume.nextSafeAction.value).toBe("resume the stale deployment")
      expect(checkpoint.resume.recentClaimIds).toContain("claim-current-ask-authority")
      expect(checkpoint.resume.unverifiedClaimIds).toContain("claim-current-ask-authority")
      expect(checkpoint.resume.lastSafeCheckpoint.sessionRef).toBe("friend-1/cli/checkpoint-authority")
      if (expectedBlocker) {
        expect(checkpoint.resume.blockedBecause).toContain(expectedBlocker)
      } else {
        expect(checkpoint.resume.blockedBecause).toEqual([])
      }
      // A turn that replied, chose not to, or rested finished its ask: Arc keeps it only as handled history.
      const handled = outcome === "settled" || outcome === "observed" || outcome === "rested"
      expect(checkpoint.resume.currentAsk.handledAt).toBe(handled ? checkpoint.latestEvent.recordedAt : undefined)
      const savedState = checkpoint.postTurn.mock.calls[0]?.[4]
      const clearsContinuation = outcome === "settled"
        || outcome === "blocked"
        || outcome === "superseded"
        || outcome === "observed"
      expect(savedState?.mustResolveBeforeHandoff).toBe(clearsContinuation ? undefined : true)
    })

    it("keeps a delivered ask handled across a later habit turn instead of reviving it as current", async () => {
      // Incident 2026-12-05: an inbox ask (deliver a Ready to Ari) was sent and the turn rested, but the next
      // heartbeat saw it as "current ask" and sent the Ready again.
      const deliveredAsk = "deliver this Ready to Ari: \"Ready: Gatefold build 103\""
      const checkpoint = await recordCheckpointWithStaleObligation({
        outcome: "rested",
        habitTurn: true,
        priorAsk: deliveredAsk,
        messages: [{ role: "user", content: `## Arc resume\ncurrent ask: ${deliveredAsk}\n\nheartbeat body` }],
        continuityIngressTexts: undefined,
      })

      expect(checkpoint.caught).toBeUndefined()
      expect(checkpoint.latestEvent).not.toHaveProperty("currentAsk")
      expect(checkpoint.resume.currentAsk.value).toBe(deliveredAsk)
      expect(checkpoint.resume.currentAsk.handledAt).toEqual(expect.any(String))
      const { formatFlightRecorderResume } = await import("../../arc/flight-recorder")
      const rendered = formatFlightRecorderResume(checkpoint.resume)
      expect(rendered).not.toContain("current ask:")
      expect(rendered).toContain("don't do it again")
    })

    it("uses the canonical current reaction description instead of stale obligation text", async () => {
      const reactionDescription = 'questioned your message: "synthetic status"'
      const checkpoint = await recordCheckpointWithStaleObligation({
        outcome: "observed",
        messages: [{ role: "user", content: reactionDescription }],
        continuityIngressTexts: [],
        orientationFrame: {
          schemaVersion: 1,
          channel: "bluebubbles",
          speechKind: "reaction",
          currentUserSpeech: [reactionDescription],
          priorAssistantReferents: [],
          signals: [],
          actionPolicy: { mode: "normal" },
        },
      })

      expect(checkpoint.caught).toBeUndefined()
      expect(checkpoint.resume.currentAsk.value).toBe(reactionDescription)
      expect(checkpoint.resume.activeObligationIds).toContain(checkpoint.obligationId)
      expect(checkpoint.resume.nextSafeAction.value).toBe("resume the stale deployment")
    })

    it("records null currentAsk when there is no current utterance or reaction", async () => {
      const checkpoint = await recordCheckpointWithStaleObligation({
        outcome: "rested",
        messages: [],
        continuityIngressTexts: [],
      })

      expect(checkpoint.caught).toBeUndefined()
      expect(checkpoint.resume.currentAsk.value).toBeNull()
      expect(checkpoint.resume.activeObligationIds).toContain(checkpoint.obligationId)
      expect(checkpoint.resume.nextSafeAction.value).toBe("resume the stale deployment")
    })

    it("keeps multiple obligation IDs separate from the current utterance", async () => {
      const checkpoint = await recordCheckpointWithStaleObligation({
        outcome: "settled",
        messages: [{ role: "user", content: "handle this new request without losing older work" }],
        continuityIngressTexts: undefined,
        includeSecondObligation: true,
      })

      expect(checkpoint.caught).toBeUndefined()
      expect(checkpoint.resume.currentAsk.value).toBe("handle this new request without losing older work")
      expect(checkpoint.resume.activeObligationIds).toEqual(expect.arrayContaining(checkpoint.obligationIds))
      expect(checkpoint.resume.activeObligationIds).toHaveLength(2)
      expect(checkpoint.resume.nextSafeAction.value).toBe("resume the second stale obligation")
    })

    it("records the current utterance and recovery state when runAgent throws before an outcome", async () => {
      const thrown = new Error("provider threw before returning an outcome")
      const checkpoint = await recordCheckpointWithStaleObligation({
        throwError: thrown,
        messages: [{ role: "user", content: "preserve this current request through the throw" }],
        continuityIngressTexts: undefined,
      })

      expect(checkpoint.caught).toBe(thrown)
      expect(checkpoint.postTurn).not.toHaveBeenCalled()
      expect(checkpoint.resume.currentAsk.value).toBe("preserve this current request through the throw")
      expect(checkpoint.resume.activeObligationIds).toContain(checkpoint.obligationId)
      expect(checkpoint.resume.nextSafeAction.value).toBe("resume the stale deployment")
      expect(checkpoint.resume.blockedBecause).toContain("turn errored before a safe continuation was reached")
      expect(checkpoint.resume.recentClaimIds).toContain("claim-current-ask-authority")
      expect(checkpoint.latestEvent).toMatchObject({
        kind: "blocker_detected",
        summary: "runAgent threw before session persistence for cli/checkpoint-authority",
        meta: expect.objectContaining({
          outcome: "errored",
          sessionPersisted: false,
        }),
      })
    })

    it.each([
      [new Error("checkpoint write unavailable"), "checkpoint write unavailable"],
      ["checkpoint write unavailable as a string", "checkpoint write unavailable as a string"],
    ])("preserves the original thrown turn when checkpointing also fails", async (checkpointFailure, expectedReason) => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-thrown-checkpoint-error-"))
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      const recordSpy = vi.spyOn(flightRecorderModule, "recordFlightRecorderEvent")
        .mockImplementationOnce(() => { throw checkpointFailure })
      const turnFailure = new Error("original provider throw")
      const input = makeInput({
        messages: [{ role: "user", content: "retain the current request" }],
        continuityIngressTexts: undefined,
        runAgent: vi.fn().mockRejectedValue(turnFailure),
      })

      try {
        await expect(handleInboundTurn(input)).rejects.toBe(turnFailure)
        expect(input.postTurn).not.toHaveBeenCalled()
        expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
          level: "warn",
          component: "senses",
          event: "senses.flight_recorder_checkpoint_error",
          message: "failed to record thrown-turn flight recorder checkpoint",
          meta: { error: expectedReason },
        }))
      } finally {
        recordSpy.mockRestore()
        agentRootSpy.mockRestore()
        agentNameSpy.mockRestore()
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it("refreshes context-loss Sentinel after normal post-turn checkpointing", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-sentinel-post-turn-"))
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      let sentinelObservedResume: { currentAsk: string | null; sessionRef: string | null } | null = null
      mockRefreshContextLossSentinel.mockImplementation(async (_agentName: string, root: string) => {
        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        const resume = readFlightRecorderResume(root)
        sentinelObservedResume = {
          currentAsk: resume.currentAsk.value,
          sessionRef: resume.lastSafeCheckpoint.sessionRef,
        }
      })
      try {
        const input = makeInput({
          messages: [{ role: "user", content: "refresh Sentinel after checkpoint" }],
          continuityIngressTexts: ["refresh Sentinel after checkpoint"],
          sessionKey: "sentinel-test",
          sessionLoader: {
            loadOrCreate: vi.fn().mockResolvedValue({
              messages: [{ role: "system", content: "You are helpful." }],
              sessionPath: path.join(agentRoot, "state", "sessions", "friend-1", "cli", "sentinel-test.json"),
            }),
          },
          runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" }),
        })

        await handleInboundTurn(input)

        expect(mockRefreshContextLossSentinel).toHaveBeenCalledWith("slugger", agentRoot, expect.objectContaining({
          trigger: "post_turn",
        }))
        expect(sentinelObservedResume).toEqual({
          currentAsk: "refresh Sentinel after checkpoint",
          sessionRef: "friend-1/cli/sentinel-test",
        })
      } finally {
        agentNameSpy.mockRestore()
        agentRootSpy.mockRestore()
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it("keeps persisted post-turn state when context-loss Sentinel refresh throws", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-sentinel-post-turn-error-"))
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      mockRefreshContextLossSentinel.mockRejectedValue(new Error("sentinel unavailable"))
      try {
        const input = makeInput({
          messages: [{ role: "user", content: "persist before sentinel failure" }],
          continuityIngressTexts: ["persist before sentinel failure"],
          sessionKey: "sentinel-error-test",
          sessionLoader: {
            loadOrCreate: vi.fn().mockResolvedValue({
              messages: [{ role: "system", content: "You are helpful." }],
              sessionPath: path.join(agentRoot, "state", "sessions", "friend-1", "cli", "sentinel-error-test.json"),
            }),
          },
          runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" }),
        })

        const result = await handleInboundTurn(input)

        expect(result.turnOutcome).toBe("settled")
        expect(input.postTurn).toHaveBeenCalledTimes(1)
        expect(input.accumulateFriendTokens).toHaveBeenCalledWith(input.friendStore, "friend-1", usageData)
        expect(mockRefreshContextLossSentinel).toHaveBeenCalledWith("slugger", agentRoot, expect.objectContaining({
          trigger: "post_turn",
        }))
        expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
          level: "warn",
          component: "senses",
          event: "senses.context_loss_sentinel_refresh_error",
          meta: expect.objectContaining({
            agentName: "slugger",
            trigger: "post_turn",
            error: "sentinel unavailable",
          }),
        }))
        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        expect(readFlightRecorderResume(agentRoot).currentAsk.value).toBe("persist before sentinel failure")
      } finally {
        agentNameSpy.mockRestore()
        agentRootSpy.mockRestore()
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it("records post-turn Arc work created during the agent run", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-flight-recorder-post-turn-"))
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      const created = {
        obligationId: "",
        returnObligationId: "return-post-turn",
        packetId: "",
        evolutionCaseId: "",
      }
      try {
        const input = makeInput({
          messages: [{ role: "user", content: "keep durable track of new work" }],
          continuityIngressTexts: ["keep durable track of new work"],
          runAgent: vi.fn().mockImplementation(async () => {
            const { createObligation, createReturnObligation } = await import("../../arc/obligations")
            const { createPonderPacket } = await import("../../arc/packets")
            const { createEvolutionCase } = await import("../../arc/evolution")
            const { recordFlightRecorderEvent } = await import("../../arc/flight-recorder")
            const obligation = createObligation(agentRoot, {
              origin: { friendId: "friend-1", channel: "cli", key: "session" },
              content: "new durable obligation from this turn",
            })
            createReturnObligation("slugger", {
              id: created.returnObligationId,
              origin: { friendId: "friend-1", channel: "cli", key: "session" },
              status: "queued",
              delegatedContent: "return the new private result",
              createdAt: Date.now(),
            })
            const packet = createPonderPacket(agentRoot, {
              kind: "reflection",
              objective: "preserve new post-turn packet",
              summary: "packet created during the runAgent phase",
              successCriteria: ["post-turn recorder names this packet"],
              payload: {},
            })
            const evolutionCase = createEvolutionCase(agentRoot, {
              title: "Preserve post-turn evolution case",
              problemStatement: "An evolution case created during tools must survive context loss.",
              desiredBehavior: "The flight recorder latest state lists the new case.",
              origin: { kind: "runtime", label: "test", locator: "test://post-turn" },
            })
            recordFlightRecorderEvent(agentRoot, {
              kind: "claim_recorded",
              summary: "claim created during the runAgent phase",
              recentClaimIds: ["claim-post-turn"],
              unverifiedClaimIds: ["claim-post-turn"],
            })
            created.obligationId = obligation.id
            created.packetId = packet.id
            created.evolutionCaseId = evolutionCase.id
            return { usage: usageData, outcome: "observed" }
          }),
        })

        await handleInboundTurn(input)

        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        const resume = readFlightRecorderResume(agentRoot)
        expect(resume.activeObligationIds).toContain(created.obligationId)
        expect(resume.activeReturnObligationIds).toContain(created.returnObligationId)
        expect(resume.activePacketIds).toContain(created.packetId)
        expect(resume.openEvolutionCaseIds).toContain(created.evolutionCaseId)
        expect(resume.recentClaimIds).toContain("claim-post-turn")
        expect(resume.unverifiedClaimIds).toContain("claim-post-turn")
      } finally {
        agentRootSpy.mockRestore()
        agentNameSpy.mockRestore()
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })

    it.each([
      ["blocked" as const, "agent reported a blocker in this turn"],
      ["aborted" as const, "turn aborted before a safe continuation was reached"],
    ])("records %s outcomes as blocked flight-recorder checkpoints", async (outcome, expectedBlocker) => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), `pipeline-flight-recorder-${outcome}-`))
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      try {
        const input = makeInput({
          messages: [{ role: "user", content: "try the risky continuation" }],
          continuityIngressTexts: ["try the risky continuation"],
          runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome }),
        })

        await handleInboundTurn(input)

        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        const resume = readFlightRecorderResume(agentRoot)
        expect(resume.canContinue).toBe(false)
        expect(resume.blockedBecause).toContain(expectedBlocker)
      } finally {
        agentRootSpy.mockRestore()
        agentNameSpy.mockRestore()
        fs.rmSync(agentRoot, { recursive: true, force: true })
      }
    })
  })

  // Step 7: token accumulation
  describe("token accumulation", () => {
    it("accumulates friend tokens after postTurn", async () => {
      const friend = makeFriend({ id: "friend-42" })
      const caps = makeCapabilities()
      const context: ResolvedContext = { friend, channel: caps }
      const store = makeStore(friend)
      const input = makeInput({
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: store,
      })

      await handleInboundTurn(input)

      expect(input.accumulateFriendTokens).toHaveBeenCalledTimes(1)
      expect(input.accumulateFriendTokens).toHaveBeenCalledWith(store, "friend-42", usageData)
    })

    it("does NOT accumulate tokens when gate rejects", async () => {
      const input = makeInput({
        enforceTrustGate: vi.fn().mockReturnValue({
          allowed: false,
          reason: "stranger_silent_drop",
        } as TrustGateResult),
      })

      await handleInboundTurn(input)

      expect(input.accumulateFriendTokens).not.toHaveBeenCalled()
    })

    it("accumulates tokens AFTER postTurn (ordering)", async () => {
      const callOrder: string[] = []
      const input = makeInput({
        postTurn: vi.fn().mockImplementation(() => {
          callOrder.push("postTurn")
        }),
        accumulateFriendTokens: vi.fn().mockImplementation(async () => {
          callOrder.push("accumulateFriendTokens")
        }),
      })

      await handleInboundTurn(input)

      expect(callOrder).toEqual(["postTurn", "accumulateFriendTokens"])
    })
  })

  // Full pipeline scenarios
  describe("full pipeline - CLI (local)", () => {
    it("runs full pipeline: resolve -> gate allows -> session -> drain -> runAgent -> postTurn -> tokens", async () => {
      const callOrder: string[] = []
      const friend = makeFriend({ trustLevel: "family" })
      const caps = makeCapabilities({ channel: "cli", senseType: "local" })
      const context: ResolvedContext = { friend, channel: caps }
      const store = makeStore(friend)

      const input = makeInput({
        channel: "cli",
        capabilities: caps,
        friendResolver: {
          resolve: vi.fn().mockImplementation(async () => {
            callOrder.push("resolve")
            return context
          }),
        },
        friendStore: store,
        enforceTrustGate: vi.fn().mockImplementation(() => {
          callOrder.push("gate")
          return { allowed: true }
        }),
        sessionLoader: {
          loadOrCreate: vi.fn().mockImplementation(async () => {
            callOrder.push("session")
            return {
              messages: [{ role: "system", content: "system" }],
              sessionPath: "/tmp/sess.json",
            }
          }),
        },
        drainPending: vi.fn().mockImplementation(() => {
          callOrder.push("drain")
          return []
        }),
        runAgent: vi.fn().mockImplementation(async () => {
          callOrder.push("runAgent")
          return { usage: usageData }
        }),
        postTurn: vi.fn().mockImplementation(() => {
          callOrder.push("postTurn")
        }),
        accumulateFriendTokens: vi.fn().mockImplementation(async () => {
          callOrder.push("tokens")
        }),
      })

      const result = await handleInboundTurn(input)

      expect(callOrder).toEqual(["resolve", "gate", "session", "drain", "runAgent", "postTurn", "tokens"])
      expect(result.usage).toEqual(usageData)
      expect(result.gateResult).toEqual({ allowed: true })
    })
  })

  describe("full pipeline - open sense with family (gate allows)", () => {
    it("runs full pipeline when family member on open sense", async () => {
      const friend = makeFriend({ trustLevel: "family" })
      const caps = makeCapabilities({ channel: "bluebubbles", senseType: "open" })
      const context: ResolvedContext = { friend, channel: caps }
      const store = makeStore(friend)

      const input = makeInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: store,
        enforceTrustGate: vi.fn().mockReturnValue({ allowed: true }),
      })

      const result = await handleInboundTurn(input)

      expect(input.runAgent).toHaveBeenCalledTimes(1)
      expect(input.postTurn).toHaveBeenCalledTimes(1)
      expect(input.accumulateFriendTokens).toHaveBeenCalledTimes(1)
      expect(result.gateResult).toEqual({ allowed: true })
      expect(result.usage).toEqual(usageData)
    })
  })

  describe("full pipeline - open sense with stranger (gate rejects)", () => {
    it("stops at gate rejection, no runAgent/postTurn/tokens", async () => {
      const friend = makeFriend({ trustLevel: "stranger" })
      const caps = makeCapabilities({ channel: "bluebubbles", senseType: "open" })
      const context: ResolvedContext = { friend, channel: caps }

      const gateResult: TrustGateResult = {
        allowed: false,
        reason: "stranger_first_reply",
        autoReply: "I don't talk to strangers",
      }

      const input = makeInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        enforceTrustGate: vi.fn().mockReturnValue(gateResult),
      })

      const result = await handleInboundTurn(input)

      expect(result.gateResult).toEqual(gateResult)
      expect(result.usage).toBeUndefined()
      expect(input.sessionLoader.loadOrCreate).not.toHaveBeenCalled()
      expect(input.drainPending).not.toHaveBeenCalled()
      expect(input.runAgent).not.toHaveBeenCalled()
      expect(input.postTurn).not.toHaveBeenCalled()
      expect(input.accumulateFriendTokens).not.toHaveBeenCalled()
    })
  })

  // Result structure
  describe("result structure", () => {
    it("returns resolvedContext in result", async () => {
      const friend = makeFriend({ name: "TestFriend" })
      const caps = makeCapabilities()
      const context: ResolvedContext = { friend, channel: caps }
      const input = makeInput({
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
      })

      const result = await handleInboundTurn(input)

      expect(result.resolvedContext).toBe(context)
    })

    it("returns sessionPath in result when pipeline completes", async () => {
      const input = makeInput({
        sessionLoader: {
          loadOrCreate: vi.fn().mockResolvedValue({
            messages: [{ role: "system", content: "sys" }],
            sessionPath: "/tmp/my-session.json",
          }),
        },
      })

      const result = await handleInboundTurn(input)

      expect(result.sessionPath).toBe("/tmp/my-session.json")
    })

    it("returns undefined sessionPath when gate rejects", async () => {
      const input = makeInput({
        enforceTrustGate: vi.fn().mockReturnValue({
          allowed: false,
          reason: "stranger_silent_drop",
        } as TrustGateResult),
      })

      const result = await handleInboundTurn(input)

      expect(result.sessionPath).toBeUndefined()
    })
  })

  // Trust gate input parameters
  describe("trust gate input passthrough", () => {
    it("passes isGroupChat, groupHasFamilyMember, hasExistingGroupWithFamily to gate", async () => {
      const friend = makeFriend({ trustLevel: "acquaintance" })
      const caps = makeCapabilities({ channel: "bluebubbles", senseType: "open" })
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        isGroupChat: true,
        groupHasFamilyMember: true,
        hasExistingGroupWithFamily: false,
        enforceTrustGate: vi.fn().mockReturnValue({ allowed: true }),
      })

      await handleInboundTurn(input)

      const gateCall = (input.enforceTrustGate as ReturnType<typeof vi.fn>).mock.calls[0][0] as TrustGateInput
      expect(gateCall.isGroupChat).toBe(true)
      expect(gateCall.groupHasFamilyMember).toBe(true)
      expect(gateCall.hasExistingGroupWithFamily).toBe(false)
    })

    it("passes provider and externalId to gate when provided", async () => {
      const friend = makeFriend()
      const caps = makeCapabilities({ channel: "teams", senseType: "closed" })
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeInput({
        channel: "teams",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        provider: "aad",
        externalId: "aad-user-123",
        tenantId: "tenant-abc",
      })

      await handleInboundTurn(input)

      const gateCall = (input.enforceTrustGate as ReturnType<typeof vi.fn>).mock.calls[0][0] as TrustGateInput
      expect(gateCall.provider).toBe("aad")
      expect(gateCall.externalId).toBe("aad-user-123")
      expect(gateCall.tenantId).toBe("tenant-abc")
    })

    it("defaults gate group fields to false when not provided", async () => {
      const input = makeInput()
      await handleInboundTurn(input)

      const gateCall = (input.enforceTrustGate as ReturnType<typeof vi.fn>).mock.calls[0][0] as TrustGateInput
      expect(gateCall.isGroupChat).toBe(false)
      expect(gateCall.groupHasFamilyMember).toBe(false)
      expect(gateCall.hasExistingGroupWithFamily).toBe(false)
    })
  })

  // RunAgent options passthrough
  describe("runAgent options passthrough", () => {
    it("passes toolContext with resolvedContext and friendStore to runAgent", async () => {
      const friend = makeFriend()
      const caps = makeCapabilities()
      const context: ResolvedContext = { friend, channel: caps }
      const store = makeStore(friend)
      const input = makeInput({
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: store,
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect(options.toolContext?.context).toBe(context)
      expect(options.toolContext?.friendStore).toBe(store)
    })

    it("loads active bridge context for the current canonical session", async () => {
      const bridgeData = [
        {
          id: "bridge-1",
          objective: "relay Ari between cli and teams",
          summary: "keep the two live surfaces aligned",
          lifecycle: "active",
          runtime: "idle",
          createdAt: "2026-03-13T16:00:00.000Z",
          updatedAt: "2026-03-13T16:00:00.000Z",
          attachedSessions: [],
          task: { taskName: "2026-03-13-1600-shared-relay", path: "/tmp/task.md", mode: "promoted", boundAt: "2026-03-13T16:00:00.000Z" },
        },
      ]
      mockBuildTurnContext.mockResolvedValue({ ...defaultTurnContext(), activeBridges: bridgeData })
      const input = makeInput({
        channel: "teams",
        capabilities: makeCapabilities({ channel: "teams" }),
      }) as InboundTurnInput & { sessionKey: string }
      input.sessionKey = "conv-1"

      await handleInboundTurn(input as InboundTurnInput)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options.toolContext as any).currentSession).toMatchObject({
        friendId: "friend-1",
        channel: "teams",
        key: "conv-1",
      })
      expect((options.toolContext as any).activeBridges).toHaveLength(1)
      expect((options as any).bridgeContext).toContain("bridge-1")
      expect((options as any).bridgeContext).toContain("2026-03-13-1600-shared-relay")
    })

    it("formats non-idle bridge runtime states without task linkage", async () => {
      const bridges = [
        {
          id: "bridge-processing",
          objective: "processing bridge",
          summary: "",
          lifecycle: "active",
          runtime: "processing",
          createdAt: "2026-03-13T16:00:00.000Z",
          updatedAt: "2026-03-13T16:00:00.000Z",
          attachedSessions: [],
          task: null,
        },
        {
          id: "bridge-awaiting",
          objective: "awaiting bridge",
          summary: "",
          lifecycle: "active",
          runtime: "awaiting-follow-up",
          createdAt: "2026-03-13T16:00:00.000Z",
          updatedAt: "2026-03-13T16:00:00.000Z",
          attachedSessions: [],
          task: null,
        },
        {
          id: "bridge-suspended",
          objective: "suspended bridge",
          summary: "",
          lifecycle: "suspended",
          runtime: "idle",
          createdAt: "2026-03-13T16:00:00.000Z",
          updatedAt: "2026-03-13T16:00:00.000Z",
          attachedSessions: [],
          task: null,
        },
      ]
      mockBuildTurnContext.mockResolvedValue({ ...defaultTurnContext(), activeBridges: bridges })
      const input = makeInput() as InboundTurnInput & { sessionKey: string }
      input.sessionKey = "session"

      await handleInboundTurn(input as InboundTurnInput)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).bridgeContext).toContain("bridge-processing: processing bridge [active-processing]")
      expect((options as any).bridgeContext).toContain("bridge-awaiting: awaiting bridge [awaiting-follow-up]")
      expect((options as any).bridgeContext).toContain("bridge-suspended: suspended bridge [suspended]")
    })

    it("passes a shared active-work frame and delegation hint into runAgent options", async () => {
      const bridges = [
        {
          id: "bridge-1",
          objective: "carry Ari across cli and bluebubbles",
          summary: "same work, two surfaces",
          lifecycle: "active",
          runtime: "idle",
          createdAt: "2026-03-13T16:00:00.000Z",
          updatedAt: "2026-03-13T16:00:00.000Z",
          attachedSessions: [
            {
              friendId: "friend-1",
              channel: "cli",
              key: "session",
              sessionPath: "/tmp/state/sessions/friend-1/cli/session.json",
            },
          ],
          task: null,
        },
      ]
      mockBuildTurnContext.mockResolvedValue({ ...defaultTurnContext(), activeBridges: bridges })
      const input = makeInput({
        channel: "bluebubbles",
        capabilities: makeCapabilities({ channel: "bluebubbles", senseType: "open" }),
        continuityIngressTexts: ["think this through and keep my other chat aligned"],
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).activeWorkFrame.centerOfGravity).toBe("shared-work")
      expect((options as any).activeWorkFrame.currentSession.channel).toBe("bluebubbles")
      expect((options as any).delegationDecision).toEqual(
        expect.objectContaining({
          target: "delegate-inward",
          reasons: expect.arrayContaining(["explicit_reflection"]),
        }),
      )
    })

    it("marks live-latency turns to skip pre-model kept-note judging", async () => {
      const input = makeInput({
        channel: "voice",
        capabilities: makeCapabilities({ channel: "voice", senseType: "local" }),
        latencyMode: "live",
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect(options.skipKeptNotes).toBe(true)
    })

    it("threads explicit cross-relationship target candidates into the active-work frame without inventing a shared-work suggestion from raw text alone", async () => {
      const targets = [
        {
          friendId: "group-1",
          friendName: "Project Group",
          channel: "bluebubbles",
          key: "chat:any;+;project-group-123",
          sessionPath: "/tmp/state/sessions/group-1/bluebubbles/chat:any;+;project-group-123.json",
          snapshot: "recent focus: waiting on Ari",
          trust: {
            level: "acquaintance",
            basis: "shared_group",
            summary: "known through the shared project group",
            why: "this is a relevant shared context",
            permits: ["group-safe coordination"],
            constraints: ["no direct private trust"],
            relatedGroupId: "group:any;+;project-group-123",
          },
          delivery: {
            mode: "queue_only",
            reason: "requires explicit cross-chat authorization",
          },
          lastActivityAt: "2026-03-14T18:01:00.000Z",
          lastActivityMs: Date.parse("2026-03-14T18:01:00.000Z"),
          activitySource: "friend-facing",
        },
      ]
      mockBuildTurnContext.mockResolvedValue({ ...defaultTurnContext(), targetCandidates: targets })
      const input = makeInput({
        channel: "bluebubbles",
        capabilities: makeCapabilities({ channel: "bluebubbles", senseType: "open" }),
        continuityIngressTexts: ["carry this into the group chat"],
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).activeWorkFrame.targetCandidates).toEqual([
        expect.objectContaining({
          friendId: "group-1",
          channel: "bluebubbles",
          key: "chat:any;+;project-group-123",
        }),
      ])
      expect((options as any).activeWorkFrame.bridgeSuggestion).toBeNull()
    })

    it("marks active-work inner status as running when live inner processing has started", async () => {
      const runningInnerState = {
        status: "running" as const,
        hasPending: false,
        job: {
          status: "running" as const,
          content: null,
          origin: null,
          mode: "reflect" as const,
          obligationStatus: null,
          surfacedResult: null,
          queuedAt: null,
          startedAt: "2026-03-13T16:00:00.000Z",
          surfacedAt: null,
        },
      }
      mockBuildTurnContext.mockResolvedValue({ ...defaultTurnContext(), innerWorkState: runningInnerState })
      const input = makeInput()

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).activeWorkFrame.inner.status).toBe("running")
      expect((options as any).activeWorkFrame.inner.hasPending).toBe(false)
      expect((options as any).activeWorkFrame.inner.job).toBeDefined()
      expect((options as any).activeWorkFrame.inner.job.status).toBe("running")
    })

    it("derives currentObligation from the last continuity ingress text", async () => {
      const input = makeInput({
        continuityIngressTexts: ["first ask", "latest ask"],
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).currentObligation).toBe("latest ask")
    })

    it("does not pre-classify direct status-check turns in runAgent options", async () => {
      const input = makeInput({
        continuityIngressTexts: ["what are you doing?"],
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).statusCheckRequested).toBeUndefined()
      expect((options as any).statusCheckScope).toBeUndefined()
    })

    it("does not set special status routing for work prompts that merely mention status", async () => {
      const input = makeInput({
        continuityIngressTexts: ["figure out whether your current CLI status replies still drift"],
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).statusCheckRequested).toBeUndefined()
      expect((options as any).statusCheckScope).toBeUndefined()
    })

    it("falls back to an empty ingress list when continuity ingress texts are absent", async () => {
      const input = makeInput({
        continuityIngressTexts: undefined,
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).currentObligation).toBeUndefined()
      expect((options as any).delegationDecision).toEqual(
        expect.objectContaining({
          target: "fast-path",
          reasons: [],
        }),
      )
    })

    it("answers an errored turn on every outward sense, naming the step limit, and keeps the inner channel silent", async () => {
      const { erroredTurnReply } = await import("../../senses/pipeline")
      const stepLimit = await handleInboundTurn(makeInput({
        channel: "teams",
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored", error: new Error("provider iteration limit exhausted at response 8") }),
      }))
      expect(stepLimit.failoverMessage).toBe(erroredTurnReply("provider iteration limit exhausted"))
      expect(stepLimit.failoverMessage).toMatch(/step limit/u)

      const noError = await handleInboundTurn(makeInput({ channel: "bluebubbles", runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored" }) }))
      expect(noError.failoverMessage).toMatch(/something went wrong/u)

      const refused = await handleInboundTurn(makeInput({ channel: "telegram", runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored", error: new Error("insufficient balance (1008)"), errorClassification: "usage-limit", askingAgainWontHelp: true }) }))
      expect(refused.failoverMessage).toMatch(/can't answer right now.*Asking again won't help/u)
      expect(refused.failoverMessage).not.toContain("1008")

      for (const channel of ["inner", "cli"] as const) {
        const quiet = await handleInboundTurn(makeInput({ channel, runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored" }) }))
        expect(quiet.failoverMessage).toBeUndefined()
      }

      const settled = await handleInboundTurn(makeInput({ channel: "teams", runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" }) }))
      expect(settled.failoverMessage).toBeUndefined()
    })

    it("sets mustResolveBeforeHandoff from exact turn-start no-handoff language", async () => {
      const input = makeInput({
        continuityIngressTexts: ["keep going until you're done"],
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored" }),
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).mustResolveBeforeHandoff).toBe(true)
      expect(input.postTurn).toHaveBeenCalledWith(
        expect.any(Array),
        "/tmp/test-session.json",
        usageData,
        undefined,
        expect.objectContaining({
          mustResolveBeforeHandoff: true,
          lastFriendActivityAt: expect.any(String),
        }),
      )
    })

    it("clears persisted mustResolveBeforeHandoff from exact turn-start cancel language", async () => {
      const input = makeInput({
        continuityIngressTexts: ["never mind"],
        sessionLoader: {
          loadOrCreate: vi.fn().mockResolvedValue({
            messages: [{ role: "system", content: "You are helpful." }],
            sessionPath: "/tmp/test-session.json",
            state: { mustResolveBeforeHandoff: true },
          }),
        },
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored" }),
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect((options as any).mustResolveBeforeHandoff).toBe(false)
      expect(input.postTurn).toHaveBeenCalledWith(
        expect.any(Array),
        "/tmp/test-session.json",
        usageData,
        undefined,
        expect.objectContaining({
          lastFriendActivityAt: expect.any(String),
        }),
      )
    })

    it("persists mid-turn mustResolveBeforeHandoff mutations made by runAgent", async () => {
      const input = makeInput({
        runAgent: vi.fn().mockImplementation(async (_msgs, _callbacks, _channel, _signal, options: RunAgentOptions) => {
          options.setMustResolveBeforeHandoff?.(true)
          return { usage: usageData, outcome: "errored" }
        }),
      })

      await handleInboundTurn(input)

      expect(input.postTurn).toHaveBeenCalledWith(
        expect.any(Array),
        "/tmp/test-session.json",
        usageData,
        undefined,
        expect.objectContaining({
          mustResolveBeforeHandoff: true,
          lastFriendActivityAt: expect.any(String),
        }),
      )
    })

    it("does not stamp a fresh friend-facing activity time for private-runtime turns", async () => {
      const input = makeInput({
        channel: "inner",
        capabilities: makeCapabilities({ channel: "inner", senseType: "local" }),
        sessionLoader: {
          loadOrCreate: vi.fn().mockResolvedValue({
            messages: [{ role: "system", content: "You are helpful." }],
            sessionPath: "/tmp/test-session.json",
            state: { lastFriendActivityAt: "2026-03-13T20:00:00.000Z" },
          }),
        },
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored" }),
      })

      await handleInboundTurn(input)

      expect(input.postTurn).toHaveBeenCalledWith(
        expect.any(Array),
        "/tmp/test-session.json",
        usageData,
        undefined,
        { lastFriendActivityAt: "2026-03-13T20:00:00.000Z" },
      )
    })

    it("keeps private-runtime turns without saved friend activity from inventing state", async () => {
      const input = makeInput({
        channel: "inner",
        capabilities: makeCapabilities({ channel: "inner", senseType: "local" }),
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "errored" }),
      })

      await handleInboundTurn(input)

      expect(input.postTurn).toHaveBeenCalledWith(
        expect.any(Array),
        "/tmp/test-session.json",
        usageData,
        undefined,
        undefined,
      )
    })

    it("clears terminal private-runtime turns with no saved friend activity to undefined state", async () => {
      const input = makeInput({
        channel: "inner",
        capabilities: makeCapabilities({ channel: "inner", senseType: "local" }),
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" }),
      })

      await handleInboundTurn(input)

      expect(input.postTurn).toHaveBeenCalledWith(
        expect.any(Array),
        "/tmp/test-session.json",
        usageData,
        undefined,
        undefined,
      )
    })
  })

  // Messages assembly
  describe("message assembly", () => {
    it("appends user messages from input to session messages", async () => {
      const input = makeInput({
        messages: [{ role: "user", content: "What's up?" }] as ChatCompletionMessageParam[],
        sessionLoader: {
          loadOrCreate: vi.fn().mockResolvedValue({
            messages: [{ role: "system", content: "system prompt" }],
            sessionPath: "/tmp/s.json",
          }),
        },
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const msgs = runAgentCall[0] as ChatCompletionMessageParam[]
      // Should have system prompt + user message
      expect(msgs.length).toBeGreaterThanOrEqual(2)
      expect(msgs[0]).toEqual({ role: "system", content: "system prompt" })
      const userMsg = msgs.find(m => m.role === "user" && typeof m.content === "string" && m.content.includes("What's up?"))
      expect(userMsg).toBeTruthy()
    })
  })

  describe("active work coding-session salience", () => {
    it("passes only live coding sessions for the current thread into active work", async () => {
      // buildTurnContext already filters: codingSessions = current-thread only, otherCodingSessions = rest
      const currentThreadSession = {
        id: "coding-004",
        runner: "claude",
        workdir: "/tmp/repo",
        taskRef: "task-4",
        status: "waiting_input",
        startedAt: "2026-03-20T17:00:00.000Z",
        lastActivityAt: "2026-03-20T17:05:00.000Z",
        endedAt: null,
        restartCount: 0,
        lastExitCode: null,
        lastSignal: null,
        originSession: { friendId: "friend-1", channel: "cli", key: "session" },
      }
      mockBuildTurnContext.mockResolvedValue({
        ...defaultTurnContext(),
        codingSessions: [currentThreadSession],
        otherCodingSessions: [],
      })
      const input = makeInput()

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect(options.activeWorkFrame?.centerOfGravity).toBe("inward-work")
      expect(options.activeWorkFrame?.codingSessions.map((session) => session.id)).toEqual(["coding-004"])
    })

    it("keeps non-current live coding sessions available for family-wide status checks", async () => {
      const friend = makeFriend({ trustLevel: "family" })
      const caps = makeCapabilities({ channel: "cli", senseType: "local" as SenseType })
      const context: ResolvedContext = { friend, channel: caps }
      const currentSession = {
        id: "coding-010",
        runner: "codex",
        workdir: "/tmp/repo",
        taskRef: "current-thread-fix",
        status: "running",
        startedAt: "2026-03-20T17:00:00.000Z",
        lastActivityAt: "2026-03-20T17:01:00.000Z",
        endedAt: null,
        restartCount: 0,
        lastExitCode: null,
        lastSignal: null,
        originSession: { friendId: "friend-1", channel: "cli", key: "session" },
      }
      const otherSession = {
        id: "coding-011",
        runner: "claude",
        workdir: "/tmp/repo",
        taskRef: "bb-follow-up",
        status: "waiting_input",
        startedAt: "2026-03-20T17:00:00.000Z",
        lastActivityAt: "2026-03-20T17:02:00.000Z",
        endedAt: null,
        restartCount: 0,
        lastExitCode: null,
        lastSignal: null,
        originSession: { friendId: "friend-1", channel: "bluebubbles", key: "chat" },
      }
      mockBuildTurnContext.mockResolvedValue({
        ...defaultTurnContext(),
        codingSessions: [currentSession],
        otherCodingSessions: [otherSession],
      })
      const input = makeInput({
        channel: "cli",
        capabilities: caps,
        continuityIngressTexts: ["what are you doing?"],
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
      })

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions & {
        statusCheckScope?: string
        activeWorkFrame?: {
          codingSessions: Array<{ id: string }>
          otherCodingSessions?: Array<{ id: string }>
        }
      }
      expect(options.statusCheckRequested).toBeUndefined()
      expect(options.statusCheckScope).toBeUndefined()
      expect(options.activeWorkFrame?.codingSessions.map((session) => session.id)).toEqual(["coding-010"])
      expect(options.activeWorkFrame?.otherCodingSessions?.map((session) => session.id)).toEqual(["coding-011"])
    })

    it("falls back to an empty live coding list when the coding session manager throws", async () => {
      // buildTurnContext handles the error internally and returns empty arrays
      const input = makeInput()

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      expect(options.activeWorkFrame?.codingSessions).toEqual([])
    })
  })

  describe("result shape", () => {
    it("returns structured turn outcome from runAgent", async () => {
      const input = makeInput({
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "blocked" }),
      })

      const result = await handleInboundTurn(input)
      expect((result as any).turnOutcome).toBe("blocked")
    })

    it("passes through observe outcome from runAgent", async () => {
      const input = makeInput({
        runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome: "observed" }),
      })

      const result = await handleInboundTurn(input)
      expect((result as any).turnOutcome).toBe("observed")
    })

    it.each(["settled", "blocked", "superseded", "observed"] as const)(
      "clears mustResolveBeforeHandoff after terminal %s outcome",
      async (outcome) => {
        const input = makeInput({
          sessionLoader: {
            loadOrCreate: vi.fn().mockResolvedValue({
              messages: [{ role: "system", content: "You are helpful." }],
              sessionPath: "/tmp/test-session.json",
              state: { mustResolveBeforeHandoff: true },
            }),
          },
          runAgent: vi.fn().mockResolvedValue({ usage: usageData, outcome }),
        })

        await handleInboundTurn(input)

        const postTurnCall = (input.postTurn as ReturnType<typeof vi.fn>).mock.calls[0]
        const savedState = postTurnCall[4]
        // Terminal outcomes should NOT carry forward mustResolveBeforeHandoff
        expect(savedState?.mustResolveBeforeHandoff).toBeUndefined()
      },
    )

    it("does not inject live world-state checkpoint into user messages (moved to system prompt)", async () => {
      const input = makeInput({
        messages: [{ role: "user", content: "hello" }],
      })

      const result = await handleInboundTurn(input)

      const userMessage = (result.messages ?? []).find((message) => message.role === "user")
      // checkpoint no longer prepended to user messages -- now in system prompt
      const content = typeof userMessage?.content === "string" ? userMessage.content : ""
      expect(content).not.toContain("## live world-state checkpoint")
      expect(content).toContain("hello")
    })
  })

  describe("provider failover", () => {
    beforeEach(() => {
      mockRunHealthInventory.mockReset()
      mockRunMachineProviderFailoverInventory.mockReset()
      mockWriteAgentProviderSelection.mockReset()
      mockPingProvider.mockReset()
      mockPingProvider.mockResolvedValue({ ok: true })
      mockRefreshProviderCredentialPool.mockReset()
      mockRefreshProviderCredentialPool.mockResolvedValue(defaultCredentialPool())
      mockRefreshOpenAICodexProviderCredentials.mockReset()
    })

    async function recordErroredFailoverResume(options: {
      messages: ChatCompletionMessageParam[]
      continuityIngressTexts?: string[]
      turnContext?: Partial<ReturnType<typeof defaultTurnContext>>
    }) {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-current-ask-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const loadConfigSpy = vi.spyOn(identity, "loadAgentConfig").mockReturnValue({
        version: 1,
        enabled: true,
        humanFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        agentFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        phrases: { thinking: [], tool: [], followup: [] },
      } as any)
      mockRunMachineProviderFailoverInventory.mockResolvedValue({
        ready: [{
          provider: "anthropic",
          model: "claude-opus-4-6",
          credentialRevision: "cred_anthropic",
          source: "auth-flow",
          result: { ok: true },
        }],
        unavailable: [],
        unconfigured: [],
      })
      mockBuildTurnContext.mockResolvedValue({
        ...defaultTurnContext(),
        ...options.turnContext,
      })

      try {
        await handleInboundTurn(makeInput({
          messages: options.messages,
          continuityIngressTexts: options.continuityIngressTexts,
          failoverState: { pending: null },
          runAgent: vi.fn().mockResolvedValue({
            usage: usageData,
            outcome: "errored",
            error: new Error("usage limit exceeded"),
            errorClassification: "usage-limit",
          }),
        }))
        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        return readFlightRecorderResume(agentRoot)
      } finally {
        agentNameSpy.mockRestore()
        agentRootSpy.mockRestore()
        loadConfigSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    }

    it("returns failoverMessage when runAgent returns errored outcome", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const loadConfigSpy = vi.spyOn(identity, "loadAgentConfig").mockReturnValue({
        version: 1,
        enabled: true,
        humanFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        agentFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        phrases: { thinking: [], tool: [], followup: [] },
      } as any)
      mockRunMachineProviderFailoverInventory.mockResolvedValue({
        ready: [{
          provider: "anthropic",
          model: "claude-opus-4-6",
          credentialRevision: "cred_anthropic",
          source: "auth-flow",
          result: { ok: true },
        }],
        unavailable: [],
        unconfigured: [],
      })
      const { createObligation, createReturnObligation } = await import("../../arc/obligations")
      const failoverObligation = createObligation(agentRoot, {
        origin: { friendId: "friend-1", channel: "cli", key: "session" },
        content: "recover from provider failure",
      })
      const failoverReturnObligation = {
        id: "return-failover",
        origin: { friendId: "friend-1", channel: "cli", key: "session" },
        status: "running" as const,
        delegatedContent: "surface provider recovery",
        createdAt: Date.now(),
      }
      createReturnObligation("slugger", failoverReturnObligation)
      const failoverState = { pending: null }
      mockBuildTurnContext.mockResolvedValue({
        ...defaultTurnContext(),
        pendingObligations: [failoverObligation],
        returnObligations: [failoverReturnObligation],
      })
      let sentinelObservedResume: { blockedBecause: string[]; nextSafeAction: string | null } | null = null
      mockRefreshContextLossSentinel.mockImplementation(async (_agentName: string, root: string) => {
        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        const resume = readFlightRecorderResume(root)
        sentinelObservedResume = {
          blockedBecause: resume.blockedBecause,
          nextSafeAction: resume.nextSafeAction.value,
        }
      })
      const input = makeInput({
        failoverState,
        sessionLoader: {
          loadOrCreate: vi.fn().mockResolvedValue({
            messages: [{ role: "system", content: "You are helpful." }],
            sessionPath: path.join(agentRoot, "state", "sessions", "friend-1", "cli", "session.json"),
            state: { mustResolveBeforeHandoff: true },
          }),
        },
        runAgent: vi.fn().mockResolvedValue({
          usage: usageData,
          outcome: "errored",
          error: new Error("usage limit exceeded"),
          errorClassification: "usage-limit",
        }),
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.failoverMessage).toBeDefined()
        expect(result.failoverMessage).toContain("openai-codex")
        expect(result.failoverMessage).toContain("switch to anthropic")
        expect(mockRunMachineProviderFailoverInventory).toHaveBeenCalledWith("slugger", "openai-codex")
        expect(failoverState.pending).not.toBeNull()
        expect((input.postTurn as ReturnType<typeof vi.fn>).mock.calls[0]?.[4]).toEqual(expect.objectContaining({
          mustResolveBeforeHandoff: true,
        }))
        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        const resume = readFlightRecorderResume(agentRoot)
        expect(resume.canContinue).toBe(false)
        expect(resume.blockedBecause).toContain("turn errored before a safe continuation was reached")
        expect(resume.activeObligationIds).toEqual([failoverObligation.id])
        expect(resume.activeReturnObligationIds).toEqual(["return-failover"])
        expect(resume.nextSafeAction.value).toContain("switch to anthropic")
        expect(mockRefreshContextLossSentinel).toHaveBeenCalledWith("slugger", agentRoot, expect.objectContaining({
          trigger: "provider_failover",
        }))
        expect(sentinelObservedResume?.blockedBecause).toContain("turn errored before a safe continuation was reached")
        expect(sentinelObservedResume?.nextSafeAction).toContain("switch to anthropic")
      } finally {
        agentNameSpy.mockRestore()
        agentRootSpy.mockRestore()
        loadConfigSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("awaits async postTurn before failover checkpointing and Sentinel refresh", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-postturn-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const loadConfigSpy = vi.spyOn(identity, "loadAgentConfig").mockReturnValue({
        version: 1,
        enabled: true,
        humanFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        agentFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        phrases: { thinking: [], tool: [], followup: [] },
      } as any)
      mockRunMachineProviderFailoverInventory.mockResolvedValue({
        ready: [{
          provider: "anthropic",
          model: "claude-opus-4-6",
          credentialRevision: "cred_anthropic",
          source: "auth-flow",
          result: { ok: true },
        }],
        unavailable: [],
        unconfigured: [],
      })
      let resolvePostTurn!: () => void
      let settled = false
      const failoverState = { pending: null }
      const input = makeInput({
        failoverState,
        runAgent: vi.fn().mockResolvedValue({
          usage: usageData,
          outcome: "errored",
          error: new Error("usage limit exceeded"),
          errorClassification: "usage-limit",
        }),
        postTurn: vi.fn().mockImplementation(() => new Promise<void>((resolve) => {
          resolvePostTurn = resolve
        })),
      })

      try {
        const turn = handleInboundTurn(input).then((result) => {
          settled = true
          return result
        })
        await new Promise((resolve) => setImmediate(resolve))

        expect(input.postTurn).toHaveBeenCalledTimes(1)
        expect(failoverState.pending).not.toBeNull()
        expect(mockRefreshContextLossSentinel).not.toHaveBeenCalled()
        expect(settled).toBe(false)

        resolvePostTurn()
        const result = await turn

        expect(result.failoverMessage).toContain("switch to anthropic")
        expect(mockRefreshContextLossSentinel).toHaveBeenCalledWith("slugger", agentRoot, expect.objectContaining({
          trigger: "provider_failover",
        }))
      } finally {
        agentNameSpy.mockRestore()
        agentRootSpy.mockRestore()
        loadConfigSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("preserves provider-failover guidance when context-loss Sentinel refresh throws", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-sentinel-error-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const loadConfigSpy = vi.spyOn(identity, "loadAgentConfig").mockReturnValue({
        version: 1,
        enabled: true,
        humanFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        agentFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        phrases: { thinking: [], tool: [], followup: [] },
      } as any)
      mockRunMachineProviderFailoverInventory.mockResolvedValue({
        ready: [{
          provider: "anthropic",
          model: "claude-opus-4-6",
          credentialRevision: "cred_anthropic",
          source: "auth-flow",
          result: { ok: true },
        }],
        unavailable: [],
        unconfigured: [],
      })
      mockRefreshContextLossSentinel.mockRejectedValue("sentinel unavailable during failover")
      const failoverState = { pending: null }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "recover despite sentinel failure" }],
        continuityIngressTexts: ["recover despite sentinel failure"],
        runAgent: vi.fn().mockResolvedValue({
          usage: usageData,
          outcome: "errored",
          error: new Error("usage limit exceeded"),
          errorClassification: "usage-limit",
        }),
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.failoverMessage).toContain("switch to anthropic")
        expect(failoverState.pending).not.toBeNull()
        expect(mockRefreshContextLossSentinel).toHaveBeenCalledWith("slugger", agentRoot, expect.objectContaining({
          trigger: "provider_failover",
        }))
        expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
          level: "warn",
          component: "senses",
          event: "senses.context_loss_sentinel_refresh_error",
          meta: expect.objectContaining({
            agentName: "slugger",
            trigger: "provider_failover",
            error: "sentinel unavailable during failover",
          }),
        }))
        const { readFlightRecorderResume } = await import("../../arc/flight-recorder")
        expect(readFlightRecorderResume(agentRoot).currentAsk.value).toBe("recover despite sentinel failure")
      } finally {
        agentNameSpy.mockRestore()
        agentRootSpy.mockRestore()
        loadConfigSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it.each([
      {
        label: "null when only a primary obligation exists",
        messages: [] as ChatCompletionMessageParam[],
        turnContext: {
          pendingObligations: [{
            id: "ob-primary-failover",
            origin: { friendId: "friend-1", channel: "cli", key: "session" },
            content: "recover the autonomous run",
            status: "pending",
            currentArtifact: "arc-flight-recorder.md",
            createdAt: "2026-06-08T12:00:00.000Z",
          }],
        },
        expectedCurrentAsk: null,
      },
      {
        label: "current utterance before a primary obligation",
        messages: [{ role: "user", content: "handle the current provider failure" }] as ChatCompletionMessageParam[],
        turnContext: {
          pendingObligations: [{
            id: "ob-primary-with-current-failover",
            origin: { friendId: "friend-1", channel: "cli", key: "session" },
            content: "recover the older autonomous run",
            status: "pending",
            currentArtifact: "arc-flight-recorder.md",
            createdAt: "2026-06-08T12:00:00.000Z",
          }],
        },
        expectedCurrentAsk: "handle the current provider failure",
      },
      {
        label: "latest user message when no obligation exists",
        messages: [{ role: "user", content: "rescue this provider failure" }] as ChatCompletionMessageParam[],
        expectedCurrentAsk: "rescue this provider failure",
      },
      {
        label: "null when failover has no recoverable ask signal",
        messages: [] as ChatCompletionMessageParam[],
        expectedCurrentAsk: null,
      },
    ])("records failover current ask from $label", async ({ messages, turnContext, expectedCurrentAsk }) => {
      const resume = await recordErroredFailoverResume({
        messages,
        continuityIngressTexts: undefined,
        turnContext,
      })

      expect(resume.currentAsk.value).toBe(expectedCurrentAsk)
      expect(resume.nextSafeAction.value).toContain("switch to anthropic")
      expect(resume.blockedBecause).toContain("turn errored before a safe continuation was reached")
    })

    it.each([
      { channel: "cli" as const, lane: "outward" as const, provider: "openai-codex" as const, model: "gpt-5.4", senseType: "local" as const },
      { channel: "inner" as const, lane: "inner" as const, provider: "anthropic" as const, model: "claude-opus-4-6", senseType: "internal" as const },
    ])("reads agent.json %s binding for failover", async ({ channel, lane, provider, model, senseType }) => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-missing-state-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection({
        lanes: {
          outward: {
            provider: "openai-codex",
            model: "gpt-5.4",
            source: "agent.json",
          },
          inner: {
            provider: "anthropic",
            model: "claude-opus-4-6",
            source: "agent.json",
          },
        },
      }))
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const loadConfigSpy = vi.spyOn(identity, "loadAgentConfig").mockReturnValue({
        version: 1,
        enabled: true,
        humanFacing: { provider: "openai-codex", model: "gpt-5.4" },
        agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
        phrases: { thinking: [], tool: [], followup: [] },
      } as any)
      mockRunMachineProviderFailoverInventory.mockResolvedValue({
        ready: [],
        unavailable: [],
        unconfigured: [],
      })
      const failoverState = { pending: null }
      const input = makeInput({
        channel,
        capabilities: makeCapabilities({ channel, senseType }),
        failoverState,
        runAgent: vi.fn().mockResolvedValue({
          usage: usageData,
          outcome: "errored",
          error: new Error("server down"),
          errorClassification: "server-error",
        }),
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.failoverMessage).toContain(provider)
        expect(mockRunMachineProviderFailoverInventory).toHaveBeenCalledWith("slugger", provider)
        expect(failoverState.pending).toMatchObject({
          currentLane: lane,
          currentProvider: provider,
          errorSummary: expect.stringContaining(model),
        })
      } finally {
        agentNameSpy.mockRestore()
        agentRootSpy.mockRestore()
        loadConfigSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("handles failover reply to switch provider and auto-retries on new provider", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "openai-codex / gpt-5.4 hit its usage limit",
          classification: "usage-limit" as const,
          currentProvider: "openai-codex" as const,
          currentModel: "gpt-5.4",
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["anthropic" as const],
          readyProviders: [{
            provider: "anthropic" as const,
            model: "claude-opus-4-6",
            credentialRevision: "cred_anthropic",
            source: "auth-flow" as const,
          }],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "switch to anthropic" }],
        runAgent: mockRunAgent,
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.switchedProvider).toBe("anthropic")
        expect(mockWriteAgentProviderSelection).not.toHaveBeenCalled()
        const stateResult = readAgentProviderSelectionFixture(agentRoot)
        expect(stateResult.ok).toBe(true)
        if (!stateResult.ok) throw new Error(stateResult.error)
        expect(stateResult.state.lanes.outward).toMatchObject({
          provider: "anthropic",
          model: "claude-opus-4-6",
        })
        expect(stateResult.state.lanes.inner.provider).toBe("openai-codex")
        expect(failoverState.pending).toBeNull()
        // The pipeline should have auto-retried: runAgent was called on the new provider
        expect(mockRunAgent).toHaveBeenCalledTimes(1)
        // "switch to anthropic" should NOT be in the messages passed to runAgent —
        // replaced with a context message telling the agent about the switch
        const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
        const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
        expect(lastUserMsg?.content).not.toContain("switch to anthropic")
        expect(lastUserMsg?.content).toContain("provider switch")
        expect(lastUserMsg?.content).toContain("openai-codex")
        expect(lastUserMsg?.content).toContain("outward")
        expect(lastUserMsg?.content).toContain("anthropic")
        // Turn completed successfully on the new provider
        expect(result.turnOutcome).toBe("settled")
      } finally {
        agentRootSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("handles failover reply to refresh openai-codex and retries the preserved conversation", async () => {
      mockRefreshOpenAICodexProviderCredentials.mockResolvedValue({
        ok: true,
        refreshed: true,
        record: {
          provider: "openai-codex",
          revision: "vault_refreshed",
          updatedAt: "2026-05-25T00:00:00.000Z",
          credentials: { oauthAccessToken: "fresh", refreshToken: "next" },
          config: {},
          provenance: { source: "auth-flow", updatedAt: "2026-05-25T00:00:00.000Z" },
        },
      })
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "openai-codex / gpt-5.4 authentication failed",
          classification: "auth-failure" as const,
          currentProvider: "openai-codex" as const,
          currentModel: "gpt-5.4",
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["minimax" as const],
          readyProviders: [{ provider: "minimax" as const, model: "MiniMax-M2.7" }],
          unconfiguredProviders: [],
          userMessage: "refresh or switch",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "refresh codex" }],
        runAgent: mockRunAgent,
      })

      const result = await handleInboundTurn(input)

      expect(result.turnOutcome).toBe("settled")
      expect(failoverState.pending).toBeNull()
      expect(mockRefreshOpenAICodexProviderCredentials).toHaveBeenCalledWith("slugger", {
        force: true,
        reason: "failover-reply",
      })
      const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
      const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
      expect(lastUserMsg?.content).toContain("provider refresh")
      expect(lastUserMsg?.content).toContain("openai-codex")
      expect(lastUserMsg?.content).not.toBe("refresh codex")
    })

    it("surfaces failover refresh failure as model context without switching lanes", async () => {
      mockRefreshOpenAICodexProviderCredentials.mockResolvedValue({
        ok: false,
        actor: "human-required",
        message: "openai-codex refresh token is no longer usable. Run 'ouro auth --agent slugger --provider openai-codex'.",
      })
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "openai-codex / gpt-5.4 authentication failed",
          classification: "auth-failure" as const,
          currentProvider: "openai-codex" as const,
          currentModel: "gpt-5.4",
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["minimax" as const],
          readyProviders: [{ provider: "minimax" as const, model: "MiniMax-M2.7" }],
          unconfiguredProviders: [],
          userMessage: "refresh or switch",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "refresh openai-codex" }],
        runAgent: mockRunAgent,
      })

      await handleInboundTurn(input)

      const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
      const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
      expect(lastUserMsg?.content).toContain("provider refresh failed")
      expect(lastUserMsg?.content).toContain("current lane unchanged")
      expect(lastUserMsg?.content).toContain("human-required")
    })

    it("surfaces transient failover refresh failures as retryable model context", async () => {
      mockRefreshOpenAICodexProviderCredentials.mockResolvedValue({
        ok: false,
        actor: "agent-runnable",
        message: "openai-codex token refresh failed (server_busy); retry refresh before asking for browser login.",
      })
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "openai-codex / gpt-5.4 authentication failed",
          classification: "auth-failure" as const,
          currentProvider: "openai-codex" as const,
          currentModel: "gpt-5.4",
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["minimax" as const],
          readyProviders: [{ provider: "minimax" as const, model: "MiniMax-M2.7" }],
          unconfiguredProviders: [],
          userMessage: "refresh or switch",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "refresh openai-codex" }],
        runAgent: mockRunAgent,
      })

      await handleInboundTurn(input)

      const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
      const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
      expect(lastUserMsg?.content).toContain("provider refresh failed")
      expect(lastUserMsg?.content).toContain("agent-runnable")
      expect(lastUserMsg?.content).toContain("server_busy")
    })

    it("rejects chat-driven refresh for providers without refresh support", async () => {
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "minimax / MiniMax-M2.7 authentication failed",
          classification: "auth-failure" as const,
          currentProvider: "minimax" as const,
          currentModel: "MiniMax-M2.7",
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["openai-codex" as const],
          readyProviders: [{ provider: "openai-codex" as const, model: "gpt-5.4" }],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "refresh minimax" }],
        runAgent: mockRunAgent,
      })

      await handleInboundTurn(input)

      expect(mockRefreshOpenAICodexProviderCredentials).not.toHaveBeenCalled()
      const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
      const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
      expect(lastUserMsg?.content).toContain("provider minimax does not support chat-driven refresh")
      expect(lastUserMsg?.content).toContain("human-required")
    })

    it("refuses failover switch when candidate provider fails preflight ping and leaves lane untouched", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-refused-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)

      // Inventory said anthropic was ready, but between the prompt and the
      // reply the credentials went stale — preflight ping now fails.
      mockPingProvider.mockResolvedValueOnce({
        ok: false,
        classification: "auth-failure",
        message: "401 token expired",
      })
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "openai-codex / gpt-5.4 hit its usage limit",
          classification: "usage-limit" as const,
          currentProvider: "openai-codex" as const,
          currentModel: "gpt-5.4",
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["anthropic" as const, "minimax" as const],
          readyProviders: [
            { provider: "anthropic" as const, model: "claude-opus-4-6", credentialRevision: "cred_anthropic", source: "auth-flow" as const },
            { provider: "minimax" as const, model: "MiniMax-M2.7", credentialRevision: "cred_minimax", source: "auth-flow" as const },
          ],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "switch to anthropic" }],
        runAgent: mockRunAgent,
      })

      try {
        const result = await handleInboundTurn(input)

        // No switchedProvider — refusal is not a switch.
        expect(result.switchedProvider).toBeUndefined()
        // Lane MUST be untouched on refusal.
        const stateResult = readAgentProviderSelectionFixture(agentRoot)
        expect(stateResult.ok).toBe(true)
        if (!stateResult.ok) throw new Error(stateResult.error)
        expect(stateResult.state.lanes.outward.provider).toBe("openai-codex")
        expect(stateResult.state.lanes.outward.model).toBe("gpt-5.4")
        // Pending is still cleared (we acted on the reply, even if the act was refusal).
        expect(failoverState.pending).toBeNull()
        // The agent still gets a turn, but with a refusal context message — not "switch to anthropic".
        expect(mockRunAgent).toHaveBeenCalledTimes(1)
        const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
        const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
        expect(lastUserMsg?.content).not.toBe("switch to anthropic")
        // Operational refusal shape: refused / reason / current lane unchanged / alternatives / next move.
        expect(lastUserMsg?.content).toContain("refused")
        expect(lastUserMsg?.content).toContain("anthropic")
        expect(lastUserMsg?.content).toContain("401 token expired")
        expect(lastUserMsg?.content).toContain("current lane unchanged: openai-codex / gpt-5.4")
        // The minimax alternative is listed; the just-refused anthropic is excluded.
        expect(lastUserMsg?.content).toContain("minimax (MiniMax-M2.7)")
        expect(lastUserMsg?.content).toMatch(/available verified alternatives/)
        expect(lastUserMsg?.content).toMatch(/next move/)
        // We did call ping with the candidate.
        expect(mockPingProvider).toHaveBeenCalled()
        const [pingProvider, , pingOptions] = mockPingProvider.mock.calls[0]
        expect(pingProvider).toBe("anthropic")
        expect(pingOptions).toEqual(expect.objectContaining({ model: "claude-opus-4-6" }))
      } finally {
        agentRootSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("refuses failover switch with operator-repair next move when no alternatives remain ready", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-no-alt-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)

      mockPingProvider.mockResolvedValueOnce({
        ok: false,
        classification: "auth-failure",
        message: "401 token expired",
      })
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      // Only anthropic was ready; once it's refused there are no alternatives.
      const failoverState = {
        pending: {
          errorSummary: "openai-codex / gpt-5.4 hit its usage limit",
          classification: "usage-limit" as const,
          currentProvider: "openai-codex" as const,
          currentModel: "gpt-5.4",
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["anthropic" as const],
          readyProviders: [{
            provider: "anthropic" as const,
            model: "claude-opus-4-6",
            credentialRevision: "cred_anthropic",
            source: "auth-flow" as const,
          }],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "switch to anthropic" }],
        runAgent: mockRunAgent,
      })

      try {
        await handleInboundTurn(input)

        const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
        const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
        expect(lastUserMsg?.content).toContain("no other verified alternatives")
        // The next move steers the agent to ask the operator to repair creds.
        expect(lastUserMsg?.content).toContain("repair credentials")
      } finally {
        agentRootSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("refuses failover switch when candidate has no credentials in the pool", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-no-creds-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)

      // Pool refresh succeeds but anthropic is missing entirely.
      mockRefreshProviderCredentialPool.mockResolvedValueOnce({
        ok: true,
        poolPath: "/mock/pool.json",
        pool: {
          schemaVersion: 1 as const,
          updatedAt: "2026-04-13T05:30:00.000Z",
          providers: {},
        },
      })
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "openai-codex / gpt-5.4 hit its usage limit",
          classification: "usage-limit" as const,
          currentProvider: "openai-codex" as const,
          currentModel: "gpt-5.4",
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["anthropic" as const],
          readyProviders: [{
            provider: "anthropic" as const,
            model: "claude-opus-4-6",
            credentialRevision: "cred_anthropic",
            source: "auth-flow" as const,
          }],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "switch to anthropic" }],
        runAgent: mockRunAgent,
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.switchedProvider).toBeUndefined()
        const stateResult = readAgentProviderSelectionFixture(agentRoot)
        expect(stateResult.ok).toBe(true)
        if (!stateResult.ok) throw new Error(stateResult.error)
        expect(stateResult.state.lanes.outward.provider).toBe("openai-codex")
        // Ping should NOT have been attempted — we bailed before that.
        expect(mockPingProvider).not.toHaveBeenCalled()
        const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
        const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
        expect(lastUserMsg?.content).toContain("refused")
        expect(lastUserMsg?.content).toContain("no credentials configured for anthropic")
      } finally {
        agentRootSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("continues normally when a failover switch cannot write agent provider selection", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-missing-switch-state-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "outward provider openai-codex model gpt-5.4 failed live check",
          classification: "auth-failure" as const,
          currentProvider: "openai-codex" as const,
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["minimax" as const],
          readyProviders: [{
            provider: "minimax" as const,
            model: "MiniMax-M2.7",
            credentialRevision: "cred_minimax",
            source: "auth-flow" as const,
          }],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      } as any
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "switch to minimax" }],
        runAgent: mockRunAgent,
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.switchedProvider).toBeUndefined()
        expect(failoverState.pending).toBeNull()
        expect(mockRunAgent).toHaveBeenCalledTimes(1)
        expect(result.turnOutcome).toBe("settled")
      } finally {
        agentRootSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("switches a ready provider without optional credential provenance", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-no-provenance-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "outward provider openai-codex model gpt-5.4 failed live check",
          classification: "network-error" as const,
          currentProvider: "openai-codex" as const,
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["azure" as const],
          readyProviders: [{
            provider: "azure" as const,
            model: "gpt-4o-mini",
          }],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      } as any
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "switch to azure" }],
        runAgent: mockRunAgent,
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.switchedProvider).toBe("azure")
        const stateResult = readAgentProviderSelectionFixture(agentRoot)
        expect(stateResult.ok).toBe(true)
        if (!stateResult.ok) throw new Error(stateResult.error)
        expect(stateResult.state.readiness?.outward).toBeUndefined()
        const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
        const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
        expect(lastUserMsg?.content).toContain("azure (gpt-4o-mini)")
        expect(lastUserMsg?.content).not.toContain("credentials from")
      } finally {
        agentRootSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("switches only the failed agent.json provider lane and preserves the other lane", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "outward provider openai-codex model gpt-5.4 failed live check",
          classification: "auth-failure" as const,
          currentProvider: "openai-codex" as const,
          currentLane: "outward" as const,
          agentName: "slugger",
          workingProviders: ["minimax" as const],
          readyProviders: [{
            provider: "minimax" as const,
            model: "MiniMax-M2.7",
            credentialRevision: "cred_minimax",
            source: "auth-flow" as const,
          }],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      } as any
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "switch to minimax" }],
        runAgent: mockRunAgent,
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.switchedProvider).toBe("minimax")
        expect(mockWriteAgentProviderSelection).not.toHaveBeenCalled()
        const stateResult = readAgentProviderSelectionFixture(agentRoot)
        expect(stateResult.ok).toBe(true)
        if (!stateResult.ok) throw new Error(stateResult.error)
        expect(stateResult.state.lanes.outward).toMatchObject({
          provider: "minimax",
          model: "MiniMax-M2.7",
          source: "agent.json",
        })
        expect(stateResult.state.readiness?.outward).toBeUndefined()
        expect(stateResult.state.lanes.inner).toMatchObject({
          provider: "openai-codex",
          model: "gpt-5.4",
        })
        const passedMessages = mockRunAgent.mock.calls[0][0] as Array<{ role: string; content: string }>
        const lastUserMsg = [...passedMessages].reverse().find((m) => m.role === "user")
        expect(lastUserMsg?.content).toContain("outward")
        expect(lastUserMsg?.content).toContain("credentials in vault via auth-flow")
      } finally {
        agentRootSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("switches the inner agent.json provider lane when inner is the failed lane", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-inner-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const mockRunAgent = vi.fn().mockResolvedValue({ usage: usageData, outcome: "settled" })
      const failoverState = {
        pending: {
          errorSummary: "inner provider openai-codex model gpt-5.4 failed live check",
          classification: "auth-failure" as const,
          currentProvider: "openai-codex" as const,
          currentLane: "inner" as const,
          agentName: "slugger",
          workingProviders: ["minimax" as const],
          readyProviders: [{
            provider: "minimax" as const,
            model: "MiniMax-M2.7",
            credentialRevision: "cred_minimax",
            source: "auth-flow" as const,
          }],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      } as any
      const input = makeInput({
        channel: "inner",
        failoverState,
        messages: [{ role: "user", content: "switch to minimax" }],
        runAgent: mockRunAgent,
      })

      try {
        const result = await handleInboundTurn(input)

        expect(result.switchedProvider).toBe("minimax")
        const stateResult = readAgentProviderSelectionFixture(agentRoot)
        expect(stateResult.ok).toBe(true)
        if (!stateResult.ok) throw new Error(stateResult.error)
        expect(stateResult.state.lanes.inner).toMatchObject({
          provider: "minimax",
          model: "MiniMax-M2.7",
          source: "agent.json",
        })
        expect(stateResult.state.lanes.outward).toMatchObject({
          provider: "openai-codex",
          model: "gpt-5.4",
        })
      } finally {
        agentRootSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("dismisses failover on unrelated reply and processes normally", async () => {
      const failoverState = {
        pending: {
          errorSummary: "openai-codex hit its usage limit",
          classification: "usage-limit" as const,
          currentProvider: "openai-codex" as const,
          agentName: "slugger",
          workingProviders: ["anthropic" as const],
          unconfiguredProviders: [],
          userMessage: "switch available",
        },
      }
      const input = makeInput({
        failoverState,
        messages: [{ role: "user", content: "never mind, just continue" }],
      })

      const result = await handleInboundTurn(input)

      expect(result.switchedProvider).toBeUndefined()
      expect(result.failoverMessage).toBeUndefined()
      expect(failoverState.pending).toBeNull()
      // Should have processed normally — runAgent was called
      expect(result.turnOutcome).toBe("settled")
    })

    it("falls back to normal error handling when failover sequence throws", async () => {
      const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-pipeline-failover-"))
      const agentRoot = path.join(tmp, "slugger.ouro")
      fs.mkdirSync(agentRoot, { recursive: true })
      writeAgentProviderSelectionFixture(agentRoot, agentProviderSelection())
      const agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
      const agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
      const loadConfigSpy = vi.spyOn(identity, "loadAgentConfig").mockReturnValue({
        version: 1,
        enabled: true,
        humanFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        agentFacing: { provider: "openai-codex", model: "codex-mini-latest" },
        phrases: { thinking: [], tool: [], followup: [] },
      } as any)
      mockRunMachineProviderFailoverInventory.mockRejectedValue(new Error("inventory failed"))
      const failoverState = { pending: null }
      const input = makeInput({
        failoverState,
        runAgent: vi.fn().mockResolvedValue({
          usage: usageData,
          outcome: "errored",
          error: new Error("server down"),
          errorClassification: "server-error",
        }),
      })

      try {
        const result = await handleInboundTurn(input)

        // Should complete without failoverMessage since the sequence failed
        expect(result.failoverMessage).toBeUndefined()
        expect(result.turnOutcome).toBe("errored")
      } finally {
        agentNameSpy.mockRestore()
        agentRootSpy.mockRestore()
        loadConfigSpy.mockRestore()
        fs.rmSync(tmp, { recursive: true, force: true })
      }
    })

    it("does not trigger failover when failoverState is not provided", async () => {
      const input = makeInput({
        runAgent: vi.fn().mockResolvedValue({
          usage: usageData,
          outcome: "errored",
          error: new Error("server down"),
          errorClassification: "server-error",
        }),
      })

      const result = await handleInboundTurn(input)

      expect(result.failoverMessage).toBeUndefined()
      expect(result.turnOutcome).toBe("errored")
      expect(mockRunHealthInventory).not.toHaveBeenCalled()
    })
  })

  // Session reset (lines 238-244)
  describe("session reset on key change", () => {
    it("resets file-state cache and scrutiny tracking when session key changes", async () => {
      // First call establishes a session key
      const input1 = makeInput({
        channel: "cli",
        sessionKey: "session-A",
      } as any)
      await handleInboundTurn(input1)

      // Clear mocks so we can assert they're called on the second call
      mockFileStateCacheClear.mockClear()
      mockResetSessionModifiedFiles.mockClear()

      // Second call with a different session key triggers the reset
      const input2 = makeInput({
        channel: "cli",
        sessionKey: "session-B",
      } as any)
      await handleInboundTurn(input2)

      expect(mockFileStateCacheClear).toHaveBeenCalledTimes(1)
      expect(mockResetSessionModifiedFiles).toHaveBeenCalledTimes(1)
    })

    it("resets when channel changes even with same session key", async () => {
      const input1 = makeInput({
        channel: "cli",
        sessionKey: "same-key",
      } as any)
      await handleInboundTurn(input1)

      mockFileStateCacheClear.mockClear()
      mockResetSessionModifiedFiles.mockClear()

      const input2 = makeInput({
        channel: "teams",
        capabilities: makeCapabilities({ channel: "teams", senseType: "closed" }),
        sessionKey: "same-key",
      } as any)
      await handleInboundTurn(input2)

      expect(mockFileStateCacheClear).toHaveBeenCalledTimes(1)
      expect(mockResetSessionModifiedFiles).toHaveBeenCalledTimes(1)
    })

    it("does not reset when session key stays the same", async () => {
      const input1 = makeInput({
        channel: "cli",
        sessionKey: "stable-key",
      } as any)
      await handleInboundTurn(input1)

      mockFileStateCacheClear.mockClear()
      mockResetSessionModifiedFiles.mockClear()

      const input2 = makeInput({
        channel: "cli",
        sessionKey: "stable-key",
      } as any)
      await handleInboundTurn(input2)

      expect(mockFileStateCacheClear).not.toHaveBeenCalled()
      expect(mockResetSessionModifiedFiles).not.toHaveBeenCalled()
    })
  })

  // extraPrefixSections from onPendingDrained (line 523)
  describe("onPendingDrained extra prefix sections", () => {
    it("prepends extra sections to first user message when onPendingDrained returns non-empty array", async () => {
      const pendingMsgs: PendingMessage[] = [
        { from: "private-runtime", content: "woke up", timestamp: 1000 },
      ]
      const input = makeInput({
        drainPending: vi.fn().mockReturnValue(pendingMsgs),
        messages: [{ role: "user", content: "hi there" }] as ChatCompletionMessageParam[],
        onPendingDrained: vi.fn().mockReturnValue(["## Wake context", "Private runtime surfaced a thought"]),
      } as any)

      await handleInboundTurn(input)

      expect(input.runAgent).toHaveBeenCalledTimes(1)
      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const msgs = runAgentCall[0] as ChatCompletionMessageParam[]
      const userMsg = msgs.find(m => m.role === "user" && typeof m.content === "string")
      expect(userMsg).toBeTruthy()
      expect((userMsg as any).content).toContain("## Wake context")
      expect((userMsg as any).content).toContain("Private runtime surfaced a thought")
      expect((userMsg as any).content).toContain("hi there")
    })

    it("does not prepend when onPendingDrained returns empty array", async () => {
      const input = makeInput({
        drainPending: vi.fn().mockReturnValue([]),
        messages: [{ role: "user", content: "hi there" }] as ChatCompletionMessageParam[],
        onPendingDrained: vi.fn().mockReturnValue([]),
      } as any)

      await handleInboundTurn(input)

      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const msgs = runAgentCall[0] as ChatCompletionMessageParam[]
      const userMsg = msgs.find(m => m.role === "user" && typeof m.content === "string")
      expect(userMsg).toBeTruthy()
      expect((userMsg as any).content).toBe("hi there")
    })
  })

  describe("capabilities surfacing in pipeline", () => {
    let tempoSpy: ReturnType<typeof vi.spyOn>
    let temporalSpy: ReturnType<typeof vi.spyOn>
    let buildSotpSpy: ReturnType<typeof vi.spyOn>
    let renderSotpSpy: ReturnType<typeof vi.spyOn>
    let presenceSpy: ReturnType<typeof vi.spyOn>
    let writePresenceSpy: ReturnType<typeof vi.spyOn>
    let agentRootSpy: ReturnType<typeof vi.spyOn>
    let agentNameSpy: ReturnType<typeof vi.spyOn>

    beforeEach(() => {
      // Mock the continuity pipeline functions so the try block at line 458 of pipeline.ts
      // reaches buildCapabilitiesSection instead of throwing on getAgentRoot() or deriveTempo()
      agentRootSpy = vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue("/tmp/test-agent")
      agentNameSpy = vi.spyOn(identity, "getAgentName").mockReturnValue("test-agent")
      tempoSpy = vi.spyOn(tempoModule, "deriveTempo").mockReturnValue({ mode: "focused", reasoning: "" })
      temporalSpy = vi.spyOn(temporalViewModule, "buildTemporalView").mockReturnValue({
        episodes: [], obligations: [], cares: [], presenceSnapshot: undefined,
      } as any)
      buildSotpSpy = vi.spyOn(startOfTurnPacketModule, "buildStartOfTurnPacket").mockReturnValue({} as any)
      renderSotpSpy = vi.spyOn(startOfTurnPacketModule, "renderStartOfTurnPacket").mockImplementation(
        (packet: any) => packet?.capabilities ? `rendered-packet\n${packet.capabilities}` : "rendered-packet"
      )
      presenceSpy = vi.spyOn(presenceModule, "derivePresence").mockReturnValue({} as any)
      writePresenceSpy = vi.spyOn(presenceModule, "writePresence").mockImplementation(() => {})
    })

    afterEach(() => {
      agentRootSpy.mockRestore()
      agentNameSpy.mockRestore()
      tempoSpy.mockRestore()
      temporalSpy.mockRestore()
      buildSotpSpy.mockRestore()
      renderSotpSpy.mockRestore()
      presenceSpy.mockRestore()
      writePresenceSpy.mockRestore()
    })

    it("includes capabilities section in start-of-turn packet when version changes", async () => {
      const capSpy = vi.spyOn(startOfTurnPacketModule, "buildCapabilitiesSection")
        .mockReturnValue("Updated from 1.0.0 to 1.1.0: new config tool")

      const friend = makeFriend({ trustLevel: "family" })
      const caps = makeCapabilities({ channel: "cli", senseType: "local" })
      const context: ResolvedContext = { friend, channel: caps }
      const store = makeStore(friend)

      const input = makeInput({
        channel: "cli",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: store,
        enforceTrustGate: vi.fn().mockReturnValue({ allowed: true }),
      })

      await handleInboundTurn(input)

      expect(capSpy).toHaveBeenCalled()

      // The start-of-turn packet passed to runAgent should contain capabilities text
      // runAgent is called with (messages, callbacks, channel, signal, options)
      const runAgentCall = (input.runAgent as ReturnType<typeof vi.fn>).mock.calls[0]
      const options = runAgentCall[4] as RunAgentOptions
      if (options?.startOfTurnPacket) {
        expect(options.startOfTurnPacket).toContain("Updated from 1.0.0 to 1.1.0")
      }

      capSpy.mockRestore()
    })

    it("omits capabilities section when no version change detected", async () => {
      const capSpy = vi.spyOn(startOfTurnPacketModule, "buildCapabilitiesSection")
        .mockReturnValue(undefined)

      const friend = makeFriend({ trustLevel: "family" })
      const caps = makeCapabilities({ channel: "cli", senseType: "local" })
      const context: ResolvedContext = { friend, channel: caps }
      const store = makeStore(friend)

      const input = makeInput({
        channel: "cli",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: store,
        enforceTrustGate: vi.fn().mockReturnValue({ allowed: true }),
      })

      await handleInboundTurn(input)

      expect(capSpy).toHaveBeenCalled()

      capSpy.mockRestore()
    })
  })
})

describe("handleInboundTurn records each watched turn so status can see one stall", () => {
  beforeEach(() => {
    mockFindBridgesForSession.mockReset().mockReturnValue([])
    mockListTargetSessionCandidates.mockReset().mockResolvedValue([])
    mockListCodingSessions.mockReset().mockReturnValue([])
    mockBuildTurnContext.mockReset().mockResolvedValue(defaultTurnContext())
  })

  function turnRecords(agentRoot: string, sense: string): string[] {
    const dir = path.join(agentRoot, "state", "senses", sense, "turns-in-flight")
    return fs.existsSync(dir) ? fs.readdirSync(dir).filter((name) => name.endsWith(".json")) : []
  }

  it("keeps a record while a Teams turn runs, counts its callbacks as progress, and removes the record after", async () => {
    const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-turn-watch-"))
    vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
    const callbacks = makeCallbacks()
    let duringTurn: string[] = []
    let duringTool: Record<string, unknown> | undefined
    let callbacksDuringTurn: ChannelCallbacks | undefined
    const readRecord = () => JSON.parse(fs.readFileSync(path.join(agentRoot, "state", "senses", "teams", "turns-in-flight", turnRecords(agentRoot, "teams")[0]!), "utf-8"))
    const input = makeInput({
      channel: "teams" as Channel,
      capabilities: makeCapabilities({ channel: "teams" }),
      callbacks,
      runAgent: vi.fn(async (_messages: unknown, turnCallbacks: ChannelCallbacks) => {
        duringTurn = turnRecords(agentRoot, "teams")
        callbacksDuringTurn = turnCallbacks
        turnCallbacks.onTextChunk("hello")
        turnCallbacks.onToolStart("shell", { command: "make" })
        duringTool = readRecord()
        turnCallbacks.onToolEnd("shell", "ok", true)
        return { usage: usageData, outcome: "settled" as const }
      }),
    })
    try {
      await handleInboundTurn(input)
      expect(duringTurn).toHaveLength(1)
      expect(duringTool).toEqual(expect.objectContaining({ pid: process.pid, toolsRunning: 1 }))
      expect(callbacksDuringTurn).not.toBe(callbacks)
      expect(callbacks.onTextChunk).toHaveBeenCalledWith("hello")
      expect(callbacks.onToolStart).toHaveBeenCalledWith("shell", { command: "make" })
      expect(input.callbacks).toBe(callbacks)
      expect(turnRecords(agentRoot, "teams")).toEqual([])
    } finally {
      vi.restoreAllMocks()
    }
  })

  it("removes the record when the turn throws", async () => {
    const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-turn-watch-throw-"))
    vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
    const callbacks = makeCallbacks()
    const input = makeInput({
      channel: "telegram" as Channel,
      capabilities: makeCapabilities({ channel: "telegram" }),
      callbacks,
      friendResolver: { resolve: vi.fn().mockRejectedValue(new Error("friend store down")) },
    })
    try {
      await expect(handleInboundTurn(input)).rejects.toThrow("friend store down")
      expect(turnRecords(agentRoot, "telegram")).toEqual([])
      expect(input.callbacks).toBe(callbacks)
    } finally {
      vi.restoreAllMocks()
    }
  })

  it.each(["cli", "bluebubbles"])("leaves %s turns alone", async (channel) => {
    const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-turn-watch-unwatched-"))
    vi.spyOn(identity, "getAgentRoot" as any).mockReturnValue(agentRoot)
    const callbacks = makeCallbacks()
    let seen: ChannelCallbacks | undefined
    const input = makeInput({
      channel: channel as Channel,
      capabilities: makeCapabilities({ channel: channel as Channel }),
      callbacks,
      runAgent: vi.fn(async (_messages: unknown, turnCallbacks: ChannelCallbacks) => {
        seen = turnCallbacks
        return { usage: usageData, outcome: "settled" as const }
      }),
    })
    try {
      await handleInboundTurn(input)
      expect(seen).toBe(callbacks)
      expect(fs.existsSync(path.join(agentRoot, "state", "senses"))).toBe(false)
    } finally {
      vi.restoreAllMocks()
    }
  })
})

describe("handleInboundTurn asks the reply gate before a group-chat turn", () => {
  beforeEach(() => {
    mockFindBridgesForSession.mockReset().mockReturnValue([])
    mockListTargetSessionCandidates.mockReset().mockResolvedValue([])
    mockListCodingSessions.mockReset().mockReturnValue([])
    mockEmitNervesEvent.mockReset()
    mockBuildTurnContext.mockReset().mockResolvedValue(defaultTurnContext())
    replyGateOverrides.read = () => ({ deployment: "decision-1-1" })
    replyGateOverrides.ask = null
    vi.spyOn(identity, "getAgentName").mockReturnValue("slugger")
  })

  afterEach(() => {
    replyGateOverrides.read = null
    vi.restoreAllMocks()
  })

  function groupInput(overrides: Partial<InboundTurnInput> = {}): InboundTurnInput {
    const caps = makeCapabilities({ channel: "bluebubbles", senseType: "open" })
    return makeInput({
      channel: "bluebubbles",
      capabilities: caps,
      friendResolver: { resolve: vi.fn().mockResolvedValue({ friend: makeFriend(), channel: caps }) },
      messages: [{ role: "user", content: "lunch anyone?" }],
      isGroupChat: true,
      ...overrides,
    })
  }

  it("stays quiet without a model turn when the gate says a reply is not worth it, and records it as observe", async () => {
    const ask = vi.fn().mockResolvedValue({ reply: false, reason: "not-worth-it", value: 0.2 })
    replyGateOverrides.ask = ask
    const input = groupInput()
    try {
      const result = await handleInboundTurn(input)

      expect(input.runAgent).not.toHaveBeenCalled()
      expect(result.turnOutcome).toBe("observed")
      expect(ask).toHaveBeenCalledWith(expect.objectContaining({ config: { deployment: "decision-1-1" } }))
      const saved = (input.postTurn as ReturnType<typeof vi.fn>).mock.calls[0][0] as ChatCompletionMessageParam[]
      const [call, toolResult] = saved.slice(-2)
      expect(call).toMatchObject({ role: "assistant", tool_calls: [{ function: { name: "observe" } }] })
      expect(toolResult).toMatchObject({ role: "tool", content: "(silenced)" })
    } finally {
      replyGateOverrides.ask = null
    }
  })

  it("runs the turn when the gate says a reply is worth it", async () => {
    replyGateOverrides.ask = vi.fn().mockResolvedValue({ reply: true, reason: "worth-it", value: 2.2 })
    const input = groupInput()
    try {
      const result = await handleInboundTurn(input)
      expect(input.runAgent).toHaveBeenCalledTimes(1)
      expect(result.turnOutcome).toBe("settled")
    } finally {
      replyGateOverrides.ask = null
    }
  })

  it("never asks the gate outside a group chat", async () => {
    const ask = vi.fn()
    replyGateOverrides.ask = ask
    const input = groupInput({ isGroupChat: false })
    try {
      await handleInboundTurn(input)
      expect(ask).not.toHaveBeenCalled()
      expect(input.runAgent).toHaveBeenCalledTimes(1)
    } finally {
      replyGateOverrides.ask = null
    }
  })

  it("runs the turn without asking the gate when something is queued for it, so the queued message is delivered", async () => {
    const ask = vi.fn().mockResolvedValue({ reply: false, reason: "not-worth-it", value: 0 })
    replyGateOverrides.ask = ask
    const queued: PendingMessage = { from: "inner", content: "tell the group the review moved to Thursday", timestamp: Date.now() } as PendingMessage
    const input = groupInput({ drainPending: vi.fn().mockReturnValue([queued]) })
    await handleInboundTurn(input)
    expect(ask).not.toHaveBeenCalled()
    expect(input.runAgent).toHaveBeenCalledTimes(1)
  })

  it("runs the turn without asking the gate when a wake section is queued", async () => {
    const ask = vi.fn()
    replyGateOverrides.ask = ask
    const input = groupInput({ onPendingDrained: () => ["## wake"] })
    await handleInboundTurn(input)
    expect(ask).not.toHaveBeenCalled()
    expect(input.runAgent).toHaveBeenCalledTimes(1)
  })

  it("never asks the gate in Teams, where a group message reaches the bot only when it is @mentioned", async () => {
    const ask = vi.fn()
    replyGateOverrides.ask = ask
    const caps = makeCapabilities({ channel: "teams", senseType: "closed" })
    const input = groupInput({ channel: "teams", capabilities: caps, friendResolver: { resolve: vi.fn().mockResolvedValue({ friend: makeFriend(), channel: caps }) } })
    await handleInboundTurn(input)
    expect(ask).not.toHaveBeenCalled()
    expect(input.runAgent).toHaveBeenCalledTimes(1)
  })

  it("runs the turn and says why when agent.json's replyGate cannot be read", async () => {
    replyGateOverrides.read = () => { throw new Error("agent.json replyGate must be { deployment }") }
    const input = groupInput()
    await handleInboundTurn(input)

    expect(input.runAgent).toHaveBeenCalledTimes(1)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.reply_gate_config_error",
      meta: expect.objectContaining({ error: "agent.json replyGate must be { deployment }" }),
    }))
  })

  it("reports a replyGate read failure that is not an Error", async () => {
    replyGateOverrides.read = () => { throw "unreadable" }
    const input = groupInput()
    await handleInboundTurn(input)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
      event: "senses.reply_gate_config_error",
      meta: expect.objectContaining({ error: "unreadable" }),
    }))
  })
})

describe("handleInboundTurn step-limit auto-continuation", () => {
  it("automatically continues immediately when a turn ends at the step ceiling with progress and finishes on the follow-up turn", async () => {
    const { STEP_LIMIT_AUTO_CONTINUE_PROMPT, DEFAULT_MAX_AUTO_CONTINUATIONS } = await import("../../senses/pipeline")
    const { patchRuntimeConfig, resetConfigCache } = await import("../../heart/config")
    const onClearText = vi.fn()
    const callbacks = { ...makeCallbacks(), onClearText }
    const observedOptions: RunAgentOptions[] = []
    const sessionMessages: ChatCompletionMessageParam[] = [{ role: "system", content: "You are helpful." }]
    const runAgent = vi.fn(async (msgs: ChatCompletionMessageParam[], _cb: ChannelCallbacks, _ch?: Channel, _sig?: AbortSignal, opts?: RunAgentOptions) => {
      observedOptions.push(opts!)
      if (runAgent.mock.calls.length === 1) {
        msgs.push({ role: "assistant", content: "progress report" })
        return {
          usage: usageData,
          outcome: "settled" as const,
          completion: { answer: "progress report", intent: "complete" as const },
          endedAtStepLimitWithProgress: true,
        }
      }
      msgs.push({ role: "assistant", content: "all done" })
      return {
        usage: usageData,
        outcome: "settled" as const,
        completion: { answer: "all done", intent: "complete" as const },
      }
    })

    // Also test default fallback when config does not specify maxAutoContinuations.
    patchRuntimeConfig({ context: { maxTokens: 80000, contextMargin: 20 } } as any)
    try {
      const result = await handleInboundTurn(makeInput({
        channel: "telegram",
        callbacks,
        sessionLoader: {
          loadOrCreate: vi.fn().mockResolvedValue({ messages: sessionMessages, sessionPath: "/tmp/test-session.json" }),
        },
        drainPending: vi.fn().mockReturnValue([{ from: "peer", content: "note", timestamp: Date.now() }]),
        runAgent,
      }))

      expect(runAgent).toHaveBeenCalledTimes(2)
      expect(onClearText).toHaveBeenCalledTimes(1)
      expect(result.turnOutcome).toBe("settled")
      expect(result.completion?.answer).toBe("all done")
      expect(result.autoContinuations).toBe(1)
      expect(observedOptions[0]?.pendingMessages).toHaveLength(1)
      expect(observedOptions[1]?.pendingMessages).toBeUndefined()
      expect(sessionMessages.some((m) => m.role === "user" && m.content === STEP_LIMIT_AUTO_CONTINUE_PROMPT)).toBe(true)
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        component: "senses",
        event: "senses.turn_step_limit_auto_continue",
        meta: {
          channel: "telegram",
          continuationIndex: 1,
          maxAutoContinuations: DEFAULT_MAX_AUTO_CONTINUATIONS,
        },
      }))
    } finally {
      resetConfigCache()
    }
  })

  it("auto-continues private-runtime turns that rested at the step ceiling even without onClearText", async () => {
    const { patchRuntimeConfig, resetConfigCache } = await import("../../heart/config")
    const callbacks = makeCallbacks()
    delete (callbacks as Partial<ChannelCallbacks>).onClearText
    const runAgent = vi.fn()
      .mockResolvedValueOnce({ usage: usageData, outcome: "rested", endedAtStepLimitWithProgress: true })
      .mockResolvedValueOnce({ usage: usageData, outcome: "rested" })

    // Exercise the catch fallback when getContextConfig throws (no runtime override and loadAgentConfig fails).
    resetConfigCache()
    const loadSpy = vi.spyOn(identity, "loadAgentConfig").mockImplementation(() => {
      throw new Error("no agent loaded")
    })
    try {
      const result = await handleInboundTurn(makeInput({
        channel: "inner",
        callbacks,
        runAgent,
      }))

      expect(runAgent).toHaveBeenCalledTimes(2)
      expect(result.turnOutcome).toBe("rested")
      expect(result.autoContinuations).toBe(1)
    } finally {
      loadSpy.mockRestore()
      patchRuntimeConfig({ context: { maxTokens: 80000, contextMargin: 20 } } as any)
      resetConfigCache()
    }
  })

  it("stops cleanly at the configured maxAutoContinuations cap and never loops forever", async () => {
    const { patchRuntimeConfig, resetConfigCache } = await import("../../heart/config")
    patchRuntimeConfig({ context: { maxAutoContinuations: 2 } } as any)
    try {
      const runAgent = vi.fn().mockResolvedValue({
        usage: usageData,
        outcome: "settled",
        completion: { answer: "still working", intent: "complete" },
        endedAtStepLimitWithProgress: true,
      })

      const result = await handleInboundTurn(makeInput({ channel: "teams", runAgent }))

      expect(runAgent).toHaveBeenCalledTimes(3)
      expect(result.autoContinuations).toBe(2)
      expect(result.completion?.answer).toBe("still working")
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        component: "senses",
        event: "senses.turn_step_limit_auto_continue_capped",
        meta: {
          channel: "teams",
          continuationCount: 2,
          maxAutoContinuations: 2,
        },
      }))
    } finally {
      resetConfigCache()
    }
  })

  it("disables auto-continuation when context.maxAutoContinuations is 0", async () => {
    const { patchRuntimeConfig, resetConfigCache } = await import("../../heart/config")
    patchRuntimeConfig({ context: { maxAutoContinuations: 0 } } as any)
    try {
      const runAgent = vi.fn().mockResolvedValue({
        usage: usageData,
        outcome: "settled",
        completion: { answer: "stopped at step limit", intent: "complete" },
        endedAtStepLimitWithProgress: true,
      })

      const result = await handleInboundTurn(makeInput({ channel: "cli", runAgent }))

      expect(runAgent).toHaveBeenCalledTimes(1)
      expect(result.autoContinuations).toBeUndefined()
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        component: "senses",
        event: "senses.turn_step_limit_auto_continue_capped",
        meta: {
          channel: "cli",
          continuationCount: 0,
          maxAutoContinuations: 0,
        },
      }))
    } finally {
      resetConfigCache()
    }
  })

  it("does not auto-continue on voice, blocked outcome, aborted signal, or when new pending work arrives", async () => {
    const { patchRuntimeConfig, resetConfigCache } = await import("../../heart/config")
    patchRuntimeConfig({ context: { maxAutoContinuations: 2 } } as any)
    const tmpPendingDir = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-auto-continue-"))
    try {
      // 1. Voice channel never silently auto-continues.
      const voiceRunAgent = vi.fn().mockResolvedValue({
        usage: usageData, outcome: "settled", endedAtStepLimitWithProgress: true,
      })
      const voiceResult = await handleInboundTurn(makeInput({ channel: "voice", runAgent: voiceRunAgent }))
      expect(voiceRunAgent).toHaveBeenCalledTimes(1)
      expect(voiceResult.autoContinuations).toBeUndefined()

      // 2. Non-settled/non-rested outcome (e.g. blocked) never auto-continues even if flag is set.
      const blockedRunAgent = vi.fn().mockResolvedValue({
        usage: usageData, outcome: "blocked", endedAtStepLimitWithProgress: true,
      })
      const blockedResult = await handleInboundTurn(makeInput({ channel: "cli", runAgent: blockedRunAgent }))
      expect(blockedRunAgent).toHaveBeenCalledTimes(1)
      expect(blockedResult.autoContinuations).toBeUndefined()

      // 3. Aborted signal stops before starting continuation (and non-aborted signal allows it).
      const controller = new AbortController()
      const abortingRunAgent = vi.fn(async () => {
        controller.abort()
        return { usage: usageData, outcome: "settled" as const, endedAtStepLimitWithProgress: true }
      })
      const abortedResult = await handleInboundTurn(makeInput({
        channel: "cli",
        signal: controller.signal,
        runAgent: abortingRunAgent,
      }))
      expect(abortingRunAgent).toHaveBeenCalledTimes(1)
      expect(abortedResult.autoContinuations).toBeUndefined()

      const liveController = new AbortController()
      const liveSignalRunAgent = vi.fn()
        .mockResolvedValueOnce({ usage: usageData, outcome: "settled", endedAtStepLimitWithProgress: true })
        .mockResolvedValueOnce({ usage: usageData, outcome: "settled" })
      const liveSignalResult = await handleInboundTurn(makeInput({
        channel: "cli",
        signal: liveController.signal,
        runAgent: liveSignalRunAgent,
      }))
      expect(liveSignalRunAgent).toHaveBeenCalledTimes(2)
      expect(liveSignalResult.autoContinuations).toBe(1)

      // 4. Newly arrived pending message defers auto-continuation so the new message runs next.
      const pendingArrivedRunAgent = vi.fn(async () => {
        fs.writeFileSync(
          path.join(tmpPendingDir, `${Date.now()}-new.json`),
          JSON.stringify({ from: "user", content: "wait stop", timestamp: Date.now() }),
          "utf-8",
        )
        return { usage: usageData, outcome: "settled" as const, endedAtStepLimitWithProgress: true }
      })
      const deferredResult = await handleInboundTurn(makeInput({
        channel: "telegram",
        pendingDir: tmpPendingDir,
        runAgent: pendingArrivedRunAgent,
      }))
      expect(pendingArrivedRunAgent).toHaveBeenCalledTimes(1)
      expect(deferredResult.autoContinuations).toBeUndefined()
      expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({
        component: "senses",
        event: "senses.turn_step_limit_auto_continue_deferred",
        meta: {
          channel: "telegram",
          continuationCount: 0,
          maxAutoContinuations: 2,
        },
      }))
    } finally {
      fs.rmSync(tmpPendingDir, { recursive: true, force: true })
      resetConfigCache()
    }
  })
})
