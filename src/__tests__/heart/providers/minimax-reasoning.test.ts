import { beforeEach, describe, expect, it, vi } from "vitest"

const create = vi.hoisted(() => vi.fn())
vi.mock("openai", () => ({ default: class { chat = { completions: { create } } } }))

import { createMinimaxProviderRuntime } from "../../../heart/providers/minimax"

const chunks = (...deltas: Record<string, unknown>[]) => (async function* () { for (const delta of deltas) yield { choices: [{ delta }] } })()
const call = (id: string) => ({ tool_calls: [{ index: 0, id, function: { name: "lookup", arguments: "{}" } }] })
const callbacks = () => ({ onModelStart: vi.fn(), onModelStreamStart: vi.fn(), onTextChunk: vi.fn(), onReasoningChunk: vi.fn(), onToolStart: vi.fn(), onToolEnd: vi.fn(), onError: vi.fn() })
const user = { role: "user" as const, content: "which season of Harbour Lights is missing?" }
const step = (id: string) => ({ role: "assistant" as const, content: null, tool_calls: [{ id, type: "function" as const, function: { name: "lookup", arguments: "{}" } }] })
const answer = (id: string) => ({ role: "tool" as const, tool_call_id: id, content: "season 2" })

describe("MiniMax gets its own thinking back between tool calls", () => {
  beforeEach(() => { create.mockReset() })

  it("sends each step's thinking with that step's message, and shows it as it streams", async () => {
    const runtime = createMinimaxProviderRuntime("MiniMax-M3", { apiKey: "made-up" })
    create.mockResolvedValueOnce(chunks({ reasoning_content: "try the British " }, { reasoning_content: "spelling" }, call("c1")))
    const shown = callbacks()
    await runtime.streamTurn({ messages: [user], activeTools: [], callbacks: shown })
    expect(create.mock.calls[0]![0]).toMatchObject({ reasoning_split: true, messages: [user] })
    expect(shown.onReasoningChunk.mock.calls.flat()).toEqual(["try the British ", "spelling"])

    create.mockResolvedValueOnce(chunks({ content: "Season 2." }))
    await runtime.streamTurn({ messages: [user, step("c0"), answer("c0"), step("c1"), answer("c1")], activeTools: [], callbacks: callbacks() })
    const sent = create.mock.calls[1]![0].messages
    expect(sent[3]).toEqual({ ...step("c1"), reasoning_content: "try the British spelling" })
    // A step from an earlier turn has none, and is sent as it was.
    expect(sent[1]).toEqual(step("c0"))
  })

  const think = async (messages: unknown[], ...deltas: Record<string, unknown>[]) => {
    // A new runtime each time, as after a retry in the middle of a turn.
    create.mockResolvedValueOnce(chunks(...deltas))
    const result = await createMinimaxProviderRuntime("MiniMax-M3", { apiKey: "made-up" }).streamTurn({ messages: messages as never, activeTools: [], callbacks: callbacks() })
    return { result, sent: create.mock.calls.at(-1)![0].messages }
  }

  it("keeps it through a retry's new runtime and a note added mid-turn, and drops it once the turn ends", async () => {
    await think([user], { reasoning_content: "plan" }, call("d1"))
    const mid = [user, step("d1"), answer("d1"), user]
    expect((await think(mid, call("d2"))).sent[1].reasoning_content).toBe("plan")
    expect((await think(mid, { content: "Season 2." })).sent[1].reasoning_content).toBe("plan")
    expect((await think(mid, call("d3"))).sent).toEqual(mid)
    await think([user], { reasoning_content: "plan" }, call("d4"))
    const settled = [user, step("d4"), answer("d4")]
    await think(settled, { tool_calls: [{ index: 0, id: "s1", function: { name: "settle", arguments: '{"answer":"Season 2."}' } }] })
    expect((await think(settled, call("d5"))).sent).toEqual(settled)
  })

  it("leaves it out of the retry when MiniMax refuses the request, and keeps it through any other error", async () => {
    await think([user], { reasoning_content: "plan" }, call("e1"))
    const mid = [user, step("e1"), answer("e1")]
    create.mockRejectedValueOnce(Object.assign(new Error("overloaded"), { status: 529 }))
    const runtime = createMinimaxProviderRuntime("MiniMax-M3", { apiKey: "made-up" })
    await expect(runtime.streamTurn({ messages: mid, activeTools: [], callbacks: callbacks() })).rejects.toThrow("overloaded")
    create.mockRejectedValueOnce(Object.assign(new Error("context window exceeds limit"), { status: 400 }))
    await expect(runtime.streamTurn({ messages: mid, activeTools: [], callbacks: callbacks() })).rejects.toThrow("context window")
    expect(create.mock.calls.at(-1)![0].messages[1].reasoning_content).toBe("plan")
    expect((await think(mid, call("e2"))).sent).toEqual(mid)
  })

  it("hands on a reply that is only thinking as <think> text, which the loop knows to ask again about", async () => {
    expect((await think([user], { reasoning_content: "let me check" })).result.content).toBe("<think>let me check</think>")
  })

  it("adds nothing for a step the model took without thinking", async () => {
    const runtime = createMinimaxProviderRuntime("MiniMax-M3", { apiKey: "made-up" })
    create.mockResolvedValueOnce(chunks(call("c1")))
    await runtime.streamTurn({ messages: [user], activeTools: [], callbacks: callbacks() })
    create.mockResolvedValueOnce(chunks({ reasoning_content: "done" }, { content: "Season 2." }))
    await runtime.streamTurn({ messages: [user, { role: "assistant", content: "hm" }, step("c1"), answer("c1")], activeTools: [], callbacks: callbacks() })
    expect(create.mock.calls[1]![0].messages).toEqual([user, { role: "assistant", content: "hm" }, step("c1"), answer("c1")])
  })
})
