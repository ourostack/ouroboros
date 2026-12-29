import { emitNervesEvent } from "../nerves/runtime"

/**
 * MiniMax sometimes writes a tool call as text instead of making it. Its reply then holds its own call markup, which nobody
 * should ever read (ourostack/ouroboros#3770: `]<]minimax[>[<invoke name="media_queue]<]minimax[>[</invoke>` went out as an answer).
 */
export const MINIMAX_CALL_MARKS = ["]<]minimax[>[", "<minimax:tool_call>"] as const

/** The calls whose words reach a person. Text about the markup may well pass through any other tool. */
const SPOKEN_TOOLS = new Set(["settle", "speak", "surface", "send_message"])

/**
 * The same call without MiniMax's mark. At the start of a line the tag alone counts. After words it counts once a parameter or
 * the closing tag follows, because an answer may talk about the tag. In a code block or inline code it never counts.
 */
const BARE_CALL = "<invoke name="
const BARE_CALLS = /(?<=(?:^|\n)[ \t]*)<invoke name=|<invoke name=[^>\n]*>\s*(?:<parameter|<\/invoke>)/g
/** A tag after words whose next characters haven't arrived yet. */
const UNDECIDED_CALL = /<invoke name=(?:[^>\n]*|[^>\n]*>\s*(?<next><[a-z/]*)?)$/

const lastLineStart = (text: string): number => text.lastIndexOf("\n") + 1

/** Whether what follows this text is inside a Markdown code block or inline code. */
function endsInCode(text: string): boolean {
  const lines = text.split("\n")
  const current = lines.pop() as string
  let fence = ""
  for (const line of lines) {
    const [, run = "", rest = ""] = /^\s*(`{3,}|~{3,})(.*)/.exec(line) ?? []
    if (!run) continue
    if (!fence) fence = run[0] === "`" && rest.includes("`") ? "" : run
    else if (run.startsWith(fence) && !rest.trim()) fence = ""
  }
  let inline = 0
  for (const { length } of current.match(/`+/g) ?? []) inline = inline === 0 ? length : inline === length ? 0 : inline
  return fence !== "" || inline > 0
}

function bareCallAt(text: string, before: string): number {
  const from = lastLineStart(before)
  for (const match of (before.slice(from) + text).matchAll(BARE_CALLS)) {
    const at = from + match.index
    if (!endsInCode((before + text).slice(0, at))) return Math.max(0, at - before.length)
  }
  return -1
}

/** Where the first printed call starts in the text, or -1. `before` is what the person already has of the same message. Without marks nothing is looked for. */
export function printedCallAt(text: string, marks: readonly string[], before = ""): number {
  if (marks.length === 0) return -1
  const found = [...marks.map((mark) => text.indexOf(mark)), bareCallAt(text, before)].filter((at) => at !== -1)
  return found.length > 0 ? Math.min(...found) : -1
}

/** How many characters at the end of the text could be the start of a tag or a printed call, so a stream holds them back until it knows. */
export function heldBackForMark(text: string, marks: readonly string[], tags: readonly string[] = []): number {
  let held = 0
  for (const mark of [...tags, ...marks, ...(marks.length > 0 ? [BARE_CALL] : [])]) {
    for (let length = Math.min(mark.length - 1, text.length); length > held; length -= 1) {
      if (text.endsWith(mark.slice(0, length))) held = length
    }
  }
  if (marks.length === 0) return held
  const undecided = UNDECIDED_CALL.exec(text)
  const next = undecided?.groups?.next ?? ""
  return undecided && ["<parameter", "</invoke>"].some((tag) => tag.startsWith(next)) ? Math.max(held, text.length - undecided.index) : held
}

/** The strings a call carries, decoded, so an escaped line break or quote doesn't hide a printed call. */
function wordsOf(callArguments: string): string[] {
  try {
    return Object.values(JSON.parse(callArguments) as Record<string, unknown>).filter((value) => typeof value === "string")
  } catch {
    return [callArguments]
  }
}

/** What the model is told when it wrote a call instead of making one, or null when the step is clean. */
export function printedCallCorrection(
  step: { printedToolCall?: boolean; toolCalls: ReadonlyArray<{ name: string; arguments: string }> },
  provider: string,
  toolsOffered: boolean,
): string | null {
  const spoken = provider === "minimax" && step.toolCalls.some((call) => SPOKEN_TOOLS.has(call.name)
    && wordsOf(call.arguments).some((words) => printedCallAt(words, MINIMAX_CALL_MARKS) !== -1))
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
