import { emitNervesEvent } from "../nerves/runtime"

/**
 * MiniMax sometimes writes a tool call as text instead of making it. Its reply then holds its own call markup, which nobody
 * should ever read (ourostack/ouroboros#3770: `]<]minimax[>[<invoke name="media_queue]<]minimax[>[</invoke>` went out as an answer).
 */
export const MINIMAX_CALL_MARKS = ["]<]minimax[>[", "<minimax:tool_call>"] as const

/** The calls whose words reach a person. Text about the markup may well pass through any other tool. */
const SPOKEN_TOOLS = new Set(["settle", "speak", "surface", "send_message"])

/** Where the first mark starts in the text, or -1. */
export function printedCallAt(text: string, marks: readonly string[]): number {
  const found = marks.map((mark) => text.indexOf(mark)).filter((at) => at !== -1)
  return found.length > 0 ? Math.min(...found) : -1
}

/** How many characters at the end of the text could be the start of a mark, so a stream holds them back until it knows. */
export function heldBackForMark(text: string, marks: readonly string[]): number {
  let held = 0
  for (const mark of marks) {
    for (let length = Math.min(mark.length - 1, text.length); length > held; length -= 1) {
      if (text.endsWith(mark.slice(0, length))) held = length
    }
  }
  return held
}

/** What the model is told when it wrote a call instead of making one, or null when the step is clean. */
export function printedCallCorrection(
  step: { printedToolCall?: boolean; toolCalls: ReadonlyArray<{ name: string; arguments: string }> },
  provider: string,
  toolsOffered: boolean,
): string | null {
  const spoken = provider === "minimax" && step.toolCalls.some((call) => SPOKEN_TOOLS.has(call.name) && printedCallAt(call.arguments, MINIMAX_CALL_MARKS) !== -1)
  // Beside a real call the text was only cut off: the call still counts.
  if (!spoken && !(step.printedToolCall && step.toolCalls.length === 0)) return null
  emitNervesEvent({
    level: "warn",
    component: "engine",
    event: "engine.printed_tool_call",
    message: "the model wrote a tool call as text; it was kept from the person and the model is asked again",
    meta: { provider, spoken, toolsOffered },
  })
  return toolsOffered
    ? "Your last message held a tool call written out as text, so it did nothing and nobody saw it. Make the call itself. To answer, put only your words in the answer."
    : "Your last message held a tool call written out as text, so it did nothing and nobody saw it. No tools are available now. Answer in plain words."
}
