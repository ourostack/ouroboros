import * as path from "path"
import { createHash } from "node:crypto"
import * as fs from "node:fs"
import type { Channel } from "@ouro.bot/friends"
import type { InboundOutcomeRecord } from "../senses/inbound-journal"
import { getAgentRoot } from "./identity"

// Where a sense keeps a session's file. Kept apart from heart/config and senses/shared-turn, which load far more, so code
// that only needs the path (the Butler's root-host tool, which every process on its image loads) stays light.

/** A session key as a file name: slashes and colons become underscores. */
export function sanitizeKey(key: string): string {
  return key.replace(/[/:]/g, "_")
}

/** One session's file: under the agent's state/sessions, by friend, channel and sanitized key. */
export function getSenseSessionPath(agentName: string, friendId: string, channel: Channel, sessionKey: string, agentRootOverride?: string): string {
  return path.join(agentRootOverride ?? getAgentRoot(agentName), "state", "sessions", friendId, channel, `${sanitizeKey(sessionKey)}.json`)
}

// A session reader needs its receipt without loading the journal writer at CLI startup.
export function inboundJournalDir(agentRoot: string, sense: string): string {
  return path.join(agentRoot, "state", "senses", sense)
}

export function inboundRecordFileName(id: string): string {
  return `${createHash("sha256").update(id).digest("hex")}.json`
}

export function readInboundRecord<T>(filePath: string): T | null {
  try {
    return JSON.parse(fs.readFileSync(filePath, "utf-8")) as T
  } catch {
    return null
  }
}

/** The recorded outcome of one inbound, or null when it has none (still pending, never seen, or past retention). */
export function readInboundOutcome(agentRoot: string, sense: string, id: string): InboundOutcomeRecord | null {
  return readInboundRecord<InboundOutcomeRecord>(path.join(inboundJournalDir(agentRoot, sense), "inbound-outcomes", inboundRecordFileName(id)))
}
