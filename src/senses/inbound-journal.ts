import * as fs from "node:fs"
import * as fsp from "node:fs/promises"
import * as path from "node:path"
import { writeJsonAtomic, writeJsonAtomicSync } from "../heart/atomic-file"
import { inboundJournalDir, inboundRecordFileName, readInboundRecord as readJson } from "../heart/session-path"
import { emitNervesEvent } from "../nerves/runtime"
import type { TurnSpoke } from "./turn-attempts"

export { readInboundOutcome } from "../heart/session-path"

/**
 * The shared inbound rule every sense follows (the rule iMessage got on 2026-11-22): an inbound message is
 * written here before its turn runs, and leaves only when its one outcome is recorded. A process that dies
 * mid-turn leaves it pending, and the next process replays it or records why it can't. Each sense keeps a
 * thin adapter that decides what "replay" means for its transport.
 */

/** How many turns a sense starts for one inbound before it records a failure instead of trying again. */
export const MAX_INBOUND_ATTEMPTS = 3

/** How long an inbound's recorded outcome is kept, so a late copy of it is not taken for a new message. */
export const INBOUND_OUTCOME_RETENTION_MS = 30 * 24 * 60 * 60_000

/**
 * answered: the reply reached the transport. silent: the agent chose to say nothing. failed: a visible failure
 * was recorded instead of a reply. canceled: the sender withdrew the message.
 */
export type InboundOutcome = "answered" | "silent" | "failed" | "canceled"

export interface PendingInbound<T> {
  id: string
  sense: string
  receivedAt: string
  /** Breaks ties between inbounds this process recorded in the same millisecond, so they replay in arrival order. */
  sequence?: number
  /** Turns started for this inbound, across processes. */
  attempts: number
  /** A turn got its place in the queue and began, so what it does may have happened. Absent while it only waited. */
  started?: boolean
  /** Part of a reply may already have reached the person, so a replay must not say it again. */
  spoke: boolean
  /** What went out and when, for each send noted with `markSpoke`. */
  spokeRecords?: TurnSpoke[]
  payload: T
}

export interface InboundOutcomeRecord {
  id: string
  sense: string
  receivedAt: string
  settledAt: string
  outcome: InboundOutcome
  attempts: number
  detail?: string
  /** Keep the receipt while it is the chat's only evidence of the answer. */
  sessionPending?: true
  /** The transport confirmed sending this failure to the sender, not merely recording it. */
  failureNotified?: true
  /** The sender subsequently withdrew this settled request. */
  withdrawn?: true
  /** A previously lost answer was subsequently sent in an authorized task read. */
  answerRetrieved?: true
}

export interface InboundJournal<T> {
  /**
   * Record an inbound before its turn runs. A copy of one still pending returns the first record; a copy of one
   * that already has an outcome returns null, so it is not run again.
   */
  record(id: string, payload: T): PendingInbound<T> | null
  get(id: string): PendingInbound<T> | null
  /** Count a turn starting for this inbound and return the new count (0 when it is not pending). */
  beginAttempt(id: string): number
  /** Give back the attempt of a turn that a clean shutdown stopped: it did not fail, so it should not use up the inbound. */
  refundAttempt(id: string): void
  /** Note that a turn for this inbound began, rather than only waiting its place. */
  markStarted(id: string): void
  /** Note that part of the reply may have reached the person, and what it was when the sense knows. */
  markSpoke(id: string, spoke?: TurnSpoke): void
  /**
   * Async `markSpoke`: flushes the note without blocking the event loop, serialized per inbound so concurrent notes
   * preserve every send, keep concurrent sync updates, and cannot leave a pending copy behind after `settle`.
   */
  markSpokeAsync(id: string, spoke?: TurnSpoke): Promise<void>
  /** Resolves once every `markSpokeAsync` write started so far has landed or failed, so a shutdown can sweep after them. Never rejects. */
  flush(): Promise<void>
  /** The inbound's recorded outcome, or null when it has none (still pending, never seen, or past retention). */
  outcome(id: string): InboundOutcomeRecord | null
  /** Record the inbound's one outcome. False when it was not pending (never recorded, or already settled). */
  settle(id: string, outcome: InboundOutcome, detail?: string, sessionPending?: boolean): boolean
  recordedInSession(id: string): void
  /** Keep a confirmed failure notice until its saved chat has recorded it. */
  markFailureNotified(id: string, sessionPending?: boolean, fallback?: InboundOutcomeRecord): boolean
  markWithdrawn(id: string, sessionPending?: boolean, fallback?: InboundOutcomeRecord): boolean
  markAnswerRetrieved(id: string, sessionPending?: boolean, fallback?: InboundOutcomeRecord): boolean
  /** Pending inbounds, oldest first. */
  pending(): Array<PendingInbound<T>>
  /** How long the oldest pending inbound has waited, or null when none is pending. */
  oldestPendingAgeMs(): number | null
}

