import { createHash } from "node:crypto"
import * as fs from "node:fs"
import * as path from "node:path"
import { writeJsonAtomicSync } from "../heart/atomic-file"
import type { CrossChatNotSent } from "../heart/cross-chat-delivery"
import { emitNervesEvent } from "../nerves/runtime"

/**
 * Deterministic guard in front of automated outbound notices. No model is involved, so it still
 * works while a provider is out of quota. It does three things:
 *  - drops an identical notice repeated inside a sliding window (a retry or nag loop),
 *  - backs repeated error categories off 5m -> 15m -> 1h -> 6h, with one count of what was held back,
 *  - holds every notice while the person has paused them (`/pause`), until `/resume` or the time runs out.
 */

export const NOTICE_DUPLICATE_WINDOW_MS = 5 * 60_000
export const NOTICE_MAX_QUIET_MS = 60 * 60_000
export const NOTICE_BACKOFF_STEPS_MS = [5 * 60_000, 15 * 60_000, 60 * 60_000, 6 * 60 * 60_000] as const
const NOTICE_CLEAR_AFTER_MS = NOTICE_BACKOFF_STEPS_MS[NOTICE_BACKOFF_STEPS_MS.length - 1]
const ENTRY_RETENTION_MS = 24 * 60 * 60_000

export type NoticeDecision =
  | { action: "send"; text: string }
  | { action: "suppress"; reason: "duplicate" | "backoff" }
  | { action: "hold"; reason: "paused" }

/**
 * What an agent is told when a Teams message it sent on purpose is kept back, and how it can still go out. The guard counts
 * a try before the send is known to work, so its reasons never say the person has it; already_sent is words Teams accepted.
 */
export const NOT_SENT: Record<Exclude<NoticeDecision, { action: "send" }>["reason"] | "already_sent", { notSent: CrossChatNotSent; detail: string }> = {
  already_sent: { notSent: "repeated", detail: "these exact words went to them in the last 15 minutes, so nothing was sent this time; word it differently to send it" },
  duplicate: { notSent: "withheld", detail: "the same words, numbers aside, were sent or tried recently, so nothing was sent this time and they may not have it; word it differently to send it" },
  backoff: { notSent: "withheld", detail: "it reads as a quota, timeout or missing-file error, and one like it was sent or tried recently, so nothing was sent this time and they may not have it; leave out words like quota, 429 or timed out to send it" },
  paused: { notSent: "paused", detail: "they paused notices, so nothing was sent now; it is kept for their return summary" },
}

interface NoticeEntry {
  lastSentAt: number
  lastSeenAt: number
  suppressed: number
  level: number
}

interface PauseState {
  until: number | null
  since: number
}

interface GuardState {
  entries: Record<string, NoticeEntry>
  pause: PauseState | null
}

const ERROR_CATEGORIES: Array<{ category: string; pattern: RegExp }> = [
  { category: "quota", pattern: /\b429\b|quota|rate[ -]?limit|too many requests/i },
  { category: "missing_file", pattern: /\bENOENT\b|no such file/i },
  { category: "timeout", pattern: /time[ds]? ?out|\bETIMEDOUT\b|wake timeout/i },
]

/** The error category a notice reports, or null for an ordinary notice. */
export function noticeErrorCategory(text: string): string | null {
  return ERROR_CATEGORIES.find(({ pattern }) => pattern.test(text))?.category ?? null
}

/** The same notice with the parts that change between repeats (numbers, ids, times) removed. */
export function noticeSignature(text: string): string {
  const normalized = text
    .toLowerCase()
    .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, "#")
    .replace(/\d+/g, "#")
    .replace(/\s+/g, " ")
    .trim()
  return createHash("sha256").update(normalized).digest("hex").slice(0, 24)
}

function statePath(agentRoot: string): string {
  return path.join(agentRoot, "state", "notices", "guard.json")
}

function readState(agentRoot: string): GuardState {
  const file = statePath(agentRoot)
  let raw: string
  try {
    raw = fs.readFileSync(file, "utf-8")
  } catch {
    return { entries: {}, pause: null }
  }
  try {
    const parsed = JSON.parse(raw) as Partial<GuardState>
    return {
      entries: parsed.entries && typeof parsed.entries === "object" ? parsed.entries : {},
      pause: parsed.pause && typeof parsed.pause === "object" ? parsed.pause : null,
    }
  } catch (error) {
    emitNervesEvent({
      level: "error",
      component: "senses",
      event: "senses.notice_guard_state_corrupt",
      message: "the outbound notice guard state could not be read; starting it fresh",
      meta: { file, error: (error as Error).message },
    })
    return { entries: {}, pause: null }
  }
}

function writeState(agentRoot: string, state: GuardState, now: number): void {
  for (const [key, entry] of Object.entries(state.entries)) {
    if (now - entry.lastSeenAt > ENTRY_RETENTION_MS) delete state.entries[key]
  }
  try {
    writeJsonAtomicSync(statePath(agentRoot), state)
  } catch {
    // atomic-file already reported the failure; a notice must still be decided
  }
}

function pauseActive(pause: PauseState | null, now: number): boolean {
  return pause !== null && (pause.until === null || now < pause.until)
}

function summaryLine(count: number): string {
  return `\n\n(${count} similar notice${count === 1 ? " was" : "s were"} held back since the last one.)`
}

/**
 * Decides whether a notice for `channel` may go out now, and records the decision. A sent
 * notice carries a count of the similar ones held back before it.
 */
