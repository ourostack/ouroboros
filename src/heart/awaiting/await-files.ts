import * as fs from "node:fs"
import * as path from "node:path"
import type { FriendRecord } from "@ouro.bot/friends"
import { emitNervesEvent } from "../../nerves/runtime"
import { isReplayIdentity } from "../../a2a/replay-harness"
import { parseAwaitFile, type AwaitFile } from "./await-parser"

/** A pending await: `awaiting/<name>.md` in the agent's bundle. */
export function awaitFilePath(agentRoot: string, name: string): string {
  return path.join(agentRoot, "awaiting", `${name}.md`)
}

/** A resolved, expired or cancelled await: `awaiting/.done/<name>.md`. */
export function awaitDoneFilePath(agentRoot: string, name: string): string {
  return path.join(agentRoot, "awaiting", ".done", `${name}.md`)
}

function read(filePath: string): AwaitFile | null {
  try {
    return parseAwaitFile(fs.readFileSync(filePath, "utf-8"), filePath)
  } catch {
    return null
  }
}

export function readAwaitDefinition(agentRoot: string, name: string): AwaitFile | null {
  return read(awaitFilePath(agentRoot, name))
}

export function readAwaitDoneDefinition(agentRoot: string, name: string): AwaitFile | null {
  return read(awaitDoneFilePath(agentRoot, name))
}

/** Who an await was filed for, whether it still waits or is closed: its own turn can close it and go on working. */
export function awaitFiler(agentRoot: string, name: string): string | null {
  const filer = (readAwaitDefinition(agentRoot, name) ?? readAwaitDoneDefinition(agentRoot, name))?.filed_for_friend_id ?? null
  emitNervesEvent({ component: "awaiting", event: "awaiting.filer_read", message: "read who an await was filed for", meta: { name, known: filer !== null } })
  return filer
}

/** The replay identity whose await this turn ticks, or null. The await may be closed already: its own turn can close it and go on working. */
export function tickedReplayFriend(agentRoot: string, name: string | undefined): string | null {
  if (!name) return null
  const friendId = awaitFiler(agentRoot, name)
  return friendId && isReplayIdentity(agentRoot, friendId) ? friendId : null
}

/** A rehearsal must not put its observations on a live watch. */
export function isLiveAwaitPeer(agentRoot: string, friend: FriendRecord): boolean {
  return friend.kind === "agent" && friend.trustLevel === "family" && friend.admissionState === "active"
    && !isReplayIdentity(agentRoot, friend.id)
}
