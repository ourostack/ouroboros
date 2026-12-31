import { describe, expect, it } from "vitest"
import { APPROVAL_TERMINAL_TEXT } from "../../heart/session-events"
import { heldCallsNotRun as heldCallsNotRunIn, heldCallsReminder, neverRan } from "../../heart/held-calls"
import { FLOW_TOOL_REFUSALS } from "../../repertoire/tools-flow"

const HELD = neverRan("held: they've had nothing from you for 20s (code: speak-first)")

/** One batch and its answers. Call ids repeat between batches, as some models send them. */
function batch(...calls: Array<[name: string, args: string, result: string]>): any[] {
  return [
    { role: "assistant", content: null, tool_calls: calls.map(([name, args], index) => ({ id: `call_${index}`, type: "function", function: { name, arguments: args } })) },
    ...calls.map(([, , result], index) => ({ role: "tool", tool_call_id: `call_${index}`, content: result })),
  ]
}
const heldCallsNotRun = (messages: any[]) => heldCallsNotRunIn(messages, (name) => name !== "read_file" && name !== "failure_reports")
const names = (messages: any[]) => heldCallsNotRun(messages).map((entry) => entry.shown)

describe("held calls that never ran", () => {
  it("counts a change made again only with the same arguments, whatever their order or version", () => {
    const held = batch(["set_priority", '{"tv":1,"news":2,"expectedVersion":"a"}', HELD])
    expect(names(held)).toEqual(['set_priority {"tv":1,"news":2,"expectedVersion":"a"}'])
    expect(names([...held, ...batch(["set_priority", '{"news":2,"tv":1,"expectedVersion":"b"}', "ok"])])).toEqual([])
    expect(names([...held, ...batch(["set_priority", '{"news":3,"tv":1}', "ok"])])).toHaveLength(1)
  })

  it("keeps each held call on its own: making one again, or another like it, leaves the rest", () => {
    const held = batch(["read_file", '{"path":"a"}', HELD], ["read_file", '{"path":"b"}', HELD])
    expect(names([...held, ...batch(["read_file", '{"path":"c"}', "text"])])).toHaveLength(2)
    expect(names([...held, ...batch(["read_file", '{"path":"b"}', "text"])])).toEqual(['read_file {"path":"a"}'])
  })

  it("keeps a call that was tried again and turned away, and one held twice only once", () => {
    const held = batch(["set_priority", '{"tv":1}', HELD])
    expect(names([...held, ...batch(["set_priority", '{"tv":1}', neverRan("another call was refused")])])).toHaveLength(1)
    expect(names([...held, ...held])).toHaveLength(1)
  })

  it("counts a change a newer message came before, until it's made again, and leaves a lookup alone", () => {
    const stopped = batch(["set_priority", '{"tv":1}', FLOW_TOOL_REFUSALS.newerMessageFirst], ["read_file", '{"path":"a"}', FLOW_TOOL_REFUSALS.newerMessageFirst])
    expect(heldCallsNotRun(stopped).map(({ shown, overtaken }) => [shown, overtaken])).toEqual([['set_priority {"tv":1}', true]])
    expect(names([...stopped, ...batch(["set_priority", '{"tv":1}', "ok"])])).toEqual([])
  })

  it("keeps a lookup held until the agent spoke when a newer message then came before it", () => {
    const held = batch(["read_file", '{"path":"a"}', HELD])
    expect(heldCallsNotRun([...held, ...batch(["read_file", '{"path":"a"}', FLOW_TOOL_REFUSALS.newerMessageFirst])]).map(({ overtaken }) => overtaken)).toEqual([false])
  })

  it.each([["report_failure", '{"error":"x"}'], ["ponder", '{"action":"create","objective":"x"}']])("counts a %s a newer message came before, but not one held until the agent spoke", (name, args) => {
    const made = (result: string) => batch([name, args, result])
    expect(names(made(FLOW_TOOL_REFUSALS.newerMessageFirst))).toEqual([`${name} ${args}`])
    expect(names([...made(FLOW_TOOL_REFUSALS.newerMessageFirst), ...made("saved")])).toEqual([])
    expect(names(made(HELD))).toEqual([])
  })

  it("counts closing a failure report a newer message came before, but not reading one", () => {
    const close = '{"id":"F1","close_reason":"fixed it"}'
    expect(names(batch(["failure_reports", close, FLOW_TOOL_REFUSALS.newerMessageFirst], ["failure_reports", '{"id":"F1"}', FLOW_TOOL_REFUSALS.newerMessageFirst]))).toEqual([`failure_reports ${close}`])
  })

  it("words each reminder for the calls it lists, not for one already asked about", () => {
    const asked = new WeakSet<object>()
    const messages = batch(["set_priority", '{"tv":1}', FLOW_TOOL_REFUSALS.newerMessageFirst])
    expect(heldCallsReminder(heldCallsNotRun(messages), asked)!.overtaken).toBe(true)
    messages.push(...batch(["set_volume", '{"to":2}', HELD]))
    expect(heldCallsReminder(heldCallsNotRun(messages), asked)).toEqual({ calls: '- set_volume {"to":2}', overtaken: false })
  })

  it("drops a call the person said no to, and never shows it as something that ran", () => {
    const held = batch(["restart", '{"name":"a"}', HELD], ["restart", '{"name":"b"}', HELD])
    const owed = heldCallsNotRun([...held, ...batch(["restart", '{"name":"a"}', APPROVAL_TERMINAL_TEXT.denied!])])
    expect(owed.map(({ shown, ranSince }) => [shown, ranSince])).toEqual([['restart {"name":"b"}', []]])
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
    const reminder = heldCallsReminder(heldCallsNotRun(messages), asked)!.calls
    expect(reminder).toContain("x…")
    expect(reminder).not.toContain(long)
    expect(reminder).toContain('since then you ran: send_message {"text":"hi"}')
    expect(heldCallsReminder(heldCallsNotRun(messages), asked)).toBeNull()
    messages.push(...batch(["send_message", long, HELD]))
    expect(heldCallsReminder(heldCallsNotRun(messages), asked)).not.toBeNull()
  })
})
