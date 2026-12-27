// Integration tests for the full per-turn pipeline.
// These test through handleInboundTurn with the REAL enforceTrustGate and
// REAL getChannelCapabilities — mocking only external I/O (fs, runAgent, postTurn).

import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import type { ChatCompletionMessageParam } from "openai/resources/chat/completions"
import { runAgent, type ChannelCallbacks, type ProviderRuntime, type RunAgentOptions } from "../../heart/core"
import { getChannelCapabilities } from "@ouro.bot/friends"
import type { Channel, ChannelCapabilities, FriendRecord, ResolvedContext, FriendStore } from "@ouro.bot/friends"
import type { UsageData } from "../../mind/context"
import { claimPending, getPrivateRuntimePendingDir, hasPendingMessages, queuePendingMessage, type PendingMessage } from "../../mind/pending"
import { checkBundleSyncHealth } from "../../heart/sync-health"
import { refreshContextLossSentinel } from "../../heart/context-loss-sentinel"
import { listBundleSyncRows } from "../../heart/daemon/agent-discovery"
import * as bundleState from "../../heart/bundle-state"
import * as turnPacket from "../../heart/start-of-turn-packet"
import * as turnContext from "../../heart/turn-context"
import * as promptBuilder from "../../mind/prompt"
import * as sync from "../../heart/sync"
import { handleInboundTurn } from "../../senses/pipeline"
import type { InboundTurnInput } from "../../senses/pipeline"
import { enforceTrustGate, STRANGER_AUTO_REPLY } from "../../senses/trust-gate"
import { getToolsForChannel } from "../../repertoire/tools"
import { restTool } from "../../repertoire/tools-flow"
import { parseOuroCommand } from "../../heart/daemon/daemon-cli"
import { getAgentName, getAgentRoot, resetIdentity, setAgentName } from "../../heart/identity"

// ── Shared helpers ──────────────────────────────────────────────────

const LOCAL_TOOL_NAMES = new Set(["shell", "read_file", "write_file", "edit_file", "glob", "grep"])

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

const usageData: UsageData = {
  input_tokens: 100,
  output_tokens: 50,
  reasoning_tokens: 10,
  total_tokens: 160,
}

function makeSession() {
  return {
    messages: [{ role: "system" as const, content: "You are helpful." }],
    sessionPath: "/tmp/test-session.json",
  }
}

function deferred<T = void>() {
  return Promise.withResolvers<T>()
}

// Build a full InboundTurnInput using REAL enforceTrustGate (not mocked),
// with all I/O deps mocked.
function makeIntegrationInput(overrides: Partial<InboundTurnInput> = {}): InboundTurnInput {
  const friend = makeFriend()
  const caps = getChannelCapabilities("cli")
  const context: ResolvedContext = { friend, channel: caps }

  return {
    channel: "cli" as Channel,
    capabilities: caps,
    messages: [{ role: "user", content: "hello" }] as ChatCompletionMessageParam[],
    callbacks: makeCallbacks(),
    friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
    sessionLoader: { loadOrCreate: vi.fn().mockResolvedValue(makeSession()) },
    pendingDir: "/tmp/pending",
    friendStore: makeStore(friend),
    // REAL trust gate — the point of integration tests
    enforceTrustGate,
    drainPending: vi.fn().mockReturnValue([] as PendingMessage[]),
    runAgent: vi.fn().mockResolvedValue({ usage: usageData }),
    postTurn: vi.fn(),
    accumulateFriendTokens: vi.fn().mockResolvedValue(undefined),
    ...overrides,
  }
}

// ── Integration scenarios ───────────────────────────────────────────

