import { mkdirSync } from "node:fs"
import { join } from "node:path"
import { emitNervesEvent } from "../nerves/runtime"
import type { ProviderErrorClassification } from "./core"
import type { AgentConfig, AgentProvider } from "./identity"
import type { ProviderLane } from "./provider-lanes"
import { openDatabase, type SqliteDatabase } from "./sqlite"

/**
 * Automatic provider fallback within one turn (Ari, 2026-11-15: "never let human be bottleneck for anything ever").
 *
 * An agent opts in with `providerFallback` in agent.json. Its chain for a lane is that lane's own model, then the other
 * lane's, then each `providerFallback` entry in order. When a provider call fails with an error the agent cannot fix
 * (credit, auth, a throttle, an outage or the network, after the usual retries), the entry is benched for a while and
 * the same turn carries on with the next entry. It is never silent: every switch, cooldown and served turn is a nerves
 * event, and the owner hears once when a backup takes over.
 */
export interface ProviderChainEntry {
  provider: AgentProvider
  model: string
}

const FALLBACK_CLASSIFICATIONS: ReadonlySet<ProviderErrorClassification> = new Set([
  "auth-failure",
  "usage-limit",
  "rate-limit",
  "server-error",
  "network-error",
])

const MINUTE_MS = 60_000
const HOUR_MS = 60 * MINUTE_MS
const NOTICE_INTERVAL_MS = 24 * HOUR_MS

const REASON_TEXT: Record<ProviderErrorClassification, string> = {
  "auth-failure": "rejecting its key",
  "usage-limit": "out of credit or over its usage limit",
  "rate-limit": "rate limited",
  "server-error": "having an outage",
  "network-error": "unreachable",
  "unknown": "failing",
}

const PROVIDER_NAMES: Partial<Record<AgentProvider, string>> = {
  anthropic: "Claude",
  minimax: "MiniMax",
}

interface Cooldown {
  scope: string
  classification: ProviderErrorClassification
  until: number
}

// Each operation sees the same bundle state as the daemon, other senses and one-off runs.
// Never keep a database handle across a provider call or an owner notification.
function withFallbackState<T>(agentRoot: string, run: (db: SqliteDatabase) => T): T | undefined {
  try {
    const dir = join(agentRoot, "state")
    mkdirSync(dir, { recursive: true, mode: 0o700 })
    const db = openDatabase(join(dir, "provider-fallback.sqlite"))
    try {
      db.exec(`
        CREATE TABLE IF NOT EXISTS cooldowns (
          scope TEXT PRIMARY KEY, classification TEXT NOT NULL, failed_at INTEGER NOT NULL, until INTEGER NOT NULL,
          announced_at INTEGER
        );
        CREATE TABLE IF NOT EXISTS notices (
          kind TEXT PRIMARY KEY, sent_at INTEGER NOT NULL
        );
      `)
      return run(db)
    } finally {
      db.close()
    }
  } catch (error) {
    emitNervesEvent({
      level: "error",
      component: "engine",
      event: "engine.provider_fallback_state_error",
      message: "cannot share provider fallback state; continuing the turn without sending an unclaimed notice",
      meta: { agentRoot, error: String(error) },
    })
    return undefined
  }
}

type NoticeKind = "backup" | "chain"

// Only the winner of this conditional write sends, even to transports that
// don't deduplicate IDs. A backup must still belong to an unrecovered failure.
function claimNotice(db: SqliteDatabase, kind: NoticeKind, scope: string | null, now: number): boolean {
  return db.transaction(() => {
    const claim = db.prepare(`
      INSERT INTO notices (kind, sent_at)
      SELECT @kind, @now WHERE @scope IS NULL OR EXISTS (
        SELECT 1 FROM cooldowns WHERE scope = @scope AND announced_at IS NULL AND failed_at <= @now
      )
      ON CONFLICT (kind) DO UPDATE SET sent_at = @now WHERE sent_at <= @cutoff
    `).run({ kind, scope, now, cutoff: now - NOTICE_INTERVAL_MS })
    if (!claim.changes) return false
    if (scope) db.prepare("UPDATE cooldowns SET announced_at = ? WHERE scope = ?").run(now, scope)
    return true
  })()
}

