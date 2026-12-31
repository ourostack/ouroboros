import type OpenAI from "openai"
import { beforeEach, describe, expect, it, vi } from "vitest"

function defaultReadFileSync(filePath: any, _encoding?: any): string {
  const p = String(filePath)
  if (p.endsWith("SOUL.md")) return "mock soul"
  if (p.endsWith("IDENTITY.md")) return "mock identity"
  if (p.endsWith("LORE.md")) return "mock lore"
  if (p.endsWith("FRIENDS.md")) return "mock friends"
  if (p.endsWith("package.json")) return JSON.stringify({ name: "ouro" })
  return ""
}

vi.mock("fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("fs")>()
  return {
    ...actual,
    existsSync: vi.fn(),
    readFileSync: vi.fn(defaultReadFileSync),
    writeFileSync: vi.fn(),
    readdirSync: vi.fn(() => []),
    mkdirSync: vi.fn(),
    rmSync: vi.fn(),
  }
})

vi.mock("child_process", () => ({
  execSync: vi.fn(),
  spawnSync: vi.fn(),
}))

vi.mock("../../repertoire/skills", () => ({
  listSkills: vi.fn(() => []),
  loadSkill: vi.fn(),
}))

const mockLoadAgentConfig = vi.hoisted(() => vi.fn())
const mockInjectKeptNotes = vi.hoisted(() => vi.fn())
const mockBuildSystem = vi.hoisted(() => vi.fn(async () => ({ stable: "core system prompt", volatile: "current turn state" })))
vi.mock("../../heart/identity", () => ({
  loadAgentConfig: (...args: any[]) => mockLoadAgentConfig(...args),
  DEFAULT_AGENT_CONTEXT: { maxTokens: 120, contextMargin: 20 },
  getAgentName: vi.fn(() => "testagent"),
  getAgentRoot: vi.fn(() => "/mock/repo/testagent"),
  getRepoRoot: vi.fn(() => "/mock/repo"),
  resetIdentity: vi.fn(),
  HARNESS_CANONICAL_REPO_URL: "https://github.com/ourostack/ouroboros.git",
}))

vi.mock("../../heart/daemon/runtime-mode", () => ({
  detectRuntimeMode: vi.fn(() => "dev"),
}))

vi.mock("../../heart/daemon/socket-client", () => ({
  DEFAULT_DAEMON_SOCKET_PATH: "/tmp/ouroboros-test-mock.sock",
  sendDaemonCommand: vi.fn().mockResolvedValue({ ok: true }),
  checkDaemonSocketAlive: vi.fn().mockResolvedValue(false),
  requestInnerWake: vi.fn().mockResolvedValue(null),
}))

vi.mock("@ouro.bot/friends", async () => {
  const actual = await vi.importActual<typeof import("@ouro.bot/friends")>("@ouro.bot/friends")
  return {
    ...actual,
    getChannelCapabilities: vi.fn(() => ({
      channel: "cli",
      availableIntegrations: [],
      supportsMarkdown: true,
      supportsStreaming: true,
      supportsRichCards: false,
    })),
    isRemoteChannel: vi.fn(() => false),
    channelToFacing: vi.fn(() => "human"),
  }
})

vi.mock("../../mind/first-impressions", () => ({
  getFirstImpressions: vi.fn(() => null),
}))

vi.mock("../../mind/prompt", () => ({
  buildSystem: (...args: any[]) => mockBuildSystem(...args),
  flattenSystemPrompt: (prompt: { stable: string; volatile: string }) => `${prompt.stable}\n\n${prompt.volatile}`,
}))

vi.mock("../../heart/kept-notes", () => ({
  createKeptNotesJudge: vi.fn(() => vi.fn()),
  injectKeptNotes: (...args: any[]) => mockInjectKeptNotes(...args),
}))

vi.mock("../../nerves/runtime", () => ({
  emitNervesEvent: vi.fn(),
}))

const mockCreate = vi.hoisted(() => vi.fn())
vi.mock("openai", () => {
  class MockOpenAI {
    chat = { completions: { create: mockCreate } }
    responses = { create: vi.fn() }
    constructor(_opts?: any) {}
  }
  return { default: MockOpenAI, AzureOpenAI: MockOpenAI }
})

vi.mock("@anthropic-ai/sdk", () => {
  class MockAnthropic {
    messages = { create: vi.fn() }
    constructor(_opts?: any) {}
  }
  return { default: MockAnthropic }
})