describe("pipeline integration — full UX/AX scenarios", () => {
  let bundleRoot: string
  let agentRoot: string
  let homeRoot: string
  let originalHome: string | undefined

  beforeEach(() => {
    originalHome = process.env.HOME
    homeRoot = fs.mkdtempSync(path.join(os.tmpdir(), "pipeline-int-home-"))
    process.env.HOME = homeRoot
    const agentName = `pipeline-int-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`
    setAgentName(agentName)
    agentRoot = getAgentRoot()
    fs.mkdirSync(agentRoot, { recursive: true })
    bundleRoot = agentRoot
  })

  afterEach(() => {
    fs.rmSync(homeRoot, { recursive: true, force: true })
    if (originalHome === undefined) {
      delete process.env.HOME
    } else {
      process.env.HOME = originalHome
    }
    resetIdentity()
  })

  it("keeps non-push sync warnings and independent pull failures in the turn packet", async () => {
    const record = sync.pendingSyncPath(agentRoot)
    fs.mkdirSync(path.dirname(record), { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ sync: { enabled: true } }))
    const pull = vi.spyOn(sync, "preTurnPull").mockResolvedValue({ ok: true })
    const push = vi.spyOn(sync, "postTurnPush").mockReturnValue({ ok: true })
    const render = vi.spyOn(turnPacket, "renderStartOfTurnPacket")
    const warning = async (error?: string) => {
      fs.writeFileSync(record, JSON.stringify({ error }))
      await handleInboundTurn(makeIntegrationInput({
        pendingDir: path.join(agentRoot, "state", "pending", "cli"),
        sessionLoader: { loadOrCreate: async () => ({ ...makeSession(), sessionPath: path.join(agentRoot, "cli.json") }) },
      }))
      return render.mock.calls.at(-1)?.[0].syncFailure
    }
    try {
      expect(await warning("git commit failed: no space")).toContain("no space")
      expect(await warning()).toContain("unreadable")
      pull.mockResolvedValue({ ok: false, error: "git fetch failed: Permission denied (publickey)." })
      expect(await warning("git push timed out")).toContain("git fetch failed")
      expect(await warning("merge conflict")).toContain("git fetch failed")
      pull.mockResolvedValue({ ok: false, error: "git fetch failed: Could not resolve host: fake.invalid" })
      expect(await warning("git push failed: Could not resolve host: fake.invalid")).toBe("I couldn't reach the remote.")
      expect(await warning("git push failed: Connection refused")).toContain("Could not resolve host")
      expect(await warning("git push failed: Could not resolve host: elsewhere.invalid")).toContain("fake.invalid")
      pull.mockResolvedValue({ ok: false, error: "git fetch failed: unknown failure" })
      expect(await warning("git push failed: unknown failure")).toContain("git fetch failed")
      pull.mockResolvedValue({ ok: false, error: "git merge failed: Connection refused" })
      expect(await warning("git push failed: Connection refused")).toContain("git merge failed")
      pull.mockResolvedValue({ ok: false, error: "git fetch failed: git@one.invalid: Permission denied (publickey)." })
      expect(await warning("git push failed: git@two.invalid: Permission denied (publickey).")).toContain("one.invalid")
      pull.mockResolvedValue({ ok: false, error: "git fetch timed out after 10000 ms" })
      expect(await warning("git push timed out after 60000 ms")).toBe("I couldn't reach the remote.")
      pull.mockResolvedValue({ ok: false, error: "git fetch failed: Connection refused" })
      expect(await warning("git push failed: could not check whether origin is empty before pushing to it: git ls-remote failed: Connection refused")).toBe("I couldn't reach the remote.")
    } finally {
      render.mockRestore()
      pull.mockRestore()
      push.mockRestore()
    }
  })

  it.each([
    "interrupted", "prompt fallback", "hidden failures", "repeated crash", "daemonless CLI", "stale socket", "heartbeat",
    "due before health", "due after skipped pull", "matching DNS failures", "incomplete restore",
  ])("private bundle sync notice delivery: %s", async (scenario) => {
    const bundlesRoot = path.dirname(agentRoot)
    const pendingDir = getPrivateRuntimePendingDir(getAgentName(), agentRoot)
    const pendingSync = sync.pendingSyncPath(agentRoot)
    const firstFailedAt = "2026-12-25T08:12:00.000Z"
    const now = Date.parse("2026-12-25T10:26:00.000Z")
    fs.mkdirSync(path.join(agentRoot, ".git"))
    fs.mkdirSync(path.dirname(pendingSync), { recursive: true })
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ sync: { enabled: true } }))
    fs.writeFileSync(pendingSync, JSON.stringify({
      firstFailedAt, failedAt: new Date(now).toISOString(), consecutiveFailures: 10,
      classification: "unknown", error: "git push failed: git@example.invalid: Permission denied (publickey).",
    }))
    const git = {
      existsSync: (file: string) => file === path.join(agentRoot, ".git") || fs.existsSync(file),
      execFileSync: () => Buffer.from("fake"),
    }
    const detect = bundleState.detectBundleState
    const state = vi.spyOn(bundleState, "detectBundleState").mockImplementation((root) => detect(root, git))
    const check = () => {
      const rows = listBundleSyncRows({ bundlesRoot, machineId: null, ...git })
      sync.queueBundleSyncNotices(rows, bundlesRoot)
      return checkBundleSyncHealth(rows)
    }
    const pull = vi.spyOn(sync, "preTurnPull").mockResolvedValue({ ok: false, error: "git fetch failed: disconnected" })
    const push = vi.spyOn(sync, "postTurnPush").mockReturnValue({ ok: true })
    const turn = async (outcome: "aborted" | "rested" | "settled", scoped = false, throwBeforeModel = false) => {
      const channel = outcome === "settled" ? "cli" : "inner"
      const capabilities = getChannelCapabilities(channel)
      const friend = makeFriend({ id: "self", trustLevel: "family" })
      const controller = new AbortController()
      const requests: string[][] = []
      const runtime: ProviderRuntime = {
        id: "minimax", model: "offline", client: {}, capabilities: new Set(),
        resetTurnState: vi.fn(), appendToolOutput: vi.fn(), ping: vi.fn(), classifyError: () => "unknown",
        async streamTurn({ messages }) {
          const prompt = messages.find((message) => message.role === "system")?.content
          if (typeof prompt !== "string") throw new Error("missing system prompt")
          requests.push(prompt.split("\n").filter((line) => /bundle sync:|2 h 14 min|publickey|SSH key|pending sync from a prior turn|could not resolve host|couldn't reach the remote|refs\/ouro-sync\/repair/i.test(line)))
          if (outcome === "aborted" || requests.length > 1) {
            controller.abort()
            throw new Error("interrupted")
          }
          const tool = channel === "inner" ? { name: "rest", arguments: "{}" }
            : { name: "settle", arguments: JSON.stringify({ answer: "ok", intent: "complete" }) }
          return { content: "", toolCalls: [{ id: "pause", ...tool }], outputItems: [], usage: usageData }
        },
      }
      const result = await handleInboundTurn(makeIntegrationInput({
        channel, sessionKey: "dialog", capabilities, claimPending, signal: controller.signal,
        pendingDir: channel === "cli" ? path.join(agentRoot, "state", "pending", "cli") : pendingDir,
        friendResolver: { resolve: async () => ({ friend, channel: capabilities }) },
        sessionLoader: { loadOrCreate: async () => ({ ...makeSession(), sessionPath: path.join(agentRoot, "dialog.json") }) },
        runAgent: throwBeforeModel ? async () => { throw new Error("before request") } : runAgent,
        runAgentOptions: {
          providerRuntimeOverride: runtime, skipKeptNotes: true, tools: [restTool],
          toolContext: {
            agentRoot, agentName: getAgentName(), signin: async () => undefined,
            relationshipAuthorization: scoped ? {
              authorizedContextScopes: [], advertisedToolNames: ["rest"], authorizeTool: () => ({ allowed: true, receiptId: "test" }),
            } : undefined,
          },
        },
      }))
      expect(requests).toHaveLength(1)
      expect(result.turnOutcome).toBe(outcome)
      return requests[0]
    }
    try {
      vi.setSystemTime(now)
      if (scenario === "incomplete restore") {
        const repairRef = "refs/ouro-sync/repair/kept"
        fs.writeFileSync(pendingSync, JSON.stringify({
          classification: "repair_restore_incomplete", error: `edits in ${repairRef}`, repairRef,
          failedAt: new Date(now).toISOString(), push: { firstFailedAt, consecutiveFailures: 2, cause: "key" },
        }))
        pull.mockResolvedValue({ ok: false, error: "git fetch failed: Permission denied (publickey)." })
        const first = await turn("rested")
        expect(first.join("\n")).toContain(repairRef)
        expect(first.join("\n")).not.toContain("publickey")
        expect(first.filter((line) => line.includes("SSH key"))).toHaveLength(1)
        const next = await turn("rested")
        expect(next.join("\n")).toContain(repairRef)
        expect(next.join("\n")).not.toMatch(/publickey|SSH key/)
        return
      }
      if (scenario.startsWith("due ") || scenario === "matching DNS failures") {
        const start = now - 16 * 60_000
        const reason = "Could not resolve host: fake.invalid"
        fs.writeFileSync(pendingSync, JSON.stringify({
          firstFailedAt: new Date(start).toISOString(), failedAt: new Date(start + 60_000).toISOString(),
          consecutiveFailures: 2, error: `git push failed: ${reason}`, classification: "unknown",
        }))
        if (scenario === "matching DNS failures") {
          pull.mockResolvedValue({ ok: false, error: `git fetch failed: ${reason}` })
          expect(check().status).toBe("warn")
        } else {
          pull.mockResolvedValue({ ok: true, busy: scenario === "due after skipped pull" })
          vi.setSystemTime(start + 60_000)
          expect(check().status).toBe("warn")
          expect(await turn("rested")).toEqual([])
          vi.setSystemTime(now)
          expect(await turn("rested", true)).toEqual([])
        }
        const first = await turn("rested")
        check()
        expect(await turn("rested")).toEqual([])
        expect(first).toEqual([expect.stringMatching(/16 min.*couldn't reach the remote/)])
        return
      }
      if (scenario === "heartbeat") {
        const { createPrivateRuntimeWorker } = await import("../../senses/private-runtime-worker")
        fs.mkdirSync(path.join(agentRoot, "habits"), { recursive: true })
        fs.writeFileSync(path.join(agentRoot, "habits", "heartbeat.md"), "---\ntitle: Heartbeat\ncadence: 30m\nstatus: active\n---\nCheck in.")
        const run = vi.fn().mockResolvedValue({ turnOutcome: "rested", restStatus: "HEARTBEAT_OK" })
        const worker = createPrivateRuntimeWorker(run, (dir) => hasPendingMessages(dir ?? pendingDir))
        await worker.handleMessage({ type: "heartbeat" })
        check()
        vi.setSystemTime(now + 60_000)
        await worker.handleMessage({ type: "heartbeat" })
        expect(run).toHaveBeenCalledTimes(1)
        queuePendingMessage(pendingDir, { from: "other", content: "ordinary work", timestamp: Date.now() })
        vi.setSystemTime(now + 120_000)
        await worker.handleMessage({ type: "heartbeat" })
        expect(run).toHaveBeenCalledTimes(2)
        return
      }
      if (scenario === "daemonless CLI" || scenario === "stale socket") {
        pull.mockResolvedValue({ ok: false, error: "git fetch failed: Permission denied (publickey)." })
        const build = turnContext.buildTurnContext
        const socket = vi.spyOn(turnContext, "buildTurnContext").mockImplementationOnce(async (input) => ({
          ...await build(input), daemonRunning: scenario === "stale socket",
        }))
        try { expect(await turn("settled")).toEqual([expect.stringMatching(/SSH key/)]) } finally { socket.mockRestore() }
      }
      expect(check().status).toBe("warn")
      if (scenario === "repeated crash") {
        const folder = path.join(pendingDir, "bundle-sync")
        const file = path.join(folder, fs.readdirSync(folder)[0])
        const message = JSON.parse(fs.readFileSync(file, "utf-8"))
        fs.writeFileSync(file, JSON.stringify({ ...message, failedTries: 2 }))
        fs.renameSync(file, `${file}.claimed`)
      }
      if (scenario === "prompt fallback") {
        const build = vi.spyOn(promptBuilder, "buildSystem").mockRejectedValueOnce(new Error("failed prompt"))
        try { expect(await turn("rested")).toEqual([]) } finally { build.mockRestore() }
      }
      if (scenario === "hidden failures") {
        for (let i = 0; i < 3; i++) await expect(turn("rested", true, true)).rejects.toThrow("before request")
      }
      expect(await turn("rested", true)).toEqual([])
      const interrupted = await turn("aborted")
      expect(pull).toHaveBeenCalled()
      expect(interrupted).toEqual([expect.stringMatching(/2 h 14 min.*SSH.*key/i)])
      pull.mockResolvedValue({ ok: false, error: "git fetch failed: Permission denied (publickey)." })
      const receipt = await refreshContextLossSentinel(getAgentName(), agentRoot, {
        trigger: "daemon_health", daemonHealthResults: [check()], gitStatus: () => ({ ok: true, porcelain: "" }),
      })
      expect(receipt.signals).toContainEqual(expect.objectContaining({ id: "daemon:bundle-sync", verdictImpact: "watch" }))
      expect(await turn("rested")).toEqual(interrupted)
      pull.mockResolvedValue({ ok: true })
      check()
      expect(await turn("rested")).toEqual([])
      sync.clearPendingSync(agentRoot)
      expect(check().status).toBe("ok")
      const recovered = await turn("aborted")
      expect(recovered).toEqual([expect.stringMatching(/recovered/i)])
      check()
      expect(await turn("rested")).toEqual(recovered)
      check()
      expect(await turn("rested")).toEqual([])
    } finally {
      vi.useRealTimers()
      state.mockRestore()
      pull.mockRestore()
      push.mockRestore()
    }
  })

  it.each([
    { prompt: "ordinary", scoped: false },
    { prompt: "scoped", scoped: true },
  ])("acknowledges an advisory only if the $prompt request carried it", async ({ scoped }) => {
    fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ sync: { enabled: true } }))
    const notice = "synthetic bundle notice"
    const prompts: string[] = []
    const delivered = vi.fn()
    const runtime: ProviderRuntime = {
      id: "minimax", model: "offline", client: {}, capabilities: new Set(),
      resetTurnState: vi.fn(), appendToolOutput: vi.fn(), ping: vi.fn(), classifyError: () => "unknown",
      async streamTurn({ messages }) {
        prompts.push(String(messages.find((message) => message.role === "system")?.content))
        return { content: "", toolCalls: [{ id: "pause", name: "rest", arguments: "{}" }], outputItems: [], usage: usageData }
      },
    }
    const result = await runAgent([{ role: "user", content: "check in" }], makeCallbacks(), "inner", undefined, {
      providerRuntimeOverride: runtime, skipKeptNotes: true, tools: [restTool],
      pendingMessages: [{ from: "bundle sync", content: notice, advisory: true }],
      onAdvisoriesDelivered: delivered,
      toolContext: {
        agentRoot, agentName: getAgentName(), signin: async () => undefined,
        relationshipAuthorization: scoped ? {
          authorizedContextScopes: [], advertisedToolNames: ["rest"], authorizeTool: () => ({ allowed: true, receiptId: "test" }),
        } : undefined,
      },
    })
    expect(result.outcome).toBe("rested")
    expect(prompts).toHaveLength(1)
    expect(prompts[0].includes(notice)).toBe(!scoped)
    expect(delivered).toHaveBeenCalledTimes(scoped ? 0 : 1)
  })

  describe("approval suspension ownership", () => {
    it("returns the durable suspension and skips ordinary duplicate post-turn persistence", async () => {
      const suspension = {
        approvalId: "11111111-1111-4111-8111-111111111111",
        toolCallId: "call_restart",
        checkpointDigest: "e".repeat(64),
        suspendedSessionRevision: "f".repeat(64),
      }
      const claim = { messages: [], settle: vi.fn(), release: vi.fn() }
      const input = makeIntegrationInput({
        runAgent: vi.fn().mockResolvedValue({ outcome: "suspended", suspension }),
        claimPending: vi.fn().mockReturnValue(claim),
      })

      const result = await handleInboundTurn(input)

      // The suspension checkpoint holds the turn, so its claimed pending messages are done with.
      expect(claim.settle).toHaveBeenCalledTimes(1)
      expect(result.turnOutcome).toBe("suspended")
      expect((result as any).suspension).toEqual(suspension)
      expect(input.postTurn).not.toHaveBeenCalled()
      expect(input.accumulateFriendTokens).not.toHaveBeenCalled()
    })

    it("fails closed when a suspended provider turn omits its durable checkpoint", async () => {
      const input = makeIntegrationInput({
        runAgent: vi.fn().mockResolvedValue({ outcome: "suspended" }),
      })

      await expect(handleInboundTurn(input)).rejects.toThrow("suspended agent turn omitted durable approval suspension")
      expect(input.postTurn).not.toHaveBeenCalled()
      expect(input.accumulateFriendTokens).not.toHaveBeenCalled()
    })

    it("rejects a loader path outside the caller-held session lease before provider invocation", async () => {
      const runAgent = vi.fn()
      const input = makeIntegrationInput({
        sessionLoader: { loadOrCreate: vi.fn().mockResolvedValue(makeSession()) },
        runAgent,
        sessionTurnLease: {
          sessionPath: "/tmp/other-session.json",
          ownerId: "owner-a",
          ownerToken: "token-a",
          release: vi.fn(),
        },
      } as any)

      await expect(handleInboundTurn(input)).rejects.toThrow(/leased session path/i)
      expect(runAgent).not.toHaveBeenCalled()
      expect(input.postTurn).not.toHaveBeenCalled()
    })
  })

  describe("turn serialization", () => {
    it("does not overlap direct inbound turns in one process", async () => {
      const firstEntered = deferred()
      const releaseFirst = deferred()
      const secondEntered = deferred()
      const secondRunAgent = vi.fn(async () => {
        secondEntered.resolve()
        return { outcome: "settled", usage: usageData }
      })
      const first = handleInboundTurn(makeIntegrationInput({
        runAgent: vi.fn(async () => {
          firstEntered.resolve()
          await releaseFirst.promise
          return { outcome: "settled", usage: usageData }
        }),
      }))
      await firstEntered.promise

      const second = handleInboundTurn(makeIntegrationInput({ runAgent: secondRunAgent }))
      const overlapped = await Promise.race([
        secondEntered.promise.then(() => true),
        new Promise<false>((resolve) => setTimeout(() => resolve(false), 25)),
      ])
      expect(overlapped).toBe(false)

      releaseFirst.resolve()
      await Promise.all([first, second])
      expect(secondRunAgent).toHaveBeenCalledOnce()
    })
  })

  // ── Scenario 1: Family DMs on BB -> full turn, full tools ─────────

  describe("scenario 1: family DMs on BB", () => {
    it("runs full turn with full tools (pipeline to completion, no tool blocking)", async () => {
      const friend = makeFriend({ trustLevel: "family", name: "Mom" })
      const caps = getChannelCapabilities("bluebubbles")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: makeStore(friend),
        // Use real enforceTrustGate — family on open sense should be allowed
      })

      const result = await handleInboundTurn(input)

      // Gate allows
      expect(result.gateResult.allowed).toBe(true)
      // Full pipeline ran
      expect(input.runAgent).toHaveBeenCalledTimes(1)
      expect(input.postTurn).toHaveBeenCalledTimes(1)
      expect(input.accumulateFriendTokens).toHaveBeenCalledTimes(1)
      expect(result.usage).toEqual(usageData)

      // Full tools: family on BB gets all base tools including local ones
      const toolsAvailable = getToolsForChannel(caps, undefined, context)
      const toolNames = toolsAvailable.map((t) => t.function.name)
      for (const localTool of LOCAL_TOOL_NAMES) {
        expect(toolNames).toContain(localTool)
      }
    })
  })

  // ── Scenario 2: Stranger DMs on BB -> auto-reply, no agent turn ───

  describe("scenario 2: stranger DMs on BB", () => {
    it("auto-replies once, no agent turn (runAgent not called), inner notice written", async () => {
      const friend = makeFriend({ trustLevel: "stranger", name: "RandomPerson" })
      const caps = getChannelCapabilities("bluebubbles")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        provider: "imessage-handle",
        externalId: "stranger-int-1",
        // Real trust gate needs bundleRoot for file I/O
        enforceTrustGate: (gateInput) =>
          enforceTrustGate({
            ...gateInput,
            bundleRoot,
            now: () => new Date("2026-03-10T10:00:00.000Z"),
          }),
      })

      const result = await handleInboundTurn(input)

      // Gate rejects with auto-reply
      expect(result.gateResult.allowed).toBe(false)
      if (!result.gateResult.allowed) {
        expect(result.gateResult.reason).toBe("stranger_first_reply")
        expect(result.gateResult.autoReply).toBe(STRANGER_AUTO_REPLY)
      }

      // No agent turn
      expect(input.runAgent).not.toHaveBeenCalled()
      expect(input.postTurn).not.toHaveBeenCalled()
      expect(input.accumulateFriendTokens).not.toHaveBeenCalled()

      // Inner notice was written to pending dir
      const innerPendingDir = path.join(bundleRoot, "state", "pending", "self", "inner", "dialog")
      expect(fs.existsSync(innerPendingDir)).toBe(true)
      const files = fs.readdirSync(innerPendingDir)
      expect(files.length).toBeGreaterThanOrEqual(1)
      const notice = JSON.parse(fs.readFileSync(path.join(innerPendingDir, files[0]), "utf-8"))
      expect(notice.from).toBe("instinct")
      expect(notice.content).toContain("stranger")
    })
  })

  // ── Scenario 3: Same stranger again -> silent drop ────────────────

  describe("scenario 3: same stranger again", () => {
    it("silently drops (no auto-reply, no agent turn)", async () => {
      const friend = makeFriend({ trustLevel: "stranger", name: "RandomPerson" })
      const caps = getChannelCapabilities("bluebubbles")
      const context: ResolvedContext = { friend, channel: caps }
      const gateWithBundle = (gateInput: Parameters<typeof enforceTrustGate>[0]) =>
        enforceTrustGate({
          ...gateInput,
          bundleRoot,
          now: () => new Date("2026-03-10T10:00:00.000Z"),
        })

      // First contact (auto-reply)
      const input1 = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        provider: "imessage-handle",
        externalId: "stranger-int-repeat",
        enforceTrustGate: gateWithBundle,
      })
      const result1 = await handleInboundTurn(input1)
      expect(result1.gateResult.allowed).toBe(false)
      if (!result1.gateResult.allowed) {
        expect(result1.gateResult.reason).toBe("stranger_first_reply")
      }

      // Second contact (silent drop)
      const input2 = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        provider: "imessage-handle",
        externalId: "stranger-int-repeat",
        enforceTrustGate: gateWithBundle,
      })
      const result2 = await handleInboundTurn(input2)

      expect(result2.gateResult.allowed).toBe(false)
      if (!result2.gateResult.allowed) {
        expect(result2.gateResult.reason).toBe("stranger_silent_drop")
        // No autoReply property on silent drop
        expect("autoReply" in result2.gateResult).toBe(false)
      }

      // No agent turn for either attempt
      expect(input2.runAgent).not.toHaveBeenCalled()
    })
  })

  // ── Scenario 4: Acquaintance DMs on BB (1:1) -> blocked ───────────

  describe("scenario 4: acquaintance DMs on BB (1:1)", () => {
    it("blocks with contextual reply and writes inner notice (no existing group)", async () => {
      const friend = makeFriend({ trustLevel: "acquaintance", name: "WorkBuddy" })
      const caps = getChannelCapabilities("bluebubbles")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        provider: "imessage-handle",
        externalId: "acq-int-1",
        isGroupChat: false,
        hasExistingGroupWithFamily: false,
        enforceTrustGate: (gateInput) =>
          enforceTrustGate({
            ...gateInput,
            bundleRoot,
            now: () => new Date("2026-03-10T10:05:00.000Z"),
          }),
      })

      const result = await handleInboundTurn(input)

      expect(result.gateResult.allowed).toBe(false)
      if (!result.gateResult.allowed) {
        expect(result.gateResult.reason).toBe("acquaintance_1on1_no_group")
        expect(result.gateResult.autoReply).toContain("a group chat")
      }

      // No agent turn
      expect(input.runAgent).not.toHaveBeenCalled()

      // Inner notice written
      const innerPendingDir = path.join(bundleRoot, "state", "pending", "self", "inner", "dialog")
      expect(fs.existsSync(innerPendingDir)).toBe(true)
      const files = fs.readdirSync(innerPendingDir)
      expect(files.length).toBeGreaterThanOrEqual(1)
      const notice = JSON.parse(fs.readFileSync(path.join(innerPendingDir, files[0]), "utf-8"))
      expect(notice.from).toBe("instinct")
      expect(notice.content).toContain("acquaintance")
    })

    it("blocks with 'our group chat' when acquaintance has existing group with family", async () => {
      const friend = makeFriend({ trustLevel: "acquaintance", name: "WorkBuddy" })
      const caps = getChannelCapabilities("bluebubbles")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        provider: "imessage-handle",
        externalId: "acq-int-2",
        isGroupChat: false,
        hasExistingGroupWithFamily: true,
        enforceTrustGate: (gateInput) =>
          enforceTrustGate({
            ...gateInput,
            bundleRoot,
            now: () => new Date("2026-03-10T10:06:00.000Z"),
          }),
      })

      const result = await handleInboundTurn(input)

      expect(result.gateResult.allowed).toBe(false)
      if (!result.gateResult.allowed) {
        expect(result.gateResult.reason).toBe("acquaintance_1on1_has_group")
        expect(result.gateResult.autoReply).toContain("our group chat")
      }
    })
  })

  // ── Scenario 5: Acquaintance in BB group WITH family -> allowed, restricted tools

  describe("scenario 5: acquaintance in BB group with family", () => {
    it("allows through pipeline, but tools are restricted (no local tools)", async () => {
      const friend = makeFriend({ trustLevel: "acquaintance", name: "WorkBuddy" })
      const caps = getChannelCapabilities("bluebubbles")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: makeStore(friend),
        isGroupChat: true,
        groupHasFamilyMember: true,
        // Real trust gate with bundleRoot (acquaintance resolves bundleRoot before group check)
        enforceTrustGate: (gateInput) =>
          enforceTrustGate({
            ...gateInput,
            bundleRoot,
            now: () => new Date("2026-03-10T10:08:00.000Z"),
          }),
      })

      const result = await handleInboundTurn(input)

      // Gate allows
      expect(result.gateResult.allowed).toBe(true)
      // Full pipeline ran
      expect(input.runAgent).toHaveBeenCalledTimes(1)
      expect(input.postTurn).toHaveBeenCalledTimes(1)
      expect(input.accumulateFriendTokens).toHaveBeenCalledTimes(1)

      // All tools returned in tool list (guardrails at exec time, not channel-level blocking)
      const toolsAvailable = getToolsForChannel(caps, undefined, context)
      const toolNames = toolsAvailable.map((t) => t.function.name)
      for (const localTool of LOCAL_TOOL_NAMES) {
        expect(toolNames).toContain(localTool)
      }
    })
  })

  // ── Scenario 6: Acquaintance in BB group WITHOUT family -> blocked ─

  describe("scenario 6: acquaintance in BB group without family", () => {
    it("blocks silently (no auto-reply, no agent turn)", async () => {
      const friend = makeFriend({ trustLevel: "acquaintance", name: "WorkBuddy" })
      const caps = getChannelCapabilities("bluebubbles")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        isGroupChat: true,
        groupHasFamilyMember: false,
        enforceTrustGate: (gateInput) =>
          enforceTrustGate({
            ...gateInput,
            bundleRoot,
            now: () => new Date("2026-03-10T10:10:00.000Z"),
          }),
      })

      const result = await handleInboundTurn(input)

      expect(result.gateResult.allowed).toBe(false)
      if (!result.gateResult.allowed) {
        expect(result.gateResult.reason).toBe("acquaintance_group_no_family")
        // No autoReply for group-no-family
        expect("autoReply" in result.gateResult).toBe(false)
      }
      expect(input.runAgent).not.toHaveBeenCalled()
    })
  })

  // ── Scenario 7: Stranger on Teams -> allowed, restricted tools ────

  describe("scenario 7: stranger on Teams", () => {
    it("allows through gate (closed sense), but tools are restricted", async () => {
      const friend = makeFriend({ trustLevel: "stranger", name: "NewHire" })
      const caps = getChannelCapabilities("teams")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "teams",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: makeStore(friend),
        provider: "aad",
        externalId: "aad-stranger-1",
        // Real trust gate — closed sense always allows
      })

      const result = await handleInboundTurn(input)

      // Gate allows (closed sense)
      expect(result.gateResult.allowed).toBe(true)
      // Pipeline ran
      expect(input.runAgent).toHaveBeenCalledTimes(1)
      expect(input.postTurn).toHaveBeenCalledTimes(1)

      // All tools returned in tool list (guardrails at exec time, not channel-level blocking)
      const toolsAvailable = getToolsForChannel(caps, undefined, context)
      const toolNames = toolsAvailable.map((t) => t.function.name)
      for (const localTool of LOCAL_TOOL_NAMES) {
        expect(toolNames).toContain(localTool)
      }
    })
  })

  // ── Scenario 8: CLI user -> no gate, full tools ───────────────────

  describe("scenario 8: CLI user", () => {
    it("no gate enforcement, full tools regardless of trust level", async () => {
      // Even a stranger on CLI gets full tools (local sense type)
      const friend = makeFriend({ trustLevel: "stranger", name: "TerminalUser" })
      const caps = getChannelCapabilities("cli")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "cli",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: makeStore(friend),
        // Real trust gate — CLI/local always allows
      })

      const result = await handleInboundTurn(input)

      // Gate allows
      expect(result.gateResult.allowed).toBe(true)
      // Full pipeline ran
      expect(input.runAgent).toHaveBeenCalledTimes(1)
      expect(input.postTurn).toHaveBeenCalledTimes(1)
      expect(input.accumulateFriendTokens).toHaveBeenCalledTimes(1)

      // Full tools — CLI is not a remote channel, so no blocking
      const toolsAvailable = getToolsForChannel(caps, undefined, context)
      const toolNames = toolsAvailable.map((t) => t.function.name)
      for (const localTool of LOCAL_TOOL_NAMES) {
        expect(toolNames).toContain(localTool)
      }
    })

    it("family on CLI also gets full tools", async () => {
      const friend = makeFriend({ trustLevel: "family", name: "Admin" })
      const caps = getChannelCapabilities("cli")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "cli",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: makeStore(friend),
      })

      const result = await handleInboundTurn(input)

      expect(result.gateResult.allowed).toBe(true)
      expect(input.runAgent).toHaveBeenCalledTimes(1)

      const toolsAvailable = getToolsForChannel(caps, undefined, context)
      const toolNames = toolsAvailable.map((t) => t.function.name)
      for (const localTool of LOCAL_TOOL_NAMES) {
        expect(toolNames).toContain(localTool)
      }
    })
  })

  // ── Scenario 9: ouro commands with --agent flag ───────────────────

  describe("scenario 9: ouro commands with --agent flag", () => {
    it("parses whoami --agent slugger", () => {
      const cmd = parseOuroCommand(["whoami", "--agent", "slugger"])
      expect(cmd).toEqual({ kind: "whoami", agent: "slugger" })
    })

    it("parses friend list --agent slugger", () => {
      const cmd = parseOuroCommand(["friend", "list", "--agent", "slugger"])
      expect(cmd).toEqual({ kind: "friend.list", agent: "slugger" })
    })

    it("parses friend show <id> --agent slugger", () => {
      const cmd = parseOuroCommand(["friend", "show", "abc-123", "--agent", "slugger"])
      expect(cmd).toEqual({ kind: "friend.show", friendId: "abc-123", agent: "slugger" })
    })

    it("parses session list --agent slugger", () => {
      const cmd = parseOuroCommand(["session", "list", "--agent", "slugger"])
      expect(cmd).toEqual({ kind: "session.list", agent: "slugger" })
    })

    it("parses whoami without --agent (no agent field)", () => {
      const cmd = parseOuroCommand(["whoami"])
      expect(cmd).toEqual({ kind: "whoami" })
      expect((cmd as any).agent).toBeUndefined()
    })

    it("parses friend create --name Bob --trust friend --agent slugger", () => {
      const cmd = parseOuroCommand(["friend", "create", "--name", "Bob", "--trust", "friend", "--agent", "slugger"])
      expect(cmd).toEqual({ kind: "friend.create", name: "Bob", trustLevel: "friend", agent: "slugger" })
    })
  })

  // ── Cross-scenario: friend on BB gets full tools (family equivalence) ─

  describe("cross-scenario: friend trust on BB", () => {
    it("friend on BB gets full tools same as family", async () => {
      const friend = makeFriend({ trustLevel: "friend", name: "BestFriend" })
      const caps = getChannelCapabilities("bluebubbles")
      const context: ResolvedContext = { friend, channel: caps }

      const input = makeIntegrationInput({
        channel: "bluebubbles",
        capabilities: caps,
        friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
        friendStore: makeStore(friend),
      })

      const result = await handleInboundTurn(input)

      expect(result.gateResult.allowed).toBe(true)
      expect(input.runAgent).toHaveBeenCalledTimes(1)

      const toolsAvailable = getToolsForChannel(caps, undefined, context)
      const toolNames = toolsAvailable.map((t) => t.function.name)
      for (const localTool of LOCAL_TOOL_NAMES) {
        expect(toolNames).toContain(localTool)
      }
    })
  })

  // ── Cross-scenario: gate + tools consistency matrix ───────────────

  describe("gate + tools consistency matrix", () => {
    const scenarios: Array<{
      label: string
      trustLevel: FriendRecord["trustLevel"]
      channel: Channel
      expectAllowed: boolean
      expectLocalTools: boolean
      isGroupChat?: boolean
      groupHasFamilyMember?: boolean
    }> = [
      // All tools are now always returned in the tool list (guardrails at exec time, not channel-level blocking)
      { label: "family on BB", trustLevel: "family", channel: "bluebubbles", expectAllowed: true, expectLocalTools: true },
      { label: "friend on BB", trustLevel: "friend", channel: "bluebubbles", expectAllowed: true, expectLocalTools: true },
      { label: "acquaintance on BB 1:1", trustLevel: "acquaintance", channel: "bluebubbles", expectAllowed: false, expectLocalTools: true },
      { label: "stranger on BB", trustLevel: "stranger", channel: "bluebubbles", expectAllowed: false, expectLocalTools: true },
      { label: "family on Teams", trustLevel: "family", channel: "teams", expectAllowed: true, expectLocalTools: true },
      { label: "stranger on Teams", trustLevel: "stranger", channel: "teams", expectAllowed: true, expectLocalTools: true },
      { label: "acquaintance on Teams", trustLevel: "acquaintance", channel: "teams", expectAllowed: true, expectLocalTools: true },
      { label: "family on CLI", trustLevel: "family", channel: "cli", expectAllowed: true, expectLocalTools: true },
      { label: "stranger on CLI", trustLevel: "stranger", channel: "cli", expectAllowed: true, expectLocalTools: true },
      { label: "acquaintance in BB group+family", trustLevel: "acquaintance", channel: "bluebubbles", expectAllowed: true, expectLocalTools: true, isGroupChat: true, groupHasFamilyMember: true },
    ]

    for (const s of scenarios) {
      it(`${s.label}: allowed=${s.expectAllowed}, localTools=${s.expectLocalTools}`, async () => {
        const friend = makeFriend({ trustLevel: s.trustLevel })
        const caps = getChannelCapabilities(s.channel)
        const context: ResolvedContext = { friend, channel: caps }

        const input = makeIntegrationInput({
          channel: s.channel,
          capabilities: caps,
          friendResolver: { resolve: vi.fn().mockResolvedValue(context) },
          friendStore: makeStore(friend),
          isGroupChat: s.isGroupChat,
          groupHasFamilyMember: s.groupHasFamilyMember,
          enforceTrustGate: (gateInput) =>
            enforceTrustGate({
              ...gateInput,
              bundleRoot,
              now: () => new Date("2026-03-10T10:20:00.000Z"),
            }),
        })

        const result = await handleInboundTurn(input)
        expect(result.gateResult.allowed).toBe(s.expectAllowed)

        if (s.expectAllowed) {
          expect(input.runAgent).toHaveBeenCalledTimes(1)
        } else {
          expect(input.runAgent).not.toHaveBeenCalled()
        }

        // Tool availability check
        const toolsAvailable = getToolsForChannel(caps, undefined, context)
        const toolNames = toolsAvailable.map((t) => t.function.name)
        for (const localTool of LOCAL_TOOL_NAMES) {
          if (s.expectLocalTools) {
            expect(toolNames).toContain(localTool)
          } else {
            expect(toolNames).not.toContain(localTool)
          }
        }
      })
    }
  })

  describe("step-limit auto-continuation end-to-end with real runAgent", () => {
    it("continues immediately after runAgent hits the hard step ceiling with progress and settles on the next turn", async () => {
      const { runAgent, MAX_PROVIDER_ITERATIONS } = await import("../../heart/core")
      const { STEP_LIMIT_AUTO_CONTINUE_PROMPT } = await import("../../senses/pipeline")
      const { patchRuntimeConfig, resetConfigCache } = await import("../../heart/config")

      const probeTool = {
        type: "function" as const,
        function: {
          name: "probe",
          description: "test probe",
          parameters: { type: "object", properties: { value: { type: "string" } }, required: ["value"], additionalProperties: false },
        },
      }
      const scriptedCalls = [
        ...Array.from({ length: MAX_PROVIDER_ITERATIONS }, (_, index) => ({
          id: `t1_call_${index + 1}`,
          name: "probe",
          arguments: JSON.stringify({ value: `step_${index + 1}` }),
        })),
        { id: "t1_settle", name: "settle", arguments: JSON.stringify({ answer: "part 1 complete; continuing", intent: "complete" }) },
        { id: "t2_call_1", name: "probe", arguments: JSON.stringify({ value: "final_step" }) },
        { id: "t2_settle", name: "settle", arguments: JSON.stringify({ answer: "all steps finished", intent: "complete" }) },
      ]
      let cursor = 0
      const runtime = {
        id: "minimax" as const,
        model: "minimax-text-01",
        client: {},
        capabilities: new Set<string>(),
        streamTurn: vi.fn(async () => ({
          content: "",
          toolCalls: [scriptedCalls[cursor++]!],
          outputItems: [],
          usage: usageData,
        })),
        appendToolOutput: vi.fn(),
        resetTurnState: vi.fn(),
        ping: vi.fn(async () => undefined),
        classifyError: vi.fn(() => "unknown" as const),
      }
      const execTool = vi.fn(async () => "ok")
      const sessionMessages: ChatCompletionMessageParam[] = [{ role: "system", content: "You are helpful." }]
      const callbacks = { ...makeCallbacks(), onClearText: vi.fn() }

      patchRuntimeConfig({ context: { maxStepsPerTurn: MAX_PROVIDER_ITERATIONS, maxAutoContinuations: 2 } } as any)
      try {
        const result = await handleInboundTurn(makeIntegrationInput({
          channel: "cli",
          messages: [{ role: "user", content: "finish the long hands-on task" }],
          callbacks,
          sessionLoader: { loadOrCreate: vi.fn().mockResolvedValue({ messages: sessionMessages, sessionPath: "/tmp/test-session.json" }) },
          runAgent: (msgs, cb, ch, sig, opts) => runAgent(msgs, cb, ch, sig, {
            ...opts,
            providerRuntimeOverride: runtime as any,
            skipKeptNotes: true,
            tools: [probeTool],
            execTool,
          }),
        }))

        expect(result.turnOutcome).toBe("settled")
        expect(result.autoContinuations).toBe(1)
        expect(result.completion?.answer).toBe("all steps finished")
        expect(execTool).toHaveBeenCalledTimes(MAX_PROVIDER_ITERATIONS)
        expect(callbacks.onClearText).toHaveBeenCalled()
        expect(sessionMessages.some((m) => m.role === "user" && m.content === STEP_LIMIT_AUTO_CONTINUE_PROMPT)).toBe(true)
      } finally {
        resetConfigCache()
      }
    })
  })
})
