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

    // The next message starts afresh, and nothing is kept for the steps before it.
    const next = [user, step("c1"), answer("c1"), user]
    create.mockResolvedValueOnce(chunks({ content: "Yes." })).mockResolvedValueOnce(chunks({ content: "Yes." }))
    await runtime.streamTurn({ messages: next, activeTools: [], callbacks: callbacks() })
    await runtime.streamTurn({ messages: next.slice(0, 3), activeTools: [], callbacks: callbacks() })
    expect(create.mock.calls[2]![0].messages).toEqual(next)
    expect(create.mock.calls[3]![0].messages).toEqual(next.slice(0, 3))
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