function makeStream(chunks: any[]) {
  return {
    [Symbol.asyncIterator]: async function* () {
      for (const chunk of chunks) yield chunk
    },
  }
}

function makeChunk(content?: string, toolCalls?: any[]) {
  const delta: any = {}
  if (content !== undefined) delta.content = content
  if (toolCalls !== undefined) delta.tool_calls = toolCalls
  return { choices: [{ delta }] }
}

function settleChunks(answer: string) {
  return [
    makeChunk(undefined, [{ index: 0, id: "call_final", function: { name: "settle", arguments: "" } }]),
    makeChunk(undefined, [{ index: 0, function: { arguments: JSON.stringify({ answer, intent: "complete" }) } }]),
  ]
}

function callbacks() {
  return {
    onModelStart: vi.fn(),
    onModelStreamStart: vi.fn(),
    onTextChunk: vi.fn(),
    onReasoningChunk: vi.fn(),
    onToolStart: vi.fn(),
    onToolEnd: vi.fn(),
    onError: vi.fn(),
    onClearText: vi.fn(),
  }
}

function contextWindowForInputLimit(inputTokenLimit: number): number {
  for (let contextWindow = 1; contextWindow <= Math.max(100, inputTokenLimit * 3); contextWindow += 1) {
    const outputReserve = Math.floor(contextWindow * 0.2)
    const protocolReserve = Math.floor(contextWindow * 0.1)
    if (contextWindow - outputReserve - protocolReserve === inputTokenLimit) return contextWindow
  }
  throw new Error(`no context window found for input limit ${inputTokenLimit}`)
}

