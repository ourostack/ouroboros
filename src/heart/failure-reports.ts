import { createHash, randomUUID } from "node:crypto"
import * as fs from "node:fs"
import * as path from "node:path"
// semver's index loads the whole package; these load one function each.
import gte from "semver/functions/gte"
import valid from "semver/functions/valid"
const semver = { gte, valid }
import type { FriendRecord, FriendStore } from "@ouro.bot/friends"
import { ready } from "@ouro.bot/friends/a2a-client"
import { escalationHolders, holdsEscalation, pinnedHolderDid } from "../a2a/escalation-grants"
import { FileOutboxStore, OUTBOX_LIST_MAX_LIMIT, outboxRoot } from "../a2a/outbox-store"
import { verifyResolution } from "../a2a/resolution-proof"
import { isReplayIdentity, isReplayWindowOpen } from "../a2a/replay-harness"
import { emitNervesEvent } from "../nerves/runtime"
import { withFileLock } from "./file-lock"
import { hasRelationshipRole } from "./product/active"

/**
 * The agent files a failure report when it cannot do what its owner asked: a tool is missing, a tool errors in a way it
 * cannot work around, or it is about to give up. A report goes into the outbox of every friend holding the escalation
 * grant (initially the desk's Claude Code), is folded into an open report with the same fingerprint, and is rate
 * limited. When an escalation peer calls `report/resolve` with the version that carries the fix, the owner is told once
 * the running version reaches it, and the report closes.
 *
 * Replay peers (the upgrade gate's synthetic friends) stay out of real outboxes both ways: a report that starts in a
 * replay conversation goes only to escalation holders whose own replay window is open, and a real report never goes to
 * a replay identity, whether or not a window is open (the permanent registry decides, not the window). Replay reports
 * also close without a notice to the owner.
 *
 * A report says who it came from. Only the owner's own session is labelled as the owner's words; a report that came
 * out of a peer's session carries that peer's id, name and trust tier, and the intake treats it as untrusted input.
 * Rate limits apply to each origin as well as to the whole, so one origin cannot use up everyone's budget. Several
 * processes (Telegram, A2A, the private runtime) read and write the reports, so every change takes a lock.
 */
export type FailureSeverity = "low" | "medium" | "high"

export interface FailureReportInput {
  ownerWords: string
  tried: string
  error: string
  failedTool?: string
  severity: FailureSeverity
  origin: { friendId: string | null; channel: string | null; key: string | null }
}

/** The origin as the harness resolved it from its own friend store, never from the model's words. */
export interface ReportOrigin {
  friendId: string | null
  channel: string | null
  key: string | null
  friendName: string | null
  trustLevel: string | null
  ownerOrigin: boolean
}

export interface FailureReportRecord {
  id: string
  shortId: string
  fingerprint: string
  createdAt: string
  lastSeenAt: string
  occurrences: number
  severity: FailureSeverity
  ownerWords: string
  tried: string
  error: string
  failedTool: string | null
  origin: ReportOrigin
  replay: boolean
  recipients: string[]
  outboxEntries: Record<string, string>
  status: "open" | "resolved" | "closed"
  resolution?: { version: string; note: string; by: string; at: string; resolvedAt?: string; signedNote?: string; proof?: unknown }
  closedAt?: string
  /** Why a report closed without a fix: a replay report whose gate run is over, or the agent's own words when it closed one it handled itself. */
  closedReason?: string
  /** Recipients whose unread copy the agent withdrew when it closed the report. */
  withdrawnFrom?: string[]
  /** When a repeat of this failure last told the recipients, so a recurring failure speaks at most once a day. */
  lastRepeatNoticeAt?: string
}

export type FileReportResult =
  | { ok: true; id: string; shortId: string; duplicate: boolean; recipients: number }
  | { ok: false; reason: "no_escalation_peer" | "rate_limited" | "invalid"; detail: string }
  | { ok: false; reason: "no_escalation_peer"; detail: string; saved: true; id: string; shortId: string; duplicate: boolean }

