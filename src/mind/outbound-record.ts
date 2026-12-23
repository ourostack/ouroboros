import { createHash } from "crypto"
import * as fs from "fs"
import * as path from "path"
import type OpenAI from "openai"
import { isValidSessionCoordinate, resolveSessionPath, sanitizeKey } from "../heart/config"
import type { OutboundOrigin } from "../heart/session-events"
import { RECORDED_SEND_CALL_ID_PREFIX } from "../heart/structured-output"
import { emitNervesEvent } from "../nerves/runtime"
import { appendSyntheticAssistantMessage } from "./context"
import { currentSessionTurnLease, SessionTurnBusyError, withImmediateSessionTurnLease, type SessionTurnLease } from "./session-transaction"

/**
 * Saving a message the agent sent outside a conversation's own turn (a Shepherd notice, a send_message, a voice call)
 * into that conversation, so the friend's reply arrives with context.
 *
 * - `recorded`: appended to the session now.
 * - `deferred`: the session is mid-turn under another owner; the record waits in `state/outbound-records` and the
 *   owning sense drains it under that same lease as soon as the turn ends (and again before the next one), stamped
 *   with when it was sent, so nothing waits for the friend's next message or reads as sent later than it was.
 * - `skipped_current_session`: the current turn is running in that very session, and its tool call is already there.
 * - `failed`: logged as `mind.outbound_record_error`; the delivery itself is never undone.
 */
export type OutboundRecordResult = "recorded" | "deferred" | "skipped_current_session" | "failed"

interface DeferredOutboundRecord {
  content: string
  origin: OutboundOrigin
  deliveryId: string
  originLabel: string
  recordedAt: string
}

/** The folder deferred records for one session wait in; coordinates that would leave or alias it are refused. */
function deferredDir(agentRoot: string, friendId: string, channel: string, key: string): string {
  const folder = sanitizeKey(key)
  if (!isValidSessionCoordinate(friendId) || !isValidSessionCoordinate(channel) || !isValidSessionCoordinate(folder)) {
    throw new Error("invalid outbound record coordinates")
  }
  return path.join(agentRoot, "state", "outbound-records", friendId, channel, folder)
}

/** A fixed-length file name per delivery, so long or similar ids neither fail nor collide. */
function deferredFileName(deliveryId: string): string {
  return `${createHash("sha256").update(deliveryId).digest("hex").slice(0, 32)}.json`
}

/** How a send was saved before 2026-12-23, as assistant text. Chats still hold these; `SENT_FROM_ELSEWHERE_GUIDANCE` explains them. */
const TEXT_RECORD_PREFIX = "[you sent this via "

/**
 * What a send leaves in the chat it reached: a `send_message` call and its result, the shape a send made inside that chat
 * has. As assistant text, however marked, agents took it for something slipped into their own reply and told the friend
 * they had not sent it.
 */
export function recordedOutboundMessages(
  chat: { friendId: string; channel: string; key: string },
  record: Pick<DeferredOutboundRecord, "content" | "originLabel" | "deliveryId">,
  sentAt: string,
): OpenAI.ChatCompletionMessageParam[] {
  const id = `${RECORDED_SEND_CALL_ID_PREFIX}${createHash("sha256").update(record.deliveryId).digest("hex").slice(0, 24)}`
  return [
    {
      role: "assistant",
      content: null,
      tool_calls: [{ id, type: "function", function: { name: "send_message", arguments: JSON.stringify({ ...chat, content: record.content }) } }],
    },
    {
      role: "tool",
      tool_call_id: id,
      content: `sent into this chat from outside it, via ${record.originLabel}, at ${sentAt.slice(0, 16).replace("T", " ")} UTC. an answer to it comes here.`,
    },
  ]
}

/** True for a session message that records a send, in either form, and not a turn answering the friend. */
export function isRecordedOutbound(message: OpenAI.ChatCompletionMessageParam): boolean {
  if (message.role !== "assistant") return false
  if (message.content) return typeof message.content === "string" && message.content.startsWith(TEXT_RECORD_PREFIX)
  return message.tool_calls?.[0]?.id.startsWith(RECORDED_SEND_CALL_ID_PREFIX) ?? false
}

function recordError(message: string, meta: Record<string, string | number | null>): void {
  emitNervesEvent({ level: "warn", component: "mind", event: "mind.outbound_record_error", message, meta })
}

function parseDeferred(raw: string): DeferredOutboundRecord | null {
  const value = JSON.parse(raw) as Partial<DeferredOutboundRecord> | null
  if (!value || typeof value.content !== "string" || typeof value.origin !== "string" || typeof value.deliveryId !== "string"
    || typeof value.originLabel !== "string" || typeof value.recordedAt !== "string") return null
  return value as DeferredOutboundRecord
}

