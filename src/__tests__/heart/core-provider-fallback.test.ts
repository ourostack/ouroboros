import { tmpdir } from "node:os"
import { join } from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

// Fake providers inject credit, auth, 429/overload and network errors so the turn's automatic fallback is exercised end to end.

function defaultReadFileSync(filePath: any, _encoding?: any): string {
  const p = String(filePath)
  if (p.endsWith("SOUL.md")) return "mock soul"
  if (p.endsWith("IDENTITY.md")) return "mock identity"
  if (p.endsWith("LORE.md")) return "mock lore"
  if (p.endsWith("FRIENDS.md")) return "mock friends"
  if (p.endsWith("package.json")) return JSON.stringify({ name: "other" })
  return ""
}

vi.mock("fs", async () => {
  const actual = await vi.importActual<typeof import("node:fs")>("node:fs")
  return {
  existsSync: vi.fn(),
  readFileSync: vi.fn((filePath, encoding) => String(filePath).endsWith("readiness.json")
    ? actual.readFileSync(filePath, encoding)
    : defaultReadFileSync(filePath, encoding)),
  writeFileSync: vi.fn((filePath, ...args) => {
    if (String(filePath).endsWith("readiness.json")) actual.writeFileSync(filePath, ...args)
  }),
  readdirSync: vi.fn(),
  mkdirSync: vi.fn((filePath, options) => {
    if (String(filePath).endsWith("providers")) return actual.mkdirSync(filePath, options)
  }),
  }
})

vi.mock("child_process", () => ({
  execSync: vi.fn(),
  spawnSync: vi.fn(),
}))

vi.mock("../../repertoire/skills", () => ({
  listSkills: vi.fn(),
  loadSkill: vi.fn(),
}))

const OPUS = { provider: "anthropic" as const, model: "claude-opus-5-5" }
const SONNET = { provider: "anthropic" as const, model: "claude-sonnet-5-5" }
const MINIMAX = { provider: "minimax" as const, model: "MiniMax-M3" }

vi.mock("../../heart/identity", () => ({
  loadAgentConfig: vi.fn(),
  DEFAULT_AGENT_CONTEXT: { maxTokens: 80_000, contextMargin: 20 },
  getAgentName: vi.fn(() => "testagent"),
  getAgentRoot: vi.fn(() => "/mock/repo/testagent"),
  getRepoRoot: vi.fn(() => "/mock/repo"),
  resetIdentity: vi.fn(),
}))

vi.mock("../../heart/daemon/socket-client", () => ({
  DEFAULT_DAEMON_SOCKET_PATH: "/tmp/ouroboros-test-mock.sock",
  sendDaemonCommand: vi.fn().mockResolvedValue({ ok: true }),
  checkDaemonSocketAlive: vi.fn().mockResolvedValue(false),
  requestInnerWake: vi.fn().mockResolvedValue(null),
}))

const mockOpenAICreate = vi.fn()
vi.mock("openai", () => {
  class MockOpenAI {
    chat = { completions: { create: mockOpenAICreate } }
    responses = { create: vi.fn() }
    constructor(_opts?: any) {}
  }
  return { default: MockOpenAI, AzureOpenAI: MockOpenAI }
})

const mockAnthropicCreate = vi.fn()
vi.mock("@anthropic-ai/sdk", () => {
  class MockAnthropic {
    messages = { create: mockAnthropicCreate }
    constructor(_opts?: any) {}
  }
  return { default: MockAnthropic }
})

const credentialRecords = vi.hoisted(() => ({ missing: new Set<string>(), primaryKey: "anthropic-test-key", extra: {} as Record<string, string | number> }))
const mockRefreshPool = vi.hoisted(() => vi.fn(async () => ({ ok: true })))
vi.mock("../../heart/provider-credentials", async () => {
  const actual = await vi.importActual<typeof import("../../heart/provider-credentials")>("../../heart/provider-credentials")
  return {
    ...actual,
    readProviderCredentialRecord: vi.fn(async (_agent: string, provider: string) => {
      if (credentialRecords.missing.has(provider)) return { ok: false, reason: "missing", poolPath: "vault:testagent:providers/*", error: `no ${provider} credentials` }
      return {
        ok: true,
        poolPath: "vault:testagent:providers/*",
        record: actual.createProviderCredentialRecord({
          provider: provider as any,
          credentials: provider === "anthropic"
            ? { apiKey: credentialRecords.primaryKey, ...credentialRecords.extra }
            : { apiKey: `${provider}-test-key` },
          config: {},
          provenance: { source: "manual" },
          now: new Date("2026-11-15T00:00:00.000Z"),
        }),
      }
    }),
    refreshProviderCredentialPool: mockRefreshPool,
  }
})