export type ProviderFallbackOwnerNotifier = (agentRoot: string, agentName: string, notice: { noticeId: string; text: string }) => void | Promise<void>

let ownerNotifier: ProviderFallbackOwnerNotifier | null = null

/** Replace how the owner is told a backup took over. Null restores the shared owner notice path. */
export function setProviderFallbackOwnerNotifier(notifier: ProviderFallbackOwnerNotifier | null): void {
  ownerNotifier = notifier
}

function sameEntry(a: ProviderChainEntry, b: ProviderChainEntry): boolean {
  return a.provider === b.provider && a.model === b.model
}

export function providerFallbackChain(
  config: Pick<AgentConfig, "humanFacing" | "agentFacing" | "providerFallback">,
  lane: ProviderLane,
): ProviderChainEntry[] {
  const fallbacks = config.providerFallback ?? []
  if (fallbacks.length === 0) return []
  const own = lane === "outward" ? config.humanFacing : config.agentFacing
  const other = lane === "outward" ? config.agentFacing : config.humanFacing
  const chain: ProviderChainEntry[] = []
  for (const entry of [own, other, ...fallbacks]) {
    const candidate = { provider: entry.provider, model: entry.model }
    if (!chain.some((existing) => sameEntry(existing, candidate))) chain.push(candidate)
  }
  return chain
}

export function fallsBackOn(classification: ProviderErrorClassification): boolean {
  return FALLBACK_CLASSIFICATIONS.has(classification)
}

function retryAfterSeconds(error: Error): number | null {
  const headers = (error as { headers?: unknown }).headers
  if (!headers) return null
  const raw = typeof (headers as Headers).get === "function"
    ? (headers as Headers).get("retry-after")
    : (headers as Record<string, string>)["retry-after"]
  const seconds = Number(raw)
  return raw && Number.isFinite(seconds) && seconds > 0 ? seconds : null
}

/**
 * Until when a failed entry is skipped: Retry-After when the provider gives one; an hour for spent credit or a rejected
 * key, so a dead entry costs one probe an hour rather than one a turn and comes back by itself after a top-up, a new
 * billing cycle or a re-stored key; five minutes for a throttle, an outage or the network.
 */
export function providerCooldownUntil(classification: ProviderErrorClassification, error: Error, now: number): number {
  const retryAfter = retryAfterSeconds(error)
  if (retryAfter !== null) return now + retryAfter * 1000
  if (classification === "usage-limit" || classification === "auth-failure") return now + HOUR_MS
  return now + 5 * MINUTE_MS
}

function providerKey(entry: ProviderChainEntry): string {
  return entry.provider
}

function modelKey(entry: ProviderChainEntry): string {
  return `${entry.provider}/${entry.model}`
}

/** Credit and keys belong to the provider account, so those bench every model on it; throttles and outages bench one model. */
export function coolDownProviderEntry(agentRoot: string, entry: ProviderChainEntry, classification: ProviderErrorClassification, error: Error, now: number = Date.now()): void {
  const until = providerCooldownUntil(classification, error, now)
  const scope = classification === "usage-limit" || classification === "auth-failure" ? "provider" : "model"
  const key = scope === "provider" ? providerKey(entry) : modelKey(entry)
  const bench = { key, classification, now, until }
  const recorded = withFallbackState(agentRoot, (db) => db.prepare<typeof bench, { until: number }>(`
    INSERT INTO cooldowns (scope, classification, failed_at, until) VALUES (@key, @classification, @now, @until)
    ON CONFLICT (scope) DO UPDATE SET classification = excluded.classification,
      failed_at = excluded.failed_at, until = MAX(until, excluded.until)
    WHERE excluded.failed_at >= failed_at
    RETURNING until
  `).get(bench))
  if (!recorded) return
  emitNervesEvent({
    level: "warn",
    component: "engine",
    event: "engine.provider_cooldown",
    message: "provider entry benched after an error the agent cannot fix",
    meta: { provider: entry.provider, model: entry.model, classification, scope, until: new Date(recorded.until).toISOString() },
  })
}

