/**
 * The owner sometimes hands their Telegram chat to someone else ("I'm going to hand you to my neighbor, Sam"). For a while after that,
 * the chat is that person's conversation, so house notices (an outage, a recovery) wait instead of landing in it
 * between two of Sam's messages. The window runs until the chat has been quiet for two
 * hours, so a long conversation is never interrupted. Pure functions plus a small held-notice file; the Telegram sense wires them in.
 */
import * as fs from "node:fs"
import * as path from "node:path"
import { createHash } from "node:crypto"
import { extractEventText, type SessionEvent } from "../heart/session-events"
import { emitNervesEvent } from "../nerves/runtime"
import { writeFileAtomicSync } from "../heart/atomic-file"

export const OWNER_CHAT_HANDOFF_MS = 2 * 60 * 60 * 1000

const HANDOFF_CUE = /\b(?:hand(?:ing)?|pass(?:ing)?)\s+you\s+(?:(?:over|off)\s+)?to\b|\bsay\s+(?:hi|hello)\s+to\s+(?:her|him|them)\b/i

/** The words the owner handed the chat over with, while the chat is still that person's; null when it isn't handed over. */
export function ownerHandoffWords(events: readonly SessionEvent[], now: number): string | null {
  let lastMessageAt: number | null = null
  for (let index = events.length - 1; index >= 0; index -= 1) {
    const event = events[index]!
    if (event.role !== "user") continue
    lastMessageAt ??= Date.parse(event.time.observedAt ?? event.time.recordedAt)
    const words = extractEventText(event)
    if (HANDOFF_CUE.test(words)) return Number.isFinite(lastMessageAt) && now - lastMessageAt < OWNER_CHAT_HANDOFF_MS ? words : null
  }
  return null
}

/** True when the owner's chat was handed to someone else and has had a message from them within the window. */
export function ownerChatHandedOff(events: readonly SessionEvent[], now: number): boolean {
  return ownerHandoffWords(events, now) !== null
}

/** The same, for a turn about to answer `message`: it may be the handoff itself, or the next thing the other person says. */
export function handoffWordsForMessage(message: string, events: readonly SessionEvent[], now: number): string | null {
  return HANDOFF_CUE.test(message) ? message : ownerHandoffWords(events, now)
}

export interface HeldNotice { key: string; text: string }

export function readHeldNotices(filePath: string): HeldNotice[] {
  try {
    const parsed: unknown = JSON.parse(fs.readFileSync(filePath, "utf8"))
    return Array.isArray(parsed) ? parsed.filter((entry): entry is HeldNotice => typeof entry?.key === "string" && typeof entry?.text === "string") : []
  } catch {
    return []
  }
}

export function writeHeldNotices(filePath: string, notices: readonly HeldNotice[]): void {
  writeFileAtomicSync(filePath, JSON.stringify(notices))
  emitNervesEvent({ component: "senses", event: "senses.telegram_held_notices_saved", message: "saved the house notices held during a handoff", meta: { held: notices.length } })
}

/** Several held notices go out as one message so a long wait never ends in a burst. */
export function foldHeldNotices(held: readonly HeldNotice[]): HeldNotice {
  if (held.length === 1) return held[0]!
  return { key: `held-batch:${createHash("sha256").update(held.map((notice) => notice.key).join("\0")).digest("hex").slice(0, 32)}`, text: ["Earlier:", ...held.map((notice) => `- ${notice.text}`)].join("\n") }
}

const CRITICAL_NOTICE = /\b(?:disk:[^"\s]*:smart|parity:|disk:array:state)/u

/** Array or disk failure and parity errors: urgent enough to fall back to Telegram when the owner's primary agent can't be reached. */
export function isCriticalNoticeKey(key: string): boolean {
  return CRITICAL_NOTICE.test(key)
}

const RELEASED_KEYS_LIMIT = 500

/**
 * Messages that left the held file inside a folded batch, or that the owner's primary agent accepted, by key, with where each
 * went: the batch's effect key, or that agent as it was named then. Null for an entry saved before this was recorded.
 */
export function readReleasedKeys(filePath: string): Map<string, string | null> {
  try {
    const parsed: unknown = JSON.parse(fs.readFileSync(filePath, "utf8"))
    const released = new Map<string, string | null>()
    for (const entry of Array.isArray(parsed) ? parsed : []) {
      if (typeof entry === "string") released.set(entry, null)
      else if (typeof entry?.key === "string" && typeof entry?.to === "string") released.set(entry.key, entry.to)
    }
    return released
  } catch {
    return new Map()
  }
}

export function recordReleasedKeys(filePath: string, keys: readonly string[], to: string): void {
  fs.mkdirSync(path.dirname(filePath), { recursive: true })
  const released = readReleasedKeys(filePath)
  for (const key of keys) {
    released.delete(key)
    released.set(key, to)
  }
  writeFileAtomicSync(filePath, JSON.stringify([...released].slice(-RELEASED_KEYS_LIMIT).map(([key, sentTo]) => sentTo === null ? key : { key, to: sentTo })))
}