const mockEmitNervesEvent = vi.fn()
vi.mock("../../nerves/runtime", async () => {
  const actual = await vi.importActual<typeof import("../../nerves/runtime")>("../../nerves/runtime")
  return {
    ...actual,
    emitNervesEvent: (...args: any[]) => {
      mockEmitNervesEvent(...args)
      return (actual as any).emitNervesEvent(...args)
    },
  }
})

vi.mock("../../mind/note-search", () => ({
  injectNoteSearchContext: vi.fn().mockResolvedValue(undefined),
}))

import * as identity from "../../heart/identity"
import type { ChannelCallbacks } from "../../heart/core"
import { coolDownProviderEntry, setProviderFallbackOwnerNotifier } from "../../heart/provider-fallback"
import { clearProviderReadinessCache, readProviderLaneReadiness, recordProviderLaneReadiness } from "../../heart/provider-readiness-cache"
import { createProviderCredentialRecord, readProviderCredentialRecord } from "../../heart/provider-credentials"

function setConfig(providerFallback?: Array<{ provider: "minimax" | "anthropic"; model: string }>): void {
  vi.mocked(identity.loadAgentConfig).mockReturnValue({
    name: "testagent",
    humanFacing: OPUS,
    agentFacing: SONNET,
    ...(providerFallback ? { providerFallback } : {}),
  } as any)
}

function openAIStream(text: string) {
  return {
    [Symbol.asyncIterator]: async function* () {
      yield { choices: [{ delta: { content: text } }] }
    },
  }
}

function anthropicStream(text: string) {
  return {
    [Symbol.asyncIterator]: async function* () {
      yield { type: "content_block_delta", delta: { type: "text_delta", text } }
      yield { type: "message_delta", usage: { input_tokens: 1, output_tokens: 1 } }
    },
  }
}

function httpError(message: string, status?: number): Error {
  return Object.assign(new Error(message), status === undefined ? {} : { status })
}

const CREDIT = () => httpError("400 Your credit balance is too low to access the Anthropic API.", 400)

function makeCallbacks(): ChannelCallbacks & { text: string[]; errors: Array<{ message: string; severity: string }> } {
  const text: string[] = []
  const errors: Array<{ message: string; severity: string }> = []
  return {
    text,
    errors,
    onModelStart: vi.fn(),
    onModelStreamStart: vi.fn(),
    onTextChunk: (chunk: string) => { text.push(chunk) },
    onReasoningChunk: vi.fn(),
    onToolStart: vi.fn(),
    onToolEnd: vi.fn(),
    onError: (error: Error, severity: string) => { errors.push({ message: error.message, severity }) },
    onClearText: vi.fn(),
    flushNow: vi.fn(),
  } as any
}

function eventsNamed(name: string): any[] {
  return mockEmitNervesEvent.mock.calls.map(([event]) => event).filter((event) => event.event === name)
}

async function runTurn(channel?: "inner") {
  const { runAgent } = await import("../../heart/core")
  const callbacks = makeCallbacks()
  const result = await runAgent([{ role: "system", content: "sys" }, { role: "user", content: "hi" }], callbacks, channel)
  return { result, callbacks }
}

async function runTurnWithTimers(channel?: "inner") {
  const { runAgent } = await import("../../heart/core")
  const callbacks = makeCallbacks()
  const promise = runAgent([{ role: "system", content: "sys" }, { role: "user", content: "hi" }], callbacks, channel)
  for (let i = 0; i < 12; i += 1) await vi.advanceTimersByTimeAsync(2100)
  return { result: await promise, callbacks }
}

