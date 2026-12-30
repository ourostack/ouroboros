import { describe, expect, it } from "vitest"

import {
  parseCadenceToCron,
  parseCadenceToMs,
  cadenceFallbackDelayMs,
  DEFAULT_CADENCE_MS,
  cadenceDueSinceMs,
  cadenceOccurrenceStartMs,
  cadenceRetrySuffix,
  evaluateCadenceDue,
  nextCadenceRunAt,
} from "../../../heart/daemon/cadence"

describe("parseCadenceToCron", () => {
  it("converts minutes shorthand to cron", () => {
    expect(parseCadenceToCron("30m")).toBe("*/30 * * * *")
    expect(parseCadenceToCron("1m")).toBe("*/1 * * * *")
    expect(parseCadenceToCron("15m")).toBe("*/15 * * * *")
  })

  it("converts hours shorthand to cron", () => {
    expect(parseCadenceToCron("1h")).toBe("0 */1 * * *")
    expect(parseCadenceToCron("2h")).toBe("0 */2 * * *")
    expect(parseCadenceToCron("6h")).toBe("0 */6 * * *")
  })

  it("converts days shorthand to cron", () => {
    expect(parseCadenceToCron("1d")).toBe("0 0 */1 * *")
    expect(parseCadenceToCron("2d")).toBe("0 0 */2 * *")
    expect(parseCadenceToCron("7d")).toBe("0 0 */7 * *")
  })

  it("passes through valid cron strings unchanged", () => {
    expect(parseCadenceToCron("*/15 * * * *")).toBe("*/15 * * * *")
    expect(parseCadenceToCron("0 */2 * * *")).toBe("0 */2 * * *")
    expect(parseCadenceToCron("0 0 1 * *")).toBe("0 0 1 * *")
  })

  it("returns null for invalid input", () => {
    expect(parseCadenceToCron("nonsense")).toBeNull()
    expect(parseCadenceToCron("")).toBeNull()
    expect(parseCadenceToCron("0m")).toBeNull()
    expect(parseCadenceToCron("-5m")).toBeNull()
    expect(parseCadenceToCron("abc")).toBeNull()
  })

  it("returns null for non-string input", () => {
    expect(parseCadenceToCron(null as unknown as string)).toBeNull()
    expect(parseCadenceToCron(undefined as unknown as string)).toBeNull()
    expect(parseCadenceToCron(42 as unknown as string)).toBeNull()
  })

  it("handles whitespace in input", () => {
    expect(parseCadenceToCron("  30m  ")).toBe("*/30 * * * *")
    expect(parseCadenceToCron("  ")).toBeNull()
  })
})

describe("parseCadenceToMs", () => {
  it("converts minutes to milliseconds", () => {
    expect(parseCadenceToMs("30m")).toBe(30 * 60 * 1000)
    expect(parseCadenceToMs("1m")).toBe(60 * 1000)
  })

  it("converts hours to milliseconds", () => {
    expect(parseCadenceToMs("1h")).toBe(60 * 60 * 1000)
    expect(parseCadenceToMs("2h")).toBe(2 * 60 * 60 * 1000)
  })

  it("converts days to milliseconds", () => {
    expect(parseCadenceToMs("1d")).toBe(24 * 60 * 60 * 1000)
    expect(parseCadenceToMs("7d")).toBe(7 * 24 * 60 * 60 * 1000)
  })

  it("returns null for invalid strings", () => {
    expect(parseCadenceToMs("nonsense")).toBeNull()
    expect(parseCadenceToMs("")).toBeNull()
    expect(parseCadenceToMs("0m")).toBeNull()
    expect(parseCadenceToMs("-5m")).toBeNull()
  })

  it("returns null for non-string input", () => {
    expect(parseCadenceToMs(null as unknown as string)).toBeNull()
    expect(parseCadenceToMs(undefined as unknown as string)).toBeNull()
    expect(parseCadenceToMs(42 as unknown as string)).toBeNull()
  })

  it("handles whitespace in input", () => {
    expect(parseCadenceToMs("  30m  ")).toBe(30 * 60 * 1000)
    expect(parseCadenceToMs("  ")).toBeNull()
  })
})