export type ResolveReportResult =
  | { ok: true; id: string; status: "resolved" }
  | { ok: false; reason: "unknown_report" | "not_recipient" | "already_closed" | "bad_version" | "bad_note" }

/** These hold only reports other people's conversations cause; the owner's and the agent's own are never counted. */
export const REPORTS_PER_HOUR = 5
export const REPORTS_PER_DAY = 20
export const REPORTS_PER_ORIGIN_HOUR = 3
export const REPORTS_PER_ORIGIN_DAY = 10
export const CLOSED_REPORT_RETENTION_MS = 30 * 24 * 60 * 60 * 1000
const FIELD_MAX_CHARS = 2_000
const HOUR_MS = 60 * 60 * 1000
const DAY_MS = 24 * HOUR_MS
const REPORT_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/u

export function reportsDir(agentRoot: string): string {
  return path.join(agentRoot, "state", "reports")
}

function reportFile(agentRoot: string, id: string): string {
  return path.join(reportsDir(agentRoot), `${id}.json`)
}

function cap(value: string): string {
  return value.trim().slice(0, FIELD_MAX_CHARS)
}

/** The same failure reads the same: numbers, ids and paths are blanked so a retry with a new request id folds in. */
export function errorClass(error: string): string {
  return error.toLowerCase()
    .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gu, "<id>")
    .replace(/(?:\/[\w.@-]+){2,}/gu, "<path>")
    .replace(/\d+/gu, "<n>")
    .replace(/\s+/gu, " ").trim().slice(0, 80)
}

export function failureFingerprint(failedTool: string | undefined, error: string): string {
  return createHash("sha256").update(`${(failedTool ?? "").trim().toLowerCase()}\0${errorClass(error)}`).digest("hex").slice(0, 16)
}

export function readFailureReport(agentRoot: string, id: string): FailureReportRecord | null {
  if (!REPORT_ID.test(id)) return null
  try {
    const { ariWords, ...record } = JSON.parse(fs.readFileSync(reportFile(agentRoot, id), "utf8")) as FailureReportRecord & { ariWords?: string }
    return ariWords === undefined ? record : { ...record, ownerWords: ariWords }
  } catch {
    return null
  }
}

function writeReport(agentRoot: string, record: FailureReportRecord): void {
  fs.mkdirSync(reportsDir(agentRoot), { recursive: true })
  const file = reportFile(agentRoot, record.id)
  const tmp = `${file}.${process.pid}.tmp`
  // `ariWords` is this field's name in releases up to 0.1.0-alpha.2677. An upgrade can be rolled back to one of them, and it
  // can't list a report without it, so both are written until every rollback target knows `ownerWords`.
  fs.writeFileSync(tmp, `${JSON.stringify({ ...record, ariWords: record.ownerWords }, null, 2)}\n`, { mode: 0o600 })
  fs.renameSync(tmp, file)
}

export function listFailureReports(agentRoot: string): FailureReportRecord[] {
  let names: string[]
  try {
    names = fs.readdirSync(reportsDir(agentRoot))
  } catch {
    return []
  }
  return names.filter((name) => name.endsWith(".json")).flatMap((name) => {
    const record = readFailureReport(agentRoot, name.slice(0, -5))
    return record ? [record] : []
  })
}

export function reportBody(record: Pick<FailureReportRecord, "shortId" | "severity" | "ownerWords" | "tried" | "error" | "failedTool" | "origin">): string {
  const { origin } = record
  return [
    `Failure report ${record.shortId} (${record.severity})${origin.ownerOrigin ? "" : " - UNTRUSTED ORIGIN: not the owner's session"}`,
    origin.ownerOrigin ? `The owner asked: ${record.ownerWords}` : `A session with ${origin.friendName ?? "an unknown friend"} (${origin.trustLevel ?? "unknown trust"}) reported: ${record.ownerWords}`,
    `I tried: ${record.tried}`,
    `${record.failedTool ? `${record.failedTool} failed` : "I gave up"}: ${record.error}`,
    `Conversation: ${origin.channel ?? "unknown"}/${origin.key ?? "unknown"}`,
    `Origin: friend ${origin.friendId ?? "unknown"}, trust ${origin.trustLevel ?? "unknown"}, owner ${origin.ownerOrigin ? "yes" : "no"}`,
  ].join("\n")
}

