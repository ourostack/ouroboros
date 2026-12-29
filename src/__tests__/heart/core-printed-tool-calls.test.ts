import { beforeEach, describe, expect, it, vi } from "vitest"

function defaultReadFileSync(filePath: any, _encoding?: any): string {
  const target = String(filePath)
  if (target.endsWith("SOUL.md")) return "mock soul"
  if (target.endsWith("IDENTITY.md")) return "mock identity"
  if (target.endsWith("LORE.md")) return "mock lore"
  if (target.endsWith("FRIENDS.md")) return "mock friends"
  if (target.endsWith("package.json")) return JSON.stringify({ name: "other" })
  return ""
}

vi.mock("fs", () => ({
  existsSync: vi.fn(),
  readFileSync: vi.fn(defaultReadFileSync),
  writeFileSync: vi.fn(),
  readdirSync: vi.fn(),
  mkdirSync: vi.fn(),
}))

vi.mock("child_process", () => ({
  exec: vi.fn(),
  spawnSync: vi.fn(),
  spawn: vi.fn(),
}))

// Hard-mock the daemon socket client so this test never connects to the real
// /tmp/ouroboros-daemon.sock. Tests that don't mock this leak inner.wake commands
// for the literal "testagent" name into whatever real daemon happens to be running.
vi.mock("../../heart/daemon/socket-client", () => ({
  DEFAULT_DAEMON_SOCKET_PATH: "/tmp/ouroboros-test-mock.sock",
  sendDaemonCommand: vi.fn().mockResolvedValue({ ok: true }),
  checkDaemonSocketAlive: vi.fn().mockResolvedValue(false),
  requestInnerWake: vi.fn().mockResolvedValue(null),
}))

vi.mock("../../repertoire/skills", () => ({
  listSkills: vi.fn(),
  loadSkill: vi.fn(),
}))

vi.mock("../../heart/identity", () => ({
  loadAgentConfig: vi.fn(() => ({
    name: "testagent",
    humanFacing: { provider: "minimax", model: "minimax-text-01" },
    agentFacing: { provider: "minimax", model: "minimax-text-01" },
  })),
  DEFAULT_AGENT_CONTEXT: {
    maxTokens: 80000,
    contextMargin: 20,
  },
  getAgentName: vi.fn(() => "testagent"),
  getAgentRoot: vi.fn(() => "/mock/repo/testagent"),
  getRepoRoot: vi.fn(() => "/mock/repo"),
  resetIdentity: vi.fn(),
}))

const mockCreate = vi.fn()
const mockResponsesCreate = vi.fn()
vi.mock("openai", () => {
  class MockOpenAI {
    chat = {
      completions: {
        create: mockCreate,
      },
    }
    responses = {
      create: mockResponsesCreate,
    }
    constructor(_opts?: any) {}
  }
  return {
    default: MockOpenAI,
    AzureOpenAI: MockOpenAI,
  }
})

vi.mock("@anthropic-ai/sdk", () => {
  class MockAnthropic {
    messages = { create: vi.fn() }
    constructor(_opts?: any) {}
  }
  return { default: MockAnthropic }
})

vi.mock("../../mind/note-search", () => ({ injectNoteSearchContext: vi.fn().mockResolvedValue(undefined) }))

import * as fs from "fs"
import * as identity from "../../heart/identity"
import type { ChannelCallbacks } from "../../heart/core"

async function setupMinimax() {
  vi.mocked(identity.loadAgentConfig).mockReturnValue({
    name: "testagent",
    humanFacing: { provider: "minimax", model: "minimax-text-01" },
    agentFacing: { provider: "minimax", model: "minimax-text-01" },
  })
  const config = await import("../../heart/config")
  config.resetConfigCache()
  config.patchRuntimeConfig({ providers: { minimax: { apiKey: "test-key", model: "test-model" } } })
}

function makeStream(chunks: any[]) {
  return {
    [Symbol.asyncIterator]: async function* () {
      for (const chunk of chunks) {
        yield chunk
      }
    },
  }
}