describe("fixed-time cadence helpers", () => {
  it("computes next local run times for fixed daily cron cadences", () => {
    const beforeTen = new Date(2026, 6, 9, 9, 30, 0, 0).getTime()
    const afterTen = new Date(2026, 6, 9, 10, 30, 0, 0).getTime()

    expect(nextCadenceRunAt("0 10 * * *", beforeTen)).toBe(new Date(2026, 6, 9, 10, 0, 0, 0).toISOString())
    expect(nextCadenceRunAt("0 10 * * *", afterTen)).toBe(new Date(2026, 6, 10, 10, 0, 0, 0).toISOString())
    expect(cadenceFallbackDelayMs("0 10 * * *", beforeTen)).toBe(30 * 60 * 1000)
  })

  it("detects fixed daily overdue windows using the civil occurrence, not elapsed intervals", () => {
    const now = new Date(2026, 6, 9, 10, 5, 0, 0).getTime()
    const occurrence = new Date(2026, 6, 9, 10, 0, 0, 0).toISOString()

    expect(evaluateCadenceDue("0 10 * * *", null, now)).toEqual({
      due: true,
      elapsedMs: Infinity,
      occurrenceId: `fixed-daily:${occurrence}:cadence:0 10 * * *`,
    })
    expect(evaluateCadenceDue("0 10 * * *", new Date(2026, 6, 9, 9, 59, 0, 0).toISOString(), now)).toEqual({
      due: true,
      elapsedMs: 5 * 60 * 1000,
      occurrenceId: `fixed-daily:${occurrence}:cadence:0 10 * * *`,
    })
    expect(evaluateCadenceDue("0 10 * * *", new Date(2026, 6, 9, 10, 1, 0, 0).toISOString(), now)).toEqual({
      due: false,
      elapsedMs: 5 * 60 * 1000,
      occurrenceId: null,
    })
  })

  it("reuses interval semantics for next-run, fallback, and overdue helpers", () => {
    const start = new Date("2026-07-09T12:00:00.000Z")

    expect(nextCadenceRunAt("30m", start)).toBe("2026-07-09T12:30:00.000Z")
    expect(cadenceFallbackDelayMs("30m", start.getTime())).toBe(30 * 60 * 1000)
    expect(evaluateCadenceDue("30m", null, start.getTime())).toEqual({
      due: true,
      elapsedMs: Infinity,
      occurrenceId: "overdue:first-run:30m",
    })
    expect(evaluateCadenceDue("30m", "not-a-date", start.getTime())).toEqual({
      due: false,
      elapsedMs: 0,
      occurrenceId: null,
    })
    expect(evaluateCadenceDue("30m", "2026-07-09T11:20:00.000Z", start.getTime())).toEqual({
      due: true,
      elapsedMs: 40 * 60 * 1000,
      occurrenceId: "overdue:last-run:2026-07-09T11:20:00.000Z:cadence:30m",
    })
    // A whole interval past due: the run under the first occurrence was lost, so this is a new occurrence.
    expect(evaluateCadenceDue("30m", "2026-07-09T11:00:00.000Z", start.getTime())).toEqual({
      due: true,
      elapsedMs: 60 * 60 * 1000,
      occurrenceId: "overdue:last-run:2026-07-09T11:00:00.000Z:cadence:30m:retry:1",
    })
    expect(evaluateCadenceDue("30m", "2026-07-09T11:45:00.000Z", start.getTime())).toEqual({
      due: false,
      elapsedMs: 15 * 60 * 1000,
      occurrenceId: null,
    })
  })

  it("moves a stuck interval habit to a new occurrence once per missed interval", () => {
    const lastRun = "2026-11-25T06:47:10.759Z"
    const lastRunMs = Date.parse(lastRun)
    const minute = 60_000
    expect(cadenceRetrySuffix("30m", lastRun, lastRunMs + 33 * minute)).toBe("")
    expect(cadenceRetrySuffix("30m", lastRun, lastRunMs + 59 * minute)).toBe("")
    expect(cadenceRetrySuffix("30m", lastRun, lastRunMs + 60 * minute)).toBe(":retry:1")
    expect(cadenceRetrySuffix("30m", lastRun, lastRunMs + 89 * minute)).toBe(":retry:1")
    // 14 hours after the lost 07:20 run, as on 2026-11-25.
    expect(cadenceRetrySuffix("30m", lastRun, lastRunMs + 14 * 60 * minute)).toBe(":retry:27")
    expect(cadenceRetrySuffix("30m", null, lastRunMs)).toBe("")
    expect(cadenceRetrySuffix("30m", null, lastRunMs + 29 * minute, lastRun)).toBe("")
    expect(cadenceRetrySuffix("30m", null, lastRunMs + 60 * minute, lastRun)).toBe(":retry:2")
    expect(cadenceRetrySuffix("30m", null, lastRunMs, "someday")).toBe("")
    expect(cadenceRetrySuffix("30m", "not-a-date", lastRunMs)).toBe("")
    expect(cadenceRetrySuffix("0 10 * * *", lastRun, lastRunMs + 3 * 24 * 60 * minute)).toBe("")
  })

  it("rejects invalid cron shapes in timing helpers", () => {
    const now = new Date(2026, 6, 9, 9, 30, 0, 0)

    expect(nextCadenceRunAt(null as never, now)).toBeNull()
    expect(nextCadenceRunAt("nonsense", now.toISOString())).toBeNull()
    expect(nextCadenceRunAt("0 x * * *", now.getTime())).toBeNull()
    expect(nextCadenceRunAt("60 10 * * *", now.getTime())).toBeNull()
    expect(nextCadenceRunAt("0 24 * * *", now.getTime())).toBeNull()
    expect(nextCadenceRunAt("0 10 * * *", "bad-date")).toBeNull()
    expect(cadenceFallbackDelayMs("not-cron", now.getTime())).toBeNull()
    expect(evaluateCadenceDue("not-cron", null, now.getTime())).toBeNull()
  })

  it("uses the previous local fixed occurrence before today's configured time", () => {
    const beforeTen = new Date(2026, 6, 9, 9, 5, 0, 0).getTime()
    const previousOccurrence = new Date(2026, 6, 8, 10, 0, 0, 0).toISOString()

    expect(evaluateCadenceDue("0 10 * * *", new Date(2026, 6, 8, 9, 59, 0, 0).toISOString(), beforeTen)).toEqual({
      due: true,
      elapsedMs: beforeTen - new Date(previousOccurrence).getTime(),
      occurrenceId: `fixed-daily:${previousOccurrence}:cadence:0 10 * * *`,
    })
    expect(evaluateCadenceDue("0 10 * * *", null, beforeTen)).toEqual({
      due: false,
      elapsedMs: Infinity,
      occurrenceId: null,
    })
  })
})