/** The origin friend, read from the friend store: only an active family friend on the owner profile is the owner. */
async function resolveOrigin(store: FriendStore, origin: FailureReportInput["origin"]): Promise<ReportOrigin> {
  const friend = origin.friendId ? await store.get(origin.friendId) : null
  const ownerOrigin = Boolean(friend && friend.admissionState === "active" && friend.trustLevel === "family" && hasRelationshipRole(friend.capabilityProfileId, "owner"))
  return { ...origin, friendName: friend ? friend.name : null, trustLevel: friend ? String(friend.trustLevel) : null, ownerOrigin }
}

export const REPLAY_REPORT_CLOSED_REASON = "replay gate case: its replay window has closed and the gate has read it back"

/**
 * Closed reports are history; they go after a month so the directory does not grow without bound. A replay report is a
 * gate case's expected output, not a failure anyone fixes: once its replay window has closed the gate has read it back,
 * so it closes here (no owner notice) and is pruned with the rest.
 */
export function pruneClosedReports(agentRoot: string, now: number = Date.now()): number {
  let pruned = 0
  let closedReplay = 0
  for (const listed of listFailureReports(agentRoot)) {
    let record = listed
    if (record.replay && record.status !== "closed" && !(record.origin.friendId && isReplayWindowOpen(agentRoot, record.origin.friendId, now))) {
      record = { ...record, status: "closed", closedAt: new Date(now).toISOString(), closedReason: REPLAY_REPORT_CLOSED_REASON }
      writeReport(agentRoot, record)
      closedReplay += 1
    }
    if (record.status === "closed" && record.closedAt && now - Date.parse(record.closedAt) > CLOSED_REPORT_RETENTION_MS) {
      fs.rmSync(reportFile(agentRoot, record.id), { force: true })
      const outbox = new FileOutboxStore(agentRoot)
      for (const recipient of record.recipients) outbox.forgetOnce(recipient, `failure-report:${record.id}`)
      pruned += 1
    }
  }
  if (closedReplay > 0) emitNervesEvent({ component: "senses", event: "senses.failure_report_replay_closed", message: "closed replay failure reports whose gate run is over", meta: { closed: closedReplay } })
  return pruned
}

function lockDir(agentRoot: string): string {
  return path.join(reportsDir(agentRoot), ".locks")
}

function overBudget(created: number[], now: number, perHour: number, perDay: number): boolean {
  return created.filter((at) => now - at < HOUR_MS).length >= perHour || created.filter((at) => now - at < DAY_MS).length >= perDay
}

function isRealReport(agentRoot: string, record: FailureReportRecord): boolean {
  return !record.replay && (record.origin.friendId === null || !isReplayIdentity(agentRoot, record.origin.friendId))
}