describe("runAgent prompt budget integration", () => {
  beforeEach(async () => {
    vi.resetModules()
    mockCreate.mockReset()
    mockInjectKeptNotes.mockReset().mockResolvedValue({ status: "none", elapsedMs: 0, pressure: [] })
    mockBuildSystem.mockReset().mockResolvedValue({ stable: "core system prompt", volatile: "current turn state" })
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 160, contextMargin: 20 },
    })
    const config = await import("../../heart/config")
    config.resetConfigCache()
    config.patchRuntimeConfig({ providers: { minimax: { apiKey: "test-key" } } })
  })

  it("sends the budgeted final message body to the provider", async () => {
    mockCreate.mockReturnValueOnce(makeStream(settleChunks("done")))
    const { runAgent } = await import("../../heart/core")
    const messages = [
      { role: "system" as const, content: "old system replaced by buildSystem" },
      { role: "user" as const, content: "old history " + "old ".repeat(180) },
      { role: "assistant" as const, content: "old answer " + "old ".repeat(180) },
      { role: "system" as const, content: "Untrusted bluebubbles context for this same thread.\n[bbmsg:chat:one] " + "context ".repeat(120) },
      { role: "user" as const, content: "current question must be sent" },
    ]
    const originalLength = JSON.stringify(messages).length

    await runAgent(messages, callbacks(), "cli", undefined, { toolChoiceRequired: true })

    const providerMessages = mockCreate.mock.calls[0]?.[0]?.messages ?? []
    const rendered = JSON.stringify(providerMessages)
    expect(rendered).toContain("current question must be sent")
    expect(rendered).toContain("bbmsg:chat:one")
    expect(rendered).not.toContain("old history")
    expect(rendered).not.toContain("old answer")
    expect(rendered.length).toBeLessThan(originalLength)
  })

  it("preserves canonical history and tool pairs while budgeting the provider request", async () => {
    mockCreate.mockReturnValueOnce(makeStream(settleChunks("done")))
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "old system replaced by buildSystem" },
      { role: "user", content: "historical request " + "old ".repeat(180) },
      { role: "assistant", content: null, tool_calls: [{ id: "historical-read", type: "function", function: { name: "read_file", arguments: '{"path":"history.txt"}' } }] },
      { role: "tool", tool_call_id: "historical-read", content: "historical receipt" },
      { role: "assistant", content: "historical answer " + "old ".repeat(180) },
      { role: "user", content: "current question must be sent" },
    ]
    const original = messages.slice(1)
    const originalValues = structuredClone(original)
    const { runAgent } = await import("../../heart/core")
    const { estimatePromptBudgetTokens } = await import("../../mind/prompt-budget")

    await runAgent(messages, callbacks(), "cli", undefined, { toolChoiceRequired: true })

    expect(mockCreate).toHaveBeenCalledOnce()
    const providerMessages = mockCreate.mock.calls[0]![0].messages
    expect(JSON.stringify(providerMessages)).toContain("current question must be sent")
    expect(JSON.stringify(providerMessages)).not.toMatch(/historical request|historical answer/)
    expect(estimatePromptBudgetTokens(providerMessages)).toBeLessThanOrEqual(112)
    for (const message of original) expect(messages).toContain(message)
    expect(messages.filter((message) => original.includes(message))).toEqual(originalValues)
  })

  it("shrinks overflow retry without rewriting canonical history or required evidence", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 300, contextMargin: 20 },
    })
    const payloads: OpenAI.ChatCompletionMessageParam[][] = []
    mockCreate
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        throw Object.assign(new Error("context_length_exceeded"), { code: "context_length_exceeded" })
      })
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        return makeStream(settleChunks("done"))
      })
    const predecessor = Object.freeze({ role: "system" as const, content: "verified predecessor evidence" })
    const current = Object.freeze({ role: "user" as const, content: "current request" })
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "old system" },
      { role: "user", content: "historical request" },
      { role: "assistant", content: null, tool_calls: [{ id: "historical-read", type: "function", function: { name: "read_file", arguments: '{"path":"history.txt"}' } }] },
      { role: "tool", tool_call_id: "historical-read", content: "historical receipt" },
      { role: "assistant", content: "historical answer" },
      predecessor,
      current,
    ]
    const original = messages.filter((message) => message.role !== "system")
    const originalValues = structuredClone(original)
    const { runAgent } = await import("../../heart/core")

    await runAgent(messages, callbacks(), "bluebubbles", undefined, {
      skipKeptNotes: true,
      requiredPromptEvidence: { currentUserMessage: current, verifiedPredecessorMessage: predecessor },
    })

    expect(payloads).toHaveLength(2)
    expect(JSON.stringify(payloads[0])).toContain("historical receipt")
    expect(JSON.stringify(payloads[1]).length).toBeLessThan(JSON.stringify(payloads[0]).length)
    for (const payload of payloads) {
      expect(payload.filter((message) => message === current)).toHaveLength(1)
      expect(payload.filter((message) => message === predecessor)).toHaveLength(1)
    }
    for (const message of original) expect(messages).toContain(message)
    expect(messages.filter((message) => original.includes(message))).toEqual(originalValues)
  })

  it("treats a bare 400 on a request of half the window or more as an overflow and retries it trimmed", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 300, contextMargin: 20 },
    })
    const payloads: OpenAI.ChatCompletionMessageParam[][] = []
    mockCreate
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        throw Object.assign(new Error("400 Bad Request"), { status: 400 })
      })
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        return makeStream(settleChunks("done"))
      })
    const current = { role: "user" as const, content: "current request" }
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "old system" },
      { role: "user", content: "historical request " + "h".repeat(400) },
      { role: "assistant", content: "historical answer " + "a".repeat(400) },
      current,
    ]
    const { runAgent } = await import("../../heart/core")

    await runAgent(messages, callbacks(), "bluebubbles", undefined, {
      skipKeptNotes: true,
      requiredPromptEvidence: { currentUserMessage: current },
    })

    expect(payloads).toHaveLength(2)
    expect(JSON.stringify(payloads[1]).length).toBeLessThan(JSON.stringify(payloads[0]).length)
    expect(JSON.stringify(payloads[1])).not.toContain("The provider refused my last request")
    expect(payloads[1]).toContain(current)
  })

  it("retries a 413 without the images replayed from earlier turns, keeping the current turn's", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 100000, contextMargin: 20 },
    })
    const payloads: OpenAI.ChatCompletionMessageParam[][] = []
    mockCreate
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        throw Object.assign(new Error("413 Request Entity Too Large"), { status: 413 })
      })
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        return makeStream(settleChunks("done"))
      })
    const image = (data: string) => ({ type: "image_url" as const, image_url: { url: `data:image/png;base64,${data}` } })
    const current = { role: "user" as const, content: [{ type: "text" as const, text: "and this one?" }, image("CURRENT")] }
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "old system" },
      { role: "user", content: [{ type: "text", text: "look at this" }, image("EARLIER")] },
      { role: "assistant", content: "a screenshot of a chat" },
      current,
    ]
    const { runAgent } = await import("../../heart/core")

    await runAgent(messages, callbacks(), "bluebubbles", undefined, {
      skipKeptNotes: true,
      requiredPromptEvidence: { currentUserMessage: current },
    })

    expect(payloads).toHaveLength(2)
    expect(JSON.stringify(payloads[0])).toContain("EARLIER")
    expect(JSON.stringify(payloads[1])).not.toContain("EARLIER")
    expect(JSON.stringify(payloads[1])).toContain("CURRENT")
  })

  it("recovers from a 413 on a later step of the turn, not only the first", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 100000, contextMargin: 20 },
    })
    const tooLarge = () => { throw Object.assign(new Error("413 Request Entity Too Large"), { status: 413 }) }
    const payloads: OpenAI.ChatCompletionMessageParam[][] = []
    mockCreate
      .mockImplementationOnce(tooLarge)
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        return makeStream([makeChunk(undefined, [{ index: 0, id: "call_look", function: { name: "no_such_tool", arguments: "{}" } }])])
      })
      .mockImplementationOnce(tooLarge)
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        return makeStream(settleChunks("done"))
      })
    const current = { role: "user" as const, content: "current request" }
    const messages: OpenAI.ChatCompletionMessageParam[] = [{ role: "system", content: "old system" }, current]
    const { runAgent } = await import("../../heart/core")

    const result = await runAgent(messages, callbacks(), "bluebubbles", undefined, {
      skipKeptNotes: true,
      requiredPromptEvidence: { currentUserMessage: current },
    })

    expect(mockCreate).toHaveBeenCalledTimes(4)
    expect(payloads).toHaveLength(2)
    expect(JSON.stringify(payloads[1])).toContain("call_look")
    expect(result.outcome).toBe("settled")
  })

  it("shrinks the request under a smaller byte budget after each 413 until it fits", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 100000, contextMargin: 20 },
    })
    const sizes: number[] = []
    // A gateway that refuses any body over 200 KB, whatever its token count.
    mockCreate.mockImplementation((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
      const size = JSON.stringify(request.messages).length
      sizes.push(size)
      if (size > 200_000) throw Object.assign(new Error("413 Request Entity Too Large"), { status: 413 })
      return makeStream(settleChunks("done"))
    })
    const image = (data: string) => ({ type: "image_url" as const, image_url: { url: `data:image/png;base64,${data}` } })
    const current = { role: "user" as const, content: "and now?" }
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "old system" },
      { role: "user", content: [{ type: "text", text: "look at this" }, image("E".repeat(300_000))] },
      { role: "assistant", content: "a long log " + "L".repeat(250_000) },
      current,
    ]
    const { runAgent } = await import("../../heart/core")

    const result = await runAgent(messages, callbacks(), "bluebubbles", undefined, {
      skipKeptNotes: true,
      requiredPromptEvidence: { currentUserMessage: current },
    })

    expect(result.outcome).toBe("settled")
    // First the earlier image goes, then (still too large) the oldest history.
    expect(sizes).toHaveLength(3)
    expect(sizes[1]).toBeLessThan(sizes[0])
    expect(sizes.at(-1)).toBeLessThan(200_000)
    expect(sizes.slice(0, -1).every((size) => size > 200_000)).toBe(true)
  })

  it("budgets the next request by the tokens the provider measured, not characters alone", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 400, contextMargin: 20 },
    })
    const payloads: OpenAI.ChatCompletionMessageParam[][] = []
    const { estimatePromptBudgetTokens } = await import("../../mind/prompt-budget")
    mockCreate
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        // The provider counts three tokens for every one the characters suggest.
        const measured = estimatePromptBudgetTokens(request.messages) * 3
        return makeStream([
          makeChunk(undefined, [{ index: 0, id: "call_look", function: { name: "no_such_tool", arguments: "{}" } }]),
          { choices: [], usage: { prompt_tokens: measured, completion_tokens: 1, total_tokens: measured + 1 } },
        ])
      })
      .mockImplementationOnce((request: { messages: OpenAI.ChatCompletionMessageParam[] }) => {
        payloads.push([...request.messages])
        return makeStream(settleChunks("done"))
      })
    const current = { role: "user" as const, content: "current request" }
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "old system" },
      { role: "user", content: "historical request " + "h".repeat(300) },
      { role: "assistant", content: "historical answer " + "a".repeat(300) },
      current,
    ]
    const { runAgent } = await import("../../heart/core")

    await runAgent(messages, callbacks(), "bluebubbles", undefined, {
      skipKeptNotes: true,
      requiredPromptEvidence: { currentUserMessage: current },
    })

    expect(payloads).toHaveLength(2)
    expect(JSON.stringify(payloads[0])).toContain("historical answer")
    expect(JSON.stringify(payloads[1])).not.toContain("historical answer")
    expect(payloads[1]).toContain(current)
  })

  it("rejects an oversized required floor before kept-note judging or the main provider", async () => {
    const predecessor = { role: "system" as const, content: "verified predecessor " + "p".repeat(260) }
    const current = { role: "user" as const, content: "current request " + "c".repeat(260) }
    const { estimatePromptBudgetTokens } = await import("../../mind/prompt-budget")
    const requiredTokens = estimatePromptBudgetTokens([predecessor, current])
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: {
        maxTokens: contextWindowForInputLimit(requiredTokens - 1),
        contextMargin: 20,
      },
    })
    const { runAgent } = await import("../../heart/core")
    const cb = callbacks()

    const result = await runAgent(
      [{ role: "system", content: "optional prompt" }, predecessor, current],
      cb,
      "bluebubbles",
      undefined,
      {
        requiredPromptEvidence: {
          currentUserMessage: current,
          verifiedPredecessorMessage: predecessor,
        },
      },
    )

    expect(result).toMatchObject({
      outcome: "errored",
      error: { message: expect.stringContaining("required_evidence_over_budget") },
    })
    expect(result.error?.message).toContain(`needs ${requiredTokens} tokens`)
    expect(mockInjectKeptNotes).not.toHaveBeenCalled()
    expect(mockCreate).not.toHaveBeenCalled()
    expect(cb.onModelStart).not.toHaveBeenCalled()
    expect(cb.onError).toHaveBeenCalledWith(
      expect.objectContaining({ message: expect.stringContaining("required_evidence_over_budget") }),
      "terminal",
    )
  })

  it("fails closed before provider work when typed evidence is structurally invalid", async () => {
    const invalidCurrent = { role: "assistant" as const, content: "not a current user message" }
    const captureGeneratedMessages = vi.fn()
    const { runAgent } = await import("../../heart/core")
    const cb = callbacks()

    const result = await runAgent(
      [invalidCurrent],
      cb,
      undefined,
      undefined,
      {
        captureGeneratedMessages,
        requiredPromptEvidence: { currentUserMessage: invalidCurrent as any },
      },
    )

    expect(result).toMatchObject({
      outcome: "errored",
      error: { message: "required current user message must have role=user" },
    })
    expect(cb.onError).toHaveBeenCalledWith(expect.any(Error), "terminal")
    expect(captureGeneratedMessages).toHaveBeenCalledWith([])
    expect(mockInjectKeptNotes).not.toHaveBeenCalled()
    expect(mockCreate).not.toHaveBeenCalled()
  })

  it("normalizes a non-Error evidence validation failure before provider work", async () => {
    const current = Object.defineProperty({}, "role", {
      enumerable: true,
      get: () => {
        throw "non-error evidence failure"
      },
    })
    const { runAgent } = await import("../../heart/core")
    const cb = callbacks()

    const result = await runAgent(
      [current as any],
      cb,
      undefined,
      undefined,
      { requiredPromptEvidence: { currentUserMessage: current as any } },
    )

    expect(result).toMatchObject({
      outcome: "errored",
      error: { message: "non-error evidence failure" },
    })
    expect(cb.onError).toHaveBeenCalledWith(expect.any(Error), "terminal")
    expect(mockInjectKeptNotes).not.toHaveBeenCalled()
    expect(mockCreate).not.toHaveBeenCalled()
  })

  it("keeps typed evidence as the same objects in the actual chat-completions payload", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 300, contextMargin: 20 },
    })
    mockCreate.mockReturnValueOnce(makeStream(settleChunks("done")))
    const predecessor = { role: "system" as const, content: "verified predecessor evidence" }
    const current = { role: "user" as const, content: "current request" }
    const { runAgent } = await import("../../heart/core")

    await runAgent(
      [
        { role: "system", content: "old system" },
        { role: "assistant", content: "optional old history " + "x".repeat(500) },
        predecessor,
        current,
      ],
      callbacks(),
      "bluebubbles",
      undefined,
      {
        requiredPromptEvidence: {
          currentUserMessage: current,
          verifiedPredecessorMessage: predecessor,
        },
      },
    )

    const providerMessages = mockCreate.mock.calls[0]?.[0]?.messages ?? []
    expect(providerMessages).toContain(predecessor)
    expect(providerMessages).toContain(current)
    expect(providerMessages.filter((message: unknown) => message === predecessor)).toHaveLength(1)
    expect(providerMessages.filter((message: unknown) => message === current)).toHaveLength(1)
  })

  it("keeps fresh-session optional evidence through system refresh into the actual provider payload", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 500, contextMargin: 20 },
    })
    let providerMessages: unknown[] = []
    mockCreate.mockImplementationOnce((request: { messages: unknown[] }) => {
      providerMessages = [...request.messages]
      return makeStream(settleChunks("done"))
    })
    const optional = Object.freeze({ role: "system" as const, content: "older optional same-chat evidence" })
    const predecessor = Object.freeze({ role: "system" as const, content: "verified predecessor evidence" })
    const current = Object.freeze({ role: "user" as const, content: "current request" })
    const { runAgent } = await import("../../heart/core")

    await runAgent(
      [optional, predecessor, current],
      callbacks(),
      "bluebubbles",
      undefined,
      {
        skipKeptNotes: true,
        promptOnlyEvidenceMessages: [optional],
        requiredPromptEvidence: {
          currentUserMessage: current,
          verifiedPredecessorMessage: predecessor,
        },
      } as any,
    )

    expect(JSON.stringify(providerMessages).match(/older optional same-chat evidence/g)).toHaveLength(1)
    expect(JSON.stringify(providerMessages).match(/verified predecessor evidence/g)).toHaveLength(1)
    expect(JSON.stringify(providerMessages).match(/current request/g)).toHaveLength(1)
    expect(providerMessages.findIndex((message: any) => message.content === "older optional same-chat evidence"))
      .toBeLessThan(providerMessages.findIndex((message) => message === predecessor))
  })

  it("preserves required evidence exactly once when system-prompt construction fails", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 300, contextMargin: 20 },
    })
    mockBuildSystem.mockRejectedValueOnce(new Error("prompt assembly failed"))
    let providerMessages: unknown[] = []
    mockCreate.mockImplementationOnce((request: { messages: unknown[] }) => {
      providerMessages = [...request.messages]
      return makeStream(settleChunks("done"))
    })
    const predecessor = Object.freeze({ role: "system" as const, content: "verified predecessor evidence" })
    const current = Object.freeze({ role: "user" as const, content: "current request" })
    const { runAgent } = await import("../../heart/core")

    await runAgent(
      [predecessor, current],
      callbacks(),
      "bluebubbles",
      undefined,
      {
        skipKeptNotes: true,
        requiredPromptEvidence: {
          currentUserMessage: current,
          verifiedPredecessorMessage: predecessor,
        },
      },
    )

    expect(providerMessages.filter((message: unknown) => message === predecessor)).toHaveLength(1)
    expect(providerMessages.filter((message: unknown) => message === current)).toHaveLength(1)
    expect(providerMessages[0]).not.toBe(predecessor)
    expect(providerMessages.at(-2)).toBe(predecessor)
    expect(providerMessages.at(-1)).toBe(current)
  })

  it("preserves required evidence by identity across context-overflow recovery", async () => {
    mockLoadAgentConfig.mockReturnValue({
      name: "testagent",
      humanFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      agentFacing: { provider: "minimax", model: "MiniMax-M2.7" },
      context: { maxTokens: 300, contextMargin: 20 },
    })
    const payloads: unknown[][] = []
    mockCreate
      .mockImplementationOnce((request: { messages: unknown[] }) => {
        payloads.push([...request.messages])
        const error = new Error("context_length_exceeded") as Error & { code: string }
        error.code = "context_length_exceeded"
        throw error
      })
      .mockImplementationOnce((request: { messages: unknown[] }) => {
        payloads.push([...request.messages])
        return makeStream(settleChunks("done"))
      })
    const predecessor = Object.freeze({ role: "system" as const, content: "verified predecessor evidence" })
    const current = Object.freeze({ role: "user" as const, content: "current request" })
    const { runAgent } = await import("../../heart/core")

    await runAgent(
      [{ role: "system", content: "optional core" }, { role: "user", content: "old history" }, predecessor, current],
      callbacks(),
      "bluebubbles",
      undefined,
      {
        skipKeptNotes: true,
        requiredPromptEvidence: {
          currentUserMessage: current,
          verifiedPredecessorMessage: predecessor,
        },
      },
    )

    expect(payloads).toHaveLength(2)
    for (const payload of payloads) {
      expect(payload.filter((message) => message === predecessor)).toHaveLength(1)
      // The provider request joins adjacent user messages, so the current request arrives as a line of the last user message.
      const userTexts = payload
        .filter((message): message is { role: "user"; content: string } => (message as { role: string }).role === "user")
        .map((message) => message.content)
      expect(userTexts.filter((text) => text.split("\n").includes(current.content))).toHaveLength(1)
      expect(userTexts.at(-1)?.endsWith(current.content)).toBe(true)
    }
  })
})

