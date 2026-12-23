import { createHash, randomInt } from "node:crypto"
import * as fs from "node:fs"
import * as path from "node:path"
import { withFileLock } from "../heart/file-lock"
import { emitNervesEvent } from "../nerves/runtime"

/**
 * A peer outbox holds messages this agent has addressed to one A2A friend. A2A peers are clients with no channel back
 * to them, so the agent keeps what it has to say and the peer pulls it (`outbox/list`) and clears it (`outbox/ack`).
 * Each peer has its own directory, `state/outbox/<friendId>/<id>.json`; every call here is scoped to one friend id that
 * the server took from a verified signature, never from the request.
 */
export interface OutboxEntry {
  id: string
  kind: string
  createdAt: string
  body: string
  meta?: Record<string, unknown>
}

export interface OutboxListing {
  entries: OutboxEntry[]
  /** The id of the last entry returned, or null when nothing is left after `since`. */
  nextCursor: string | null
  more: boolean
}

export const OUTBOX_MAX_ENTRIES = 500
export const OUTBOX_MAX_BODY_CHARS = 6_000
/** How often the A2A server pushes outboxes to peers that serve a card. */
export const OUTBOX_PUSH_INTERVAL_MS = 30_000
export const OUTBOX_LIST_DEFAULT_LIMIT = 20
export const OUTBOX_LIST_MAX_LIMIT = 50
/** One listing reply is a single sealed message of at most 16,000 characters, so a listing stops filling well before that. */
export const OUTBOX_LIST_MAX_CHARS = 12_000

const FRIEND_ID = /^[A-Za-z0-9][A-Za-z0-9._-]*$/u
const ENTRY_ID = /^\d{13}-[0-9a-f]{6}$/u

interface OnceReceipt { id: string; acknowledged: boolean }

function onceReceiptFile(agentRoot: string, friendId: string, key: string): string {
  entryDir(agentRoot, friendId)
  return path.join(outboxRoot(agentRoot), ".receipts", friendId, `${createHash("sha256").update(key).digest("hex")}.json`)
}