function makeChunk(content?: string, toolCalls?: any[]) {
  const delta: any = {}
  if (content !== undefined) delta.content = content
  if (toolCalls !== undefined) delta.tool_calls = toolCalls
  return { choices: [{ delta }] }
}

function makeCallbacks(overrides: Partial<ChannelCallbacks> = {}): ChannelCallbacks {
  return {
    onModelStart: vi.fn(),
    onModelStreamStart: vi.fn(),
    onTextChunk: vi.fn(),
    onReasoningChunk: vi.fn(),
    onToolStart: vi.fn(),
    onToolEnd: vi.fn(),
    onError: vi.fn(),
    onClearText: vi.fn(),
    ...overrides,
  }
}

// The reply of 2026-12-25 21:55Z, word for word (ourostack/ouroboros#3770).
const PRINTED = ']<]minimax[>[<invoke name="media_queue]<]minimax[>[</invoke>'
const ANSWER = "the queue is empty."
const LOOK = { type: "function", function: { name: "look", description: "look", parameters: { type: "object", properties: {} } } }

const settle = (answer: string, id = "s") => makeChunk(undefined, [{ index: 0, id, function: { name: "settle", arguments: JSON.stringify({ answer, intent: "complete" }) } }])
/** The same answer with its arguments in pieces. */
const settlePieces = (answer: string, size = 5) => (JSON.stringify({ answer, intent: "complete" }).match(new RegExp(`[\\s\\S]{1,${size}}`, "g")) ?? [])
  .map((part, index) => makeChunk(undefined, [index === 0 ? { index: 0, id: "s", function: { name: "settle", arguments: part } } : { index: 0, function: { arguments: part } }]))
/** The text in pieces of a few characters, as a stream brings it. */
const pieces = (text: string, size = 5) => (text.match(new RegExp(`[\\s\\S]{1,${size}}`, "g")) ?? []).map((part) => makeChunk(part))