describe("automatic provider fallback within a turn", () => {
  const notices: Array<{ noticeId: string; text: string }> = []

  beforeEach(async () => {
    clearProviderReadinessCache()
    mockEmitNervesEvent.mockClear()
    mockOpenAICreate.mockReset()
    mockAnthropicCreate.mockReset()
    mockRefreshPool.mockReset().mockResolvedValue({ ok: true })
    credentialRecords.missing.clear()
    credentialRecords.primaryKey = "anthropic-test-key"
    credentialRecords.extra = {}
    notices.length = 0
    const fs = await vi.importActual<typeof import("node:fs")>("node:fs")
    const root = fs.mkdtempSync(join(tmpdir(), "turn-fallback-"))
    fs.mkdirSync(join(root, "state"))
    vi.mocked(identity.getAgentRoot).mockReturnValue(root)
    setProviderFallbackOwnerNotifier((_root, _agent, notice) => { notices.push(notice) })
    const core = await import("../../heart/core")
    core.resetProviderRuntime()
  }, 60_000)

  afterEach(() => {
    vi.useRealTimers()
    setProviderFallbackOwnerNotifier(null)
  })

  it.each(["outward", "inner"] as const)("updates %s readiness from real turns and recovers after the primary answers", async (lane) => {
    vi.useFakeTimers({ toFake: ["Date"] })
    vi.setSystemTime(new Date("2026-11-15T12:00:00.000Z"))
    setConfig([MINIMAX])
    const binding = lane === "outward" ? OPUS : SONNET
    const credential = createProviderCredentialRecord({
      provider: "anthropic",
      credentials: { apiKey: "anthropic-test-key" },
      config: {},
      provenance: { source: "manual" },
      now: new Date("2026-11-15T00:00:00.000Z"),
    })
    const lookup = { agentName: "testagent", agentRoot: identity.getAgentRoot(), lane, ...binding, credentialRevision: credential.revision }
    const channel = lane === "inner" ? "inner" : undefined
    recordProviderLaneReadiness({ ...lookup, status: "ready", checkedAt: new Date().toISOString() })
    mockAnthropicCreate.mockResolvedValue(anthropicStream("primary healthy"))
    await runTurn(channel)
    clearProviderReadinessCache()
    expect(readProviderLaneReadiness(lookup)).toMatchObject({ status: "ready" })

    vi.setSystemTime(new Date("2026-11-15T12:00:01.000Z"))
    mockAnthropicCreate.mockRejectedValue(CREDIT())
    mockOpenAICreate.mockResolvedValue(openAIStream("backup answered"))
    const backup = await runTurn(channel)
    expect(backup.callbacks.text.join("")).toContain("backup answered")
    clearProviderReadinessCache()
    expect(readProviderLaneReadiness(lookup)).toMatchObject({
      status: "failed", error: expect.stringContaining("credit"), backup: MINIMAX,
    })
    expect(readProviderLaneReadiness({ ...lookup, lane: lane === "outward" ? "inner" : "outward" })).toBeNull()

    vi.setSystemTime(new Date("2026-11-15T12:00:02.000Z"))
    mockOpenAICreate.mockRejectedValue(httpError("401 backup refused", 401))
    expect((await runTurn(channel)).result.outcome).toBe("errored")
    clearProviderReadinessCache()
    const unavailable = readProviderLaneReadiness(lookup)
    expect(unavailable).toMatchObject({ status: "failed", error: expect.stringContaining("credit") })
    expect(unavailable?.backup).toBeUndefined()

    vi.setSystemTime(new Date("2026-11-15T13:00:03.000Z"))
    mockAnthropicCreate.mockResolvedValue(anthropicStream("primary recovered"))
    expect((await runTurn(channel)).callbacks.text.join("")).toContain("primary recovered")
    clearProviderReadinessCache()
    const recovered = readProviderLaneReadiness(lookup)
    expect(recovered).toMatchObject({ status: "ready" })
    expect(recovered?.error).toBeUndefined()
    expect(recovered?.backup).toBeUndefined()
  }, 20_000)

  it.each(["outward", "inner"] as const)("uses refreshed credentials with empty optional secrets for %s readiness and redaction", async (lane) => {
    vi.useFakeTimers()
    setConfig()
    const channel = lane === "inner" ? "inner" : undefined
    const currentReadiness = async () => {
      const credential = await readProviderCredentialRecord("testagent", "anthropic")
      if (!credential.ok) throw new Error(credential.error)
      clearProviderReadinessCache()
      return readProviderLaneReadiness({
        agentRoot: identity.getAgentRoot(), agentName: "testagent", lane,
        ...(lane === "outward" ? OPUS : SONNET), credentialRevision: credential.record.revision,
      })
    }
    mockRefreshPool.mockImplementation(async () => {
      credentialRecords.primaryKey = "refreshed-test-key"
      credentialRecords.extra = { expiresAt: 123, optionalToken: "" }
      return { ok: true }
    })
    mockAnthropicCreate.mockRejectedValueOnce(httpError("401 expired key", 401)).mockResolvedValue(anthropicStream("refreshed primary"))
    await runTurnWithTimers(channel)
    expect(await currentReadiness()).toMatchObject({ status: "ready" })

    mockAnthropicCreate.mockRejectedValue(httpError("401 rejected refreshed-test-key", 401))
    await runTurnWithTimers(channel)
    const failed = await currentReadiness()
    expect(failed).toMatchObject({ status: "failed", error: expect.stringContaining("401 rejected") })
    expect(failed?.backup).toBeUndefined()
    expect(JSON.stringify(failed)).not.toContain("refreshed-test-key")

    setConfig([MINIMAX])
    mockOpenAICreate.mockResolvedValue(openAIStream("backup after refresh"))
    expect((await runTurnWithTimers(channel)).callbacks.text.join("")).toContain("backup after refresh")
    const backedUp = await currentReadiness()
    expect(backedUp).toMatchObject({ status: "failed", backup: MINIMAX })
    expect(JSON.stringify(backedUp)).not.toContain("refreshed-test-key")
  })

  it.each(["outward", "inner"] as const)("preserves the last verified %s backup when the next turn is cancelled", async (lane) => {
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValue(CREDIT())
    mockOpenAICreate.mockResolvedValue(openAIStream("verified backup"))
    await runTurn(lane === "inner" ? "inner" : undefined)
    const fs = await vi.importActual<typeof import("node:fs")>("node:fs")
    const file = join(identity.getAgentRoot(), "state", "providers", "readiness.json")
    const before = fs.readFileSync(file, "utf8")
    const { runAgent } = await import("../../heart/core")
    const controller = new AbortController()
    controller.abort()
    await runAgent([{ role: "user", content: "cancelled" }], makeCallbacks(), lane === "inner" ? "inner" : undefined, controller.signal)
    expect(fs.readFileSync(file, "utf8")).toBe(before)

    const pending = new AbortController()
    mockOpenAICreate.mockImplementation(async () => {
      pending.abort()
      throw Object.assign(new Error("cancelled stream"), { name: "AbortError" })
    })
    await runAgent([{ role: "user", content: "cancel while streaming" }], makeCallbacks(), lane === "inner" ? "inner" : undefined, pending.signal)
    expect(fs.readFileSync(file, "utf8")).toBe(before)
  })

  it("does not fail an answered turn if recording readiness fails", async () => {
    setConfig()
    const fs = await import("fs")
    vi.mocked(fs.writeFileSync).mockImplementationOnce(() => { throw new Error("readiness disk refused") })
    mockAnthropicCreate.mockResolvedValue(anthropicStream("answer stands"))
    const turn = await runTurn()
    expect(turn.callbacks.text.join("")).toContain("answer stands")
    expect(turn.result.error).toBeUndefined()
    expect(eventsNamed("engine.provider_readiness_error")).toMatchObject([{
      meta: { lane: "outward", error: "Error: readiness disk refused" },
    }])
  })

  it("answers on MiniMax when Claude is out of credit, without asking anyone, and skips Claude on the next turn", async () => {
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValue(CREDIT())
    mockOpenAICreate.mockResolvedValue(openAIStream("answered by the backup"))

    const first = await runTurn()
    expect(first.result.outcome).not.toBe("errored")
    expect(first.result.error).toBeUndefined()
    expect(first.callbacks.text.join("")).toContain("answered by the backup")
    expect(first.callbacks.errors.filter((error) => error.severity === "terminal")).toEqual([])
    // Spent credit is not retried on the same account, and Sonnet shares that account, so it is skipped too.
    expect(mockAnthropicCreate).toHaveBeenCalledTimes(1)
    expect(eventsNamed("engine.provider_fallback")).toEqual([expect.objectContaining({
      meta: expect.objectContaining({ fromProvider: "anthropic", fromModel: "claude-opus-5-5", toProvider: "minimax", toModel: "MiniMax-M3", classification: "usage-limit", lane: "outward" }),
    })])
    expect(eventsNamed("engine.provider_served").at(-1)).toEqual(expect.objectContaining({
      meta: expect.objectContaining({ provider: "minimax", fallback: true }),
    }))
    expect(notices).toHaveLength(1)
    expect(notices[0].text).toContain("out of credit")

    const second = await runTurn()
    expect(second.callbacks.text.join("")).toContain("answered by the backup")
    expect(mockAnthropicCreate).toHaveBeenCalledTimes(1)
    expect(notices).toHaveLength(1)
  })

  it("moves from an overloaded Opus to Sonnet after the usual retries", async () => {
    vi.useFakeTimers()
    setConfig([MINIMAX])
    mockAnthropicCreate.mockImplementation(async (params: any) => {
      if (params.model === "claude-opus-5-5") throw httpError("529 overloaded_error", 529)
      return anthropicStream("sonnet here")
    })

    const { result, callbacks } = await runTurnWithTimers()
    expect(result.outcome).not.toBe("errored")
    expect(callbacks.text.join("")).toContain("sonnet here")
    const models = mockAnthropicCreate.mock.calls.map(([params]) => params.model)
    expect(models.filter((model) => model === "claude-opus-5-5")).toHaveLength(3)
    expect(models.at(-1)).toBe("claude-sonnet-5-5")
    expect(mockOpenAICreate).not.toHaveBeenCalled()
    expect(eventsNamed("engine.provider_fallback")[0].meta).toEqual(expect.objectContaining({ classification: "server-error", toModel: "claude-sonnet-5-5" }))
  })

  it("rebuilds the backup, not the primary, when the backup itself needs a retry", async () => {
    vi.useFakeTimers()
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValue(httpError("401 invalid x-api-key", 401))
    let minimaxCalls = 0
    mockOpenAICreate.mockImplementation(async () => {
      minimaxCalls += 1
      if (minimaxCalls === 1) throw Object.assign(new Error("fetch failed"), { code: "ECONNRESET" })
      return openAIStream("minimax after a blip")
    })

    const { result, callbacks } = await runTurnWithTimers()
    expect(result.outcome).not.toBe("errored")
    expect(callbacks.text.join("")).toContain("minimax after a blip")
    expect(mockRefreshPool).toHaveBeenCalledWith("testagent", expect.objectContaining({ providers: ["minimax"] }))
    // Auth failure benches the whole Anthropic account: Opus retried with refreshes, Sonnet skipped.
    expect(mockAnthropicCreate.mock.calls.map(([params]) => params.model)).toEqual(["claude-opus-5-5", "claude-opus-5-5", "claude-opus-5-5"])
  })

  it("keeps the ask-to-switch path only when every entry in the chain failed", async () => {
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValue(CREDIT())
    mockOpenAICreate.mockRejectedValue(httpError("401 invalid api key", 401))
    vi.useFakeTimers()

    const { result, callbacks } = await runTurnWithTimers()
    expect(result.outcome).toBe("errored")
    expect(result.errorClassification).toBe("auth-failure")
    expect(result.askingAgainWontHelp).toBe(true)
    expect(callbacks.errors.filter((error) => error.severity === "terminal")).toHaveLength(1)
    expect(eventsNamed("engine.provider_served")).toEqual([])
    // Nobody got an answer, and waiting won't fix credit or a key, so the owner hears it without a model.
    expect(eventsNamed("engine.provider_chain_failed")).toHaveLength(1)
    expect(notices).toEqual([expect.objectContaining({ text: expect.stringContaining("I can't answer anyone right now: Claude is out of credit or over its usage limit, and MiniMax is") })])
  })

  it("tells the owner when MiniMax, both the main model and the backup, has no balance left", async () => {
    vi.mocked(identity.loadAgentConfig).mockReturnValue({ name: "testagent", humanFacing: MINIMAX, agentFacing: MINIMAX, providerFallback: [MINIMAX] } as any)
    mockOpenAICreate.mockRejectedValue(httpError("insufficient balance (1008)", 429))
    vi.useFakeTimers()

    for (let turn = 0; turn < 2; turn += 1) {
      const { result } = await runTurnWithTimers()
      expect(result.errorClassification).toBe("usage-limit")
      expect(result.askingAgainWontHelp).toBe(true)
    }
    expect(notices).toEqual([expect.objectContaining({ text: "I can't answer anyone right now: MiniMax is out of credit or over its usage limit. I keep trying, and I answer again as soon as one of them does." })])
  })

  it.each([
    ["is out of credit", () => httpError("insufficient balance (1008)", 429)],
    ["refuses the key", () => httpError("401 invalid api key", 401)],
  ])("says asking again won't help when the only provider %s", async (_name, error) => {
    vi.mocked(identity.loadAgentConfig).mockReturnValue({ name: "testagent", humanFacing: MINIMAX, agentFacing: MINIMAX } as any)
    mockOpenAICreate.mockRejectedValue(error())
    vi.useFakeTimers()

    expect((await runTurnWithTimers()).result.askingAgainWontHelp).toBe(true)
  })

  it.each([
    ["is overloaded", () => httpError("overloaded", 529)],
    ["is throttling", () => httpError("rate limit exceeded", 429)],
    ["can't be reached", () => Object.assign(new Error("fetch failed"), { code: "ECONNRESET" })],
  ])("leaves asking again open when the only provider %s", async (_name, error) => {
    vi.mocked(identity.loadAgentConfig).mockReturnValue({ name: "testagent", humanFacing: MINIMAX, agentFacing: MINIMAX } as any)
    mockOpenAICreate.mockRejectedValue(error())
    vi.useFakeTimers()

    const { result } = await runTurnWithTimers()
    expect(result.outcome).toBe("errored")
    expect(result.askingAgainWontHelp).toBeUndefined()
  })

  it("leaves asking again open when another chat benches the backup for an outage during the turn", async () => {
    setConfig([MINIMAX])
    mockAnthropicCreate.mockImplementation(async () => {
      coolDownProviderEntry(identity.getAgentRoot(), MINIMAX, "server-error", httpError("overloaded", 529))
      throw CREDIT()
    })

    const { result } = await runTurn()
    expect(result.errorClassification).toBe("usage-limit")
    expect(mockOpenAICreate).not.toHaveBeenCalled()
    expect(result.askingAgainWontHelp).toBeUndefined()
  })

  it.each([
    ["in the same turn", {}],
    ["in the same turn, with a wait shorter than the turn", { headers: { "retry-after": "0.001" } }],
  ])("leaves asking again open when the main model is only overloaded %s", async (_name, extra) => {
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValue(Object.assign(httpError("overloaded", 529), extra))
    mockOpenAICreate.mockRejectedValue(httpError("insufficient balance (1008)", 429))
    vi.useFakeTimers()

    for (let turn = 0; turn < 2; turn += 1) {
      const { result } = await runTurnWithTimers()
      expect(result.errorClassification).toBeDefined()
      expect(result.askingAgainWontHelp).toBeUndefined()
    }
  })

  it.each([
    ["is still benched", 0],
    ["comes off the bench during the turn", 600_000],
  ])("leaves asking again open when an earlier turn benched the main model for an outage and it %s", async (_name, turnMs) => {
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValue(httpError("overloaded", 529))
    mockOpenAICreate.mockImplementation(async () => openAIStream("minimax here"))
    vi.useFakeTimers()
    expect((await runTurnWithTimers()).result.outcome).not.toBe("errored")
    const claudeCalls = mockAnthropicCreate.mock.calls.length

    mockOpenAICreate.mockImplementation(async () => {
      vi.setSystemTime(Date.now() + turnMs)
      throw httpError("insufficient balance (1008)", 429)
    })
    const { result } = await runTurnWithTimers()
    expect(result.errorClassification).toBe("usage-limit")
    expect(mockAnthropicCreate.mock.calls.length).toBe(claudeCalls)
    expect(result.askingAgainWontHelp).toBeUndefined()
  })

  it("skips a fallback entry with no credentials", async () => {
    setConfig([MINIMAX])
    credentialRecords.missing.add("minimax")
    mockAnthropicCreate.mockRejectedValue(CREDIT())

    const { result } = await runTurn()
    expect(result.outcome).toBe("errored")
    expect(result.errorClassification).toBe("usage-limit")
    expect(eventsNamed("engine.provider_fallback_unavailable")[0].meta).toEqual(expect.objectContaining({ provider: "minimax" }))
  })

  it("does not fall back without providerFallback in agent.json", async () => {
    vi.useFakeTimers()
    setConfig()
    mockAnthropicCreate.mockResolvedValue(anthropicStream("healthy before failure"))
    await runTurnWithTimers()
    mockEmitNervesEvent.mockClear()
    mockAnthropicCreate.mockRejectedValue(CREDIT())
    mockOpenAICreate.mockResolvedValue(openAIStream("should not be used"))

    const { result } = await runTurnWithTimers()
    expect(result.outcome).toBe("errored")
    expect(mockOpenAICreate).not.toHaveBeenCalled()
    expect(eventsNamed("engine.provider_fallback")).toEqual([])
    expect(eventsNamed("engine.provider_served")).toEqual([])
    const fs = await vi.importActual<typeof import("node:fs")>("node:fs")
    const durable = JSON.parse(fs.readFileSync(join(identity.getAgentRoot(), "state", "providers", "readiness.json"), "utf8"))
    expect(durable.lanes.outward).toMatchObject({ status: "failed", error: expect.stringContaining("credit") })
    expect(durable.lanes.outward.backup).toBeUndefined()
  })

  it("keeps the provider failure reason without persisting an echoed credential", async () => {
    vi.useFakeTimers()
    setConfig()
    mockAnthropicCreate.mockRejectedValue(httpError("400 Your credit balance is too low; key=anthropic-test-key", 400))
    await runTurnWithTimers()
    const fs = await vi.importActual<typeof import("node:fs")>("node:fs")
    const saved = fs.readFileSync(join(identity.getAgentRoot(), "state", "providers", "readiness.json"), "utf8")
    expect(saved).toContain("credit balance is too low")
    expect(saved).not.toContain("anthropic-test-key")
  })

  it("does not fall back on an error that is not the provider's fault", async () => {
    vi.useFakeTimers()
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValue(httpError("400 invalid_request_error: messages: field required", 400))
    mockOpenAICreate.mockResolvedValue(openAIStream("should not be used"))

    const { result } = await runTurnWithTimers()
    expect(result.outcome).toBe("errored")
    expect(result.errorClassification).toBe("unknown")
    expect(mockOpenAICreate).not.toHaveBeenCalled()
  })

  const minimaxFirst = (providerFallback?: Array<typeof OPUS>) => vi.mocked(identity.loadAgentConfig).mockReturnValue({
    name: "testagent", humanFacing: MINIMAX, agentFacing: MINIMAX, ...(providerFallback ? { providerFallback } : {}),
  } as any)
  const minimaxSends = (...chunks: unknown[]) => mockOpenAICreate.mockImplementation(async () => (async function* () { yield* chunks })())

  it("answers on Claude when MiniMax says in base_resp that its balance is spent", async () => {
    minimaxFirst([OPUS])
    minimaxSends({ base_resp: { status_code: 1008, status_msg: "insufficient balance" } })
    mockAnthropicCreate.mockResolvedValue(anthropicStream("answered by the backup"))

    const { result, callbacks } = await runTurn()
    expect(result.outcome).not.toBe("errored")
    expect(callbacks.text.join("")).toContain("answered by the backup")
    expect(mockOpenAICreate).toHaveBeenCalledTimes(1)
    expect(notices).toHaveLength(1)
    expect(notices[0].text).toContain("out of credit")
  })

  it("doesn't blame the request when MiniMax refuses its key with a 400", async () => {
    vi.useFakeTimers()
    minimaxFirst([OPUS])
    mockOpenAICreate.mockRejectedValue(Object.assign(httpError("invalid API Key (2049)", 400), { refusalCode: 2049 }))
    mockAnthropicCreate.mockResolvedValue(anthropicStream("answered by the backup"))

    expect((await runTurnWithTimers()).callbacks.text.join("")).toContain("answered by the backup")
    expect(eventsNamed("engine.rejected_request_recovered")).toEqual([])
    expect(notices[0].text).toContain("rejecting its key")
  })

  it("doesn't trim a long chat when MiniMax says its credit is spent with a 400", async () => {
    minimaxFirst([OPUS])
    mockOpenAICreate.mockRejectedValue(Object.assign(httpError("insufficient balance (1008)", 400), { refusalCode: 1008 }))
    mockAnthropicCreate.mockResolvedValue(anthropicStream("answered by the backup"))

    const { runAgent } = await import("../../heart/core")
    const callbacks = makeCallbacks()
    await runAgent([{ role: "system", content: "sys" }, { role: "user", content: "a long chat ".repeat(60_000) }], callbacks)
    expect(callbacks.text.join("")).toContain("answered by the backup")
    expect(mockOpenAICreate).toHaveBeenCalledTimes(1)
    expect(callbacks.errors.map((error) => error.message)).not.toContain("context trimmed, retrying...")
  })

  it("answers on Claude when MiniMax keeps sending nothing, and says so when there is no backup", async () => {
    vi.useFakeTimers()
    minimaxFirst([OPUS])
    minimaxSends()
    mockAnthropicCreate.mockResolvedValue(anthropicStream("answered by the backup"))
    expect((await runTurnWithTimers()).callbacks.text.join("")).toContain("answered by the backup")

    const core = await import("../../heart/core")
    core.resetProviderRuntime()
    minimaxFirst()
    const alone = await runTurnWithTimers()
    expect(alone.result.outcome).toBe("errored")
    expect(alone.callbacks.errors.at(-1)).toEqual({ message: "the model's reply had nothing in it", severity: "terminal" })
  })

  it("starts on the backup while the primary cools down, and moves back by itself when it recovers", async () => {
    vi.useFakeTimers({ toFake: ["Date"] })
    vi.setSystemTime(new Date("2026-11-15T12:00:00.000Z"))
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValueOnce(CREDIT()).mockResolvedValue(anthropicStream("claude is back"))
    mockOpenAICreate.mockResolvedValue(openAIStream("backup"))

    await runTurn()
    expect(eventsNamed("engine.provider_served").at(-1).meta.provider).toBe("minimax")

    vi.setSystemTime(new Date("2026-11-15T13:00:01.000Z"))
    const later = await runTurn()
    expect(later.callbacks.text.join("")).toContain("claude is back")
    expect(eventsNamed("engine.provider_served").at(-1).meta).toEqual(expect.objectContaining({ provider: "anthropic", fallback: false }))
    expect(eventsNamed("engine.provider_fallback_recovered")).toHaveLength(1)
    expect(notices).toHaveLength(1)
  })

  it("uses the inner lane's own chain", async () => {
    setConfig([MINIMAX])
    mockAnthropicCreate.mockRejectedValue(CREDIT())
    mockOpenAICreate.mockResolvedValue(openAIStream("private-lane backup"))

    const { result } = await runTurn("inner")
    expect(result.outcome).not.toBe("errored")
    expect(mockAnthropicCreate.mock.calls[0][0].model).toBe("claude-sonnet-5-5")
    expect(eventsNamed("engine.provider_served").at(-1).meta).toEqual(expect.objectContaining({ lane: "inner", provider: "minimax" }))
  })
})