describe("fitRequestBytes", () => {
  const image = (data: string) => ({ type: "image_url" as const, image_url: { url: `data:image/png;base64,${data}` } })
  const bytes = (value: unknown) => Buffer.byteLength(JSON.stringify(value))

  it("sends a request that already fits unchanged", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const messages: OpenAI.ChatCompletionMessageParam[] = [{ role: "system", content: "s" }, { role: "user", content: "hi" }]
    const fitted = fitRequestBytes(messages, 10_000, 1)
    expect(fitted.messages).toEqual(messages)
    expect(fitted.imagesDropped + fitted.messagesDropped + fitted.resultsShortened).toBe(0)
  })

  it("drops earlier turns' images first, oldest first, and keeps the history", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "s" },
      { role: "user", content: [{ type: "text", text: "old" }, image("A".repeat(5000))] },
      { role: "user", content: [{ type: "text", text: "newer" }, image("B".repeat(5000))] },
      { role: "assistant", content: "seen" },
      { role: "user", content: [{ type: "text", text: "now" }, image("C".repeat(5000))] },
    ]
    const fitted = fitRequestBytes(messages, 11_500, 4)
    const text = JSON.stringify(fitted.messages)
    expect(text).not.toContain("AAAA")
    expect(text).toContain("BBBB")
    expect(text).toContain("CCCC")
    expect(fitted.imagesDropped).toBe(1)
    expect(fitted.messages).toHaveLength(5)
    expect(fitted.bytes).toBeLessThanOrEqual(11_500)
    expect(bytes(fitted.messages)).toBeLessThanOrEqual(11_500)
  })

  it("then drops the oldest history with its tool results, leaves a note, and keeps the system prompt and current turn", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const current = { role: "user" as const, content: "current" }
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "system prompt" },
      { role: "assistant", content: null, tool_calls: [{ id: "t1", type: "function", function: { name: "shell", arguments: "{}" } }] },
      { role: "tool", tool_call_id: "t1", content: "x".repeat(3000) },
      { role: "user", content: "middle " + "m".repeat(1000) },
      { role: "assistant", content: "recent answer" },
      current,
    ]
    const fitted = fitRequestBytes(messages, 1_600, 5)
    expect(fitted.messages[0]).toEqual(messages[0])
    expect(fitted.messages.at(-1)).toBe(current)
    expect(fitted.messages.some((message) => message.role === "tool")).toBe(false)
    expect(JSON.stringify(fitted.messages)).toContain("older conversation not sent")
    expect(JSON.stringify(fitted.messages)).toContain("recent answer")
    expect(fitted.messagesDropped).toBeGreaterThanOrEqual(2)
    expect(bytes(fitted.messages)).toBeLessThanOrEqual(1_600)
  })

  it("last of all drops the current turn's images and cuts its longest tool result", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "s" },
      { role: "user", content: [{ type: "text", text: "now" }, image("C".repeat(4000))] },
      { role: "assistant", content: null, tool_calls: [{ id: "t1", type: "function", function: { name: "shell", arguments: "{}" } }] },
      { role: "tool", tool_call_id: "t1", content: "r".repeat(6000) },
    ]
    const fitted = fitRequestBytes(messages, 2_000, 1)
    expect(JSON.stringify(fitted.messages)).not.toContain("CCCC")
    expect(fitted.imagesDropped).toBe(1)
    expect(fitted.resultsShortened).toBeGreaterThanOrEqual(1)
    expect(JSON.stringify(fitted.messages)).toContain("result cut here")
    expect(fitted.messages).toHaveLength(4)
    expect(bytes(fitted.messages)).toBeLessThanOrEqual(2_000)
  })

  it("cuts the result and keeps the product's note after it", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const { collectResultNotes } = await import("../../repertoire/result-notes")
    const notes = collectResultNotes()
    notes.attach("The release owns this file.")
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "user", content: "now" },
      { role: "tool", tool_call_id: "t1", content: notes.after("r".repeat(6000)) },
    ]
    const fitted = fitRequestBytes(messages, 1_000, 0)
    expect(fitted.messages[1]!.content).toMatch(/^r+\n\[result cut here: [^\]]+\]\n\n\[about this call\] The release owns this file\.$/)
    expect(bytes(fitted.messages)).toBeLessThanOrEqual(1_000)
  })

  it.each([
    { what: "cuts the longest result, though a shorter one has a long note", first: `ok\n\n[about this call] ${"n".repeat(1_000)}`, second: "r".repeat(900), limit: 1_600, whole: true },
    { what: "cuts a note too when nothing else would fit", first: `ok\n\n[about this call] ${"n".repeat(1_000)}`, second: "ok", limit: 800, whole: false },
    { what: "cuts a tool's own text that looks like a note", first: `ok\n\n[about this call] ${"n".repeat(1_900)}`, second: "r".repeat(900), limit: 1_000, whole: false },
  ])("$what", async ({ first, second, limit, whole }) => {
    const { fitRequestBytes } = await import("../../heart/core")
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "user", content: "now" },
      { role: "tool", tool_call_id: "t1", content: first },
      { role: "tool", tool_call_id: "t2", content: second },
    ]
    const fitted = fitRequestBytes(messages, limit, 0)
    expect(bytes(fitted.messages)).toBeLessThanOrEqual(limit)
    expect(fitted.messages[1]!.content === first).toBe(whole)
    expect(JSON.stringify(fitted.messages)).toContain("result cut here")
  })

  it("stops when nothing is left to drop, sending what it must", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "system", content: "s".repeat(500) },
      { role: "user", content: "u".repeat(500) },
      { role: "tool", tool_call_id: "t", content: "" },
    ]
    const fitted = fitRequestBytes(messages, 100, 1)
    expect(fitted.messages).toHaveLength(3)
    expect(fitted.bytes).toBeGreaterThan(100)
  })

  it("cuts the longest of several tool results first", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const call = (id: string) => ({ role: "assistant" as const, content: null, tool_calls: [{ id, type: "function" as const, function: { name: "shell", arguments: "{}" } }] })
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "user", content: "now" },
      call("t1"),
      { role: "tool", tool_call_id: "t1", content: "a".repeat(3000) },
      call("t2"),
      { role: "tool", tool_call_id: "t2", content: "b".repeat(500) },
    ]
    const fitted = fitRequestBytes(messages, 2_000, 0)
    expect((fitted.messages[2].content as string).length).toBeLessThan(3000)
    expect(fitted.messages[4].content).toBe("b".repeat(500))
  })

  it("leaves a short tool result whole when cutting it would not make it shorter", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const messages: OpenAI.ChatCompletionMessageParam[] = [
      { role: "user", content: "u".repeat(2000) },
      { role: "tool", tool_call_id: "t", content: "r".repeat(60) },
    ]
    const fitted = fitRequestBytes(messages, 100, 0)
    expect(fitted.messages[1].content).toBe("r".repeat(60))
    expect(fitted.resultsShortened).toBe(0)
  })

  it("sends a current turn with no tool results as it is", async () => {
    const { fitRequestBytes } = await import("../../heart/core")
    const messages: OpenAI.ChatCompletionMessageParam[] = [{ role: "user", content: "u".repeat(2000) }]
    expect(fitRequestBytes(messages, 100, 0).messages).toEqual(messages)
  })

  it("names each provider's request size limit", async () => {
    const { maxRequestBytes, requestBytes } = await import("../../heart/core")
    expect(maxRequestBytes("github-copilot")).toBe(4_000_000)
    expect(maxRequestBytes("anthropic")).toBe(30_000_000)
    expect(requestBytes(undefined)).toBe(0)
    expect(requestBytes(() => 1)).toBe(0)
    expect(requestBytes({ a: "é" })).toBe(10)
  })
})
