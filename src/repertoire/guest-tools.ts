import * as fs from "node:fs"
import * as path from "node:path"
import type { FriendRecord } from "@ouro.bot/friends"
import { emitNervesEvent } from "../nerves/runtime"
import { awaitFiler } from "../heart/awaiting/await-files"
import { SELF_FRIEND_ID } from "./relationship-authorization"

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

export interface GuestTurn {
  friend?: Pick<FriendRecord, "id" | "trustLevel">
  /** The await this private turn ticks, when it ticks one. */
  autonomousAwaitName?: string
  agentRoot?: string
}

function isGuest(friend: GuestTurn["friend"]): boolean {
  return friend !== undefined && friend.id !== SELF_FRIEND_ID && friend.trustLevel !== "family"
}

/** The guest whose await this private turn ticks, or null when the await is family's or my own. */
export function tickedGuest(agentRoot: string | undefined, awaitName: string | undefined): string | null {
  const filer = agentRoot && awaitName ? awaitFiler(agentRoot, awaitName) : null
  if (!filer || filer === SELF_FRIEND_ID) return null
  try {
    const record = JSON.parse(fs.readFileSync(path.join(agentRoot!, "friends", `${path.basename(filer)}.json`), "utf8")) as FriendRecord
    return isGuest({ id: filer, trustLevel: record.trustLevel }) ? filer : null
  } catch (error) {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.await_filer_unreadable", message: "could not read who asked for an await, so its turn is a guest's", meta: { error: String(error) } })
    return filer
  }
}

/** Whether this turn acts for someone below family: they are speaking, or it ticks an await they asked for. */
export function isGuestTurn(turn: GuestTurn): boolean {
  return isGuest(turn.friend) || tickedGuest(turn.agentRoot, turn.autonomousAwaitName) !== null
}

/** Whether a guest's turn may use this tool. `granted` says the product's own profile for this person lists a tool that isn't core's. */
export function guestMayUse(tool: { name: string; integration?: string }, granted: boolean): boolean {
  return granted || GUEST_TOOLS.has(tool.name) || (tool.integration !== undefined && OWN_SIGN_IN.has(tool.integration))
}

/** Why a guest's call to a tool they may use is refused, or null. */
export function guestCallRefusal(name: string, args: Record<string, unknown>, turn: GuestTurn & { attachmentIds?: readonly string[] }): string | null {
  if ((name === "resolve_await" || name === "cancel_await") && args.name !== turn.autonomousAwaitName) {
    const own = name === "cancel_await" && turn.agentRoot && typeof args.name === "string" && turn.friend && awaitFiler(turn.agentRoot, path.basename(args.name)) === turn.friend.id
    if (!own) return `${String(args.name)} isn't an await this person asked for, so i leave it alone here.`
  }
  if (name === "list_recent_attachments" && !turn.attachmentIds) return "i can't list attachments here, because the list covers every chat. use the attachment id shown with the message."
  if (name === "voice_play_audio" && (args.source === "file" || args.source === "url")) return "only my family can have me play a file or a link on a call. a tone is fine."
  if (name === "send_message") {
    if (args.friendId === SELF_FRIEND_ID || args.channel === "inner") return "only my family can hand work to my own private turns. do it in this turn, or say what i can't do here."
    if (args.voiceAudioSource === "file" || args.voiceAudioSource === "url") return "only my family can have me play a file or a link on a call."
  }
  return null
}

export function guestToolRefusal(name: string): string {
  return `${name} is only for my family, and this turn is for someone else. answer with what this turn's tools can do, or say who to ask.`
}