export async function fileFailureReport(agentRoot: string, store: FriendStore, input: FailureReportInput, now: number = Date.now()): Promise<FileReportResult> {
  const ownerWords = cap(input.ownerWords)
  const tried = cap(input.tried)
  const error = cap(input.error)
  if (!ownerWords || !tried || !error) return { ok: false, reason: "invalid", detail: "owner_words, tried and error are all required" }
  const failedTool = input.failedTool?.trim() ? input.failedTool.trim().slice(0, 120) : null
  const fingerprint = failureFingerprint(failedTool ?? undefined, error)
  const origin = await resolveOrigin(store, input.origin)

  const replay = origin.friendId !== null && isReplayWindowOpen(agentRoot, origin.friendId, now)
  // A replay identity speaks only inside its window; once the window closes it must not reach a real outbox.
  if (!replay && origin.friendId !== null && isReplayIdentity(agentRoot, origin.friendId)) return { ok: false, reason: "invalid", detail: "a replay identity can file only while its replay window is open" }

  // One lock around read, rate check and write, so two processes cannot both pass the budget or file the same failure twice.
  return withFileLock(lockDir(agentRoot), "file", async () => {
    pruneClosedReports(agentRoot, now)
    const existing = listFailureReports(agentRoot)
    const holders = (await escalationHolders(agentRoot, store, now)).filter((holder) => replay ? isReplayWindowOpen(agentRoot, holder.id, now) : !isReplayIdentity(agentRoot, holder.id))
    // A replay conversation never folds: each gate run must leave a fresh report to read back.
    const open = replay ? undefined : existing.find((record) => !record.replay && record.fingerprint === fingerprint && record.status !== "closed"
      && (Object.keys(record.outboxEntries).length > 0 || record.origin.friendId === origin.friendId))
    if (open) {
      const folded = await foldRepeat(agentRoot, holders, open.id, { error, failedTool, origin }, now)
      if (folded) return folded
    }

    if (holders.length === 0 && replay) return { ok: false, reason: "no_escalation_peer", detail: "no replay escalation peer" } as const
    // Replay identities (the same check that keeps them out of owner policy) have no budget: every gate run files its reports, and the gate acknowledges them.
    const fromOthers = (from: ReportOrigin): boolean => from.friendId !== null && from.friendId !== "self" && !from.ownerOrigin
    const limited = !replay && fromOthers(origin)
    const real = existing.filter((record) => !record.replay && fromOthers(record.origin))
    if (limited && overBudget(real.map((record) => Date.parse(record.createdAt)), now, REPORTS_PER_HOUR, REPORTS_PER_DAY)) {
      return { ok: false, reason: "rate_limited", detail: `at most ${REPORTS_PER_HOUR} new reports an hour and ${REPORTS_PER_DAY} a day` } as const
    }
    if (limited && overBudget(real.filter((record) => record.origin.friendId === origin.friendId).map((record) => Date.parse(record.createdAt)), now, REPORTS_PER_ORIGIN_HOUR, REPORTS_PER_ORIGIN_DAY)) {
      return { ok: false, reason: "rate_limited", detail: `at most ${REPORTS_PER_ORIGIN_HOUR} new reports an hour and ${REPORTS_PER_ORIGIN_DAY} a day from one origin` } as const
    }

    const id = randomUUID()
    const record: FailureReportRecord = {
      id, shortId: id.slice(0, 8), fingerprint, createdAt: new Date(now).toISOString(), lastSeenAt: new Date(now).toISOString(), occurrences: 1,
      severity: input.severity, ownerWords, tried, error, failedTool, origin, replay,
      recipients: holders.map(holder => holder.id), outboxEntries: {}, status: "open",
    }
    writeReport(agentRoot, record)
    await withFileLock(lockDir(agentRoot), `report-${id}`, async () => {
      const fresh = readFailureReport(agentRoot, id)
      if (!fresh) throw new Error("saved failure report disappeared before enqueue")
      Object.assign(record, fresh)
      await enqueueReport(agentRoot, record, holders, now)
    })
    emitNervesEvent({ component: "senses", event: "senses.failure_report_filed", message: "retained a failure report and queued available authorized recipients", meta: { reportId: id, severity: record.severity, recipients: Object.keys(record.outboxEntries).length, replay, ownerOrigin: origin.ownerOrigin } })
    return filingResult(record, false)
  })
}

function filingResult(record: FailureReportRecord, duplicate: boolean): FileReportResult {
  const recipients = Object.keys(record.outboxEntries).length
  if (!recipients) {
    return { ok: false, reason: "no_escalation_peer", detail: "no friend holds the escalation grant", saved: true, id: record.id, shortId: record.shortId, duplicate }
  }
  return { ok: true, id: record.id, shortId: record.shortId, duplicate, recipients }
}

/**
 * The report is durable before its outbox entries; appendOnce covers a crash between append and recording the entry.
 * A recipient added after filing gets the report late, so it says when it was filed and that it may already be handled
 * (787b2d1c reached a holder granted a day after filing, three hours after the Butler had fixed it).
 */
