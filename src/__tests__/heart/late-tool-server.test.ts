import { EventEmitter } from "node:events"
import { PassThrough } from "node:stream"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const spawned = vi.hoisted(() => ({ next: (): unknown => { throw new Error("no server set up") } }))

vi.mock("child_process", () => ({ execSync: vi.fn(), spawnSync: vi.fn(), spawn: vi.fn(() => spawned.next()) }))

vi.mock("../../repertoire/skills", () => ({ listSkills: vi.fn(), loadSkill: vi.fn() }))

vi.mock("../../heart/identity", () => ({
  loadAgentConfig: vi.fn(() => ({
    name: "testagent",
    humanFacing: { provider: "minimax", model: "minimax-text-01" },
    agentFacing: { provider: "minimax", model: "minimax-text-01" },
  })),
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

const mockCreate = vi.fn()
vi.mock("openai", () => {
  class MockOpenAI {
    chat = { completions: { create: mockCreate } }
    responses = { create: vi.fn() }
  }
  return { default: MockOpenAI, AzureOpenAI: MockOpenAI }
})

vi.mock("@anthropic-ai/sdk", () => ({ default: class { messages = { create: vi.fn() } } }))

vi.mock("../../mind/note-search", () => ({ injectNoteSearchContext: vi.fn().mockResolvedValue(undefined) }))

import type { ChannelCallbacks, RunAgentOptions } from "../../heart/core"
import type { McpManager, McpTurnView } from "../../repertoire/mcp-manager"

const OWNER = { agentName: "testagent", agentRoot: "/mock/repo/testagent" }
const TOOL = "mcp__desk__task_create"
/** Longer than a server is given to start, whichever limit `mcp-client.ts` has. */
const TOO_LONG = 120_000

/** A made-up tool server over the real client: it answers `initialize` after `delayMs`, and everything else at once. */
function fakeServer(delayMs: number, calls: string[]) {
  const stdout = new PassThrough()
  const server = Object.assign(new EventEmitter(), {
    stdout, stderr: new PassThrough(), killed: false,
    stdin: {
      writable: true,
      write: (line: string) => {
        const request = JSON.parse(line)
        const answer = (result: unknown) => { stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id: request.id, result })}\n`) }
        if (request.method === "initialize") setTimeout(() => answer({}), delayMs)
        if (request.method === "tools/list") {
          answer({ tools: [{ name: "task_create", description: "Saves a card.", inputSchema: { type: "object", properties: { title: { type: "string" } }, required: ["title"] } }] })
        }
        if (request.method === "tools/call") {
          calls.push(request.params.arguments.title)
          answer({ content: [{ type: "text", text: "card saved" }] })
        }
        return true
      },
    },
    kill: () => { server.killed = true; setImmediate(() => server.emit("close", null)); return true },
  })
  return server
}

function step(...calls: Array<[name: string, args: Record<string, unknown>]>) {
  const chunk = { choices: [{ delta: { tool_calls: calls.map(([name, args], index) => ({ index, id: `${name}-${mockCreate.mock.calls.length}-${index}`, function: { name, arguments: JSON.stringify(args) } })) } }] }
  return { [Symbol.asyncIterator]: async function* () { yield chunk } }
}

const say = (content: string) => ({ [Symbol.asyncIterator]: async function* () { yield { choices: [{ delta: { content } }] } } })
const settle = (answer: string) => step(["settle", { answer, intent: "complete" }])
const sent = (call: number): string => JSON.stringify(mockCreate.mock.calls[call]![0].messages)
const offered = (call: number): string[] => (mockCreate.mock.calls[call]![0].tools ?? []).map((tool: any) => tool.function.name)

function makeCallbacks(): ChannelCallbacks {
  return {
    onModelStart: vi.fn(), onModelStreamStart: vi.fn(), onTextChunk: vi.fn(), onReasoningChunk: vi.fn(),
    onToolStart: vi.fn(), onToolEnd: vi.fn(), onError: vi.fn(), onClearText: vi.fn(), flushNow: vi.fn(),
  }
}

describe("a turn whose tool server starts late", () => {
  let runAgent: typeof import("../../heart/core").runAgent
  let manager: McpManager
  let saved: string[]

  beforeEach(async () => {
    vi.resetModules()
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] })
    mockCreate.mockReset()
    saved = []
    const config = await import("../../heart/config")
    config.resetConfigCache()
    config.patchRuntimeConfig({ providers: { minimax: { apiKey: "test-key", model: "test-model" } } })
    runAgent = (await import("../../heart/core")).runAgent
    manager = new (await import("../../repertoire/mcp-manager")).McpManager()
  })

  afterEach(async () => {
    // Shutting down waits for a start that is under way, which only ends as time passes.
    await whilePassing(manager.shutdown())
    vi.useRealTimers()
  })

  /** Lets time pass until `work` is done. */
  async function whilePassing<T>(work: Promise<T>): Promise<T> {
    let done = false
    const finished = work.finally(() => { done = true })
    finished.catch(() => undefined)
    while (!done) {
      await vi.advanceTimersByTimeAsync(500)
      await new Promise((resolve) => setImmediate(resolve))
    }
    return finished
  }

  /** The view a turn gets after the server missed its first start; later starts take `laterMs`. */
  async function viewWithoutDesk(laterMs: number): Promise<McpTurnView> {
    let starts = 0
    spawned.next = () => fakeServer(starts++ === 0 ? TOO_LONG : laterMs, saved)
    const view = await whilePassing(manager.start(OWNER, { desk: { command: "desk", cwd: "/" } }, { desk: "desk" }))
    expect(view!.entries.map((entry) => entry.tools)).toEqual([[]])
    return view!
  }

  const run = (messages: any[], view: McpTurnView, options: RunAgentOptions = {}, signal?: AbortSignal) =>
    runAgent(messages, makeCallbacks(), "cli", signal, { mcpManager: view, toolContext: { signin: async () => undefined, ...OWNER }, ...options })

  const request = (): any[] => [{ role: "user", content: "save a card called Milk" }]

  it("runs a call to the server's tool once the server is up, in the same turn", async () => {
    const view = await viewWithoutDesk(0)
    mockCreate.mockImplementationOnce(() => step([TOOL, { title: "Milk" }])).mockImplementationOnce(() => settle("saved it"))
    const messages = request()
    const result = await whilePassing(run(messages, view))

    expect(saved).toEqual(["Milk"])
    expect(messages.find((message) => message.role === "tool" && message.tool_call_id.startsWith(TOOL)).content).toContain("card saved")
    expect(result.outcome).toBe("settled")
    expect(offered(1)).toContain(TOOL)
  })

  it("tells the agent the server is missing, then that it's up, and keeps neither note in the history", async () => {
    const view = await viewWithoutDesk(0)
    mockCreate
      .mockImplementationOnce(() => step([TOOL, { title: "Milk" }]))
      .mockImplementationOnce(() => step([TOOL, { title: "Eggs" }]))
      .mockImplementationOnce(() => settle("saved both"))
    const messages = request()
    await whilePassing(run(messages, view))

    expect(sent(0)).toMatch(/tool server \\"desk\\" isn't up yet.*it took too long to start.*being started again/)
    expect(sent(1)).toContain(`tool server \\"desk\\" is up now, and its tools are here: ${TOOL}`)
    expect(sent(2)).not.toContain("[runtime]")
    expect(JSON.stringify(messages)).not.toContain("[runtime]")
    expect(saved).toEqual(["Milk", "Eggs"])
  })

  it("brings the tools in between two steps when the server comes up while the agent does other work", async () => {
    const view = await viewWithoutDesk(0)
    mockCreate
      .mockImplementationOnce(async () => { await vi.advanceTimersByTimeAsync(5_000); return step(["find_tools", { query: "save a card" }]) })
      .mockImplementationOnce(() => step([TOOL, { title: "Milk" }]))
      .mockImplementationOnce(() => settle("saved it"))
    await whilePassing(run(request(), view))

    expect(sent(1)).toContain("is up now")
    expect(saved).toEqual(["Milk"])
  })

  it.each([
    ["alone", []],
    ["beside another tool", [["find_tools", { query: "card" }]]],
  ])("waits for the server when a change that failed earlier is still open and the new one is called %s", async (_how, beside) => {
    const view = await viewWithoutDesk(5_000)
    mockCreate
      .mockImplementationOnce(() => step([TOOL, { title: "Milk" }], ...beside as Array<[string, Record<string, unknown>]>))
      .mockImplementationOnce(() => step([TOOL, { title: "Milk" }]))
      .mockImplementation(() => settle("saved it"))
    const messages = [
      ...request(),
      { role: "assistant", content: null, tool_calls: [{ id: "earlier", type: "function", function: { name: "write_file", arguments: JSON.stringify({ path: "/mock/milk.txt", content: "Milk" }) } }] },
      { role: "tool", tool_call_id: "earlier", content: "error: disk full" },
      { role: "assistant", content: "It failed." },
      ...request(),
    ]
    const result = await whilePassing(run(messages, view))

    expect(offered(0)).toEqual(["write_file"])
    expect(sent(1)).toContain("isn't up yet")
    const refused = messages.filter((message) => message.role === "tool" && message.tool_call_id.includes("-1-")).map((message) => message.content)
    expect(refused).toHaveLength(1 + beside.length)
    for (const answer of refused) expect(answer).toContain("has not succeeded since: write_file")
    expect(saved).toEqual(["Milk"])
    expect(result.outcome).toBe("settled")
  })

  it("says so when the server never comes up, and answers its tools' calls with why", async () => {
    const view = await viewWithoutDesk(TOO_LONG)
    for (let call = 0; call < 6; call++) mockCreate.mockImplementationOnce(() => step([TOOL, { title: "Milk" }], ["find_tools", { query: "card" }]))
    mockCreate.mockImplementationOnce(() => settle("couldn't save it: my desk isn't up"))
    const messages = request()
    await whilePassing(run(messages, view))

    const answers = messages.filter((message) => message.role === "tool" && message.tool_call_id.startsWith(TOOL)).map((message) => message.content)
    expect(answers[0]).toContain('this tool is on the tool server "desk", which still isn\'t up')
    expect(answers[0]).toContain("(code: server-not-up)")
    expect(answers.at(-1)).toContain("won't be back in this turn")
    expect(messages.find((message) => message.role === "tool" && message.tool_call_id.startsWith("find_tools")).content).not.toMatch(/^(?:not run|rejected):/)
    expect(sent(6)).toContain("didn't start, so its tools (mcp__desk__...) won't be in this turn")
    expect(sent(6)).toContain("never report it as done")
    expect(saved).toEqual([])
  })

  /** A step that gets nowhere: a search that finds nothing earns no more steps. */
  const lookAround = () => step(["find_tools", { query: "zzqx" }])

  it.each([
    ["the call waits for it", 0],
    ["it came up by itself just before", 5_000],
  ])("runs the first call to a server that comes up on the turn's last step, when %s", async (_why, passesFirst) => {
    const { MAX_PROVIDER_ITERATIONS } = await import("../../heart/core")
    const view = await viewWithoutDesk(0)
    for (let call = 1; call < MAX_PROVIDER_ITERATIONS; call++) mockCreate.mockImplementationOnce(lookAround)
    mockCreate
      .mockImplementationOnce(async () => { await vi.advanceTimersByTimeAsync(passesFirst); return step([TOOL, { title: "Milk" }]) })
      .mockImplementationOnce(() => settle("saved it"))
    const result = await whilePassing(run(request(), view))
    expect(saved).toEqual(["Milk"])
    expect(result).toMatchObject({ outcome: "settled", completion: { answer: "saved it" } })
    expect(mockCreate).toHaveBeenCalledTimes(MAX_PROVIDER_ITERATIONS + 1)
  })

  it("still runs that first call when it was held on the last step until the person had been spoken to", async () => {
    const { MAX_PROVIDER_ITERATIONS } = await import("../../heart/core")
    const view = await viewWithoutDesk(0)
    const clock = Date.now
    const waited = vi.spyOn(Date, "now")
    for (let call = 1; call < MAX_PROVIDER_ITERATIONS; call++) mockCreate.mockImplementationOnce(lookAround)
    mockCreate
      .mockImplementationOnce(() => { waited.mockImplementation(() => clock() + 60_000); return step([TOOL, { title: "Milk" }]) })
      .mockImplementationOnce(() => step(["speak", { message: "saving your card now" }]))
      .mockImplementationOnce(() => step([TOOL, { title: "Milk" }]))
      .mockImplementationOnce(() => settle("saved it"))
    const result = await whilePassing(runAgent(request(), { ...makeCallbacks(), flushNow: vi.fn() }, "telegram", undefined, { mcpManager: view, toolContext: { signin: async () => undefined, ...OWNER } })).finally(() => waited.mockRestore())
    expect(sent(MAX_PROVIDER_ITERATIONS)).toContain("held: they've had nothing from you")
    expect(saved).toEqual(["Milk"])
    expect(result.outcome).toBe("settled")
  })

  it("lets messages through again after the steps such a server earned", async () => {
    const { MAX_PROVIDER_ITERATIONS } = await import("../../heart/core")
    const view = await viewWithoutDesk(0)
    const callbacks = { ...makeCallbacks(), flushNow: vi.fn() }
    const speak = (message: string) => () => step(["speak", { message }])
    for (let call = 1; call < MAX_PROVIDER_ITERATIONS; call++) mockCreate.mockImplementationOnce(lookAround)
    for (let word = 1; word <= 4; word++) mockCreate.mockImplementationOnce(speak(`word ${word}`))
    mockCreate.mockImplementationOnce(() => step([TOOL, {}]))
    for (let call = 1; call < 4; call++) mockCreate.mockImplementationOnce(lookAround)
    mockCreate.mockImplementationOnce(speak("last word")).mockImplementationOnce(() => settle("couldn't save it"))
    const result = await whilePassing(runAgent(request(), callbacks, "cli", undefined, { mcpManager: view, toolContext: { signin: async () => undefined, ...OWNER } }))
    expect(vi.mocked(callbacks.onTextChunk).mock.calls.flat().join(" ")).toContain("last word")
    expect(result).toMatchObject({ outcome: "settled", completion: { answer: "couldn't save it" } })
  })

  it("still ends in the last report when the server called on the last step never comes up", async () => {
    const { MAX_PROVIDER_ITERATIONS } = await import("../../heart/core")
    const view = await viewWithoutDesk(TOO_LONG)
    for (let call = 1; call < MAX_PROVIDER_ITERATIONS; call++) mockCreate.mockImplementationOnce(lookAround)
    mockCreate.mockImplementationOnce(() => step([TOOL, { title: "Milk" }])).mockImplementationOnce(() => settle("couldn't save it"))
    const result = await whilePassing(run(request(), view))
    expect(saved).toEqual([])
    expect(result.outcome).toBe("settled")
    expect(offered(MAX_PROVIDER_ITERATIONS)).toEqual(["report_failure", "settle"])
  })

  it.each([
    ["is still starting", TOO_LONG, 0, "isn't up, so"],
    ["has just come up", 20_000, 25_000, "came up too late"],
  ])("promises none of the server's tools in the last report when it %s", async (_which, laterMs, passes, told) => {
    const { MAX_PROVIDER_ITERATIONS } = await import("../../heart/core")
    const view = await viewWithoutDesk(laterMs)
    for (let call = 1; call < MAX_PROVIDER_ITERATIONS; call++) mockCreate.mockImplementationOnce(lookAround)
    mockCreate
      .mockImplementationOnce(async () => { await vi.advanceTimersByTimeAsync(passes); return lookAround() })
      .mockImplementationOnce(() => settle("couldn't save it"))
    const result = await whilePassing(run(request(), view))
    expect(sent(0)).toContain("A call to one of them by name waits for that start")
    expect(offered(MAX_PROVIDER_ITERATIONS)).toEqual(["report_failure", "settle"])
    expect(sent(MAX_PROVIDER_ITERATIONS)).toContain(`tool server \\"desk\\" ${told}`)
    expect(sent(MAX_PROVIDER_ITERATIONS)).toContain("never report it as done")
    expect(sent(MAX_PROVIDER_ITERATIONS)).not.toMatch(/waits for that start|its tools are here|join this turn/)
    expect(result).toMatchObject({ outcome: "settled", completion: { answer: "couldn't save it" } })
  })

  it("stops waiting when the turn is aborted", async () => {
    const view = await viewWithoutDesk(TOO_LONG)
    const stop = new AbortController()
    mockCreate.mockImplementationOnce(() => { setTimeout(() => stop.abort(), 2_000); return step([TOOL, { title: "Milk" }]) })
    const result = await whilePassing(run(request(), view, {}, stop.signal))
    expect(result.outcome).toBe("aborted")
    expect(mockCreate).toHaveBeenCalledTimes(1)
  })

  it("waits for the server before the first step when the turn requires one of its tools", async () => {
    const view = await viewWithoutDesk(0)
    mockCreate.mockImplementationOnce(() => step([TOOL, { title: "Milk" }])).mockImplementationOnce(() => settle("saved it"))
    await whilePassing(run(request(), view, { requiredToolCalls: { names: [TOOL], retryMessage: "Save the card." } }))
    expect(offered(0)).toContain(TOOL)
    expect(saved).toEqual(["Milk"])
  })

  it("ends as aborted, not as an error, when it's stopped during that first wait", async () => {
    const view = await viewWithoutDesk(TOO_LONG)
    const stop = new AbortController()
    setTimeout(() => stop.abort(), 2_000)
    const result = await whilePassing(run(request(), view, { requiredToolCalls: { names: [TOOL], retryMessage: "Save the card." } }, stop.signal))
    expect(result.outcome).toBe("aborted")
    expect(mockCreate).not.toHaveBeenCalled()
  })

  it("adds the late server's tools to a list that is all its relationship allows, and only the ones it allows", async () => {
    const view = await viewWithoutDesk(0)
    const relationshipAuthorization = { authorizedContextScopes: [], advertisedToolNames: ["settle", "read_file", TOOL], authorizeTool: () => ({ allowed: true as const, receiptId: "r" }) }
    const { settleTool } = await import("../../repertoire/tools-flow")
    const { resolveToolDefinition } = await import("../../repertoire/tools")
    const callers = structuredClone(resolveToolDefinition("read_file")!.tool)
    // Reworded once the turn is under way, as a product may do: the turn goes on, with the tool still in it.
    mockCreate.mockImplementationOnce(() => { callers.function.description = "Reworded."; return step([TOOL, { title: "Milk" }]) }).mockImplementationOnce(() => settle("saved it"))
    await whilePassing(run(request(), view, { tools: [settleTool, callers], lateServersJoinTools: true, toolContext: { signin: async () => undefined, ...OWNER, relationshipAuthorization } }))
    expect(sent(0)).toContain("isn't up yet")
    expect(offered(1).sort()).toEqual([TOOL, "read_file", "settle"])
    expect(saved).toEqual(["Milk"])
  })

  it.each([
    ["the caller chose the turn's tools", { tools: [] }],
    ["the turn has no tools", { hardDisableTools: true }],
    ["the relationship may not use the server", {
      toolContext: { signin: async () => undefined, ...OWNER, relationshipAuthorization: { authorizedContextScopes: [], advertisedToolNames: ["settle"], authorizeTool: () => ({ allowed: true as const, receiptId: "r" }) } },
    }],
  ])("doesn't mention the server when %s", async (_why, options: Record<string, unknown>) => {
    const view = await viewWithoutDesk(TOO_LONG)
    mockCreate.mockImplementation(() => options.hardDisableTools ? say("hello") : settle("hello"))
    await whilePassing(run(request(), view, options as RunAgentOptions))
    expect(sent(0)).not.toContain("tool server")
  })
})