function lastFailure(db: SqliteDatabase, entry: ProviderChainEntry, now: number): Cooldown | undefined {
  const keys = { provider: providerKey(entry), model: modelKey(entry), now }
  return db.prepare<typeof keys, Cooldown>(`
    SELECT scope, classification, until FROM cooldowns WHERE scope IN (@provider, @model)
    ORDER BY until > @now DESC, scope = @provider DESC LIMIT 1
  `).get(keys)
}

function activeCooldown(db: SqliteDatabase, entry: ProviderChainEntry, now: number): Cooldown | undefined {
  const failure = lastFailure(db, entry, now)
  return failure && failure.until > now ? failure : undefined
}

/** Credit and keys wait on a person; a throttle, an outage or the network passes by itself. */
export function waitsOnAPerson(classification: ProviderErrorClassification): boolean {
  return classification === "usage-limit" || classification === "auth-failure"
}

/** Whether an entry is benched for something that passes by itself, so asking again soon may work. */
export function chainMayRecoverSoon(agentRoot: string, chain: readonly ProviderChainEntry[], now: number = Date.now()): boolean {
  return withFallbackState(agentRoot, (db) => chain.some((entry) => {
    const cooldown = activeCooldown(db, entry, now)
    return cooldown !== undefined && !waitsOnAPerson(cooldown.classification)
  })) ?? true
}

/** The entry a turn starts on: the first one not cooling down, else the primary (a probe beats giving up). */
export function firstReadyChainIndex(agentRoot: string, chain: readonly ProviderChainEntry[], now: number = Date.now()): number {
  return nextReadyChainIndex(agentRoot, chain, -1, now) ?? 0
}

export function nextReadyChainIndex(agentRoot: string, chain: readonly ProviderChainEntry[], after: number, now: number = Date.now()): number | null {
  if (after + 1 >= chain.length) return null
  const index = withFallbackState(agentRoot, (db) =>
    chain.findIndex((entry, i) => i > after && !activeCooldown(db, entry, now)))
  return index === -1 ? null : index ?? after + 1
}

function providerName(provider: AgentProvider): string {
  return PROVIDER_NAMES[provider] ?? provider
}

function entryLabel(entry: ProviderChainEntry): string {
  return entry.model ? `${providerName(entry.provider)} (${entry.model})` : providerName(entry.provider)
}

/** What is known about the way back. Credit and keys may never come back, so nobody is told that they will. */
const WAY_BACK: Partial<Record<ProviderErrorClassification, (name: string) => string>> = {
  "usage-limit": (name) => `I can't see whether ${name} will get more credit. I try it again about once an hour and go back to it if it answers; until then I stay on the backup.`,
  "auth-failure": (name) => `It stays that way until ${name} accepts the key again or gets a new one. I try it again about once an hour, and until then I stay on the backup.`,
}

function backupNoticeText(primary: ProviderChainEntry, backup: ProviderChainEntry, cooldown: Cooldown | undefined): string {
  const name = providerName(primary.provider)
  const reason = cooldown ? `is ${REASON_TEXT[cooldown.classification]}` : "hit a provider problem"
  const wayBack = (cooldown && WAY_BACK[cooldown.classification]?.(name)) ?? "Nothing for you to do: I'll move back by myself once it recovers."
  return `${name} ${reason}, so I'm answering on ${entryLabel(backup)} as a backup. ${wayBack}`
}