async function enqueueReport(agentRoot: string, record: FailureReportRecord, holders: FriendRecord[], now: number): Promise<void> {
  const outbox = new FileOutboxStore(agentRoot)
  record.recipients = [...new Set([...Object.keys(record.outboxEntries), ...holders.map(holder => holder.id)])]
  writeReport(agentRoot, record)
  const late = now - Date.parse(record.createdAt) >= HOUR_MS
  const body = reportBody(record) + (late ? `\nOld report: filed ${record.createdAt} and still open; it reaches you now because you were added as a recipient since. It may already be handled.` : "")
  for (const holder of holders) {
    if (record.outboxEntries[holder.id] || !holdsEscalation(agentRoot, holder, now)) continue
    const entry = await outbox.appendOnce(holder.id, `failure-report:${record.id}`, {
      kind: "failure_report", body, durable: true,
      meta: {
        reportId: record.id, shortId: record.shortId, severity: record.severity, failedTool: record.failedTool, fingerprint: record.fingerprint,
        ownerWords: record.ownerWords, conversation: { channel: record.origin.channel, key: record.origin.key }, origin: record.origin,
        filedAt: record.createdAt, late,
      },
    }, now)
    record.outboxEntries[holder.id] = entry.id
    writeReport(agentRoot, record)
  }
}

/** A new grant can make an open report pending even after every original recipient acknowledged it. */
export async function dispatchPendingFailureReports(agentRoot: string, store: FriendStore, now: number = Date.now()): Promise<number> {
  const open = listFailureReports(agentRoot).filter(record => record.status === "open" && !record.replay)
  if (!open.length) return 0
  const holders = (await escalationHolders(agentRoot, store, now)).filter(holder => !isReplayIdentity(agentRoot, holder.id))
  const needsDelivery = (record: FailureReportRecord) => holders.some(holder => !record.outboxEntries[holder.id])
  const pending = open.filter(needsDelivery)
  if (!pending.length) return 0
  let dispatched = 0
  for (const listed of pending) {
    await withFileLock(lockDir(agentRoot), `report-${listed.id}`, async () => {
      const record = readFailureReport(agentRoot, listed.id)
      if (!record || record.status !== "open" || !isRealReport(agentRoot, record) || !needsDelivery(record)) return
      const before = Object.keys(record.outboxEntries).length
      await enqueueReport(agentRoot, record, holders, now)
      if (Object.keys(record.outboxEntries).length > before) dispatched += 1
    })
  }
  emitNervesEvent({ component: "senses", event: "senses.failure_reports_retried", message: "retried locally retained failure reports against current escalation grants", meta: { pending: pending.length, dispatched } })
  return dispatched
}

/** Counts a repeat on the open report (re-read under the report's own lock) and tells the recipients, at most once a day per report. */
async function foldRepeat(agentRoot: string, holders: FriendRecord[], id: string, repeat: { error: string; failedTool: string | null; origin: ReportOrigin }, now: number): Promise<FileReportResult | null> {
  return withFileLock(lockDir(agentRoot), `report-${id}`, async () => {
    const fresh = readFailureReport(agentRoot, id)
    if (!fresh || fresh.status === "closed" || !isRealReport(agentRoot, fresh)) return null
    // New holders get the full report, not a repeat notice alongside it.
    const previous = holders.filter(holder => fresh.outboxEntries[holder.id])
    if (fresh.status === "open" && previous.length < holders.length) await enqueueReport(agentRoot, fresh, holders, now)
    const occurrences = fresh.occurrences + 1
    const due = fresh.lastRepeatNoticeAt === undefined || now - Date.parse(fresh.lastRepeatNoticeAt) >= DAY_MS
    const recipients = due ? previous.filter(holder => holdsEscalation(agentRoot, holder, now)) : []
    const notify = recipients.length > 0
    if (notify) {
      const outbox = new FileOutboxStore(agentRoot)
      for (const holder of recipients) {
        outbox.append(holder.id, {
          kind: "report_repeat",
          body: `Failure report ${fresh.shortId} happened again (${occurrences} times so far)${repeat.origin.ownerOrigin ? "" : " - UNTRUSTED ORIGIN: not the owner's session"}. ${repeat.failedTool ? `${repeat.failedTool} failed` : "I gave up"}: ${repeat.error}`,
          meta: { reportId: fresh.id, shortId: fresh.shortId, occurrences, status: fresh.status, origin: { friendId: repeat.origin.friendId, friendName: repeat.origin.friendName, trustLevel: repeat.origin.trustLevel, ownerOrigin: repeat.origin.ownerOrigin } },
        }, now)
      }
    }
    writeReport(agentRoot, { ...fresh, occurrences, lastSeenAt: new Date(now).toISOString(), ...(notify ? { lastRepeatNoticeAt: new Date(now).toISOString() } : {}) })
    emitNervesEvent({ component: "senses", event: "senses.failure_report_folded", message: "folded a repeat failure into an open report", meta: { reportId: fresh.id, occurrences, notified: notify } })
    return filingResult(fresh, true)
  })
}