export interface InboundJournalOptions {
  now?: () => number
  /** The folder to keep the journal in, for a sense whose state lives outside `<agentRoot>/state/senses/<sense>`. */
  dir?: string
}

/** Counts inbounds recorded by this process; see PendingInbound.sequence. */
let recordSequence = 0

function listJson(dir: string): string[] {
  try {
    return fs.readdirSync(dir).filter((name) => name.endsWith(".json")).map((name) => path.join(dir, name))
  } catch {
    return []
  }
}

export function openInboundJournal<T>(agentRoot: string, sense: string, options: InboundJournalOptions = {}): InboundJournal<T> {
  const now = options.now ?? Date.now
  const dir = options.dir ?? inboundJournalDir(agentRoot, sense)
  const pendingDir = path.join(dir, "pending-inbound")
  const outcomesDir = path.join(dir, "inbound-outcomes")
  fs.mkdirSync(pendingDir, { recursive: true })
  fs.mkdirSync(outcomesDir, { recursive: true })

  const cutoff = now() - INBOUND_OUTCOME_RETENTION_MS
  for (const file of listJson(outcomesDir)) {
    const outcome = readJson<InboundOutcomeRecord>(file)
    if (!outcome || (!outcome.sessionPending && Date.parse(outcome.settledAt) < cutoff)) fs.rmSync(file, { force: true })
  }

  const pendingPath = (id: string): string => path.join(pendingDir, inboundRecordFileName(id))
  const outcomePath = (id: string): string => path.join(outcomesDir, inboundRecordFileName(id))
  const get = (id: string): PendingInbound<T> | null => {
    if (fs.existsSync(outcomePath(id))) return null
    return readJson<PendingInbound<T>>(pendingPath(id))
  }
  const pendingWrites = new Map<string, Promise<void>>()
  const syncOverlays = new Map<string, Array<(entry: PendingInbound<T>) => PendingInbound<T>>>()
  const update = (id: string, change: (entry: PendingInbound<T>) => PendingInbound<T>): PendingInbound<T> | null => {
    const entry = get(id)
    if (!entry) return null
    const next = change(entry)
    writeJsonAtomicSync(pendingPath(id), next)
    const overlay = syncOverlays.get(id)
    if (overlay) overlay.push(change)
    return next
  }

  const pending = (): Array<PendingInbound<T>> => {
    const entries: Array<PendingInbound<T>> = []
    for (const file of listJson(pendingDir)) {
      const entry = readJson<PendingInbound<T>>(file)
      if (!entry || typeof entry.id !== "string") continue
      // Settled just before a crash: the outcome stands and the leftover pending copy goes.
      if (fs.existsSync(outcomePath(entry.id))) {
        fs.rmSync(file, { force: true })
        continue
      }
      entries.push(entry)
    }
    const sequenceOf = (entry: PendingInbound<T>): number => entry.sequence ?? 0
    return entries.sort((a, b) => a.receivedAt.localeCompare(b.receivedAt) || sequenceOf(a) - sequenceOf(b))
  }

  return {
    record(id, payload) {
      const existing = get(id)
      if (existing) return existing
      const settled = readJson<InboundOutcomeRecord>(outcomePath(id))
      if (settled) {
        emitNervesEvent({ component: "senses", event: "senses.inbound_duplicate", message: "an inbound that already has an outcome arrived again; it is not run again", meta: { sense, id, outcome: settled.outcome } })
        return null
      }
      recordSequence += 1
      const entry: PendingInbound<T> = { id, sense, receivedAt: new Date(now()).toISOString(), sequence: recordSequence, attempts: 0, spoke: false, payload }
      writeJsonAtomicSync(pendingPath(id), entry)
      emitNervesEvent({ component: "senses", event: "senses.inbound_recorded", message: "recorded an inbound before its turn", meta: { sense, id } })
      return entry
    },
    get,
    outcome(id) {
      return readJson<InboundOutcomeRecord>(outcomePath(id))
    },
    beginAttempt(id) {
      return update(id, (entry) => ({ ...entry, attempts: entry.attempts + 1 }))?.attempts ?? 0
    },
    refundAttempt(id) {
      update(id, (entry) => ({ ...entry, attempts: Math.max(0, entry.attempts - 1) }))
    },
    markStarted(id) {
      update(id, (entry) => ({ ...entry, started: true }))
    },
    markSpoke(id, spoke) {
      update(id, (entry) => ({ ...entry, spoke: true, ...(spoke ? { spokeRecords: [...(entry.spokeRecords ?? []), spoke] } : {}) }))
    },
    markSpokeAsync(id, spoke) {
      const previous = pendingWrites.get(id) ?? Promise.resolve()
      const run = previous.then(async () => {
        const entry = get(id)
        if (!entry) return
        let next: PendingInbound<T> = {
          ...entry,
          spoke: true,
          ...(spoke ? { spokeRecords: [...(entry.spokeRecords ?? []), spoke] } : {}),
        }
        for (;;) {
          const overlay: Array<(current: PendingInbound<T>) => PendingInbound<T>> = []
          syncOverlays.set(id, overlay)
          try {
            await writeJsonAtomic(pendingPath(id), next)
          } finally {
            syncOverlays.delete(id)
          }
          // `settle` ran while we were writing: the outcome stands, so remove the pending copy just renamed into place.
          if (fs.existsSync(outcomePath(id))) {
            await fsp.rm(pendingPath(id), { force: true })
            return
          }
          if (overlay.length === 0) return
          for (const change of overlay) next = change(next)
        }
      })
      const tail = run.catch(() => undefined)
      pendingWrites.set(id, tail)
      void tail.finally(() => {
        if (pendingWrites.get(id) === tail) pendingWrites.delete(id)
      })
      return run
    },
    async flush() {
      await Promise.all([...pendingWrites.values()])
    },
    recordedInSession(id) {
      const record = readJson<InboundOutcomeRecord>(outcomePath(id))
      if (!record?.sessionPending) throw new Error("missing pending session receipt")
      delete record.sessionPending
      writeJsonAtomicSync(outcomePath(id), record)
    },
    markFailureNotified(id, sessionPending, fallback) {
      const record = readJson<InboundOutcomeRecord>(outcomePath(id)) ?? (fallback?.id === id && fallback.sense === sense ? fallback : undefined)
      if (record?.outcome !== "failed") return false
      writeJsonAtomicSync(outcomePath(id), { ...record, failureNotified: true, ...(sessionPending ? { sessionPending: true } : {}) })
      return true
    },
    markWithdrawn(id, sessionPending, fallback) {
      const record = readJson<InboundOutcomeRecord>(outcomePath(id)) ?? (fallback?.id === id && fallback.sense === sense ? fallback : undefined)
      if (!record) return false
      writeJsonAtomicSync(outcomePath(id), { ...record, withdrawn: true, ...(sessionPending ? { sessionPending: true } : {}) })
      return true
    },
    markAnswerRetrieved(id, sessionPending, fallback) {
      const record = readJson<InboundOutcomeRecord>(outcomePath(id)) ?? (fallback?.id === id && fallback.sense === sense ? fallback : undefined)
      if (!record) return false
      writeJsonAtomicSync(outcomePath(id), { ...record, answerRetrieved: true, ...(sessionPending ? { sessionPending: true } : {}) })
      return true
    },
    settle(id, outcome, detail, sessionPending) {
      const entry = get(id)
      if (!entry) return false
      const record: InboundOutcomeRecord = {
        id,
        sense,
        receivedAt: entry.receivedAt,
        settledAt: new Date(now()).toISOString(),
        outcome,
        attempts: entry.attempts,
        ...(detail ? { detail } : {}),
        ...(sessionPending ? { sessionPending: true } : {}),
      }
      // The outcome file is the record; the pending copy is removed only after it has landed.
      writeJsonAtomicSync(outcomePath(id), record)
      fs.rmSync(pendingPath(id), { force: true })
      emitNervesEvent({
        level: outcome === "failed" ? "error" : "info",
        component: "senses",
        event: "senses.inbound_settled",
        message: outcome === "failed" ? "recorded a visible failure for an inbound" : "recorded an inbound's outcome",
        meta: { sense, id, outcome, attempts: entry.attempts, ...(detail ? { detail } : {}) },
      })
      return true
    },
    pending,
    oldestPendingAgeMs() {
      const oldest = pending()[0]
      return oldest ? Math.max(0, now() - Date.parse(oldest.receivedAt)) : null
    },
  }
}
