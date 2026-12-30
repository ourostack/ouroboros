import * as fs from "node:fs"
import * as path from "node:path"
import type { FriendRecord } from "@ouro.bot/friends"
import { emitNervesEvent } from "../nerves/runtime"
import { awaitFiler } from "../heart/awaiting/await-files"
import { SELF_FRIEND_ID } from "./relationship-authorization"
import type { ToolContext } from "./tools-base"

/**
 * A guest is a person, or another agent, below family. A guest's turn gets the tools named here and no others, so a new
 * tool stays closed to guests until someone decides it's safe for them. The menu and the dispatcher both ask this file.
 */
const GUEST_TOOLS: ReadonlySet<string> = new Set([
  // Answering in their own chat.
  "settle", "speak", "observe", "rest", "react", "set_reply_target", "voice_end_call", "voice_play_audio", "save_friend_note", "find_tools", "report_failure",
  // The attachments they sent.
  "list_recent_attachments", "materialize_attachment", "describe_image",
  // Coming back to them later; the turn that wakes is a guest's too.
  "await_condition", "resolve_await", "cancel_await",
  // Passing a message on, under send_message's own rules.
  "send_message", "surface",
  // What anyone could look up.
  "web_search", "fetch_url", "weather_lookup", "geocode_search", "travel_advisory", "flight_search",
])

/** Tools that sign in as the person who is asking, so they show that person only what is already theirs. */
const OWN_SIGN_IN: ReadonlySet<string> = new Set(["ado", "graph"])

type Person = Pick<FriendRecord, "id" | "trustLevel">

/** Whether a turn acts for someone below family. A turn that wakes for an await a guest asked for runs as that guest. */
export function isGuest(friend: Person | undefined): boolean {
  return friend !== undefined && friend.id !== SELF_FRIEND_ID && friend.trustLevel !== "family"
}

/**
 * Whether the agent started this turn itself, such as a heartbeat, for nobody else. An outside event, a turn that wakes for
 * somebody's request and one asked for over the daemon's socket, whose caller names any friend it likes, aren't its own.
 */
export function isOwnTurn(ctx: Pick<ToolContext, "context" | "autonomousTurnKind" | "relationshipAuthorization" | "turnOrigin"> | undefined): boolean {
  return ctx?.context?.friend.id === SELF_FRIEND_ID && ctx.autonomousTurnKind !== undefined && ctx.autonomousTurnKind !== "external-event"
    && ctx.relationshipAuthorization === undefined && ctx.turnOrigin === undefined
}

/** The guest with this id, or null when the id is family's or my own. One whose record can't be read comes back as a stranger. */
export function guestById(agentRoot: string, friendId: string | null | undefined): FriendRecord | null {
  if (!friendId || friendId === SELF_FRIEND_ID) return null
  try {
    const record = JSON.parse(fs.readFileSync(path.join(agentRoot, "friends", `${path.basename(friendId)}.json`), "utf8")) as FriendRecord
    return isGuest({ id: friendId, trustLevel: record.trustLevel }) ? { ...record, id: friendId } : null
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.guest_record_unreadable", message: "could not read a friend's record, so they count as a stranger", meta: { error: String(error) } })
    const now = new Date().toISOString()
    return { id: friendId, name: "someone", trustLevel: "stranger", externalIds: [], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0, createdAt: now, updatedAt: now, schemaVersion: 1 }
  }
}

/** The guest an await was filed for, or null when it is family's or my own. */
export function awaitGuest(agentRoot: string, awaitName: string | undefined): FriendRecord | null {
  return awaitName ? guestById(agentRoot, awaitFiler(agentRoot, awaitName)) : null
}

/** Whether a guest's turn may use this tool. `granted` says the product's own profile for this person lists a tool that isn't core's. */
export function guestMayUse(tool: { name: string; integration?: string }, granted: boolean): boolean {
  return granted || GUEST_TOOLS.has(tool.name) || (tool.integration !== undefined && OWN_SIGN_IN.has(tool.integration))
}