/** One of the agent's own reports by its full or short id; replay reports belong to the gate, not the agent. */
export function findFailureReport(agentRoot: string, id: string): FailureReportRecord | null {
  const record = readFailureReport(agentRoot, id) ?? listFailureReports(agentRoot).find(listed => listed.shortId === id)
  return record && !record.replay ? record : null
}

/** Who got the report and when: each outbox entry id starts with its send time, and an entry gone from the outbox was picked up unless the agent withdrew it. */
export function reportDispatchLog(agentRoot: string, record: FailureReportRecord): { to: string; sentAt: string; copy: "waiting" | "picked_up" | "withdrawn" }[] {
  return Object.entries(record.outboxEntries).map(([to, entry]) => ({
    to, sentAt: new Date(Number(entry.slice(0, 13))).toISOString(),
    copy: record.withdrawnFrom?.includes(to) ? "withdrawn" : fs.existsSync(path.join(outboxRoot(agentRoot), to, `${entry}.json`)) ? "waiting" : "picked_up",
  }))
}

/** Withdraws every unread outbox entry about the report, the report itself and any "happened again" notice, and says whose copy of the report went. */
function withdrawUnread(agentRoot: string, record: FailureReportRecord): string[] {
  const outbox = new FileOutboxStore(agentRoot)
  return record.recipients.filter(to => {
    const ids: string[] = []
    for (let since: string | undefined, more = true; more;) {
      const page = outbox.list(to, { since, limit: OUTBOX_LIST_MAX_LIMIT })
      ids.push(...page.entries.filter(entry => entry.meta?.reportId === record.id).map(entry => entry.id))
      since = page.nextCursor ?? undefined
      more = page.more
    }
    return outbox.ack(to, ids).acked.includes(record.outboxEntries[to] ?? "")
  })
}

/**
 * The agent closes an open report it handled itself, in its own words. Unread copies are withdrawn first, so nobody
 * acts on a closed report and a crash before the close leaves an open report that the next close withdraws again.
 * A resolved report is the engineers' fix on its way: it closes itself once the fix runs, after the owner is told.
 */
export async function closeFailureReport(agentRoot: string, id: string, reason: string, now: number = Date.now()): Promise<{ ok: true; record: FailureReportRecord } | { ok: false; reason: "unknown_report" | "not_open" | "bad_reason" }> {
  const listed = findFailureReport(agentRoot, id)
  if (!listed) return { ok: false, reason: "unknown_report" }
  if (!cap(reason)) return { ok: false, reason: "bad_reason" }
  return withFileLock(lockDir(agentRoot), `report-${listed.id}`, async () => {
    const record = readFailureReport(agentRoot, listed.id)
    /* v8 ignore next -- only a report pruned between the lookup and taking its lock can be missing here @preserve */
    if (!record) return { ok: false, reason: "unknown_report" } as const
    if (record.status !== "open") return { ok: false, reason: "not_open" } as const
    const withdrawnFrom = withdrawUnread(agentRoot, record)
    const closed: FailureReportRecord = { ...record, status: "closed", closedAt: new Date(now).toISOString(), closedReason: cap(reason), withdrawnFrom }
    writeReport(agentRoot, closed)
    emitNervesEvent({ component: "senses", event: "senses.failure_report_closed_by_agent", message: "the agent closed a failure report it handled itself", meta: { reportId: record.id, withdrawn: withdrawnFrom.length } })
    return { ok: true, record: closed } as const
  })
}

