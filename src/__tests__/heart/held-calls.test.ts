import { describe, expect, it } from "vitest"
import { heldCallsNotRun, heldCallsReminder, neverRan } from "../../heart/held-calls"

const HELD = neverRan("held: they've had nothing from you for 20s (code: speak-first)")
const isLookup = (name: string): boolean => name === "read_file"

/** One batch and its answers. Call ids repeat between batches, as some models send them. */
function batch(...calls: Array<[name: string, args: string, result: string]>): any[] {
  return [
    { role: "assistant", content: null, tool_calls: calls.map(([name, args], index) => ({ id: `call_${index}`, type: "function", function: { name, arguments: args } })) },
    ...calls.map(([, , result], index) => ({ role: "tool", tool_call_id: `call_${index}`, content: result })),
  ]
}
const names = (messages: any[]) => heldCallsNotRun(messages, isLookup).map((entry) => entry.shown)

describe("held calls that never ran", () => {
  it("counts a change made again only with the same arguments, whatever their order or version", () => {
    const held = batch(["set_priority", '{"tv":1,"news":2,"expectedVersion":"a"}', HELD])
    expect(names(held)).toEqual(['set_priority {"tv":1,"news":2,"expectedVersion":"a"}'])
    expect(names([...held, ...batch(["set_priority", '{"news":2,"tv":1,"expectedVersion":"b"}', "ok"])])).toEqual([])
    expect(names([...held, ...batch(["set_priority", '{"news":3,"tv":1}', "ok"])])).toHaveLength(1)
  })

  it("lets each reworded lookup account for one held lookup", () => {
    const held = batch(["read_file", '{"path":"a"}', HELD], ["read_file", '{"path":"b"}', HELD])
    expect(names([...held, ...batch(["read_file", '{"path":"c"}', "text"])])).toEqual(['read_file {"path":"b"}'])
    expect(names([...held, ...batch(["read_file", '{"path":"b"}', "text"])])).toEqual(['read_file {"path":"a"}'])
  })

  it("keeps a call that was tried again and turned away, and one held twice only once", () => {
    const held = batch(["set_priority", '{"tv":1}', HELD])
    expect(names([...held, ...batch(["set_priority", '{"tv":1}', neverRan("another call was refused")])])).toHaveLength(1)
    expect(names([...held, ...held])).toHaveLength(1)
  })

  it("ignores turn tools, answers without a call, other message shapes and arguments it can't read", () => {
    const odd: any[] = [
      ...batch(["speak", '{"message":"hi"}', HELD]),
      { role: "tool", tool_call_id: "gone", content: HELD },
      { role: "assistant", content: null, tool_calls: [{ id: "custom", type: "custom", custom: { name: "x", input: "" } }] },
      { role: "tool", tool_call_id: "custom", content: [{ type: "text", text: HELD }] },
      { role: "user", content: "hello" },
    ]
    expect(names(odd)).toEqual([])
    expect(names(batch(["set_priority", "not json", HELD], ["set_volume", "[1]", HELD]))).toEqual(["set_priority not json", "set_volume [1]"])
  })

  it("tells the agent once for each hold, shortens long arguments and shows what the same tool ran since", () => {
    const long = JSON.stringify({ text: "x".repeat(400) })
    const messages = [...batch(["send_message", long, HELD]), ...batch(["send_message", '{"text":"hi"}', "sent"])]
    const asked = new WeakSet<object>()
    const reminder = heldCallsReminder(heldCallsNotRun(messages, isLookup), asked)!
    expect(reminder).toContain("x…")
    expect(reminder).not.toContain(long)
    expect(reminder).toContain('since then you ran: send_message {"text":"hi"}')
    expect(heldCallsReminder(heldCallsNotRun(messages, isLookup), asked)).toBeNull()
    messages.push(...batch(["send_message", long, HELD]))
    expect(heldCallsReminder(heldCallsNotRun(messages, isLookup), asked)).not.toBeNull()
  })
})
