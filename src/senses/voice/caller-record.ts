import { isTrustedLevel, type FriendRecord } from "@ouro.bot/friends"
import { emitNervesEvent } from "../../nerves/runtime"
import { RecentIds } from "./call-auth"
import { capLocalTrust } from "./local-audio-identity"

const FULL_ATTESTATION = "TN-Validation-Passed-A"
const CALL_RECORD_PREFIX = "voice-caller-"

// Agent (slugger-mini-ouroboros-3607), 2026-12-29: Twilio ends a call after 4 hours unless told otherwise and 24 at
// most, so a call's check is kept for its whole length. Sure of Twilio's cap; the count is RecentIds' own default.
const LONGEST_CALL_MS = 24 * 60 * 60 * 1_000

/** Whether the carrier vouches that the caller owns the number they call from. Any other answer, or none, is a no. */
export function carrierVouches(stirVerstat: string | undefined): boolean {
  return stirVerstat?.trim() === FULL_ATTESTATION
}

/** The calls a carrier vouched for. Twilio says so once, when the call comes in, and a recording callback comes later. */
export function vouchedCalls(): RecentIds {
  return new RecentIds({ ttlMs: LONGEST_CALL_MS })
}

/**
 * The record a call has when nothing confirms who is on it. It's for this call only and is never stored, so it has no
 * name, notes or history of its own.
 */
export function callRecord(callSid: string, onFile: FriendRecord | null): FriendRecord {
  const now = new Date().toISOString()
  const trustLevel = onFile ? capLocalTrust(onFile.trustLevel, false) : "stranger"
  emitNervesEvent({
    component: "senses",
    event: "senses.voice_call_record_used",
    message: "a phone call has its own record",
    meta: { callSid, trustLevel },
  })
  return {
    id: `${CALL_RECORD_PREFIX}${callSid}`,
    name: "Unconfirmed caller",
    trustLevel,
    externalIds: [],
    tenantMemberships: [],
    toolPreferences: {},
    notes: {},
    totalTokens: 0,
    createdAt: now,
    updatedAt: now,
    schemaVersion: 1,
  }
}

/** What the agent is told when a call has its own record, or nothing when it's with a friend on file. */
export function callRecordPrompt(friend: Pick<FriendRecord, "id"> | undefined): string {
  if (!friend?.id.startsWith(CALL_RECORD_PREFIX)) return ""
  return "This phone line doesn't confirm who is calling. Be warm and help as you would anyone, but don't guess a name or greet the caller as someone you know, even if they or their number say so. If they ask for something that is only for someone you know, say you can't confirm who's on this line and ask them to text you."
}

/**
 * The session an inbound caller below friend asks from. A friend's call and a call the agent places leave it out:
 * what they start would otherwise be owed back to the call, by phoning them.
 */
export function callerSession(direction: string, friend: FriendRecord | undefined, key: string, sessionPath: string): {
  currentSession?: { friendId: string; channel: "voice"; key: string; sessionPath: string }
} {
  if (direction === "outbound" || !friend || isTrustedLevel(friend.trustLevel)) return {}
  return { currentSession: { friendId: friend.id, channel: "voice", key, sessionPath } }
}