/** Records the fix a recipient says is live from `version`; the owner is told only once the running version reaches it. */
export async function resolveFailureReport(agentRoot: string, input: { id: string; version: string; note: string; byFriendId: string; resolvedAt: string; proof: unknown }, now: number = Date.now()): Promise<ResolveReportResult> {
  if (!readFailureReport(agentRoot, input.id)) return { ok: false, reason: "unknown_report" }
  return withFileLock(lockDir(agentRoot), `report-${input.id}`, () => resolveLocked(agentRoot, input, now))
}

function resolveLocked(agentRoot: string, input: { id: string; version: string; note: string; byFriendId: string; resolvedAt: string; proof: unknown }, now: number): ResolveReportResult {
  const record = readFailureReport(agentRoot, input.id)
  /* v8 ignore next -- only a report pruned between the check above and taking its lock can be missing here @preserve */
  if (!record) return { ok: false, reason: "unknown_report" }
  if (!record.recipients.includes(input.byFriendId)) return { ok: false, reason: "not_recipient" }
  if (record.status === "closed") return { ok: false, reason: "already_closed" }
  const version = semver.valid(input.version)
  if (!version || version !== input.version) return { ok: false, reason: "bad_version" }
  const note = cap(input.note)
  if (!note) return { ok: false, reason: "bad_note" }
  writeReport(agentRoot, { ...record, status: "resolved", resolution: { version, note, by: input.byFriendId, at: new Date(now).toISOString(), resolvedAt: input.resolvedAt, signedNote: input.note, proof: input.proof } })
  emitNervesEvent({ component: "senses", event: "senses.failure_report_resolved", message: "an escalation peer resolved a failure report", meta: { reportId: record.id, version } })
  return { ok: true, id: record.id, status: "resolved" }
}

/**
 * One plain note for every fix that went live in a pass: reports that share a fix become one line, and no version
 * numbers or report ids reach the owner (Butler report 3a658e10: four back-to-back notices, two of them identical).
 */
export function fixLiveNoticeText(records: FailureReportRecord[]): string {
  const byNote = new Map<string, Set<string>>()
  for (const record of records) {
    const asked = record.origin.ownerOrigin ? `you asked: ${record.ownerWords}` : `for ${record.origin.friendName ?? "a connected friend"}`
    byNote.set(record.resolution!.note, (byNote.get(record.resolution!.note) ?? new Set()).add(asked))
  }
  const lines = [...byNote].map(([note, asked]) => `${note} (${[...asked].sort().join("; ")})`)
  return lines.length === 1 ? `Something I couldn't do earlier works now. ${lines[0]}` : `Some things I couldn't do earlier work now:\n${lines.map((line) => `- ${line}`).join("\n")}`
}

export interface ConfirmDeps {
  runningVersion: string
  /** Looks up friend records to check each resolution against its holder; the server supplies its friend store. */
  friends?: Pick<FriendStore, "get">
  /** Sends the owner notice; throws when it cannot, which leaves the report resolved so the next pass retries. */
  notifyOwner(input: { noticeId: string; text: string }): Promise<void>
}

// Reports are rate limited and pruned, so this set stays small.
const warnedSkips = new Set<string>()

