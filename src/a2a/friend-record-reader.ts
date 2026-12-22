import * as fs from "node:fs"
import * as path from "node:path"
import type { FriendRecord } from "@ouro.bot/friends"
import { emitNervesEvent } from "../nerves/runtime"

/** What the grant commands need from the friend records. */
export interface FriendRecordReader {
  get(id: string): Promise<FriendRecord | null>
  listAll?(): Promise<FriendRecord[]>
}

/**
 * Reads an agent's friend records without opening its friend store. The grant commands run as root over records the agent's own
 * user owns, and the store refuses a folder its caller does not own; they only read, so they need none of the store's locking.
 * A file that isn't a record is left out, as the store does.
 */
export function friendRecordReader(agentRoot: string): Required<FriendRecordReader> {
  const dir = path.join(agentRoot, "friends")
  const listAll = async (): Promise<FriendRecord[]> => {
    const files = fs.existsSync(dir) ? fs.readdirSync(dir).filter((file) => file.endsWith(".json")) : []
    const records = files.flatMap((file) => {
      const raw = fs.readFileSync(path.join(dir, file), "utf8")
      try {
        const record = JSON.parse(raw) as FriendRecord | null
        return record && typeof record.id === "string" && Array.isArray(record.externalIds) ? [record] : []
      } catch {
        return []
      }
    })
    emitNervesEvent({ component: "senses", event: "senses.a2a_friend_records_read", message: "read friend records for an operator command", meta: { files: files.length, records: records.length } })
    return records
  }
  return { listAll, get: async (id) => (await listAll()).find((record) => record.id === id) ?? null }
}
