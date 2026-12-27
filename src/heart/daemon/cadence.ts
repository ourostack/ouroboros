import { emitNervesEvent } from "../../nerves/runtime"

export const DEFAULT_CADENCE_MS = 30 * 60 * 1000 // 30 minutes

export interface CadenceDueState {
  due: boolean
  elapsedMs: number
  occurrenceId: string | null
}

interface CronTimes {
  minutes: number[]
  hours: number[]
  days: number[]
  months: number[]
  weekdays: number[]
  /** With both a day and a weekday set, cron runs on either. */
  eitherDay: boolean
  /** One time every day, such as `0 9 * * *`. */
  fixedDaily: boolean
}

const MONTH_NAMES = ["", "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]
const WEEKDAY_NAMES = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"]

/** Eight years of days: the longest wait between two leap days (2096 to 2104). A cron with no time in it never comes. */
const CRON_SEARCH_DAYS = 8 * 366

/** The values a cron field allows, in order, or null when it isn't valid. */
function parseCronField(field: string, min: number, max: number, names: string[] = []): number[] | null {
  const valueOf = (token: string): number => {
    const named = token === "" ? -1 : names.indexOf(token.toLowerCase())
    if (named >= 0) return named
    return /^\d+$/.test(token) ? Number.parseInt(token, 10) : Number.NaN
  }
  const values = new Set<number>()
  for (const part of field.split(",")) {
    const match = /^(\*|[^-/]+)(?:-([^-/]+))?(?:\/(\d+))?$/.exec(part)
    if (!match) return null
    const [, from, to, stepRaw] = match
    if (from === "*" && to !== undefined) return null
    const step = stepRaw === undefined ? 1 : Number.parseInt(stepRaw, 10)
    const start = from === "*" ? min : valueOf(from!)
    const end = to !== undefined ? valueOf(to) : from === "*" || stepRaw !== undefined ? max : start
    if (!(step >= 1 && start >= min && end <= max && start <= end)) return null
    for (let value = start; value <= end; value += step) values.add(value)
  }
  return [...values].sort((x, y) => x - y)
}

function parseCron(raw: unknown): CronTimes | null {
  if (typeof raw !== "string") return null
  const parts = raw.trim().split(/\s+/)
  if (parts.length !== 5) return null
  const [minute, hour, day, month, weekday] = parts as [string, string, string, string, string]
  const minutes = parseCronField(minute, 0, 59)
  const hours = parseCronField(hour, 0, 23)
  const days = parseCronField(day, 1, 31)
  const months = parseCronField(month, 1, 12, MONTH_NAMES)
  const weekdays = parseCronField(weekday, 0, 7, WEEKDAY_NAMES)
  if (!minutes || !hours || !days || !months || !weekdays) return null
  return {
    minutes,
    hours,
    days,
    months,
    weekdays: weekdays.map((value) => value % 7),
    eitherDay: day !== "*" && weekday !== "*",
    fixedDaily: day === "*" && month === "*" && weekday === "*" && /^\d+$/.test(minute) && /^\d+$/.test(hour),
  }
}

function coerceTimeMs(value: number | string | Date): number | null {
  const time = value instanceof Date ? value.getTime() : typeof value === "number" ? value : Date.parse(value)
  return Number.isFinite(time) ? time : null
}

/** When a day or a time was, in ms, or null when it can't be read. */
export function dayOrTimeMs(value: string | null): number | null {
  if (value === null) return null
  // Date.parse reads a bare day as UTC, which is the day before in the Americas.
  return coerceTimeMs(/^\d{4}-\d{2}-\d{2}$/.test(value) ? `${value}T00:00` : value)
}

function cronRunsOn(cron: CronTimes, day: Date): boolean {
  if (!cron.months.includes(day.getMonth() + 1)) return false
  const onDay = cron.days.includes(day.getDate())
  const onWeekday = cron.weekdays.includes(day.getDay())
  return cron.eitherDay ? onDay || onWeekday : onDay && onWeekday
}

/** The cron's last local time at or before `fromMs` (`-1`), or its first after it (`1`), or null when it never comes. */
function cronTime(cron: CronTimes, fromMs: number, direction: -1 | 1): Date | null {
  const from = new Date(fromMs)
  const inOrder = (values: number[]): number[] => direction === 1 ? values : [...values].reverse()
  for (let offset = 0; offset <= CRON_SEARCH_DAYS; offset += 1) {
    const day = new Date(from.getFullYear(), from.getMonth(), from.getDate() + offset * direction)
    if (!cronRunsOn(cron, day)) continue
    for (const hour of inOrder(cron.hours)) {
      for (const minute of inOrder(cron.minutes)) {
        const time = new Date(day.getFullYear(), day.getMonth(), day.getDate(), hour, minute)
        if (direction === 1 ? time.getTime() > fromMs : time.getTime() <= fromMs) return time
      }
    }
  }
  return null
}

/**
 * Parse a cadence shorthand (e.g. "30m", "2h", "1d") into a cron string.
 * Also accepts raw cron strings (5 space-separated fields) and passes them through.
 * Returns null for invalid input.
 */
export function parseCadenceToCron(raw: unknown): string | null {
  if (typeof raw !== "string") return null
  const value = raw.trim()
  if (!value) return null

  // Cron format (minute hour day month weekday)
  if (/^\S+\s+\S+\s+\S+\s+\S+\s+\S+$/.test(value)) {
    return value
  }

  const cadenceMatch = /^(\d+)(m|h|d)$/.exec(value)
  if (!cadenceMatch) return null

  const interval = Number.parseInt(cadenceMatch[1], 10)
  if (!Number.isFinite(interval) || interval <= 0) return null

  emitNervesEvent({
    event: "daemon.cadence_parsed",
    component: "daemon",
    message: "parsed cadence shorthand to cron",
    meta: { raw: value, interval, unit: cadenceMatch[2] },
  })

  const unit = cadenceMatch[2]
  if (unit === "m") return `*/${interval} * * * *`
  if (unit === "h") return `0 */${interval} * * *`
  return `0 0 */${interval} * *`
}

/**
 * Parse a cadence shorthand (e.g. "30m", "2h", "1d") into milliseconds.
 * Returns null for invalid input.
 */
export function parseCadenceToMs(raw: unknown): number | null {
  if (typeof raw !== "string") return null
  const value = raw.trim()
  if (!value) return null

  const match = /^(\d+)(m|h|d)$/.exec(value)
  if (!match) return null

  const interval = Number.parseInt(match[1], 10)
  if (!Number.isFinite(interval) || interval <= 0) return null

  emitNervesEvent({
    event: "daemon.cadence_parsed_ms",
    component: "daemon",
    message: "parsed cadence shorthand to milliseconds",
    meta: { raw: value, interval, unit: match[2] },
  })

  const unit = match[2]
  if (unit === "m") return interval * 60 * 1000
  if (unit === "h") return interval * 60 * 60 * 1000
  return interval * 24 * 60 * 60 * 1000
}

export function nextCadenceRunAt(raw: unknown, from: number | string | Date): string | null {
  const fromMs = coerceTimeMs(from)
  if (fromMs === null) return null

  const intervalMs = parseCadenceToMs(raw)
  if (intervalMs !== null) {
    return new Date(fromMs + intervalMs).toISOString()
  }

  const cron = parseCron(raw)
  const next = cron && cronTime(cron, fromMs, 1)
  if (!next) return null
  emitNervesEvent({
    event: "daemon.fixed_cadence_next_run_computed",
    component: "daemon",
    message: "computed cron cadence next run",
    meta: { raw, nextRunAt: next.toISOString() },
  })
  return next.toISOString()
}

export function cadenceFallbackDelayMs(raw: unknown, nowMs: number): number | null {
  const intervalMs = parseCadenceToMs(raw)
  if (intervalMs !== null) return intervalMs

  const nextRunAt = nextCadenceRunAt(raw, nowMs)
  if (!nextRunAt) return null
  const delay = Date.parse(nextRunAt) - nowMs
  return delay
}

/**
 * The suffix that moves an interval habit to a new occurrence once a whole interval has passed since it fell due.
 * A run that is lost before it records `lastRun` (the daemon restarts, the Mac crashes) leaves `lastRun` where it was,
 * so an occurrence keyed only on `lastRun` is the one the lost run already spent, and every later firing is refused as
 * its duplicate. A habit that has never run is due from when it was made, so its intervals count from `created`. The heartbeat stopped this way for 14 hours on 2026-11-25. Firings within one interval still share
 * an occurrence, so the 5-minute reconcile cannot start a run per pass.
 */
export function cadenceRetrySuffix(raw: unknown, lastRun: string | null, nowMs: number, created: string | null = null): string {
  const intervalMs = parseCadenceToMs(raw)
  if (intervalMs === null) return ""
  if (lastRun === null) {
    const missedFirstRuns = Math.floor((nowMs - (dayOrTimeMs(created) ?? nowMs)) / intervalMs)
    return missedFirstRuns >= 1 ? `:retry:${missedFirstRuns}` : ""
  }
  const lastRunMs = Date.parse(lastRun)
  if (!Number.isFinite(lastRunMs)) return ""
  const missedIntervals = Math.floor((nowMs - lastRunMs) / intervalMs) - 1
  return missedIntervals >= 1 ? `:retry:${missedIntervals}` : ""
}

/** When the occurrence that `evaluateCadenceDue` calls due began: the cron's last time, or the last completed run. */
export function cadenceDueSinceMs(raw: unknown, lastRun: string | null, nowMs: number): number {
  const cron = parseCron(raw)
  const last = cron && cronTime(cron, nowMs, -1)
  if (last) return last.getTime()
  return lastRun === null ? 0 : Date.parse(lastRun)
}

/** When the occurrence whose id is current now began: the cron's last time, or the start of this interval since the last run, or since it was made. */
export function cadenceOccurrenceStartMs(raw: unknown, lastRun: string | null, nowMs: number, created: string | null): number {
  const intervalMs = parseCadenceToMs(raw)
  if (intervalMs === null) return cadenceDueSinceMs(raw, lastRun, nowMs)
  const fromMs = dayOrTimeMs(lastRun ?? created)
  return fromMs === null ? 0 : nowMs - ((nowMs - fromMs) % intervalMs)
}

/** A habit that has never run owes the times since it was made, and any earlier today. */
function firstRunOwedSinceMs(created: string | null, nowMs: number): number {
  const today = new Date(nowMs).setHours(0, 0, 0, 0)
  return Math.min(today, dayOrTimeMs(created) ?? today)
}

/** Whether a habit is due, or null when its cadence can't be read. */
export function evaluateCadenceDue(raw: unknown, lastRun: string | null, nowMs: number, created: string | null = null): CadenceDueState | null {
  const intervalMs = parseCadenceToMs(raw)
  if (intervalMs !== null) {
    if (lastRun === null) {
      return { due: true, elapsedMs: Infinity, occurrenceId: `overdue:first-run:${String(raw).trim()}${cadenceRetrySuffix(raw, null, nowMs, created)}` }
    }
    const lastRunMs = Date.parse(lastRun)
    if (!Number.isFinite(lastRunMs)) return { due: false, elapsedMs: 0, occurrenceId: null }
    const elapsedMs = nowMs - lastRunMs
    return {
      due: elapsedMs >= intervalMs,
      elapsedMs,
      occurrenceId: elapsedMs >= intervalMs
        ? `overdue:last-run:${lastRun}:cadence:${String(raw).trim()}${cadenceRetrySuffix(raw, lastRun, nowMs)}`
        : null,
    }
  }

  const cron = parseCron(raw)
  const last = cron && cronTime(cron, nowMs, -1)
  if (!last) return null
  const lastMs = last.getTime()
  // An unreadable lastRun compares false, so it is never due.
  const due = lastRun === null ? lastMs >= firstRunOwedSinceMs(created, nowMs) : Date.parse(lastRun) < lastMs
  return {
    due,
    elapsedMs: lastRun === null ? Infinity : nowMs - lastMs,
    occurrenceId: due ? `${cron.fixedDaily ? "fixed-daily" : "cron"}:${last.toISOString()}:cadence:${String(raw).trim()}` : null,
  }
}
