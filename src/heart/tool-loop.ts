import * as crypto from "crypto"

import type { A2AMessage, A2ATask } from "../a2a/types"
import { emitNervesEvent } from "../nerves/runtime"
import { shellSubstitutions, shellWithoutComments } from "../repertoire/guardrails"

export type ToolLoopDetectorKind =
  | "generic_repeat"
  | "known_poll_no_progress"
  | "ping_pong"

export type ToolLoopDetection =
  | { stuck: false }
  | {
      stuck: true
      detector: ToolLoopDetectorKind
      count: number
      message: string
      pairedToolName?: string
    }

interface ToolLoopRecord {
  toolName: string
  callHash: string
  outcomeHash: string
  isKnownPoll: boolean
}

export interface ToolLoopState {
  history: ToolLoopRecord[]
  /** Every call that worked this turn, so one that repeats a call from long ago is still known as a repeat. A message counts by who gets it. */
  askedHashes: Set<string>
  /** What each tool's answers said this turn. */
  outcomeHashes: Set<string>
  /** New lookups in a row that gave an answer their tool had already given this turn. */
  nothingNew: number
}

export const TOOL_LOOP_HISTORY_LIMIT = 30
export const POLL_NO_PROGRESS_LIMIT = 3
export const GENERIC_REPEAT_LIMIT = 4
export const PING_PONG_WINDOW = 6
/** 50: lane butler-sanctuary 2026-12-27, the Rust engine's own number for calls in a row that bring nothing new; guess, not measured. */
export const NOTHING_NEW_LIMIT = 50

function stableStringify(value: unknown): string {
  if (value === null || typeof value !== "object") {
    return JSON.stringify(value)
  }
  /* v8 ignore next -- stableStringify currently receives only objects/strings from normalized loop inputs @preserve */
  if (Array.isArray(value)) {
    return `[${value.map((entry) => stableStringify(entry)).join(",")}]`
  }

  const record = value as Record<string, unknown>
  return `{${Object.keys(record).sort().map((key) => `${JSON.stringify(key)}:${stableStringify(record[key])}`).join(",")}}`
}

function digest(value: unknown): string {
  return crypto.createHash("sha256").update(stableStringify(value)).digest("hex")
}

function normalizeArgs(toolName: string, args: Record<string, string>): Record<string, unknown> {
  if (toolName === "query_active_work") {
    return { toolName }
  }

  if (toolName === "coding_status" || toolName === "coding_tail") {
    return {
      toolName,
      sessionId: args.sessionId ?? "",
    }
  }

  if (toolName === "query_session") {
    return {
      toolName,
      mode: args.mode ?? "",
      friendId: args.friendId ?? "",
      channel: args.channel ?? "",
      key: args.key ?? "",
      query: args.query ?? "",
    }
  }

  return {
    toolName,
    args,
  }
}

function normalizeOutcome(result: string, success: boolean): Record<string, unknown> {
  return {
    success,
    // mail_index_refresh stamps each answer with the time; that alone is no news.
    result: result.replace(/^indexed at: .*$/m, "").replace(/\s+/g, " ").trim(),
  }
}

/** The list, without its gaps. Other agents' answers leave fields out, or send null or something else in them. */
function listed<T>(value: T[] | null | undefined): T[] {
  return Array.isArray(value) ? value.filter(Boolean) : []
}

/** What another agent said in its answer. The rest (ids, times, our own words handed back) is new each time and says nothing, and a history that grows by the same words says nothing new. */
function agentSaid(answer: string): unknown {
  type Reply = Partial<A2ATask & A2AMessage>
  let reply: (Reply & { task?: Reply; message?: Reply }) | null
  try {
    reply = JSON.parse(answer) as typeof reply
  } catch {
    // A sealed message's receipt, or a refusal, is plain text.
    return answer
  }
  // An answer comes in the shape it was sent: a task or a message, bare or wrapped, with or without a history.
  const { status, history, artifacts, parts } = reply?.task ?? reply?.message ?? reply ?? {}
  if (!status?.state && !Array.isArray(parts)) return answer
  const said = [...listed(history), ...listed([status?.message])].flatMap((message) => /user$/i.test(message!.role) ? [] : listed(message!.parts))
  return { state: status?.state, said: [...new Set([...said, ...listed(parts)].map(stableStringify))], made: listed(artifacts).map((artifact) => artifact.parts) }
}