/** The chats a guest's message can be passed on in. My own private turns aren't one. */
const PASS_ON_CHANNELS: ReadonlySet<string> = new Set(["cli", "teams", "bluebubbles", "telegram", "voice", "a2a", "mcp"])

const NOT_A_NAME = /[/\\]|\.\./u

const LOCAL_AUDIO = "only my family can have me play a file or a link on a call. a tone is fine."

function text(value: unknown): string {
  return typeof value === "string" ? value.trim() : ""
}

export interface GuestCall {
  friend: Person
  agentRoot?: string
  /** The await this turn woke for, when it woke for one. */
  autonomousAwaitName?: string
  attachmentIds?: readonly string[]
  /** The chat this turn answers in. */
  channel?: string
}

const LINE_BREAK = /\r\n|[\n\r\v\f\u0085\u2028\u2029]/u

/** Why a guest's call to a tool they may use is refused, or null. */
export function guestCallRefusal(name: string, args: Record<string, unknown>, turn: GuestCall): string | null {
  switch (name) {
    case "resolve_await":
    case "cancel_await": {
      if (text(args.name) === turn.autonomousAwaitName) return null
      const own = name === "cancel_await" && turn.agentRoot && awaitFiler(turn.agentRoot, path.basename(text(args.name))) === turn.friend.id
      return own ? null : `${String(args.name)} isn't an await this person asked for, so i leave it alone here.`
    }
    case "await_condition":
      return text(args.alert) && text(args.alert) !== turn.channel ? "i can only come back to this person in the chat they asked in. leave alert out." : null
    case "list_recent_attachments":
      return turn.attachmentIds ? null : "i can't list attachments here, because the list covers every chat. use the attachment id shown with the message."
    case "materialize_attachment":
    case "describe_image": {
      const id = text(args.attachment_id) || text(args.attachment_guid)
      return id.startsWith("attachment:cli-local-file:") && !turn.attachmentIds?.includes(id) ? "that file is on my own machine, so only my family can open it." : null
    }
    case "voice_play_audio":
      return args.source === "file" || args.source === "url" ? LOCAL_AUDIO : null
    case "surface":
      if (text(args.friendId) && text(args.friendId) !== turn.friend.id) return "here i can only reach the person this turn is for. leave friendId out or use their own."
      if (text(args.delegationId) || text(args.imagePath) || text(args.phoneNumber)) return "here i can only send this person my words, in a chat of theirs. leave out delegationId, imagePath and phoneNumber."
      return args.voiceAudioSource === "file" || args.voiceAudioSource === "url" || text(args.voiceAudioPath) || text(args.voiceAudioUrl) ? LOCAL_AUDIO : null
    case "send_message": {
      const to = [args.friendId, args.channel, args.key].map(text)
      if (to.some((part) => NOT_A_NAME.test(part)) || to[0]!.toLowerCase() === SELF_FRIEND_ID || !PASS_ON_CHANNELS.has(to[1]!)) {
        return "i can pass a message on to someone in one of their own chats. my own private turns are for my family; do it in this turn, or say what i can't do here."
      }
      return args.voiceAudioSource === "file" || args.voiceAudioSource === "url" || text(args.voiceAudioPath) || text(args.voiceAudioUrl) ? LOCAL_AUDIO : null
    }
    default:
      return null
  }
}

/**
 * What someone gets when a guest has me pass a message on. Whose words these are comes first, with how far I trust them (a
 * guest can change their saved name), and every further line is quoted, so none of it can pass for mine.
 */
export function passedOnFrom(friend: Pick<FriendRecord, "id" | "name" | "trustLevel">, content: string): string {
  const name = (friend.name || friend.id).replace(/[\p{C}\s()]+/gu, " ").trim().slice(0, 80)
  return `${name} (${friend.trustLevel ?? "stranger"}) asked me to pass this on: ${content.trim().split(LINE_BREAK).join("\n> ")}`
}

export function guestToolRefusal(name: string): string {
  return `${name} is only for my family, and this turn is for someone else. answer with what this turn's tools can do, or say who to ask.`
}