/**
 * How a record's result names the way it was sent. Every record is the agent's own
 * message, so a reply to it on any channel is a reply to the agent, which owns and can act on it.
 */
export const OUTBOUND_ORIGIN_LABELS: Record<OutboundOrigin, string> = {
  shepherd: "Shepherd",
  send_message: "send_message",
  voice: "voice",
  reminder: "a reminder",
  proactive: "a proactive message",
}

/**
 * Appends every deferred record for this session in `recordedAt` order under the caller's lease, moving each file to
 * `applied/` beside it. Unreadable files are moved too, with an error event. Returns how many records were appended.
 * It never throws, so a turn that drains first is never stopped by it.
 */
export function drainOutboundRecords(agentRoot: string, friendId: string, channel: string, key: string, lease: SessionTurnLease): number {
  try {
    return drainUnderLease(agentRoot, friendId, channel, key, lease)
  } catch (error) {
    recordError("could not drain deferred outbound records", { friendId, channel, error: error instanceof Error ? error.message : String(error) })
    return 0
  }
}

function drainUnderLease(agentRoot: string, friendId: string, channel: string, key: string, lease: SessionTurnLease): number {
  const dir = deferredDir(agentRoot, friendId, channel, key)
  let names: string[]
  try {
    names = fs.readdirSync(dir).filter((name) => name.endsWith(".json"))
  } catch {
    return 0
  }
  if (names.length === 0) return 0
  const applied = path.join(dir, "applied")
  fs.mkdirSync(applied, { recursive: true })
  const entries: Array<{ name: string; record: DeferredOutboundRecord | null }> = names.map((name) => {
    try {
      return { name, record: parseDeferred(fs.readFileSync(path.join(dir, name), "utf8")) }
    } catch {
      return { name, record: null }
    }
  })
  entries.sort((a, b) => (a.record?.recordedAt ?? "").localeCompare(b.record?.recordedAt ?? ""))
  let count = 0
  for (const { name, record } of entries) {
    if (!record) {
      recordError("skipped an unreadable deferred outbound record", { friendId, channel, file: name })
    } else if (appendSyntheticAssistantMessage(lease.sessionPath, recordedOutboundMessages({ friendId, channel, key }, record, record.recordedAt), lease,
      { outbound: { origin: record.origin, deliveryId: record.deliveryId }, createIfMissing: true, sentAt: record.recordedAt })) {
      count += 1
    } else {
      recordError("could not append a deferred outbound record", { friendId, channel, file: name })
    }
    fs.renameSync(path.join(dir, name), path.join(applied, name))
  }
  return count
}

/** Records a delivered message in the friend's session on that channel. Never throws. */
export function recordOutboundInSession(input: {
  agentRoot: string
  friendId: string
  channel: "bluebubbles" | "teams" | "a2a"
  key: string
  content: string
  origin: OutboundOrigin
  deliveryId: string
  originLabel: string
}): OutboundRecordResult {
  const { agentRoot, friendId, channel, key, origin, deliveryId } = input
  try {
    const dir = deferredDir(agentRoot, friendId, channel, key)
    const sessionPath = resolveSessionPath(friendId, channel, key, { agentRoot, confined: true })
    if (currentSessionTurnLease(sessionPath)) return "skipped_current_session"
    try {
      return withImmediateSessionTurnLease(sessionPath, (lease) => {
        drainOutboundRecords(agentRoot, friendId, channel, key, lease)
        const appended = appendSyntheticAssistantMessage(sessionPath, recordedOutboundMessages({ friendId, channel, key }, input, new Date().toISOString()), lease,
          { outbound: { origin, deliveryId }, createIfMissing: true })
        if (appended) return "recorded" as const
        recordError("could not append an outbound record to its session", { friendId, channel, deliveryId })
        return "failed" as const
      })
    } catch (error) {
      if (!(error instanceof SessionTurnBusyError)) throw error
      fs.mkdirSync(dir, { recursive: true })
      const file = path.join(dir, deferredFileName(deliveryId))
      const record: DeferredOutboundRecord = { content: input.content, origin, deliveryId, originLabel: input.originLabel, recordedAt: new Date().toISOString() }
      fs.writeFileSync(`${file}.tmp`, JSON.stringify(record), { mode: 0o600 })
      fs.renameSync(`${file}.tmp`, file)
      return "deferred"
    }
  } catch (error) {
    recordError("could not record an outbound message in its session", {
      friendId, channel, deliveryId, error: error instanceof Error ? error.message : String(error),
    })
    return "failed"
  }
}
