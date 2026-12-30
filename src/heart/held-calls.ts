import type OpenAI from "openai"
import { emitNervesEvent } from "../nerves/runtime"
import { digestJson } from "../repertoire/tool-arguments"
import { isHeldWork } from "./keep-in-touch"

const NEVER_RAN = "not run:"

/** A held call's answer in history. Nothing was tried, so it neither settles an earlier failed change nor leaves a new one owed. */
export function neverRan(text: string): string {
  return `${NEVER_RAN} ${text.replace(/^rejected: /, "")}`
}

/** Results the runtime writes when it stops a call before the tool runs. Saved history holds the unmarked forms too. */
export const NEVER_RAN_RESULT = /^(?:not run:|invalid tool arguments:|rejected: this tool was not advertised for this channel;|blocked: [\s\S]*\. No tool side effects from this assistant message were executed\.)/

/** How the answer to a call held until the agent spoke starts, as `neverRan` marks FLOW_TOOL_REFUSALS.speakFirstAck and speakFirstUpdate. */
const HELD_UNTIL_SPOKEN = `${NEVER_RAN} held:`

/** How much of a call's arguments the agent is shown. The held batch above it in history has them in full, so this only has to say which call it is. */
const SHOWN_ARGUMENTS = 300

interface OwedCall {
  readonly name: string
  readonly key: string
  readonly lookup: boolean
  readonly shown: string
  /** The held answer itself, so each hold is asked about once however the provider reuses call ids. */
  readonly answer: object
  /** Calls to the same tool that ran after it. One may have done its job in other words. */
  readonly ranSince: string[]
}

function parsedArguments(raw: string): Record<string, string> {
  try {
    const parsed: unknown = JSON.parse(raw)
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? { ...parsed as Record<string, string> } : {}
  } catch {
    return {}
  }
}

/**
 * The calls held in this turn that still haven't run, read from the history, so an approval that pauses the turn loses none.
 * A change is made again only with the same arguments: reading a setting isn't putting it back. A lookup may be reworded, and
 * each one made again accounts for one that was held.
 */
export function heldCallsNotRun(messages: readonly OpenAI.ChatCompletionMessageParam[], isLookup: (name: string, args: Record<string, string>) => boolean): OwedCall[] {
  let owed: OwedCall[] = []
  let calls = new Map<string, { name: string; arguments: string }>()
  for (const message of messages) {
    if (message.role === "assistant" && message.tool_calls) {
      calls = new Map(message.tool_calls.flatMap((call) => call.type === "function" ? [[call.id, call.function] as const] : []))
      continue
    }
    if (message.role !== "tool" || typeof message.content !== "string") continue
    const call = calls.get(message.tool_call_id)
    if (!call || !isHeldWork(call.name)) continue
    const args = parsedArguments(call.arguments)
    const lookup = isLookup(call.name, args)
    const { expectedVersion: _version, ...compared } = args
    const key = digestJson({ name: call.name, args: compared })
    const shown = `${call.name} ${call.arguments.length > SHOWN_ARGUMENTS ? `${call.arguments.slice(0, SHOWN_ARGUMENTS)}…` : call.arguments}`
    if (message.content.startsWith(HELD_UNTIL_SPOKEN)) {
      owed = [...owed.filter((entry) => entry.key !== key), { name: call.name, key, lookup, shown, answer: message, ranSince: [] }]
      continue
    }
    if (NEVER_RAN_RESULT.test(message.content)) continue
    const madeAgain = owed.find((entry) => entry.key === key) ?? (lookup ? owed.find((entry) => entry.lookup && entry.name === call.name) : undefined)
    if (madeAgain) owed = owed.filter((entry) => entry !== madeAgain)
    for (const entry of owed) if (entry.name === call.name) entry.ranSince.push(shown)
  }
  return owed
}

/**
 * What the agent is told when its turn is about to end while calls held in it never ran, or null. An agent told "make these calls
 * again" can take the held call for one that ran, and answer "Reverted" with nothing changed (#5267, 2 of 33 tries with a small
 * model). It hears this once for each hold; after that it has decided. `asked` remembers which holds it has heard about.
 */
export function heldCallsReminder(owed: readonly OwedCall[], asked: WeakSet<object>): string | null {
  const unasked = owed.filter((entry) => !asked.has(entry.answer))
  if (unasked.length === 0) return null
  for (const entry of unasked) asked.add(entry.answer)
  emitNervesEvent({ level: "warn", component: "engine", event: "engine.turn_end_skips_held_calls", message: "turn about to end with held calls that never ran; telling the agent once", meta: { held: unasked.length, tools: unasked.map((entry) => entry.name) } })
  return unasked
    .map((entry) => `- ${entry.shown}${entry.ranSince.length > 0 ? `\n  since then you ran: ${entry.ranSince.join("; ")}` : ""}`)
    .join("\n")
}
