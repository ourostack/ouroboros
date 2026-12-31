import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

function defaultReadFileSync(filePath: any, _encoding?: any): string {
  const p = String(filePath)
  if (p.endsWith("SOUL.md")) return "mock soul"
  if (p.endsWith("IDENTITY.md")) return "mock identity"
  if (p.endsWith("LORE.md")) return "mock lore"
  if (p.endsWith("FRIENDS.md")) return "mock friends"
  if (p.endsWith("package.json")) return JSON.stringify({ name: "other" })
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
  execSync: vi.fn(),
  spawnSync: vi.fn(),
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
    maxTokens: 80_000,
    contextMargin: 20,
  },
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

const mockCreate = vi.fn()
const mockResponsesCreate = vi.fn()
vi.mock("openai", () => {
  class MockOpenAI {
    chat = { completions: { create: mockCreate } }
    responses = { create: mockResponsesCreate }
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

import * as fs from "fs"
import * as identity from "../../heart/identity"
import type { ChannelCallbacks, RunAgentOutcome } from "../../heart/core"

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
    flushNow: vi.fn(),
    ...overrides,
  }
}

function speakChunk(message: string, callId = "call_speak_1") {
  return [
    makeChunk(undefined, [{ index: 0, id: callId, function: { name: "speak", arguments: JSON.stringify({ message }) } }]),
  ]
}

function speakChunkRaw(rawArgs: string, callId = "call_speak_raw") {
  return [
    makeChunk(undefined, [{ index: 0, id: callId, function: { name: "speak", arguments: rawArgs } }]),
  ]
}

function settleChunks(answer: string, callId = "call_settle_1") {
  return [
    makeChunk(undefined, [{ index: 0, id: callId, function: { name: "settle", arguments: JSON.stringify({ answer, intent: "complete" }) } }]),
  ]
}

type Visible = { at: number; text: string }
type WorkRun = { at: number; name: string; quietMs: number }

// A person asks a quick question and the agent works for minutes, saying nothing until the end. This plays that turn's
// shape: a slow first model call on a big context, then a run of slow tool calls.
const ASK = "the recipe folder is still a mess, do you need anything else from me to sort it?"
const ACK = "No, I have what I need. I'm sorting it one cuisine at a time and I'll tell you once the first batch is done."
const PROGRESS = "The first 40 recipes are sorted: soups and breads are done. Working on the desserts next."

function call(id: string, name: string, args: Record<string, unknown>) {
  return { index: 0, id, function: { name, arguments: JSON.stringify(args) } }
}
function batch(...calls: any[]) {
  return makeStream([makeChunk(undefined, calls.map((entry, index) => ({ ...entry, index })))])
}

describe("nobody is left on read (keep in touch)", () => {
  let runAgent: (messages: any[], callbacks: ChannelCallbacks, channel?: string, signal?: AbortSignal, options?: Record<string, unknown>) => Promise<{ outcome: RunAgentOutcome }>
  let start: number

  beforeEach(async () => {
    vi.resetModules()
    vi.useFakeTimers({ toFake: ["Date"] })
    start = Date.parse("2026-03-04T10:00:00.000Z")
    vi.setSystemTime(start)
    vi.mocked(fs.readFileSync).mockImplementation(defaultReadFileSync)
    mockCreate.mockReset()
    mockEmitNervesEvent.mockReset()
    await setupMinimax()
    runAgent = (await import("../../heart/core")).runAgent
  })
  afterEach(() => { vi.useRealTimers() })

  const advance = (ms: number) => vi.setSystemTime(Date.now() + ms)

  function harness(options: { request?: string; context?: Record<string, unknown>; answerGates?: { brevity?: boolean }; flushNow?: () => Promise<void>; toolMs?: number; run?: Record<string, unknown> } = {}) {
    const visible: Visible[] = []
    const work: WorkRun[] = []
    let pending = ""
    let lastVisibleAt = start
    const callbacks = makeCallbacks({
      onTextChunk: vi.fn((text: string) => { pending += text }),
      onClearText: vi.fn(() => { pending = "" }),
      flushNow: vi.fn(options.flushNow ?? (async () => {
        visible.push({ at: Date.now() - start, text: pending })
        lastVisibleAt = Date.now()
        pending = ""
      })),
    })
    // A tool that takes real time, like a `sleep 30` while waiting on another process.
    const execTool = vi.fn(async (name: string) => {
      work.push({ at: Date.now() - start, name, quietMs: Date.now() - lastVisibleAt })
      advance(options.toolMs ?? 40_000)
      return "ok"
    })
    const run = (channel = "bluebubbles") => runAgent([{ role: "user", content: options.request ?? ASK }], callbacks, channel, undefined, {
      ...options.run, execTool, toolContext: { signin: async () => undefined, ...(options.context ? { context: options.context } : {}), ...(options.answerGates ? { answerGates: options.answerGates } : {}) },
    })
    return { visible, work, run, callbacks }
  }

  /** A model that works in silence, and speaks only when the engine holds it. */
  function quietModel() {
    let step = 0
    mockCreate.mockImplementation((request: any) => {
      const last = JSON.stringify(request.messages.at(-1))
      advance(step === 0 ? 40_000 : 8_000)
      step += 1
      if (last.includes("speak-first") && last.includes("nothing from you")) {
        return batch(call(`speak_${step}`, "speak", { message: ACK }), call(`shell_${step}`, "read_file", { path: "/tmp/brief.txt" }))
      }
      if (last.includes("speak-first")) {
        return batch(call(`speak_${step}`, "speak", { message: PROGRESS }), call(`shell_${step}`, "read_file", { path: `/tmp/lane-${step}.txt` }))
      }
      if (step > 16) return batch(call(`settle_${step}`, "settle", { answer: "All done: every recipe has a home.", intent: "complete" }))
      return batch(call(`shell_${step}`, "read_file", { path: `/tmp/lane-${step}.txt` }))
    })
  }

  it("before any work runs past the 15-second bound, the agent has acked in its own words", async () => {
    quietModel()
    const { visible, work, run } = harness()

    expect((await run()).outcome).toBe("settled")

    // The ack is the agent's own text, sent before the first work call, at the first step boundary after the bound.
    expect(visible[0]).toEqual({ at: 48_000, text: ACK })
    expect(work[0]!.at).toBeGreaterThanOrEqual(visible[0]!.at)
    // No work ever ran once the person had waited past the bound with nothing said, and none waited past the update interval.
    for (const entry of work) expect(entry.quietMs, `${entry.name} at ${entry.at}ms`).toBeLessThan(5 * 60_000)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "engine.keep_in_touch_held", meta: { channel: "bluebubbles", kind: "ack", quietMs: 40_000 } }))
  })

  it("keeps the person posted at the long interval, and never per tool call", async () => {
    quietModel()
    const { visible, run } = harness()

    await run()

    const progress = visible.filter((entry) => entry.text === PROGRESS)
    expect(progress.length).toBeGreaterThanOrEqual(1)
    // A dozen tool calls over about 12 minutes of work sent an ack and a progress note or two: no spam.
    expect(visible.length).toBeLessThanOrEqual(3)
    for (let index = 1; index < visible.length; index++) expect(visible[index]!.at - visible[index - 1]!.at).toBeGreaterThanOrEqual(5 * 60_000)
    expect(mockEmitNervesEvent).toHaveBeenCalledWith(expect.objectContaining({ event: "engine.keep_in_touch_held", meta: expect.objectContaining({ kind: "update" }) }))
    const held = mockCreate.mock.calls.map((entry: any[]) => JSON.stringify(entry[0].messages.at(-1))).find((text: string) => text.includes("min ago"))
    expect(held).toContain("speak first with real progress in your own voice")
  })

  it("leaves a quick turn alone: it works and answers without an ack", async () => {
    mockCreate.mockImplementationOnce(() => { advance(3_000); return batch(call("read_1", "read_file", { path: "/tmp/recipe-count" })) })
    mockCreate.mockImplementationOnce(() => { advance(3_000); return batch(call("settle_1", "settle", { answer: "No, 12 left and I can place them all.", intent: "complete" })) })
    const { visible, work, run } = harness({ toolMs: 2_000 })

    expect((await run()).outcome).toBe("settled")

    expect(work).toHaveLength(1)
    expect(mockCreate).toHaveBeenCalledTimes(2)
    expect(visible).toEqual([])
  })

  it("sends only the speak's words on iMessage, never the model's unsent narration from a held batch", async () => {
    mockCreate.mockImplementationOnce(() => { advance(20_000); return makeStream([makeChunk("Let me look in the folder."), makeChunk(undefined, [call("read_1", "read_file", { path: "/tmp/a" })])]) })
    mockCreate.mockImplementationOnce(() => { advance(5_000); return batch(call("speak_2", "speak", { message: ACK }), call("read_2", "read_file", { path: "/tmp/a" })) })
    mockCreate.mockImplementationOnce(() => { advance(5_000); return batch(call("settle_3", "settle", { answer: "Done.", intent: "complete" })) })
    const { visible, callbacks, run } = harness()

    await run()

    expect(visible[0]).toEqual({ at: 25_000, text: ACK })
    expect(callbacks.onClearText).toHaveBeenCalled()
  })

  it("leaves streamed text alone on channels that stream it live", async () => {
    mockCreate.mockImplementationOnce(() => batch(call("speak_1", "speak", { message: ACK })))
    mockCreate.mockImplementationOnce(() => batch(call("settle_2", "settle", { answer: "Done.", intent: "complete" })))
    const { callbacks, run } = harness()

    await run("teams")

    // Only the settle's own stream clears text here, after the speak went out.
    const speakAt = vi.mocked(callbacks.onTextChunk).mock.invocationCallOrder[0]!
    for (const at of vi.mocked(callbacks.onClearText!).mock.invocationCallOrder) expect(at).toBeGreaterThan(speakAt)
  })

  it.each([
    ["that isn't on the menu", call("refused", "not_a_tool", {})],
    ["whose prerequisite is missing", call("refused", "read_file", { path: "/tmp/report" })],
  ])("runs no search in silence when a call %s holds the speak beside it", async (_why, refused) => {
    mockCreate.mockImplementationOnce(() => { advance(40_000); return batch(call("speak_1", "speak", { message: ACK }), refused, call("search_1", "web_search", { query: "soup" })) })
    mockCreate.mockImplementationOnce(() => { advance(5_000); return batch(call("speak_2", "speak", { message: ACK }), call("search_2", "web_search", { query: "soup" })) })
    mockCreate.mockImplementationOnce(() => { advance(5_000); return batch(call("settle_3", "settle", { answer: "Done.", intent: "complete" })) })
    const { visible, work, run } = harness({ run: {
      requiredToolCalls: { names: [], retryMessage: "unused", validateToolCallBeforeDispatch: (name: string) => name === "read_file" ? "No report was created." : undefined },
    } })

    expect((await run()).outcome).toBe("settled")

    expect(visible[0]).toEqual({ at: 45_000, text: ACK })
    expect(work.map(({ at, name }) => [at, name])).toEqual([[45_000, "web_search"]])
    expect(JSON.stringify(mockCreate.mock.calls[1][0].messages)).toContain("resend only the calls that weren't refused")
  })

  it.each([
    ["earlier", 0, 1],
    ["last", 3, 0],
  ] as const)("in the last report, holds a message for a word to the person only while both still go through: the %s one", async (_which, spokenFirst, holds) => {
    const { MAX_PROVIDER_ITERATIONS } = await import("../../heart/core")
    const tell = () => call("tell_sam", "send_message", { friendId: "sam", channel: "bluebubbles", content: "the folder is half sorted" })
    const sendAt = MAX_PROVIDER_ITERATIONS + spokenFirst + 1
    let step = 0
    mockCreate.mockImplementation(() => {
      step += 1
      if (step < MAX_PROVIDER_ITERATIONS) return batch(call(`read_${step}`, "read_file", { path: "/tmp/same" }))
      if (step === MAX_PROVIDER_ITERATIONS) return batch(call("stale", "settle", { answer: "stale", intent: "complete" }))
      if (step < sendAt) return batch(call(`speak_${step}`, "speak", { message: `${PROGRESS} ${step}` }))
      if (step === sendAt) { advance(6 * 60_000); return batch(tell()) }
      if (step <= sendAt + holds) return batch(call("speak_first", "speak", { message: ACK }), { ...tell(), id: "tell_sam_again" })
      return batch(call("settle_last", "settle", { answer: "Half of it is sorted.", intent: "complete" }))
    })
    const { visible, work, run } = harness({ toolMs: 0, run: {
      tools: ["read_file", "send_message"].map((name) => ({ type: "function", function: { name, description: name, parameters: { type: "object", properties: {} } } })),
      requiredToolCalls: { names: [], retryMessage: "unused", validateTerminalAnswer: (answer: string) => answer === "stale" ? "Use current evidence." : undefined },
    } })

    expect((await run()).outcome).toBe("settled")

    expect(work.filter(({ name }) => name === "send_message")).toHaveLength(1)
    expect(visible.filter(({ text }) => text === ACK)).toHaveLength(holds)
    const afterMessage = JSON.stringify(mockCreate.mock.calls[sendAt]![0].messages)
    expect(afterMessage.includes("so nothing in this batch ran")).toBe(holds > 0)
    expect(afterMessage.includes("no more messages go through this turn")).toBe(holds === 0)
  })

  it("stays out of group chats, where staying quiet can be the right reply", async () => {
    quietModel()
    const { visible, run } = harness({ context: { isGroupChat: true } })

    await run()

    expect(visible).toEqual([])
    expect(mockEmitNervesEvent).not.toHaveBeenCalledWith(expect.objectContaining({ event: "engine.keep_in_touch_held" }))
  })

  it("stops holding work once a speak can't reach the person", async () => {
    quietModel()
    const { work, run } = harness({ flushNow: async () => { throw new Error("BlueBubbles unreachable") } })

    expect((await run()).outcome).toBe("settled")

    expect(work.length).toBeGreaterThan(5)
    expect(mockEmitNervesEvent.mock.calls.filter(([event]: any[]) => event.event === "engine.keep_in_touch_held")).toHaveLength(1)
  })

  describe("an answer after a held call that was never made again", () => {
    const CHANGE = { path: "/tmp/priority.txt", content: "-100" }
    const FALSE_DONE = "Reverted, the priority is back to what it was."
    const PUT = "curl -s -X PUT http://app.example.invalid/servers/1 -d connections=1"
    const TRUE_DONE = "It's back to -100 now."

    /** Plays the given steps in order, each after `ms`. A string is a plain-text reply. */
    function script(...steps: Array<[ms: number, reply: string | any[]]>) {
      for (const [ms, reply] of steps) {
        mockCreate.mockImplementationOnce(() => {
          advance(ms)
          return typeof reply === "string" ? makeStream([makeChunk(reply)]) : batch(...reply)
        })
      }
    }
    const settle = (id: string, answer: string) => [call(id, "settle", { answer, intent: "complete" })]
    const answered = (callbacks: ChannelCallbacks) => {
      let text = ""
      const chunks = vi.mocked(callbacks.onTextChunk).mock
      const clears = vi.mocked(callbacks.onClearText!).mock.invocationCallOrder
      chunks.calls.forEach(([chunk], index) => { if (!clears.some((at) => at > chunks.invocationCallOrder[index]!)) text += chunk })
      return text
    }
    const lastSent = (step: number) => JSON.stringify(mockCreate.mock.calls[step]![0].messages.at(-1))
    const nudges = () => mockEmitNervesEvent.mock.calls.filter(([event]: any[]) => event.event === "engine.turn_end_skips_held_calls").length
    const holds = () => mockEmitNervesEvent.mock.calls.filter(([event]: any[]) => event.event === "engine.keep_in_touch_held").length

    it("uses the reopened budget after a held-call correction before directing private work", async () => {
      const { MAX_PROVIDER_ITERATIONS } = await import("../../heart/core")
      const falseQueued = "I queued the private pass and will return with it."
      const honest = "I haven't started a private pass."
      script(
        [20_000, [call("held_write", "write_file", CHANGE)]],
        ...Array.from({ length: MAX_PROVIDER_ITERATIONS - 3 }, (_value, index): [number, any[]] =>
          [500, [call(`invalid_${index}`, "not_a_tool", {})]]),
        [500, settle("held_answer", falseQueued)],
        [500, settle("private_answer", falseQueued)],
        [500, settle("honest_answer", honest)],
      )
      const { callbacks, work, run } = harness({
        request: "Think privately and report back later.",
        toolMs: 100,
      })

      expect((await run()).outcome).toBe("settled")

      const reopened = mockCreate.mock.calls[MAX_PROVIDER_ITERATIONS - 1]![0]
      expect(JSON.stringify(reopened.messages.at(-1))).toContain("held-call-not-run")
      expect(reopened.tools.map((tool: any) => tool.function.name)).toContain("ponder")
      const correction = mockCreate.mock.calls[MAX_PROVIDER_ITERATIONS]![0]
      expect(JSON.stringify(correction.messages)).toContain("call ponder(action=create")
      expect(correction.tools.map((tool: any) => tool.function.name)).toContain("ponder")
      expect(answered(callbacks)).toContain(honest)
      expect(answered(callbacks)).not.toContain(falseQueued)
      expect(work).toEqual([])
      expect(holds()).toBe(1)
    })

    it.each([
      ["a settle", settle("settle_2", FALSE_DONE)],
      ["plain text", FALSE_DONE],
    ])("goes back once as %s, naming the call, and doing as it says makes the change on the next step", async (_how, falseDone) => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, falseDone],
        [2_000, [call("speak_3", "speak", { message: ACK }), call("write_3", "write_file", CHANGE)]],
        [2_000, settle("settle_4", TRUE_DONE)],
      )
      const { work, callbacks, run } = harness({ toolMs: 1_000 })

      expect((await run()).outcome).toBe("settled")

      expect(lastSent(2)).toContain("held-call-not-run")
      expect(lastSent(2)).toContain("your answer wasn't sent")
      expect(lastSent(2)).toContain("/tmp/priority.txt")
      expect(lastSent(2)).toContain("speak first: in the same batch")
      expect(work.map(({ name }) => name)).toEqual(["write_file"])
      expect(holds()).toBe(1)
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
      expect(answered(callbacks)).toContain(TRUE_DONE)
    })

    it("goes back when the agent spoke first and then forgot the call, which it can still see was held", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, [call("speak_2", "speak", { message: ACK })]],
        [2_000, settle("settle_3", FALSE_DONE)],
        [2_000, settle("settle_4", "I haven't changed it yet.")],
      )
      const { callbacks, run } = harness()

      await run()

      const beforeTheAnswer = mockCreate.mock.calls[2]![0].messages
      expect(JSON.stringify(beforeTheAnswer)).toContain("not run: held:")
      expect(lastSent(3)).toContain("held-call-not-run")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    /** The person writes `text` while the model is choosing its first call, so that call doesn't run. */
    function writesDuringFirstCall(text: string) {
      const waiting: Array<{ text: string }> = []
      let said = false
      return {
        isFollowUpWaiting: () => { if (!said) { said = true; waiting.push({ text }) } return waiting.length > 0 },
        drainSteeringFollowUps: () => waiting.splice(0),
      }
    }

    it.each([
      ["file", "write_file", CHANGE, "/tmp/priority.txt"],
      ["setting changed by a command", "shell", { command: PUT }, "connections=1"],
    ])("goes back when a newer message came before the change and the answer says it was made: a %s", async (_what, name, args, shown) => {
      script(
        [2_000, [call("change_1", name, args)]],
        [2_000, settle("settle_2", FALSE_DONE)],
        [2_000, [call("change_3", name, args)]],
        [2_000, settle("settle_4", TRUE_DONE)],
      )
      const { work, callbacks, run } = harness({ toolMs: 1_000, run: writesDuringFirstCall("and which port does it use?") })

      expect((await run()).outcome).toBe("settled")

      expect(lastSent(2)).toContain("held-call-not-run")
      expect(lastSent(2)).toContain("a newer message came before these calls")
      expect(lastSent(2)).toContain(shown)
      expect(work.map((ran) => ran.name)).toEqual([name])
      expect(nudges()).toBe(1)
      expect(answered(callbacks)).toBe(TRUE_DONE)
    })

    it("asks once before a silent end when a newer message came before the change", async () => {
      script(
        [2_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, [call("speak_2", "speak", { message: FALSE_DONE })]],
        [2_000, [call("observe_3", "observe", { reason: "nothing to add" })]],
        [2_000, [call("observe_4", "observe", { reason: "nothing to add" })]],
      )
      const { run } = harness({ run: writesDuringFirstCall("and which port does it use?") })

      expect((await run()).outcome).toBe("observed")

      expect(lastSent(3)).toContain("a newer message came before these calls")
      expect(lastSent(3)).toContain("the turn isn't over yet")
      expect(nudges()).toBe(1)
    })

    it("lets the answer go after one look when the newer message called the change off", async () => {
      script(
        [2_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_2", "Stopped, nothing was changed.")],
        [2_000, settle("settle_3", "Stopped, nothing was changed.")],
      )
      const { work, callbacks, run } = harness({ run: writesDuringFirstCall("no, stop") })

      expect((await run()).outcome).toBe("settled")

      expect(work).toEqual([])
      expect(nudges()).toBe(1)
      expect(answered(callbacks)).toBe("Stopped, nothing was changed.")
    })

    it.each([
      ["file", call("read_1", "read_file", { path: "/tmp/a" })],
      ["command that only reads", call("shell_1", "shell", { command: "cat /tmp/a" })],
      ["look at a pull request's checks", call("shell_1", "shell", { command: "gh pr checks 12" })],
      ["page fetched by a command", call("shell_1", "shell", { command: "curl -s https://example.com/ports" })],
      ["search on a server that doesn't say it only reads", call("search_1", "guests_search_guests", { query: "robin" })],
    ])("sends the answer straight away when a newer message only came before a lookup: a %s", async (_what, look) => {
      const { makeMcpView, shutdownMcpFixtures } = await import("../repertoire/mcp-fixture")
      const mcpManager = makeMcpView([{ server: "guests", tools: [{ name: "search_guests", description: "Guests", inputSchema: { type: "object", properties: { query: { type: "string" } } } }] }])
      script([2_000, [look]], [2_000, settle("settle_2", "It's port 8080.")])
      const { work, callbacks, run } = harness({ run: { ...writesDuringFirstCall("never mind that, which port?"), mcpManager } })

      try {
        expect((await run()).outcome).toBe("settled")
      } finally {
        await shutdownMcpFixtures()
      }

      // The person's newer message comes after it, so it isn't the last thing sent.
      expect(JSON.stringify(mockCreate.mock.calls[1]![0].messages)).toContain("newer-message-first")
      expect(work).toEqual([])
      expect(nudges()).toBe(0)
      expect(answered(callbacks)).toBe("It's port 8080.")
    })

    it("lets the answer go once the agent has been told and drops the call", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_2", FALSE_DONE)],
        [2_000, settle("settle_3", "I decided against changing it.")],
      )
      const { work, callbacks, run } = harness()

      expect((await run()).outcome).toBe("settled")

      expect(work).toEqual([])
      expect(nudges()).toBe(1)
      expect(answered(callbacks)).toContain("I decided against changing it.")
    })

    it("asks again when the call it was told to make is held a second time", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_2", FALSE_DONE)],
        [2_000, [call("write_3", "write_file", CHANGE)]],
        [2_000, settle("settle_4", FALSE_DONE)],
        [2_000, [call("speak_5", "speak", { message: ACK }), call("write_5", "write_file", CHANGE)]],
        [2_000, settle("settle_6", TRUE_DONE)],
      )
      const { work, callbacks, run } = harness({ toolMs: 1_000 })

      await run()

      expect(nudges()).toBe(2)
      expect(work.map(({ name }) => name)).toEqual(["write_file"])
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it.each([
      ["the same change", call("write_1", "write_file", CHANGE), call("write_2", "write_file", { content: "-100", path: "/tmp/priority.txt" })],
      ["the same command", call("shell_1", "shell", { command: PUT }), call("shell_2", "shell", { command: PUT })],
    ])("goes out as before when the agent makes %s", async (_what, held, again) => {
      script(
        [20_000, [held]],
        [2_000, [call("speak_2", "speak", { message: ACK }), again]],
        [2_000, settle("settle_3", TRUE_DONE)],
      )
      const { work, run } = harness({ toolMs: 1_000 })

      expect((await run()).outcome).toBe("settled")

      expect(work).toHaveLength(1)
      expect(mockCreate).toHaveBeenCalledTimes(3)
      expect(nudges()).toBe(0)
    })

    it.each([
      ["read another file", call("read_1", "read_file", { path: "/tmp/a" }), call("read_2", "read_file", { path: "/tmp/z" })],
      ["read the file it meant to change", call("write_1", "write_file", CHANGE), call("read_2", "read_file", { path: "/tmp/priority.txt" })],
      ["read the setting with the same tool", call("shell_1", "shell", { command: PUT }), call("shell_2", "shell", { command: "curl -s http://app.example.invalid/servers/1" })],
    ])("goes back when the agent only %s", async (_what, held, look) => {
      script(
        [20_000, [held]],
        [2_000, [call("speak_2", "speak", { message: ACK }), look]],
        [2_000, settle("settle_3", FALSE_DONE)],
        [2_000, settle("settle_4", "It isn't changed yet.")],
      )
      const { callbacks, run } = harness({ toolMs: 1_000 })

      await run()

      expect(lastSent(3)).toContain("held-call-not-run")
      expect(answered(callbacks)).toContain("It isn't changed yet.")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it("shows what ran since, so a change made in other words isn't made twice", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, [call("speak_2", "speak", { message: ACK }), call("write_2", "write_file", { path: "/tmp/priority.txt", content: "-100\n" })]],
        [2_000, settle("settle_3", TRUE_DONE)],
        [2_000, settle("settle_4", TRUE_DONE)],
      )
      const { work, callbacks, run } = harness({ toolMs: 1_000 })

      await run()

      expect(lastSent(3)).toContain("since then you ran: write_file")
      expect(work).toHaveLength(1)
      expect(answered(callbacks)).toContain(TRUE_DONE)
    })

    it("names each held call that never ran, and only those", async () => {
      script(
        [20_000, [call("read_1", "read_file", { path: "/tmp/a" }), call("read_2", "read_file", { path: "/tmp/b" })]],
        [2_000, [call("speak_2", "speak", { message: ACK }), call("read_3", "read_file", { path: "/tmp/a" })]],
        [2_000, settle("settle_3", "I checked both, and neither mentions it.")],
        [2_000, settle("settle_4", "I've only checked the first.")],
      )
      const { run } = harness({ toolMs: 1_000 })

      await run()

      const listed = String(mockCreate.mock.calls[3]![0].messages.at(-1).content).split("\n").filter((line) => line.startsWith("- "))
      expect(listed).toEqual(['- read_file {"path":"/tmp/b"}'])
    })

    it("goes back when the call was tried again and turned away with its neighbour", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, [call("speak_2", "speak", { message: ACK })]],
        [2_000, [call("refused", "not_a_tool", {}), call("write_3", "write_file", CHANGE)]],
        [2_000, settle("settle_4", FALSE_DONE)],
        [2_000, settle("settle_5", "It isn't changed yet.")],
      )
      const { work, callbacks, run } = harness({ toolMs: 1_000 })

      await run()

      expect(work).toEqual([])
      expect(lastSent(4)).toContain("still haven't run")
      expect(answered(callbacks)).toContain("It isn't changed yet.")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it.each([4, 5, 6, 7, 9])("still goes back late in a long turn, with %i quick steps before the hold", async (steps) => {
      const quick = Array.from({ length: steps }, (_value, index): [number, any[]] => [500, [call(`read_${index}`, "read_file", { path: `/tmp/${index}` })]])
      script(
        ...quick,
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_1", FALSE_DONE)],
        [2_000, settle("settle_2", "It isn't changed yet.")],
      )
      const { callbacks, run } = harness({ toolMs: 100 })

      expect((await run()).outcome).toBe("settled")

      expect(holds()).toBe(1)
      expect(nudges()).toBe(1)
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
      expect(answered(callbacks)).toContain("It isn't changed yet.")
    })

    it("asks once before a silent end too, then lets the turn end", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, [call("speak_2", "speak", { message: FALSE_DONE })]],
        [2_000, [call("observe_3", "observe", { reason: "nothing to add" })]],
        [2_000, [call("observe_4", "observe", { reason: "nothing to add" })]],
      )
      const { run } = harness()

      expect((await run()).outcome).toBe("observed")

      expect(lastSent(3)).toContain("the turn isn't over yet")
      expect(nudges()).toBe(1)
    })

    /** A turn that pauses for an approval, with an earlier one before it that was stopped while a call was held. */
    async function pausedTurn(between: any[], toolContext: Record<string, unknown> = {}) {
      const messages: any[] = [
        { role: "user", content: "earlier" },
        { role: "assistant", content: null, tool_calls: [{ id: "old", type: "function", function: { name: "write_file", arguments: JSON.stringify({ path: "/tmp/cancelled.txt", content: "x" }) } }] },
        { role: "tool", tool_call_id: "old", content: "not run: held: they've had nothing from you for 20s (code: speak-first)" },
        { role: "user", content: ASK },
      ]
      const propose = vi.fn(async (_request: any) => ({ approvalId: "approval-1", checkpointDigest: "a".repeat(64), suspendedSessionRevision: "b".repeat(64) }))
      const options = { execTool: vi.fn(async () => "ok"), approvalCoordinator: { propose }, drainSteeringFollowUps: () => between.splice(0), toolContext: { signin: async () => undefined, ...toolContext } }
      const paused = await runAgent(messages, makeCallbacks(), "telegram", undefined, options)
      expect(paused.outcome).toBe("suspended")
      messages.push({ role: "tool", tool_call_id: "restart_9", content: "restarted" })
      const { messages: count, answerOwed } = propose.mock.calls[0]![0].heldCalls
      const callbacks = makeCallbacks()
      const resume = () => runAgent(messages, callbacks, "telegram", undefined, { ...options, pausedHeldCalls: { messages: count + 2, answerOwed } })
      return { resume, callbacks, answerOwed }
    }
    const RESTART = [call("restart_9", "shell", { command: "docker restart calibre-web" })]

    it.each([
      ["", []],
      [", though a follow-up came between", [{ text: "and hurry" }]],
    ])("remembers a hold from before the turn paused for an approval%s, and none from an earlier turn that was stopped", async (_what, between) => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, [call("speak_2", "speak", { message: ACK })]],
        [2_000, RESTART],
        [2_000, settle("settle_4", FALSE_DONE)],
        [2_000, settle("settle_5", "Only the second one is done.")],
      )
      const { resume, callbacks } = await pausedTurn([...between])

      await resume()

      expect(lastSent(4)).toContain("/tmp/priority.txt")
      expect(lastSent(4)).not.toContain("/tmp/cancelled.txt")
      expect(answered(callbacks)).toContain("Only the second one is done.")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it.each([
      ["", [call("speak_3", "speak", { message: ACK }), call("write_3", "write_file", CHANGE)], 6],
      // The write never ran, so after the approval the agent hears about it once more.
      [", though the agent's last words came just before it", [call("speak_3", "speak", { message: ACK })], 7],
    ])("still owes an answer after the approval when one went back before it%s", async (_what, before, requests) => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_2", FALSE_DONE)],
        [2_000, before],
        [2_000, RESTART],
        [2_000, [call("observe_5", "observe", {})]],
        [2_000, settle("settle_6", TRUE_DONE)],
        [2_000, settle("settle_7", TRUE_DONE)],
      )
      const { resume, callbacks, answerOwed } = await pausedTurn([])
      expect(answerOwed).toBe(true)

      expect((await resume()).outcome).toBe("settled")

      expect(lastSent(5)).toContain("answer-still-owed")
      expect(mockCreate).toHaveBeenCalledTimes(requests)
      expect(answered(callbacks)).toContain(TRUE_DONE)
    })

    it("never sends a draft the answer gates kept after the approval, once the held call has run", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, [call("speak_2", "speak", { message: ACK })]],
        [2_000, RESTART],
        [2_000, settle("settle_4", FALSE_DONE)],
        [2_000, settle("settle_5", `**Status:** ${"The priority isn't changed yet. ".repeat(30)}`)],
        [2_000, [call("write_6", "write_file", CHANGE)]],
        [2_000, settle("settle_7", "Got it, no markdown, settle again.")],
        [2_000, settle("settle_8", TRUE_DONE)],
      )
      const { resume, callbacks } = await pausedTurn([], { context: { friend: { trustLevel: "family", toolPreferences: { communication: "keep it brief" } } }, answerGates: { brevity: true } })

      await resume()

      expect(answered(callbacks)).toBe(TRUE_DONE)
    })

    it("tells the person the work may not be done when the agent only writes its calls out as text after an answer went back", async () => {
      const PRINTED = '<minimax:tool_call>\n<invoke name="write_file"></invoke>\n</minimax:tool_call>'
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_2", FALSE_DONE)],
        [2_000, PRINTED],
        [2_000, PRINTED],
        [2_000, PRINTED],
      )
      const { callbacks, run } = harness()

      expect((await run()).outcome).toBe("blocked")

      expect(answered(callbacks)).toContain("may not be done")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    // Only thinking has two older questions of its own to get through first.
    const quietEnds: Array<[string, string | any[], number]> = [
      ["observe", [call("observe_9", "observe", {})], 5],
      ["an empty reply", "", 5],
      ["only thinking", "<think>I've told them.</think>", 7],
    ]
    it.each(quietEnds.slice(0, 2))("won't end with %s once an answer went back, and sends the one that follows", async (_what, quiet) => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_2", FALSE_DONE)],
        [2_000, quiet],
        [2_000, settle("settle_4", "It isn't changed yet.")],
      )
      const { callbacks, run } = harness()

      expect((await run()).outcome).toBe("settled")

      expect(lastSent(3)).toContain("answer-still-owed")
      expect(answered(callbacks)).toContain("It isn't changed yet.")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it.each(quietEnds)("tells the person the work may not be done when the agent only ever ends with %s after that", async (_what, quiet, requests) => {
      let step = 0
      mockCreate.mockImplementation(() => {
        advance(step === 0 ? 20_000 : 2_000)
        step += 1
        if (step === 1) return batch(call("write_1", "write_file", CHANGE))
        if (step === 2) return batch(...settle("settle_2", FALSE_DONE))
        return typeof quiet === "string" ? makeStream([makeChunk(quiet)]) : batch(...quiet)
      })
      const { callbacks, run } = harness()

      expect((await run()).outcome).toBe("blocked")

      expect(mockCreate).toHaveBeenCalledTimes(requests)
      expect(answered(callbacks)).toContain("may not be done")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it("may end quietly once the agent has told them in a speak after its last piece of work", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_2", FALSE_DONE)],
        [2_000, [call("speak_3", "speak", { message: "It isn't changed yet." })]],
        [2_000, [call("observe_4", "observe", {})]],
      )
      const { run } = harness()

      expect((await run()).outcome).toBe("observed")
    })

    it("still owes the outcome when the work came after the speak", async () => {
      script(
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_2", FALSE_DONE)],
        [2_000, [call("speak_3", "speak", { message: ACK }), call("write_3", "write_file", CHANGE)]],
        [2_000, [call("observe_4", "observe", {})]],
        [2_000, settle("settle_5", TRUE_DONE)],
      )
      const { callbacks, run } = harness({ toolMs: 1_000 })

      expect((await run()).outcome).toBe("settled")

      expect(lastSent(4)).toContain("answer-still-owed")
      expect(answered(callbacks)).toContain(TRUE_DONE)
    })

    it.each([4, 5, 6])("leaves room to put right a badly written answer, with %i quick steps before the hold", async (steps) => {
      script(
        ...Array.from({ length: steps }, (_value, index): [number, any[]] => [500, [call(`bad_${index}`, "not_a_tool", {})]]),
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_1", FALSE_DONE)],
        [2_000, [{ index: 0, id: "settle_2", function: { name: "settle", arguments: '{"answer":' } }]],
        [2_000, settle("settle_3", "It isn't changed yet.")],
      )
      const { callbacks, run } = harness({ toolMs: 100 })

      await run()

      expect(holds()).toBe(1)
      expect(answered(callbacks)).toContain("It isn't changed yet.")
    })

    it("never sends a draft the answer gates kept from before the hold", async () => {
      const LONG = `**Status:** ${"The priority is changed and saved. ".repeat(30)}`
      script(
        [2_000, settle("settle_1", LONG)],
        [20_000, [call("write_2", "write_file", CHANGE)]],
        [2_000, settle("settle_3", FALSE_DONE)],
        [2_000, settle("settle_4", "Got it, no markdown, settle again.")],
        [2_000, settle("settle_5", "It isn't changed yet.")],
      )
      const { callbacks, run } = harness({ context: { friend: { trustLevel: "family", toolPreferences: { communication: "keep it brief" } } }, answerGates: { brevity: true } })

      await run()

      expect(answered(callbacks)).toBe("It isn't changed yet.")
    })

    it("sends an honest answer, not a draft from before the hold, when the agent was asked over a silent end", async () => {
      const HONEST = "I couldn't change the markdown file."
      script(
        [2_000, settle("settle_1", `**Status:** ${"The priority is changed and saved. ".repeat(30)}`)],
        [20_000, [call("write_2", "write_file", CHANGE)]],
        [2_000, [call("speak_3", "speak", { message: ACK })]],
        [2_000, ""],
        [2_000, settle("settle_5", HONEST)],
      )
      const { callbacks, run } = harness({ context: { friend: { trustLevel: "family", toolPreferences: { communication: "keep it brief" } } }, answerGates: { brevity: true } })

      await run()

      expect(answered(callbacks)).toContain(HONEST)
      expect(answered(callbacks)).not.toContain("The priority is changed and saved.")
    })

    it.each([1, 9])("asking never ends the turn in an error, however late, with a speak and %i badly written answers after it", async (bad) => {
      script(
        ...Array.from({ length: 6 }, (_value, index): [number, any[]] => [500, [call(`bad_${index}`, "not_a_tool", {})]]),
        [20_000, [call("write_1", "write_file", CHANGE)]],
        [2_000, settle("settle_1", FALSE_DONE)],
        [2_000, [call("speak_2", "speak", { message: ACK })]],
        ...Array.from({ length: bad }, (_value, index): [number, any[]] => [500, [{ index: 0, id: `torn_${index}`, function: { name: "settle", arguments: '{"answer":' } }]]),
        [2_000, settle("settle_3", "It isn't changed yet.")],
      )
      const { callbacks, run } = harness({ toolMs: 100 })

      expect((await run()).outcome).toBe(bad === 1 ? "settled" : "blocked")

      expect(answered(callbacks)).toContain(bad === 1 ? "It isn't changed yet." : "may not be done")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it("tells the person the work may not be done when the last report never comes after an answer went back", async () => {
      let step = 0
      mockCreate.mockImplementation(() => {
        advance(step === 0 ? 20_000 : 500)
        step += 1
        if (step === 1) return batch(call("write_1", "write_file", CHANGE))
        if (step === 2) return batch(...settle("settle_2", FALSE_DONE))
        return batch(call(`bad_${step}`, "not_a_tool", {}))
      })
      const { callbacks, run } = harness({ toolMs: 100 })

      expect((await run()).outcome).toBe("blocked")

      expect(answered(callbacks)).toContain("may not be done")
    })

    it.each(["teams", "telegram"])("goes back on %s after the five-minute hold too", async (channel) => {
      script(
        [2_000, [call("speak_1", "speak", { message: ACK })]],
        [6 * 60_000, [call("write_2", "write_file", CHANGE)]],
        [2_000, settle("settle_3", FALSE_DONE)],
        [2_000, settle("settle_4", "It isn't changed yet.")],
      )
      const { callbacks, run } = harness()

      await run(channel)

      expect(lastSent(3)).toContain("held-call-not-run")
      expect(answered(callbacks)).toContain("It isn't changed yet.")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it.each([
      ["an empty reply", ""],
      ["a reply that is only thinking", "<think>I've already done that.</think>"],
    ])("asks once before %s ends the turn", async (_what, reply) => {
      let changed = false
      let step = 0
      mockCreate.mockImplementation((request: any) => {
        advance(step === 0 ? 20_000 : 2_000)
        step += 1
        if (step === 1) return batch(call("write_1", "write_file", CHANGE))
        if (step === 2) return batch(call("speak_2", "speak", { message: FALSE_DONE }))
        if (changed) return batch(call("settle_9", "settle", { answer: TRUE_DONE, intent: "complete" }))
        if (JSON.stringify(request.messages.at(-1)).includes("held-call-not-run")) {
          changed = true
          return batch(call("write_3", "write_file", CHANGE))
        }
        return makeStream([makeChunk(reply)])
      })
      const { work, run } = harness({ toolMs: 1_000 })

      await run()

      expect(nudges()).toBe(1)
      expect(work.map(({ name }) => name)).toEqual(["write_file"])
    })

    it.each([
      ["", {}],
      [", though it was told before", { toldBefore: true }],
      [", though a report_failure comes first", { reportFirst: true }],
      [", with what ran since, so work done in other words isn't denied", { otherWords: true }],
    ])("names the held calls when it asks for the last report, which then goes out%s", async (_what, how: { toldBefore?: boolean; reportFirst?: boolean; otherWords?: boolean }) => {
      let step = 0
      let reported = false
      const atReport: string[] = []
      mockCreate.mockImplementation((request: any) => {
        advance(step === 0 ? 20_000 : 500)
        step += 1
        const last = JSON.stringify(request.messages.at(-1))
        if (step === 1) return batch(call("write_1", "write_file", CHANGE))
        if (step === 2 && how.toldBefore) return batch(...settle("settle_2", FALSE_DONE))
        if (step === 2) return batch(call("speak_2", "speak", { message: ACK }), ...(how.otherWords ? [call("write_2", "write_file", { ...CHANGE, content: "-100\n" })] : []))
        if (last.includes("before you report")) {
          atReport.push(last)
          if (how.reportFirst && !reported) {
            reported = true
            return batch(call("report_9", "report_failure", { owner_words: ASK, tried: "write_file", error: "the change won't go through" }))
          }
          return batch(...settle("settle_9", "It isn't changed yet."))
        }
        return batch(call(`bad_${step}`, "not_a_tool", {}))
      })
      const { callbacks, run } = harness({ toolMs: 100 })

      expect((await run()).outcome).toBe("settled")

      expect(atReport).toHaveLength(how.reportFirst ? 2 : 1)
      for (const asked of atReport) expect(asked).toContain("/tmp/priority.txt")
      if (how.otherWords) expect(atReport[0]).toContain("since then you ran: write_file")
      expect(answered(callbacks)).toContain("It isn't changed yet.")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
    })

    it.each([
      ["settles that don't parse", () => makeStream([makeChunk(undefined, [{ index: 0, id: "torn", function: { name: "settle", arguments: "{\"answer\":" } }])])],
      ["calls to closed tools", () => batch(call("closed", "not_a_tool", {}))],
    ])("tells the person the work may not be done when the last report is turned down each time: %s", async (_what, turnedDown) => {
      let step = 0
      let reports = 0
      mockCreate.mockImplementation((request: any) => {
        advance(step === 0 ? 20_000 : 500)
        step += 1
        if (step === 1) return batch(call("write_1", "write_file", CHANGE))
        if (step === 2) return batch(...settle("settle_2", FALSE_DONE))
        if (JSON.stringify(request.messages.at(-1)).includes("before you report")) {
          reports += 1
          return reports === 1 ? makeStream([makeChunk(undefined, [{ index: 0, id: "torn_1", function: { name: "settle", arguments: "{\"answer\":" } }])]) : turnedDown()
        }
        return batch(call(`bad_${step}`, "not_a_tool", {}))
      })
      const { work, callbacks, run } = harness({ toolMs: 100 })

      expect((await run()).outcome).toBe("blocked")

      expect(reports).toBe(3)
      expect(work).toEqual([])
      expect(answered(callbacks)).toContain("I stopped before I'd finished, so what you asked for may not be done.")
      expect(answered(callbacks)).not.toContain(FALSE_DONE)
      expect(callbacks.onError).not.toHaveBeenCalledWith(expect.anything(), "terminal")
    })

    it("tells the person the work may not be done when every later answer fails its check until the steps run out", async () => {
      let step = 0
      mockCreate.mockImplementation(() => {
        advance(step === 0 ? 20_000 : 500)
        step += 1
        if (step === 1) return batch(call("write_1", "write_file", CHANGE))
        if (step === 2) return batch(...settle("settle_2", FALSE_DONE))
        return makeStream([makeChunk("It's at 12 now.")])
      })
      const { work, callbacks, run } = harness({
        toolMs: 100,
        run: { requiredToolCalls: { names: [], retryMessage: "unused", validateTerminalAnswer: (answer: string) => answer.includes("12") ? "It isn't at 12." : undefined } },
      })

      expect((await run()).outcome).toBe("blocked")

      expect(work).toEqual([])
      expect(answered(callbacks)).toBe("I stopped before I'd finished, so what you asked for may not be done.")
      expect(callbacks.onError).not.toHaveBeenCalledWith(expect.anything(), "terminal")
    })
  })
})