async function notifyOwner(agentRoot: string, agentName: string, kind: NoticeKind, now: number, text: string): Promise<void> {
  const prefix = kind === "backup" ? "provider-fallback" : "provider-chain-failed"
  const notice = { noticeId: `${prefix}:${agentName}:${now}`, text }
  try {
    const send = ownerNotifier ?? (await import("./sync")).tellOwner
    if (await send(agentRoot, agentName, notice) !== false) return
  } catch (error) {
    emitNervesEvent({
      level: "warn", component: "engine", event: "engine.provider_notice_failed",
      message: "could not deliver provider notice", meta: { agentName, kind, error: String(error) },
    })
  }
  // A rejected send that wasn't queued must not silence the owner indefinitely.
  withFallbackState(agentRoot, (db) => db.transaction(() => {
    db.prepare("DELETE FROM notices WHERE kind = ? AND sent_at = ?").run(kind, now)
    if (kind === "backup") db.prepare("UPDATE cooldowns SET announced_at = NULL WHERE announced_at = ?").run(now)
  })())
}

export interface ProviderServedInput {
  agentName: string
  agentRoot: string
  lane: ProviderLane
  chain: readonly ProviderChainEntry[]
  index: number
  now?: number
}

/** Record which entry served a turn; tell the owner once when a backup takes over, at most once a day. */
export function noteProviderServed(input: ProviderServedInput): void | Promise<void> {
  const now = input.now ?? Date.now()
  const served = input.chain[input.index]
  const primary = input.chain[0]
  const fallback = input.index > 0
  emitNervesEvent({
    component: "engine",
    event: "engine.provider_served",
    message: "provider served the turn",
    meta: { provider: served.provider, model: served.model, lane: input.lane, fallback, primaryProvider: primary.provider, primaryModel: primary.model },
  })
  if (input.chain.length === 1) return
  if (!fallback) {
    const recovered = withFallbackState(input.agentRoot, (db) => {
      const keys = { provider: providerKey(served), model: modelKey(served), now }
      // An earlier answer can finish its turn after another process has benched the primary.
      return db.prepare<typeof keys, { announced_at: number | null }>(`
        DELETE FROM cooldowns WHERE scope IN (@provider, @model) AND failed_at <= @now
        RETURNING announced_at
      `).all(keys)
    })
    for (const episode of recovered ?? []) {
      if (episode.announced_at === null) continue
      emitNervesEvent({
        component: "engine",
        event: "engine.provider_fallback_recovered",
        message: "primary provider is serving again",
        meta: { agentName: input.agentName, provider: served.provider, model: served.model, lane: input.lane, backupSince: new Date(episode.announced_at).toISOString() },
      })
    }
    return
  }
  const text = withFallbackState(input.agentRoot, (db) => {
    const failure = lastFailure(db, primary, now)
    if (!failure || !claimNotice(db, "backup", failure.scope, now)) return
    return backupNoticeText(primary, served, failure.until > now ? failure : undefined)
  })
  if (!text) return
  return notifyOwner(input.agentRoot, input.agentName, "backup", now, text)
}

/**
 * Every entry in the chain failed, so a turn got no answer. When spent credit or a refused key is part of why, waiting won't
 * fix it, so the owner is told, at most once a day. The notice needs no model.
 */
export function noteProviderChainFailed(input: Omit<ProviderServedInput, "index" | "lane">): void | Promise<void> {
  const now = input.now ?? Date.now()
  const reasons = new Map<string, ProviderErrorClassification>()
  const ownerTold = withFallbackState(input.agentRoot, (db) => {
    for (const entry of input.chain) {
      const cooldown = activeCooldown(db, entry, now)
      if (cooldown && !reasons.has(providerName(entry.provider))) reasons.set(providerName(entry.provider), cooldown.classification)
    }
    return [...reasons.values()].some((reason) => WAY_BACK[reason] !== undefined) && claimNotice(db, "chain", null, now)
  }) ?? false
  emitNervesEvent({
    level: "error",
    component: "engine",
    event: "engine.provider_chain_failed",
    message: "no provider in the chain could answer the turn",
    meta: { agentName: input.agentName, reasons: Object.fromEntries(reasons), ownerTold },
  })
  if (!ownerTold) return
  const text = `I can't answer anyone right now: ${[...reasons].map(([name, reason]) => `${name} is ${REASON_TEXT[reason]}`).join(", and ")}. I keep trying, and I answer again as soon as one of them does.`
  return notifyOwner(input.agentRoot, input.agentName, "chain", now, text)
}
