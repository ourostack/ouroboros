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
const DENIED_RESULT = "approval-denied:"

/** How the answer to a call held until the agent spoke starts, as `neverRan` marks FLOW_TOOL_REFUSALS.speakFirstAck and speakFirstUpdate. */
const HELD_UNTIL_SPOKEN = `${NEVER_RAN} held:`

/** How the answer to a call that a newer message came before starts, as in FLOW_TOOL_REFUSALS.newerMessageFirst. */
const NEWER_MESSAGE_FIRST = `${NEVER_RAN} they sent you a newer message`

/** Not work a hold keeps back, but each saves something: an agent that says it filed a report or queued a follow-up that a newer message stopped is wrong too. */
const SAVES_OUTSIDE_WORK = new Set(["report_failure", "ponder"])

/** Its risk profile says it changes nothing, so that it stays allowed during a correction hold, but with a reason it closes the report. */
const closesReport = (name: string, args: Record<string, string>): boolean => name === "failure_reports" && Boolean(args.close_reason)

/** How much of a call's arguments the agent is shown. The held batch above it in history has them in full, so this only has to say which call it is. */
const SHOWN_ARGUMENTS = 300

/** How many later calls to the same tool the agent is shown beside a held one: the latest are likeliest to have done its job, and history has the rest. */
const SHOWN_SINCE = 3

/** What a turn paused for an approval passes on to the turn that goes on after it, so neither forgets what was held. */
export interface PausedHeldCalls {
  /** How many of the messages saved with the approval belong to the paused turn. Earlier ones may hold an unfinished turn's calls. */
  readonly messages: number
  /** An answer was sent back over a held call, and the person hasn't had another. */
  readonly answerOwed: boolean
}

interface OwedCall {
  readonly name: string
  readonly key: string
  readonly shown: string
  /** The held answer itself, so each hold is asked about once however the provider reuses call ids. */
  readonly answer: object
  /** Calls to the same tool that ran after it. One may have done its job in other words. */
  readonly ranSince: string[]
  /** A newer message came before it, so the person may no longer want it. */
  readonly overtaken: boolean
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
 * Only the same call with the same arguments counts as making it again: reading a setting isn't putting it back, and reading one
 * file isn't reading another. A call made in other words may well have done the job, so the agent is shown it and decides.
 * A call that a newer message came before counts only when it `bringsChange`: dropping a lookup then is usually right.
 */
export function heldCallsNotRun(messages: readonly OpenAI.ChatCompletionMessageParam[], bringsChange: (name: string, args: Record<string, string>) => boolean): OwedCall[] {
  let owed: OwedCall[] = []
  let calls = new Map<string, { name: string; arguments: string }>()
  for (const message of messages) {
    if (message.role === "assistant" && message.tool_calls) {
      calls = new Map(message.tool_calls.flatMap((call) => call.type === "function" ? [[call.id, call.function] as const] : []))
      continue
    }
    if (message.role !== "tool" || typeof message.content !== "string") continue
    const call = calls.get(message.tool_call_id)
    if (!call) continue
    const outsideWork = SAVES_OUTSIDE_WORK.has(call.name)
    if (!isHeldWork(call.name) && !outsideWork) continue
    const args = parsedArguments(call.arguments)
    const { expectedVersion: _version, ...compared } = args
    const key = digestJson({ name: call.name, args: compared })
    const shown = `${call.name} ${call.arguments.length > SHOWN_ARGUMENTS ? `${call.arguments.slice(0, SHOWN_ARGUMENTS)}…` : call.arguments}`
    const overtaken = message.content.startsWith(NEWER_MESSAGE_FIRST) && (outsideWork || closesReport(call.name, args) || bringsChange(call.name, args))
    if (overtaken || (!outsideWork && message.content.startsWith(HELD_UNTIL_SPOKEN))) {
      owed = [...owed.filter((entry) => entry.key !== key), { name: call.name, key, shown, answer: message, ranSince: [], overtaken }]
      continue
    }
    if (NEVER_RAN_RESULT.test(message.content)) continue
    owed = owed.filter((entry) => entry.key !== key)
    // The person said no to this one. The agent has read that, so it owes nothing more, but it isn't something that ran.
    if (message.content.startsWith(DENIED_RESULT)) continue
    for (const entry of owed) if (entry.name === call.name) entry.ranSince.push(shown)
  }
  return owed
}

/** The held calls as the agent is shown them, each with what the same tool ran since. */
export function listHeldCalls(owed: readonly OwedCall[]): string {
  return owed
    .map((entry) => `- ${entry.shown}${entry.ranSince.length > 0 ? `\n  since then you ran: ${entry.ranSince.slice(-SHOWN_SINCE).join("; ")}` : ""}`)
    .join("\n")
}

/**
 * What the agent is told when its turn is about to end while calls held in it never ran, or null. An agent told "make these calls
 * again" can take the held call for one that ran, and answer "Reverted" with nothing changed (#5267, 2 of 33 tries with a small
 * model), and one whose call a newer message came before can say it's done too (#5387). It hears this once for each hold; after that it has decided. `asked` remembers which holds it has heard about, and starts
 * empty when a turn goes on after an approval, so it can hear about one again then.
 */
export function heldCallsReminder(owed: readonly OwedCall[], asked: WeakSet<object>): { calls: string; overtaken: boolean } | null {
  const unasked = owed.filter((entry) => !asked.has(entry.answer))
  if (unasked.length === 0) return null
  for (const entry of unasked) asked.add(entry.answer)
  emitNervesEvent({ level: "warn", component: "engine", event: "engine.turn_end_skips_held_calls", message: "turn about to end with held calls that never ran; telling the agent once", meta: { held: unasked.length, tools: unasked.map((entry) => entry.name) } })
  return { calls: listHeldCalls(unasked), overtaken: unasked.some((entry) => entry.overtaken) }
}