/** The owner hears "fixed" only if the escalation holder signed it and still holds escalation; a file the Butler's own uid can write proves nothing. */
async function resolutionIsSigned(agentRoot: string, deps: ConfirmDeps, record: FailureReportRecord, now: number): Promise<boolean> {
  const resolution = record.resolution!
  const skip = (reason: string): false => {
    // The confirm tick runs every few minutes, so each report warns once per process, not once per tick.
    const key = `${record.id}:${reason}`
    if (warnedSkips.has(key)) return false
    warnedSkips.add(key)
    emitNervesEvent({ level: "warn", component: "senses", event: "senses.failure_report_resolution_unverified", message: "skipped a resolved report that the holder's signature does not vouch for", meta: { reportId: record.id, by: resolution.by, reason } })
    return false
  }
  // A report that was ever closed already told the owner; a resolved status on it is a forgery or a replay.
  if (record.closedAt !== undefined) return skip("report was closed before")
  // The owner is told exactly what was signed: the stored note must be the signed note, and the version its canonical form.
  if (typeof resolution.signedNote !== "string" || resolution.note !== cap(resolution.signedNote)) return skip("note is not the signed note")
  if (semver.valid(resolution.version) !== resolution.version) return skip("version is not canonical")
  const friend = deps.friends ? await deps.friends.get(resolution.by) : null
  if (!friend || !holdsEscalation(agentRoot, friend, now)) return skip("holder no longer holds escalation")
  // The key comes from the root-owned grant. The friend record is writable by the Butler's own uid and is never consulted for it.
  const checked = verifyResolution({
    sodium: await ready(),
    claim: { reportId: record.id, version: resolution.version, note: resolution.signedNote, resolvedAt: resolution.resolvedAt ?? "" },
    proof: resolution.proof,
    holderDid: pinnedHolderDid(agentRoot, resolution.by, now),
  })
  return checked.ok
}

/** Tells the owner, in one notice, about every resolved report whose fix has reached the running version, then closes them. */
export async function confirmResolvedReports(agentRoot: string, deps: ConfirmDeps, now: number = Date.now()): Promise<{ closed: string[]; waiting: string[]; failed: string[] }> {
  const result = { closed: [] as string[], waiting: [] as string[], failed: [] as string[] }
  const reached = (version: string): boolean => Boolean(semver.valid(deps.runningVersion)) && semver.gte(deps.runningVersion, version)
  const candidates: string[] = []
  for (const listed of listFailureReports(agentRoot)) {
    if (listed.status !== "resolved" || !listed.resolution) continue
    if (reached(listed.resolution.version)) candidates.push(listed.id)
    else result.waiting.push(listed.id)
  }
  // Every candidate is locked and read again before the one notice goes out: a resolution or repeat may have landed
  // since the listing. Locks are taken in id order, so two passes never wait on each other.
  const withLocks = (ids: string[], body: () => Promise<void>): Promise<void> =>
    ids.length ? withFileLock(lockDir(agentRoot), `report-${ids[0]}`, () => withLocks(ids.slice(1), body)) : body()
  try {
    await withLocks(candidates.sort(), async () => {
      const live: FailureReportRecord[] = []
      for (const id of candidates) {
        const record = readFailureReport(agentRoot, id)
        if (!record || record.status !== "resolved" || !record.resolution) continue
        if (!reached(record.resolution.version)) result.waiting.push(id)
        else if (await resolutionIsSigned(agentRoot, deps, record, now)) live.push(record)
      }
      const told = live.filter((record) => !record.replay)
      // One report keeps its own id; a batch's id is a short digest of its ids, so a retry of the same batch is deduped
      // and the id stays under the owner route's 512-byte cap however many fixes land together.
      const noticeKey = told.length === 1 ? told[0]!.id : createHash("sha256").update(told.map((record) => record.id).sort().join("+")).digest("hex").slice(0, 32)
      if (told.length) await deps.notifyOwner({ noticeId: `failure-fixed:${noticeKey}`, text: fixLiveNoticeText(told) })
      for (const record of live) {
        writeReport(agentRoot, { ...record, status: "closed", closedAt: new Date(now).toISOString() })
        emitNervesEvent({ component: "senses", event: "senses.failure_report_closed", message: "closed a failure report after its fix went live", meta: { reportId: record.id, version: record.resolution!.version } })
        result.closed.push(record.id)
      }
    })
  } catch (error) {
    const failed = candidates.filter((id) => !result.closed.includes(id) && !result.waiting.includes(id))
    emitNervesEvent({ level: "warn", component: "senses", event: "senses.failure_report_notice_failed", message: "could not tell the owner a fix is live; will retry", meta: { reportIds: failed, error: error instanceof Error ? error.message : String(error) } })
    result.failed.push(...failed)
  }
  pruneClosedReports(agentRoot, now)
  return result
}