export function evaluateOutboundNotice(params: {
  agentRoot: string
  /** Who the notice is for; repeats are judged per channel. */
  channel: string
  text: string
  now?: number
}): NoticeDecision {
  const now = params.now ?? Date.now()
  const state = readState(params.agentRoot)
  if (pauseActive(state.pause, now)) {
    emitNervesEvent({
      component: "senses",
      event: "senses.notice_guard_decision",
      message: "outbound notice held: notices are paused",
      meta: { channel: params.channel, action: "hold", reason: "paused" },
    })
    return { action: "hold", reason: "paused" }
  }
  if (state.pause) state.pause = null

  const category = noticeErrorCategory(params.text)
  const identity = category ?? noticeSignature(params.text)
  const key = `${params.channel}:${category ? "error" : "notice"}:${identity}`
  const entry = state.entries[key]

  let suppressReason: "duplicate" | "backoff" | null = null
  let held = 0
  let level = 0
  if (entry) {
    if (category) {
      const cleared = now - entry.lastSeenAt > NOTICE_CLEAR_AFTER_MS
      const wait = NOTICE_BACKOFF_STEPS_MS[Math.min(entry.level, NOTICE_BACKOFF_STEPS_MS.length - 1)]
      if (cleared) held = entry.suppressed
      else if (now - entry.lastSentAt < wait) suppressReason = "backoff"
      else {
        held = entry.suppressed
        level = entry.level + 1
      }
    } else if (now - entry.lastSeenAt < NOTICE_DUPLICATE_WINDOW_MS && now - entry.lastSentAt < NOTICE_MAX_QUIET_MS) {
      suppressReason = "duplicate"
    } else {
      held = entry.suppressed
    }
  }

  if (suppressReason) {
    state.entries[key] = { ...entry!, lastSeenAt: now, suppressed: entry!.suppressed + 1 }
    writeState(params.agentRoot, state, now)
    emitNervesEvent({
      component: "senses",
      event: "senses.notice_guard_decision",
      message: "outbound notice suppressed",
      meta: { channel: params.channel, action: "suppress", reason: suppressReason, ...(category ? { category } : {}), suppressed: state.entries[key].suppressed },
    })
    return { action: "suppress", reason: suppressReason }
  }

  state.entries[key] = { lastSentAt: now, lastSeenAt: now, suppressed: 0, level }
  writeState(params.agentRoot, state, now)
  emitNervesEvent({
    component: "senses",
    event: "senses.notice_guard_decision",
    message: "outbound notice allowed",
    meta: { channel: params.channel, action: "send", ...(category ? { category } : {}), held },
  })
  return { action: "send", text: held > 0 ? `${params.text}${summaryLine(held)}` : params.text }
}

// ── Pause control ───────────────────────────────────────────────

export type PauseCommand = { kind: "pause"; durationMs: number | null } | { kind: "resume" }

const DURATION_PATTERN = /(\d+)\s*(m|min|mins|minutes?|h|hr|hrs|hours?|d|days?)\b/i
const PAUSE_PATTERN = /^\s*(?:\/pause|stop checking(?: in)?)\b\s*(.*?)\s*[.!]?\s*$/i
const RESUME_PATTERN = /^\s*(?:\/resume|resume checking|start checking(?: again)?)\s*[.!]?\s*$/i

function durationMs(arg: string): number | null {
  const match = DURATION_PATTERN.exec(arg)
  if (!match) return null
  const unit = match[2].toLowerCase()
  const perUnit = unit.startsWith("m") ? 60_000 : unit.startsWith("h") ? 3_600_000 : 86_400_000
  return Number(match[1]) * perUnit
}

/** Reads an explicit pause or resume request from a person's message, or null. Needs no model. */
export function parsePauseCommand(text: string): PauseCommand | null {
  if (RESUME_PATTERN.test(text)) return { kind: "resume" }
  const pause = PAUSE_PATTERN.exec(text)
  return pause ? { kind: "pause", durationMs: durationMs(pause[1]) } : null
}

function describeDuration(ms: number): string {
  const minutes = Math.round(ms / 60_000)
  if (minutes % 1440 === 0) return `${minutes / 1440} day${minutes === 1440 ? "" : "s"}`
  if (minutes % 60 === 0) return `${minutes / 60} hour${minutes === 60 ? "" : "s"}`
  return `${minutes} minute${minutes === 1 ? "" : "s"}`
}

/** Applies a pause command and returns the acknowledgment to send back. */
export function applyPauseCommand(agentRoot: string, command: PauseCommand, now: number = Date.now()): string {
  const state = readState(agentRoot)
  if (command.kind === "resume") {
    state.pause = null
    writeState(agentRoot, state, now)
    emitNervesEvent({ component: "senses", event: "senses.notice_guard_resumed", message: "outbound notices resumed", meta: {} })
    return "Resumed. I'll send notices again."
  }
  state.pause = { since: now, until: command.durationMs === null ? null : now + command.durationMs }
  writeState(agentRoot, state, now)
  emitNervesEvent({
    component: "senses",
    event: "senses.notice_guard_paused",
    message: "outbound notices paused",
    meta: { durationMs: command.durationMs },
  })
  return command.durationMs === null
    ? "Paused. I won't send notices until you say /resume."
    : `Paused for ${describeDuration(command.durationMs)}. I won't send notices until then, or until you say /resume.`
}