/** A command that prints the time it is now, with its format. `date -r` and `date -d` print another time, which can be news. */
const TIME_PRINTED = /(?:^|[;&|(`\n]|\b(?:do|then)\s)\s*(?:\w+=\S*\s+)*date(?:\s+-(?:u|R|I\w*|-utc))*(?:\s+["']?\+["']?([^"'`;&|)\n]+)["']?)?\s*(?=$|[;&|)`\n])/g
/** What each field of a time looks like. Every pattern is short, so a long answer is still read at once. */
const TIME_FIELDS: Record<string, string> = {
  Y: "\\d{4}", s: "\\d{10}", N: "\\d{1,9}", T: "\\d\\d:\\d\\d:\\d\\d", R: "\\d\\d:\\d\\d", F: "\\d{4}-\\d\\d-\\d\\d", D: "\\d\\d/\\d\\d/\\d\\d", j: "\\d{1,3}",
  ...Object.fromEntries([..."mdHIMSyekl"].map((field) => [field, " ?\\d{1,2}"])),
  ...Object.fromEntries([..."abh"].map((field) => [field, "[A-Za-z]{3}"])),
  A: "[A-Z][a-z]{5,8}", B: "[A-Z][a-z]{2,8}", p: "[AP]M", Z: "[A-Z]{3,5}", z: "[+-]\\d{4}",
}

/** What a time printed in this format looks like, if it is one that is new at each look. A day isn't, and a field not known here is left alone. */
function timePrinted(format: string | undefined): RegExp | null {
  if (!format) return /(?<![\d:])\d{1,2}:\d{2}:\d{2}(?!\d)/
  const fields = [...format.matchAll(/%[-_0^#]?\d*(.)/g)].map(([, field]) => field!)
  if (!fields.some((field) => "sNTRMS".includes(field)) || !fields.every((field) => Object.hasOwn(TIME_FIELDS, field))) return null
  const shape = format.trim().replace(/%[-_0^#]?\d*(.)|[^\w\s]/g, (char, field: string | undefined) => field ? TIME_FIELDS[field]! : `\\${char}`)
  return new RegExp(`(?<!\\d)${shape}(?!\\d)`)
}

/** What a command prints itself: the text after each `echo` or `printf`, with the variables it set filled in. */
function shellHeadings(command: string): string[] {
  let outer = shellSubstitutions(command).outer
  for (const [, name, value] of outer.matchAll(/(?:^|[;&\n])\s*(\w+)=("[^"]*"|'[^']*'|[^\s;&|]*)(?=\s*(?:$|[;&\n]))/g)) {
    outer = outer.replace(new RegExp(`\\$(?:${name}\\b|\\{${name}\\})`, "g"), () => value!.replace(/["']/g, ""))
  }
  return [...outer.matchAll(/\b(?:echo|printf)\s+((?:"[^"]*"|'[^']*'|[^\s;&|"']+|[ \t]+)*)/g)]
    .flatMap(([, printed]) => printed!.replace(/^(?:-\w+\s+)+/, "").split(/["']|\\n|%\w|\$\{?\w+\}?/))
    .map((text) => text.trim()).filter(Boolean)
}

/** A shell answer without what is new in it each time: the headings its own command prints, the time when it asks for one, and ages ("5 minutes ago"), which only say that time passed. */
function shellSaid(command: string, answer: string): string {
  // A heading's place in the command stands in for its words: a new one says nothing, but `echo done` where `echo waiting` was does.
  let said = shellHeadings(command).reduce((left, heading, place) => left.replace(heading, () => String.fromCharCode(0xe000 + place)), answer)
  said = said.replace(/\b(?:an?|\d+) (?:second|minute|hour|day)s? ago\b/g, "")
  // One time for each `date`: another that looks like it is part of the answer.
  for (const [, format] of command.matchAll(TIME_PRINTED)) {
    const time = timePrinted(format)
    if (time) said = said.replace(time, "")
  }
  return said
}

/** The arguments that hold the words a search looks for. */
const SEARCHED_FOR = ["query", "q", "search", "term", "terms", "text", "pattern", "keyword", "keywords"]

const NOTHING_FOUND = /\b(?:no|0|zero) (?:[\w-]+ ){0,3}(?:found|match(?:es|ed|ing)?|results?|hits|named|called|for|with)\b|\b(?:not|nothing|none) (?:found|match(?:es|ed))\b|\b(?:could|can|did|was|were) ?(?:not|n['’]t) (?:able to )?(?:find|locate|match)\b|"(?:total|count)":\s*0\b/i

/** Whether an answer says it found nothing: in words, or with an empty list of what the tool looks for (`guests` from `guest_lookup`). */
function foundNothing(toolName: string, answer: string): boolean {
  const name = toolName.toLowerCase()
  return NOTHING_FOUND.test(answer) || [...answer.matchAll(/"(\w+)":\s*\[\s*\]/g)].some(([, list]) => /^(?:results|items|matches|hits|data)$/.test(list!) || name.includes(list!.toLowerCase().replace(/s$/, "")))
}

/**
 * A search's answer without the words it searched for, which an empty answer often repeats (`no guests found for "sam"`).
 * When it found nothing, any of its arguments may be those words. Otherwise an argument such as an id can be part of what was found.
 */
function searchSaid(toolName: string, args: Record<string, unknown>, answer: string): string {
  const names = foundNothing(toolName, answer) ? Object.keys(args) : SEARCHED_FOR
  const words = names.map((name) => args[name]).filter((value): value is string => typeof value === "string" && value.length > 1)
  return words.reduce((said, word) => said.replaceAll(JSON.stringify(word).slice(1, -1), "").replaceAll(word, ""), answer)
}

/** What an answer says, without what is new in it every time whether or not anything happened. */
function whatItSays(toolName: string, args: Record<string, string>, shown: string, full: string, changesState: boolean): unknown {
  if (toolName === "a2a_send_message" || toolName === "a2a_get_task") return agentSaid(full)
  if (toolName === "shell") return shellSaid(String(args.command), shown)
  // Each look at a terminal is stamped with the time of the look.
  if (toolName === "shepherd_overview") return full.replace(/("currentScreen":\s*\{\s*"at":\s*)"[^"]*"/g, "$1\"\"")
  return changesState ? shown : searchSaid(toolName, args, shown)
}

function isKnownPollTool(toolName: string, args: Record<string, string>): boolean {
  return toolName === "query_active_work"
    || toolName === "coding_status"
    || toolName === "coding_tail"
    || (toolName === "query_session" && (args.mode ?? "").trim() === "status")
}

function emitDetection(
  detector: ToolLoopDetectorKind,
  toolName: string,
  count: number,
  message: string,
  pairedToolName?: string,
): ToolLoopDetection {
  emitNervesEvent({
    level: "warn",
    component: "engine",
    event: "engine.tool_loop_detected",
    message: "tool loop guard detected repeated non-progress work",
    meta: {
      detector,
      toolName,
      count,
      pairedToolName: pairedToolName ?? null,
    },
  })

  return {
    stuck: true,
    detector,
    count,
    message,
    pairedToolName,
  }
}

function countTrailingRepeats(history: ToolLoopRecord[], toolName: string, callHash: string): { count: number; outcomeHash?: string } {
  let count = 0
  let outcomeHash: string | undefined

  for (let index = history.length - 1; index >= 0; index--) {
    const record = history[index]
    if (record.toolName !== toolName || record.callHash !== callHash) {
      break
    }
    if (!outcomeHash) {
      outcomeHash = record.outcomeHash
    }
    if (record.outcomeHash !== outcomeHash) {
      break
    }
    count += 1
  }

  return { count, outcomeHash }
}

function detectPingPong(history: ToolLoopRecord[], toolName: string, callHash: string): ToolLoopDetection {
  if (history.length < PING_PONG_WINDOW) {
    return { stuck: false }
  }

  const recent = history.slice(-PING_PONG_WINDOW)
  const first = recent[0]
  const second = recent[1]

  if (!first.isKnownPoll || !second.isKnownPoll) {
    return { stuck: false }
  }
  if (first.toolName === second.toolName && first.callHash === second.callHash) {
    return { stuck: false }
  }

  for (let index = 0; index < recent.length; index++) {
    const expected = index % 2 === 0 ? first : second
    const actual = recent[index]
    if (
      actual.toolName !== expected.toolName
      || actual.callHash !== expected.callHash
      || actual.outcomeHash !== expected.outcomeHash
    ) {
      return { stuck: false }
    }
  }

  const matchesPair =
    (toolName === first.toolName && callHash === first.callHash)
    || (toolName === second.toolName && callHash === second.callHash)
  if (!matchesPair) {
    return { stuck: false }
  }

  const pairedToolName = toolName === first.toolName ? second.toolName : first.toolName
  return emitDetection(
    "ping_pong",
    toolName,
    PING_PONG_WINDOW,
    `repeated ${first.toolName}/${second.toolName} polling is not changing. stop cycling between status checks and either act on the current state, change approach, or answer truthfully with what is known.`,
    pairedToolName,
  )
}

export function createToolLoopState(): ToolLoopState {
  return { history: [], askedHashes: new Set(), outcomeHashes: new Set(), nothingNew: 0 }
}

/** What makes a message a new one: who gets it. Another wording for the same person is not. */
const ADDRESSED_BY: Record<string, readonly string[]> = {
  send_message: ["friendId", "channel", "key"],
  surface: ["delegationId", "friendId", "channel", "imagePath"],
  teams_send_message: ["user_id", "tenant_id"],
  // Every report goes to the same engineers.
  report_failure: [],
}

/**
 * Messages to another agent, which can answer in the same call. New words that get an old answer count as a lookup does:
 * a run of different questions may well get "yes" each time, but not for ever.
 */
const ANSWERED = new Set(["a2a_send_message", "coding_send_input"])

function askedFor(toolName: string, args: Record<string, string>): Record<string, unknown> {
  const addressed = ADDRESSED_BY[toolName]
  // How long it waited first, or a comment, doesn't make a shell command another command.
  if (toolName === "shell") return { toolName, command: shellWithoutComments(String(args.command)).replace(/\bsleep\s+[\d.]+[smhd]?\s*(?:;|&&)?\s*/g, ""), cwd: args.cwd ?? "" }
  if (addressed) return { toolName, to: addressed.map((name) => args[name] ?? "") }
  // A reason says why it asks, so another wording of it asks for the same thing.
  const { reason: _reason, ...asked } = args
  return normalizeArgs(toolName, asked)
}

/**
 * Records a finished call. Returns whether it got the turn somewhere, which is what lets a turn go on:
 * - an answer its tool had not given this turn does, even to a repeated call (the next page, a job further along);
 * - so does a new call that changes something;
 * - a new lookup with an old answer (a search that finds nothing again), or a new message to another agent, does until NOTHING_NEW_LIMIT of them come in a row;
 * - an answer that says the call failed is never something new, however it is worded, so it counts as an old one;
 * - what only looks new (a time, our own words handed back) is not;
 * - a failed call, and one that repeats both an earlier call and an earlier result, does not.
 */
export function recordToolOutcome(
  state: ToolLoopState,
  toolName: string,
  args: Record<string, string>,
  result: string,
  success: boolean,
  changesState = true,
  saysItFailed = false,
  /** The whole answer, when `result` is what the model was shown of it. */
  fullResult = result,
): boolean {
  const callHash = digest(normalizeArgs(toolName, args))
  const outcomeHash = digest(normalizeOutcome(result, success))
  const says = whatItSays(toolName, args, result, fullResult, changesState)
  const outcomeKey = `${toolName}:${digest(normalizeOutcome(typeof says === "string" ? says : stableStringify(says), success))}`
  // Kept apart, so the retry that works after an answer that says it failed is still a new call.
  const askedHash = `${saysItFailed ? "failed:" : ""}${digest(askedFor(toolName, args))}`
  const newCall = !state.askedHashes.has(askedHash)
  const newOutcome = !state.outcomeHashes.has(outcomeKey)
  const somethingNew = !saysItFailed && (newOutcome || (newCall && changesState && !ANSWERED.has(toolName)))
  if (success) state.nothingNew = somethingNew ? 0 : state.nothingNew + 1
  // A retry after a failed try is still to be done.
  if (success) state.askedHashes.add(askedHash)
  state.outcomeHashes.add(outcomeKey)
  state.history.push({
    toolName,
    callHash,
    outcomeHash,
    isKnownPoll: isKnownPollTool(toolName, args),
  })

  if (state.history.length > TOOL_LOOP_HISTORY_LIMIT) {
    state.history.splice(0, state.history.length - TOOL_LOOP_HISTORY_LIMIT)
  }
  // The wording of a receipt says nothing, so a message to someone already written to is never progress.
  if (!success || toolName in ADDRESSED_BY && !newCall) return false
  return somethingNew || (newCall && state.nothingNew <= NOTHING_NEW_LIMIT)
}

export function detectToolLoop(
  state: ToolLoopState,
  toolName: string,
  args: Record<string, string>,
): ToolLoopDetection {
  const callHash = digest(normalizeArgs(toolName, args))
  const trailing = countTrailingRepeats(state.history, toolName, callHash)

  if (isKnownPollTool(toolName, args) && trailing.count >= POLL_NO_PROGRESS_LIMIT) {
    return emitDetection(
      "known_poll_no_progress",
      toolName,
      trailing.count,
      `repeated ${toolName} calls have returned the same state ${trailing.count} times. stop polling and either act on the current state, wait for a meaningful change, or answer truthfully with what is known.`,
    )
  }

  if (trailing.count >= GENERIC_REPEAT_LIMIT) {
    return emitDetection(
      "generic_repeat",
      toolName,
      trailing.count,
      `repeating ${toolName} with the same inputs is not producing new information. change approach, use the evidence already gathered, or answer truthfully with what is known.`,
    )
  }

  return detectPingPong(state.history, toolName, callHash)
}