describe("cron cadences that aren't daily", () => {
  // Thursday 9 July 2026, 09:30 local time.
  const now = new Date(2026, 6, 9, 9, 30).getTime()
  const local = (month: number, day: number, hour: number, minute = 0, year = 2026): string => new Date(year, month - 1, day, hour, minute).toISOString()
  const id = (occurrence: string, raw: string): string => `cron:${occurrence}:cadence:${raw}`

  it.each([
    ["weekly", "0 9 * * 1", local(7, 6, 9), local(7, 13, 9)],
    ["weekly, by name", "0 9 * * mon", local(7, 6, 9), local(7, 13, 9)],
    ["Sunday as 7", "0 9 * * 7", local(7, 5, 9), local(7, 12, 9)],
    ["a range ending on Sunday", "0 9 * * 6-7", local(7, 5, 9), local(7, 11, 9)],
    ["weekdays", "0 17 * * 1-5", local(7, 8, 17), local(7, 9, 17)],
    ["monthly", "0 10 1 * *", local(7, 1, 10), local(8, 1, 10)],
    ["quarterly, by name", "0 10 1 JAN,APR,JUL,OCT *", local(7, 1, 10), local(10, 1, 10)],
    ["twice a day", "0 9,17 * * *", local(7, 9, 9), local(7, 9, 17)],
    ["every ten minutes in one hour", "*/10 10 * * *", local(7, 8, 10, 50), local(7, 9, 10)],
    ["every other hour from 1", "15 1/2 * * *", local(7, 9, 9, 15), local(7, 9, 11, 15)],
    ["a stepped range", "0 8-12/2 * * *", local(7, 9, 8), local(7, 9, 10)],
    ["either day when both are set", "0 9 8 * 1", local(7, 8, 9), local(7, 13, 9)],
    ["a leap day", "0 0 29 2 *", local(2, 29, 0, 0, 2024), local(2, 29, 0, 0, 2028)],
  ])("finds the last and next time: %s", (_name, raw, previous, next) => {
    expect(nextCadenceRunAt(raw, now)).toBe(next)
    expect(cadenceFallbackDelayMs(raw, now)).toBe(Date.parse(next) - now)
    expect(cadenceDueSinceMs(raw, null, now)).toBe(Date.parse(previous))
    expect(evaluateCadenceDue(raw, new Date(Date.parse(previous) - 1).toISOString(), now)).toEqual({
      due: true, elapsedMs: now - Date.parse(previous), occurrenceId: id(previous, raw),
    })
    expect(evaluateCadenceDue(raw, new Date(Date.parse(previous) + 1).toISOString(), now)).toMatchObject({ due: false, occurrenceId: null })
  })

  it.each([
    "0 10 0 * *", "0 10 32 * *", "0 10 * 13 *", "0 10 * * 8", "0 10 * * noday", "0 10 5-1 * *", "0 10 1- * *", "0 10 1-2-3 * *",
    "*/0 10 * * *", "*/ 10 * * *", "1/2/3 10 * * *", "1, 10 * * *", "*-5 10 * * *", "0 10 30 2 *",
  ])("has no time for a cron that is invalid or never comes: %s", (raw) => {
    expect(nextCadenceRunAt(raw, now)).toBeNull()
    expect(evaluateCadenceDue(raw, null, now)).toBeNull()
  })

  it("runs a habit that has never run once a time has come since it was made", () => {
    const weekly = (created: string | null, at = now): boolean => evaluateCadenceDue("0 9 * * 1", null, at, created)!.due
    expect(weekly("2026-07-01")).toBe(true)
    expect(weekly("2026-07-06")).toBe(true)
    expect(weekly("2026-07-07")).toBe(false)
    expect(weekly(local(7, 6, 10))).toBe(false)
    expect(weekly(null)).toBe(false)
    expect(weekly("someday")).toBe(false)
    expect(weekly(null, new Date(2026, 6, 13, 9, 1).getTime())).toBe(true)
    expect(evaluateCadenceDue("0 9 * * 1", "not-a-date", now)!.due).toBe(false)
  })
})

describe("cadenceOccurrenceStartMs", () => {
  it("starts an interval habit's occurrence where its id changes", () => {
    const from = "2026-07-09T12:00:00.000Z"
    const at = (minutes: number): number => Date.parse(from) + minutes * 60_000
    expect(cadenceOccurrenceStartMs("30m", from, at(59), null)).toBe(at(30))
    expect(cadenceOccurrenceStartMs("30m", null, at(60), from)).toBe(at(60))
    expect(cadenceOccurrenceStartMs("30m", null, at(60), null)).toBe(0)
  })
})

describe("DEFAULT_CADENCE_MS", () => {
  it("is 30 minutes in milliseconds", () => {
    expect(DEFAULT_CADENCE_MS).toBe(30 * 60 * 1000)
  })
})