describe("a tool call MiniMax wrote out as text", () => {
  // Everything the person ever sees, also what is retracted later, and what is left at the end.
  let shown: string
  let visible: string
  let errors: string[]

  beforeEach(async () => {
    vi.resetModules()
    vi.mocked(fs.readFileSync).mockImplementation(defaultReadFileSync)
    mockCreate.mockReset()
    await setupMinimax()
    shown = ""
    visible = ""
    errors = []
  })

  async function turn(replies: any[][], options: Record<string, unknown> = {}, callbacks: Partial<ChannelCallbacks> = {}) {
    for (const chunks of replies) mockCreate.mockReturnValueOnce(makeStream(chunks))
    const { runAgent } = await import("../../heart/core")
    const messages: any[] = [{ role: "user", content: "what is in the queue?" }]
    const result = await runAgent(messages, makeCallbacks({
      onTextChunk: (text: string) => { shown += text; visible += text },
      onClearText: () => { visible = "" },
      onError: (error: Error, severity: string) => { if (severity === "terminal") errors.push(error.message) },
      ...callbacks,
    }), "telegram", undefined, { tools: [LOOK] as any, execTool: vi.fn(async () => "empty"), toolContext: { signin: async () => undefined }, ...options } as any)
    return { result, messages }
  }

  it("never reaches the person, in one piece or many, and the model is asked again", async () => {
    for (const reply of [[makeChunk(PRINTED)], pieces(PRINTED), [makeChunk(`<think>look it up</think>${PRINTED}`)], pieces(`<think>look it up</think>${PRINTED}`, 3), pieces('<minimax:tool_call>\n<invoke name="look"></invoke>\n</minimax:tool_call>')]) {
      mockCreate.mockReset()
      shown = visible = ""
      const { result, messages } = await turn([reply, [settle(ANSWER)]])
      expect(result.outcome).toBe("settled")
      expect([shown, visible]).toEqual([ANSWER, ANSWER])
      expect(mockCreate).toHaveBeenCalledTimes(2)
      const again = mockCreate.mock.calls[1][0].messages
      expect(again.at(-1)).toMatchObject({ role: "user", content: expect.stringContaining("a tool call written out as text") })
      expect(again.at(-2)).toMatchObject({ role: "assistant", content: "(nothing was sent)" })
      expect(JSON.stringify([again, messages])).not.toContain("minimax[")
    }
  })

  it("takes back what was written before it, so half an answer isn't left standing", async () => {
    const { result } = await turn([pieces(`let me look. ${PRINTED}`), [settle(ANSWER)]])
    expect(result.outcome).toBe("settled")
    expect(shown).toBe(`let me look. ${ANSWER}`)
    expect(visible).toBe(ANSWER)
  })

  it("ends in the usual error when the model keeps doing it", async () => {
    const { result } = await turn([pieces(PRINTED), pieces(PRINTED), pieces(PRINTED)])
    expect(result.outcome).toBe("errored")
    expect(shown).toBe("")
    expect(errors).toEqual(["the model kept writing its tool calls out as text instead of making them"])
    expect(mockCreate).toHaveBeenCalledTimes(3)
  })

  it("keeps a real call made beside it, without the text", async () => {
    const execTool = vi.fn(async () => "empty")
    const { result, messages } = await turn([[makeChunk(`checking. ${PRINTED}`), makeChunk(undefined, [{ index: 0, id: "l", function: { name: "look", arguments: "{}" } }])], [settle(ANSWER)]], { execTool })
    expect(result.outcome).toBe("settled")
    expect(execTool).toHaveBeenCalledTimes(1)
    expect(shown).not.toContain("minimax")
    expect(messages.find((message) => message.role === "assistant").content).toBe("checking.")
  })

  it("holds an answer that carries it, but not another tool's work with the same text", async () => {
    const execTool = vi.fn(async () => "found")
    const { result } = await turn([[makeChunk(undefined, [{ index: 0, id: "l", function: { name: "look", arguments: JSON.stringify({ q: PRINTED }) } }])], [settle(`one sec ${PRINTED}`, "a")], [settle(ANSWER, "b")]], { execTool })
    expect(result.outcome).toBe("settled")
    expect(execTool).toHaveBeenCalledTimes(1)
    expect([shown, visible]).toEqual([`one sec ${ANSWER}`, ANSWER])
    expect(JSON.stringify(mockCreate.mock.calls[2][0].messages)).toContain("a tool call written out as text")
  })

  it("never reaches a place that can't take text back, however the call and the answer around it arrive", async () => {
    const bare = '<invoke name="media_queue">\n<parameter name="limit">5</parameter>\n</invoke>'
    const cases: Array<[any[], string]> = [
      [[makeChunk(bare)], ""],
      [pieces(bare, 1), ""],
      [pieces(`<think>look it up</think>\n${bare}`, 3), "\n"],
      [pieces(`Let me check.\n\n  ${bare}`), "Let me check.\n\n  "],
      [pieces(`\`\`\`\n${bare}\n\`\`\`\n${bare}`), `\`\`\`\n${bare}\n\`\`\`\n`],
      [pieces(`Let me check. ${bare}`, 1), "Let me check. "],
      [pieces(`Let me check.<think>hm</think>${bare}`, 2), "Let me check."],
      [pieces(`\t${bare}`), "\t"],
      [pieces(`\`\`\`ls\`\`\`\n${bare}`), "```ls```\n"],
      [pieces(`\`\`\`\n~~~\n\`\`\`\n${bare}`), "```\n~~~\n```\n"],
      [[settle(bare, "a")], ""],
      [settlePieces(bare, 1), ""],
      [settlePieces(PRINTED), ""],
      [settlePieces(`Let me check.\n${bare}`, 3), "Let me check.\n"],
      [settlePieces(`one sec ${PRINTED}`, 3), "one sec "],
    ]
    for (const [reply, before] of cases) {
      mockCreate.mockReset()
      shown = visible = ""
      const { result } = await turn([reply, [settle(ANSWER)]])
      expect(result.outcome).toBe("settled")
      expect([shown, visible]).toEqual([before + ANSWER, ANSWER])
      expect(mockCreate).toHaveBeenCalledTimes(2)
    }
  })

  it("lets an answer talk about a call, show one in a code block, or hold other tags", async () => {
    for (const answer of [
      'A call starts with <invoke name="look"> and ends with </invoke>.',
      'Like this:\n```xml\n<invoke name="look">\n</invoke>\n```\nThat is all.',
      '````md\n```\n<invoke name="look">\n</invoke>\n```\n````',
      '```\n~~~\n<invoke name="look">\n</invoke>\n```',
      'Written `<invoke name="look"></invoke>` or ``<invoke name="look"></invoke>``, it does nothing.',
      'A backtick in it is fine: `` ` <invoke name="look"></invoke> ``',
      'It may stop at <invoke name="look"> <b>so</b>, or at <invoke name="look',
      "<b>hi</b>\n<invoice name=\"may\">\n<inv",
      "a ]<] in the title, and the last bit: ]<]mini",
    ]) {
      for (const size of [1, 7]) {
        mockCreate.mockReset()
        shown = visible = ""
        const { result } = await turn([settlePieces(answer, size)])
        expect(result.outcome).toBe("settled")
        expect([shown, visible]).toEqual([answer, answer])
        expect(mockCreate).toHaveBeenCalledTimes(1)
        shown = ""
        await turn([pieces(answer, size)])
        expect(shown).toBe(answer)
      }
    }
  })

  it("keeps a printed call out when the finished answer replaces what was streamed", async () => {
    const { SettleStreamer } = await import("../../heart/streaming")
    const { MINIMAX_CALL_MARKS } = await import("../../heart/printed-tool-calls")
    const streamer = new SettleStreamer(makeCallbacks({ onTextChunk: (text) => { shown += text } }), true, MINIMAX_CALL_MARKS)
    streamer.activate()
    streamer.processDelta('{"answer":"draft')
    streamer.finish(JSON.stringify({ answer: `Checking. ${PRINTED}` }))
    expect(shown).toBe("draftChecking. ")
  })

  it("lets ordinary text through that only looks like the start of it", async () => {
    const text = "a ]<] in the title, and a < b. The last bit: ]<]mini"
    const { result } = await turn([pieces(text, 4)])
    expect(result.outcome).not.toBe("errored")
    expect(shown).toBe(text)
  })

  it("isn't asked for a tool call when it is offered no tools", async () => {
    await turn([[settle(ANSWER)]])
    expect(mockCreate.mock.calls[0][0].tool_choice).toBe("required")
    const { createMinimaxProviderRuntime } = await import("../../heart/providers/minimax")
    mockCreate.mockReset()
    mockCreate.mockReturnValueOnce(makeStream([makeChunk(ANSWER)]))
    await createMinimaxProviderRuntime("m", { apiKey: "k" } as any).streamTurn({ messages: [], activeTools: [], callbacks: makeCallbacks(), toolChoiceRequired: true } as any)
    expect(mockCreate.mock.calls[0][0]).not.toHaveProperty("tool_choice")
  })

  it("asks for plain words when no tools are on offer", async () => {
    const { printedCallCorrection } = await import("../../heart/printed-tool-calls")
    expect(printedCallCorrection({ printedToolCall: true, toolCalls: [] }, "minimax", false)).toContain("No tools are available now. Answer in plain words.")
    expect(printedCallCorrection({ toolCalls: [{ name: "settle", arguments: PRINTED }] }, "anthropic", true)).toBeNull()
    expect(printedCallCorrection({ toolCalls: [{ name: "settle", arguments: PRINTED }] }, "minimax", true)).toContain("Make the call itself")
  })
})