function readOnceReceipt(file: string): OnceReceipt | null {
  try {
    const receipt = JSON.parse(fs.readFileSync(file, "utf8")) as OnceReceipt
    if (!isOutboxEntryId(receipt.id) || typeof receipt.acknowledged !== "boolean") throw new Error("invalid durable outbox receipt")
    return receipt
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
}

function writeOnceReceipt(file: string, receipt: OnceReceipt): void {
  fs.mkdirSync(path.dirname(file), { recursive: true })
  const tmp = `${file}.${process.pid}.tmp`
  fs.writeFileSync(tmp, `${JSON.stringify(receipt)}\n`, { mode: 0o600 })
  fs.renameSync(tmp, file)
}

export function isOutboxEntryId(value: unknown): value is string {
  return typeof value === "string" && ENTRY_ID.test(value)
}

function entryDir(agentRoot: string, friendId: string): string {
  if (!FRIEND_ID.test(friendId)) throw new Error("outbox friend id is invalid")
  return path.join(agentRoot, "state", "outbox", friendId)
}

export function outboxRoot(agentRoot: string): string {
  return path.join(agentRoot, "state", "outbox")
}

function readEntry(file: string): OutboxEntry | null {
  try {
    const parsed = JSON.parse(fs.readFileSync(file, "utf8")) as Partial<OutboxEntry>
    if (!isOutboxEntryId(parsed.id) || typeof parsed.kind !== "string" || typeof parsed.createdAt !== "string" || typeof parsed.body !== "string") return null
    return { id: parsed.id, kind: parsed.kind, createdAt: parsed.createdAt, body: parsed.body, ...(parsed.meta ? { meta: parsed.meta } : {}) }
  } catch {
    return null
  }
}

function sortedIds(dir: string): string[] {
  let names: string[]
  try {
    names = fs.readdirSync(dir)
  } catch {
    return []
  }
  return names.filter((name) => name.endsWith(".json") && isOutboxEntryId(name.slice(0, -5))).map((name) => name.slice(0, -5)).sort()
}

/**
 * A new entry's id: its time, then a random part. When the same millisecond already has entries, it follows the newest of
 * them, so it can't overwrite one and the ids keep the order the messages were sent in.
 */
function newEntryId(agentRoot: string, friendId: string, now: number): string {
  const time = String(Math.trunc(now)).padStart(13, "0")
  const newest = sortedIds(entryDir(agentRoot, friendId)).filter((id) => id.startsWith(`${time}-`)).at(-1)
  // The random part starts in the lower half, which leaves room above it for far more entries than an outbox holds.
  const part = newest ? parseInt(newest.slice(14), 16) + 1 : randomInt(0x800000)
  return `${time}-${part.toString(16).padStart(6, "0")}`
}

export class FileOutboxStore {
  constructor(private readonly agentRoot: string) {}

  /** Adds one entry for `friendId`. The oldest entries beyond the cap are dropped so a peer that never reads cannot fill the disk. */
  append(friendId: string, input: { kind: string; body: string; meta?: Record<string, unknown> }, now: number = Date.now()): OutboxEntry {
    return this.persistEntry(friendId, input, newEntryId(this.agentRoot, friendId, now), now)
  }

  private persistEntry(friendId: string, input: { kind: string; body: string; meta?: Record<string, unknown> }, id: string, now: number): OutboxEntry {
    const dir = entryDir(this.agentRoot, friendId)
    fs.mkdirSync(dir, { recursive: true })
    const entry: OutboxEntry = {
      id,
      kind: input.kind,
      createdAt: new Date(now).toISOString(),
      body: input.body.slice(0, OUTBOX_MAX_BODY_CHARS),
      ...(input.meta ? { meta: input.meta } : {}),
    }
    const file = path.join(dir, `${id}.json`)
    const tmp = `${file}.${process.pid}.tmp`
    fs.writeFileSync(tmp, `${JSON.stringify(entry, null, 2)}\n`, { mode: 0o600 })
    fs.renameSync(tmp, file)
    const ids = sortedIds(dir)
    const evicted = ids.slice(0, Math.max(0, ids.length - OUTBOX_MAX_ENTRIES))
    for (const stale of evicted) fs.rmSync(path.join(dir, `${stale}.json`), { force: true })
    if (evicted.length > 0) {
      emitNervesEvent({
        level: "warn",
        component: "senses",
        event: "senses.a2a_outbox_evicted",
        message: "a peer outbox is full, so its oldest unread entries were dropped",
        meta: { friendId, evicted: evicted.length, oldestDropped: evicted[0], cap: OUTBOX_MAX_ENTRIES },
      })
    }
    emitNervesEvent({
      component: "senses",
      event: "senses.a2a_outbox_appended",
      message: "queued a message in a peer outbox",
      meta: { friendId, entryId: id, kind: input.kind },
    })
    return entry
  }

  /** Like `append`, but a second call with the same `dedupeKey` while the first entry is still unacked returns that entry, so a retried delivery cannot double-post. */
  async appendOnce(friendId: string, dedupeKey: string, input: { kind: string; body: string; meta?: Record<string, unknown>; durable?: true }, now: number = Date.now()): Promise<OutboxEntry> {
    const dir = entryDir(this.agentRoot, friendId)
    // The check and the append happen under one cross-process lock, so two senses retrying the same delivery cannot both miss it.
    return withFileLock(path.join(this.agentRoot, "state", "outbox", ".locks"), `once-${friendId}`, () => {
      if (input.durable) {
        const file = onceReceiptFile(this.agentRoot, friendId, dedupeKey)
        let receipt = readOnceReceipt(file)
        if (!receipt) {
          receipt = { id: newEntryId(this.agentRoot, friendId, now), acknowledged: false }
          writeOnceReceipt(file, receipt)
        }
        const entry = readEntry(path.join(dir, `${receipt.id}.json`))
        if (entry) return entry
        // Ack persists its receipt before deletion; re-read after checking the entry to close that race.
        const current = readOnceReceipt(file)
        if (!current) throw new Error("durable outbox receipt disappeared")
        if (current.acknowledged) return {
          id: receipt.id, kind: input.kind, createdAt: new Date(Number(receipt.id.slice(0, 13))).toISOString(),
          body: input.body.slice(0, OUTBOX_MAX_BODY_CHARS), meta: { ...input.meta, dedupeKey, durableOnce: true },
        }
        return this.persistEntry(friendId, { ...input, meta: { ...input.meta, dedupeKey, durableOnce: true } }, receipt.id, Number(receipt.id.slice(0, 13)))
      }
      for (const id of sortedIds(dir)) {
        const entry = readEntry(path.join(dir, `${id}.json`))
        if (entry?.meta?.dedupeKey === dedupeKey) return entry
      }
      return this.append(friendId, { ...input, meta: { ...input.meta, dedupeKey } }, now)
    })
  }

  /** A producer removes its minimal durable receipt only when it will never retry that logical delivery again. */
  forgetOnce(friendId: string, dedupeKey: string): void {
    fs.rmSync(onceReceiptFile(this.agentRoot, friendId, dedupeKey), { force: true })
  }

  /** Entries after `since` (exclusive), oldest first, within the count and size limits. */
  list(friendId: string, options: { since?: string; limit?: number } = {}): OutboxListing {
    const dir = entryDir(this.agentRoot, friendId)
    const limit = Math.min(Math.max(1, Math.floor(options.limit ?? OUTBOX_LIST_DEFAULT_LIMIT)), OUTBOX_LIST_MAX_LIMIT)
    const since = options.since ?? ""
    const ids = sortedIds(dir).filter((id) => id > since)
    const entries: OutboxEntry[] = []
    let chars = 0
    let more = false
    for (const id of ids) {
      const entry = readEntry(path.join(dir, `${id}.json`))
      if (!entry) continue
      const size = JSON.stringify(entry).length
      if (entries.length >= limit || (entries.length > 0 && chars + size > OUTBOX_LIST_MAX_CHARS)) { more = true; break }
      entries.push(entry)
      chars += size
    }
    return { entries, nextCursor: entries.length > 0 ? entries[entries.length - 1]!.id : null, more }
  }

  /** Removes the named entries from this friend's outbox only; ids that are malformed or not there come back as unknown. */
  ack(friendId: string, ids: string[]): { acked: string[]; unknown: string[] } {
    const dir = entryDir(this.agentRoot, friendId)
    const acked: string[] = []
    const unknown: string[] = []
    for (const id of ids) {
      const file = isOutboxEntryId(id) ? path.join(dir, `${id}.json`) : null
      if (file && fs.existsSync(file)) {
        const entry = readEntry(file)
        if (entry?.meta?.durableOnce === true) {
          const key = entry.meta.dedupeKey
          if (typeof key !== "string") throw new Error("durable outbox entry has no dedupe key")
          writeOnceReceipt(onceReceiptFile(this.agentRoot, friendId, key), { id, acknowledged: true })
        }
        fs.rmSync(file, { force: true })
        acked.push(id)
      } else {
        unknown.push(id)
      }
    }
    if (acked.length > 0) {
      emitNervesEvent({
        component: "senses",
        event: "senses.a2a_outbox_acked",
        message: "a peer cleared entries from its outbox",
        meta: { friendId, count: acked.length },
      })
    }
    return { acked, unknown }
  }
}
